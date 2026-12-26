#!/usr/bin/env node
// 用真实 Chromium 验证已构建的 extension/dist/。不启动 Swoop，不安装依赖，不读用户配置。
// NODE_PATH=/path/to/node_modules SWOOP_GRABBER_CHROMIUM=/path/to/chromium node scripts/smoke-chromium-extension.cjs
const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: sleep } = require("node:timers/promises");

const extension = path.resolve(__dirname, "../extension/dist");
const payload = Buffer.alloc(512 * 1024, 0x5a);
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
const scenarios = ["accepted", "timeout", "late", "delayed"];

// 只在临时扩展里延迟一条事件。浏览器照常计时，真正完成下载后才把当初的
// DownloadItem 交给原处理器，模拟繁忙的后台错过了文件名回调时限。
function delayOneDownload() {
  const { downloads } = globalThis.browser ?? chrome;
  const event = downloads.onDeterminingFilename;
  const register = event.addListener.bind(event);
  event.addListener = (handler) => register((item, suggest) => {
    const delayed = item.url.endsWith("/delayed.bin");
    if (delayed || item.url.endsWith("/accepted.bin")) {
      const observe = (change) => {
        if (change.id !== item.id || !change.state) return;
        const state = change.state.current;
        if (state === "in_progress") return;
        downloads.onChanged.removeListener(observe);
        if (!delayed) globalThis.acceptedState = state;
        else if (state === "complete") {
          handler(item, () => { globalThis.delayedReleased = true; });
        }
      };
      downloads.onChanged.addListener(observe);
    }
    if (delayed) return true;
    return handler(item, suggest);
  });
}

async function waitFor(check, message, ms = 8000) {
  const end = performance.now() + ms;
  do {
    const value = await check();
    if (value) return value;
    await sleep(50);
  } while (performance.now() < end);
  throw new Error(message);
}

// 同一个回环服务既是文件源和假桌面，也是拒绝转发任何请求的代理。
// 连启动时扩展发往默认端口的 /ping 都由它回答，避免碰到真实桌面。
function createFixture() {
  const posts = [];
  let defaultPing = false;
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, origin());
    const json = (status, body) => {
      res.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      res.end(JSON.stringify(body));
    };
    if (req.headers.authorization !== undefined) return json(400, { error: "Unexpected Authorization header" });
    if (url.origin === "http://127.0.0.1:51230" && url.pathname === "/ping") {
      defaultPing = true;
      return json(200, { app: "swoop", protocol: 2 });
    }
    if (url.origin !== origin()) return json(403, {});
    if (url.pathname === "/ping") return json(200, { app: "swoop", protocol: 2, ask_wait_secs: 120 });
    if (url.pathname === "/test") {
      res.writeHead(200, { "Content-Type": "text/html" });
      return res.end(scenarios.map((id) => `<a id="${id}" href="/${id}.bin">${id}</a>`).join(" "));
    }
    if (scenarios.some((id) => url.pathname === `/${id}.bin`)) {
      res.writeHead(200, {
        "Content-Type": "application/octet-stream",
        "Content-Length": payload.length,
        "Content-Disposition": `attachment; filename="${url.pathname.slice(1)}"`,
        "Accept-Ranges": "bytes",
      });
      return res.end(payload);
    }
    if (url.pathname !== "/tasks" || req.method !== "POST") return json(404, {});
    let raw = "";
    req.setEncoding("utf8");
    req.on("data", (chunk) => { raw += chunk; });
    req.on("end", () => {
      let body;
      try { body = JSON.parse(raw); } catch { return json(400, {}); }
      const post = { body, at: performance.now() };
      posts.push(post);
      const { filename, handoff_timeout_ms: budget } = body;
      console.log(`POST /tasks: ${filename}, budget=${budget}ms`);
      res.on("close", () => { post.closed = performance.now(); });
      if (!Number.isInteger(budget) || budget < 1 || budget > 13000) return json(400, {});
      // 正常确认、桌面按预算超时、桌面迟到（扩展应已主动断开）。
      const delay = filename === "late.bin" ? 14750 : filename === "timeout.bin" ? budget : 250;
      setTimeout(() => {
        post.replyAt = performance.now();
        if (res.destroyed) return;
        if (filename === "timeout.bin") return json(409, { error: "等待确认超时" });
        json(200, { id: 7, file_name: filename, size: payload.length });
      }, delay).unref();
    });
  });
  server.on("connect", (_, socket) => socket.destroy());
  const origin = () => `http://127.0.0.1:${server.address().port}`;
  return { server, origin, posts, sawDefaultPing: () => defaultPing };
}

