//! The proxy the OS or the environment assigns to a destination, resolved by the matcher the
//! reqwest transport uses: proxy environment variables first, then the Windows Internet
//! Settings registry or macOS SystemConfiguration. Neither transport evaluates PAC scripts or
//! WPAD auto-detection.
use base64::Engine as _;
use hyper_util::client::proxy::matcher::Matcher;
use url::Url;
use zeroize::Zeroizing;

use super::proxy::canonical_endpoint;

pub(crate) struct SystemProxy {
    /// Address handed to libcurl, never with user info.
    pub address: String,
    /// Set when the proxy is a concrete endpoint a saved `ProxyAuthRule` can be scoped to.
    pub endpoint: Option<String>,
    /// Username and password embedded in a proxy environment variable.
    pub embedded: Option<(Zeroizing<String>, Zeroizing<String>)>,
}

pub(crate) fn resolve(url: &Url) -> Option<SystemProxy> {
    resolve_with(&Matcher::from_system(), url)
}

pub(crate) fn resolve_with(matcher: &Matcher, url: &Url) -> Option<SystemProxy> {
    let intercept = matcher.intercept(&url.as_str().parse().ok()?)?;
    let address = intercept.uri().to_string().trim_end_matches('/').to_owned();
    let embedded = match (intercept.basic_auth(), intercept.raw_auth()) {
        (Some(header), _) => header
            .as_bytes()
            .strip_prefix(b"Basic ")
            .and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded).ok())
            .map(Zeroizing::new)
            .and_then(|pair| {
                let (user, password) = std::str::from_utf8(&pair).ok()?.split_once(':')?;
                Some((Zeroizing::new(user.to_owned()), Zeroizing::new(password.to_owned())))
            }),
        (None, Some((user, password))) => Some((Zeroizing::new(user.to_owned()), Zeroizing::new(password.to_owned()))),
        (None, None) => None,
    };
    Some(SystemProxy { endpoint: canonical_endpoint(&address).ok(), address, embedded })
}

/// Endpoints of the system proxy that can carry saved proxy credentials: the one used for
/// HTTPS destinations first, then the one for HTTP destinations when it differs.
pub fn system_proxy_endpoints() -> Vec<String> {
    let matcher = Matcher::from_system();
    let mut endpoints = Vec::new();
    for probe in ["https://system-proxy-probe.invalid/", "http://system-proxy-probe.invalid/"] {
        let endpoint =
            Url::parse(probe).ok().and_then(|url| resolve_with(&matcher, &url)).and_then(|proxy| proxy.endpoint);
        if let Some(endpoint) = endpoint
            && !endpoints.contains(&endpoint)
        {
            endpoints.push(endpoint);
        }
    }
    endpoints
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn destinations_follow_scheme_rules_and_exclusions() {
        let matcher = Matcher::builder()
            .http("proxy.example:8080")
            .https("socks5h://gate.example:1080")
            .no("intranet.example, 10.0.0.0/8")
            .build();
        let http = resolve_with(&matcher, &url("http://files.example/a")).unwrap();
        assert_eq!(http.address, "http://proxy.example:8080");
        assert_eq!(http.endpoint.as_deref(), Some("http://proxy.example:8080/"));
        assert!(http.embedded.is_none());
        let https = resolve_with(&matcher, &url("https://files.example/a")).unwrap();
        assert_eq!(https.address, "socks5h://gate.example:1080");
        assert_eq!(https.endpoint.as_deref(), Some("socks5h://gate.example:1080"));
        assert!(resolve_with(&matcher, &url("https://app.intranet.example/a")).is_none());
        assert!(resolve_with(&matcher, &url("http://10.1.2.3/a")).is_none());
        assert!(resolve_with(&Matcher::builder().build(), &url("https://files.example/a")).is_none());
    }

    #[test]
    fn embedded_credentials_never_stay_in_the_address_and_socks4_cannot_carry_a_rule() {
        let matcher = Matcher::builder()
            .http("http://us%20er:pa%3Ass@proxy.example:3128")
            .https("socks4://gate.example:1080")
            .build();
        let http = resolve_with(&matcher, &url("http://files.example/")).unwrap();
        assert_eq!(http.address, "http://proxy.example:3128");
        let (user, password) = http.embedded.unwrap();
        assert_eq!((user.as_str(), password.as_str()), ("us er", "pa:ss"));
        let https = resolve_with(&matcher, &url("https://files.example/")).unwrap();
        assert_eq!(https.address, "socks4://gate.example:1080");
        assert!(https.endpoint.is_none());
    }
}
