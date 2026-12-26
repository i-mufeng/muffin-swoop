import { browser, isFirefox } from "./browser";
// Service worker：接管浏览器下载、右键菜单、心跳与徽标。
//
// 交接协议（docs/browser-extension.md §3）：先拿住浏览器下载（Chromium 不确定文件名，Firefox 暂停），
// Swoop 确认接手（200）才取消；其它任何情况都放行浏览器下载，用户无感。

import { connectionIssue, ping, refreshCandidates, sendRefresh, sendTask, type BridgeStatus, type ConnectedBridge, type HandoffResult, type TaskBody } from "./api";
import { badgeFor } from "./badge";
import { clearExpiredClicks, consumeBypass, recordClick } from "./bypass";
import { cookieHeader, mediaCookies, type CookieScope } from "./cookies";
import { BYPASS_LIFETIME, downloadResponseSize, knownSize, matchesBypass, matchRefreshCandidate, shouldIntercept, shouldOpenWelcome, manualDownloadBlock, sourcePage, type BypassClick, type RefreshCandidate } from "./rules";
import { loadPageBatch, openPageLinks, savePageResult } from "./page-tasks";
import { clearPagePolicy, recordPagePolicy } from "./page-policy";
import { contextHeaders, safeReferrer, redirectTarget, RedirectLog } from "./request-context";
import { loadSettings, loadState, saveState, type LastResult } from "./settings";
import { MediaCatalog } from "./media-catalog";
import { translate } from "./i18n";

// Chromium 在 15 秒后自行确定文件名，提前给取消或放行浏览器留出时间。
const FILENAME_BUDGET_MS = 13_500;
// 桌面确认窗口 10 秒，另留本机请求、提交和回传时间。
const REFRESH_MIN_BUDGET_MS = 11_000;
const HEARTBEAT_ALARM = "swoop-heartbeat";
const MENU_ID = "swoop-download";
const PAGE_MENU_ID = "swoop-page-links";
const mediaCatalog = new MediaCatalog();

// DownloadItem 的跨站 Referer 往往只剩源站。短暂保留真实点击的页面，页面脚本不能指定来源。
interface SourceClick extends BypassClick {
  tabId: number;
  response?: { requestId: string; size?: number; ranges: boolean } | null;
}
let recentClicks: SourceClick[] = [];
async function rememberSource(click: SourceClick): Promise<void> {
  recentClicks = recentClicks.filter((entry) => entry.at >= Date.now() - BYPASS_LIFETIME).slice(-127);
  recentClicks.push(click);
  if (manualDownloadBlock(click.url, await loadSettings())) recentClicks = recentClicks.filter((entry) => entry !== click);
}

function downloadContext(item: chrome.downloads.DownloadItem, consume = true): { page?: string; size?: number; ranges: boolean; awaitingHeaders: boolean } {
  const referrer = sourcePage(item.referrer);
  recentClicks = recentClicks.filter((entry) => entry.at >= Date.now() - BYPASS_LIFETIME);
  const matches = recentClicks.filter((entry) => matchesBypass(entry, item));
  if (consume) recentClicks = recentClicks.filter((entry) => !matches.includes(entry));
  const pages = new Set(matches.map((entry) => entry.source));
  const page = referrer && referrer !== new URL(referrer).origin + "/" ? referrer : pages.size === 1 ? matches[0]!.source : undefined;
  const sizes = new Set(matches.map((click) => click.response?.size));
  const ranges = pages.size === 1 && matches.every((click) => click.response?.ranges);
  return { page, size: knownSize(item) ?? (pages.size === 1 && sizes.size === 1 ? matches[0]?.response?.size : undefined), ranges,
    awaitingHeaders: matches.some((click) => click.response === undefined) };
}

