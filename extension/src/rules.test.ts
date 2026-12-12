import { describe, expect, it } from "vitest";

import { badgeFor } from "./badge";
import { formatCookies } from "./cookies";
import { ago, bytes } from "./format";
import { downloadResponseSize, knownSize, matchesDomain, matchesBypass, matchRefreshCandidate, parseDomainList, parseExtensionList, shouldIntercept, shouldOpenWelcome, sourcePage, type DownloadLike } from "./rules";
import { DEFAULT_SETTINGS, normalizeSettings, type Settings } from "./settings";

const item = (patch: Partial<DownloadLike> = {}): DownloadLike => ({
  url: "https://example.com/file.zip",
  fileSize: -1,
  totalBytes: 0,
  incognito: false,
  ...patch,
});
const settings = (patch: Partial<Settings> = {}): Settings => ({ ...DEFAULT_SETTINGS, ...patch });

describe("待刷新任务匹配", () => {
  const candidate = { id: 17, filename: "报告.zip", size: 4096, referrer: "https://files.test/list?id=2" };
  it("下载大小取完整表示长度，跳转、局部长度和压缩传输长度不算文件大小", () => {
    const length = { name: "Content-Length", value: "100" };
    expect(downloadResponseSize(200, [length])).toBe(100);
    expect(downloadResponseSize(302, [length])).toBeUndefined();
    expect(downloadResponseSize(206, [length])).toBeUndefined();
    expect(downloadResponseSize(206, [length, { name: "Content-Range", value: "bytes 0-99/4096" }])).toBe(4096);
    expect(downloadResponseSize(200, [length, { name: "Content-Encoding", value: "gzip" }])).toBeUndefined();
  });
  it("浏览器给绝对路径时取文件名，三项都匹配且唯一时才能刷新", () => {
    expect(matchRefreshCandidate([candidate], "C:\\Downloads\\报告.zip", 4096, candidate.referrer + "#top")).toBe(candidate);
    expect(matchRefreshCandidate([candidate], "/Downloads/报告.zip", 4096, candidate.referrer)).toBe(candidate);
    expect(matchRefreshCandidate([candidate, { ...candidate, id: 18 }], candidate.filename, 4096, candidate.referrer)).toBe("ambiguous");
  });
  it("不猜缺失值，不混同同站不同页、文件名大小写或不精确的文件大小", () => {
    for (const size of [undefined, -1, 0, NaN, 4096.1, Number.MAX_SAFE_INTEGER + 1])
      expect(matchRefreshCandidate([candidate], candidate.filename, size, candidate.referrer)).toBe("incomplete");
    expect(matchRefreshCandidate([candidate], candidate.filename, 4095, candidate.referrer)).toBeUndefined();
    for (const page of ["https://files.test/", "https://files.test/list?id=3"])
      expect(matchRefreshCandidate([candidate], candidate.filename, 4096, page)).toBeUndefined();
    for (const page of [undefined, "", "file:///page"])
      expect(matchRefreshCandidate([candidate], candidate.filename, 4096, page)).toBe("incomplete");
    expect(matchRefreshCandidate([candidate], "", 4096, candidate.referrer)).toBe("incomplete");
    expect(matchRefreshCandidate([candidate], "报告.ZIP", 4096, candidate.referrer)).toBeUndefined();
    expect(sourcePage("https://user:pass@files.test/list?id=2#login")).toBe(candidate.referrer);
  });
});

