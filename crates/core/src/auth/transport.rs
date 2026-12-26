//! Bounded streaming libcurl transport. Redirects remain owned by NetworkRuntime.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use curl::easy::{Auth, Easy2, Handler, List, WriteError};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use swoop_i18n::trf;
use tokio::sync::{mpsc, oneshot};
use url::Url;

use super::{AuthSecret, CredentialStorage, HttpAuthScheme, ProxyAuthScheme, SiteAuthRule};
use crate::network::NetworkPolicy;
use crate::{Error, Result};

type Head = (StatusCode, HeaderMap);
pub(crate) struct CurlResponse {
    status: StatusCode,
    headers: HeaderMap,
    url: Url,
    chunks: mpsc::Receiver<Bytes>,
    done: Option<oneshot::Receiver<Result<()>>>,
    cancel: Arc<AtomicBool>,
}
impl CurlResponse {
    pub fn status(&self) -> StatusCode {
        self.status
    }
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }
    pub fn url(&self) -> &Url {
        &self.url
    }
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        if let Some(chunk) = self.chunks.recv().await {
            return Ok(Some(chunk));
        }
        if let Some(done) = self.done.take() {
            done.await.map_err(|_| Error::Authentication(swoop_i18n::tr!("认证请求工作线程异常退出").into()))??;
        }
        Ok(None)
    }
}
impl Drop for CurlResponse {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
struct CancelOnDrop(Option<Arc<AtomicBool>>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = &self.0 {
            cancel.store(true, Ordering::Release);
        }
    }
}

struct Receiver {
    head: Option<oneshot::Sender<Result<Head>>>,
    chunks: mpsc::Sender<Bytes>,
    status: StatusCode,
    headers: HeaderMap,
    header_bytes: usize,
    cancel: Arc<AtomicBool>,
    last_activity: Instant,
    read_timeout: Option<Duration>,
    read_timed_out: bool,
    diagnosis: Option<Diagnosis>,
}
impl Receiver {
    fn send_head(&mut self) -> bool {
        self.head.take().is_none_or(|sender| sender.send(Ok((self.status, self.headers.clone()))).is_ok())
    }
}

/// Why libcurl gave up, recovered from its own informational text. The bare CURLcode
/// cannot tell an OS-rejected challenge from a revoked certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Diagnosis {
    /// SSPI / GSS-API refused the handshake; the SECURITY_STATUS when libcurl printed one.
    Handshake(Option<u32>),
    CertificateRevoked,
    RevocationUnknown,
}
impl Diagnosis {
    fn parse(text: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(text).ok()?;
        if text.contains("CRYPT_E_REVOKED") || text.contains("has been revoked") {
            return Some(Self::CertificateRevoked);
        }
        if text.contains("CRYPT_E_REVOCATION_OFFLINE")
            || text.contains("CRYPT_E_NO_REVOCATION_CHECK")
            || text.contains("revocation status is unknown")
        {
            return Some(Self::RevocationUnknown);
        }
        let handshake = ["handshake failure", "InitializeSecurityContext failed", "CompleteAuthToken failed", "SSPI:"];
        if !text.starts_with("schannel") && handshake.iter().any(|marker| text.contains(marker)) {
            let status = text.match_indices("0x").find_map(|(at, _)| {
                let digits = text.get(at + 2..at + 10)?;
                u32::from_str_radix(digits, 16).ok()
            });
            return Some(Self::Handshake(status));
        }
        None
    }
}

// libcurl reports HTTP/2 and HTTP/3 without a reason phrase, e.g. "HTTP/2 206\r\n".
// Parse only the code so a non-UTF-8 HTTP/1.1 reason phrase is harmless too.
fn response_status(line: &[u8]) -> Option<StatusCode> {
    let code = line.split(u8::is_ascii_whitespace).filter(|part| !part.is_empty()).nth(1)?;
    StatusCode::from_bytes(code).ok()
}

