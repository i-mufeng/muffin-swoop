// @vitest-environment happy-dom
import { expect, it, vi } from "vitest";

it("内容脚本只报告真实点击，区分来源、Alt 放行和撤销放行，并保留网页默认行为", async () => {
  const sendMessage = vi.fn(async () => {});
  vi.stubGlobal("chrome", { runtime: { sendMessage } });
  await import("./link-click");
  document.body.innerHTML = '<a href="https://example.test/file#section"><span>文件</span></a>';
  const target = document.querySelector("span")!;
  function click(altKey: boolean, trusted: boolean) {
    const event = new MouseEvent("click", { altKey, button: 0, bubbles: true, cancelable: true, composed: true });
    if (trusted) Object.defineProperty(event, "isTrusted", { value: true });
    target.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
  }
  window.dispatchEvent(new MessageEvent("message", { data: { type: "submit-page-link" } }));
  click(true, false);
  click(false, false);
  expect(sendMessage).not.toHaveBeenCalled();
  click(true, true);
  expect(sendMessage).toHaveBeenLastCalledWith({ type: "bypass-link", url: "https://example.test/file", at: expect.any(Number) });
  click(false, true);
  expect(sendMessage).toHaveBeenLastCalledWith({ type: "clear-bypass-link", url: "https://example.test/file", at: expect.any(Number) });
  click(false, true);
  expect(sendMessage).toHaveBeenLastCalledWith({ type: "link-source", url: "https://example.test/file", at: expect.any(Number) });
  expect(sendMessage).toHaveBeenCalledTimes(3);
});
