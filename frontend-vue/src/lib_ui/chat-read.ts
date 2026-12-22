/**
 * 会话「读到哪一条」的水位。Boss 的 unreadMsgCount 实测恒为 0，「有没有新回复」只能自己判：
 * 用户拍板的口径是「HR 最后发言 = 未读，打开会话后清除」。
 * 「我读到哪一条」是本地事实不落库：按 uid 记 last_ts 毫秒水位，存 localStorage。
 */
import type { Friend } from '../api/types';
import { isPendingFriend } from './chat-model';

/** uid → 已读水位（我最后一次看到对方消息的 `last_ts`，毫秒）。 */
export type ReadMarks = Record<string, number>;

const READ_MARKS_KEY = 'aja.chat_read_marks';

/** 读水位表。坏数据 / 隐私模式一律当空表，不抛出。 */
export function loadReadMarks(): ReadMarks {
  try {
    const raw = localStorage.getItem(READ_MARKS_KEY);
    if (raw === null) return {};
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== 'object' || parsed === null) return {};
    const marks: ReadMarks = {};
    for (const [uid, ts] of Object.entries(parsed as Record<string, unknown>)) {
      const n = Number(ts);
      if (uid !== '' && Number.isFinite(n) && n > 0) marks[uid] = n;
    }
    return marks;
  } catch {
    return {};
  }
}

function writeReadMarks(marks: ReadMarks): void {
  try {
    localStorage.setItem(READ_MARKS_KEY, JSON.stringify(marks));
  } catch {
    // 存不进只影响「下次还记不记得」，不影响当前这次渲染，静默即可。
  }
}

/**
 * 记下「这个会话我看到 `ts` 了」。返回**新对象**：调用方要把它放回 ref 才会重渲染。
 * 水位只升不降，重复打开同一会话不会产生新写盘。
 */
export function saveReadMark(marks: ReadMarks, uid: string, ts: number): ReadMarks {
  if (uid === '' || !Number.isFinite(ts) || ts <= 0) return marks;
  if (ts <= (marks[uid] ?? 0)) return marks;
  const next: ReadMarks = { ...marks, [uid]: ts };
  writeReadMarks(next);
  return next;
}

/**
 * 这一行算不算未读：Boss 报的条数 > 0 就照它；否则「HR 最后发言 + 晚于我的已读水位」。
 * 占位会话（还没在 Boss 上存在）与没有时刻的行不算，否则新加的行会常亮红点。
 */
export function isUnreadRow(friend: Friend, marks: ReadMarks): boolean {
  if ((friend.unread ?? 0) > 0) return true;
  // fromId 未给（方向「不知道」）的只刷列表行不算对方发的，否则没聊过的行全是假未读。
  if (friend.last_from_me !== false) return false;
  if ((friend.last_msg ?? '').trim() === '') return false;
  if (isPendingFriend(friend)) return false;
  const ts = friend.last_ts ?? 0;
  if (ts <= 0) return false;
  return ts > (marks[friend.uid] ?? 0);
}

/** 未读**会话数**（不是条数）。Boss 的条数拿不到时，标题旁只能报会话数。 */
export function unreadSessions(friends: readonly Friend[], marks: ReadMarks): number {
  let n = 0;
  for (const f of friends) if (isUnreadRow(f, marks)) n += 1;
  return n;
}
