// Swoop 本地服务的两个接口：GET /ping 与 POST /tasks。协议见 docs/browser-extension.md。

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
}

export type HandoffResult = { ok: true; fileName: string; size: number | null }
  /** handedBack：询问模式下用户在 Swoop 里取消或没有确认，下载按用户的选择留给浏览器，不算失败 */
  | { ok: false; error: string; handedBack?: true };

/** /ping 声明的能力；旧桌面缺的字段按不支持处理。 */
export interface DesktopInfo {
  mediaHandoff: boolean;
  mediaCookies: boolean;
  /** 询问模式最多等用户多少秒；0 表示桌面不支持等待 */
  askWaitSecs: number;
}

/** 桌面探测上限 10 秒，再留出连接与排队的余量 */
const PROBE_BUDGET_MS = 15_000;

const base = (port: number) => `http://127.0.0.1:${port}`;

async function fetchWithTimeout(url: string, init: RequestInit, ms: number): Promise<Response> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), ms);
  try {
    return await fetch(url, { ...init, signal: ctrl.signal });
  } finally {
    clearTimeout(timer);
  }
}

/** Swoop 在线时返回它声明的能力。本机连接被拒是瞬时的，所以每次接管前都可以现问 */
export async function desktopInfo(port: number, ms = 1500): Promise<DesktopInfo | undefined> {
  try {
    const resp = await fetchWithTimeout(`${base(port)}/ping`, {}, ms);
    if (!resp.ok) return undefined;
    const body = (await resp.json()) as { app?: string; media_handoff?: unknown; media_cookies?: unknown; ask_wait_secs?: unknown };
    if (body.app !== "swoop") return undefined;
    const wait = body.ask_wait_secs;
    return {
      mediaHandoff: body.media_handoff === true,
      mediaCookies: body.media_cookies === true,
      askWaitSecs: typeof wait === "number" && Number.isInteger(wait) && wait > 0 && wait <= 600 ? wait : 0,
    };
  } catch {
    return undefined;
  }
}

export async function ping(port: number, ms = 1500): Promise<boolean> {
  return (await desktopInfo(port, ms)) !== undefined;
}

/** 旧桌面会忽略未知 JSON 字段，先确认能力以免误下载清单文本。 */
export async function supportsMedia(port: number): Promise<boolean> {
  return (await desktopInfo(port))?.mediaHandoff === true;
}

/** 等用户确认时，超时要比桌面那边的等待上限更长，否则浏览器会先放行、和 Swoop 重复下载 */
export function handoffTimeout(body: TaskBody, info?: DesktopInfo): number {
  return body.await_user && info?.askWaitSecs ? PROBE_BUDGET_MS + info.askWaitSecs * 1000 : PROBE_BUDGET_MS;
}

export async function sendTask(port: number, body: TaskBody, ms = PROBE_BUDGET_MS): Promise<HandoffResult> {
  try {
    const resp = await fetchWithTimeout(
      `${base(port)}/tasks`,
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) },
      ms,
    );
    const json = (await resp.json().catch(() => ({}))) as { file_name?: string; size?: number | null; error?: string };
    if (resp.ok) {
      if (typeof json.file_name !== "string" || !json.file_name || !(json.size == null || (typeof json.size === "number" && Number.isFinite(json.size) && json.size >= 0))) {
        return { ok: false, error: "Swoop 返回了无效结果，请先检查任务列表再重试" };
      }
      return { ok: true, fileName: json.file_name, size: json.size ?? null };
    }
    const error = json.error ?? `Swoop 返回 HTTP ${resp.status}`;
    // 409 只用于等待确认的交接：用户取消或等待超时，交回浏览器
    return body.await_user && resp.status === 409 ? { ok: false, error, handedBack: true } : { ok: false, error };
  } catch (e) {
    return { ok: false, error: e instanceof DOMException && e.name === "AbortError" ? "Swoop 响应超时，请先检查任务列表再重试" : "无法连接 Swoop" };
  }
}
