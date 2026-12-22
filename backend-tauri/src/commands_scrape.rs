//! 抓取命令层：前端 ↔ Python sidecar 流程的唯一入口。
//! 只做「接收参数 → 调 core 的 [`SidecarSession`] / [`crate::core::scrape`] → 错误转字符串」；会话起停、重启策略在 `core::scrape`，打分/排除/去重在 `core/sidecar/ingest.rs`，本层一行领域规则都不写。
//! 进程级互斥（`LAST_SPEC` / `RESTART_LOCK`）留在这里：它们是「进程全局」状态，`core` 不得持有 Tauri 生命周期里的状态。

use std::sync::{Arc, Mutex};

use crate::core::scoring::SCORE_MIN_DEFAULT;
use crate::core::scrape::{self, ScrapeJobSpec};
use crate::core::sidecar::ingest::IngestVerdict;
use crate::core::sidecar::protocol::{Command, Expectation};
use crate::core::sidecar::session::{
    ScrapeProgress, SessionUpdate, SidecarSession,
};
use crate::core::domain::app_config::{DEFAULT_SCORE_MODE, KEY_SCORE_MODE};
use crate::core::domain::store_ports::ConfigStore;
use crate::core::infra::llm::HttpLlmClient;

use serde::{Deserialize, Serialize};

use crate::commands_db::{store_err, store_handle, with_store, LlmState, StoreState};

/// 抓取会话句柄。
/// `Mutex<Option<...>>`：会话只在用户点「开始抓取」时创建，停止或重开时须彻底回收子进程，否则 python 会占着浏览器 profile。
pub struct ScrapeState(pub Mutex<Option<SidecarSession>>);

static LAST_SPEC: Mutex<Option<ScrapeJobSpec>> = Mutex::new(None);

// 放在静态区而不是 `ScrapeState` 里：重启判定只走一条路径（`maybe_restart`），不必同时锁被 `scrape_drain` / `scrape_progress` 高频争用的会话锁。
static RESTART_LOCK: Mutex<()> = Mutex::new(());

/// 崩溃后自动重启一次；已重启过或用户主动停止时什么都不做。返回重启后的新 pid（`Some` 表示确实重启了）。
/// 「要不要重启」的判定在 [`crate::core::scrape::plan_restart`] 里，本函数只负责执行（真起进程没法在单测里跑）。
fn maybe_restart(
    state: &ScrapeState,
    store: &tauri::State<'_, StoreState>,
    llm_snap: &Option<Arc<HttpLlmClient>>,
    code: Option<i32>,
    stderr: &str,
) -> CmdResult<Option<u32>> {
    let _serial = match RESTART_LOCK.lock() {
        Ok(g) => g,
        Err(_) => return Ok(None),
    };
    let spec = match LAST_SPEC.lock() {
        Ok(g) => g.clone(),
        Err(_) => return Ok(None),
    };
    let store = store_handle(store)?;

    let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
    let Some(session) = guard.as_mut() else {
        return Ok(None);
    };
    let old = session.progress();
    match scrape::plan_restart(&old, session.restarts(), code, stderr, spec.as_ref()) {
        scrape::RestartPlan::None => Ok(None),
        scrape::RestartPlan::GiveUp(reason) => {
            if let Ok(mut p) = session.progress_handle().lock() {
                p.finished_reason = Some(reason);
            }
            Ok(None)
        }
        scrape::RestartPlan::Restart(spec) => {
            // 先回收旧进程：崩溃时子进程已没了，但 stdin/stdout 句柄仍被 `SidecarHandle` 持有，不关掉下一次 spawn 拿不到 profile 锁。
            session.shutdown();
            let progress = session.progress_handle();
            let llm_client = scrape::llm_for_spec(&spec, llm_snap);
            match scrape::launch_session(&spec, Arc::clone(&store), llm_client) {
                Ok(mut fresh) => match scrape::restart_session(
                    &mut fresh,
                    &spec,
                    &old,
                    stderr,
                    code,
                    &progress,
                ) {
                    Ok(pid) => {
                        *session = fresh;
                        Ok(Some(pid))
                    }
                    Err(()) => Ok(None),
                },
                Err(e) => {
                    if let Ok(mut p) = progress.lock() {
                        p.running = false;
                        p.finished_reason = Some(format!("自动重启失败：{e}"));
                    }
                    Ok(None)
                }
            }
        }
    }
}

impl ScrapeState {
    pub fn empty() -> Self {
        Self(Mutex::new(None))
    }
}