browser.webRequest.onHeadersReceived.addListener((response) => {
  void recordPagePolicy(response).catch(() => {});
  // Firefox 在 onCreated 时常报告 -1。只取同标签、同次点击和同一重定向链的响应长度。
  if (!browser.downloads.onDeterminingFilename && response.method === "GET") {
    const headers = response.responseHeaders ?? [];
    const size = downloadResponseSize(response.statusCode, headers);
    const ranges = response.statusCode === 206 || headers.some((h) => h.name.toLowerCase() === "accept-ranges" && h.value?.trim().toLowerCase() === "bytes");
    for (const click of recentClicks) {
      if (click.tabId !== response.tabId || click.at < Date.now() - BYPASS_LIFETIME || click.response === null) continue;
      if (click.url !== response.url && click.response?.requestId !== response.requestId) continue;
      if (click.response && click.response.requestId !== response.requestId) click.response = null;
      else click.response = { requestId: response.requestId, size, ranges };
    }
  }
  void mediaCatalog.capture(response);
}, { urls: ["http://*/*", "https://*/*"] }, ["responseHeaders"]);
browser.tabs.onRemoved.addListener((tabId) => {
  void mediaCatalog.clearTab(tabId);
  void clearPagePolicy(tabId).catch(() => {});
});
browser.tabs.onUpdated.addListener((tabId, change) => { if (change.url) void mediaCatalog.clearTab(tabId); });

// ---- 心跳与徽标 ----

async function refreshBadge(): Promise<void> {
  const [settings, state] = await Promise.all([loadSettings(), loadState()]);
  const badge = badgeFor(state, settings.enabled, settings.language);
  await Promise.all([
    browser.action.setBadgeText({ text: badge.text }),
    browser.action.setBadgeBackgroundColor({ color: badge.color }),
    browser.action.setTitle({ title: badge.title }),
  ]);
}

async function heartbeat(): Promise<BridgeStatus> {
  const settings = await loadSettings();
  const connection = settings.enabled ? (await ping(settings.port)).status : "offline";
  await saveState({ connection });
  await refreshBadge();
  await mediaCatalog.cleanup().catch(() => {});
  return connection;
}

// 连续设置事件必须串行更新，避免 removeAll 与另一轮 create 交错。
let menuRefresh: Promise<void> = Promise.resolve();
function refreshMenus(): Promise<void> {
  menuRefresh = menuRefresh.catch(() => {}).then(async () => {
    const { language } = await loadSettings();
    await browser.contextMenus.removeAll();
    await browser.contextMenus.create({ id: MENU_ID, title: translate("用 Swoop 下载", language), contexts: ["link", "image", "video", "audio"] });
    await browser.contextMenus.create({ id: PAGE_MENU_ID, title: translate("用 Swoop 下载本页链接…", language), contexts: ["page", "link", "image", "video", "audio"] });
  });
  return menuRefresh;
}
function setup(): void {
  // MV3 的 service worker 空闲会被回收，setInterval 不可靠；alarms 最短 30 秒
  void browser.alarms.create(HEARTBEAT_ALARM, { periodInMinutes: isFirefox ? 1 : 0.5 });
  void heartbeat();
  void refreshMenus().catch((error: unknown) => console.warn("Swoop context menu refresh failed", error));
}

