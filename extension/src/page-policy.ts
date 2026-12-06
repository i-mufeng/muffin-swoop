import { browser } from "./browser";
import { parseReferrerPolicy } from "./request-context";
// 记录每个标签页文档响应头里的 Referrer-Policy，供“下载本页链接”在链接属性和 meta 都没声明时使用。
// Service worker 随时可能被回收，所以存进 storage.session；关标签时清理。

const PREFIX = "page-policy:";

interface HeaderResponse {
  tabId: number;
  type?: string;
  url: string;
  statusCode?: number;
  responseHeaders?: { name: string; value?: string }[];
}

interface Recorded { url: string; policy: string }

function header(response: HeaderResponse, name: string): string | undefined {
  return response.responseHeaders?.find((h) => h.name.toLowerCase() === name)?.value;
}

/** 顶层文档的响应：有策略就记下，没有就清掉旧记录（新文档不再受上一个页面的策略约束）。 */
export async function recordPagePolicy(response: HeaderResponse): Promise<void> {
  if (response.type !== "main_frame" || response.tabId < 0) return;
  // 重定向与下载响应不会成为标签里的文档
  if (response.statusCode !== undefined && (response.statusCode < 200 || response.statusCode >= 300)) return;
  if (/^\s*attachment/i.test(header(response, "content-disposition") ?? "")) return;
  const key = PREFIX + response.tabId;
  const policy = parseReferrerPolicy(header(response, "referrer-policy"));
  if (policy) await browser.storage.session.set({ [key]: { url: response.url, policy } satisfies Recorded });
  else await browser.storage.session.remove(key);
}

/** 当前页面的响应头策略；记录不属于同源文档（例如来自前进后退缓存的另一页）时不使用。 */
export async function pagePolicy(tabId: number, pageUrl: string): Promise<string | undefined> {
  const key = PREFIX + tabId;
  const recorded = (await browser.storage.session.get(key))[key] as Recorded | undefined;
  if (!recorded) return undefined;
  try {
    return new URL(recorded.url).origin === new URL(pageUrl).origin ? recorded.policy : undefined;
  } catch { return undefined; }
}

export async function clearPagePolicy(tabId: number): Promise<void> {
  await browser.storage.session.remove(PREFIX + tabId);
}
