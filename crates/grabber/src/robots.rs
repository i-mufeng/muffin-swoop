//! robots.txt records beyond Allow/Disallow, which the `robotstxt` matcher does
//! not expose: Crawl-delay for the agent's group and global Sitemap lines.
use std::time::Duration;

use url::Url;

/// Longest Crawl-delay honoured; larger values are clamped to keep a crawl finite.
pub(crate) const MAX_CRAWL_DELAY: Duration = Duration::from_secs(30);
/// RFC 9309 §2.5: crawlers parse at least the first 500 KiB.
pub(crate) const PARSE_LIMIT: usize = 500 * 1024;
/// Sitemap lines read from one robots.txt.
const MAX_SITEMAPS: usize = 64;

pub(crate) struct Robots {
    /// `None` when the file is unavailable (RFC 9309 §2.3.1.3): no restrictions.
    rules: Option<String>,
    pub crawl_delay: Option<Duration>,
    pub sitemaps: Vec<Url>,
}

impl Robots {
    pub fn unavailable() -> Self {
        Self { rules: None, crawl_delay: None, sitemaps: vec![] }
    }

    pub fn parse(text: String, agent: &str) -> Self {
        let crawl_delay = crawl_delay(&text, agent);
        let sitemaps = sitemaps(&text);
        Self { rules: Some(text), crawl_delay, sitemaps }
    }

    pub fn allows(&self, agent: &str, url: &Url) -> bool {
        self.rules
            .as_deref()
            .is_none_or(|text| robotstxt::DefaultMatcher::default().one_agent_allowed_by_robots(text, agent, url.as_str()))
    }
}

fn records(text: &str) -> impl Iterator<Item = (String, &str)> {
    text.trim_start_matches('\u{feff}').lines().filter_map(|line| {
        let line = line.split('#').next().unwrap_or("");
        let (key, value) = line.split_once(':')?;
        Some((key.trim().to_ascii_lowercase(), value.trim()))
    })
}

/// RFC 9309 §2.2.1: the product token is matched case-insensitively against the
/// leading `[A-Za-z_-]` run of the user-agent value.
fn names_agent(value: &str, agent: &str) -> bool {
    let token = value.split(|c: char| !(c.is_ascii_alphabetic() || c == '_' || c == '-')).next().unwrap_or("");
    !token.is_empty() && token.eq_ignore_ascii_case(agent)
}

/// Crawl-delay of the groups naming `agent`, else of the `*` groups. A group
/// naming the agent without a delay means no delay, as with its other rules.
fn crawl_delay(text: &str, agent: &str) -> Option<Duration> {
    let mut specific: Option<Option<f64>> = None;
    let mut global: Option<f64> = None;
    let (mut names_us, mut names_all, mut in_rules) = (false, false, false);
    for (key, value) in records(text) {
        match key.as_str() {
            "user-agent" => {
                if in_rules {
                    (names_us, names_all, in_rules) = (false, false, false);
                }
                if value.starts_with('*') {
                    names_all = true;
                } else if names_agent(value, agent) {
                    names_us = true;
                    specific.get_or_insert(None);
                }
            }
            "crawl-delay" => {
                in_rules = true;
                let Some(seconds) = value.parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0) else {
                    continue;
                };
                if names_us {
                    let slot = specific.get_or_insert(None);
                    *slot = Some(slot.map_or(seconds, |old| old.max(seconds)));
                }
                if names_all {
                    global = Some(global.map_or(seconds, |old| old.max(seconds)));
                }
            }
            // Sitemap records are global and do not end a group.
            "sitemap" => {}
            _ => in_rules = true,
        }
    }
    let seconds = match specific {
        Some(delay) => delay?,
        None => global?,
    };
    (seconds > 0.0).then(|| Duration::from_secs_f64(seconds.min(MAX_CRAWL_DELAY.as_secs_f64())))
}

fn sitemaps(text: &str) -> Vec<Url> {
    records(text)
        .filter(|(key, _)| key == "sitemap")
        .filter_map(|(_, value)| Url::parse(value).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .take(MAX_SITEMAPS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crawl_delay_follows_the_agent_group() {
        let text = "User-agent: *\nDisallow: /private\nCrawl-delay: 9\n\n\
                    User-agent: other\nUser-agent: swoopgrabber/2\nCrawl-delay: 1.5 # seconds\n";
        assert_eq!(crawl_delay(text, "SwoopGrabber"), Some(Duration::from_millis(1500)));
        assert_eq!(crawl_delay(text, "Unknown"), Some(Duration::from_secs(9)));
        // Naming the agent without a delay overrides the global group.
        assert_eq!(crawl_delay("User-agent: *\nCrawl-delay: 4\n\nUser-agent: SwoopGrabber\nDisallow:\n", "SwoopGrabber"), None);
        // A rule line ends the user-agent list of a group.
        assert_eq!(crawl_delay("User-agent: SwoopGrabber\nDisallow: /x\nUser-agent: *\nCrawl-delay: 3\n", "SwoopGrabber"), None);
        assert_eq!(crawl_delay("User-agent: *\nCrawl-delay: 86400\n", "SwoopGrabber"), Some(MAX_CRAWL_DELAY));
        assert_eq!(crawl_delay("User-agent: *\nCrawl-delay: soon\nCrawl-delay: -1\n", "SwoopGrabber"), None);
        assert_eq!(crawl_delay("\u{feff}user-AGENT: *\ncrawl-delay:2", "SwoopGrabber"), Some(Duration::from_secs(2)));
        // Agent tokens are compared whole.
        assert_eq!(crawl_delay("User-agent: SwoopGrabberX\nCrawl-delay: 5\n", "SwoopGrabber"), None);
    }

    #[test]
    fn sitemap_lines_are_global_absolute_urls() {
        let text = "Sitemap: https://example.org/a.xml\nUser-agent: *\nSitemap: http://example.org/b.xml.gz\n\
                    Crawl-delay: 2\nsitemap: /relative.xml\nSitemap: ftp://example.org/c.xml\n";
        let robots = Robots::parse(text.into(), "SwoopGrabber");
        assert_eq!(
            robots.sitemaps.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://example.org/a.xml", "http://example.org/b.xml.gz"]
        );
        assert_eq!(robots.crawl_delay, Some(Duration::from_secs(2)));
        assert!(Robots::unavailable().allows("SwoopGrabber", &Url::parse("https://example.org/x").unwrap()));
    }
}
