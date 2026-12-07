import { beforeEach, describe, expect, it, vi } from "vitest";
import type { HandoffResult } from "./api";
import { readFileSync } from "node:fs";
import { DEFAULT_SETTINGS } from "./settings";

const protocol = JSON.parse(readFileSync(new URL("../test-fixtures/bridge-protocol.json", import.meta.url), "utf8"));

let message: (msg: unknown, sender: { url: string }, reply: (value: unknown) => void) => boolean;
let installed: (details?: { reason: string; previousVersion?: string }) => void;
let startup: () => void;
let storageChanged: (changes: Record<string, { newValue: unknown }>, area: string) => void;
let capture: (response: unknown) => void;
let redirected: (details: { url: string; redirectUrl: string }) => void;
let closeTab: (tabId: number) => void;
let menuClicked: (info: Partial<chrome.contextMenus.OnClickData>, sourceTab?: typeof tab) => void;
let session: Record<string, unknown>;
let settings: Record<string, unknown>;
const pageUrl = "https://example.com/page?token=secret#top";
const taskUrl = "https://cdn.example.com/file.zip";
const extUrl = "chrome-extension://swoop/";
const tab = { id: 1, url: pageUrl, windowId: 2, incognito: false };
const chromeMock = {
  runtime: {
    getURL: (path: string) => extUrl + path,
    getManifest: () => ({ version: "0.4.0" }),
    getPlatformInfo: vi.fn(async () => ({ os: "win" })),
    onMessage: { addListener: vi.fn((handler) => { message = handler; }) },
    onInstalled: { addListener: vi.fn((handler) => { installed = handler; }) },
    onStartup: { addListener: vi.fn((handler) => { startup = handler; }) },
  },
  action: { setBadgeText: vi.fn(), setBadgeBackgroundColor: vi.fn(), setTitle: vi.fn() },
  storage: {
    sync: { get: vi.fn(async () => settings) },
    session: {
      get: vi.fn(async (keys: string[] | string | null) => keys === null ? { ...session }
        : Object.fromEntries((typeof keys === "string" ? [keys] : keys).map((key) => [key, session[key]]))),
      set: vi.fn(async (values: Record<string, unknown>) => { Object.assign(session, structuredClone(values)); }),
      remove: vi.fn(async (keys: string[] | string) => { (typeof keys === "string" ? [keys] : keys).forEach((key) => delete session[key]); }),
    },
    onChanged: { addListener: vi.fn((handler) => { storageChanged = handler; }) },
  },
  alarms: { create: vi.fn(), onAlarm: { addListener: vi.fn() } },
  tabs: { get: vi.fn(async () => tab), create: vi.fn(async () => ({})),
    onRemoved: { addListener: vi.fn((handler) => { closeTab = handler; }) }, onUpdated: { addListener: vi.fn() },
  },
  webRequest: {
    onHeadersReceived: { addListener: vi.fn((handler) => { capture = handler; }) },
    onBeforeRedirect: { addListener: vi.fn((handler) => { redirected = handler; }) },
  },
  scripting: { executeScript: vi.fn(async () => [{ result: {
    pageUrl, title: "文件列表", links: [{ url: taskUrl, title: "下载" }], truncated: false,
  } }]) },
  cookies: {
    getAllCookieStores: vi.fn(async () => [{ id: "container-2", tabIds: [1] }]),
    getAll: vi.fn(async () => [{ name: "session", value: "test", path: "/", domain: "cdn.example.com", secure: true, expirationDate: 1893456000.5 }]),
  },
  contextMenus: { removeAll: vi.fn(async () => {}), create: vi.fn(), onClicked: { addListener: vi.fn((handler) => { menuClicked = handler; }) } },
  downloads: {
    onCreated: { addListener: vi.fn((handler) => { created = handler; }) } as { addListener: ReturnType<typeof vi.fn> },
    onDeterminingFilename: { addListener: vi.fn((handler) => { determining = handler; }) } as { addListener: ReturnType<typeof vi.fn> } | undefined,
    pause: vi.fn(async () => {}), resume: vi.fn(async () => {}), cancel: vi.fn(async () => {}), erase: vi.fn(async () => []),
  },
};
const onDeterminingFilename = chromeMock.downloads.onDeterminingFilename;
let created: (item: chrome.downloads.DownloadItem) => void;
let determining: (item: chrome.downloads.DownloadItem, suggest: () => void) => boolean;
const download = {
  id: 7, url: taskUrl, finalUrl: taskUrl, referrer: pageUrl, mime: "application/zip", fileSize: 42, totalBytes: 42, incognito: false,
} as chrome.downloads.DownloadItem;
const posts = () => vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === "POST");