describe("shouldIntercept", () => {
  it("默认接管普通 http(s) 下载", () => {
    expect(shouldIntercept(item(), settings())).toEqual({ take: true });
    expect(shouldIntercept(item({ url: "http://a.com/x" }), settings()).take).toBe(true);
  });

  it("总开关关闭时放行", () => {
    expect(shouldIntercept(item(), settings({ enabled: false })).take).toBe(false);
  });

  it("blob/data/file、FTP(S) 与无效链接不自动接管", () => {
    for (const url of ["blob:https://a.com/uuid", "data:text/plain,hi", "file:///tmp/a", "ftp://a.com/x", "ftps://a.com/x", "not a url"]) {
      expect(shouldIntercept(item({ url }), settings()).take, url).toBe(false);
    }
  });

  it("隐身窗口放行", () => {
    expect(shouldIntercept(item({ incognito: true }), settings()).take).toBe(false);
  });

  it("排除域名包含子域名", () => {
    const s = settings({ excludedDomains: ["example.com"] });
    expect(shouldIntercept(item(), s).take).toBe(false);
    expect(shouldIntercept(item({ url: "https://dl.example.com/a" }), s).take).toBe(false);
    expect(shouldIntercept(item({ url: "https://notexample.com/a" }), s).take).toBe(true);
  });

  it("还原原链接后，重定向两端的域名排除都有效", () => {
    const link = item({ finalUrl: "https://cdn.files.test/opaque" });
    for (const domain of ["example.com", "files.test"]) {
      expect(shouldIntercept(link, settings({ excludedDomains: [domain] })).take).toBe(false);
    }
  });

  it("大小阈值：已知且偏小才放行，未知照常接管", () => {
    const s = settings({ minSizeMB: 1 });
    expect(shouldIntercept(item({ fileSize: 500_000 }), s).take).toBe(false);
    expect(shouldIntercept(item({ totalBytes: 2 * 1024 * 1024 }), s).take).toBe(true);
    expect(shouldIntercept(item(), s).take).toBe(true);
  });

  it("扩展名取浏览器文件名，缺失才取最终 URL 路径；不把查询参数当文件名", () => {
    const s = settings({ includedExtensions: ["pdf", "tar.gz"] });
    const link = item({ url: "https://dl.test/start.zip", finalUrl: "https://cdn.test/a%2EPDF?name=x.zip" });
    expect(shouldIntercept(link, s).take).toBe(true);
    expect(shouldIntercept({ ...link, filename: "C:\\Downloads\\docs.TAR.GZ" }, s).take).toBe(true);
    expect(shouldIntercept({ ...link, filename: "/tmp/a.zip" }, s).take).toBe(false);
    expect(shouldIntercept({ ...link, filename: "README" }, s).take).toBe(false);
    expect(shouldIntercept(item({ url: "https://dl.test/get?name=a.pdf#b.pdf" }), s).take).toBe(false);
    expect(shouldIntercept(item({ url: "https://dl.test/%ZZ.zip" }), settings({ excludedExtensions: ["zip"] })).take).toBe(false);
  });

  it("排除优先于包含；仅配置排除列表时放行其余文件类型给 Swoop", () => {
    const s = settings({ includedExtensions: ["gz", "zip"], excludedExtensions: ["tar.gz"] });
    expect(shouldIntercept(item({ filename: "a.TAR.GZ" }), s).take).toBe(false);
    expect(shouldIntercept(item({ filename: "a.GZ" }), s).take).toBe(true);
    expect(shouldIntercept(item({ filename: "azip" }), s).take).toBe(false);
    expect(shouldIntercept(item({ filename: "README" }), settings({ excludedExtensions: ["zip"] })).take).toBe(true);
  });

  it("设置解析去重，容忍前导点、星号、中英文分隔符和复合扩展名", () => {
    expect(parseExtensionList("*.ZIP，.zip pdf；.Tar.GZ\n*.7z,../bad,*")).toEqual(["zip", "pdf", "tar.gz", "7z"]);
    expect(normalizeSettings({ includedExtensions: ["*.ZIP", 1, "bad/path", "zip"] }).includedExtensions).toEqual(["zip"]);
  });

  it("Alt 匹配保留查询、忽略片段，并区分来源页和其它扩展发起的下载", () => {
    const click = { url: "https://files.test/get?id=1#download", source: "https://a.test/page#title", at: 1000 };
    const dl = { url: "https://files.test/get?id=1", referrer: "https://a.test/page" };
    expect(matchesBypass(click, dl)).toBe(true);
    expect(matchesBypass(click, { ...dl, referrer: "https://a.test/" })).toBe(true);
    expect(matchesBypass(click, { ...dl, referrer: "https://a.test/other" })).toBe(false);
    expect(matchesBypass(click, { ...dl, referrer: "https://b.test/" })).toBe(false);
    expect(matchesBypass(click, { ...dl, referrer: "" })).toBe(true);
    expect(matchesBypass(click, { ...dl, url: "https://files.test/get?id=2" })).toBe(false);
    expect(matchesBypass(click, { ...dl, byExtensionId: "other" })).toBe(false);
  });
});