impl Handler for Receiver {
    fn debug(&mut self, kind: curl::easy::InfoType, data: &[u8]) {
        // Only libcurl's own text is classified. Header and body traces carry
        // credentials and are never kept or printed.
        if matches!(kind, curl::easy::InfoType::Text)
            && let Some(found) = Diagnosis::parse(data)
        {
            self.diagnosis = Some(found);
        }
    }
    fn header(&mut self, data: &[u8]) -> bool {
        self.last_activity = Instant::now();
        if self.cancel.load(Ordering::Acquire) {
            return false;
        }
        if data.starts_with(b"HTTP/") {
            self.headers.clear();
            self.header_bytes = 0;
            let Some(status) = response_status(data) else {
                return false;
            };
            self.status = status;
        } else {
            self.header_bytes += data.len();
            if self.header_bytes > 64 * 1024 {
                return false;
            }
            if let Some(colon) = data.iter().position(|b| *b == b':') {
                let Ok(name) = HeaderName::from_bytes(&data[..colon]) else {
                    return false;
                };
                let value = data[colon + 1..].trim_ascii();
                let Ok(value) = HeaderValue::from_bytes(value) else {
                    return false;
                };
                self.headers.append(name, value);
            }
        }
        true
    }
    fn write(&mut self, data: &[u8]) -> std::result::Result<usize, WriteError> {
        // Authentication challenges may carry bodies. Only the final response is exposed.
        if self.status == StatusCode::UNAUTHORIZED || self.status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
            self.last_activity = Instant::now();
            return Ok(data.len());
        }
        if self.cancel.load(Ordering::Acquire)
            || !self.send_head()
            || self.chunks.blocking_send(Bytes::copy_from_slice(data)).is_err()
        {
            return Ok(0);
        }
        self.last_activity = Instant::now();
        Ok(data.len())
    }
    fn progress(&mut self, _: f64, _: f64, _: f64, _: f64) -> bool {
        self.read_timed_out = self.read_timeout.is_some_and(|timeout| self.last_activity.elapsed() >= timeout);
        !self.cancel.load(Ordering::Acquire) && !self.chunks.is_closed() && !self.read_timed_out
    }
}

pub(crate) async fn get(
    policy: NetworkPolicy,
    user_agent: String,
    url: Url,
    headers: HeaderMap,
    site: Option<(SiteAuthRule, Option<Arc<AuthSecret>>)>,
    proxy_secret: Option<Arc<AuthSecret>>,
) -> Result<CurlResponse> {
    get_with_idle_timeout(policy, user_agent, url, headers, site, proxy_secret, true).await
}

pub(crate) async fn get_with_idle_timeout(
    policy: NetworkPolicy,
    user_agent: String,
    url: Url,
    headers: HeaderMap,
    site: Option<(SiteAuthRule, Option<Arc<AuthSecret>>)>,
    proxy_secret: Option<Arc<AuthSecret>>,
    idle_timeout: bool,
) -> Result<CurlResponse> {
    let (head_tx, head_rx) = oneshot::channel();
    let (chunks_tx, chunks_rx) = mpsc::channel(2);
    let (done_tx, done_rx) = oneshot::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut guard = CancelOnDrop(Some(cancel.clone()));
    let receiver = Receiver {
        head: Some(head_tx),
        chunks: chunks_tx,
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        header_bytes: 0,
        cancel: cancel.clone(),
        last_activity: Instant::now(),
        read_timeout: idle_timeout.then(|| Duration::from_secs(policy.read_timeout_secs)),
        read_timed_out: false,
        diagnosis: None,
    };
    let target = url.clone();
    tokio::task::spawn_blocking(move || {
        let mut easy = Easy2::new(receiver);
        let result =
            configure(&mut easy, &policy, &user_agent, &target, &headers, site.as_ref(), proxy_secret.as_deref())
                .and_then(|()| {
                    easy.perform().map_err(|error| {
                        let receiver = easy.get_ref();
                        let proxy = receiver.status == StatusCode::PROXY_AUTHENTICATION_REQUIRED;
                        explain(curl_code(&error), proxy, receiver.diagnosis)
                    })
                });
        let receiver = easy.get_mut();
        let result = if receiver.read_timed_out { Err(Error::AuthTransport(28)) } else { result };
        if let Err(error) = result {
            // The head and body paths are exclusive; no server error buffer / URL is disclosed.
            if let Some(head) = receiver.head.take() {
                let _ = head.send(Err(error));
            } else {
                let _ = done_tx.send(Err(error));
            }
        } else {
            receiver.send_head();
            let _ = done_tx.send(Ok(()));
        }
    });
    let (status, headers) = head_rx.await.map_err(|_| Error::Authentication(swoop_i18n::tr!("认证请求工作线程异常退出").into()))??;
    // Do not cancel the live response when transferring ownership from the pre-header guard.
    guard.0 = None;
    Ok(CurlResponse { status, headers, url, chunks: chunks_rx, done: Some(done_rx), cancel })
}

