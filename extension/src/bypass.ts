import { browser } from "./browser";
import { BYPASS_LIFETIME, matchesBypass, type BypassClick } from "./rules";

interface Click extends BypassClick { tabId: number }
let pending: Promise<unknown> = Promise.resolve();

// 下载事件与多个页签的点击可并行到达。串行读写会话存储，确保一条标记最多使用一次。
function update<T>(change: (clicks: Click[]) => T): Promise<T> {
  const next = pending.catch(() => {}).then(async () => {
    const { bypassedLinks = [] } = await browser.storage.session.get("bypassedLinks");
    const stored = bypassedLinks as Click[];
    const cutoff = Date.now() - BYPASS_LIFETIME;
    const clicks = stored.filter((click) => click.at >= cutoff);
    const result = change(clicks);
    if (clicks.length !== stored.length || clicks.some((click, i) => click !== stored[i])) {
      await browser.storage.session.set({ bypassedLinks: clicks });
    }
    return result;
  });
  pending = next;
  return next;
}

export function recordClick(input: Click, alt: boolean): Promise<void> {
  return update((clicks) => {
    if (alt) clicks.push(input);
    else {
      for (let i = 0; i < clicks.length; i++) {
        const click = clicks[i]!;
        if (click.until === undefined && click.tabId === input.tabId && click.url === input.url && click.source === input.source) {
          clicks[i] = { ...click, until: input.at };
        }
      }
    }
  });
}

export function consumeBypass(item: chrome.downloads.DownloadItem): Promise<boolean> {
  return update((clicks) => {
    const index = clicks.findIndex((click) => matchesBypass(click, item));
    if (index < 0) return false;
    clicks.splice(index, 1);
    return true;
  });
}

export function clearExpiredClicks(): Promise<void> {
  return update(() => {});
}
