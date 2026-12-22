<script setup lang="ts">
/**
 * 同屏聊天层（文件名保留：契约测试按此路径取证）。右栏常驻，点 Boss 展开且右栏让位，Esc 收起并保留 activeFriend。
 * 自动投递由 `auto-heartbeat.ts` 驱动，没有任何轮询。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';

import { autoGreetNext, autoGreetPause, autoGreetReset, autoGreetResume, autoGreetStatus } from '../api/commands/auto';
import {
  chatFriends,
  chatFriendsLocal,
  chatMessages,
  chatMessagesLocal,
  chatOpen,
  chatRecall,

  jobFetchDetail,
  chatSend,

} from '../api/commands/chat';
import { greetDraft, greetOne } from '../api/commands/greet';
import { loginAck, loginStatus, sessionOpen } from '../api/commands/scrape';
import { allowJobs, getJob, markDelivered, rejectJobs, unmarkDelivered } from '../api/commands/db';
import { getScoringSpec } from '../api/commands/shell';
import { listenLoginState, type UnlistenFn } from '../api/events';
import type { ChatMessage, Friend, GreetReply, Job } from '../api/types';
import AutoApplyBar from '../components/chat/AutoApplyBar.vue';
import ChatCompose from '../components/chat/ChatCompose.vue';
import ChatDetach from '../components/chat/ChatDetach.vue';
import ChatThread from '../components/chat/ChatThread.vue';
import FriendList from '../components/chat/FriendList.vue';
import JobDetailDrawer from '../components/JobDetailDrawer.vue';
import {
  emptyStatus,
  toggleAction,
  type AutoPhase,
} from '../lib_ui/auto-model';
import {
  BROWSER_DETACHED_NOTE,
  NOT_LOGGED_IN_NOTE,
  startHeartbeat,
  type HeartbeatTimer,
} from '../lib_ui/auto-heartbeat';
import { markJobSent } from '../lib_ui/job-live';
import { markTokensSpent } from '../lib_ui/token-ledger';
import {
  AI_DRAFT_FAIL_PREFIX,
  CHAT_RAIL_TITLE,
  CHAT_STATE_ANNOUNCE_TEXT,
  FRIENDS_EMPTY_NOTE,
  FRIENDS_FAIL_PREFIX,
  GREET_SENT_NOTE,
  MESSAGES_FAIL_PREFIX,
  MESSAGES_FRESH_NOTE,
  MESSAGES_FRESH_SHORT,
  RECALL_DONE_NOTE,
  SEND_FAIL_PREFIX,
  SESSION_BOOTING_NOTE,
  aiReplyContext,
  canSend,
  chatAreaWidth,
  closeDetach,
  createChatUi,
  detachWidth,
  filterFriends,
  isPendingFriend,
  loadPendingFriends,
  makeMessagesMemo,
  markFriendSent,
  mergeFriends,
  mergeMessages,
  OPENING_SESSION_NOTE,
  OPEN_SESSION_FAIL_PREFIX,
  savePendingFriends,
  seedLocalMsgIds,
  CHAT_ACTIVE_COMPANY_KEY,
  CHAT_ACTIVE_COMPANY_EVENT,
  isSendableFriend,
  matchFriendByCompany,
  nowText,
  pendingFriend,
  pendingJobId,
  pickFriend,
  shouldRetryWithSession,
  sortFriends,
  withPending,
} from '../lib_ui/chat-model';
import { loadReadMarks, saveReadMark, unreadSessions, type ReadMarks } from '../lib_ui/chat-read';
import { needsSession } from '../lib_ui/session';
import { isKnownState, isLoggedIn } from '../lib_ui/login-model';
import { withLoginAck } from '../lib_ui/login-broadcast';
import { peekGreetDraft, setGreetDraft, takeGreetDraft } from '../features/chat/greet-draft';
import { actionFailPrefix, actionNote, type DetailAct } from '../lib_ui/job-detail-model';
import { hasHigherOverlay } from '../lib_ui/overlay-stack';

/** 展开态上抛给 App.vue → AppShell 的 `.is-chat-open`；聊天不是页，不 emit navigate。 */
const emit = defineEmits<{
  (e: 'chat-open', open: boolean): void;
}>();

/* ---------------------------------- 会话列表 ---------------------------------- */

const friends = ref<Friend[]>([]);
/** 已读水位：Boss 的 unreadMsgCount 恒为 0，未读只能按「HR 最后发言 + 我没读过」派生。 */
const readMarks = ref<ReadMarks>(loadReadMarks());
const loadingFriends = ref(true);
const friendsError = ref('');
/** 卡片「打招呼」带来的岗位：只对该 Boss 生效，发送成功时只标记此岗位已投递。 */
const greetJob = ref<{ uid: string; jobId: string } | null>(null);
const search = ref('');

/* ---------------------------------- 展开态 ---------------------------------- */

const ui = ref(createChatUi());

/* ---------------------------------- 线程 ------------------------------------ */

const messages = ref<ChatMessage[]>([]);
const loadingMessages = ref(false);
const note = ref('');
/** `note` 语气：`bad` 红条（失败）/ `hint` 灰说明；按文案前缀判（失败提示带 `…失败：`）。 */
const noteTone = computed<'bad' | 'hint'>(() => {
  const text = note.value;
  if (text === MESSAGES_FRESH_NOTE) return 'hint';
  if (isRetryableNote(text)) return 'bad';
  if (/失败[:：]/.test(text)) return 'bad';
  return 'hint';
});
/** 顶部红条用的那句（只有真错误才占顶部）。 */
const topNote = computed(() => (noteTone.value === 'bad' ? note.value : ''));
/** 消息流末尾灰色说明条：「已是最新消息」用短句（MESSAGES_FRESH_SHORT），避免挤成两行。 */
const bottomNote = computed(() => {
  if (noteTone.value !== 'hint') return '';
  return note.value === MESSAGES_FRESH_NOTE ? MESSAGES_FRESH_SHORT : note.value;
});
/** 「已是最新消息」只在消息流末尾出现一次；列表下的瞬态提示条靠它让位（模板 `chat-note` 的 `v-if`）。 */
const freshNote = computed(() => (note.value === MESSAGES_FRESH_NOTE ? note.value : ''));
/** 第二条提示（`autoNote`，心跳/自动投递写的）：与 `note` 说的是同一件事时不再重复，只留信息更全的 `note`。 */
const extraNote = computed(() => {
  const text = autoNote.value;
  if (text === '') return '';
  if (text === note.value) return '';
  if (isSessionNote(text) && isSessionNote(note.value)) return '';
  return text;
});

/** 心跳写的这条是不是真错误（决定 auto-note 用红条还是中性条）。 */
const autoNoteBad = computed(() => {
  const text = extraNote.value;
  return text !== '' && (isSessionNote(text) || /失败[:：]/.test(text));
});

/**
 * 失败时把 Playwright 原始文案换成「能照做」的话，原文仍进日志。
 * 只认三类：导航被打断、浏览器断开、会话被报成不存在；其余照原样显示。
 */
