//! Explicit, in-memory credentials. These types deliberately do not serialize.
use std::{fmt, time::SystemTime};

use reqwest::{RequestBuilder, header::COOKIE};
use url::Url;

use crate::{MediaError, network_url};

#[derive(Clone)]
pub enum MediaAuthorization {
    Basic { username: String, password: String },
    Bearer(String),
}

/// A cookie can only reach its enclosing exact origin; subdomain grants are
/// intentionally unsupported. Path and Secure impose additional restrictions.
#[derive(Clone)]
pub struct ScopedCookie {
    pub name: String,
    pub value: String,
    pub path: String,
    pub secure: bool,
    pub expires_at: Option<SystemTime>,
}

#[derive(Clone)]
pub struct OriginCredentials {
    origin: Url,
    authorization: Option<MediaAuthorization>,
    cookies: Vec<ScopedCookie>,
}

#[derive(Clone, Default)]
pub struct MediaSessionAuth {
    origins: Vec<OriginCredentials>,
    scope: String,
}

macro_rules! redacted_debug {
    ($($ty:ty),+) => {$(
        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($ty), "(<redacted>)"))
            }
        }
    )+};
}
redacted_debug!(
    MediaAuthorization,
    ScopedCookie,
    OriginCredentials,
    MediaSessionAuth
);

fn safe_value(value: &str) -> bool {
    value.len() <= 8 * 1024 && value.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Per-origin cookie budget enforced by [`OriginCredentials::new`].
const MAX_COOKIES: usize = 64;
const MAX_COOKIE_BYTES: usize = 32 * 1024;

fn cookie_bytes(cookie: &ScopedCookie) -> usize {
    cookie.name.len() + cookie.value.len() + 3
}

impl ScopedCookie {
    /// A token name, a value of RFC 6265 cookie-octets and an absolute path:
    /// the only cookies [`OriginCredentials::new`] accepts.
    pub fn is_valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.len() <= 256
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            && safe_value(&self.value)
            && !self
                .value
                .bytes()
                .any(|b| b <= 0x20 || b"\",;\\".contains(&b))
            && self.path.starts_with('/')
            && safe_value(&self.path)
    }
}

/// Browsers keep cookies this crate will not send (a space, comma, quote or
/// non-ASCII byte in the value) and sites may set more than the budget. Keeps,
/// in order, the cookies [`OriginCredentials::new`] accepts and drops the rest,
/// so one unrelated cookie does not reject a whole browser session.
pub fn admissible_cookies(cookies: impl IntoIterator<Item = ScopedCookie>) -> Vec<ScopedCookie> {
    let mut kept = Vec::new();
    let mut bytes = 0;
    for cookie in cookies {
        if kept.len() == MAX_COOKIES {
            break;
        }
        if cookie.is_valid() && bytes + cookie_bytes(&cookie) <= MAX_COOKIE_BYTES {
            bytes += cookie_bytes(&cookie);
            kept.push(cookie);
        }
    }
    kept
}

impl OriginCredentials {
    pub fn new(
        origin: &str,
        authorization: Option<MediaAuthorization>,
        cookies: Vec<ScopedCookie>,
    ) -> Result<Self, MediaError> {
        let origin = network_url(origin).map_err(|_| MediaError::InvalidAuth)?;
        if origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
            || cookies.len() > MAX_COOKIES
        {
            return Err(MediaError::InvalidAuth);
        }
        match &authorization {
            Some(MediaAuthorization::Basic { username, password })
                if !safe_value(username) || username.contains(':') || !safe_value(password) =>
            {
                return Err(MediaError::InvalidAuth);
            }
            Some(MediaAuthorization::Bearer(token))
                if token.is_empty() || !safe_value(token) || token.contains(' ') =>
            {
                return Err(MediaError::InvalidAuth);
            }
            _ => {}
        }
        if cookies.iter().map(cookie_bytes).sum::<usize>() > MAX_COOKIE_BYTES
            || !cookies.iter().all(ScopedCookie::is_valid)
        {
            return Err(MediaError::InvalidAuth);
        }
        Ok(Self {
            origin,
            authorization,
            cookies,
        })
    }

