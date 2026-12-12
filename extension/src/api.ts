// Swoop 本地桥接协议见 docs/browser-extension.md。
import { sourcePage, type RefreshCandidate } from "./rules";

/** 交给媒体窗口的浏览器 Cookie；只授予清单所在的源，不拼成 Cookie 头。 */
export interface MediaCookie {
  name: string;
  value: string;
  path: string;
  secure: boolean;
  /** 过期时间（Unix 秒）；会话 Cookie 不带 */
  expires?: number;
}

export interface TaskBody {
  /** 自动接管仅 HTTP(S)；手动入口也支持 FTP(S)，此时 headers 为空且不传 referrer。 */
  url: string;
  referrer?: string;
  source_page?: string;
  filename?: string;
  headers: [string, string][];
  /** 浏览器看到的 MIME 与大小，Swoop 用来核对重新探测的是不是同一个文件 */
  mime?: string;
  size?: number;
  /** 下载跳转到的其他源及其 Cookie；Swoop 只在请求该源时带上，原链接的 Cookie 不会跨域发送。 */
  redirect_cookies?: [string, string][];
  /** 清单候选交给桌面媒体窗口，不作为普通文件下载。 */
  media?: "hls" | "dash";
  /** 媒体候选的结构化 Cookie；仅在桌面声明 media_cookies 时发送 */
  media_cookies?: MediaCookie[];
  /** 浏览器还拿着这次下载：询问模式下桌面等用户确认或取消后再回答，取消时浏览器继续下载 */
  await_user?: boolean;
  /** Chromium 文件名回调留给桌面探测与确认的总时限（毫秒），不含回包余量 */
  handoff_timeout_ms?: number;
}

export type HandoffResult = { ok: true; fileName: string; size: number | null }
  /** handedBack：询问模式下用户在 Swoop 里取消或没有确认，下载按用户的选择留给浏览器，不算失败 */
  | { ok: false; error: string; handedBack?: true };

/** 桌面探测上限 10 秒，再留出连接与排队的余量 */
const PROBE_BUDGET_MS = 15_000;
const REPLY_MARGIN_MS = 500;
export type BridgeStatus = "connected" | "unpaired" | "legacy" | "offline";
export interface PairedBridge {
  status: "connected";
  port: number;
  token: string;
  mediaHandoff: boolean;
  mediaCookies: boolean;
  /** 询问模式最多等用户多少秒；0 表示桌面不支持等待 */
  askWaitSecs: number;
  refreshPending: boolean;
}
type Probe = PairedBridge | { status: Exclude<BridgeStatus, "connected"> };

export const connectionIssue = {
  unpaired: "请在扩展设置中粘贴 Swoop 配对令牌",
  legacy: "请更新 Swoop 桌面端以启用配对",
  offline: "Swoop 未运行，请先启动 Swoop",
};

const base = (port: number) => `http://127.0.0.1:${port}`;

async function fetchWithTimeout(url: string, init: RequestInit, ms: number): Promise<{
  ok: boolean; status: number; json: Record<string, unknown>;
}> {
  const ctrl = new AbortController();
  const request = async () => {
    const resp = await fetch(url, { ...init, signal: ctrl.signal, redirect: "error", cache: "no-store", credentials: "omit" });
    // fetch 收到响应头就返回，桌面断连时读取响应体也必须受交接时限约束。
    const json = resp.status === 401 ? {} : await resp.json().catch(() => ({}));
    ctrl.signal.throwIfAborted();
    return { ok: resp.ok, status: resp.status, json: json && typeof json === "object" ? json : {} };
  };
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      ctrl.abort();
      reject(ctrl.signal.reason);
    }, ms);
  });
  try {
    // 不等底层请求处理完中止信号，超时立即把下载交还浏览器。
    return await Promise.race([request(), timeout]);
  } finally {
    clearTimeout(timer);
  }
}

/** 等用户确认时，超时要比桌面那边的等待上限更长，否则浏览器会先放行、和 Swoop 重复下载 */
export function handoffTimeout(body: TaskBody, info: PairedBridge): number {
  if (body.handoff_timeout_ms !== undefined) return body.handoff_timeout_ms + REPLY_MARGIN_MS;
  return body.await_user && info.askWaitSecs ? PROBE_BUDGET_MS + info.askWaitSecs * 1000 : PROBE_BUDGET_MS;
}