/// Drop 时关停子进程：应用退出若留下 python，下次启动 patchright 会报「profile 正被使用」。
impl Drop for ScrapeState {
    fn drop(&mut self) {
        if let Ok(mut g) = self.0.lock() {
            if let Some(mut s) = g.take() {
                s.shutdown();
            }
        }
    }
}

type CmdResult<T> = Result<T, String>;

/// 关键词缺省值。放在命令层而不是 core：这是**界面默认值**，不是领域规则。
const DEFAULT_KEYWORDS: [&str; 3] = ["Java", "Spring Cloud", "后端开发"];

/// 解析 sidecar 目录：exe 同级优先，其次仓库开发树。
fn resolve_script_dir(exe_dir: Option<std::path::PathBuf>) -> CmdResult<std::path::PathBuf> {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    scrape::resolve_script_dir(exe_dir, &manifest)
}

/// 取可执行文件所在目录（打包态 sidecar 与 exe 同级）。
fn exe_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

// ---------- 前端结构（契约真源，见 AGENTS.md 3.1） ----------

/// `scrape_start` 的入参。
/// **`alias` 不能删**：前端发驼峰（`minScore` / `maxJd`），serde 对未知字段不报错——少了 alias 门槛会被静默丢弃。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ScrapeArgs {
    pub platform: Option<String>,
    pub keywords: Option<Vec<String>>,
    #[serde(default, alias = "maxJd")]
    pub max_jd: Option<u32>,
    #[serde(default, alias = "minScore")]
    pub min_score: Option<u8>,
    /// 界面「按求职期望搜索」开关。开启时用账号里配置的期望职位名替换本次搜索词。
    #[serde(default, alias = "useExpectations")]
    pub use_expectations: Option<bool>,
}

/// `scrape_start` 的回执。
#[derive(Debug, Serialize)]
pub struct ScrapeReply {
    pub pid: u32,
    pub min_score: u8,
    pub keywords: Vec<String>,
    pub max_jd: Option<u32>,
}

/// `scrape_progress` 的回执（前端轮询）。
#[derive(Debug, Serialize)]
pub struct ProgressReply {
    pub scraped: u32,
    pub inserted: u32,
    pub duplicates: u32,
    pub below_threshold: u32,
    pub rejected: u32,
    pub login_state: String,
    pub last_log: Option<String>,
    pub last_title: Option<String>,
    pub running: bool,
    pub finished_reason: Option<String>,
}

impl From<ScrapeProgress> for ProgressReply {
    fn from(p: ScrapeProgress) -> Self {
        Self {
            scraped: p.scraped,
            inserted: p.inserted,
            duplicates: p.duplicates,
            below_threshold: p.below_threshold,
            rejected: p.rejected,
            login_state: p.login_state,
            last_log: p.last_log,
            last_title: p.last_title,
            running: p.running,
            finished_reason: p.finished_reason,
        }
    }
}

/// `scrape_drain` 的单条增量（前端按 `kind` 分发）。
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateReply {
    Job {
        summary: String,
        accepted: bool,
        score: Option<u8>,
    },
    Log {
        level: String,
        msg: String,
    },
    Login {
        state: String,
        msg: String,
    },
    /// 抓取因安全验证（风控）停止；界面提示手动过验证后点恢复
    Risk {
        platform: String,
        reason: String,
        url: String,
    },
    /// 无法解析的行（通常是 Python traceback 混进了 stdout）
    Malformed {
        line: String,
    },
    Exited {
        code: Option<i32>,
    },
    /// 崩溃后已自动重启，`pid` 是新进程
    Restarted {
        pid: u32,
    },
}

/// 把 core 的增量翻成前端结构。纯函数，可在无 Tauri 环境下核对口径。
pub fn to_update_reply(u: SessionUpdate) -> UpdateReply {
    match u {
        SessionUpdate::Job { verdict, summary } => {
            // 只有 Accepted 才有分数；被否决/未达门槛的分数没有展示意义
            let score = match &verdict {
                IngestVerdict::Accepted(d) => Some(d.score),
                _ => None,
            };
            UpdateReply::Job {
                summary,
                accepted: score.is_some(),
                score,
            }
        }
        SessionUpdate::Log { level, msg } => {
            // 环形缓冲在 `core::sidecar::session` 收帧时已写入（空闲态也要可见），这里只负责把增量回给前端，不再重复 push。
            UpdateReply::Log { level, msg }
        }
        SessionUpdate::Login { state, msg } => UpdateReply::Login { state, msg },
        SessionUpdate::Risk { platform, reason, url } => {
            UpdateReply::Risk { platform, reason, url }
        }
        SessionUpdate::Malformed { line } => UpdateReply::Malformed { line },
        SessionUpdate::Exited { code } => UpdateReply::Exited { code },
    }
}

