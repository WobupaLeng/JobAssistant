"""Boss 直聘聊天：会话列表、历史消息、发消息、发简历、撤回。

监听器铁律：`page.on("response")` 回调运行在 playwright 调度栈里，调 `resp.text()` 等
阻塞 API 会让 driver 崩成 `Event loop is closed`——监听器只把响应对象入队，正文由 `_drain` 读。
"""
from __future__ import annotations

import html
import re
import threading
import time
from typing import Any, Callable
from urllib.parse import quote

LogFn = Callable[[str, str], None]

CHAT_URL = "https://www.zhipin.com/web/geek/chat"
JOB_DETAIL_URL = "https://www.zhipin.com/job_detail/{job_id}.html"

# 页面元素（2026-11 实测选择器，不要凭直觉改：Boss 换 class 名会整片失效）。
SEL_ITEM = ".user-list-content ul li"
SEL_CONV = ".chat-conversation"
SEL_INPUT = "#chat-input"
SEL_SEND = ".chat-op .btn-send, button.btn-send"
# 岗位详情页「立即沟通」：唯一可见可点的是 <a class="btn-startchat">，:has-text() 会命中外层 div。
SEL_START_CHAT = "a.btn-startchat"
# 岗位详情页是服务端直出 HTML（JD 全文在内），补抓走 ctx.request 网络层、不开标签页
# （新标签页在非前台会被 Chrome 冻住导航）。
RE_JOB_TITLE = re.compile(r"<h1[^>]*>(.*?)</h1>", re.S)
RE_JOB_SALARY = re.compile(r'<span class="salary"[^>]*>(.*?)</span>', re.S)
RE_JOB_SEC = re.compile(r'<div class="job-sec-text"[^>]*>', re.S)
RE_JOB_COMPANY = re.compile(r"」_([^_<]{1,40}?)招聘-BOSS直聘")

JOB_DETAIL_TIMEOUT_MS = 30_000

# 公司搜索走搜索接口（与抓取侧同一个接口，只是换 query），一次 GET 一页 30 行；
# city 参数实测不生效（照样返回跨城岗位），索性不传。
COMPANY_SEARCH_URL = (
    "https://www.zhipin.com/wapi/zpgeek/search/joblist.json"
    "?scene=1&query={query}&page={page}&pageSize={size}"
)
COMPANY_SEARCH_REFERER = "https://www.zhipin.com/web/geek/jobs?query={query}"
COMPANY_SEARCH_PAGE_SIZE = 30
# 一家公司在招岗位极少超过 90 条，三页足够，也挡住把页数打满的输入。
COMPANY_SEARCH_MAX_PAGES = 3
# 页与页之间必须留间隔：实测连打 8 次后接口开始返回空壳，隔 0.6 秒就恢复。
COMPANY_SEARCH_GAP_S = 0.6
COMPANY_SEARCH_TIMEOUT_MS = 30_000
COMPANY_JOBS_CAP = 60

KEY_FRIENDS = "getGeekFriendList"
KEY_HISTORY = "historyMsg"
KEY_ENTER = "geekEnter"
KEY_RESUME = "attachment/checkbox"

ENSURE_WAIT_S = 10.0

# 会话列表：reload 之后等 getGeekFriendList 的上限（首帧实测约 0.7s，8s 是余量；收到即 break）。
FRIENDS_RELOAD_WAIT_S = 8.0

# 历史消息：点开会话之后等 historyMsg 的上限，同样收到即 break。
MESSAGES_REOPEN_WAIT_S = 8.0

# 等待循环的节拍：只让出线程给 playwright 事件泵，不做任何 DOM 查询。
WAIT_TICK_MS = 200

# 正文里的 HTML 标签（如 <copy>备注</copy>）和卡片上的纯按钮文字
_TAG_RE = re.compile(r"<[^>]{0,40}>")
_NAV_TEXT_RE = re.compile(
    r"^(查看详细分析|点击预览附件简历|复制微信号|拒绝|同意|暂不考虑|可以接受|复制|发送)$"
)

def _html_text(raw: str) -> str:
    """把详情页 HTML 片段还原成纯文本：`<br/>` 转换行、去标签、解实体。"""
    if not raw:
        return ""
    text = re.sub(r"<br\s*/?>", "\n", raw, flags=re.I)
    text = re.sub(r"</(p|div|li|h\d)>", "\n", text, flags=re.I)
    text = _TAG_RE.sub("", text)
    text = html.unescape(text).replace("\u00a0", " ")
    lines = [ln.strip() for ln in text.splitlines()]
    return "\n".join(ln for ln in lines if ln)


def _job_sec_html(html: str) -> str:
    """切出第一个 `div.job-sec-text` 的内部 HTML（内含 <div> 时按层数配平）。"""
    start = RE_JOB_SEC.search(html)
    if start is None:
        return ""
    depth = 1
    pos = start.end()
    while depth > 0:
        nxt_open = html.find("<div", pos)
        nxt_close = html.find("</div>", pos)
        if nxt_close < 0:
            return ""
        if 0 <= nxt_open < nxt_close:
            depth += 1
            pos = nxt_open + 4
            continue
        depth -= 1
        if depth == 0:
            return html[start.end():nxt_close]
        pos = nxt_close + 6
    return ""


class ChatError(RuntimeError):
    """聊天链路的可预期失败（未登录、找不到会话等），消息直接给用户看。"""


def _norm_company(text: Any) -> str:
    """公司名比对用：去掉所有空白（含全角空格）并统一小写。"""
    return re.sub(r"\s+", "", str(text or "")).replace("\u3000", "").lower()


def match_company_rows(
    rows: list[dict[str, Any]], want: str
) -> tuple[str, list[dict[str, Any]]]:
    """按公司名挑行：严格同名优先，为空退回包含匹配；返回 (matched, rows)。

    包含匹配时界面必须显示每行自己的公司名，否则用户会误以为搜到的是同名公司。
    """
    key = _norm_company(want)
    if not key:
        return "none", []
    same = [r for r in rows if _norm_company(r.get("brandName")) == key]
    if same:
        return "exact", same
    part = [r for r in rows if key in _norm_company(r.get("brandName"))]
    if part:
        return "contains", part
    return "none", []