function request<T>(body: unknown, url = extUrl + "links.html"): Promise<T> {
  return new Promise((resolve) => { if (!message(body, { url }, (result) => resolve(result as T))) resolve(undefined as T); });
}

beforeEach(async () => {
  vi.resetModules();
  vi.clearAllMocks();
  session = {};
  settings = { ...DEFAULT_SETTINGS };
  chromeMock.downloads.onDeterminingFilename = onDeterminingFilename;
  vi.stubGlobal("chrome", chromeMock);
  vi.stubGlobal("browser", undefined);
  vi.stubGlobal("navigator", { userAgent: "Browser/1" });
  vi.stubGlobal("fetch", vi.fn(async (url: string) => url.endsWith("/ping")
    ? Response.json(protocol.ping) : Response.json(protocol.responses.accepted.body)));
  await import("./background");
});

describe("后台入口与桥接", () => {
  it("首次安装与次版本更新打开欢迎页，补丁更新不打开", () => {
    installed({ reason: "install" });
    expect(chromeMock.tabs.create).toHaveBeenCalledWith({ url: extUrl + "welcome.html" });
    chromeMock.tabs.create.mockClear();
    installed({ reason: "update", previousVersion: "0.4.0" });
    expect(chromeMock.tabs.create).not.toHaveBeenCalled();
    installed({ reason: "update", previousVersion: "0.3.2" });
    expect(chromeMock.tabs.create).toHaveBeenCalledTimes(1);
  });
  it("安装与连续语言变更串行重建菜单，最后保留最新语言", async () => {
    let finish!: () => void;
    chromeMock.contextMenus.removeAll.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
    installed();
    await vi.waitFor(() => expect(chromeMock.contextMenus.removeAll).toHaveBeenCalledTimes(1));
    settings.language = "zh-CN";
    storageChanged({ language: { newValue: "zh-CN" } }, "sync");
    settings.language = "en-US";
    storageChanged({ language: { newValue: "en-US" } }, "sync");
    expect(chromeMock.contextMenus.create).not.toHaveBeenCalled();
    expect(chromeMock.contextMenus.removeAll).toHaveBeenCalledTimes(1);
    finish();
    await vi.waitFor(() => expect(chromeMock.contextMenus.create).toHaveBeenCalledTimes(6));
    expect(chromeMock.contextMenus.removeAll).toHaveBeenCalledTimes(3);
    expect(chromeMock.contextMenus.create.mock.calls.at(-1)![0].title).toBe("Download page links with Swoop…");
  });
  it("安装、语言变更与重启按保存语言刷新菜单和工具栏，不改菜单 ID", async () => {
    installed();
    await vi.waitFor(() => expect(chromeMock.contextMenus.create).toHaveBeenCalledTimes(2));
    expect(chromeMock.contextMenus.create.mock.calls[0]![0]).toMatchObject({ id: "swoop-download", title: "用 Swoop 下载" });
    settings.language = "en-US";
    storageChanged({ language: { newValue: "en-US" } }, "sync");
    await vi.waitFor(() => expect(chromeMock.contextMenus.create).toHaveBeenCalledTimes(4));
    expect(chromeMock.contextMenus.create.mock.calls.slice(-2).map(([menu]) => [menu.id, menu.title])).toEqual([
      ["swoop-download", "Download with Swoop"], ["swoop-page-links", "Download page links with Swoop…"],
    ]);
    await vi.waitFor(() => expect(chromeMock.action.setTitle).toHaveBeenLastCalledWith({ title: "Swoop: Connected" }));
    vi.resetModules();
    await import("./background");
    startup();
    await vi.waitFor(() => expect(chromeMock.contextMenus.create).toHaveBeenCalledTimes(6));
    expect(chromeMock.contextMenus.create.mock.calls.at(-1)![0].title).toBe("Download page links with Swoop…");
    expect(chromeMock.contextMenus.removeAll).toHaveBeenCalledTimes(3);
    settings.language = "zh-CN";
    storageChanged({ language: { newValue: "zh-CN" } }, "sync");
    await vi.waitFor(() => expect(chromeMock.contextMenus.create).toHaveBeenCalledTimes(8));
    expect(chromeMock.contextMenus.create.mock.calls.at(-1)![0].title).toBe("用 Swoop 下载本页链接…");
  });
  it("安装注册两个可达菜单，弹窗提取入口打开扩展选择页", async () => {
    installed();
    await vi.waitFor(() => expect(chromeMock.contextMenus.create).toHaveBeenCalledTimes(2));
    const reply = await request<{ ok: true; batch: { id: string } }>({ type: "collect-page", tabId: 1 });
    expect(reply.ok).toBe(true);
    expect(chromeMock.tabs.create).toHaveBeenCalledWith({ url: `${extUrl}links.html?batch=${reply.batch.id}`, windowId: 2 });
    expect(chromeMock.scripting.executeScript).toHaveBeenCalledWith(expect.objectContaining({ target: { tabId: 1 } }));
  });
  it("仅扩展页面可提取；停用时不执行网页脚本", async () => {
    expect(await request({ type: "collect-page", tabId: 1 }, pageUrl)).toBeUndefined();
    settings.enabled = false;
    expect(await request({ type: "collect-page", tabId: 1 })).toMatchObject({ ok: false });
    expect(chromeMock.scripting.executeScript).not.toHaveBeenCalled();
  });
  it("发送实际协议、正确 Cookie 容器与安全 Referer，重复请求及刷新后成功项不再提交", async () => {
    const reply = await request<{ batch: { id: string } }>({ type: "collect-page", tabId: 1 });
    const payload = { type: "submit-page-link", batchId: reply.batch.id, url: taskUrl };
    const results = await Promise.all([request<HandoffResult>(payload), request<HandoffResult>(payload)]);
    expect(results).toEqual([{ ok: true, fileName: "file.zip", size: 42 }, { ok: true, fileName: "file.zip", size: 42 }]);
    expect(chromeMock.cookies.getAll).toHaveBeenCalledWith({ url: taskUrl, storeId: "container-2" });
    const posts = () => vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === "POST");
    expect(posts()).toHaveLength(1);
    expect(JSON.parse(posts()[0]![1]!.body as string)).toEqual(protocol.requests.page_link);
    // 分区 Cookie 按原网页的顶层站点查询
    expect(chromeMock.cookies.getAll).toHaveBeenCalledWith({ url: taskUrl, storeId: "container-2", partitionKey: { topLevelSite: "https://example.com" } });
    await request(payload);
    const { loadPageBatch } = await import("./page-tasks");
    const { LinkBatch } = await import("./batch");
    const stored = (await loadPageBatch(reply.batch.id))!;
    const restored = new LinkBatch(stored.links, stored.results);
    restored.select([taskUrl], true);
    expect(restored.pending).toEqual([]);
    expect(posts()).toHaveLength(1);
  });
  it("逐项失败可重试，列表外链接不会提交", async () => {
    const reply = await request<{ batch: { id: string } }>({ type: "collect-page", tabId: 1 });
    const payload = { type: "submit-page-link", batchId: reply.batch.id, url: taskUrl };
    vi.mocked(fetch).mockImplementation(async (url) => String(url).endsWith("/ping")
      ? Response.json({ app: "swoop" }) : Response.json({ error: "登录过期" }, { status: 422 }));
    expect(await request(payload)).toEqual({ ok: false, error: "登录过期" });
    expect(await request({ ...payload, url: "https://other.example/file" })).toMatchObject({ ok: false });
    vi.mocked(fetch).mockImplementation(async (url) => String(url).endsWith("/ping")
      ? Response.json({ app: "swoop" }) : Response.json({ id: null, file_name: "file.zip", size: null }));
    expect(await request(payload)).toEqual({ ok: true, fileName: "file.zip", size: null });
    expect(vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(2);
  });
  it("HTTP(S) 网页中的 FTP(S) 链接按空头协议提交，不读取浏览器 Cookie", async () => {
    const urls = ["ftp://files.example.com/archive.zip", "ftps://files.example.com/archive.zip"];
    chromeMock.scripting.executeScript.mockResolvedValueOnce([{ result: {
      pageUrl, title: "FTP 下载", links: urls.map((url) => ({ url, title: "下载" })), truncated: false,
    } }]);
    const reply = await request<{ batch: { id: string; links: { url: string }[] } }>({ type: "collect-page", tabId: 1 });
    expect(reply.batch.links.map((link) => link.url)).toEqual(urls);
    for (const url of urls) {
      expect(await request({ type: "submit-page-link", batchId: reply.batch.id, url })).toMatchObject({ ok: true });
    }
    const posts = vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === "POST");
    expect(posts.map(([, init]) => JSON.parse(init!.body as string))).toEqual(urls.map((url) => ({ url, headers: [] })));
    expect(JSON.parse(posts[0]![1]!.body as string)).toEqual(protocol.requests.ftp);
    expect(chromeMock.cookies.getAllCookieStores).not.toHaveBeenCalled();
    expect(chromeMock.cookies.getAll).not.toHaveBeenCalled();
  });
  it("右键 FTP(S) 手动提交不携带网页来源、UA 或 Cookie", async () => {
    for (const protocol of ["ftp", "ftps"]) {
      const url = `${protocol}://files.example.com/file.zip`;
      menuClicked({ menuItemId: "swoop-download", linkUrl: ` ${url} `, pageUrl }, tab);
      await vi.waitFor(() => expect(session.lastResult).toMatchObject({ ok: true, url }));
    }
    const posts = vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === "POST");
    expect(posts.map(([, init]) => JSON.parse(init!.body as string))).toEqual([
      { url: "ftp://files.example.com/file.zip", headers: [] }, { url: "ftps://files.example.com/file.zip", headers: [] },
    ]);
    expect(chromeMock.cookies.getAllCookieStores).not.toHaveBeenCalled();
    expect(chromeMock.cookies.getAll).not.toHaveBeenCalled();
  });
  it("FTP(S) 只能作为目标，FTP 来源页不执行提取或手动提交", async () => {
    chromeMock.tabs.get.mockResolvedValueOnce({ ...tab, url: "ftp://files.example.com/" });
    expect(await request({ type: "collect-page", tabId: 1 })).toEqual({ ok: false, error: "请在普通网页上使用此功能" });
    expect(chromeMock.scripting.executeScript).not.toHaveBeenCalled();
    menuClicked({ menuItemId: "swoop-download", linkUrl: "ftp://files.example.com/file.zip", pageUrl: "file:///tmp/index.html" }, tab);
    await vi.waitFor(() => expect(session.lastResult).toMatchObject({ ok: false, error: "请在普通网页上使用此功能" }));
    expect(fetch).not.toHaveBeenCalled();
    expect(chromeMock.cookies.getAll).not.toHaveBeenCalled();
  });
  it("右键拒绝 FTP URL 内嵌凭据，失败记录也不保存用户名或密码", async () => {
    menuClicked({ menuItemId: "swoop-download", linkUrl: "ftps://private-user:private-pass@files.example.com/file.zip", pageUrl }, tab);
    await vi.waitFor(() => expect(session.lastResult).toMatchObject({ ok: false, url: "ftps://files.example.com/file.zip" }));
    expect(JSON.stringify(session)).not.toContain("private-user");
    expect(JSON.stringify(session)).not.toContain("private-pass");
    expect(fetch).not.toHaveBeenCalled();
    expect(chromeMock.cookies.getAll).not.toHaveBeenCalled();
  });
  it("只读媒体监听可达选择页，HLS 使用 media 字段提交而非下载清单文件", async () => {
    expect(chromeMock.webRequest.onHeadersReceived.addListener).toHaveBeenCalledWith(expect.any(Function),
      { urls: ["http://*/*", "https://*/*"] }, ["responseHeaders"]);
    const url = "https://cdn.example.com/master.m3u8";
    capture({ tabId: 1, method: "GET", url, statusCode: 200, responseHeaders: [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }, { name: "Content-Length", value: "100" }] });
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 1 });
    const reply = await request<{ ok: true; batch: { id: string; kind: string } }>({ type: "open-media", tabId: 1 });
    expect(reply.batch.kind).toBe("media");
    await request({ type: "submit-page-link", batchId: reply.batch.id, url });
    const post = vi.mocked(fetch).mock.calls.find(([, init]) => init?.method === "POST");
    // 媒体的 Cookie 走结构化字段，不拼进 Cookie 头
    expect(JSON.parse(post![1]!.body as string)).toEqual(protocol.requests.media);
  });
  it("旧桌面没有结构化 Cookie 能力时媒体仍按 Cookie 头提交", async () => {
    vi.mocked(fetch).mockImplementation(async (url) => String(url).endsWith("/ping")
      ? Response.json({ app: "swoop", media_handoff: true }) : Response.json(protocol.responses.handed_to_dialog.body));
    const url = "https://cdn.example.com/master.m3u8";
    capture({ tabId: 1, method: "GET", url, statusCode: 200, responseHeaders: [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }] });
    const reply = await request<{ batch: { id: string } }>({ type: "open-media", tabId: 1 });
    await request({ type: "submit-page-link", batchId: reply.batch.id, url });
    const body = JSON.parse(posts()[0]![1]!.body as string);
    expect(body.media_cookies).toBeUndefined();
    expect(body.headers).toEqual([["User-Agent", "Browser/1"], ["Cookie", "session=test"]]);
  });
  it("本页链接在链接与 meta 都未声明时遵守文档响应头的 Referrer-Policy", async () => {
    capture({ tabId: 1, type: "main_frame", method: "GET", url: "https://example.com/page?token=secret", statusCode: 200,
      responseHeaders: [{ name: "Referrer-Policy", value: "unsafe-url, no-referrer, bogus" }] });
    await vi.waitFor(() => expect(session["page-policy:1"]).toBeDefined());
    const reply = await request<{ batch: { id: string } }>({ type: "collect-page", tabId: 1 });
    await request({ type: "submit-page-link", batchId: reply.batch.id, url: taskUrl });
    expect(JSON.parse(posts()[0]![1]!.body as string).referrer).toBeUndefined();
    // 下载响应不是文档，不覆盖页面策略；关标签清理
    capture({ tabId: 1, type: "main_frame", method: "GET", url: "https://example.com/a.zip", statusCode: 200,
      responseHeaders: [{ name: "Content-Disposition", value: "attachment; filename=a.zip" }] });
    // 没有 Content-Disposition 的静态文件同样变成下载，标签仍停在原页面
    capture({ tabId: 1, type: "main_frame", method: "GET", url: "https://example.com/files/b.zip", statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "application/octet-stream" }] });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(session["page-policy:1"]).toMatchObject({ policy: "no-referrer" });
    const again = await request<{ batch: { id: string } }>({ type: "collect-page", tabId: 1 });
    await request({ type: "submit-page-link", batchId: again.batch.id, url: taskUrl });
    expect(posts()).toHaveLength(2);
    expect(JSON.parse(posts()[1]![1]!.body as string).referrer).toBeUndefined();
    // 换到下一个没有声明策略的网页才清掉记录
    capture({ tabId: 1, type: "main_frame", method: "GET", url: "https://example.com/next", statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "text/html; charset=utf-8" }] });
    await vi.waitFor(() => expect(session["page-policy:1"]).toBeUndefined());
    capture({ tabId: 1, type: "main_frame", method: "GET", url: "https://example.com/page?token=secret", statusCode: 200,
      responseHeaders: [{ name: "Referrer-Policy", value: "no-referrer" }] });
    await vi.waitFor(() => expect(session["page-policy:1"]).toBeDefined());
    closeTab(1);
    await vi.waitFor(() => expect(session["page-policy:1"]).toBeUndefined());
  });
  it("媒体关闭与标签关闭清空候选，不自动调用 /tasks", async () => {
    const response = { tabId: 1, method: "GET", url: "https://example.com/a.mp4", statusCode: 200 };
    capture(response);
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 1 });
    closeTab(1);
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 0 });
    settings.detectMedia = false;
    capture(response);
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 0 });
    expect(await request({ type: "open-media", tabId: 1 })).toMatchObject({ ok: false });
    expect(vi.mocked(fetch).mock.calls.some(([, init]) => init?.method === "POST")).toBe(false);
  });
  it("旧桌面未声明媒体能力时不发送清单任务", async () => {
    vi.mocked(fetch).mockImplementation(async () => Response.json({ app: "swoop" }));
    const url = "https://example.com/master.m3u8";
    capture({ tabId: 1, method: "GET", url, statusCode: 200 });
    const reply = await request<{ batch: { id: string } }>({ type: "open-media", tabId: 1 });
    expect(await request({ type: "submit-page-link", batchId: reply.batch.id, url })).toEqual({ ok: false, error: "当前 Swoop 尚不支持媒体接收，请更新后重试" });
    expect(vi.mocked(fetch).mock.calls.some(([, init]) => init?.method === "POST")).toBe(false);
  });
  it("并发媒体响应不会丢项，关闭事件排在未完成捕获后清理", async () => {
    const response = { tabId: 1, method: "GET", url: "https://example.com/a.mp4", statusCode: 200 };
    capture(response);
    capture(response);
    capture({ ...response, url: "https://example.com/b.mp3" });
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 2 });
    capture({ ...response, url: "https://example.com/c.mp4" });
    closeTab(1);
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 0 });
  });
  it("禁用会清理已有媒体，隐身标签不被动记录", async () => {
    const response = { tabId: 1, method: "GET", url: "https://example.com/a.mp4", statusCode: 200 };
    capture(response);
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 1 });
    settings.detectMedia = false;
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 0 });
    settings.detectMedia = true;
    chromeMock.tabs.get.mockResolvedValueOnce({ ...tab, incognito: true });
    capture(response);
    expect(await request({ type: "media-count", tabId: 1 })).toEqual({ ok: true, count: 0 });
  });
});