const RETRY_READ = '读取消息失败：Boss 页面没打开（网络慢或被风控拦了一次）。再点一次这条会话即可，仍失败就点「刷新」。';
const RETRY_FRIENDS = '读取会话失败：Boss 页面没打开（网络慢或被风控拦了一次）。点「刷新」重试。';
const RETRY_SEND = '发送失败：Boss 页面没打开（网络慢或被风控拦了一次）。再点一次发送，仍失败就点「刷新」。';
function navAbortOf(text: string, fallback: string): string {
  if (/ERR_ABORTED|ERR_CONNECTION|ERR_TIMED_OUT|ERR_NETWORK_CHANGED/.test(text)) return fallback;
  if (/Target page, context or browser has been closed|has been closed|浏览器未连接/.test(text)) {
    return 'Boss 浏览器连接断了。先点右上角「扫码登录」把浏览器拉起来，再点「刷新」。';
  }
  // 拉列表失败被当成「这条会话不存在」报上来时，原文里的「可能未登录」会把人带偏。
  if (/在 Boss 会话列表里找不到这条会话/.test(text)) return fallback;
  return '';
}
/** 这条提示是否属于「重试即可」的技术失败（决定它用什么样式显示）。 */
function isRetryableNote(text: string): boolean {
  return navAbortOf(text, 'x') !== '';
}

/* -------------------------------- 打招呼草稿 --------------------------------- */

const greet = ref<GreetReply | null>(null);
const generating = ref(false);
const sendingGreet = ref(false);
const recalling = ref(false);
const sending = ref(false);
const draft = ref('');

/* -------------------------------- 自动投递 ----------------------------------- */

const autoStatus = ref(emptyStatus());
const autoSending = ref(false);
const autoBusy = ref(false);
const autoNote = ref('');
/** 自动投递成功提示：绿色、2 秒后淡出（失败提示仍然常驻，等用户处理）。 */
const autoNoteOk = ref(false);
let autoNoteTimer: ReturnType<typeof setTimeout> | null = null;

/** 状态心跳（`lib_ui/auto-heartbeat.ts`）：60~90 秒随机、只受登录限制，是本页唯一的 `auto_greet_status` 周期来源（无轮询）；完成/发消息/手动刷新调 `beat.start()` 立刻请求一次。 */
let beat: HeartbeatTimer | null = null;

/** `login-state` 的退订句柄（`subscribeLoginState`）；null = 没订阅上或已退订。 */
let unlistenLogin: UnlistenFn | null = null;
/** 组件已卸载：`subscribeLoginState` 是 await 的，回来时据此立刻退订。 */
let disposed = false;

/* 窗口宽度：--detach-w/--rail-w 由 AppShell 的 syncCanvas() 写入（canvas.ts 是唯一公式来源），本页只留只读镜像给单测与调试。 */

const innerWidth = ref(typeof window === 'undefined' ? 1440 : window.innerWidth);
const detachW = computed(() => detachWidth(innerWidth.value));
const chatW = computed(() => chatAreaWidth(innerWidth.value));

/* ---------------------------------- 派生 ------------------------------------ */

const activeFriend = computed<Friend | null>(
  () => friends.value.find((f) => f.uid === ui.value.activeFriendsUid) ?? null,
);
// 排序口径统一在这里：草稿置顶 → 最近聊天在前 → 无时间戳的最后。
const visibleFriends = computed(() => filterFriends(sortFriends(friends.value), search.value));
const talkableFriend = computed(() => activeFriend.value);
const canTalk = computed(() => talkableFriend.value !== null && isSendableFriend(talkableFriend.value));
const composeRef = ref<InstanceType<typeof ChatCompose> | null>(null);

/* ---------------------------------- 加载 ------------------------------------ */

/** 「该不该跳过远端拉取」的账本（模块级，整个页面生命周期有效）；不用 ref，不参与渲染。 */
const messagesMemo = makeMessagesMemo();

/** 界面这屏消息属于哪条会话（空串=未显示过）；与 `activeFriendsUid` 分开记：重建会话时 uid 会中途变一次。 */
const feedUid = ref('');

async function loadFriends(allowOpenSession = false): Promise<void> {
  loadingFriends.value = true;
  friendsError.value = '';
  // 刷新前持久化的占位先并进列表（追加，不重建现有行）：后端报错（浏览器未连接）时它们也必须可见。
  const pending = loadPendingFriends();
  const known = new Set(friends.value.map((f) => f.uid));
  const fresh = pending.filter((f, i) => !known.has(f.uid) && pending.findIndex((g) => g.uid === f.uid) === i);
  if (fresh.length > 0) friends.value = [...fresh, ...friends.value];
  // 本地缓存先渲染、远程按 uid 就地合并；判据「还没有任何真实会话」——打招呼占位只是本机草稿，不算内容。
  if (!friends.value.some((f) => !isPendingFriend(f))) {
    try {
      const cached = await chatFriendsLocal();
      if (cached.items.length > 0) {
        friends.value = mergeFriends(friends.value, cached.items);
      }
    } catch {
      /* 本地读失败不阻断远程加载 */
    }
  }
  try {
    let reply;
    try {
      reply = await chatFriends();
    } catch (e) {
      const text = errText(e);
      // 被动：挂载时不得拉起 sidecar/浏览器，只有用户主动操作才允许自动开会话。
      if (!allowOpenSession || !shouldRetryWithSession(text)) throw e;
      note.value = SESSION_BOOTING_NOTE;
      await sessionOpen('boss', 'chat');
      reply = await chatFriends();
    }
    // 刷新不改展开态与选中；远程行按 uid 就地改写、不整体替换（整表重建会让刷新卡顿）。
    friends.value = mergeFriends(friends.value, reply.items);
    savePendingFriends(friends.value);
    if (reply.items.length === 0 && !friends.value.some(isPendingFriend)) note.value = FRIENDS_EMPTY_NOTE;
    const uid = ui.value.activeFriendsUid;
    if (uid !== null && !friends.value.some((f) => f.uid === uid)) {
      ui.value = closeDetach(ui.value);
    }
  } catch (e) {
    friendsError.value = errText(e);
    // 浏览器未连接时 rail 已给出引导提示，不再把原始报错重复写进 note（否则两段文字叠在一起）。
    if (!needsSession(errText(e))) {
      note.value = navAbortOf(errText(e), RETRY_FRIENDS) || FRIENDS_FAIL_PREFIX + errText(e);
    }
  } finally {
    loadingFriends.value = false;
  }
}

