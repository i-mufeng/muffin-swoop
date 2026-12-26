import { readFileSync } from "node:fs";
import { afterEach, describe, expect, it, vi } from "vitest";
import { connectionIssue, ping, handoffTimeout, refreshCandidates, sendRefresh, sendTask } from "./api";

const protocol = JSON.parse(readFileSync(new URL("../test-fixtures/bridge-protocol.json", import.meta.url), "utf8"));

const bridge = { status: "connected", port: 51230, mediaHandoff: true, mediaCookies: false, askWaitSecs: 0, refreshPending: false } as const;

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

describe("桥接连接与交接", () => {
  it("只需端口即可探测、提交任务、查询候选和刷新地址，全程不带认证头且禁止重定向", async () => {
    const match = { id: 12, filename: "Report.zip", size: 42, referrer: protocol.refresh_request.source_page };
    const fetcher = vi.fn()
      .mockResolvedValueOnce(Response.json({ app: "swoop", protocol: 2, media_handoff: true }))
      .mockResolvedValueOnce(Response.json(protocol.responses.accepted.body))
      .mockResolvedValueOnce(Response.json({ candidates: [match] }))
      .mockResolvedValueOnce(Response.json({ id: match.id }));
    vi.stubGlobal("fetch", fetcher);
    const probe = await ping(bridge.port);
    expect(probe).toEqual(bridge);
    if (probe.status !== "connected") throw new Error("expected connection");
    expect((await sendTask(probe, protocol.requests.auto)).ok).toBe(true);
    expect(await refreshCandidates(probe)).toEqual([match]);
    expect((await sendRefresh(probe, protocol.refresh_request, match, 11_000)).ok).toBe(true);
    for (const [, init] of fetcher.mock.calls) {
      expect(init.redirect).toBe("error");
      expect(init.credentials).toBe("omit");
      expect(new Headers(init.headers).has("Authorization")).toBe(false);
    }
  });
  it("旧版桌面拒绝交接时提示升级", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => Response.json({ error: "unauthorized" }, { status: 401 })));
    expect(await sendTask(bridge, protocol.requests.auto)).toEqual({ ok: false, error: connectionIssue.legacy });
    await expect(refreshCandidates(bridge)).rejects.toThrow(connectionIssue.legacy);
  });
  it("兼容未声明协议号的 0.8.x 桌面，显式声明的陌生协议仍不提交", async () => {
    const oldDesktop = { app: "swoop", version: "0.8.2", media_handoff: true };
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json(oldDesktop))
      .mockResolvedValueOnce(Response.json({ ...oldDesktop, protocol: 99 })));
    expect(await ping(bridge.port)).toEqual(bridge);
    expect(await ping(bridge.port)).toEqual({ status: "legacy" });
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
      .mockResolvedValueOnce(Response.json({ app: "swoop", protocol: 2, ask_wait_secs: 1e9, media_cookies: "yes" }))
      .mockResolvedValueOnce(Response.json({ app: "other", media_handoff: true })));
    const current = await ping(bridge.port);
    expect(current).toEqual({ ...bridge, mediaCookies: true, askWaitSecs: protocol.ping.ask_wait_secs });
    if (current.status !== "connected") throw new Error("expected connection");
    expect(await ping(bridge.port)).toEqual({ status: "legacy" });
    expect(await ping(bridge.port)).toEqual({ ...bridge, mediaHandoff: false });
    expect(await ping(bridge.port)).toEqual({ status: "offline" });
    const waiting = { url: "https://x/a", headers: [] as [string, string][], await_user: true };
    expect(handoffTimeout(waiting, current)).toBe(15_000 + protocol.ping.ask_wait_secs * 1000);
    expect(handoffTimeout({ ...waiting, await_user: undefined }, current)).toBe(15_000);
    expect(handoffTimeout(waiting, bridge)).toBe(15_000);
  });
});
