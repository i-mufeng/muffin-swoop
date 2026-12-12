import { readFileSync } from "node:fs";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ping, handoffTimeout, sendRefresh, sendTask } from "./api";

const protocol = JSON.parse(readFileSync(new URL("../test-fixtures/bridge-protocol.json", import.meta.url), "utf8"));

const bridge = { status: "connected", port: 51230, token: "paired-token", mediaHandoff: true, mediaCookies: false, askWaitSecs: 0, refreshPending: false } as const;

afterEach(() => vi.unstubAllGlobals());
describe("桥接响应", () => {
  it("刷新确认只收到响应头时，到时仍中止读取并放行浏览器", async () => {
    vi.useFakeTimers();
    try {
      let signal: AbortSignal | undefined;
      vi.stubGlobal("fetch", vi.fn(async (_url, init: RequestInit) => {
        signal = init.signal!;
        return new Response(new ReadableStream({
          start(controller) {
            signal!.addEventListener("abort", () => controller.error(signal!.reason));
          },
        }));
      }));
      const match = { id: 12, filename: "Report.zip", size: 42, referrer: protocol.refresh_request.source_page };
      const pending = sendRefresh(bridge, protocol.refresh_request, match, 11_000);
      await vi.advanceTimersByTimeAsync(11_000);
      expect(signal?.aborted).toBe(true);
      expect(await pending).toMatchObject({ ok: false, error: expect.stringContaining("超时") });
    } finally { vi.useRealTimers(); }
  });
  it("HTTP 200 非协议数据不能冒充接管成功", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("<html>another server</html>", { status: 200 })));
    expect(await sendTask(bridge, { url: "https://x/a", headers: [] })).toMatchObject({ ok: false });
  });
  it("逐项保留服务器失败信息与成功文件名", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json({ error: "登录过期" }, { status: 422 }))
      .mockResolvedValueOnce(Response.json({ id: 1, file_name: "report.zip", size: 42 })));
    expect(await sendTask(bridge, { url: "https://x/a", headers: [] })).toEqual({ ok: false, error: "登录过期" });
    expect(await sendTask(bridge, { url: "https://x/b", headers: [] })).toEqual({ ok: true, fileName: "report.zip", size: 42 });
  });
});

describe("桥接配对", () => {
  it("缺少令牌、令牌被重置与旧桌面均不算已配对，忽略响应中的令牌", async () => {
    const fetcher = vi.fn()
      .mockResolvedValueOnce(Response.json({ app: "swoop", protocol: 2, paired: true, token: "fake" }))
      .mockResolvedValueOnce(Response.json({ app: "swoop", protocol: 2, paired: false }))
      .mockResolvedValueOnce(Response.json({ app: "swoop", media_handoff: true }))
      .mockRejectedValueOnce(new TypeError("offline"));
    vi.stubGlobal("fetch", fetcher);
    expect((await ping(51230, "")).status).toBe("unpaired");
    expect(new Headers(fetcher.mock.calls[0]![1].headers).has("Authorization")).toBe(false);
    expect((await ping(51230, "revoked")).status).toBe("unpaired");
    expect((await ping(51230, "old")).status).toBe("legacy");
    expect((await ping(51230, "")).status).toBe("offline");
  });
  it("探测与提交使用相同 Bearer，禁止重定向，重置后的 401 提示重新配对", async () => {
    const fetcher = vi.fn()
      .mockResolvedValueOnce(Response.json({ app: "swoop", protocol: 2, paired: true, media_handoff: true }))
      .mockResolvedValueOnce(Response.json({ code: "pairing_required" }, { status: 401 }));
    vi.stubGlobal("fetch", fetcher);
    const probe = await ping(bridge.port, bridge.token);
    expect(probe).toEqual(bridge);
    if (probe.status !== "connected") throw new Error("expected pairing");
    expect(await sendTask(probe, { url: "https://example.org/file", headers: [] })).toMatchObject({ ok: false, error: expect.stringContaining("配对") });
    for (const [, init] of fetcher.mock.calls) {
      expect(init.redirect).toBe("error");
      expect(new Headers(init.headers).get("Authorization")).toBe("Bearer paired-token");
    }
    expect(fetcher.mock.calls[1]![1].body).not.toContain("paired-token");
  });
  it("按共享协议夹具解析每种响应", async () => {
    const { accepted, handed_to_dialog, declined, rejected } = protocol.responses;
    const fetch = vi.fn();
    for (const reply of [accepted, handed_to_dialog, declined, rejected]) fetch.mockResolvedValueOnce(Response.json(reply.body, { status: reply.status }));
    vi.stubGlobal("fetch", fetch);
    const body = { url: "https://x/a", headers: [] };
    expect(await sendTask(bridge, body)).toEqual({ ok: true, fileName: accepted.body.file_name, size: accepted.body.size });
    expect(await sendTask(bridge, body)).toEqual({ ok: true, fileName: handed_to_dialog.body.file_name, size: null });
    expect(await sendTask(bridge, { ...body, await_user: true })).toEqual({ ok: false, error: declined.body.error, handedBack: true });
    expect(await sendTask(bridge, { ...body, await_user: true })).toEqual({ ok: false, error: rejected.body.error });
  });
  it("没有等待确认的请求收到 409 仍按失败处理", async () => {
    const { declined } = protocol.responses;
    vi.stubGlobal("fetch", vi.fn(async () => Response.json(declined.body, { status: declined.status })));
    expect(await sendTask(bridge, { url: "https://x/a", headers: [] })).toEqual({ ok: false, error: declined.body.error });
  });
  it("按 /ping 能力决定等待时长，旧桌面与异常值按不支持处理", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json(protocol.ping))
      .mockResolvedValueOnce(Response.json({ app: "swoop" }))
      .mockResolvedValueOnce(Response.json({ app: "swoop", protocol: 2, paired: true, ask_wait_secs: 1e9, media_cookies: "yes" }))
      .mockResolvedValueOnce(Response.json({ app: "other", media_handoff: true })));
    const current = await ping(bridge.port, bridge.token);
    expect(current).toEqual({ ...bridge, mediaCookies: true, askWaitSecs: protocol.ping.ask_wait_secs });
    if (current.status !== "connected") throw new Error("expected pairing");
    expect(await ping(bridge.port, bridge.token)).toEqual({ status: "legacy" });
    expect(await ping(bridge.port, bridge.token)).toEqual({ ...bridge, mediaHandoff: false });
    expect(await ping(bridge.port, bridge.token)).toEqual({ status: "offline" });
    const waiting = { url: "https://x/a", headers: [] as [string, string][], await_user: true };
    expect(handoffTimeout(waiting, current)).toBe(15_000 + protocol.ping.ask_wait_secs * 1000);
    expect(handoffTimeout({ ...waiting, await_user: undefined }, current)).toBe(15_000);
    expect(handoffTimeout(waiting, bridge)).toBe(15_000);
  });
});