async function loadMessages(uid: string): Promise<void> {
  loadingMessages.value = true;
  // 先展示本地持久化消息（不触发浏览器），再用远程结果增量合并。
  try {
    const local = await chatMessagesLocal(uid);
    if (ui.value.activeFriendsUid === uid && feedUid.value !== uid && local.items.length > 0) {
      messages.value = seedLocalMsgIds(local.items, messages.value);
      feedUid.value = uid;
    }
  } catch {
    /* 本地读取失败不阻断远程加载 */
  }
  // last_ts 未变 = 服务端无新消息且上次已成功拉过同样的值：直接用本地渲染，不打 historyMsg。
  // 判据与消息表是否为空无关（pick() 会先清空 messages 再读缓存，加 length>0 会让跳过分支永不成立）。
  const friend = friends.value.find((f) => f.uid === uid) ?? null;
  if (messagesMemo.shouldSkip(uid, friend?.last_ts)) {
    note.value = MESSAGES_FRESH_NOTE;
    loadingMessages.value = false;
    return;
  }
  try {
    const reply = await chatMessages(uid);
    if (ui.value.activeFriendsUid !== uid) return;
    // 远程结果按 msg_id 合并而非整体替换：乐观气泡原地保留，界面不闪。
    messages.value = seedLocalMsgIds(mergeMessages(messages.value, reply.items), messages.value);
    feedUid.value = uid;
    // 只有成功拉取才记账：失败/空结果记账会让下次误判「已最新」而漏消息。
    messagesMemo.noteFetched(uid, friend?.last_ts);
  } catch (e) {
    if (ui.value.activeFriendsUid !== uid) return;
    // uid 在 Boss 上已不存在（列表没拉到也算）：按岗位重建会话拿真 uid 再抓，不去列表里再找一遍。
    // 重建后按新 uid 再拉一次，不递归（新 uid 再落空会无限重建）。
    const rebound = await rebindDeadSession(friend, errText(e));
    if (rebound !== null) {
      ui.value = pickFriend(ui.value, rebound.uid);
      try {
        const again = await chatMessages(rebound.uid);
        if (ui.value.activeFriendsUid !== rebound.uid) return;
        messages.value = seedLocalMsgIds(mergeMessages(messages.value, again.items), messages.value);
        feedUid.value = rebound.uid;
        messagesMemo.noteFetched(rebound.uid, rebound.friend.last_ts);
        return;
      } catch (e2) {
        if (ui.value.activeFriendsUid !== rebound.uid) return;
        note.value = navAbortOf(errText(e2), RETRY_READ) || MESSAGES_FAIL_PREFIX + errText(e2);
        return;
      }
    }
    // 本地已有内容时不清屏：抓取失败不该把已展示的对话抹掉，只补一句提示。
    if (messages.value.length === 0) {
      note.value = navAbortOf(errText(e), RETRY_READ) || MESSAGES_FAIL_PREFIX + errText(e);
    }
  } finally {
    loadingMessages.value = false;
  }
}

/* ---------------------------------- 选中 ------------------------------------ */

async function pick(uid: string): Promise<void> {
  const switched = ui.value.activeFriendsUid !== uid;
  ui.value = pickFriend(ui.value, uid);
  const friend = friends.value.find((f) => f.uid === uid) ?? null;
  if (friend !== null && friend.unread > 0) friend.unread = 0;
  // 打开即已读：把水位抬到这条会话的最新时刻，红点与「[未读]」当场消失。
  if (friend !== null) {
    readMarks.value = saveReadMark(readMarks.value, friend.uid, friend.last_ts ?? 0);
  }
  if (switched) {
    messages.value = [];
    feedUid.value = '';
    greet.value = null;
    draft.value = '';
    note.value = '';
    // 占位会话在 Boss 上不存在：先真建会话拿服务端 uid，再用真 uid 继续，占位行原地换掉。
    if (friend !== null && isPendingFriend(friend)) {
      // 建会话可能要几十秒（真去 Boss 上点「立即沟通」）：不卡选中，挂「建立中」就返回，真 uid 到了再回填/顺势进入。
      void ensureSession(friend).then((realUid) => {
        // 失败提示已由 `openSessionFor` 写好，占位行留着可以再点一次。
        if (realUid === '') return;
        // 用户已经点到别处：只回填这一行的 uid，不抢选中。
        if (ui.value.activeFriendsUid !== uid) return;
        ui.value = pickFriend(ui.value, realUid);
        // 拿到真 uid 后走 loadMessages（不递归 pick：uid 没变时 switched=false 会连消息都不拉）。
        void loadMessages(realUid);
      });
      return;
    }
    await loadMessages(uid);
  }
}

/**
 * 后端报「在 Boss 会话列表里找不到这条会话」时按岗位重建会话重新拿真实 uid；只认这一句文案。
 * 返回新 uid 与换过 uid 的那一行；不是这种错误 / 没有岗位信息 / 重建失败时返回 `null`。
 */
async function rebindDeadSession(
  friend: Friend | null,
  text: string,
): Promise<{ uid: string; friend: Friend } | null> {
  if (friend === null || !/在 Boss 会话列表里找不到这条会话/.test(text)) return null;
  const jobId = friend.job_id ?? (isPendingFriend(friend) ? pendingJobId(friend) : '');
  if (jobId === '') return null;
  try {
    const reply = await chatOpen(jobId);
    const realUid = (reply.uid ?? '').trim();
    if (realUid === '') return null;
    // uid 是聊天页地址里的加密 id（与数字 uid 不是一套），远程列表认不出：打 local_only 防刷新吃掉该行，岗位 id 记下供比对。
    const rebound: Friend = { ...friend, uid: realUid, job_id: friend.job_id ?? jobId, local_only: true };
    friends.value = friends.value.map((f) => (f.uid === friend.uid ? rebound : f));
    savePendingFriends(friends.value);
    return { uid: realUid, friend: rebound };
  } catch {
    return null;
  }
}

/** 正在后台建会话的行（key 是建之前的占位 uid）；同行连点只发一次 `chat_open`（开浏览器点按钮很贵）。 */
const booting = new Map<string, Promise<string>>();

/** 建会话；同一行在飞时复用同一个 Promise，调用方可以放心 await。 */
function ensureSession(friend: Friend): Promise<string> {
  const running = booting.get(friend.uid);
  if (running !== undefined) return running;
  const task = openSessionFor(friend).finally(() => booting.delete(friend.uid));
  booting.set(friend.uid, task);
  return task;
}

/** 占位会话 → Boss 真实会话，返回真实 uid（失败返回空串并写好提示）；后端 `chat_open` 从跳转地址读 id，前端不推断。 */
async function openSessionFor(friend: Friend): Promise<string> {
  // 真实会话也带岗位 id（库里落的 job_id）：uid 失效时同一套「立即沟通」能接回来，不只占位行能建会话。
  const jobId = friend.job_id ?? (isPendingFriend(friend) ? pendingJobId(friend) : '');
  if (jobId === '') {
    note.value = '这条会话缺少岗位信息，无法在 Boss 上建立会话';
    return '';
  }
  note.value = OPENING_SESSION_NOTE;
  let realUid = '';
  try {
    const reply = await chatOpen(jobId);
    realUid = (reply.uid ?? '').trim();
  } catch (e) {
    note.value = navAbortOf(errText(e), RETRY_READ) || OPEN_SESSION_FAIL_PREFIX + errText(e);
    return '';
  }
  if (realUid === '') {
    note.value = OPEN_SESSION_FAIL_PREFIX + 'Boss 没有返回会话标识';
    return '';
  }
  // 占位行原地换成真实会话；local_only 防下一次 chat_friends 合并把该行整条删掉。
  friends.value = friends.value.map((f) =>
    f.uid === friend.uid ? { ...f, uid: realUid, job_id: f.job_id ?? jobId, local_only: true } : f,
  );
  savePendingFriends(friends.value);
  note.value = '';
  return realUid;
}