fn configure(
    easy: &mut Easy2<Receiver>,
    policy: &NetworkPolicy,
    agent: &str,
    url: &Url,
    headers: &HeaderMap,
    site: Option<&(SiteAuthRule, Option<Arc<AuthSecret>>)>,
    proxy_secret: Option<&AuthSecret>,
) -> Result<()> {
    easy.url(url.as_str()).map_err(curl_error)?;
    easy.get(true).map_err(curl_error)?;
    easy.follow_location(false).map_err(curl_error)?;
    easy.unrestricted_auth(false).map_err(curl_error)?;
    if let Some((rule, secret)) = site {
        easy.http_auth(&http_auth(rule.scheme)).map_err(curl_error)?;
        if rule.storage == CredentialStorage::CurrentUser {
            easy.username("").map_err(curl_error)?;
            easy.password("").map_err(curl_error)?;
        } else {
            let secret = secret.as_ref().ok_or_else(|| Error::Authentication(swoop_i18n::tr!("等待站点认证密码").into()))?;
            easy.username(&rule.username).map_err(curl_error)?;
            easy.password(secret.expose()).map_err(curl_error)?;
        }
    }
    easy.useragent(agent).map_err(curl_error)?;
    easy.connect_timeout(Duration::from_secs(policy.connect_timeout_secs)).map_err(curl_error)?;
    if let Some(seconds) = policy.request_timeout_secs {
        easy.timeout(Duration::from_secs(seconds)).map_err(curl_error)?;
    }
    easy.progress(true).map_err(curl_error)?;
    // Routes libcurl's trace to `Receiver::debug`, which keeps only a failure classification.
    easy.verbose(true).map_err(curl_error)?;
    easy.ssl_verify_peer(true).map_err(curl_error)?;
    easy.ssl_verify_host(true).map_err(curl_error)?;
    easy.proxy_ssl_verify_peer(true).map_err(curl_error)?;
    easy.proxy_ssl_verify_host(true).map_err(curl_error)?;
    #[cfg(windows)]
    {
        // Schannel otherwise fails the handshake whenever a CRL/OCSP endpoint cannot be reached,
        // which is routine behind corporate proxies and offline CAs. Best effort keeps the
        // revocation check and still rejects a certificate known to be revoked; chain and host
        // verification are untouched.
        let mut tls = curl::easy::SslOpt::new();
        tls.revoke_best_effort(true);
        easy.ssl_options(&tls).map_err(curl_error)?;
        easy.proxy_ssl_options(&tls).map_err(curl_error)?;
    }
    if let Some(proxy) = &policy.proxy {
        easy.proxy(proxy.url.trim()).map_err(curl_error)?;
        easy.noproxy(&proxy.bypass.join(",")).map_err(curl_error)?;
        if let Some(rule) = &policy.proxy_auth {
            proxy_login(easy, rule, proxy_secret)?;
        }
    } else if let Some(system) = policy.use_system_proxy.then(|| super::system_proxy::resolve(url)).flatten() {
        // libcurl itself only knows the proxy environment variables. The address is resolved
        // here so both transports route a destination the same way.
        easy.proxy(&system.address).map_err(curl_error)?;
        easy.noproxy("").map_err(curl_error)?;
        let saved = policy.proxy_auth.as_ref().filter(|rule| system.endpoint.as_deref() == Some(rule.endpoint.as_str()));
        if let Some(rule) = saved {
            proxy_login(easy, rule, proxy_secret)?;
        } else if let Some((username, password)) = &system.embedded {
            easy.proxy_auth(&http_auth(HttpAuthScheme::Basic)).map_err(curl_error)?;
            easy.proxy_username(username).map_err(curl_error)?;
            easy.proxy_password(password).map_err(curl_error)?;
        }
    } else {
        easy.proxy("").map_err(curl_error)?;
    }
    let mut list = List::new();
    for (key, value) in headers {
        let value = value.to_str().map_err(|_| Error::InvalidHeader(key.to_string()))?;
        list.append(&format!("{}: {}", key.as_str(), value)).map_err(curl_error)?;
    }
    easy.http_headers(list).map_err(curl_error)?;
    Ok(())
}
fn proxy_login(easy: &mut Easy2<Receiver>, rule: &super::ProxyAuthRule, secret: Option<&AuthSecret>) -> Result<()> {
    let scheme = match rule.scheme {
        ProxyAuthScheme::Basic | ProxyAuthScheme::Socks5 => HttpAuthScheme::Basic,
        ProxyAuthScheme::Digest => HttpAuthScheme::Digest,
        ProxyAuthScheme::Ntlm => HttpAuthScheme::Ntlm,
        ProxyAuthScheme::Negotiate => HttpAuthScheme::Negotiate,
    };
    easy.proxy_auth(&http_auth(scheme)).map_err(curl_error)?;
    if rule.storage == CredentialStorage::CurrentUser {
        easy.proxy_username("").map_err(curl_error)?;
        easy.proxy_password("").map_err(curl_error)?;
    } else {
        let secret = secret.ok_or_else(|| Error::Authentication(swoop_i18n::tr!("等待代理认证密码").into()))?;
        easy.proxy_username(&rule.username).map_err(curl_error)?;
        easy.proxy_password(secret.expose()).map_err(curl_error)?;
    }
    Ok(())
}
fn http_auth(scheme: HttpAuthScheme) -> Auth {
    let mut auth = Auth::new();
    match scheme {
        HttpAuthScheme::Basic => {
            auth.basic(true);
        }
        HttpAuthScheme::Digest => {
            auth.digest(true);
        }
        HttpAuthScheme::Ntlm => {
            auth.ntlm(true);
        }
        HttpAuthScheme::Negotiate => {
            auth.gssnegotiate(true);
        }
    }
    auth
}
fn curl_code(error: &curl::Error) -> u32 {
    // CURLcode 在 MSVC 上是 i32；对外保持既有的非负错误码类型。
    let code = error.code();
    #[cfg(target_env = "msvc")]
    let code = code as u32;
    code
}
fn curl_error(error: curl::Error) -> Error {
    Error::AuthTransport(curl_code(&error))
}

