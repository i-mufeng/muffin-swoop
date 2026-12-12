import { browser } from "./browser";
import { BYPASS_LIFETIME } from "./rules";

const pending = new Map<string, ReturnType<typeof setTimeout>>();

window.addEventListener("click", (event) => {
  if (!event.isTrusted || event.button !== 0 || event.defaultPrevented) return;
  const link = event.composedPath().find((node) => node instanceof HTMLAnchorElement || node instanceof HTMLAreaElement);
  if (!link?.hasAttribute("href") || !/^https?:$/.test(link.protocol)) return;
  const url = link.href.split("#", 1)[0]!;
  const timer = pending.get(url);
  clearTimeout(timer);
  if (event.altKey) pending.set(url, setTimeout(() => pending.delete(url), BYPASS_LIFETIME));
  else pending.delete(url);
  const type = event.altKey ? "bypass-link" : timer === undefined ? "link-source" : "clear-bypass-link";
  void browser.runtime.sendMessage({ type, url, at: Date.now() }).catch(() => {});
}, true);