/** 收起：保留 activeFriend（A7）；再点同一位也能重开（A8）。 */
function close(): void {
  ui.value = closeDetach(ui.value);
}

/* ------------------------- Boss 列表行内操作（下沉） ------------------------- */

/** 行内「打招呼」：先选中该行再生成话术（否则会给上一行生成）；已选中时 pick 幂等，重复点安全。 */
/** 手动打招呼新增的占位 HR 可移除：从内存与持久化里同时删除；不碰后端真实会话。 */
const removableUids = computed(() => friends.value.filter(isPendingFriend).map((f) => f.uid));

function removePending(uid: string): void {
  if (!removableUids.value.includes(uid)) return;
  friends.value = friends.value.filter((f) => f.uid !== uid);
  savePendingFriends(friends.value);
  if (ui.value.activeFriendsUid === uid) ui.value = closeDetach(ui.value);
  note.value = '已移除该 Boss';
}

async function greetFor(uid: string): Promise<void> {
  if (generating.value) return;
  if (ui.value.activeFriendsUid !== uid) await pick(uid);
  // 占位行没有真 uid，chat_send 无从下手：必须等会话建完；等待期间界面已被 pick 挂上「建立中」。
  const friend = friends.value.find((f) => f.uid === uid) ?? null;
  if (friend !== null && isPendingFriend(friend) && (await ensureSession(friend)) === '') return;
  await generateGreet();
}

/* -------------------------------- 岗位详情抽屉 -------------------------------- */

/** 复用概览页的 `JobDetailDrawer`，本页只按岗位 id 取数；门槛/满分只来自 `get_scoring_spec`（C10），不写分数常量。 */
const detailJob = ref<Job | null>(null);
const detailMinScore = ref<number | null>(null);
const detailScoreMax = ref<number | null>(null);
/** 抽屉是整窗浮层，挂在 `#app-overlay-root` 上（与概览页同一条路线）。 */
const overlayRoot = ref<HTMLElement | null>(null);

/** 这一行对应的岗位 id；占位会话的岗位记在本机 localStorage（`pendingJobId`）。 */
function friendJobId(friend: Friend): string {
  return friend.job_id ?? (isPendingFriend(friend) ? pendingJobId(friend) : '');
}

/**
 * 拿岗位 id；本地没有但行自带 `encryptJobId` 时，去详情页补抓 JD 入库再返回。
 * 只由点击触发且幂等：在库岗位后端直接返回，抓回的 id 就地写回该行，不会重复补。
 */
async function ensureFriendJob(friend: Friend): Promise<string> {
  const local = friendJobId(friend);
  if (local !== '') return local;
  let enc = (friend.encrypt_job_id ?? '').trim();
  if (enc === '') {
    // 首屏来自本地缓存（chat_friends 存不下加密岗位 id），点开时向 Boss 现取一次补齐。
    const live = await chatFriends();
    const hit = live.items.find((f) => f.uid === friend.uid);
    const known = (hit?.job_id ?? '').trim();
    if (known !== '') {
      friend.job_id = known;
      return known;
    }
    enc = (hit?.encrypt_job_id ?? '').trim();
    if (enc === '') return '';
    friend.encrypt_job_id = enc;
  }
  const job = await jobFetchDetail(enc);
  friend.job_id = job.job_id;
  return job.job_id;
}

async function openFriendDetail(uid: string): Promise<void> {
  const friend = friends.value.find((f) => f.uid === uid) ?? null;
  if (friend === null) return;
  let jobId = friendJobId(friend);
  try {
    if (jobId === '') {
      note.value = '正在读取岗位详情…';
      jobId = await ensureFriendJob(friend);
      if (jobId === '') {
        note.value = '这条会话没有关联岗位，看不到岗位详情';
        return;
      }
      note.value = '';
    }
    if (detailScoreMax.value === null) {
      const spec = await getScoringSpec();
      detailScoreMax.value = spec.score_max;
      detailMinScore.value = spec.score_min_default;
    }
    const job = await getJob(jobId);
    if (job === null) {
      note.value = '这个岗位已不在库里（可能被清理过）';
      return;
    }
    detailJob.value = job;
  } catch (e) {
    note.value = `读取岗位详情失败：${errText(e)}`;
  }
}

function closeFriendDetail(): void {
  detailJob.value = null;
}

/** 抽屉底部单条动作：与概览页共用命令（载荷 `{args:{jobIds}}`）；成功只关抽屉 + 一句提示。 */
async function onFriendDetailAct(action: DetailAct, jobId: string): Promise<void> {
  if (jobId === '') return;
  const ids = [jobId];
  try {
    const hit =
      action === 'reject'
        ? await rejectJobs(ids)
        : action === 'allow'
          ? await allowJobs(ids)
          : action === 'undo-deliver'
            ? await unmarkDelivered(ids)
            : ((await markDelivered(ids)), ids.length);
    note.value = actionNote(action, hit);
    closeFriendDetail();
  } catch (e) {
    note.value = `${actionFailPrefix(action)}${errText(e)}`;
  }
}

/** 「去跟 Boss 聊」：抽屉里那一行的岗位 → 列表里同岗位的会话。 */
function onFriendDetailChat(jobId: string): void {
  closeFriendDetail();
  const hit = friends.value.find((f) => friendJobId(f) === jobId) ?? null;
  if (hit !== null) void pick(hit.uid);
}

/* ---------------------------------- 发送 ------------------------------------ */

/** 发出一条消息后，把会话列表里那一行改成「刚发过」（副行文本 + `[送达]`）。 */
function bumpRow(uid: string, text: string): void {
  friends.value = markFriendSent(friends.value, uid, text);
  // 本机新建的会话只在 localStorage 里活着，改了那一行要顺手落盘，否则刷新回到旧文案。
  savePendingFriends(friends.value);
}

async function send(): Promise<void> {
  const friend = talkableFriend.value;
  if (friend === null || !canSend(draft.value, sending.value)) return;
  const text = draft.value.trim();
  sending.value = true;
  // 岗位 id 只在发给「卡片打招呼的那位 Boss」时带上（后端据此标记已投递）；在 try 外算，重建重发沿用同一值。
  const jobId = greetJob.value !== null && greetJob.value.uid === friend.uid ? greetJob.value.jobId : null;
  try {
    // 发送前验证登录态；sidecar 未启动时 loginStatus 抛错也视为「浏览器未连接」。
    const st = await loginStatus('boss').catch(() => ({ state: 'unknown' as const }));
    if (st.state !== 'logged_in') {
      note.value = '浏览器未连接：请先登录';
      return;
    }
    const reply = await chatSend(friend.uid, text, jobId);
    const outgoing = String(reply.text ?? '') !== '' ? String(reply.text) : text;
    messages.value = seedLocalMsgIds([
      ...messages.value,
      { sender: 'me', content: outgoing, time: nowText(), msg_id: '', recalled: false },
    ], messages.value);
    draft.value = '';
    note.value = '消息已发送';
    bumpRow(friend.uid, outgoing);
    // 已用掉这次岗位标记：之后再发给同一 Boss 不得重复标记。
    if (jobId !== null) greetJob.value = null;
    // 发完消息主动请求一次自动投递状态（不计入 60~90 秒的心跳节拍）。
    if (beat !== null) void beat.start();
  } catch (e) {
    const text = errText(e);
    const moved = await rebindDeadSession(friend, text);
    if (moved !== null) {
      // 会话 uid 变了：换到新 uid 再重发一次（jobId 沿用本次算出的值，重走 send() 会丢岗位标记）。
      ui.value = pickFriend(ui.value, moved.uid);
      try {
        const reply = await chatSend(moved.uid, text, jobId);
        const outgoing = String(reply.text ?? '') !== '' ? String(reply.text) : text;
        messages.value = seedLocalMsgIds([
          ...messages.value,
          { sender: 'me', content: outgoing, time: nowText(), msg_id: '', recalled: false },
        ], messages.value);
        draft.value = '';
        note.value = '消息已发送';
        bumpRow(moved.uid, outgoing);
        if (jobId !== null) greetJob.value = null;
        if (beat !== null) void beat.start();
        return;
      } catch (e2) {
        const t2 = errText(e2);
        note.value = navAbortOf(t2, RETRY_SEND) || SEND_FAIL_PREFIX + t2;
        return;
      }
    }
    note.value = navAbortOf(text, RETRY_SEND) || SEND_FAIL_PREFIX + text;
  } finally {
    sending.value = false;
  }
}