    fn apply(&self, mut request: RequestBuilder, url: &Url) -> RequestBuilder {
        if self.origin.origin() != url.origin() {
            return request;
        }
        request = match &self.authorization {
            Some(MediaAuthorization::Basic { username, password }) => {
                request.basic_auth(username, Some(password))
            }
            Some(MediaAuthorization::Bearer(token)) => request.bearer_auth(token),
            None => request,
        };
        let mut cookies: Vec<_> = self
            .cookies
            .iter()
            .filter(|cookie| {
                (!cookie.secure || url.scheme() == "https")
                    && cookie
                        .expires_at
                        .is_none_or(|expires| expires > SystemTime::now())
                    && (url.path() == cookie.path
                        || (url.path().starts_with(&cookie.path)
                            && (cookie.path.ends_with('/')
                                || url.path().as_bytes().get(cookie.path.len()) == Some(&b'/'))))
            })
            .collect();
        cookies.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        if !cookies.is_empty() {
            let value = cookies
                .iter()
                .map(|cookie| format!("{}={}", cookie.name, cookie.value))
                .collect::<Vec<_>>()
                .join("; ");
            request = request.header(COOKIE, value);
        }
        request
    }
}

impl MediaSessionAuth {
    pub fn new(origins: Vec<OriginCredentials>) -> Result<Self, MediaError> {
        if origins.len() > 32
            || origins.iter().enumerate().any(|(index, item)| {
                origins[..index]
                    .iter()
                    .any(|previous| previous.origin.origin() == item.origin.origin())
            })
        {
            return Err(MediaError::InvalidAuth);
        }
        Ok(Self { origins, scope: uuid::Uuid::new_v4().to_string() })
    }

    /// Random per-session cache partition; never derives a key from credentials.
    pub(crate) fn cache_scope(&self) -> &str {
        if self.is_empty() { "public" } else { &self.scope }
    }

    pub fn is_empty(&self) -> bool {
        self.origins.is_empty()
    }

    pub(crate) fn apply(&self, request: RequestBuilder, url: &Url) -> RequestBuilder {
        match self
            .origins
            .iter()
            .find(|entry| entry.origin.origin() == url.origin())
        {
            Some(entry) => entry.apply(request, url),
            None => request,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, value: &str) -> ScopedCookie {
        ScopedCookie {
            name: name.into(),
            value: value.into(),
            path: "/".into(),
            secure: false,
            expires_at: None,
        }
    }

    #[test]
    fn admissible_cookies_drop_unsendable_ones_and_stay_within_budget() {
        let names = |cookies: &[ScopedCookie]| cookies.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        let browser = vec![
            cookie("cookieyes-consent", "consentid:abc,consent:yes"),
            cookie("session", "token"),
            cookie("quoted", "\"a b\""),
            cookie("bad name", "x"),
            cookie("lang", "中文"),
            ScopedCookie { path: "relative".into(), ..cookie("p", "1") },
            cookie("theme", "dark"),
        ];
        assert!(OriginCredentials::new("https://media.example", None, browser.clone()).is_err());
        let kept = admissible_cookies(browser);
        assert_eq!(names(&kept), ["session", "theme"]);
        assert!(OriginCredentials::new("https://media.example", None, kept).is_ok());

        let many = (0..100).map(|i| cookie(&format!("c{i}"), "v"));
        let kept = admissible_cookies(many);
        assert_eq!(kept.len(), MAX_COOKIES);
        assert_eq!(kept[0].name, "c0");
        assert!(OriginCredentials::new("https://media.example", None, kept).is_ok());

        let big = "v".repeat(8 * 1024);
        let large = (0..6).map(|i| cookie(&format!("big{i}"), &big)).chain([cookie("small", "1")]);
        let kept = admissible_cookies(large);
        assert_eq!(names(&kept), ["big0", "big1", "big2", "small"], "a cookie past the size budget is skipped, a later one that fits is kept");
        assert!(OriginCredentials::new("https://media.example", None, kept).is_ok());
    }
}
