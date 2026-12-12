import { browser } from "./browser";
import { connectionIssue, ping } from "./api";
import { $ } from "./dom";
import { localizeDocument, normalizeLanguage, translate, type Language } from "./i18n";
import { parseDomainList, parseExtensionList } from "./rules";
import { loadSettings, normalizeSettings, pairingToken, savePairing, saveSettings } from "./settings";

const language = $<HTMLSelectElement>("language");
const port = $<HTMLInputElement>("port");
const tokenInput = $<HTMLInputElement>("pair-token");
const excluded = $<HTMLTextAreaElement>("excluded");
const includeExtensions = $<HTMLInputElement>("include-extensions");
const excludeExtensions = $<HTMLInputElement>("exclude-extensions");
const minSize = $<HTMLInputElement>("min-size");
const msg = $("msg");
const batchConcurrency = $<HTMLInputElement>("batch-concurrency");
const maxPageLinks = $<HTMLInputElement>("max-page-links");
const detectMedia = $<HTMLInputElement>("detect-media");
const maxMediaCandidates = $<HTMLInputElement>("max-media-candidates");
const mediaRetention = $<HTMLInputElement>("media-retention");
let currentLanguage: Language = "zh-CN";
let status = "";
let connection = "";
let checkRevision = 0;

async function testConnection(): Promise<void> {
  const revision = ++checkRevision;
  const p = Number(port.value);
  if (!Number.isInteger(p) || p < 1024 || p > 65535) {
    connection = "端口需在 1024–65535 之间";
  } else {
    connection = "连接中…";
    renderLanguage();
    const token = tokenInput.value.trim() || await pairingToken(p);
    const { status } = await ping(p, token);
    if (revision !== checkRevision) return;
    connection = {
      connected: "✓ 已连接",
      unpaired: token ? "令牌无效，请从 Swoop 重新复制" : "尚未配对",
      legacy: connectionIssue.legacy,
      offline: "✗ 连不上：Swoop 未运行或端口不一致",
    }[status];
  }
  renderLanguage();
}

function renderLanguage(): void {
  currentLanguage = normalizeLanguage(language.value);
  localizeDocument(document, currentLanguage);
  msg.textContent = translate(status, currentLanguage);
  $("test-result").textContent = translate(connection, currentLanguage);
}
function say(text: string, kind: "ok" | "err" | "" = ""): void {
  status = text;
  msg.className = `hint ${kind}`;
  renderLanguage();
}

async function load(): Promise<void> {
  const s = await loadSettings();
  language.value = s.language;
  port.value = String(s.port);
  excluded.value = s.excludedDomains.join("\n");
  includeExtensions.value = s.includedExtensions.join(", ");
  excludeExtensions.value = s.excludedExtensions.join(", ");
  minSize.value = String(s.minSizeMB);
  batchConcurrency.value = String(s.batchConcurrency);
  maxPageLinks.value = String(s.maxPageLinks);
  detectMedia.checked = s.detectMedia;
  maxMediaCandidates.value = String(s.maxMediaCandidates);
  mediaRetention.value = String(s.mediaRetentionMinutes);
  renderLanguage();
  await testConnection();
}

language.addEventListener("change", renderLanguage);
browser.storage.onChanged.addListener((changes, area) => {
  if (area === "sync" && changes.language) {
    language.value = normalizeLanguage(changes.language.newValue);
    renderLanguage();
  }
});
$("save").addEventListener("click", async () => {
  const p = Number(port.value);
  if (!Number.isInteger(p) || p < 1024 || p > 65535) {
    say("端口需在 1024–65535 之间", "err");
    return;
  }
  if (!batchConcurrency.checkValidity() || !maxPageLinks.checkValidity()) {
    say("同时提交数需为 1–6，每页链接上限需为 100–10000", "err");
    return;
  }
  if (!maxMediaCandidates.checkValidity() || !mediaRetention.checkValidity()) {
    say("媒体上限需为 10–500，保留时间需为 1–1440 分钟", "err");
    return;
  }
  const s = normalizeSettings({
    language: language.value,
    port: p,
    excludedDomains: parseDomainList(excluded.value),
    includedExtensions: parseExtensionList(includeExtensions.value),
    excludedExtensions: parseExtensionList(excludeExtensions.value),
    minSizeMB: Number(minSize.value),
    batchConcurrency: Number(batchConcurrency.value),
    maxPageLinks: Number(maxPageLinks.value),
    detectMedia: detectMedia.checked,
    maxMediaCandidates: Number(maxMediaCandidates.value),
    mediaRetentionMinutes: Number(mediaRetention.value),
  });
  const button = $<HTMLButtonElement>("save");
  button.disabled = true;
  try {
    const token = tokenInput.value.trim();
    if (token) {
      const bridge = await ping(p, token);
      if (bridge.status !== "connected") {
        say(bridge.status === "unpaired" ? "令牌无效，请从 Swoop 重新复制" : connectionIssue[bridge.status], "err");
        return;
      }
      await savePairing(p, token);
      tokenInput.value = "";
    }
    await saveSettings({ language: s.language, port: s.port, excludedDomains: s.excludedDomains, minSizeMB: s.minSizeMB,
      includedExtensions: s.includedExtensions, excludedExtensions: s.excludedExtensions,
      batchConcurrency: s.batchConcurrency, maxPageLinks: s.maxPageLinks, detectMedia: s.detectMedia,
      maxMediaCandidates: s.maxMediaCandidates, mediaRetentionMinutes: s.mediaRetentionMinutes });
    await load();
    say("已保存", "ok");
  } catch { say("保存失败，请重试", "err"); }
  finally { button.disabled = false; }
});

$("test").addEventListener("click", () => { void testConnection().catch(() => say("无法读取扩展设置", "err")); });
for (const input of [port, tokenInput]) {
  input.addEventListener("input", () => {
    checkRevision++;
    connection = "";
    renderLanguage();
  });
}

void load().catch(() => say("无法读取扩展设置", "err"));