async function sendGreet(): Promise<void> {
  const friend = talkableFriend.value;
  const g = greet.value;
  if (friend === null || g === null) return;
  const text = g.text.trim();
  if (text === '') return;
  sendingGreet.value = true;
  // 岗位 id 两个来源：概览页卡片打招呼记在 greetJob（占位行无 job_id），已有会话用 friend.job_id。
  const jobId =
    greetJob.value !== null && greetJob.value.uid === friend.uid
      ? greetJob.value.jobId
      : (friend.job_id ?? null);
  try {
    // 带上岗位 id：后端发成功后顺带标「已投递」，否则这条岗位还留在未投递里。
    await greetOne(friend.uid, text, jobId);
    messages.value = seedLocalMsgIds([
      ...messages.value,
      { sender: 'me', content: text, time: nowText(), msg_id: '', recalled: false },
    ], messages.value);
    greet.value = null;
    // 打招呼成功即把对方挂进 Boss 列表：占位会话（无后端会话）此时才真正入列。
    if (isPendingFriend(friend)) {
      friends.value = withPending(
        friends.value.filter((f) => f.uid !== friend.uid),
        friend,
      );
      savePendingFriends(friends.value);
    }
    // 打招呼也是发消息：同样让那一行立刻显示 `[送达]`（否则只有右边对话有气泡）。
    bumpRow(friend.uid, text);
    // 这次岗位标记已经用掉：之后再对同一 Boss 发消息不得重复标记。
    if (jobId !== null) greetJob.value = null;
    note.value = GREET_SENT_NOTE;
  } catch (e) {
    note.value = `发送失败：${errText(e)}`;
  } finally {
    sendingGreet.value = false;
  }
}

/**
 * 生成打招呼话术；`reply` 非空时按 HR 回复生成。
 * JD 由后端按岗位 id 取（优先 greetJob，否则会话自身 job_id），两者皆无则不带 JD——不按公司名翻库（同公司多岗位必挑错）。
 */
async function generateGreet(reply = ''): Promise<void> {
  const friend = talkableFriend.value;
  if (friend === null || generating.value) return;
  generating.value = true;
  try {
    greet.value = await greetDraft({
      // 没有本地岗位时先补抓一次 JD：空 JD 写出的话术必然不对。
      jobId:
        greetJob.value?.uid === friend.uid ? greetJob.value.jobId : await ensureFriendJob(friend),
      title: friend.title,
      company: friend.company,
      salary: '',
      experience: '',
      jd: '',
      reply,
    });
    // 这次生成花了 token：让概览把累计重读一遍（顶栏读数当场跳一下）。
    markTokensSpent();
  } catch (e) {
    note.value = `生成打招呼失败：${errText(e)}`;
  } finally {
    generating.value = false;
  }
}

/** 「重新生成」：同一份入参再调一次。 */
function regenerateGreet(): void {
  void generateGreet();
}

/** 当前 Boss 最近一条 HR 消息（`sender === 'hr'`）。没有或已撤回返回空串。 */
const lastHrMessage = computed<string>(() => {
  // ?? [] 兜住 undefined：ChatDetach 测试可能不传 messages（曾因抛错污染测试输出）。
  const list = messages.value ?? [];
  for (let i = list.length - 1; i >= 0; i -= 1) {
    const m = list[i];
    if (m === undefined) continue;
    if (m.sender !== 'hr' || m.recalled) continue;
    const text = m.content.trim();
    if (text !== '') return text;
  }
  return '';
});

/** 「生成回复」：把 HR 的原话一起交给后端，提示词据此接话。 */
function generateReply(): void {
  const reply = lastHrMessage.value;
  if (reply === '') {
    note.value = '还没有 HR 的回复可以接，先等对方说话';
    return;
  }
  void generateGreet(reply);
}

/**
 * 输入框上方「AI 生成」：句子直接落进输入框，不另开草稿框（右栏「生成回复」留在草稿框等确认）。
 * 提示词：Boss 回复走 `aiReplyContext` 的 reply 字段；JD 与技能由后端取，前端不碰。
 */
async function generateAiDraft(): Promise<void> {
  const friend = talkableFriend.value;
  if (friend === null || generating.value) return;
  generating.value = true;
  try {
    const reply = await greetDraft({
      jobId:
        greetJob.value?.uid === friend.uid ? greetJob.value.jobId : await ensureFriendJob(friend),
      title: friend.title,
      company: friend.company,
      salary: '',
      experience: '',
      jd: '',
      reply: aiReplyContext(messages.value ?? []),
    });
    markTokensSpent();
    const text = reply.text.trim();
    if (text === '') {
      // 规则兜底与模型都可能给出空串：不把空内容塞进输入框，也不清掉用户已打的字。
      note.value = AI_DRAFT_FAIL_PREFIX + (reply.note || '模型没有返回内容');
      return;
    }
    draft.value = text;
    // 回执里的降级原因照实说：走的是规则话术时用户要知道。
    if (reply.note !== '') note.value = reply.note;
    composeRef.value?.focus();
  } catch (e) {
    note.value = AI_DRAFT_FAIL_PREFIX + errText(e);
  } finally {
    generating.value = false;
  }
}

async function recall(): Promise<void> {
  const friend = talkableFriend.value;
  if (friend === null || recalling.value) return;
  recalling.value = true;
  try {
    await chatRecall(friend.uid);
    note.value = RECALL_DONE_NOTE;
    await loadMessages(friend.uid);
  } catch (e) {
    note.value = `撤回失败：${errText(e)}`;
  } finally {
    recalling.value = false;
  }
}

/* -------------------------------- 打招呼链路 --------------------------------- */

/** 「放到输入框再改」：草稿搬进输入框并聚焦，草稿框收起。 */
function greetToDraft(): void {
  const g = greet.value;
  if (g === null) return;
  draft.value = g.text;
  greet.value = null;
  composeRef.value?.focus();
}