async function checkDownloads(context, fixture, downloads) {
  const worker = context.serviceWorkers()[0] || await context.waitForEvent("serviceworker", { timeout: 10000 });
  const options = await context.newPage();
  await options.goto(new URL("options.html", worker.url()).href);
  await options.waitForFunction(() => document.querySelector("#port")?.value === "51230");
  await waitFor(fixture.sawDefaultPing, "未在隔离代理中观察到默认端口的 /ping");
  await options.fill("#port", String(fixture.server.address().port));
  await options.click("#save");
  await options.waitForSelector("#msg.ok", { timeout: 8000 });
  const version = await options.evaluate(() => chrome.runtime.getManifest().version);
  console.log(`Chromium ${context.browser().version()} / Swoop ${version} / ${fixture.origin()}`);

  const page = await context.newPage();
  page.on("download", (download) => console.log(`Browser download: ${download.suggestedFilename()}`));
  await page.goto(fixture.origin() + "/test");
  const lastResult = () => worker.evaluate(async () => (await chrome.storage.session.get("lastResult")).lastResult);
  const records = () => worker.evaluate(async () => (await chrome.downloads.search({})).map(({ url, state }) => [url, state]));
  for (const [index, id] of scenarios.entries()) {
    const start = performance.now();
    const filename = id + ".bin";
    const url = fixture.origin() + "/" + filename;
    const file = path.join(downloads, filename);
    await page.click("#" + id, { noWaitAfter: true });
    if (id === "delayed") {
      await waitFor(async () => fixture.posts[index] || await worker.evaluate(() => globalThis.delayedReleased),
        "浏览器完成后扩展没有放行迟到的文件名事件", 30000);
      assert.equal(fixture.posts.length, index, "浏览器已完成下载，扩展仍重复提交了任务");
      assert.deepEqual(fs.readFileSync(file), payload);
      console.log(`${id}: browser finished before handoff, no POST, bytes=${payload.length}`);
      continue;
    }
    const post = await waitFor(() => fixture.posts[index], `${id} 未收到 POST /tasks`, 14000);
    const budget = post.body.handoff_timeout_ms;
    assert.equal(post.body.url, url);
    assert.equal(post.body.filename, filename);
    assert.equal(post.body.source_page, page.url());
    assert.equal(post.body.await_user, true);
    assert.ok(Number.isInteger(budget) && budget >= 1 && budget <= 13000);
    if (id === "accepted") {
      await waitFor(async () => (await lastResult())?.url === url, "未收到交接结果");
      assert.equal((await lastResult()).ok, true);
      assert.equal(await worker.evaluate(() => globalThis.acceptedState), "interrupted", "浏览器下载没有被取消");
      assert.deepEqual(await records(), []);
      assert.equal(fs.existsSync(file), false);
      console.log(`${id}: budget=${budget}ms, lastResult.ok=true, no browser download`);
    } else {
      await waitFor(() => fs.existsSync(file), `${id} 未恢复浏览器下载`, 20000);
      const elapsed = Math.round(performance.now() - start);
      const bytes = fs.readFileSync(file);
      assert.equal(bytes.length, payload.length);
      assert.equal(sha256(bytes), sha256(payload));
      await waitFor(() => post.replyAt && post.closed, `${id} 请求未结束`);
      if (id === "timeout") {
        assert.ok(post.closed >= post.replyAt, "桌面回 409 之前扩展已断开");
        assert.equal((await lastResult()).ok, true, "桌面交回浏览器不应覆盖上次成功记录");
      } else {
        assert.ok(post.closed < post.replyAt, "迟到的 200 返回时扩展仍在等待");
        const result = await lastResult();
        assert.equal(result.url, url);
        assert.equal(result.ok, false);
        assert.equal(result.fellBack, true);
      }
      console.log(`${id}: budget=${budget}ms, connection=${Math.round(post.closed - post.at)}ms, saved=${elapsed}ms, bytes=${bytes.length}, sha256=${sha256(bytes)}`);
    }
    assert.equal(fixture.posts.length, index + 1, "重复提交了下载");
  }
  const expected = ["delayed.bin", "late.bin", "timeout.bin"];
  assert.deepEqual(fs.readdirSync(downloads).sort(), expected);
  assert.deepEqual((await records()).sort(), expected.map((name) => [fixture.origin() + "/" + name, "complete"]));
}

async function main() {
  let chromium;
  try { ({ chromium } = require("playwright")); }
  catch (cause) { throw new Error("需要本地 Playwright，可用 NODE_PATH 指向已有的 node_modules", { cause }); }
  const executablePath = process.env.SWOOP_GRABBER_CHROMIUM || chromium.executablePath();
  assert.ok(fs.existsSync(executablePath), "找不到完整 Chromium，请设置 SWOOP_GRABBER_CHROMIUM");
  assert.ok(fs.existsSync(path.join(extension, "manifest.json")), "请先在 extension/ 执行 npm run build");
  const fixture = createFixture();
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "swoop-chromium-"));
  const profile = path.join(root, "profile");
  const downloads = path.join(root, "downloads");
  try {
    const testExtension = path.join(root, "extension");
    fs.cpSync(extension, testExtension, { recursive: true });
    const background = path.join(testExtension, "background.js");
    fs.writeFileSync(background, `"use strict";\n(${delayOneDownload})();\n` + fs.readFileSync(background, "utf8"));
    fs.mkdirSync(downloads);
    fs.mkdirSync(path.join(profile, "Default"), { recursive: true });
    fs.writeFileSync(path.join(profile, "Default", "Preferences"), JSON.stringify({
      download: { default_directory: downloads, prompt_for_download: false, directory_upgrade: true },
    }));
    fixture.server.listen(0, "127.0.0.1");
    await once(fixture.server, "listening");
    const context = await chromium.launchPersistentContext(profile, {
      executablePath, headless: true, downloadsPath: downloads,
      args: [
        "--disable-extensions-except=" + testExtension, "--load-extension=" + testExtension,
        "--disable-background-networking", "--disable-component-update", "--disable-sync", "--disable-quic",
        "--proxy-server=" + fixture.origin(), "--proxy-bypass-list=<-loopback>",
        "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
      ],
    });
    try {
      // Playwright 默认替浏览器指定文件名，会绕过扩展的 onDeterminingFilename。
      const cdp = await context.newCDPSession(context.pages()[0]);
      await cdp.send("Browser.setDownloadBehavior", { behavior: "default", eventsEnabled: true });
      await checkDownloads(context, fixture, downloads);
    } finally {
      await context.close();
    }
  } finally {
    fixture.server.close();
    fixture.server.closeAllConnections();
    fs.rmSync(root, { recursive: true, force: true, maxRetries: 5 });
  }
  console.log("PASS");
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