describe("helpers", () => {
  it("knownSize 优先 fileSize，未知返回 undefined", () => {
    expect(knownSize({ fileSize: 10, totalBytes: 20 })).toBe(10);
    expect(knownSize({ fileSize: -1, totalBytes: 20 })).toBe(20);
    expect(knownSize({ fileSize: 0, totalBytes: 0 })).toBeUndefined();
  });

  it("matchesDomain 不区分大小写", () => {
    expect(matchesDomain("A.Example.COM", "example.com")).toBe(true);
    expect(matchesDomain("example.com", "a.example.com")).toBe(false);
  });

  it("parseDomainList 容忍各种粘贴格式", () => {
    expect(parseDomainList("https://Drive.Google.com/file/d/1?x=1\n*.example.com, foo.org:8080；.bar.net  foo.org")).toEqual([
      "drive.google.com",
      "example.com",
      "foo.org",
      "bar.net",
    ]);
    expect(parseDomainList("  \n ")).toEqual([]);
  });

  it("formatCookies 按 path 长度排序", () => {
    expect(formatCookies([])).toBeUndefined();
    expect(
      formatCookies([
        { name: "a", value: "1", path: "/" },
        { name: "b", value: "2", path: "/repo/releases" },
        { name: "", value: "bare", path: "/repo" },
      ]),
    ).toBe("b=2; bare; a=1");
  });

  it("normalizeSettings 修正非法值", () => {
    expect(normalizeSettings({})).toEqual(DEFAULT_SETTINGS);
    expect(normalizeSettings({ port: 80, minSizeMB: -3, excludedDomains: "x", enabled: "yes" })).toEqual(DEFAULT_SETTINGS);
    expect(normalizeSettings({ port: 6000, minSizeMB: 2, excludedDomains: ["a.com", 3, ""], enabled: false })).toEqual({
      ...DEFAULT_SETTINGS,
      enabled: false,
      port: 6000,
      minSizeMB: 2,
      excludedDomains: ["a.com"],
    });
  });

  it("badgeFor：失败优先，其次断开", () => {
    expect(badgeFor({ connection: "connected", unseenFailure: false }, true).text).toBe("");
    expect(badgeFor({ connection: "offline", unseenFailure: false }, true).text).toBe("•");
    expect(badgeFor({ connection: "connected", unseenFailure: true }, true).text).toBe("!");
    expect(badgeFor({ connection: "offline", unseenFailure: false }, false).text).toBe("");
  });

  it("format", () => {
    expect(bytes(512)).toBe("512 B");
    expect(bytes(1536)).toBe("1.5 KB");
    expect(bytes(250 * 1024 * 1024)).toBe("250 MB");
    expect(ago(1_000_000, 1_000_000 + 30_000)).toBe("刚刚");
    expect(ago(0, 3 * 3600_000)).toBe("3 小时前");
  });
});

describe("欢迎页触发", () => {
  it("首次安装与主/次版本更新打开，补丁更新、浏览器更新和缺失旧版本不打开", () => {
    expect(shouldOpenWelcome("install", undefined, "0.3.0")).toBe(true);
    expect(shouldOpenWelcome("update", "0.3.0", "0.4.0")).toBe(true);
    expect(shouldOpenWelcome("update", "0.9.2", "1.0.0")).toBe(true);
    expect(shouldOpenWelcome("update", "0.3.0", "0.3.1")).toBe(false);
    expect(shouldOpenWelcome("update", "0.3", "0.3.2")).toBe(false);
    expect(shouldOpenWelcome("update", undefined, "0.4.0")).toBe(false);
    expect(shouldOpenWelcome("browser_update", undefined, "0.4.0")).toBe(false);
    expect(shouldOpenWelcome("chrome_update", "0.3.0", "0.4.0")).toBe(false);
  });
});