/// CURLE_AUTH_ERROR
const AUTH_ERROR: u32 = 94;

/// Turns a failed transfer into the most specific error available. `proxy` tells whose
/// challenge was being answered when the handshake stopped.
fn explain(code: u32, proxy: bool, diagnosis: Option<Diagnosis>) -> Error {
    let peer = if proxy { swoop_i18n::text("代理", "the proxy") } else { swoop_i18n::text("站点", "the site") };
    let message = match diagnosis {
        Some(Diagnosis::CertificateRevoked) => trf!("{peer}的 TLS 证书已被吊销，已拒绝连接"),
        Some(Diagnosis::RevocationUnknown) => {
            trf!("无法确认{peer}的 TLS 证书是否已被吊销，已拒绝连接；请检查证书吊销服务（CRL/OCSP）是否可达")
        }
        Some(Diagnosis::Handshake(status)) if code == AUTH_ERROR => handshake_message(peer, status),
        None if code == AUTH_ERROR => handshake_message(peer, None),
        _ => return Error::AuthTransport(code),
    };
    Error::Authentication(message)
}

/// CURLE_AUTH_ERROR only comes from the OS security provider (SSPI, GSS-API), never from the
/// network: the server's challenge or the local logon state was refused before any reply was sent.
fn handshake_message(peer: &str, status: Option<u32>) -> String {
    match status {
        // SEC_E_INVALID_TOKEN
        Some(0x8009_0308) => trf!(
            "系统拒绝了{peer}的认证质询（SSPI 0x80090308）：质询不完整，常见于未提供 NetBIOS 域名和计算机名的第三方 NTLM 实现，当前 Windows 不再接受。请改用 Negotiate、Digest 或 Basic，或让{peer}管理员更新 NTLM 实现"
        ),
        // SEC_E_UNSUPPORTED_FUNCTION
        Some(0x8009_0302) => trf!(
            "系统不支持{peer}要求的认证握手（SSPI 0x80090302）：对方可能只接受 NTLMv1，或系统策略已禁用 NTLM。请改用 Negotiate/Kerberos，或联系管理员"
        ),
        // SEC_E_LOGON_DENIED
        Some(0x8009_030C) => trf!("系统未能用该账号向{peer}登录（SSPI 0x8009030C）：请检查用户名、域和密码"),
        // SEC_E_TARGET_UNKNOWN, SEC_E_NO_CREDENTIALS, SEC_E_NO_AUTHENTICATING_AUTHORITY, SEC_E_WRONG_PRINCIPAL
        Some(code @ (0x8009_0303 | 0x8009_030E | 0x8009_0311 | 0x8009_0322)) => trf!(
            "系统无法为{peer}取得登录凭据（SSPI 0x{code:08X}）：没有可用的 Kerberos 票据或无法联系域控制器。请确认已登录域，或改用账号密码"
        ),
        Some(code) => trf!(
            "系统认证组件拒绝了与{peer}的握手（SSPI 0x{code:08X}）：请检查认证方式和账号格式（域\\用户名）"
        ),
        None => trf!(
            "系统认证组件拒绝了与{peer}的握手（libcurl 错误 {AUTH_ERROR}）：请检查认证方式、账号格式（域\\用户名）和系统登录状态"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_status_accepts_lines_without_a_reason_phrase() {
        assert_eq!(response_status(b"HTTP/2 206\r\n"), Some(StatusCode::PARTIAL_CONTENT));
        assert_eq!(response_status(b"HTTP/3 200\r\n"), Some(StatusCode::OK));
        assert_eq!(response_status(b"HTTP/1.1 401\r\n"), Some(StatusCode::UNAUTHORIZED));
        assert_eq!(response_status(b"HTTP/1.1  407 \xff\r\n"), Some(StatusCode::PROXY_AUTHENTICATION_REQUIRED));
        assert_eq!(response_status(b"HTTP/2\r\n"), None);
        assert_eq!(response_status(b"HTTP/2 20x\r\n"), None);
    }

    #[test]
    fn libcurl_text_is_classified_without_keeping_it() {
        assert_eq!(
            Diagnosis::parse(b"NTLM handshake failure (type-3 message): Status=0x80090308\n"),
            Some(Diagnosis::Handshake(Some(0x8009_0308)))
        );
        assert_eq!(
            Diagnosis::parse(b"InitializeSecurityContext failed: SEC_E_LOGON_DENIED (0x8009030C) - denied"),
            Some(Diagnosis::Handshake(Some(0x8009_030C)))
        );
        assert_eq!(Diagnosis::parse(b"SSPI: could not get auth info"), Some(Diagnosis::Handshake(None)));
        assert_eq!(
            Diagnosis::parse(
                b"schannel: next InitializeSecurityContext failed: CRYPT_E_REVOKED (0x80092010) - The certificate is revoked."
            ),
            Some(Diagnosis::CertificateRevoked)
        );
        assert_eq!(
            Diagnosis::parse(b"schannel: the revocation status is unknown"),
            Some(Diagnosis::RevocationUnknown)
        );
        // TLS handshake failures that are not about revocation keep their plain transport code.
        assert_eq!(Diagnosis::parse(b"schannel: next InitializeSecurityContext failed: SEC_E_ILLEGAL_MESSAGE"), None);
        assert_eq!(Diagnosis::parse(b"Proxy auth using NTLM with user 'TEST\\user'"), None);
    }

    #[test]
    fn handshake_refusals_name_the_peer_and_the_status() {
        let _locale = crate::test_locale(swoop_i18n::Language::English);
        let text = |code, proxy, diagnosis| match explain(code, proxy, diagnosis) {
            Error::Authentication(message) => message,
            other => panic!("expected an authentication error, got {other:?}"),
        };
        let statuses = [0x8009_0308, 0x8009_0302, 0x8009_030C, 0x8009_0303, 0x8009_0001];
        let mut messages: Vec<String> =
            statuses.iter().map(|status| text(94, true, Some(Diagnosis::Handshake(Some(*status))))).collect();
        messages.push(text(94, false, None));
        messages.push(text(60, false, Some(Diagnosis::CertificateRevoked)));
        messages.push(text(60, true, Some(Diagnosis::RevocationUnknown)));
        for message in &messages {
            assert!(message.is_ascii() && message.contains("the "), "{message}");
        }
        assert!(messages[0].contains("the proxy") && messages[0].contains("0x80090308"), "{}", messages[0]);
        assert!(messages[4].contains("0x80090001"), "{}", messages[4]);
        assert!(messages[5].contains("the site") && messages[5].contains("libcurl error 94"), "{}", messages[5]);
        drop(_locale);

        let _locale = crate::test_locale(swoop_i18n::Language::Chinese);
        let Error::Authentication(message) = explain(94, true, Some(Diagnosis::Handshake(Some(0x8009_0308)))) else {
            panic!("expected an authentication error");
        };
        assert!(message.contains("代理") && message.contains("0x80090308") && message.contains("NetBIOS"));
        let Error::Authentication(message) = explain(94, false, None) else {
            panic!("expected an authentication error");
        };
        assert!(message.contains("站点") && message.contains("libcurl 错误 94"));
        let Error::Authentication(message) = explain(60, false, Some(Diagnosis::CertificateRevoked)) else {
            panic!("expected a certificate error");
        };
        assert!(message.contains("吊销"));
        // A handshake note from an earlier round must not relabel an unrelated network failure.
        assert!(matches!(explain(56, true, Some(Diagnosis::Handshake(None))), Error::AuthTransport(56)));
        assert!(matches!(explain(7, false, None), Error::AuthTransport(7)));
    }
}