/** 从概览页「打招呼」过来：按公司前缀找好友，找不到插占位；预填话术并聚焦输入框（不自动发送）。 */
function consumeGreetDraft(): void {
  const intent = takeGreetDraft();
  if (intent === null) return;

  const target = matchFriendByCompany(friends.value, intent.company);
  let uid: string;
  if (target !== null) {
    uid = target.uid;
  } else {
    // uid 后缀必须是岗位 id（pending:<job.id>）：openSessionFor 拿它当 jobId 去 Boss 建会话，填公司名建不出来。
    const placeholder = pendingFriend(intent.jobId || intent.company, intent.company);
    friends.value = withPending(friends.value, placeholder);
    savePendingFriends(friends.value);
    uid = placeholder.uid;
  }
  greetJob.value = { uid, jobId: intent.jobId };
  void greetFor(uid);
}

/* -------------------------------- 自动投递 ----------------------------------- */

const autoPhase = computed<AutoPhase>(() => {
  if (autoSending.value) return 'running';
  if (autoStatus.value.paused) return 'paused';
  if (autoStatus.value.running) return 'running';
  return String(autoStatus.value.stop_reason ?? '').trim() === '' ? 'idle' : 'stopped';
});

function onAutoNote(text: string): void {
  const t = text.trim();
  if (t === '') return;
  autoNote.value = t;
  note.value = t;
  if (autoNoteTimer !== null) {
    clearTimeout(autoNoteTimer);
    autoNoteTimer = null;
  }
  // 心跳成功时写的是「自动投递已发出一条」；其余都是要人处理的失败/引导语。
  autoNoteOk.value = t.startsWith('自动投递已发出');
  if (!autoNoteOk.value) return;
  // 成功只是回执：绿条留 2 秒（CSS 同步淡出），随后清掉，避免一直挂在右栏。
  autoNoteTimer = setTimeout(() => {
    autoNoteTimer = null;
    autoNoteOk.value = false;
    if (autoNote.value === t) autoNote.value = '';
    if (note.value === t) note.value = '';
  }, 2000);
}

async function onAutoToggle(): Promise<void> {
  if (autoBusy.value) return;
  autoBusy.value = true;
  autoNote.value = '';
  const action = toggleAction(autoPhase.value);
  try {
    if (action.kind === 'start') {
      // 开始前确认登录：未登录不找浏览器（避免「窗口无限打开」）；后端 auto_greet_next 有同一道闸。
      const st = await loginStatus('boss');
      // unknown=浏览器没拉起；no_login 等=连上但没登录。说法必须不同：顶栏可能已显示「已登录」。
      if (!isLoggedIn(st.state)) {
        autoNote.value = st.state === 'unknown' && st.saved === true
          ? BROWSER_DETACHED_NOTE
          : '浏览器未连接：请先登录';
        return;
      }
      // 开始前先清零上一轮计数，否则「已发 N 条」会接着上次累加。
      await autoGreetReset();
      await autoGreetResume();
    } else if (action.kind === 'pause') {
      await autoGreetPause(action.reason);
    } else {
      await autoGreetResume();
    }
    await beat?.start();
  } catch (e) {
    onAutoNote(`自动投递操作失败：${errText(e)}`);
  } finally {
    autoBusy.value = false;
  }
}

async function onAutoStop(): Promise<void> {
  if (autoBusy.value) return;
  autoBusy.value = true;
  try {
    await autoGreetReset();
    // 结束后不停表：心跳是登录态心跳，跟投递是否在跑无关，继续刷新状态。
    await beat?.start();
    autoNote.value = '已结束本轮自动投递';
  } catch (e) {
    onAutoNote(`重置失败：${errText(e)}`);
  } finally {
    autoBusy.value = false;
  }
}

/* --------------------------------- 生命周期 ---------------------------------- */

function onResize(): void {
  innerWidth.value = window.innerWidth;
}

function onKeydown(ev: KeyboardEvent): void {
  if (ev.key !== 'Escape') return;
  if (!ui.value.chatOpen) return;
  // Esc 分层：一次 keydown 只关最上层；更高层浮层开着时这层不出手（优先级表在 overlay-stack.ts）。
  if (hasHigherOverlay('chat')) return;
  ev.stopPropagation();
  close();
}

/**
 * 登录态订阅：登录成功后「未登录/浏览器未连接」提示必须消失，由后端 login-state 旁路推送在这里收口。
 * beat.start() 只在挂载/开始投递/发消息时读登录态，之后靠此订阅清提示；非 Tauri 环境为 no-op。
 */
async function onLoginState(payload: { platform?: string; state: string }): Promise<void> {
  // watcher 只在值真变时播；unknown 是降级值，抖动会白跑流程，先按已知态过滤。
  if (!isKnownState(payload.state)) return;
  if (payload.state === lastLoginState) return;
  lastLoginState = payload.state;
  // 登录态确认变化 → 只清登录类提示，不抹与登录无关的真错误。
  const clearedNote = isSessionNote(note.value);
  const clearedAuto = isSessionNote(autoNote.value);
  if (clearedNote) note.value = '';
  if (clearedAuto) autoNote.value = '';
  // 广播已消费：回执给后端，全员回话后不再每 5 秒补发；放在清理之后、开表之前。
  // 平台优先取事件原值，缺了退回 'boss'，免得确认对不上轮次。
  void loginAck(payload.platform ?? 'boss', payload.state);
  if (isLoggedIn(payload.state)) {
    // 广播不是可靠传输（订阅晚于广播/后台丢事件都白丢）：开表带确认，成功且提示清掉才算办成，最多重试 3 次。
    await withLoginAck(
      async () => {
        if (disposed) return true;
        if (beat !== null) await beat.start();
        const dirty = isSessionNote(note.value) || isSessionNote(autoNote.value);
        if (dirty) {
          if (clearedNote) note.value = '';
          if (clearedAuto) autoNote.value = '';
          beat?.stop();
          return false;
        }
        return beat !== null && beat.running();
      },
      {
        onGiveUp: () => {
          // 3 次都没落账：把表停下，让用户点一次刷新重新判，不偷偷起定时器。
          beat?.stop();
        },
      },
    );
    return;
  }
  // 掉登录 / 登录窗口关闭：重新判一次，由 `beat.start()` 自己写出对应的引导语。
  if (beat !== null) await beat.start();
}

/** 判据用文案前缀而非错误码：登录成功后成对清掉登录类提示、不误伤其它错误；新增文案加进 `LOGIN_NOTE_PREFIXES`。 */
const LOGIN_NOTE_PREFIXES: readonly string[] = [
  '浏览器未连接',
  '浏览器未启动',
  '未登录',
  '登录已失效',
];

function isSessionNote(text: string): boolean {
  const t = text.trim();
  // needsSession 兜「尚未启动/没有会话」这类 sidecar 文案，登录成功后必须一起消失。
  if (needsSession(t)) return true;
  return LOGIN_NOTE_PREFIXES.some((p) => t.startsWith(p));
}

/** 上一次确认过的登录态（只记已知态），挡重复推送与 unknown 抖动；空串=未收到过。 */
let lastLoginState = '';

/** 重试是否在跑：只挡重复点击，不锁其它交互。 */
const checkingBrowser = ref(false);