def row_to_company_job(row: dict[str, Any]) -> dict[str, Any]:
    """把搜索接口的一行转成界面与入库都认的形状（只取接口确实给了的字段）。"""
    enc = str(row.get("encryptJobId") or "").strip()
    return {
        "job_id": enc,
        "title": str(row.get("jobName") or "").strip(),
        "salary": str(row.get("salaryDesc") or "").strip(),
        "company": str(row.get("brandName") or "").strip(),
        "location": str(row.get("cityName") or "").strip(),
        "experience": str(row.get("jobExperience") or "").strip(),
        "degree": str(row.get("jobDegree") or "").strip(),
        "url": JOB_DETAIL_URL.format(job_id=enc) if enc else "",
    }


# ---------------------------------------------------------------- 归一化


def fmt_time(ts: Any) -> str:
    """把毫秒/秒时间戳格式化成「今天 14:20」「11-18 09:03」这种界面直接可用的形式。"""
    try:
        v = int(float(ts))
    except (TypeError, ValueError):
        return ""
    if v <= 0:
        return ""
    if v > 10**11:  # 毫秒
        v //= 1000
    lt = time.localtime(v)
    today = time.localtime()[:3]
    if lt[:3] == today:
        return time.strftime("%H:%M", lt)
    if lt[0] == today[0]:
        return time.strftime("%m-%d %H:%M", lt)
    return time.strftime("%Y-%m-%d %H:%M", lt)


def normalize_friend(raw: dict[str, Any]) -> dict[str, Any]:
    """把 getGeekFriendList 的一条整理成界面要用的字段。"""
    info = raw.get("lastMessageInfo") or {}
    return {
        "uid": str(raw.get("uid") or ""),
        "security_id": raw.get("securityId") or "",
        "name": raw.get("name") or "",
        "title": raw.get("title") or "",
        "brand": raw.get("brandName") or "",
        "avatar": raw.get("avatar") or "",
        "last_msg": raw.get("lastMsg") or info.get("showText") or "",
        "last_ts": raw.get("lastTS") or 0,
        "last_time": raw.get("lastTime") or "",
        "unread": raw.get("unreadMsgCount") or 0,
        # 最后一条是谁发的：看 lastMessageInfo.fromId，不猜（不知道时 None，见 _last_from_me）。
        "last_from_me": _last_from_me(raw, info),
        # 我发的最后一条的送达态：1=已送达、2=已读；0/缺省=对方发的（不显示）。
        "last_status": _int_or_zero(info.get("status")),
        "encrypt_job_id": raw.get("encryptJobId") or "",
        "job_id": raw.get("jobId"),
    }


def _int_or_zero(v: Any) -> int:
    try:
        return int(v)
    except (TypeError, ValueError):
        return 0


def _on_chat_page(page: Any) -> bool:
    """页面当前是不是停在聊天页（ensure() 建好的会话列表里可能还没有对应行）。"""
    try:
        return "/web/geek/chat" in (page.url or "")
    except Exception:
        return False


def _input_ready(page: Any) -> bool:
    """聊天框是否可输入（#chat-input 可见），只做一次快照。

    send() 用它区分「会话本来就开着」与「停在会话列表页必须换方式打开」。
    """
    try:
        return bool(page.locator(SEL_INPUT).first.is_visible())
    except Exception:
        return False


def _goto_landed(page: Any, url: str) -> bool:
    """导航报错但页面其实已到达（页面自己跳走了）；报错文本区分不出，只能看真实地址。

    浏览器已关时 page.url 不抛错仍返回旧地址，所以先探页面是否活着再读地址。
    """
    try:
        if page.is_closed() or not page.query_selector("body"):
            return False
        cur = page.url or ""
    except Exception:
        return False
    return _same_page(url, cur)


def _same_page(url: str, cur: str) -> bool:
    """两个地址是不是同一类页面（聊天页 / 岗位详情页）。"""
    if not url or not cur:
        return False
    for prefix in ("/web/geek/chat", "job_detail"):
        if prefix in url and prefix in cur:
            return True
    return False


def _browser_gone(exc: Exception) -> bool:
    """这条异常是不是「页面/浏览器已经没了」。"""
    text = str(exc)
    return "Target page, context or browser has been closed" in text or "has been closed" in text


def _query_param(url: str, name: str) -> str:
    """从 URL 查询串里取一个参数，取不到返回空串。

    「立即沟通」跳转地址 /web/geek/chat?id=…&jobId=… 里的 id 就是这条会话的 uid。
    """
    _, _, query = (url or "").partition("?")
    for pair in query.split("&"):
        key, _, value = pair.partition("=")
        if key == name:
            return value
    return ""


def _last_from_me(raw: dict[str, Any], info: dict[str, Any]) -> bool | None:
    """最后一条消息是不是我发的；不知道时返回 None，不假装是对方发的。

    fromId 缺省时回 False 曾造成假未读；status 是送达态不是方向，不能拿来推。
    """
    from_id = info.get("fromId")
    if from_id is None:
        return None
    peer = raw.get("uid")
    try:
        return int(from_id) != int(peer)
    except (TypeError, ValueError):
        return str(from_id) != str(peer)


def _member_uid(v: Any) -> str:
    """historyMsg 里 from/to 是成员对象 {uid, name, ...}（兼容直接给数字/字符串的老结构）。"""
    if isinstance(v, dict):
        u = v.get("uid")
        return str(u) if u is not None else ""
    return str(v) if v is not None else ""


