//! 可持久化的网络策略；每次运行冻结客户端、超时、代理和重试参数。

use std::fmt;
use std::time::Duration;

use reqwest::header::{self, HeaderMap};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{Error, Result};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyConfig {
    /// http/https/socks5/socks5h 地址。当前版本不允许 URL 中包含账号密码。
    pub url: String,
    /// reqwest NO_PROXY 语法：主机、域名后缀、IP/CIDR 或 *；不填写协议和路径。
    pub bypass: Vec<String>,
}

impl ProxyConfig {
    pub(crate) fn bypasses(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.trim_matches(['[', ']']);
        self.bypass.iter().any(|entry| {
            let entry = entry.trim();
            if entry == "*" {
                return true;
            }
            if let Some((network, bits)) = entry.split_once('/') {
                let Ok(bits) = bits.parse::<u32>() else {
                    return false;
                };
                return match (host.parse::<std::net::IpAddr>(), network.parse::<std::net::IpAddr>()) {
                    (Ok(std::net::IpAddr::V4(ip)), Ok(std::net::IpAddr::V4(network))) if bits <= 32 => {
                        u32::from(ip).checked_shr(32 - bits).unwrap_or(0)
                            == u32::from(network).checked_shr(32 - bits).unwrap_or(0)
                    }
                    (Ok(std::net::IpAddr::V6(ip)), Ok(std::net::IpAddr::V6(network))) if bits <= 128 => {
                        u128::from(ip).checked_shr(128 - bits).unwrap_or(0)
                            == u128::from(network).checked_shr(128 - bits).unwrap_or(0)
                    }
                    _ => false,
                };
            }
            let entry = entry.trim_start_matches('.').trim_matches(['[', ']']);
            host.eq_ignore_ascii_case(entry)
                || host.to_ascii_lowercase().ends_with(&format!(".{}", entry.to_ascii_lowercase()))
        })
    }
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let address = Url::parse(&self.url)
            .map(|mut url| {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.to_string()
            })
            .unwrap_or_else(|_| "<无效代理地址>".into());
        f.debug_struct("ProxyConfig").field("url", &address).field("bypass", &self.bypass).finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkPolicy {
    pub connect_timeout_secs: u64,
    pub read_timeout_secs: u64,
    /// 单个 HTTP 请求（包含响应体）的总时间；None 不限制下载总时长。
    pub request_timeout_secs: Option<u64>,
    /// 首次请求之外的最大重试次数；探测和各下载区段分别计数。
    pub retries: u32,
    pub retry_delay_ms: u64,
    pub retry_max_delay_ms: u64,
    pub proxy: Option<ProxyConfig>,
    /// Non-secret proxy identity. Passwords live only in the runtime or system vault.
    pub proxy_auth: Option<crate::ProxyAuthRule>,
    /// 未配置手动代理时是否遵循系统/环境代理。
    pub use_system_proxy: bool,
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self {
            connect_timeout_secs: 15,
            read_timeout_secs: 30,
            request_timeout_secs: None,
            retries: 5,
            retry_delay_ms: 600,
            retry_max_delay_ms: 9600,
            proxy: None,
            proxy_auth: None,
            use_system_proxy: true,
        }
    }
}