browser.runtime.onInstalled.addListener((details) => {
  setup();
  if (details && shouldOpenWelcome(details.reason, details.previousVersion, browser.runtime.getManifest().version)) {
    void browser.tabs.create({ url: browser.runtime.getURL("welcome.html") });
  }
});
browser.runtime.onStartup.addListener(setup);
browser.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name !== HEARTBEAT_ALARM) return;
  void heartbeat();
  void clearExpiredClicks().catch(() => {});
});
// 设置页改了端口/开关：立刻重新探测
browser.storage.onChanged.addListener((changes, area) => {
  if (area === "sync") void heartbeat();
  if (area === "sync" && changes.language) {
    void refreshMenus().catch((error: unknown) => console.warn("Swoop context menu refresh failed", error));
  }
});
// 仅扩展自己的页面可请求读取 / 提交，内容页面不能伪造来源页。
browser.runtime.onMessage.addListener((msg: unknown, sender, sendResponse) => {
  const request = msg as { type?: string; tabId?: number; batchId?: string; url?: string; at?: number } | null;
  if (request?.type === "bypass-link" || request?.type === "clear-bypass-link" || request?.type === "link-source") {
    if (sender.id !== browser.runtime.id || sender.tab?.id === undefined || sender.tab.incognito ||
        !sender.url || !/^https?:\/\//.test(sender.url) || typeof request.url !== "string" ||
        !/^https?:\/\//.test(request.url) || typeof request.at !== "number" || !Number.isFinite(request.at)) return false;
    const source = sourcePage(sender.url);
    if (!source) return false;
    const click = { url: request.url, source, tabId: sender.tab.id, at: Math.min(request.at, Date.now()) };
    const work = [];
    if (request.type !== "bypass-link") work.push(rememberSource(click));
    if (request.type !== "link-source") work.push(recordClick(click, request.type === "bypass-link"));
    void Promise.all(work)
      .then(() => sendResponse(true), () => sendResponse(false));
    return true;
  }
  if (!sender.url?.startsWith(browser.runtime.getURL(""))) return false;
  if (request?.type === "refresh") {
    void heartbeat().then(sendResponse);
    return true;
  }
  if (request?.type === "collect-page" && Number.isInteger(request.tabId)) {
    void openPageLinks(request.tabId!).then(sendResponse);
    return true;
  }
  if (request?.type === "open-media" && Number.isInteger(request.tabId)) {
    void mediaCatalog.open(request.tabId!).then(sendResponse);
    return true;
  }
  if (request?.type === "media-count" && Number.isInteger(request.tabId)) {
    void mediaCatalog.read(request.tabId!).then(({ candidates }) => sendResponse({ ok: true, count: candidates.length }))
      .catch((error) => sendResponse({ ok: false, error: error instanceof Error ? error.message : "无法读取媒体" }));
    return true;
  }
  if (request?.type === "submit-page-link" && typeof request.batchId === "string" && typeof request.url === "string") {
    void submitPageLink(request.batchId, request.url)
      .then(sendResponse).catch(() => sendResponse({ ok: false, error: "提交失败，请先检查 Swoop 任务列表再重试" }));
    return true;
  }
  return false;
});

// ---- 交接 ----

/** cookies 为 false 时不读取浏览器 Cookie（隐身窗口的手动提交）。 */
async function buildTask(url: string, referrer: string | undefined, cookies: CookieScope | false, referrerPolicy?: string,
  media?: { structured: boolean }): Promise<TaskBody> {
  // FTP 使用独立协议认证；不能把网页会话、Referer 或 UA 交给 FTP 服务。
  const parsed = new URL(url);
  if (/^ftps?:$/.test(parsed.protocol)) return { url: parsed.href, headers: [] };
  const body: TaskBody = { url, referrer: safeReferrer(url, referrer, referrerPolicy), headers: [] };
  // 媒体清单的 Cookie 以结构化字段交给桌面，按路径、Secure 和过期时间发送；旧桌面只认 Cookie 头
  if (cookies && media?.structured) {
    const list = await mediaCookies(url, cookies);
    if (list.length) body.media_cookies = list;
    body.headers = contextHeaders(navigator.userAgent);
  } else {
    body.headers = contextHeaders(navigator.userAgent, cookies ? await cookieHeader(url, cookies) : undefined);
  }
  return body;
}

async function record(url: string, result: HandoffResult, fellBack: boolean): Promise<void> {
  // 用户在 Swoop 里取消或没有确认：浏览器照常下载是用户的选择，不记成交接失败
  if (!result.ok && result.handedBack) {
    await saveState({ connection: "connected" });
    await refreshBadge();
    return;
  }
  // 被拒绝的手动 FTP 凭据链接也不能留在扩展会话记录中。
  if (/^ftps?:/i.test(url.trimStart())) {
    try { const safe = new URL(url); safe.username = ""; safe.password = ""; url = safe.href; } catch { url = ""; }
  }
  const lastResult: LastResult = result.ok
    ? { ok: true, url, fileName: result.fileName, size: result.size, fellBack: false, at: Date.now() }
    : { ok: false, url, error: result.error, fellBack, at: Date.now() };
  await saveState({ lastResult, unseenFailure: !result.ok,
    ...(result.ok ? { connection: "connected" } : result.error === connectionIssue.legacy ? { connection: "legacy" } : {}),
  });
  await refreshBadge();
}

/** 过滤并确认 Swoop 在线；返回 undefined 表示这次下载不碰。 */
async function readyToTake(item: chrome.downloads.DownloadItem, deadline?: number): Promise<ConnectedBridge | undefined> {
  const settings = await loadSettings();
  if (!shouldIntercept(item, settings).take) return undefined;
  if (await consumeBypass(item)) return undefined;
  // Swoop 没开就完全不碰这次下载
  const probeMs = deadline === undefined ? 800 : Math.min(800, deadline - performance.now());
  if (probeMs <= 0) return undefined;
  const bridge = await ping(settings.port, probeMs);
  if (bridge.status !== "connected") {
    await saveState({ connection: bridge.status });
    await refreshBadge();
    return undefined;
  }
  return bridge;
}

// Firefox 的下载项没有 finalUrl，url 是跳转后的地址，只能从重定向记录里还原原始链接
const redirects = new RedirectLog();
if (!browser.downloads.onDeterminingFilename && browser.webRequest.onBeforeRedirect) {
  browser.webRequest.onBeforeRedirect.addListener((details) => redirects.record(details.url, details.redirectUrl),
    { urls: ["http://*/*", "https://*/*"] });
}

/** Firefox 事件页空闲后会被回收，等待中的 fetch 随之中断。
 *  等 Swoop 回答（询问模式最长 15 秒 + ask_wait_secs）期间每 20 秒调用一次扩展 API 重置空闲计时。 */
const KEEP_ALIVE_MS = 20_000;
async function keepingAlive<T>(work: Promise<T>): Promise<T> {
  const timer = setInterval(() => { void browser.runtime.getPlatformInfo().catch(() => {}); }, KEEP_ALIVE_MS);
  try {
    return await work;
  } finally {
    clearInterval(timer);
  }
}

/** Firefox 只有重定向后的 URL。先还原原始链接，让接管规则、Alt 点击、刷新匹配和 Cookie 使用同一条跳转链。 */
function withOriginalUrl(item: chrome.downloads.DownloadItem): chrome.downloads.DownloadItem {
  if (item.finalUrl) return item;
  const original = redirects.originalUrl(item.url);
  return original ? { ...item, url: original, finalUrl: item.url } : item;
}

async function waitForPartialData(id: number): Promise<chrome.downloads.DownloadItem | undefined> {
  // Firefox 将 pause 实现为取消传输。第一批字节写入后，浏览器才能从部分文件恢复。
  let progressed;
  for (let attempt = 0; attempt < 30; attempt++) {
    const [current] = await browser.downloads.search({ id });
    if (!current || current.state !== "in_progress") return undefined;
    const item = withOriginalUrl(current);
    if (item.bytesReceived > 0) {
      progressed = item;
      // Firefox 可在首次进度事件之后才递送 onHeadersReceived。
      if (item.canResume || !downloadContext(item, false).awaitingHeaders) return item;
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  return progressed;
}

// 事件里的 filename 是建议名。重新查询得到的 filename 是实际目标路径，有值时 Chromium 已自行放行。
function waitingForFilename(current: chrome.downloads.DownloadItem | undefined): boolean {
  return current?.state === "in_progress" && !current.paused && !current.filename;
}

async function submitAutomatic(bridge: ConnectedBridge, body: TaskBody, id: number, deadline?: number,
  firefoxRanges?: boolean): Promise<HandoffResult | undefined> {
  const timeoutError = { ok: false, error: "Swoop 响应超时，请先检查任务列表再重试" } as const;
  try {
    let match: RefreshCandidate | undefined;
    if (bridge.refreshPending) {
      const lookupMs = deadline === undefined ? 1500 : Math.min(1500, deadline - performance.now());
      if (lookupMs <= 0) return timeoutError;
      const candidates = await refreshCandidates(bridge, lookupMs);
      if (!candidates.length) return { ok: false, error: "刷新地址请求已失效" };
      const found = matchRefreshCandidate(candidates, body.filename, body.size, body.source_page);
      if (found === "ambiguous") return { ok: false, error: "有多个待刷新的任务符合本次下载，请在 Swoop 中只保留一个待刷新任务" };
      if (found === "incomplete") return { ok: false, error: "缺少文件名、大小或来源页，无法确认要刷新的任务" };
      match = found;
    }
    // 设置、Cookie 和候选查询期间，浏览器可能已经完成或取消下载。最后一次异步查询后再计算提交预算。
    if (deadline !== undefined) {
      if (performance.now() >= deadline) return;
      const [current] = await browser.downloads.search({ id }).catch(() => []);
      if (!waitingForFilename(current)) return;
    }
    const remaining = deadline === undefined ? 15_000 : deadline - performance.now();
    if (remaining <= 0 || (match && remaining < REFRESH_MIN_BUDGET_MS)) return timeoutError;
    if (firefoxRanges !== undefined) {
      if (match && !firefoxRanges) {
        return { ok: false, error: "浏览器无法在确认期间暂停并恢复此下载" };
      }
      try { await browser.downloads.pause(id); }
      catch { return { ok: false, error: "浏览器无法在确认期间暂停并恢复此下载" }; }
    }
    const result = match ? await sendRefresh(bridge, body, match, remaining) : await sendTask(bridge, body, deadline);
    if (firefoxRanges !== undefined && !result.ok) await browser.downloads.resume(id).catch(() => {});
    return result;
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : "无法连接 Swoop" };
  }
}

// cancel() 对已完成的下载也会正常返回。只清理确认已取消的记录，绝不删除已经保存的文件。
async function cancelChromiumDownload(id: number, deadline: number): Promise<boolean> {
  for (let attempt = 0; attempt < 2; attempt++) {
    await browser.downloads.cancel(id).catch(() => {});
    const [current] = await browser.downloads.search({ id });
    if (!current) return true;
    if (current.state === "interrupted") {
      if (current.error === "USER_CANCELED") await browser.downloads.erase({ id }).catch(() => {});
      return true;
    }
    if (!waitingForFilename(current) || performance.now() >= deadline) break;
  }
  return false;
}

/** 提交给 Swoop；接手成功就取消并抹掉浏览器下载，返回 true。 */
async function handOff(item: chrome.downloads.DownloadItem, bridge: ConnectedBridge, deadline?: number, holdFirefox = false): Promise<boolean> {
  if (holdFirefox && (!(item.bytesReceived > 0) || downloadContext(item, false).awaitingHeaders)) {
    const progressed = await waitForPartialData(item.id);
    if (!progressed) return false;
    item = progressed;
  }
  // Firefox 容器的下载自带 cookieStoreId。下载是顶层导航，浏览器按请求地址自己的站点选 CHIPS 分区
  // （跳转后按目标站点）；发起下载的页面只决定 Referer，用它选分区会拿到别的站点下的分区 Cookie
  const storeId = (item as { cookieStoreId?: string }).cookieStoreId || undefined;
  const scope = (url: string): CookieScope => ({ storeId, topLevelUrl: url });
  const url = item.url;
  const body = await buildTask(url, item.referrer, scope(url));
  // 已登录站点常跳到另一个域名再发文件，那个域名的登录 Cookie 也要交给 Swoop
  const target = redirectTarget(url, item.finalUrl || redirects.finalUrl(url));
  const targetCookie = target ? await cookieHeader(target, scope(target)) : undefined;
  if (target && targetCookie) body.redirect_cookies = [[new URL(target).origin, targetCookie]];
  body.mime = item.mime || undefined;
  const context = downloadContext(item);
  body.size = context.size;
  body.source_page = context.page;
  body.filename = item.filename?.split(/[\\/]/).pop() || undefined;
  if (bridge.askWaitSecs > 0) body.await_user = true;
  const firefoxRanges = holdFirefox ? context.ranges || !!item.canResume : undefined;
  const submitted = submitAutomatic(bridge, body, item.id, deadline, firefoxRanges);
  const result = await (deadline === undefined ? keepingAlive(submitted) : submitted);
  if (!result) return false;

  if (result.ok) {
    if (deadline !== undefined) {
      // 事件循环繁忙时，成功响应可能先于已到期的定时器被处理。此时绝不能再取消浏览器下载。
      if (performance.now() >= deadline) return false;
      if (!await cancelChromiumDownload(item.id, deadline).catch(() => false)) {
        await record(url, { ok: false, error: "Swoop 已接收任务，但无法确认浏览器已取消下载，请检查是否重复" }, false).catch(() => {});
        return true;
      }
    } else {
      await browser.downloads.cancel(item.id).catch(() => {});
      await browser.downloads.erase({ id: item.id }).catch(() => {});
    }
  }
  await record(url, result, true).catch(() => {});
  return result.ok;
}

// Chromium 的计时早于扩展收到回调。用下载开始时间扣除唤醒、排队等耗时，之后用单调时钟计时。
async function onDeterminingFilename(item: chrome.downloads.DownloadItem): Promise<boolean> {
  const started = Date.parse(item.startTime);
  const age = Number.isFinite(started) ? Math.max(0, Date.now() - started) : 0;
  if (age >= FILENAME_BUDGET_MS) return false;
  const deadline = performance.now() + FILENAME_BUDGET_MS - age;
  const bridge = await readyToTake(item, deadline);
  return bridge !== undefined && handOff(item, bridge, deadline);
}

// Firefox 没有 onDeterminingFilename：下载已开始，先暂停，确认接手再取消，否则恢复。
async function onDownloadCreated(item: chrome.downloads.DownloadItem): Promise<void> {
  item = withOriginalUrl(item);
  const bridge = await readyToTake(item);
  if (bridge === undefined) return;
  if (bridge.refreshPending) {
    await handOff(item, bridge, undefined, true);
    return;
  }
  try {
    await browser.downloads.pause(item.id);
  } catch {
    // 小文件可能已经下完，交给浏览器即可
    return;
  }
  if (!(await handOff(item, bridge).catch(() => false))) await browser.downloads.resume(item.id).catch(() => {});
}

if (browser.downloads.onDeterminingFilename) {
  browser.downloads.onDeterminingFilename.addListener((item, suggest) => {
    void onDeterminingFilename(item).catch(() => false).then((taken) => { if (!taken) suggest(); });
    return true;
  });
} else {
  browser.downloads.onCreated.addListener((item) => {
    void onDownloadCreated(item);
  });
}

interface ManualSubmission {
  url: string;
  /** 发起页面（可能是框架页），只用来生成安全的 Referer */
  referrer?: string;
  incognito: boolean;
  tabId?: number;
  /** 标签的顶层页面，用于推断分区 Cookie */
  pageUrl?: string;
  referrerPolicy?: string;
  hint?: Pick<TaskBody, "mime" | "size" | "media">;
}

async function submitManual({ url, referrer, incognito, tabId, pageUrl, referrerPolicy, hint }: ManualSubmission): Promise<HandoffResult> {
  const settings = await loadSettings();
  const blocked = manualDownloadBlock(url, settings);
  if (blocked) return { ok: false, error: blocked };
  if (/^ftps?:$/.test(new URL(url).protocol) && !/^https?:\/\//i.test(referrer ?? "")) {
    return { ok: false, error: "请在普通网页上使用此功能" };
  }
  const bridge = await ping(settings.port);
  if (bridge.status !== "connected") {
    await saveState({ connection: bridge.status });
    return { ok: false, error: connectionIssue[bridge.status] };
  }
  if (hint?.media && !bridge.mediaHandoff) return { ok: false, error: "当前 Swoop 尚不支持媒体接收，请更新后重试" };
  // 隐身下载沿用原有边界：主动提交 URL，但不向桌面应用传递隐身 Cookie。
  const scope: CookieScope | false = !incognito && { tabId, topLevelUrl: pageUrl };
  const body = await buildTask(url, referrer, scope, referrerPolicy, hint?.media ? { structured: bridge.mediaCookies } : undefined);
  if (!incognito && !hint?.media && /^https?:/i.test(url)) body.source_page = sourcePage(referrer);
  Object.assign(body, hint);
  // Cookie / 探测期间用户也可能关闭接管，发送前再检查一次。
  const current = await loadSettings();
  const changed = manualDownloadBlock(url, current);
  if (changed) return { ok: false, error: changed };
  if (current.port !== bridge.port) return { ok: false, error: "桥接端口已更改，请重试" };
  return sendTask(bridge, body);
}

const pageSubmissions = new Map<string, Promise<HandoffResult>>();
function submitPageLink(batchId: string, url: string): Promise<HandoffResult> {
  const key = JSON.stringify([batchId, url]);
  const existing = pageSubmissions.get(key);
  if (existing) return existing;
  const pending = doSubmitPageLink(batchId, url).finally(() => pageSubmissions.delete(key));
  pageSubmissions.set(key, pending);
  return pending;
}

async function doSubmitPageLink(batchId: string, url: string): Promise<HandoffResult> {
  const batch = await loadPageBatch(batchId);
  if (!batch) return { ok: false, error: "此链接列表已过期，请返回原网页重新提取" };
  const link = batch.links.find((link) => link.url === url);
  if (!link) return { ok: false, error: "链接不在本页列表中" };
  const previous = batch.results?.[url];
  if (previous?.ok) return previous;
  if (batch.kind === "media" && !(await loadSettings()).detectMedia) return { ok: false, error: "媒体检测已关闭" };
  try {
    const tab = await browser.tabs.get(batch.tabId);
    // 不允许原标签跳到另一个页面后继续使用旧会话上下文。
    if (tab.url !== batch.pageUrl || tab.incognito !== batch.incognito) {
      return { ok: false, error: "原网页已变化，请重新提取链接" };
    }
  } catch { return { ok: false, error: "原网页已关闭，请重新打开后提取链接" }; }
  const result = await submitManual({
    url, referrer: batch.pageUrl, incognito: batch.incognito, tabId: batch.tabId, pageUrl: batch.pageUrl,
    referrerPolicy: link.referrerPolicy, hint: { mime: link.mime, size: link.size, media: link.media },
  });
  await savePageResult(batch, url, result);
  await record(url, result, false);
  return result;
}

async function onMenuClicked(info: chrome.contextMenus.OnClickData, tab?: chrome.tabs.Tab): Promise<void> {
  if (info.menuItemId === PAGE_MENU_ID) {
    if (tab?.id !== undefined) {
      const opened = await openPageLinks(tab.id);
      if (!opened.ok) await record(info.pageUrl ?? "", opened, false);
    }
    return;
  }
  if (info.menuItemId !== MENU_ID) return;
  const url = info.linkUrl ?? info.srcUrl ?? "";
  const result = await submitManual({
    url, referrer: info.frameUrl ?? info.pageUrl, incognito: tab?.incognito ?? false, tabId: tab?.id, pageUrl: tab?.url ?? info.pageUrl,
  });
  await record(url, result, false);
}

browser.contextMenus.onClicked.addListener((info, tab) => {
  void onMenuClicked(info, tab);
});
