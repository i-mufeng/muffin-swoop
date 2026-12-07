const POLICIES = new Set(["no-referrer", "no-referrer-when-downgrade", "same-origin", "origin", "strict-origin",
  "origin-when-cross-origin", "strict-origin-when-cross-origin", "unsafe-url"]);
const LEGACY_POLICIES: Record<string, string> = {
  never: "no-referrer", default: "strict-origin-when-cross-origin", always: "unsafe-url", "origin-when-crossorigin": "origin-when-cross-origin",
};

/** 响应头可用逗号列出多个策略，取最后一个可识别的；兼容 meta 的旧关键字，无法识别返回 undefined。 */
export function parseReferrerPolicy(value?: string): string | undefined {
  let policy: string | undefined;
  for (const raw of (value ?? "").split(",")) {
    const token = raw.trim().toLowerCase();
    const known = LEGACY_POLICIES[token] ?? (POLICIES.has(token) ? token : undefined);
    if (known) policy = known;
  }
  return policy;
}

/** 手动提交遵守 strict-origin-when-cross-origin，移除凭据和片段。 */
export function safeReferrer(target: string, source?: string, rawPolicy?: string): string | undefined {
  const policy = parseReferrerPolicy(rawPolicy);
  if (!source || policy === "no-referrer") return undefined;
  try {
    const to = new URL(target);
    const from = new URL(source);
    if (!/^https?:$/.test(from.protocol) || !/^https?:$/.test(to.protocol)) return undefined;
    if (from.protocol === "https:" && to.protocol !== "https:") return undefined;
    from.username = from.password = from.hash = "";
    if (policy === "same-origin" && from.origin !== to.origin) return undefined;
    if (policy === "origin" || policy === "strict-origin") return `${from.origin}/`;
    return from.origin === to.origin ? from.href : `${from.origin}/`;
  } catch { return undefined; }
}

/** 只生成预期的上下文头；非法控制字符不能进入持久化请求。 */
export function contextHeaders(userAgent: string, cookie?: string): [string, string][] {
  const valid = (value: string) => !/[\u0000-\u001f\u007f]/.test(value);
  const headers: [string, string][] = [];
  if (userAgent && valid(userAgent)) headers.push(["User-Agent", userAgent]);
  if (cookie && valid(cookie)) headers.push(["Cookie", cookie]);
  return headers;
}

/** Firefox 的下载项没有 finalUrl：记下最近的重定向，按原链接顺着跳转链找到最终地址。 */
export class RedirectLog {
  private readonly hops = new Map<string, { to: string; at: number }>();
  constructor(private readonly ttlMs = 60_000, private readonly max = 200) {}

  record(from: string, to: string, now = Date.now()): void {
    this.hops.delete(from);
    this.hops.set(from, { to, at: now });
    // Map 按插入顺序迭代：从最旧的开始清，直到数量和时效都满足
    for (const [key, hop] of this.hops) {
      if (this.hops.size <= this.max && now - hop.at < this.ttlMs) break;
      this.hops.delete(key);
    }
  }

  finalUrl(url: string, now = Date.now()): string | undefined {
    const seen = new Set([url]);
    let current = url;
    for (let hop = this.hops.get(current); hop && now - hop.at < this.ttlMs && !seen.has(hop.to); hop = this.hops.get(current)) {
      seen.add(hop.to);
      current = hop.to;
    }
    return current === url ? undefined : current;
  }

  /** Firefox 下载项的 url 已是跳转后的地址：倒着顺跳转链找回最初的链接；同一地址由几处跳来时取最近一次。 */
  originalUrl(url: string, now = Date.now()): string | undefined {
    const seen = new Set([url]);
    let current = url;
    for (;;) {
      let from: string | undefined;
      for (const [key, hop] of this.hops) if (hop.to === current && now - hop.at < this.ttlMs) from = key;
      if (from === undefined || seen.has(from)) break;
      seen.add(from);
      current = from;
    }
    return current === url ? undefined : current;
  }
}

/** 浏览器下载跳到了别的源（如登录后从 download.* 跳到 edelivery.*）时返回跳转目标；同源或非 HTTP(S) 返回 undefined。 */
export function redirectTarget(url: string, finalUrl?: string): string | undefined {
  if (!finalUrl) return undefined;
  try {
    const from = new URL(url);
    const to = new URL(finalUrl);
    if (!/^https?:$/.test(to.protocol) || from.origin === to.origin) return undefined;
    return to.href;
  } catch { return undefined; }
}