impl NetworkPolicy {
    pub fn validate(&self) -> Result<()> {
        if !(1..=86400).contains(&self.connect_timeout_secs)
            || !(1..=86400).contains(&self.read_timeout_secs)
            || self.request_timeout_secs.is_some_and(|seconds| !(1..=86400).contains(&seconds))
        {
            return Err(Error::InvalidNetwork(swoop_i18n::tr!("超时需要介于 1 秒和 24 小时之间").into()));
        }
        if self.retries > 100
            || self.retry_delay_ms == 0
            || self.retry_max_delay_ms > 3_600_000
            || self.retry_max_delay_ms < self.retry_delay_ms
        {
            return Err(Error::InvalidNetwork(
                swoop_i18n::tr!("重试次数不得超过 100，退避时间需要介于 1 毫秒和 1 小时之间，且上限不得小于初始值")
                    .into(),
            ));
        }
        if let Some(proxy) = &self.proxy {
            let url = Url::parse(proxy.url.trim())
                .map_err(|_| Error::InvalidNetwork(swoop_i18n::tr!("代理地址无效").into()))?;
            if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") || url.host_str().is_none() {
                return Err(Error::InvalidNetwork(
                    swoop_i18n::tr!("代理需使用 http、https、socks5 或 socks5h 地址").into(),
                ));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(Error::InvalidNetwork(
                    swoop_i18n::tr!("代理地址不能包含账号密码；请使用独立代理认证设置").into(),
                ));
            }
            if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
                return Err(Error::InvalidNetwork(swoop_i18n::tr!("代理地址不能包含路径、查询参数或片段").into()));
            }
            if proxy
                .bypass
                .iter()
                .any(|host| host.trim().is_empty() || host.contains("://") || host.contains([',', '\r', '\n', '@']))
            {
                return Err(Error::InvalidNetwork(
                    swoop_i18n::tr!("代理排除列表需要填写主机、域名后缀或 IP/CIDR").into(),
                ));
            }
        }
        if let Some(rule) = &self.proxy_auth {
            rule.validate()?;
            // 没有手动代理时，规则属于系统代理；每个请求都拿解析到的端点与凭据登记的端点比对。
            match &self.proxy {
                Some(proxy) if crate::auth::proxy::canonical_endpoint(&proxy.url)? != rule.endpoint => {
                    return Err(Error::Authentication(
                        swoop_i18n::tr!("代理地址已改变，请重新配置对应代理凭据").into(),
                    ));
                }
                None if !self.use_system_proxy => {
                    return Err(Error::Authentication(swoop_i18n::tr!("代理认证需要手动代理地址或系统代理").into()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn retry_delay(&self, retry: u32) -> Duration {
        Duration::from_millis(
            self.retry_delay_ms
                .saturating_mul(2u64.saturating_pow(retry.saturating_sub(1)))
                .min(self.retry_max_delay_ms),
        )
    }
}

/// 下载客户端只走 HTTP/1.1：同一 `Client` 上的 HTTP/2 请求会复用一条 TCP 连接，
/// 多个分段挤在一个拥塞窗口里，多连接下载就退化成单连接。
pub(crate) fn download_client_builder() -> reqwest::ClientBuilder {
    Client::builder().http1_only()
}

#[derive(Clone)]
pub(crate) struct NetworkRuntime {
    pub policy: NetworkPolicy,
    pub client: Client,
    pub auth: crate::auth::AuthRuntime,
    user_agent: String,
}

impl NetworkRuntime {
    pub(crate) fn inherit_auth(&mut self, previous: &Self) {
        self.auth = previous.auth.clone();
        self.auth.inherit_proxy(self.policy.proxy_auth.as_ref(), previous.policy.proxy_auth.as_ref());
    }
    pub fn new(policy: NetworkPolicy, user_agent: &str) -> Result<Self> {
        policy.validate()?;
        let client = Self::build_client(&policy, user_agent)?;
        Ok(Self { policy, client, auth: crate::auth::AuthRuntime::default(), user_agent: user_agent.to_owned() })
    }

    /// reqwest 在构建客户端时读取系统代理。仅在独立探测或任务启动时刷新运行快照，
    /// 让分段、重试和重定向继续共用同一个客户端及连接池。
    pub(crate) fn refresh_system_proxy(&mut self) -> Result<()> {
        if self.policy.use_system_proxy && self.policy.proxy.is_none() {
            self.client = Self::build_client(&self.policy, &self.user_agent)?;
        }
        Ok(())
    }

    fn build_client(policy: &NetworkPolicy, user_agent: &str) -> Result<Client> {
        let mut builder = download_client_builder()
            .user_agent(user_agent)
            .connect_timeout(Duration::from_secs(policy.connect_timeout_secs))
            .read_timeout(Duration::from_secs(policy.read_timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .referer(false);
        if let Some(seconds) = policy.request_timeout_secs {
            builder = builder.timeout(Duration::from_secs(seconds));
        }
        if let Some(config) = &policy.proxy {
            let proxy = reqwest::Proxy::all(config.url.trim())?
                .no_proxy(reqwest::NoProxy::from_string(&config.bypass.join(",")));
            builder = builder.no_proxy().proxy(proxy);
        } else if !policy.use_system_proxy {
            builder = builder.no_proxy();
        }
        Ok(builder.build()?)
    }
}

pub(crate) fn retryable(error: &Error) -> bool {
    match error {
        Error::AuthTransport(code) => matches!(code, 5 | 6 | 7 | 18 | 28 | 52 | 55 | 56),
        Error::Ftp(error) => error.is_retryable(),
        Error::Request(error) => {
            error.is_timeout() || error.is_connect() || error.is_body() || error.is_decode() || error.is_request()
        }
        Error::Http(status) => matches!(status, 408 | 429 | 500..=599),
        Error::Throttled { .. } => true,
        Error::ShortRead | Error::Incomplete => true,
        _ => false,
    }
}

/// 服务器给的 `Retry-After` 最多等这么久；更长的等待交给用户稍后手动继续。
const RETRY_AFTER_CAP: Duration = Duration::from_secs(300);

/// 非 2xx 响应转成错误；429/503 带 `Retry-After` 时记下服务器要求的等待时长。
pub(crate) fn status_error(status: StatusCode, headers: &HeaderMap) -> Error {
    let code = status.as_u16();
    if matches!(code, 429 | 503)
        && let Some(after) = headers
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_retry_after(v, std::time::SystemTime::now()))
    {
        return Error::Throttled { status: code, after };
    }
    Error::Http(code)
}

/// RFC 9110 §10.2.3：秒数或 HTTP 日期；已过去的日期视为立即重试。
fn parse_retry_after(value: &str, now: std::time::SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or_default())
}

/// 第 `retry` 次重试前的等待：指数退避，服务器要求更久时按 `Retry-After`（不超过上限）。
pub(crate) fn retry_wait(policy: &NetworkPolicy, retry: u32, error: &Error) -> Duration {
    let backoff = policy.retry_delay(retry);
    match error {
        Error::Throttled { after, .. } => backoff.max((*after).min(RETRY_AFTER_CAP)),
        _ => backoff,
    }
}

pub(crate) async fn wait_retry(
    policy: &NetworkPolicy,
    retry: u32,
    error: &Error,
    cancel: &CancellationToken,
) -> Result<()> {
    tokio::select! {
        _ = tokio::time::sleep(retry_wait(policy, retry, error)) => Ok(()),
        _ = cancel.cancelled() => Err(Error::Cancelled),
    }
}

/// Engine 的客户端必须禁用自动重定向。跨源后只保留公开的协商头和 Range，且后续跳回源站也不恢复密钥。
/// 浏览器为跳转目标域名带来的 Cookie，值为 `<origin> <cookie>`（如 `https://a.example k=v`）。
/// 只随任务在进程内携带并持久化，从不原样发出：每一跳发请求前换成当前域名自己的 Cookie 头。
/// 已登录站点常把下载跳到另一个域名（download.oracle.com → edelivery.oracle.com），
/// 跨域时原 Cookie 必须丢弃，目标域名的登录态就靠它。
pub const REDIRECT_COOKIE: &str = "x-swoop-redirect-cookie";

/// 某一跳实际发出的请求头：去掉内部的 [`REDIRECT_COOKIE`]，没有 Cookie 时补上当前域名的那份
fn outgoing_headers(url: &Url, headers: &HeaderMap) -> HeaderMap {
    let origin = url.origin().ascii_serialization();
    let scoped = headers.get_all(REDIRECT_COOKIE).iter().find_map(|value| {
        let (o, cookie) = value.to_str().ok()?.split_once(' ')?;
        (o == origin).then(|| header::HeaderValue::from_str(cookie.trim()).ok()).flatten()
    });
    let mut out = headers.clone();
    out.remove(REDIRECT_COOKIE);
    if let Some(cookie) = scoped
        && !out.contains_key(header::COOKIE)
    {
        out.insert(header::COOKIE, cookie);
    }
    out
}

/// 跨域跳转只保留无害的头；Cookie、Authorization、Referer 等都不带到别的站点
fn cross_origin_headers(headers: &HeaderMap) -> HeaderMap {
    let mut safe = HeaderMap::new();
    for key in [header::RANGE, header::USER_AGENT, header::ACCEPT, header::ACCEPT_ENCODING, header::ACCEPT_LANGUAGE] {
        for value in headers.get_all(&key) {
            safe.append(key.clone(), value.clone());
        }
    }
    for value in headers.get_all(REDIRECT_COOKIE) {
        safe.append(REDIRECT_COOKIE, value.clone());
    }
    safe
}

/// 一些站点直接把 UTF-8 文件名写进 Location。交给 URL 解析器编码路径，保留已转义的签名参数。
fn redirect_target(current: &Url, location: &header::HeaderValue, authenticated: bool) -> Result<Url> {
    let invalid = || Error::InvalidNetwork(swoop_i18n::tr!("重定向地址无效").into());
    let location = std::str::from_utf8(location.as_bytes()).map_err(|_| invalid())?;
    if location.trim().is_empty() || location.chars().any(char::is_control) {
        return Err(invalid());
    }
    let next = current.join(location)?;
    let http = matches!(next.scheme(), "http" | "https");
    let credentials = !next.username().is_empty() || next.password().is_some();
    if authenticated && (!http || credentials) {
        return Err(Error::Authentication(swoop_i18n::tr!("认证请求拒绝含凭据或非 HTTP 的重定向").into()));
    }
    if !http {
        return Err(Error::UnsupportedScheme(next.scheme().into()));
    }
    if credentials {
        return Err(invalid());
    }
    if authenticated && current.scheme() == "https" && next.scheme() == "http" {
        return Err(Error::Authentication(swoop_i18n::tr!("认证请求拒绝 HTTPS 降级重定向").into()));
    }
    Ok(next)
}

pub(crate) async fn get_following_redirects(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
) -> Result<reqwest::Response> {
    let mut current = url.clone();
    let mut headers = headers.clone();
    for hop in 0..=10 {
        let response = client.get(current.clone()).headers(outgoing_headers(&current, &headers)).send().await?;
        if !matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            return Ok(response);
        }
        let Some(location) = response.headers().get(header::LOCATION) else {
            return Ok(response);
        };
        if hop == 10 {
            return Err(Error::InvalidNetwork(swoop_i18n::tr!("重定向次数超过 10 次").into()));
        }
        let next = redirect_target(&current, location, false)?;
        if current.origin() != next.origin() {
            headers = cross_origin_headers(&headers);
        }
        current = next;
    }
    unreachable!("重定向循环有明确上限")
}

/// Shared response shape preserves the existing Range / validator / streaming checks.
pub(crate) enum NetworkResponse {
    Http(reqwest::Response),
    Auth(crate::auth::transport::CurlResponse),
}
impl NetworkResponse {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Http(r) => r.status(),
            Self::Auth(r) => r.status(),
        }
    }
    pub fn headers(&self) -> &HeaderMap {
        match self {
            Self::Http(r) => r.headers(),
            Self::Auth(r) => r.headers(),
        }
    }
    pub fn url(&self) -> &Url {
        match self {
            Self::Http(r) => r.url(),
            Self::Auth(r) => r.url(),
        }
    }
    pub fn content_length(&self) -> Option<u64> {
        self.headers().get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
    }
    pub async fn chunk(&mut self) -> Result<Option<bytes::Bytes>> {
        match self {
            Self::Http(r) => Ok(r.chunk().await?),
            Self::Auth(r) => r.chunk().await,
        }
    }
}
impl NetworkRuntime {
    pub async fn get(&self, url: &Url, headers: &HeaderMap) -> Result<NetworkResponse> {
        let rule = self.auth.rule(url).cloned();
        if rule.is_none() && self.policy.proxy_auth.is_none() {
            return get_following_redirects(&self.client, url, headers).await.map(NetworkResponse::Http);
        }
        if rule.is_some() && headers.contains_key(header::AUTHORIZATION) {
            return Err(Error::Authentication(
                swoop_i18n::tr!("站点认证不能与自定义 Authorization 请求头同时使用").into(),
            ));
        }
        if headers.contains_key(header::PROXY_AUTHORIZATION) {
            return Err(Error::Authentication(
                swoop_i18n::tr!("请使用代理认证配置，不能通过请求头传递代理密码").into(),
            ));
        }
        let site = match rule {
            Some(rule) => Some((rule.clone(), self.auth.credentials(&rule).await?)),
            None => None,
        };
        let mut current = url.clone();
        let mut headers = headers.clone();
        let mut auth_allowed = true;
        for hop in 0..=10 {
            let bypass = self.policy.proxy.as_ref().is_some_and(|proxy| proxy.bypasses(&current));
            let proxy_rule = crate::auth::proxy::applicable(&self.policy, &current);
            let proxy_secret = match proxy_rule {
                Some(rule) => self.auth.proxy_credentials(rule).await?,
                None => None,
            };
            let mut policy = self.policy.clone();
            if bypass {
                policy.proxy = None;
                policy.proxy_auth = None;
                policy.use_system_proxy = false;
            }
            let response = if (auth_allowed && site.is_some()) || self.policy.proxy_auth.is_some() {
                NetworkResponse::Auth(
                    crate::auth::transport::get(
                        policy,
                        self.user_agent.clone(),
                        current.clone(),
                        outgoing_headers(&current, &headers),
                        if auth_allowed { site.clone() } else { None },
                        proxy_secret.clone(),
                    )
                    .await?,
                )
            } else {
                NetworkResponse::Http(
                    self.client.get(current.clone()).headers(outgoing_headers(&current, &headers)).send().await?,
                )
            };
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let Some(location) = response.headers().get(header::LOCATION) else {
                return Ok(response);
            };
            if hop == 10 {
                return Err(Error::InvalidNetwork(swoop_i18n::tr!("重定向次数超过 10 次").into()));
            }
            let next = redirect_target(&current, location, true)?;
            if current.origin() != next.origin() {
                auth_allowed = false;
                headers = cross_origin_headers(&headers);
            }
            current = next;
        }
        unreachable!("bounded redirect loop")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(parse_retry_after(" 120 ", now), Some(Duration::from_secs(120)));
        let later = httpdate::fmt_http_date(now + Duration::from_secs(30));
        assert_eq!(parse_retry_after(&later, now), Some(Duration::from_secs(30)));
        let earlier = httpdate::fmt_http_date(now - Duration::from_secs(30));
        assert_eq!(parse_retry_after(&earlier, now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
    }

    #[test]
    fn throttled_waits_follow_server_but_stay_bounded() {
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, "7".parse().unwrap());
        assert!(matches!(
            status_error(StatusCode::TOO_MANY_REQUESTS, &headers),
            Error::Throttled { status: 429, after } if after == Duration::from_secs(7)
        ));
        assert!(matches!(status_error(StatusCode::FORBIDDEN, &headers), Error::Http(403)));
        assert!(matches!(status_error(StatusCode::SERVICE_UNAVAILABLE, &HeaderMap::new()), Error::Http(503)));

        let policy = NetworkPolicy::default();
        let throttled = |secs| Error::Throttled { status: 503, after: Duration::from_secs(secs) };
        assert_eq!(retry_wait(&policy, 1, &throttled(7)), Duration::from_secs(7));
        assert_eq!(retry_wait(&policy, 1, &throttled(0)), policy.retry_delay(1), "不低于本地退避");
        assert_eq!(retry_wait(&policy, 1, &throttled(86_400)), RETRY_AFTER_CAP);
        assert_eq!(retry_wait(&policy, 3, &Error::Http(503)), policy.retry_delay(3));
        assert!(retryable(&throttled(1)));
    }

    fn test_tls_acceptor() -> tokio_rustls::TlsAcceptor {
        use std::sync::Arc;
        use tokio_rustls::rustls::{
            ServerConfig,
            crypto::aws_lc_rs,
            pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
        };

        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
        let certs = CertificateDer::pem_file_iter(format!("{fixtures}/tls-test-cert.pem"))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_file(format!("{fixtures}/tls-test-key.pem")).unwrap();
        let mut config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        tokio_rustls::TlsAcceptor::from(Arc::new(config))
    }

    #[tokio::test]
    async fn certificate_errors_explain_the_failure_without_exposing_the_download_url() {
        let acceptor = test_tls_acceptor();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            assert!(acceptor.accept(tcp).await.is_err());
        });
        let client = download_client_builder().no_proxy().build().unwrap();
        let url = format!("https://127.0.0.1:{port}/private.iso?token=secret");
        let error = client.get(url).send().await.unwrap_err();
        let message = Error::Request(error).to_string();
        assert!(message.contains("证书") || message.contains("certificate"), "{message}");
        assert!(!message.contains("private") && !message.contains("secret"));
        server.await.unwrap();
    }

    /// 服务端优先选 h2；下载客户端若在 ALPN 里提供了 h2，就会协商成 h2。
    #[tokio::test]
    async fn download_client_never_negotiates_http2() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let acceptor = test_tls_acceptor();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let alpn = tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
            // Windows 在请求仍未读完时关闭连接会触发 TCP 重置。
            let mut lines = BufReader::new(&mut tls).lines();
            while lines.next_line().await.unwrap().is_some_and(|line| !line.is_empty()) {}
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            tls.shutdown().await.unwrap();
            alpn
        });

        let client = download_client_builder().no_proxy().tls_danger_accept_invalid_certs(true).build().unwrap();
        let response = client.get(format!("https://localhost:{port}/")).send().await.unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_11);
        assert_eq!(server.await.unwrap().as_deref(), Some(&b"http/1.1"[..]));
    }

    #[test]
    fn redirects_accept_utf8_without_relaxing_origin_or_credential_rules() {
        let current = Url::parse("https://origin.example/files/start").unwrap();
        let target =
            |value: &[u8], auth| redirect_target(&current, &header::HeaderValue::from_bytes(value).unwrap(), auth);
        for auth in [false, true] {
            let next = target("镜像.iso?sig=a%2Fb+c".as_bytes(), auth).unwrap();
            assert_eq!(next.as_str(), "https://origin.example/files/%E9%95%9C%E5%83%8F.iso?sig=a%2Fb+c");
            let cdn = target("//cdn.example/镜像.iso".as_bytes(), auth).unwrap();
            assert_ne!(current.origin(), cdn.origin());
            assert!(target(b"//user:password@cdn.example/file", auth).is_err());
            assert!(target(b"ftp://cdn.example/file", auth).is_err());
            assert!(target(b"/invalid-\xff", auth).is_err());
            assert!(target(b"/invalid\tname", auth).is_err());
        }
        assert!(matches!(target(b"http://cdn.example/file", true), Err(Error::Authentication(_))));
    }

    #[test]
    fn redirect_cookies_only_reach_their_own_origin() {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, "a=1".parse().unwrap());
        headers.append(REDIRECT_COOKIE, "https://edelivery.example k=v".parse().unwrap());
        let first = Url::parse("https://download.example/f.zip").unwrap();
        let out = outgoing_headers(&first, &headers);
        assert_eq!(out[header::COOKIE], "a=1");
        assert!(!out.contains_key(REDIRECT_COOKIE), "内部头不能发出去");

        let crossed = cross_origin_headers(&headers);
        let target = Url::parse("https://edelivery.example/akam/f.zip?AuthParam=1").unwrap();
        assert_eq!(outgoing_headers(&target, &crossed)[header::COOKIE], "k=v");
        for other in ["https://evil.example/", "http://edelivery.example/"] {
            let out = outgoing_headers(&Url::parse(other).unwrap(), &crossed);
            assert!(!out.contains_key(header::COOKIE), "{other}");
            assert!(!out.contains_key(REDIRECT_COOKIE));
        }
    }
}
