import { browser } from "./browser";
import type { MediaCookie } from "./api";
// 取下载链接的 Cookie（含 HttpOnly），拼成 Cookie 请求头。登录后的下载靠它才能在 Swoop 里成功。

export interface CookieLike {
  name: string;
  value: string;
  path: string;
  domain?: string;
  partitionKey?: unknown;
}

/** 这次下载属于哪个 Cookie 存储和分区。 */
export interface CookieScope {
  /** 下载项自带的存储（Firefox 容器的 cookieStoreId），优先于 tabId */
  storeId?: string;
  /** 来源标签：用它找容器，并在浏览器支持时取它的分区键 */
  tabId?: number;
  /** 顶层页面：拿不到标签的分区键时，用它推断 CHIPS 分区 */
  topLevelUrl?: string;
}

/** 按 RFC 6265：path 更长的排在前面；没有 Cookie 时返回 undefined */
export function formatCookies(list: readonly CookieLike[]): string | undefined {
  if (list.length === 0) return undefined;
  return [...list]
    .sort((a, b) => b.path.length - a.path.length)
    .map((c) => (c.name ? `${c.name}=${c.value}` : c.value))
    .join("; ");
}

/** 未分区与分区查询可能返回同一条（Chromium 带分区键查询时也会给出未分区 Cookie）。 */
function unique<T extends CookieLike>(list: readonly T[]): T[] {
  const seen = new Set<string>();
  return list.filter((c) => {
    const key = JSON.stringify([c.name, c.domain ?? "", c.path, c.partitionKey ?? null]);
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

/** undefined 表示默认存储；null 表示找不到原标签所在的容器，不能混用默认会话。 */
async function resolveStore(scope: CookieScope): Promise<string | undefined | null> {
  if (scope.storeId) return scope.storeId;
  if (scope.tabId === undefined) return undefined;
  const stores = await browser.cookies.getAllCookieStores();
  return stores.find((store) => store.tabIds.includes(scope.tabId!))?.id ?? null;
}

async function resolvePartition(scope: CookieScope): Promise<chrome.cookies.CookiePartitionKey | undefined> {
  // Chromium 132+ 直接给出标签顶层框架的分区键
  const cookies = browser.cookies as Partial<typeof chrome.cookies>;
  if (scope.tabId !== undefined && typeof cookies.getPartitionKey === "function") {
    try {
      const { partitionKey } = await cookies.getPartitionKey({ tabId: scope.tabId, frameId: 0 });
      if (partitionKey?.topLevelSite) return partitionKey;
    } catch { /* 旧版本或标签已关闭：退回按顶层页面推断 */ }
  }
  if (!scope.topLevelUrl) return undefined;
  try {
    const top = new URL(scope.topLevelUrl);
    return /^https?:$/.test(top.protocol) ? { topLevelSite: top.origin } : undefined;
  } catch { return undefined; }
}

/** 浏览器请求这个 URL 时会带上的 Cookie；读不到返回空列表。 */
async function cookiesFor(url: string, scope: CookieScope): Promise<chrome.cookies.Cookie[]> {
  try {
    const storeId = await resolveStore(scope);
    if (storeId === null) return [];
    const query = { url, ...(storeId ? { storeId } : {}) };
    const unpartitioned = await browser.cookies.getAll(query);
    const partitionKey = await resolvePartition(scope);
    // 顶层站点不是浏览器认可的 site（例如带子域名）时 Chromium 会拒绝，只少了分区 Cookie
    const partitioned = partitionKey ? await browser.cookies.getAll({ ...query, partitionKey }).catch(() => []) : [];
    return unique([...unpartitioned, ...partitioned]);
  } catch {
    return [];
  }
}

export async function cookieHeader(url: string, scope: CookieScope = {}): Promise<string | undefined> {
  return formatCookies(await cookiesFor(url, scope));
}

/** 媒体交接用的结构化 Cookie：保留路径、Secure 与过期时间，由桌面按作用域发送。 */
export async function mediaCookies(url: string, scope: CookieScope = {}): Promise<MediaCookie[]> {
  return (await cookiesFor(url, scope)).map((c) => ({
    name: c.name, value: c.value, path: c.path || "/", secure: c.secure === true,
    ...(typeof c.expirationDate === "number" && Number.isFinite(c.expirationDate) ? { expires: Math.floor(c.expirationDate) } : {}),
  }));
}
