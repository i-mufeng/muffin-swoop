import { readFileSync } from "node:fs";
import { afterEach, describe, expect, it, vi } from "vitest";
import { desktopInfo, handoffTimeout, sendTask } from "./api";

const protocol = JSON.parse(readFileSync(new URL("../test-fixtures/bridge-protocol.json", import.meta.url), "utf8"));

afterEach(() => vi.unstubAllGlobals());
describe("桥接响应", () => {
  it("HTTP 200 非协议数据不能冒充接管成功", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("<html>another server</html>", { status: 200 })));
    expect(await sendTask(51230, { url: "https://x/a", headers: [] })).toMatchObject({ ok: false });
  });
  it("逐项保留服务器失败信息与成功文件名", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json({ error: "登录过期" }, { status: 422 }))
      .mockResolvedValueOnce(Response.json({ id: 1, file_name: "report.zip", size: 42 })));
    expect(await sendTask(51230, { url: "https://x/a", headers: [] })).toEqual({ ok: false, error: "登录过期" });
    expect(await sendTask(51230, { url: "https://x/b", headers: [] })).toEqual({ ok: true, fileName: "report.zip", size: 42 });
  });
  it("按共享协议夹具解析每种响应", async () => {
    const { accepted, handed_to_dialog, declined, rejected } = protocol.responses;
    const fetch = vi.fn();
    for (const reply of [accepted, handed_to_dialog, declined, rejected]) fetch.mockResolvedValueOnce(Response.json(reply.body, { status: reply.status }));
    vi.stubGlobal("fetch", fetch);
    const body = { url: "https://x/a", headers: [] };
    expect(await sendTask(51230, body)).toEqual({ ok: true, fileName: accepted.body.file_name, size: accepted.body.size });
    expect(await sendTask(51230, body)).toEqual({ ok: true, fileName: handed_to_dialog.body.file_name, size: null });
    expect(await sendTask(51230, { ...body, await_user: true })).toEqual({ ok: false, error: declined.body.error, handedBack: true });
    expect(await sendTask(51230, { ...body, await_user: true })).toEqual({ ok: false, error: rejected.body.error });
  });
  it("没有等待确认的请求收到 409 仍按失败处理", async () => {
    const { declined } = protocol.responses;
    vi.stubGlobal("fetch", vi.fn(async () => Response.json(declined.body, { status: declined.status })));
    expect(await sendTask(51230, { url: "https://x/a", headers: [] })).toEqual({ ok: false, error: declined.body.error });
  });
  it("按 /ping 能力决定等待时长，旧桌面与异常值按不支持处理", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json(protocol.ping))
      .mockResolvedValueOnce(Response.json({ app: "swoop" }))
      .mockResolvedValueOnce(Response.json({ app: "swoop", ask_wait_secs: 1e9, media_cookies: "yes" }))
      .mockResolvedValueOnce(Response.json({ app: "other", media_handoff: true })));
    const current = await desktopInfo(51230);
    expect(current).toEqual({ mediaHandoff: true, mediaCookies: true, askWaitSecs: protocol.ping.ask_wait_secs });
    expect(await desktopInfo(51230)).toEqual({ mediaHandoff: false, mediaCookies: false, askWaitSecs: 0 });
    expect(await desktopInfo(51230)).toEqual({ mediaHandoff: false, mediaCookies: false, askWaitSecs: 0 });
    expect(await desktopInfo(51230)).toBeUndefined();
    const waiting = { url: "https://x/a", headers: [] as [string, string][], await_user: true };
    expect(handoffTimeout(waiting, current)).toBe(15_000 + protocol.ping.ask_wait_secs * 1000);
    expect(handoffTimeout({ ...waiting, await_user: undefined }, current)).toBe(15_000);
    expect(handoffTimeout(waiting, { mediaHandoff: true, mediaCookies: false, askWaitSecs: 0 })).toBe(15_000);
  });
});