/** 已配对才返回可提交的端口与凭据，服务端响应不提供令牌。 */
export async function ping(port: number, token: string, ms = 1500): Promise<Probe> {
  try {
    const headers = token ? { Authorization: `Bearer ${token}` } : undefined;
    const resp = await fetchWithTimeout(`${base(port)}/ping`, { headers }, ms);
    if (!resp.ok) return { status: "offline" };
    const body = resp.json;
    if (body.app !== "swoop") return { status: "offline" };
    if (body.protocol !== 2) return { status: "legacy" };
    if (!token || body.paired !== true) return { status: "unpaired" };
    const wait = body.ask_wait_secs;
    return {
      status: "connected", port, token,
      mediaHandoff: body.media_handoff === true,
      mediaCookies: body.media_cookies === true,
      askWaitSecs: typeof wait === "number" && Number.isInteger(wait) && wait > 0 && wait <= 600 ? wait : 0,
      refreshPending: body.refresh_pending === true,
    };
  } catch {
    return { status: "offline" };
  }
}

export async function refreshCandidates(bridge: PairedBridge, ms = 1500): Promise<RefreshCandidate[]> {
  const resp = await fetchWithTimeout(`${base(bridge.port)}/refresh`, { headers: { Authorization: `Bearer ${bridge.token}` } }, ms);
  if (resp.status === 401) throw new Error(connectionIssue.unpaired);
  if (!resp.ok) throw new Error(`Swoop 返回 HTTP ${resp.status}`);
  const { candidates } = resp.json;
  if (!Array.isArray(candidates) || !candidates.every((c) => c && Number.isSafeInteger(c.id) && c.id >= 0 &&
      typeof c.filename === "string" && c.filename && Number.isSafeInteger(c.size) && c.size > 0 &&
      typeof c.referrer === "string" && sourcePage(c.referrer))) {
    throw new Error("Swoop 返回了无效结果，请先检查任务列表再重试");
  }
  return candidates;
}

export async function sendTask(bridge: PairedBridge, body: TaskBody, deadline?: number): Promise<HandoffResult> {
  // 配对、读取 Cookie、查询刷新候选消耗的时间都计入同一个文件名回调时限。
  if (deadline !== undefined) {
    const budget = Math.floor(deadline - performance.now()) - REPLY_MARGIN_MS;
    if (budget <= 0) return { ok: false, error: "Swoop 响应超时，请先检查任务列表再重试", handedBack: true };
    body = { ...body, handoff_timeout_ms: budget };
  }
  return postDownload(bridge, body, handoffTimeout(body, bridge));
}

/** 用户在桌面确认且原任务已更新，才允许浏览器取消这次下载。 */
export function sendRefresh(bridge: PairedBridge, body: TaskBody, match: RefreshCandidate, ms: number): Promise<HandoffResult> {
  return postDownload(bridge, body, ms, match);
}

async function postDownload(bridge: PairedBridge, body: TaskBody, ms: number, match?: RefreshCandidate): Promise<HandoffResult> {
  try {
    const resp = await fetchWithTimeout(
      `${base(bridge.port)}/${match ? "refresh" : "tasks"}`,
      { method: "POST", headers: { "Content-Type": "application/json", Authorization: `Bearer ${bridge.token}` },
        body: JSON.stringify(match ? {
          id: match.id, url: body.url, filename: match.filename, size: body.size, source_page: body.source_page,
          referrer: body.referrer, headers: body.headers, redirect_cookies: body.redirect_cookies,
        } : body) },
      ms,
    );
    if (resp.status === 401) return { ok: false, error: connectionIssue.unpaired };
    const json = resp.json;
    if (resp.ok) {
      if (match) return resp.status === 200 && json.id === match.id
        ? { ok: true, fileName: match.filename, size: match.size }
        : { ok: false, error: "Swoop 返回了无效结果，请先检查任务列表再重试" };
      if (typeof json.file_name !== "string" || !json.file_name || !(json.size == null || (typeof json.size === "number" && Number.isFinite(json.size) && json.size >= 0))) {
        return { ok: false, error: "Swoop 返回了无效结果，请先检查任务列表再重试" };
      }
      return { ok: true, fileName: json.file_name, size: json.size ?? null };
    }
    const error = typeof json.error === "string" ? json.error : `Swoop 返回 HTTP ${resp.status}`;
    // 409 只用于等待确认的交接：用户取消或等待超时，交回浏览器
    return !match && body.await_user && resp.status === 409 ? { ok: false, error, handedBack: true } : { ok: false, error };
  } catch (e) {
    return { ok: false, error: e instanceof DOMException && e.name === "AbortError" ? "Swoop 响应超时，请先检查任务列表再重试" : "无法连接 Swoop" };
  }
}