def normalize_message(raw: dict[str, Any], my_id: str | None) -> dict[str, Any]:
    """把 historyMsg 的一条整理成 {sender, content, time, msg_id}。

    `sender` 只取 `me` / `hr` / `system` —— 前端的渲染分支只认这三个值。
    """
    body = raw.get("body") or {}
    mid = raw.get("mid") or raw.get("msgId") or 0
    text = ""
    from_text = False
    for key in ("text", "content", "showText", "desc"):
        v = body.get(key)
        if isinstance(v, str) and v.strip():
            from_text = True
            text = " ".join(html.unescape(_TAG_RE.sub("", v)).split())
            text = _NAV_TEXT_RE.sub("", text).strip()
            break
    # body.type 是模板类型（正文里的 16 只是模板 id），外层 raw.type 才是消息类型。
    try:
        btype = int(raw.get("type") or 0)
    except (TypeError, ValueError):
        btype = 0

    # 「是不是我发的」只看发件人；不能用 received（送达/已读状态，与发件人无关）。
    # 拿不到发件人或还不知道自己是谁时留 None，交给 DOM 的 item-myself 覆盖。
    src_id = None
    for candidate in (raw.get("from"), body.get("fromId"), body.get("from")):
        if candidate is not None:
            src_id = candidate
            break
    src = _member_uid(src_id)
    from_me: bool | None
    if src and my_id:
        from_me = src == str(my_id)
    else:
        from_me = None

    if not text:
        # 结构化消息（职位卡片、系统提示等）退化成一句说明
        if btype == 8:
            job = body.get("jobDesc") or {}
            name = job.get("jobName")
            text = "职位卡片" + (f"：{name}" if name else "")
        elif btype in (5, 6):
            text = "图片"
        elif btype in (3, 7):
            text = "附件简历"
        elif btype == 2:
            text = "语音"
        elif btype in (1, 4, 16, 17, 18, 19, 20, 21):
            text = ""  # 纯系统/时间线消息：不画气泡，只当时序处理
        else:
            text = "其他消息"

    ts = raw.get("msgTime") or raw.get("time") or body.get("msgTime") or 0
    ts_int = int(ts) if str(ts).isdigit() else 0
    # 真的抓到正文才是对话气泡；类型兜底出来的（「图片」「附件简历」）算系统行
    system = (not from_text) or (not text) or btype in (16, 17, 18, 19, 20, 21)
    if system:
        sender = "system"
    elif from_me is True:
        sender = "me"
    else:
        sender = "hr"
    return {
        "sender": sender,
        "content": text,
        "time": fmt_time(ts_int) or None,
        "msg_id": str(mid) if mid else None,
        "_from_me": from_me,  # 内部字段，merge_dom 用，对外会被丢掉
    }


def merge_dom_status(
    msgs: list[dict[str, Any]], dom: list[dict[str, Any]]
) -> list[dict[str, Any]]:
    """用 DOM 校正接口消息里「是不是我发的」。

    接口 received 缺失时 from_me 为 None，而 DOM li 一定有 item-myself/item-friend，按位置对齐后以 DOM 为准。
    """
    if not dom or not msgs:
        return msgs
    if len(dom) >= len(msgs):
        for m, d in zip(msgs, dom[-len(msgs):]):
            if m.get("_from_me") is None and d.get("from_me") is not None:
                m["_from_me"] = bool(d["from_me"])
    for m in msgs:
        if m.get("_from_me") is True:
            m["sender"] = "me"
        elif m.get("_from_me") is False and m["sender"] != "system":
            m["sender"] = "hr"
    return msgs  # 由调用方在返回前剥掉 _from_me


