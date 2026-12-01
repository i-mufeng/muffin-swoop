// Swoop 本地桥接协议见 docs/browser-extension.md。
import type { RefreshCandidate } from "./rules";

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
}

export type BridgeStatus = "connected" | "unpaired" | "legacy" | "offline";
export interface PairedBridge {
  status: "connected";
  port: number;
  token: string;
  mediaHandoff: boolean;
  refreshPending: boolean;
}
type Probe = PairedBridge | { status: Exclude<BridgeStatus, "connected"> };

export const connectionIssue = {
  unpaired: "请在扩展设置中粘贴 Swoop 配对令牌",
  legacy: "请更新 Swoop 桌面端以启用配对",
  offline: "Swoop 未运行，请先启动 Swoop",
};

export type HandoffResult = { ok: true; fileName: string; size: number | null } | { ok: false; error: string };

const base = (port: number) => `http://127.0.0.1:${port}`;

async function fetchWithTimeout(url: string, init: RequestInit, ms: number): Promise<Response> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), ms);
  try {
    return await fetch(url, { ...init, signal: ctrl.signal, redirect: "error", cache: "no-store", credentials: "omit" });
  } finally {
    clearTimeout(timer);
  }
}

/** 已配对才返回可提交的端口与凭据，服务端响应不提供令牌。 */
export async function ping(port: number, token: string, ms = 1500): Promise<Probe> {
  try {
    const headers = token ? { Authorization: `Bearer ${token}` } : undefined;
    const resp = await fetchWithTimeout(`${base(port)}/ping`, { headers }, ms);
    if (!resp.ok) return { status: "offline" };
    const body = await resp.json();
    if (body?.app !== "swoop") return { status: "offline" };
    if (body.protocol !== 2) return { status: "legacy" };
    if (!token || body.paired !== true) return { status: "unpaired" };
    return { status: "connected", port, token, mediaHandoff: body.media_handoff === true, refreshPending: body.refresh_pending === true };
  } catch {
    return { status: "offline" };
  }
}

export async function refreshCandidates(bridge: PairedBridge): Promise<RefreshCandidate[]> {
  const resp = await fetchWithTimeout(`${base(bridge.port)}/refresh`, { headers: { Authorization: `Bearer ${bridge.token}` } }, 1500);
  if (resp.status === 401) throw new Error(connectionIssue.unpaired);
  if (!resp.ok) throw new Error(`Swoop 返回 HTTP ${resp.status}`);
  const { candidates } = await resp.json();
  if (!Array.isArray(candidates) || !candidates.every((c) => c && Number.isSafeInteger(c.id) && c.id >= 0 &&
      typeof c.filename === "string" && c.filename && Number.isSafeInteger(c.size) && c.size > 0 && typeof c.referrer === "string" && c.referrer)) {
    throw new Error("Swoop 返回了无效结果，请先检查任务列表再重试");
  }
  return candidates;
}

/** Swoop 那边先探测（上限 10 秒）再回答，所以超时给足 15 秒 */
export async function sendTask(bridge: PairedBridge, body: TaskBody, ms = 15_000): Promise<HandoffResult> {
  return postDownload(bridge, body, ms);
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
        body: JSON.stringify(match ? { ...body, id: match.id, filename: match.filename } : body) },
      ms,
    );
    if (resp.status === 401) return { ok: false, error: connectionIssue.unpaired };
    const json = (await resp.json().catch(() => ({}))) as { id?: number; file_name?: string; size?: number | null; error?: string };
    if (resp.ok) {
      if (match) return resp.status === 200 && json.id === match.id
        ? { ok: true, fileName: match.filename, size: match.size }
        : { ok: false, error: "Swoop 返回了无效结果，请先检查任务列表再重试" };
      if (typeof json.file_name !== "string" || !json.file_name || !(json.size == null || (typeof json.size === "number" && Number.isFinite(json.size) && json.size >= 0))) {
        return { ok: false, error: "Swoop 返回了无效结果，请先检查任务列表再重试" };
      }
      return { ok: true, fileName: json.file_name, size: json.size ?? null };
    }
    return { ok: false, error: json.error ?? `Swoop 返回 HTTP ${resp.status}` };
  } catch (e) {
    return { ok: false, error: e instanceof DOMException && e.name === "AbortError" ? "Swoop 响应超时，请先检查任务列表再重试" : "无法连接 Swoop" };
  }
}