/** 只读一次登录态（不拉浏览器不登录）；连上清登录类提示并重开心跳，连不上把原因写成最新一句。 */
async function retryBrowserCheck(): Promise<void> {
  if (checkingBrowser.value) return;
  checkingBrowser.value = true;
  try {
    const st = await loginStatus('boss').catch(() => ({ state: 'unknown', saved: false }));
    const state = String(st.state ?? 'unknown');
    if (isLoggedIn(state)) {
      if (isSessionNote(note.value)) note.value = '';
      if (isSessionNote(autoNote.value)) autoNote.value = '';
      lastLoginState = state;
      await beat?.start();
      return;
    }
    autoNote.value = '';
    note.value = state === 'unknown' && st.saved === true ? BROWSER_DETACHED_NOTE : NOT_LOGGED_IN_NOTE;
  } finally {
    checkingBrowser.value = false;
  }
}

/** 只有「浏览器/登录」类提示才配重试：真错误各自有刷新路径。 */
const noteNeedsCheck = computed(() => note.value !== '' && isSessionNote(note.value));
const autoNoteNeedsCheck = computed(() => extraNote.value !== '' && isSessionNote(extraNote.value));

async function subscribeLoginState(): Promise<void> {
  if (unlistenLogin !== null) return;
  try {
    const off = await listenLoginState(
      (payload) => void onLoginState(payload),
      () => undefined,
    );
    // 订阅是 await 的，期间组件可能已卸载：立刻退订，别留悬挂监听。
    if (disposed) {
      off();
      return;
    }
    unlistenLogin = off;
  } catch {
    // 订阅失败只影响实时性：挂载、开始投递、发消息三处仍各查一次。
    unlistenLogin = null;
  }
}

onMounted(() => {
  overlayRoot.value = document.querySelector('#app-overlay-root');
  window.addEventListener('resize', onResize);
  window.addEventListener('keydown', onKeydown);
  // 首帧先渲染已有草稿；概览页传来的意图随后消费。
  const pendingDraft = peekGreetDraft();
  void (async () => {
    // 挂载是被动加载：不允许自动拉起浏览器（allowOpenSession 缺省 false）。
    await loadFriends();
    consumeGreetDraft();
    // 心跳只受登录限制：未登录不开表、只给引导，登录成功后由 subscribeLoginState 清掉。
    beat = startHeartbeat({
      onStatus(st) {
        autoStatus.value = st;
      },
      onSending(v) {
        autoSending.value = v;
      },
      onNote: onAutoNote,
      onSent(jobId) {
        markJobSent(jobId);
      },
    });
    await beat.start();
    await subscribeLoginState();
    // 开表后仍未登录时引导语已由 beat.start() 写好，登录成功由 onLoginState 清掉，不起轮询兜底。
    // 只在一点都没读到时补读状态：beat.start() 已调过 onStatus，再打就是同一毫秒的第二发。
    if (beat.lastStatus() === null) {
      try {
        autoStatus.value = await autoGreetStatus();
      } catch {
        /* 读不到就保持空态，等心跳或用户操作 */
      }
    }
    if (pendingDraft !== null && draft.value === '') draft.value = pendingDraft.text;
  })();
});

onBeforeUnmount(() => {
  disposed = true;
  if (autoNoteTimer !== null) {
    clearTimeout(autoNoteTimer);
    autoNoteTimer = null;
  }
  window.removeEventListener('resize', onResize);
  window.removeEventListener('keydown', onKeydown);
  if (unlistenLogin !== null) {
    unlistenLogin();
    unlistenLogin = null;
  }
  beat?.stop();
  beat = null;
});

// 跨页联动：展开聊天时把该 Boss 的公司名写入共享键，概览页据此高亮同公司岗位；收起即清除。
watch(
  () => [ui.value.chatOpen, (activeFriend.value?.company ?? '').trim()] as const,
  ([open, company]) => {
    try {
      if (open && company !== '') localStorage.setItem(CHAT_ACTIVE_COMPANY_KEY, company);
      else localStorage.removeItem(CHAT_ACTIVE_COMPANY_KEY);
      // storage 事件不会在写入方所在标签页触发：补一个同页事件，让已挂载的概览页即时更新。
      window.dispatchEvent(new Event(CHAT_ACTIVE_COMPANY_EVENT));
    } catch {
      /* 存储不可用：静默降级，仅影响跨页高亮 */
    }
  },
  { immediate: true },
);

watch(
  () => ui.value.chatOpen,
  (open) => {
    emit('chat-open', open);
    if (!open) return;
    const friend = activeFriend.value;
    // 只补「收起后又重开」那一档（pick 自己会拉）：少此守卫会连发两条 chat_messages、可能重建两次会话。
    if (loadingMessages.value) return;
    if (feedUid.value !== friend?.uid) return;
    if (friend !== null && messages.value.length === 0) void loadMessages(friend.uid);
  },
);

/* ---------------------------------- 工具 ------------------------------------ */

function errText(e: unknown): string {
  if (typeof e === 'string') return e;
  if (e instanceof Error) return e.message;
  return String(e);
}

/** 自动投递条：展开态住对话框头，收起态住右栏最上方 —— 两处二选一，不复制。 */
const autoBarLocation = computed(() => (ui.value.chatOpen ? 'detach' : 'rail'));

defineExpose({
  /** 测试用：当前展开态快照。 */
  state: ui,
  detachW,
  chatW,
  autoBarLocation,
  autoPhase,
  note,
  topNote,
  bottomNote,
  freshNote,
  extraNote,
  noteTone,
  friends,
  messages,
  feedUid,
  draft,
  pick,
  close,
  send,
  consumeGreetDraft,
  loadFriends,
});
</script>