def strip_internal(msgs: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """去掉 `_from_me` 这类只在本模块内部用的键，别漏到协议里。"""
    return [{k: v for k, v in m.items() if not k.startswith("_")} for m in msgs]


# ---------------------------------------------------------------- 浏览器交互


class ChatClient:
    """一条车道上的聊天操作，必须在拥有 context 的同一个线程里用（patchright 线程铁律）。

    所有方法同步阻塞：调用方（sidecar 工作线程）本身在排队，再加并发只会撞线程铁律。
    """

    def __init__(self, log: LogFn) -> None:
        self.log = log
        # 响应信号队列（key → [(resp, handler), ...]）：监听器只入队，正文由 _drain 读。
        self._signals: dict[str, list[tuple[Any, Callable[[str], None]]]] = {}
        self._sig_lock = threading.Lock()
        # key → 累计回过几次（含只记账的监听）：导航被打断时正文取不到，这是「接口已回过」的唯一凭据。
        self._drained: dict[str, int] = {}
        self._listeners: dict[tuple[int, str], Any] = {}
        self._friends_raw: dict[str, dict[str, Any]] = {}
        self._friends_order: list[str] = []
        self._msgs_raw: dict[str, list[dict[str, Any]]] = {}
        self._my_id: str | None = None
        self._page: Any = None

    # ---- 信号队列

    def _catch(self, page: Any, key: str, handler: Callable[[str], None]) -> None:
        """给 page 挂响应监听：URL 含 key 时只记下响应对象（监听器里不能调阻塞 API，见模块 docstring）。

        handler 为 None 时只记账（_drained），供「接口已回过」作证。
        """

        def _on_response(resp: Any) -> None:
            try:
                if key not in resp.url or resp.status != 200:
                    return
                with self._sig_lock:
                    self._drained[key] = self._drained.get(key, 0) + 1
                    if handler is not None:
                        self._signals.setdefault(key, []).append((resp, handler))
            except Exception:
                # 监听器里绝不能抛异常：会被调度器吞掉并连带弄坏连接。
                pass

        # 同一个 key 在同一个 page 上只挂一次：重复挂会让回调栈越积越深。
        reg = (id(page), key)
        old = self._listeners.get(reg)
        if old is not None:
            try:
                page.remove_listener("response", old)
            except Exception:
                pass
        self._listeners[reg] = _on_response
        page.on("response", _on_response)

    def _reset_signals(self, key: str) -> None:
        """把某 key 的「回过几次」计数与待读队列清零，开始新一轮等待。

        _drained 是累计的：不归零会让 _wait_* 在第一次 _drain 就误判「接口已回过」而立刻失败。
        """
        with self._sig_lock:
            self._drained[key] = 0
            self._signals.pop(key, None)

    def _drain(self, key: str) -> int:
        """在主流程里把监听器攒下的响应正文读出来交给 handler。返回处理条数。"""
        with self._sig_lock:
            items = self._signals.pop(key, [])
            seen = self._drained.get(key, 0)
        n = 0
        for resp, handler in items:
            try:
                handler(resp.text())
                n += 1
            except Exception as exc:
                self.log("warn", f"读取 {key} 响应失败：{type(exc).__name__}: {exc}")
        # 正文读失败的也算「接口回来过」：返回 seen 让等待方不再空转到超时。
        return max(n, seen)

    # ---- 回调

    def _on_friends(self, raw: str) -> None:
        import json

        data = json.loads(raw)
        zp = data.get("zpData") or {}
        # 真实结构的列表键是 zpData.result，其余为兼容兜底。
        rows = zp.get("result") or zp.get("geekFriendList") or zp.get("friendList") or []
        order: list[str] = []
        for r in rows:
            uid = str(r.get("uid") or "")
            if not uid:
                continue
            self._friends_raw[uid] = r
            order.append(uid)
        self._friends_order = order

    def _on_history(self, raw: str) -> None:
        """未绑定会话的兜底 handler：只认响应自带的 uid（实测没有），正常路径不用它。"""
        import json

        data = json.loads(raw)
        zp = data.get("zpData") or {}
        msgs = zp.get("messages") or zp.get("msgList") or []
        uid = str(zp.get("encryptUid") or zp.get("uid") or "")
        if uid:
            self._msgs_raw[uid] = [m for m in msgs if isinstance(m, dict)]

    def _history_handler(self, uid: str) -> Callable[[str], None]:
        """生成绑定某个会话的 historyMsg handler：响应里没有 uid，uid 只能由调用方给。"""

        def handler(raw: str) -> None:
            import json

            data = json.loads(raw)
            zp = data.get("zpData") or {}
            msgs = zp.get("messages") or zp.get("msgList") or []
            self._msgs_raw[uid] = [m for m in msgs if isinstance(m, dict)]

        return handler

    def _on_enter(self, raw: str) -> None:
        import json

        data = json.loads(raw)
        zp = data.get("zpData") or {}
        me = zp.get("myId") or zp.get("uid") or zp.get("userId")
        if me is not None:
            self._my_id = str(me)

    def _note_me(self, msgs: list[dict[str, Any]], peer_uid: str) -> None:
        """从 historyMsg 反推「我是谁」：geekEnter 不返回 myId；发件人不是对端 → 我是收件人 to.uid。

        不能用 received 推方向（它是送达态，恒为 true 的坑）。
        """
        if self._my_id:
            return
        peer = str(peer_uid or "")
        if not peer:
            return
        for m in msgs:
            if not isinstance(m, dict):
                continue
            if _member_uid(m.get("from")) == peer:
                me = _member_uid(m.get("to"))
                if me:
                    self._my_id = me
                    return

    def _goto(self, page: Any, url: str, what: str) -> None:
        """导航到 url，并把导航失败翻译成可照做的提示；ERR_ABORTED 重试一次（页面自己跳走顶掉旧文档）。"""
        last: Exception | None = None
        for _ in range(2):
            try:
                page.goto(url, wait_until="domcontentloaded", timeout=45_000)
                self.log("info", f"{what}：{url}")
                return
            except Exception as exc:
                if _browser_gone(exc):
                    raise ChatError(
                        f"{what} 打不开：Boss 浏览器已关闭或连接断了。"
                        "先点右上角「扫码登录」把浏览器拉起来，再点「刷新」。"
                    ) from exc
                # 页面已自己跳到目标页不算失败；地址还停在旧页才重试。
                if _goto_landed(page, url):
                    self.log("info", f"{what}：{url}（页面自己跳过去的）")
                    return
                last = exc
                if "ERR_ABORTED" not in str(exc):
                    break
                self.log("warn", f"{what} 导航被页面自身跳转打断，重试一次")
                page.wait_for_timeout(WAIT_TICK_MS)
        detail = str(last)
        if "ERR_ABORTED" in detail:
            raise ChatError(
                f"{what} 打不开：页面在加载途中自己跳转走了（网络慢或被风控拦了一次），"
                "重试一次仍失败，请稍后再点「刷新」"
            ) from last
        # 消息必须只有一行：前端把 errText 整段塞进提示条，多行 Call log 会把界面撑成两大块。
        first = detail.strip().splitlines()[0] if detail.strip() else "未知原因"
        raise ChatError(f"{what} 打不开：{first}") from last

    # ---- 页面

    def chat_page(self, ctx: Any) -> Any:
        """拿到聊天页并发起一次会话列表拉取。"""
        if self._page is not None:
            try:
                if not self._page.is_closed():
                    return self._page
            except Exception:
                pass
        page = None
        for p in ctx.pages:
            if "/web/geek/chat" in (p.url or ""):
                page = p
                break
        if page is None:
            # 与抓取/登录共用同一套空白页复用规则，避免各写一份导致行为不一致。
            import browser as browser_mod
            page = browser_mod.reuse_or_new_page(ctx)
        if "/web/geek/chat" not in (page.url or ""):
            self._goto(page, CHAT_URL, "Boss 聊天页")
        self._page = page
        # KEY_FRIENDS 只记账不入队：friends() 会重新挂解析 handler；这里入队只会灌 ERR_ABORTED 日志。
        self._catch(page, KEY_FRIENDS, None)
        self._catch(page, KEY_HISTORY, self._on_history)
        self._catch(page, KEY_ENTER, self._on_enter)
        return page

    def _item_rows(self, page: Any) -> list[tuple[int, str, str]]:
        """读会话列表每行的 (索引, HR 名字, 整行文本)，用于按名字/公司定位该点哪一行。"""
        return [(r["i"], r["name"], r["txt"]) for r in self._item_details(page)]

    def _item_details(self, page: Any) -> list[dict[str, Any]]:
        """逐行解析会话列表 DOM（选择器以实测为准：.name-text / .last-msg-text / .time）。

        仅 _item_rows 定位在用；列表数据一律走接口 zpData.result——DOM 是虚拟滚动（40 行 vs 接口 100 条）且拿不到 uid。
        """
        try:
            rows = page.evaluate(
                r"""() => {
                    const pick = (el, sels) => {
                        for (const s of sels) {
                            const n = el.querySelector(s);
                            if (n && n.textContent && n.textContent.trim()) {
                                return n.textContent.trim();
                            }
                        }
                        return '';
                    };
                    return [...document.querySelectorAll('.user-list-content ul li')].map((el, i) => {
                        const txt = (el.innerText || '').replace(/\s+/g, ' ').trim();
                        return {
                            i,
                            name: pick(el, ['.name-text', '.name-box', '.name', '.geek-name']),
                            company: pick(el, ['.company-name', '.brand-name', '.company']),
                            title: pick(el, ['.job-name', '.position', '.geek-job']),
                            last_msg: pick(el, ['.last-msg-text', '.last-msg', '.msg-text', '.lastMessage']),
                            last_time: pick(el, ['.time', '.last-time', '.msg-time']),
                            unread: pick(el, ['.unread-count', '.badge', '.num']),
                            txt,
                        };
                    });
                }"""
            )
        except Exception:
            return []
        out: list[dict[str, Any]] = []
        for r in rows or []:
            if not isinstance(r, dict):
                continue
            out.append(
                {
                    "i": int(r.get("i") or 0),
                    "name": str(r.get("name") or ""),
                    "company": str(r.get("company") or ""),
                    "title": str(r.get("title") or ""),
                    "last_msg": str(r.get("last_msg") or ""),
                    "last_time": str(r.get("last_time") or ""),
                    "unread": str(r.get("unread") or ""),
                    "txt": str(r.get("txt") or ""),
                }
            )
        return out

    @staticmethod
    def _int_or_zero(text: Any) -> int:
        """从「3」「99+」这类角标文字取整数，取不到按 0（解析失败不让整行报废）。"""
        digits = re.sub(r"\D", "", str(text or ""))
        return int(digits) if digits else 0

    def _poll(self, page: Any, expr: str, timeout_ms: int = 1500, step_ms: int = 60) -> bool:
        """轮询一段 JS 表达式直到为真。比 wait_for_selector 灵活：条件常是「值变了」。"""
        t0 = time.time()
        while (time.time() - t0) * 1000 < timeout_ms:
            try:
                if page.evaluate(f"() => Boolean({expr})"):
                    return True
            except Exception:
                pass
            page.wait_for_timeout(step_ms)
        return False

    def _open_conversation(self, page: Any, friend: dict[str, Any], uid: str = "") -> bool:
        """点开会话：会话项文本在深层子节点，先一次性 evaluate 读条目再按索引点。

        uid 用于把 historyMsg 绑定本会话；返回是否真的点了行，列表没有该行时 False 不抛错。
        """
        if not friend:
            return False
        name = (friend or {}).get("name") or ""
        brand = (friend or {}).get("brandName") or (friend or {}).get("brand") or ""
        self._catch(page, KEY_HISTORY, self._history_handler(uid) if uid else self._on_history)
        self._catch(page, KEY_ENTER, self._on_enter)
        rows = self._item_rows(page)
        if not rows:
            # 列表还没渲染（页面在加载）：等选择器，不要空转轮询 DOM。
            try:
                page.wait_for_selector(SEL_ITEM, timeout=10_000)
            except Exception:
                pass
            rows = self._item_rows(page)
        if not rows:
            raise ChatError("Boss 会话列表没有渲染出来（页面在加载或登录已失效），请先点「扫码登录」")
        idx = None
        if name:
            idx = next((i for i, nm, _ in rows if nm == name), None)
            if idx is None:
                idx = next(
                    (i for i, _, txt in rows if name in txt and (not brand or brand in txt)),
                    None,
                )
        if idx is None and brand:
            idx = next((i for i, _, txt in rows if brand in txt), None)
        if idx is None:
            return False
        page.locator(SEL_ITEM).nth(idx).click(timeout=15_000)
        try:
            page.wait_for_selector(SEL_CONV, timeout=15_000)
        except Exception as exc:
            # 不吞：对话区没出来时后面一定读不到消息，留日志便于排查。
            self.log("warn", f"点开会话后 {SEL_CONV} 未出现：{type(exc).__name__}")
        # 等对话区真正渲染出来：点完立刻读会拿到空列表，前端还在请求历史消息。
        self._poll(
            page,
            "document.querySelectorAll('.chat-conversation li').length > 0",
            timeout_ms=3000,
        )
        return True

    def _input_text(self, page: Any) -> str:
        try:
            return page.evaluate(
                "() => { const el = document.querySelector('#chat-input');"
                " return el ? el.innerText : ''; }"
            )
        except Exception:
            return ""

    def _dom_messages(self, page: Any) -> list[dict[str, Any]]:
        """读对话区 DOM 的每条气泡，用于校正「谁发的」。"""
        try:
            rows = page.evaluate(
                r"""() => [...document.querySelectorAll('.chat-conversation li')].map((el) => {
                    const cls = el.className || '';
                    const mine = /item-myself/.test(cls) ? true
                               : /item-friend/.test(cls) ? false : null;
                    return { from_me: mine };
                })"""
            )
        except Exception:
            return []
        return [{"from_me": r.get("from_me")} for r in (rows or [])]

    # ---- 对外接口

    def friends(self, ctx: Any) -> list[dict[str, Any]]:
        """会话列表：reload 一次触发 getGeekFriendList，等它回来（收到即 break）。

        不「先挂着等推送」：推不推不可控，没有新消息时一次都不来；reload 首帧约 0.7s 是最快路径。
        """
        page = self.chat_page(ctx)
        # reload 前必须换成真正解析正文的 handler（chat_page() 里那次只记账不入队），
        # 否则刷新回来的 getGeekFriendList 被丢掉，每次都报「没拿到会话列表」。
        self._catch(page, KEY_FRIENDS, self._on_friends)
        self._reset_signals(KEY_FRIENDS)
        self._friends_raw.clear()
        self._friends_order = []
        try:
            page.reload(wait_until="domcontentloaded", timeout=45_000)
        except Exception as exc:
            # reload 被页面自身跳转打断时再试一次（等待循环靠 _drained 记账，不空等）。
            page.wait_for_timeout(WAIT_TICK_MS)
            try:
                page.reload(wait_until="domcontentloaded", timeout=45_000)
            except Exception as exc2:
                self.log("warn", f"刷新聊天页失败：{str(exc2).splitlines()[0]}")
                _ = exc
        got = self._wait_friends(page, FRIENDS_RELOAD_WAIT_S)
        if not got:
            self.log("warn", "刷新后仍未拿到会话列表接口")
        items = self._friends_out(page)
        self.log("info", f"会话列表已刷新：{len(items)} 条")
        return items

    def _friend_label(self, uid: str) -> str:
        """日志里怎么称呼一条会话：优先 HR 姓名，其次公司名，最后 uid（数字串说明不了是哪位 Boss）。"""
        raw = self._friends_raw.get(uid) or {}
        name = str(raw.get("name") or "").strip()
        brand = str(raw.get("brandName") or "").strip()
        if name and brand:
            return f"{name}（{brand}）"
        return name or brand or f"uid={uid}"

    def _wait_friends(self, page: Any, timeout_s: float) -> bool:
        """等 getGeekFriendList 填进 _friends_order，返回是否拿到。

        响应已处理就立刻返回：handler 跑过仍为空说明解析不出列表，空转到超时只是多等几秒。
        """
        t0 = time.time()
        _n_drain = 0
        while time.time() - t0 < timeout_s:
            _n_drain += self._drain(KEY_FRIENDS)
            if self._friends_order:
                return True
            if _n_drain > 0:
                return False
            page.wait_for_timeout(WAIT_TICK_MS)
        return bool(self._friends_order)

    def _friends_out(self, page: Any) -> list[dict[str, Any]]:
        if not self._friends_order:
            raise ChatError(
                "没拿到 Boss 会话列表：可能未登录，或 Boss 接口结构已变化（详见日志）"
            )
        items = [normalize_friend(self._friends_raw[u]) for u in self._friends_order]
        return [
            {
                "uid": f["uid"],
                "name": f["name"],
                "company": f["brand"] or None,
                "title": f["title"] or None,
                "last_msg": f["last_msg"] or None,
                "last_time": f["last_time"] or None,
                # 接口路径带 `lastTS`（毫秒）：会话列表靠它判新旧（用户 m01539）。
                "last_ts": self._int_or_zero(f["last_ts"]) or None,
                "unread": f["unread"],
                # 最后一条的归属与送达态：前端据此给副行上色（用户 m01427）。
                "last_from_me": f["last_from_me"],
                "last_status": f["last_status"],
                # 岗位精确标识（`encryptJobId`）。抓取侧入库的 `job_queue.job_id`
                # 就是 `boss:<encryptJobId>`，Rust 拿它一对一命中。以前这里把它丢掉、
                # 改用公司名猜，同一家公司多个岗位必然猜错（用户 m00720）。
                "encrypt_job_id": f["encrypt_job_id"] or None,
                "avatar": f["avatar"] or None,
            }
            for f in items
        ]

    def ensure(self, ctx: Any, job_id: str) -> dict[str, Any]:
        """在未打过招呼的岗位上建会话，返回真实 uid：打开岗位详情 → 点「立即沟通」→ 页面自己跳到聊天页。

        跳转 URL 的 id 参数就是新会话 uid（与 getBossData/historyMsg 的 bossId 一致），点完就地读 URL。
        只建会话，不发任何消息。
        """
        job = str(job_id or "").strip()
        if job.startswith("boss:"):
            job = job[len("boss:"):]
        if not job:
            raise ChatError("缺少 jobId，无法建立会话")

        page = self.chat_page(ctx)
        url = JOB_DETAIL_URL.format(job_id=job)
        self.log("info", f"打开岗位详情页建立会话：{job}")
        self._goto(page, url, "岗位详情页")
        # domcontentloaded 时按钮还没被前端框架挂上，先等选择器出现再点。
        try:
            page.wait_for_selector(SEL_START_CHAT, timeout=15_000)
        except Exception as exc:
            # 岗位已关闭/已投递时页面确实没有这个按钮，这不是脚本故障。
            raise ChatError(
                "岗位页没有「立即沟通」按钮（职位可能已关闭，或你已与该 Boss 建立过会话）"
            ) from exc
        page.locator(SEL_START_CHAT).first.click(timeout=10_000)

        # 等页面自己跳到聊天页，不轮询 DOM，只看 URL。
        t0 = time.time()
        while time.time() - t0 < ENSURE_WAIT_S:
            if "/web/geek/chat" in (page.url or ""):
                break
            page.wait_for_timeout(WAIT_TICK_MS)
        cur = page.url or ""
        if "/web/geek/chat" not in cur:
            raise ChatError("点了「立即沟通」但页面没有进入聊天页（可能触发了验证或风控）")

        uid = _query_param(cur, "id")
        if not uid:
            raise ChatError("聊天页地址里没有会话 id，无法定位刚建立的会话")
        # 刚建好会话的这条页就是聊天页本身，登记下来供后续 messages()/send() 复用。
        self._page = page
        self._catch(page, KEY_FRIENDS, self._on_friends)
        self._catch(page, KEY_HISTORY, self._on_history)
        self._catch(page, KEY_ENTER, self._on_enter)
        self.log("info", f"会话已建立 uid={uid}")
        return {"uid": uid, "job_id": job, "url": cur}

    def job_detail(self, ctx: Any, job_id: str) -> dict[str, Any]:
        """按岗位加密 id 把 JD 正文读回来。
        只读，不发任何消息，也不改岗位状态——补抓的入库与状态由 Rust 命令层决定。
        """
        job = str(job_id or "").strip()
        if job.startswith("boss:"):
            job = job[len("boss:"):]
        if not job:
            raise ChatError("缺少岗位 id，无法读取岗位详情")

        url = JOB_DETAIL_URL.format(job_id=job)
        self.log("info", f"读取岗位详情：{job}")
        try:
            resp = ctx.request.get(url, timeout=JOB_DETAIL_TIMEOUT_MS)
        except Exception as exc:
            if _browser_gone(exc):
                raise ChatError(
                    "读取岗位详情失败：Boss 浏览器已关闭或连接断了。"
                    "先点右上角「扫码登录」把浏览器拉起来，再点一次。"
                ) from exc
            raise ChatError(f"读取岗位详情失败：{exc}") from exc

        if resp.status != 200:
            raise ChatError(f"岗位详情页打不开（HTTP {resp.status}），职位可能已关闭")
        page_html = resp.text()
        sec = _job_sec_html(page_html)
        jd = _html_text(sec)
        if len(jd) < 20:
            # 被风控时返回的是验证页/空壳：同样 HTTP 200，但拿不到 .job-sec-text。
            raise ChatError("岗位详情页没有读到 JD（职位可能已关闭，或页面被要求验证）")
        title_hit = RE_JOB_TITLE.search(page_html)
        salary_hit = RE_JOB_SALARY.search(page_html)
        company_hit = RE_JOB_COMPANY.search(page_html)
        self.log("info", f"岗位详情已读回：{_html_text(title_hit.group(1)) if title_hit else job}")
        return {
            "job_id": job,
            "title": _html_text(title_hit.group(1)) if title_hit else "",
            "salary": _html_text(salary_hit.group(1)) if salary_hit else "",
            "company": _html_text(company_hit.group(1)) if company_hit else "",
            "jd_text": jd,
            "url": url,
        }

    def company_jobs(self, ctx: Any, company: str) -> dict[str, Any]:
        """按公司名列在招岗位（只读：不落库、不投递）；返回 {company, matched, jobs}。"""
        want = str(company or "").strip()
        if not want:
            raise ChatError("缺少公司名，填一个再搜")
        self.log("info", f"搜索公司：{want}")

        rows: list[dict[str, Any]] = []
        seen: set[str] = set()
        hits: list[dict[str, Any]] = []
        matched = "none"
        for page in range(1, COMPANY_SEARCH_MAX_PAGES + 1):
            data = self._search_page(ctx, want, page)
            batch = data.get("jobList")
            if not isinstance(batch, list):
                batch = []
            for row in batch:
                if not isinstance(row, dict):
                    continue
                enc = str(row.get("encryptJobId") or "").strip()
                if not enc or enc in seen:
                    continue
                seen.add(enc)
                rows.append(row)
            matched, hits = match_company_rows(rows, want)
            # 同名公司的岗位可能跨页，hasMore 为真时继续翻；包含匹配同理。
            if not data.get("hasMore") or not batch:
                break
            if len(rows) >= COMPANY_JOBS_CAP * 3:
                break
            time.sleep(COMPANY_SEARCH_GAP_S)

        jobs = [row_to_company_job(r) for r in hits][:COMPANY_JOBS_CAP]
        if not jobs:
            self.log("warn", f"公司「{want}」没搜到同名岗位（接口返回 {len(rows)} 条）")
        else:
            kind = "同名" if matched == "exact" else "名称包含"
            self.log("info", f"公司「{want}」命中 {len(jobs)} 个岗位（{kind}）")
        return {"company": want, "matched": matched, "jobs": jobs}

    def _search_page(self, ctx: Any, company: str, page: int) -> dict[str, Any]:
        """取公司搜索结果的一页；网络与风控错误都翻译成用户能懂的话。"""
        q = quote(company)
        url = COMPANY_SEARCH_URL.format(
            query=q, page=page, size=COMPANY_SEARCH_PAGE_SIZE
        )
        try:
            resp = ctx.request.get(
                url,
                headers={"referer": COMPANY_SEARCH_REFERER.format(query=q)},
                timeout=COMPANY_SEARCH_TIMEOUT_MS,
            )
        except Exception as exc:
            if _browser_gone(exc):
                raise ChatError(
                    "搜索失败：Boss 浏览器已关闭或连接断了。"
                    "先点右上角「扫码登录」把浏览器拉起来，再搜一次。"
                ) from exc
            raise ChatError(f"搜索失败：{exc}") from exc
        if resp.status != 200:
            raise ChatError(f"搜索接口返回 HTTP {resp.status}，稍后再试")
        try:
            body = resp.json()
        except Exception as exc:
            raise ChatError(
                "搜索接口返回的不是 JSON：可能被要求验证，先到浏览器里手动过一次"
            ) from exc
        code = body.get("code")
        if code not in (0, None):
            msg = str(body.get("message") or "稍后再试")
            raise ChatError(f"搜索被拦下（code={code}）：{msg}")
        data = body.get("zpData")
        if not isinstance(data, dict):
            raise ChatError(
                "搜索接口没有返回结果：可能被要求验证，先到浏览器里手动过一次"
            )
        return data

    def messages(self, ctx: Any, uid: str) -> list[dict[str, Any]]:
        """与某个 HR 的历史消息：点开会话触发 historyMsg，等它回来（收到即 break）。

        先挂着等推送不可控（没推送就白等），直接点开是确定的动作。
        """
        page = self.chat_page(ctx)
        who = self._friend_label(uid)
        self.log("info", f"打开会话：{who}")
        # 丢掉上一次会话的信号与计数：historyMsg 响应里没有 uid，残留的旧响应会被当成本条正文。
        self._msgs_raw.pop(uid, None)
        friend = self._friends_raw.get(uid)
        if friend is None:
            self.friends(ctx)
            friend = self._friends_raw.get(uid)
        if friend is None:
            # 查不到不等于错：ensure() 刚建的会话可能还没进 getGeekFriendList，交给 _open_conversation 判。
            friend = {}
        self._reset_signals(KEY_HISTORY)
        # ensure() 刚建的会话可能还没进 _friends_raw：页面已停在聊天页，不用再点，
        # 直接挂监听等 historyMsg 回来。
        if not self._open_conversation(page, friend, uid):
            if not _on_chat_page(page):
                raise ChatError(
                    "在 Boss 会话列表里找不到这条会话（会话列表可能未加载成功，点「刷新」重试）"
                )
            self._catch(page, KEY_HISTORY, self._history_handler(uid))
            self._catch(page, KEY_ENTER, self._on_enter)
            if uid not in self._msgs_raw:
                # 页面自己那次 historyMsg 多半在挂监听前已回来，带 id 重开会话逼它再发一遍。
                self._goto(page, f"{CHAT_URL}?id={uid}", "Boss 会话页")
                self._catch(page, KEY_HISTORY, self._history_handler(uid))
                self._catch(page, KEY_ENTER, self._on_enter)
        got = self._wait_messages(page, uid, MESSAGES_REOPEN_WAIT_S)
        raw = self._msgs_raw.get(uid)
        if raw is None:
            self.log("warn", f"历史消息接口未返回（got={got}），该会话消息为空")
            return []
        self._note_me(raw, uid)
        msgs = [normalize_message(m, self._my_id) for m in raw]
        msgs = merge_dom_status(msgs, self._dom_messages(page))
        out = strip_internal(msgs)
        self.log("info", f"会话消息 {len(out)} 条：{who}")
        return out

    def _wait_messages(self, page: Any, uid: str, timeout_s: float) -> bool:
        """等 historyMsg 填进 _msgs_raw[uid]；已处理过但没填进 = 解析不出，立刻失败不空转。

        提前返回只看 KEY_HISTORY：geekEnter 先回，计入会让本函数在 0.08s 误判无消息。
        """
        t0 = time.time()
        _n_drain = 0
        while time.time() - t0 < timeout_s:
            _n_drain += self._drain(KEY_HISTORY)
            # enter 只负责补 myId，与「本条会话的消息到没到」无关
            self._drain(KEY_ENTER)
            if uid in self._msgs_raw:
                return True
            if _n_drain > 0:
                return False
            page.wait_for_timeout(WAIT_TICK_MS)
        return uid in self._msgs_raw

    def send(self, ctx: Any, uid: str, text: str) -> str:
        """给某个 HR 发一条消息（DOM 输入 + 点发送，和真人操作一致）。返回实际发出的文本。"""
        text = (text or "").strip()
        if not text:
            raise ChatError("消息内容为空")
        if len(text) > 1000:
            text = text[:1000]
        page = self.chat_page(ctx)
        self.log("info", f"发送消息给 {self._friend_label(uid)}：{text[:20]}")
        friend = self._friends_raw.get(uid)
        if friend is None:
            self.friends(ctx)
            friend = self._friends_raw.get(uid)
        if friend is None:
            # 同 messages()：ensure() 刚建好的会话可能不在列表里，页面已在聊天页就直接发。
            if not _on_chat_page(page):
                raise ChatError(
                    "在 Boss 会话列表里找不到这条会话（会话列表可能未加载成功，点「刷新」重试）"
                )
            friend = {}
        # 会话列表是虚拟滚动（约 40 行 vs 接口 100 条）：_open_conversation 找不到行时什么也不点，
        # 交给下面按 uid 直接打开，不依赖会话行渲染（否则只会白等 TimeoutError）。
        opened = self._open_conversation(page, friend, uid)
        # 输入框已可输入 = 会话本来就开着（ensure() 刚建好的那条就是），不必再导航打断它。
        if not opened and not _input_ready(page) and uid:
            self.log("info", f"会话行没点中，按 uid 直接打开：{uid}")
            self._goto(page, f"{CHAT_URL}?id={uid}", "Boss 会话页")
        # 输入框是 contenteditable div：点聚焦 → 键盘输入（受控组件只认真实按键）→ 清残留草稿。
        box = page.locator(SEL_INPUT).first
        try:
            box.wait_for(state="visible", timeout=15_000)
        except Exception as exc:
            if _on_chat_page(page):
                self.log("warn", f"聊天页里没有 {SEL_INPUT}（uid={uid}），页面结构可能已变")
            raise ChatError(
                "Boss 聊天页没有出现输入框（这条会话可能打不开，或页面结构已变），消息没有发出"
            ) from exc
        box.click()
        page.wait_for_timeout(120)
        page.keyboard.press("Control+A")
        page.keyboard.press("Backspace")
        page.keyboard.type(text, delay=15)
        page.wait_for_timeout(300)
        if not self._input_text(page).strip():
            raise ChatError("消息没有输入到聊天框（Boss 输入框可能没加载好），请重试")
        try:
            page.locator(SEL_SEND).first.click(timeout=8_000)
        except Exception:
            page.keyboard.press("Enter")
        # 等输入框被清空（= 前端已接单）
        self._poll(
            page,
            "!document.querySelector('#chat-input')"
            " || !document.querySelector('#chat-input').innerText.trim()",
            timeout_ms=1500,
        )
        if self._input_text(page).strip():
            raise ChatError("消息没有发出去（输入框内容还在），可能是账号被限制或网络异常")
        self._msgs_raw.pop(uid, None)
        self.log("info", f"已发送消息给 {self._friend_label(uid)}：{text[:40]}")
        return text

    def resumes(self, ctx: Any, uid: str | None = None) -> list[dict[str, Any]]:
        """当前账号可发送的简历列表。"""
        page = self.chat_page(ctx)
        rows: list[dict[str, Any]] = []

        def _on_resume(raw: str) -> None:
            import json

            data = json.loads(raw)
            zp = data.get("zpData") or {}
            for r in zp.get("resumeList") or zp.get("list") or []:
                rows.append(
                    {
                        "resume_id": str(r.get("resumeId") or r.get("id") or ""),
                        "name": r.get("resumeName") or r.get("name") or "我的简历",
                        "updated_at": r.get("updateTime") or r.get("modifiedTime"),
                    }
                )

        self._catch(page, KEY_RESUME, _on_resume)
        # 打开简历面板才会触发这个接口：先进任意会话，再点「发送简历」
        if uid and uid in self._friends_raw:
            try:
                self._open_conversation(page, self._friends_raw[uid], uid)
                page.locator(".btn-send-resume, .toolbar-resume, [class*='resume']").first.click(
                    timeout=5_000
                )
            except Exception:
                pass
        t0 = time.time()
        while time.time() - t0 < 8.0:
            self._drain(KEY_RESUME)
            if rows:
                break
            page.wait_for_timeout(200)
        return rows

    def send_resume(self, ctx: Any, uid: str, resume_id: str) -> bool:
        """发送一份简历。走 DOM 选择列表里的对应项，与真人操作一致。"""
        page = self.chat_page(ctx)
        friend = self._friends_raw.get(uid)
        if friend is None:
            self.friends(ctx)
            friend = self._friends_raw.get(uid)
        if friend is None:
            raise ChatError("在 Boss 会话列表里找不到这条会话（尚未与该 Boss 打过招呼）")
        self._open_conversation(page, friend, uid)
        try:
            page.locator(".btn-send-resume, .toolbar-resume, [class*='resume']").first.click(
                timeout=8_000
            )
            page.wait_for_timeout(400)
            page.locator(f"[data-resume-id='{resume_id}'], [data-id='{resume_id}']").first.click(
                timeout=8_000
            )
        except Exception as exc:
            raise ChatError(f"发送简历失败：{type(exc).__name__}") from exc
        self.log("info", f"已发送简历给 {(friend or {}).get('name') or uid}")
        return True

    def recall(self, ctx: Any, uid: str) -> bool:
        """撤回最近一条自己发的消息：右键气泡 → 撤回。"""
        page = self.chat_page(ctx)
        friend = self._friends_raw.get(uid)
        if friend is None:
            self.friends(ctx)
            friend = self._friends_raw.get(uid)
        if friend is None:
            raise ChatError("在 Boss 会话列表里找不到这条会话（尚未与该 Boss 打过招呼）")
        self._open_conversation(page, friend, uid)
        try:
            mine = page.locator(".chat-conversation li.item-myself, .chat-conversation li.item-mine")
            last = mine.last
            last.click(button="right", timeout=8_000)
            page.wait_for_timeout(300)
            page.locator("text=撤回").first.click(timeout=5_000)
        except Exception as exc:
            raise ChatError(f"撤回失败：{type(exc).__name__}（可能已超过撤回时限）") from exc
        self.log("info", "已撤回最近一条消息")
        return True