describe("浏览器下载接管", () => {
  it("Chromium 在确定文件名阶段交给 Swoop，成功后取消且不放行，下载面板不出现", async () => {
    const suggest = vi.fn();
    expect(determining(download, suggest)).toBe(true);
    await vi.waitFor(() => expect(chromeMock.downloads.erase).toHaveBeenCalledWith({ id: 7 }));
    expect(chromeMock.downloads.cancel).toHaveBeenCalledWith(7);
    expect(chromeMock.downloads.pause).not.toHaveBeenCalled();
    expect(JSON.parse(posts()[0]![1]!.body as string)).toEqual(protocol.requests.auto);
    await vi.waitFor(() => expect(session.lastResult).toMatchObject({ ok: true, url: taskUrl }));
    expect(suggest).not.toHaveBeenCalled();
    expect(chromeMock.downloads.onCreated.addListener).not.toHaveBeenCalled();
    // 自动接管没有标签：默认存储；下载是顶层导航，分区按下载链接自己的站点，不按发起页面
    expect(chromeMock.cookies.getAllCookieStores).not.toHaveBeenCalled();
    expect(chromeMock.cookies.getAll).toHaveBeenCalledWith({ url: taskUrl });
    expect(chromeMock.cookies.getAll).toHaveBeenCalledWith({ url: taskUrl, partitionKey: { topLevelSite: "https://cdn.example.com" } });
    expect(chromeMock.cookies.getAll).not.toHaveBeenCalledWith({ url: taskUrl, partitionKey: { topLevelSite: "https://example.com" } });
  });
  it("询问模式在 Swoop 里取消时浏览器继续下载且不显示失败；旧桌面不等用户", async () => {
    vi.mocked(fetch).mockImplementation(async (url) => String(url).endsWith("/ping")
      ? Response.json(protocol.ping) : Response.json(protocol.responses.declined.body, { status: protocol.responses.declined.status }));
    const declined = vi.fn();
    determining(download, declined);
    await vi.waitFor(() => expect(declined).toHaveBeenCalledTimes(1));
    expect(chromeMock.downloads.cancel).not.toHaveBeenCalled();
    // 用户自己取消的：不记成交接失败，徽标不出现红色 !（放行前已记录完毕）
    expect(session).toMatchObject({ connected: true });
    expect(session.lastResult).toBeUndefined();
    expect(session.unseenFailure).toBeUndefined();
    expect(chromeMock.action.setBadgeText).toHaveBeenLastCalledWith({ text: "" });
    vi.mocked(fetch).mockClear();
    vi.mocked(fetch).mockImplementation(async (url) => String(url).endsWith("/ping")
      ? Response.json({ app: "swoop" }) : Response.json(protocol.responses.handed_to_dialog.body));
    const legacy = vi.fn();
    determining(download, legacy);
    await vi.waitFor(() => expect(chromeMock.downloads.erase).toHaveBeenCalledWith({ id: 7 }));
    expect(JSON.parse(posts()[0]![1]!.body as string).await_user).toBeUndefined();
    expect(legacy).not.toHaveBeenCalled();
  });
  it("等用户确认期间不断调用扩展 API，service worker 不会因空闲 30 秒被回收", async () => {
    vi.useFakeTimers();
    try {
      let answer: ((response: Response) => void) | undefined;
      vi.mocked(fetch).mockImplementation((url) => String(url).endsWith("/ping")
        ? Promise.resolve(Response.json(protocol.ping)) : new Promise<Response>((resolve) => { answer = resolve; }));
      determining(download, vi.fn());
      await vi.waitFor(() => expect(answer).toBeDefined());
      chromeMock.runtime.getPlatformInfo.mockClear();
      await vi.advanceTimersByTimeAsync(100_000);
      // 空闲计时 30 秒：相邻两次调用的间隔要更短
      expect(chromeMock.runtime.getPlatformInfo.mock.calls.length).toBeGreaterThanOrEqual(4);
      answer!(Response.json(protocol.responses.accepted.body));
      await vi.waitFor(() => expect(chromeMock.downloads.erase).toHaveBeenCalledWith({ id: 7 }));
      chromeMock.runtime.getPlatformInfo.mockClear();
      await vi.advanceTimersByTimeAsync(100_000);
      expect(chromeMock.runtime.getPlatformInfo).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });
  it("Swoop 拒绝、未运行或不该接管时立即放行浏览器下载", async () => {
    vi.mocked(fetch).mockImplementation(async (url) => String(url).endsWith("/ping")
      ? Response.json({ app: "swoop" }) : Response.json({ error: "登录过期" }, { status: 422 }));
    const rejected = vi.fn();
    determining(download, rejected);
    await vi.waitFor(() => expect(rejected).toHaveBeenCalledTimes(1));
    vi.mocked(fetch).mockImplementation(async () => { throw new TypeError("connection refused"); });
    const offline = vi.fn();
    determining(download, offline);
    await vi.waitFor(() => expect(offline).toHaveBeenCalledTimes(1));
    const skipped = vi.fn();
    determining({ ...download, url: "blob:https://example.com/1" }, skipped);
    await vi.waitFor(() => expect(skipped).toHaveBeenCalledTimes(1));
    expect(chromeMock.downloads.cancel).not.toHaveBeenCalled();
    expect(posts()).toHaveLength(1);
  });
  it("没有 onDeterminingFilename 的 Firefox 沿用暂停、失败恢复流程", async () => {
    chromeMock.downloads.onDeterminingFilename = undefined;
    vi.resetModules();
    vi.clearAllMocks();
    await import("./background");
    vi.mocked(fetch).mockImplementation(async (url) => String(url).endsWith("/ping")
      ? Response.json({ app: "swoop" }) : Response.json({ error: "登录过期" }, { status: 422 }));
    created(download);
    await vi.waitFor(() => expect(chromeMock.downloads.resume).toHaveBeenCalledWith(7));
    expect(chromeMock.downloads.pause).toHaveBeenCalledWith(7);
    expect(chromeMock.downloads.cancel).not.toHaveBeenCalled();
  });
  it("Firefox 容器下载使用下载项的 Cookie 存储，并从重定向记录还原原始链接与跳转目标", async () => {
    chromeMock.downloads.onDeterminingFilename = undefined;
    vi.resetModules();
    vi.clearAllMocks();
    await import("./background");
    const url = "https://download.example.com/file.zip";
    redirected({ url, redirectUrl: "https://edelivery.example.net/akam/file.zip?sig=1" });
    // Firefox 下载项的 url 是跳转后的地址，没有 finalUrl
    created({ ...download, url: "https://edelivery.example.net/akam/file.zip?sig=1", finalUrl: undefined,
      cookieStoreId: "firefox-container-1" } as unknown as chrome.downloads.DownloadItem);
    await vi.waitFor(() => expect(chromeMock.downloads.cancel).toHaveBeenCalledWith(7));
    expect(JSON.parse(posts()[0]![1]!.body as string)).toEqual(protocol.requests.auto_redirect);
    expect(chromeMock.cookies.getAll).toHaveBeenCalledWith({ url, storeId: "firefox-container-1" });
    expect(chromeMock.cookies.getAll).toHaveBeenCalledWith({ url: "https://edelivery.example.net/akam/file.zip?sig=1", storeId: "firefox-container-1" });
    // 跳转后的请求按目标站点分区
    expect(chromeMock.cookies.getAll).toHaveBeenCalledWith({ url: "https://edelivery.example.net/akam/file.zip?sig=1",
      storeId: "firefox-container-1", partitionKey: { topLevelSite: "https://edelivery.example.net" } });
    const queries = chromeMock.cookies.getAll.mock.calls.map((call) => (call as unknown[])[0] as { storeId?: string });
    expect(queries.every((query) => query.storeId === "firefox-container-1")).toBe(true);
  });
});
