import { describe, expect, it } from "vitest";
import { contextHeaders, parseReferrerPolicy, RedirectLog, redirectTarget, safeReferrer } from "./request-context";

describe("提交请求的上下文", () => {
  it("同源保留路径但删除凭据和片段，跨源仅保留来源站点", () => {
    expect(safeReferrer("https://example.com/file", "https://user:pass@example.com/page?key=1#secret"))
      .toBe("https://example.com/page?key=1");
    expect(safeReferrer("https://cdn.example.com/file", "https://example.com/page?key=1#secret"))
      .toBe("https://example.com/");
  });
  it("HTTPS 降级、内部页面与无效来源均不传 Referer", () => {
    expect(safeReferrer("http://example.com/file", "https://example.com/page")).toBeUndefined();
    expect(safeReferrer("https://example.com/file", "chrome://downloads")).toBeUndefined();
    expect(safeReferrer("https://example.com/file", "invalid")).toBeUndefined();
  });
  it("只传 UA 与 Cookie，拒绝含控制字符的头值", () => {
    expect(contextHeaders("Browser/1.0", "a=1; b=2")).toEqual([["User-Agent", "Browser/1.0"], ["Cookie", "a=1; b=2"]]);
    expect(contextHeaders("Browser\r\nInjected: bad", "bad=\u0000")).toEqual([]);
  });
  it("尊重页面更严格的来源策略", () => {
    expect(safeReferrer("https://example.com/file", "https://example.com/page", "no-referrer")).toBeUndefined();
    expect(safeReferrer("https://cdn.example.com/file", "https://example.com/page", "same-origin")).toBeUndefined();
    expect(safeReferrer("https://example.com/file", "https://example.com/page", "origin")).toBe("https://example.com/");
  });
  it("策略取最后一个可识别值，兼容 meta 旧关键字与大小写", () => {
    expect(parseReferrerPolicy("unsafe-url, No-Referrer, bogus")).toBe("no-referrer");
    expect(parseReferrerPolicy("never")).toBe("no-referrer");
    expect(parseReferrerPolicy("origin-when-crossorigin")).toBe("origin-when-cross-origin");
    expect(parseReferrerPolicy("bogus")).toBeUndefined();
    expect(parseReferrerPolicy(undefined)).toBeUndefined();
    expect(safeReferrer("https://cdn.example.com/file", "https://example.com/page", "same-origin, bogus")).toBeUndefined();
  });
  it("重定向记录按原链接还原最终地址，过期、成环与超量记录不会误用", () => {
    const log = new RedirectLog(1000, 3);
    log.record("https://a.test/1", "https://b.test/2", 0);
    log.record("https://b.test/2", "https://c.test/3", 10);
    expect(log.finalUrl("https://a.test/1", 20)).toBe("https://c.test/3");
    expect(log.finalUrl("https://c.test/3", 20)).toBeUndefined();
    expect(log.finalUrl("https://a.test/1", 2000)).toBeUndefined();
    log.record("https://c.test/3", "https://a.test/1", 30);
    expect(log.finalUrl("https://a.test/1", 40)).toBe("https://c.test/3");
    log.record("https://d.test/", "https://e.test/", 50);
    expect(log.finalUrl("https://a.test/1", 60)).toBeUndefined();
  });
  it("重定向记录按跳转后的地址倒推原链接，取最近一次，过期与成环不会误用", () => {
    const log = new RedirectLog(1000, 10);
    log.record("https://a.test/1", "https://b.test/2", 0);
    log.record("https://b.test/2", "https://c.test/3", 10);
    expect(log.originalUrl("https://c.test/3", 20)).toBe("https://a.test/1");
    expect(log.originalUrl("https://a.test/1", 20)).toBeUndefined();
    expect(log.originalUrl("https://c.test/3", 2000)).toBeUndefined();
    log.record("https://x.test/0", "https://c.test/3", 30);
    expect(log.originalUrl("https://c.test/3", 40)).toBe("https://x.test/0");
    log.record("https://c.test/3", "https://x.test/0", 50);
    expect(log.originalUrl("https://c.test/3", 60)).toBe("https://x.test/0");
  });
  it("下载跳到其他源时才返回跳转目标", () => {
    const zip = "https://download.oracle.com/otn/jdk.zip";
    expect(redirectTarget(zip, "https://edelivery.oracle.com/akam/otn/jdk.zip?AuthParam=1"))
      .toBe("https://edelivery.oracle.com/akam/otn/jdk.zip?AuthParam=1");
    expect(redirectTarget(zip, "https://download.oracle.com/other.zip")).toBeUndefined();
    expect(redirectTarget(zip, undefined)).toBeUndefined();
    expect(redirectTarget(zip, "ftp://edelivery.oracle.com/jdk.zip")).toBeUndefined();
    expect(redirectTarget(zip, "invalid")).toBeUndefined();
  });
});
