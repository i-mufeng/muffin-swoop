import { afterEach, describe, expect, it, vi } from "vitest";
import { ping, sendTask } from "./api";

const bridge = { status: "connected", port: 51230, token: "paired-token", mediaHandoff: true, refreshPending: false } as const;

afterEach(() => vi.unstubAllGlobals());
describe("桥接响应", () => {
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
});