// ---------- 命令 ----------

/// 开始抓取。已存在会话时先彻底关停旧的，再拉新进程。
#[tauri::command]
pub fn scrape_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, ScrapeState>,
    store: tauri::State<'_, StoreState>,
    llm: tauri::State<'_, LlmState>,
    args: ScrapeArgs,
) -> CmdResult<ScrapeReply> {
    use tauri::Manager;

    let store = store_handle(&store)?;
    // 大模型客户端快照：未配置密钥时为 None，抓取照常以规则运行。
    let llm_arc = llm.0.lock().ok().and_then(|g| g.clone());
    let script_dir = resolve_script_dir(exe_dir())?;

    // C12：筛选条件持久化在 scrape_defaults，开抓时后端自己读出来快照进 spec（崩溃重启照原样重发）；映射是领域规则，在 core::scrape::filters 里。
    let defaults = crate::core::domain::app_config::collect_scrape_defaults(
        &store.config_pairs().map_err(store_err)?,
    );

    let keywords: Vec<String> = args
        .keywords
        .unwrap_or_default()
        .into_iter()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    let keywords = if keywords.is_empty() {
        DEFAULT_KEYWORDS.iter().map(|s| s.to_string()).collect()
    } else {
        keywords
    };

    // 「按求职期望搜索」：确保会话活着（复用已登录浏览器，没有就临时起一个只开浏览器的会话），
    // 向 sidecar 拉一次账号配置的期望职位名**替换**本次搜索词；严格语义——拉取失败或没配期望直接报错，静默退回手填词会让搜错无从排查。
    let keywords = if args.use_expectations.unwrap_or(false) {
        let handle = {
            let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
            scrape::ensure_session_locked(&mut guard, script_dir.clone(), Arc::clone(&store))?;
            guard
                .as_ref()
                .expect("ensure_session_locked 刚刚已保证存在")
                .handle_clone()
        };
        // 锁外等回执：期望列表要等一次网络往返，持锁等待会饿死进度轮询。
        let data = handle
            .request(&Command::ExpectationList, std::time::Duration::from_secs(30))
            .map_err(|e| format!("拉取求职期望失败：{e}"))?;
        let items: Vec<Expectation> = serde_json::from_value(
            data.get("items").cloned().unwrap_or(serde_json::Value::Null),
        )
        .map_err(|e| format!("求职期望回执解析失败：{e}"))?;
        let names: Vec<String> = items
            .into_iter()
            .map(|e| e.name.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect();
        if names.is_empty() {
            return Err("账号未配置求职期望，无法按期望搜索".to_string());
        }
        names
    } else {
        keywords
    };

    // 越界门槛直接拒绝：静默 clamp 会让「门槛 200 分却抓到一批」无法解释
    let min_score = args.min_score.unwrap_or(SCORE_MIN_DEFAULT);
    if min_score > crate::core::scoring::SCORE_MAX {
        return Err(format!(
            "分数门槛 {min_score} 超出 0-{} 范围",
            crate::core::scoring::SCORE_MAX
        ));
    }

    // 抓取链路用不用大模型由配置页「打分通道」（score_mode）决定——面板不放第二个开关，两处开关打架曾致「配置页选了 llm、抓取却全走规则」。
    let use_llm = store
        .get_config(KEY_SCORE_MODE, DEFAULT_SCORE_MODE)
        .map(|v| v.trim() == "llm")
        .map_err(store_err)?;

    let spec = ScrapeJobSpec {
        script_dir,
        platform: args.platform.clone().unwrap_or_else(|| "boss".to_string()),
        keywords: keywords.clone(),
        max_jd: args.max_jd.unwrap_or(0),
        min_score,
        filters: scrape::filters_from_defaults(&defaults),
        rules: scrape::exclude_rules_from_defaults(&defaults),
        use_llm,
    };

    // 会话活着就**复用**：它手里已是一个登着 Boss 的浏览器，杀掉重开会把用户逼回去重新扫码。
    // 只有进程真的没了（首次/崩溃后）才拉新进程——两个 python 抢同一个浏览器 profile 会直接失败，**「复用」这一支绝不能出现第二个进程**。
    // 复用分支只在锁内「发命令」：启动新进程要等 sidecar ready（最长十几秒，期间聊天命令都等同一把锁）。
    let reused = {
        let guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
        match guard.as_ref() {
            Some(s) if s.is_alive() => {
                // 门槛 / 排除词是 Rust 侧入库口径，换一轮就要换一份。
                let mut icfg = scrape::ingest_config_for(&spec);
                icfg.llm = scrape::llm_for_spec(&spec, &llm_arc);
                s.set_ingest(icfg);
                s.send(&spec.start_command())
                    .map_err(|e| format!("发送抓取命令失败：{e}"))?;
                Some(s.pid())
            }
            _ => None,
        }
    };

    let pid = match reused {
        Some(pid) => pid,
        None => {
            let stale = {
                let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
                guard.take()
            };
            if let Some(mut old) = stale {
                old.shutdown();
            }
            let llm_client = scrape::llm_for_spec(&spec, &llm_arc);
            let mut session = scrape::launch_session(&spec, store, llm_client)?;
            let pid = session.pid();
            if let Err(e) = session.send(&spec.start_command()) {
                session.shutdown();
                return Err(format!("发送抓取命令失败：{e}"));
            }
            let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
            *guard = Some(session);
            pid
        }
    };

    // 拿一次窗口句柄让 app 保持存活；真正的进度轮询走 scrape_progress，不依赖 Tauri 事件通道是否被前端监听。
    let _ = app.get_webview_window("main");

    let max_jd = spec.max_jd;
    // 记下这次任务：崩溃重启时要照着原样再下发一遍
    if let Ok(mut g) = LAST_SPEC.lock() {
        *g = Some(spec);
    }

    Ok(ScrapeReply {
        pid,
        min_score,
        keywords,
        // `0` 在协议里表示「交给 sidecar 的默认上限」，回执按原样回显
        max_jd: if max_jd == 0 { None } else { Some(max_jd) },
    })
}

/// 请求停止抓取。sidecar 实测 0.2 s 内生效；进程随后自行退出。
#[tauri::command]
pub fn scrape_stop(state: tauri::State<'_, ScrapeState>) -> CmdResult<()> {
    let guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
    match guard.as_ref() {
        Some(s) => {
            s.stop();
            Ok(())
        }
        // 没在抓取时点停止不是错误：用户连点两次很常见
        None => Ok(()),
    }
}

/// 取进度快照。前端轮询这个，不占用抓取线程。
#[tauri::command]
pub fn scrape_progress(state: tauri::State<'_, ScrapeState>) -> ProgressReply {
    let guard = match state.0.lock() {
        Ok(g) => g,
        Err(_) => return ScrapeProgress::new().into(),
    };
    match guard.as_ref() {
        // 补齐「已退出但还没写原因」的窗口，见 core::scrape::finalize_idle_progress
        Some(s) => scrape::finalize_idle_progress(s.progress()).into(),
        // 没有会话时 running=false，前端据此显示「未在抓取」
        None => ScrapeProgress::new().into(),
    }
}

/// 取走自上次调用以来的全部增量（最多 `limit` 条，避免一次拉爆界面）。
/// **崩溃重启挂在这里**：`Exited` 由这里冒泡给前端；若在别处（如 `scrape_progress`）重启，前端会先看到「进程已退出」再看到「还在抓」，日志与状态对不上。
#[tauri::command]
pub fn scrape_drain(
    state: tauri::State<'_, ScrapeState>,
    store: tauri::State<'_, StoreState>,
    llm: tauri::State<'_, LlmState>,
    limit: Option<u32>,
) -> Vec<UpdateReply> {
    let cap = limit.unwrap_or(50).clamp(1, 500) as usize;
    let mut out: Vec<UpdateReply> = Vec::with_capacity(cap);
    // 崩溃退出只可能出现在一批的末尾：消费线程发完 `Exited` 就收工了
    let mut crash: Option<(Option<i32>, String)> = None;
    {
        let guard = match state.0.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        let Some(s) = guard.as_ref() else {
            return Vec::new();
        };
        while out.len() < cap {
            match s.poll() {
                Some(u) => {
                    if let SessionUpdate::Exited { code } = &u {
                        crash = Some((*code, String::new()));
                    }
                    out.push(to_update_reply(u))
                }
                None => break,
            }
        }
        // 趁旧句柄还在，把 stderr 尾巴取出来：重启会替换句柄，之后就看不到了
        if let Some((_, stderr)) = crash.as_mut() {
            *stderr = s.stderr_tail();
        }
    }
    if let Some((code, stderr)) = crash {
        let llm_snap = llm.0.lock().ok().and_then(|g| g.clone());
        if let Ok(Some(pid)) = maybe_restart(&state, &store, &llm_snap, code, &stderr) {
            out.push(UpdateReply::Restarted { pid });
        }
    }
    out
}

/// 拉起扫码登录流程。登录成功后 sidecar 会回一条 `login.state`。
#[tauri::command]
pub fn login_start(
    state: tauri::State<'_, ScrapeState>,
    store: tauri::State<'_, StoreState>,
    platform: Option<String>,
) -> CmdResult<u32> {
    let platform = platform.unwrap_or_else(|| "boss".to_string());
    let script_dir = resolve_script_dir(exe_dir())?;
    let store = store_handle(&store)?;
    let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
    let pid = scrape::ensure_session_locked(&mut guard, script_dir, store)?;
    let s = guard.as_ref().expect("刚刚已保证存在");
    s.send(&Command::LoginStart { platform })
        .map_err(|e| format!("发送登录命令失败：{e}"))?;
    Ok(pid)
}

// ---------- 登录态：查 / 存 / 登出 ----------

/// `login_status` 的回执（字段对齐旧版 `web/src/api.ts` 的 `LoginSession`）。
#[derive(Debug, serde::Serialize)]
pub struct LoginStatusReply {
    pub platform: String,
    /// `logged_in` | `no_login` | `unknown`
    pub state: String,
    /// sidecar 是否在跑（决定「重新登录」按钮要不要先拉起浏览器）
    pub running: bool,
    pub message: String,
    /// 是否已把登录态存过（读 `platform_login:{platform}` 标记；旧版用以避免重复 `loginSave`）
    pub saved: bool,
}

/// 把 `session.open` 回执翻译成登录态。
/// sidecar 回 `{"logged_in": bool, "state": "logged_in"|"no_login"}`，这里只做字段归一，判定逻辑一行都不重复写。
pub fn parse_login_state(platform: &str, reply: &serde_json::Value) -> LoginStatusReply {
    let logged_in = reply
        .get("logged_in")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let raw = reply
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or(if logged_in { "logged_in" } else { "unknown" });
    let state = match raw {
        "logged_in" => "logged_in",
        "no_login" => "no_login",
        _ => {
            if logged_in {
                "logged_in"
            } else {
                "unknown"
            }
        }
    };
    LoginStatusReply {
        platform: platform.to_string(),
        state: state.to_string(),
        running: true,
        message: if logged_in {
            "已登录".to_string()
        } else {
            "尚未登录，请点「扫码登录」".to_string()
        },
        saved: false,
    }
}

/// 查当前登录态。
/// **不新增 sidecar 命令**：`SessionOpen{page:None}` 的回执已带登录态；失败时降级为 `unknown` 而不是报错——登录态查不到不该让整个页面红屏。
/// `async`：要等一条 sidecar 回执；同步命令由 Tauri 放主线程跑，几秒的查询足以让窗口在查询期间拖不动。
#[tauri::command]
pub async fn login_status(
    state: tauri::State<'_, ScrapeState>,
    store: tauri::State<'_, StoreState>,
    platform: Option<String>,
) -> CmdResult<LoginStatusReply> {
    let platform = platform.unwrap_or_else(|| scrape::DEFAULT_PLATFORM.to_string());
    let store_arc = store_handle(&store)?;
    // 标记是库内状态，与本次 sidecar 查询成败无关：两个分支都要填。
    let saved = login_marker_saved(store_arc.as_ref(), &platform);
    // 被动查询：sidecar 不在线时直接降级返回，**不 spawn、不 session.open、不拉起 Chrome**——前端 5s tick 反复调用本命令，ensure_session_locked 会形成 sidecar/Chrome 循环拉起；拉起浏览器只属于「登录 / 抓取」的主动路径。
    let handle = {
        let guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
        match guard.as_ref().map(|s| s.handle_clone()) {
            Some(h) if h.is_alive() => h,
            _ => {
                return Ok(LoginStatusReply {
                    platform,
                    state: "unknown".to_string(),
                    running: false,
                    message: "抓取进程未启动，点「扫码登录」或开始抓取后可查看登录态".to_string(),
                    saved,
                });
            }
        }
    };
    // 锁外等回执：登录态查询要 reload 一次页面，几秒钟很正常
    match crate::commands_chat::request_chat(
        &handle,
        &Command::SessionOpen {
            platform: platform.clone(),
            page: None,
        },
    ) {
        Ok(data) => {
            let mut reply = parse_login_state(&platform, &data);
            reply.saved = saved;
            // 查询结论写回 progress：session.open 回执不触发 login.state 事件，不写回的话 login-state watcher 播不出这次结果；unknown 是降级值，不得覆盖已知登录态。
            if reply.state != "unknown" {
                if let Ok(guard) = state.0.lock() {
                    if let Some(session) = guard.as_ref() {
                        if let Ok(mut p) = session.progress_handle().lock() {
                            p.login_platform = platform.clone();
                            p.login_state = reply.state.clone();
                        }
                    }
                }
            }
            Ok(reply)
        }
        Err(e) => Ok(LoginStatusReply {
            platform,
            state: "unknown".to_string(),
            running: true,
            message: format!("查询登录态失败：{e}"),
            saved,
        }),
    }
}

/// 保存登录态的回执（旧版 `loginSave` → `{ok, saved, error}`）。
#[derive(Debug, serde::Serialize)]
pub struct LoginSaveReply {
    pub ok: bool,
    pub saved: bool,
    pub error: String,
}

/// 收尾登录流程：把「已登录」这个结论落到配置表。
/// 不下发 `login.save`（sidecar 不认识该命令，回 UNKNOWN_CMD）；真正的 cookie 早已由 patchright 持久化 profile 落盘，这里只记一个可见标记供界面显示与 `logout` 清除。
pub fn login_marker_key(platform: &str) -> String {
    format!("platform_login:{platform}")
}

/// 读登录标记：`login_save` 写 `"saved"`，`logout` 清成空串，非空即视为已保存（兼容旧库遗留异值）。
/// 读失败降级 `false`：标记读不到不该让登录态查询报错。
fn login_marker_saved<S: ConfigStore>(store: &S, platform: &str) -> bool {
    store
        .get_config(&login_marker_key(platform), "")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

#[tauri::command]
pub fn login_save(
    state: tauri::State<'_, StoreState>,
    platform: Option<String>,
) -> CmdResult<LoginSaveReply> {
    let platform = platform.unwrap_or_else(|| scrape::DEFAULT_PLATFORM.to_string());
    use crate::core::domain::store_ports::ConfigStore;
    with_store(&state, |s| {
        s.set_config(&login_marker_key(&platform), Some("saved"))
            .map_err(store_err)?;
        Ok(LoginSaveReply {
            ok: true,
            saved: true,
            error: String::new(),
        })
    })
}

/// 登出：清掉登录标记 + 关掉 sidecar 持有的浏览器 profile。
/// 真正的 cookie 在 Chrome profile 里，只有关掉 sidecar 才能保证「下次打开是未登录」。
#[tauri::command]
pub fn logout(
    state: tauri::State<'_, ScrapeState>,
    store: tauri::State<'_, StoreState>,
    platform: Option<String>,
) -> CmdResult<LogoutReply> {
    let platform = platform.unwrap_or_else(|| scrape::DEFAULT_PLATFORM.to_string());
    use crate::core::domain::store_ports::ConfigStore;
    let cleared = with_store(&store, |s| {
        s.set_config(&login_marker_key(&platform), None)
            .map_err(store_err)?;
        Ok(true)
    })?;
    let closed = {
        let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
        match guard.take() {
            Some(mut s) => {
                s.shutdown();
                true
            }
            None => false,
        }
    };
    Ok(LogoutReply { ok: true, cleared, closed })
}

/// `logout` 的回执：旧版的 `{ok, cleared}`，另加 `closed` 说明是否真的关了浏览器。
#[derive(Debug, serde::Serialize)]
pub struct LogoutReply {
    pub ok: bool,
    pub cleared: bool,
    pub closed: bool,
}

/// 彻底关闭抓取进程（窗口关闭 / 手动清理用）。
#[tauri::command]
pub fn scrape_close(state: tauri::State<'_, ScrapeState>) -> CmdResult<()> {
    let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
    if let Some(mut s) = guard.take() {
        s.shutdown();
    }
    Ok(())
}

/// 只把浏览器拉起来并报告登录态，不抓岗位。
/// 界面上的「Boss 消息」与「求职期望」需要活着的 sidecar，但不该强迫用户先跑一次抓取（见 [`crate::core::scrape::ensure_session_locked`]）；回执登录态从 `scrape_progress` 的 `login_state` 读，不另起一份状态。
/// `page` 打开哪一页：`"chat"` = Boss 聊天页，省略则停在 about:blank——点开聊天页的入口都要带上它。
#[tauri::command]
pub fn session_open(
    state: tauri::State<'_, ScrapeState>,
    store: tauri::State<'_, StoreState>,
    platform: Option<String>,
    page: Option<String>,
) -> CmdResult<u32> {
    let platform = platform.unwrap_or_else(|| "boss".to_string());
    let script_dir = resolve_script_dir(exe_dir())?;
    let store = store_handle(&store)?;
    let mut guard = state.0.lock().map_err(|_| "抓取锁已中毒".to_string())?;
    let pid = scrape::ensure_session_locked(&mut guard, script_dir, store)?;
    guard
        .as_ref()
        .expect("刚刚已保证存在")
        .send(&Command::SessionOpen { platform, page })
        .map_err(|e| format!("发送启动浏览器命令失败：{e}"))?;
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::domain::job::Job;
    use crate::core::sidecar::ingest::IngestDetail;
    use crate::core::scrape::{finalize_idle_progress, FALLBACK_STOP_REASON};

    #[test]
    fn rejected_verdict_has_no_score() {
        let r = to_update_reply(SessionUpdate::Job {
            verdict: IngestVerdict::Rejected {
                rule: "exclude".into(),
                reason: "外包".into(),
            },
            summary: "排除（exclude）：外包".into(),
        });
        match r {
            UpdateReply::Job {
                accepted, score, ..
            } => {
                assert!(!accepted);
                assert_eq!(score, None);
            }
            other => panic!("实际 {other:?}"),
        }
    }

    #[test]
    fn accepted_verdict_carries_score() {
        let job = Job {
            job_id: "boss:1".into(),
            platform: "boss".into(),
            ..Default::default()
        };
        let r = to_update_reply(SessionUpdate::Job {
            verdict: IngestVerdict::Accepted(IngestDetail {
                job_id: "boss:1".into(),
                score: 82,
                reason: "技能命中".into(),
                job,
            }),
            summary: "82 分：技能命中".into(),
        });
        match r {
            UpdateReply::Job {
                accepted, score, ..
            } => {
                assert!(accepted);
                assert_eq!(score, Some(82));
            }
            other => panic!("实际 {other:?}"),
        }
    }

    #[test]
    fn progress_reply_defaults_are_idle() {
        let r: ProgressReply = ScrapeProgress::new().into();
        assert!(!r.running);
        assert_eq!(r.login_state, "unknown");
        assert_eq!(r.scraped, 0);
        assert_eq!(r.inserted, 0);
    }

    #[test]
    fn exit_update_passes_code_through() {
        let r = to_update_reply(SessionUpdate::Exited { code: Some(3) });
        match r {
            UpdateReply::Exited { code } => assert_eq!(code, Some(3)),
            other => panic!("实际 {other:?}"),
        }
    }

    /// 前端发驼峰 `minScore`；若只认蛇形，门槛会被静默丢弃（查不出来的错）。
    #[test]
    fn scrape_args_accept_camel_case_min_score() {
        let a: ScrapeArgs =
            serde_json::from_str(r#"{"keywords":["Java"],"minScore":70,"maxJd":12}"#).unwrap();
        assert_eq!(a.min_score, Some(70));
        assert_eq!(a.max_jd, Some(12));
        assert_eq!(a.keywords, Some(vec!["Java".to_string()]));

        // 蛇形（Rust 侧、脚本调用）也必须继续可用
        let b: ScrapeArgs = serde_json::from_str(r#"{"min_score":55}"#).unwrap();
        assert_eq!(b.min_score, Some(55));
        assert_eq!(b.keywords, None);
    }

    /// 抓取已结束但原因为空时，界面会既显示不出「已停止」也显示不出「已退出」。
    #[test]
    fn idle_progress_without_reason_gets_one() {
        let mut p = ScrapeProgress::new();
        p.running = false;
        let r: ProgressReply = finalize_idle_progress(p).into();
        assert_eq!(r.finished_reason.as_deref(), Some(FALLBACK_STOP_REASON));

        // 真原因必须原样保留，不能被兜底覆盖
        let mut q = ScrapeProgress::new();
        q.running = false;
        q.finished_reason = Some("已按用户请求停止".to_string());
        let r2: ProgressReply = finalize_idle_progress(q).into();
        assert_eq!(r2.finished_reason.as_deref(), Some("已按用户请求停止"));
    }

    /// 重启后计数必须接着上一次，否则界面上刚抓的几十条会「凭空消失」。
    #[test]
    fn progress_reply_survives_restart_counting() {
        let prev = ScrapeProgress {
            scraped: 12,
            inserted: 5,
            duplicates: 3,
            below_threshold: 2,
            rejected: 2,
            login_state: "logged_in".into(),
            last_title: Some("Java 后端".into()),
            running: false,
            finished_reason: Some("抓取进程异常退出，退出码 1".into()),
            ..ScrapeProgress::new()
        };
        // `adopt_progress` 需要真会话（要起 python），这里只核对搬运规则
        let mut fresh = ScrapeProgress::new();
        fresh.scraped = prev.scraped;
        fresh.inserted = prev.inserted;
        fresh.login_state = prev.login_state.clone();
        fresh.running = true;
        let r: ProgressReply = fresh.into();
        assert_eq!(r.scraped, 12);
        assert_eq!(r.inserted, 5);
        assert_eq!(r.login_state, "logged_in");
        assert!(r.running);
        assert_eq!(r.finished_reason, None, "新进程尚未结束");
    }

    // ---------- 登录标记（saved） ----------

    /// 内存配置桩：`set_config(None)` 写空串，与 SqliteStore 语义一致。
    struct MemConfig {
        values: Mutex<std::collections::HashMap<String, String>>,
        fail_reads: bool,
    }
    impl MemConfig {
        fn new() -> Self {
            Self {
                values: Mutex::new(std::collections::HashMap::new()),
                fail_reads: false,
            }
        }
    }
    impl ConfigStore for MemConfig {
        type Error = String;
        fn get_config(&self, k: &str, d: &str) -> Result<String, Self::Error> {
            if self.fail_reads {
                return Err("模拟读失败".to_string());
            }
            Ok(self
                .values
                .lock()
                .unwrap()
                .get(k)
                .cloned()
                .unwrap_or_else(|| d.to_string()))
        }
        fn set_config(&self, k: &str, v: Option<&str>) -> Result<(), Self::Error> {
            self.values
                .lock()
                .unwrap()
                .insert(k.to_string(), v.unwrap_or("").to_string());
            Ok(())
        }
        fn get_config_json(
            &self,
            _k: &str,
            d: serde_json::Value,
        ) -> Result<serde_json::Value, Self::Error> {
            Ok(d)
        }
        fn set_config_json(&self, _k: &str, _v: &serde_json::Value) -> Result<(), Self::Error> {
            Ok(())
        }
        fn bump_tokens(&self, _greet: i64, _score: i64) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// `saved` 必须读 `platform_login:{platform}` 标记：此前硬编码 false，前端永远看不出「已存过」。
    #[test]
    fn login_marker_saved_follows_save_and_logout() {
        let s = MemConfig::new();
        assert!(!login_marker_saved(&s, "boss"), "未存过必须为 false");
        s.set_config(&login_marker_key("boss"), Some("saved")).unwrap();
        assert!(login_marker_saved(&s, "boss"), "login_save 后必须为 true");
        s.set_config(&login_marker_key("boss"), None).unwrap();
        assert!(!login_marker_saved(&s, "boss"), "logout 清空串后必须为 false");
    }

    /// 标记按平台隔离；旧库遗留的非空异值同样视为已保存。
    #[test]
    fn login_marker_saved_is_per_platform_and_tolerates_legacy_values() {
        let s = MemConfig::new();
        s.set_config(&login_marker_key("boss"), Some("saved")).unwrap();
        assert!(login_marker_saved(&s, "boss"));
        assert!(!login_marker_saved(&s, "other"), "不得跨平台读标记");
        s.set_config(&login_marker_key("legacy"), Some("1")).unwrap();
        assert!(login_marker_saved(&s, "legacy"));
    }

    /// 读失败降级 false：标记读不到不该让登录态查询报错。
    #[test]
    fn login_marker_saved_degrades_to_false_on_read_error() {
        let s = MemConfig { fail_reads: true, ..MemConfig::new() };
        assert!(!login_marker_saved(&s, "boss"));
    }

    /// `parse_login_state` 只翻译 sidecar 回执；`saved` 是库内标记态，由 `login_status` 填。
    #[test]
    fn parse_login_state_leaves_saved_to_the_marker() {
        let r = parse_login_state(
            "boss",
            &serde_json::json!({"logged_in": true, "state": "logged_in"}),
        );
        assert_eq!(r.state, "logged_in");
        assert!(!r.saved, "纯翻译不碰标记");
    }
}
