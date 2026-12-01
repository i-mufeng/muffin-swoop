// Swoop 本地服务的两个接口：GET /ping 与 POST /tasks。协议见 docs/browser-extension.md。

export interface TaskBody {
  /** 自动接管仅 HTTP(S)；手动入口也支持 FTP(S)，此时 headers 为空且不传 referrer。 */
  url: string;
  referrer?: string;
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
    return { status: "connected", port, token, mediaHandoff: body.media_handoff === true };
  } catch {
    return { status: "offline" };
  }
}

/** Swoop 那边先探测（上限 10 秒）再回答，所以超时给足 15 秒 */
export async function sendTask(bridge: PairedBridge, body: TaskBody, ms = 15_000): Promise<HandoffResult> {
  try {
    const resp = await fetchWithTimeout(
      `${base(bridge.port)}/tasks`,
      { method: "POST", headers: { "Content-Type": "application/json", Authorization: `Bearer ${bridge.token}` }, body: JSON.stringify(body) },
      ms,
    );
    if (resp.status === 401) return { ok: false, error: connectionIssue.unpaired };
    const json = (await resp.json().catch(() => ({}))) as { file_name?: string; size?: number | null; error?: string };
    if (resp.ok) {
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