<template>
  <!-- ===== 右栏：Boss 列表（默认常驻，`.app-body` 的直接 flex 子项） ===== -->
  <aside class="chat-rail hl-surface" data-testid="chat-rail">
    <AutoApplyBar
      v-if="autoBarLocation === 'rail'"
      :status="autoStatus"
      :sending="autoSending"
      :busy="autoBusy"
      @toggle="onAutoToggle"
      @stop="onAutoStop"
    />
    <!-- 待投递/已投递：紧贴自动投递条下方另起一行。 -->
    <div v-if="autoBarLocation === 'rail'" class="rail-counts" data-testid="auto-apply-counts">
      <span data-testid="auto-apply-pending">待投递 <b>{{ autoStatus.pending }}</b></span>
      <span data-testid="auto-apply-done">已投递 <b>{{ autoStatus.sent }}</b></span>
    </div>
    <FriendList
      prefix="chat-rail"
      :title="CHAT_RAIL_TITLE"
      :unread="unreadSessions(friends, readMarks)"
      :read-marks="readMarks"
      :friends="visibleFriends"
      :active-uid="ui.activeFriendsUid"
      :loading="loadingFriends"
      :error="friendsError"
      :search="search"
      @pick="pick"
      @greet="greetFor"
      @detail="openFriendDetail"
      :removable-uids="removableUids"
      @remove="removePending"
      @refresh="loadFriends"
      @retry="loadFriends"
      @search="search = $event"
    >
    </FriendList>
    <!-- 右栏 aria-live 汇报区：与对话框里的 chat-detach-state-announce 同源，文案都由常量给出。 -->
    <span class="sr-only" data-testid="chat-rail-state-announce" aria-live="polite">{{
      CHAT_STATE_ANNOUNCE_TEXT
    }}</span>

    <!-- 两条瞬态提示行；展开态不渲染这条，对话框 #notices 再渲染同源一份，两处必须互斥（收起态用 [hidden] 零宽盒而非 display:none）。 -->
    <template v-if="!ui.chatOpen">
      <!-- freshNote 在这里只负责让位：「已是最新消息」不落在列表头顶的红条上。 -->
      <div
        v-if="note !== '' && freshNote === ''"
        class="cfg-hint chat-note"
        :class="{ 'is-bad': noteTone === 'bad', 'is-ok': autoNoteOk && note === autoNote }"
        data-testid="chat-note"
      >
        <span class="note-text">{{ note }}</span>
        <button
          v-if="noteNeedsCheck"
          class="btn btn-sm btn-ghost chat-note-retry"
          type="button"
          data-testid="chat-note-retry"
          title="只重新检查一次浏览器连接状态，不会重新登录"
          :disabled="checkingBrowser"
          @click="retryBrowserCheck"
        >{{ checkingBrowser ? '检查中…' : '重试' }}</button>
      </div>
      <!-- onAutoNote 把同一句写进 note 与 autoNote（两处共用来源），必须去重：相同或同义（登录/连接类）只留一条，口径见 extraNote。 -->
      <div
        v-if="extraNote !== ''"
        class="cfg-hint chat-note"
        :class="{ 'is-bad': autoNoteBad, 'is-ok': autoNoteOk }"
        data-testid="auto-note"
      >
        <span class="note-text">{{ extraNote }}</span>
        <button
          v-if="autoNoteNeedsCheck"
          class="btn btn-sm btn-ghost chat-note-retry"
          type="button"
          data-testid="auto-note-retry"
          title="只重新检查一次浏览器连接状态，不会重新登录"
          :disabled="checkingBrowser"
          @click="retryBrowserCheck"
        >{{ checkingBrowser ? '检查中…' : '重试' }}</button>
      </div>
    </template>
  </aside>

  <!-- ===== 对话框：点 Boss 才展开 ===== -->
  <ChatDetach
    :open="ui.chatOpen"
    :friend="activeFriend"
    :count="friends.length"
    @close="close"
  >
    <template #head>
      <AutoApplyBar
        v-if="autoBarLocation === 'detach'"
        :status="autoStatus"
        :sending="autoSending"
        :busy="autoBusy"
        @toggle="onAutoToggle"
        @stop="onAutoStop"
      />
    </template>
    <template #head-sub>
      <span v-if="autoBarLocation === 'detach'" class="rail-counts" data-testid="auto-apply-counts">
        <span data-testid="auto-apply-pending">待投递 <b>{{ autoStatus.pending }}</b></span>
        <span data-testid="auto-apply-done">已投递 <b>{{ autoStatus.sent }}</b></span>
      </span>
    </template>

    <template #rail>
      <FriendList
        v-if="ui.chatOpen"
        prefix="chat-detach-rail"
        :title="'Boss 列表'"
        :unread="unreadSessions(friends, readMarks)"
        :read-marks="readMarks"
        :friends="visibleFriends"
        :active-uid="ui.activeFriendsUid"
        :loading="loadingFriends"
        :error="friendsError"
        :search="search"
        :greeting-uid="generating ? (ui.activeFriendsUid ?? '') : ''"
        @pick="pick"
        @refresh="loadFriends"
        @retry="loadFriends"
        @search="search = $event"
        @greet="greetFor"
        @detail="openFriendDetail"
        :removable-uids="removableUids"
        @remove="removePending"
      >
      </FriendList>
    </template>

    <ChatThread
      :friend="talkableFriend"
      :messages="messages"
      :loading-messages="loadingMessages"
      :greet="greet"
      :generating="generating"
      :sending-greet="sendingGreet"
      :recalling="recalling"
      :has-hr-reply="lastHrMessage.length > 0"
      @generate-greet="regenerateGreet"
      @generate-reply="generateReply"
      @recall="recall"
      @send-greet="sendGreet"
      @greet-to-draft="greetToDraft"
      @discard-greet="greet = null"
    >
      <template #notices>
        <!-- 顶部只挂真错误（红条）：右栏的 note / autoNote 对话框展开时看不到，这里同源再渲染一份；灰色说明见 #footer。 -->
        <div v-if="topNote !== '' || extraNote !== ''" class="detach-notes">
          <div
            v-if="topNote !== ''"
            class="detach-note is-bad"
            data-testid="chat-note-detach"
          >
            <span class="note-text">{{ topNote }}</span>
            <button
              v-if="noteNeedsCheck"
              class="btn btn-sm btn-ghost chat-note-retry"
              type="button"
              data-testid="chat-note-detach-retry"
              title="只重新检查一次浏览器连接状态，不会重新登录"
              :disabled="checkingBrowser"
              @click="retryBrowserCheck"
            >{{ checkingBrowser ? '检查中…' : '重试' }}</button>
          </div>
          <div
            v-if="extraNote !== ''"
            class="detach-note"
            :class="{ 'is-bad': autoNoteBad, 'is-ok': autoNoteOk }"
            data-testid="auto-note-detach"
          >
            <span class="note-text">{{ extraNote }}</span>
            <button
              v-if="autoNoteNeedsCheck"
              class="btn btn-sm btn-ghost chat-note-retry"
              type="button"
              data-testid="auto-note-detach-retry"
              title="只重新检查一次浏览器连接状态，不会重新登录"
              :disabled="checkingBrowser"
              @click="retryBrowserCheck"
            >{{ checkingBrowser ? '检查中…' : '重试' }}</button>
          </div>
        </div>
      </template>
      <template #footer>
        <!-- 消息流末尾说明条：紧接最后一条气泡灰色小字居中，是「已是最新消息」唯一落点。 -->
        <div v-if="bottomNote !== ''" class="detach-hint" data-testid="chat-detach-hint">{{ bottomNote }}</div>
      </template>
      <template #compose>
        <!-- 唯一输入框：显式绑 modelValue + update（不走 v-model 的模板展开）。 -->
        <ChatCompose
          v-if="canTalk"
          ref="composeRef"
          :model-value="draft"
          :sending="sending"
          :generating="generating"
          @update:model-value="draft = $event"
          @send="send"
          @generate="generateAiDraft"
        />
      </template>
    </ChatThread>
  </ChatDetach>

  <!-- 岗位详情抽屉：全窗浮层，必须挂在没有 overflow / transform 的浮层根上，
       否则会被页面滚动容器裁进一列（与概览页同一处坑）。 -->
  <Teleport to="#app-overlay-root" :disabled="overlayRoot === null">
    <JobDetailDrawer
      :job="detailJob"
      :open="detailJob !== null"
      :min-score="detailMinScore"
      :score-max="detailScoreMax"
      @close="closeFriendDetail"
      @act="onFriendDetailAct"
      @chat="onFriendDetailChat"
    />
  </Teleport>
</template>
