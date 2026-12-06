//! MMSH describe/play relay. FFmpeg only receives a loopback capability URL;
//! credentials and shared throughput control stay in the normal media transport.
use crate::{MediaError, MediaSessionAuth, network::NetworkTransport};
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Frame, Incoming},
    header,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use reqwest::header::HeaderMap;
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;
use url::Url;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;
struct Shared {
    transport: NetworkTransport,
    source: Url,
    headers: HeaderMap,
    auth: MediaSessionAuth,
    cancel: CancellationToken,
    host: String,
    path: String,
    failed: AtomicBool,
}
pub(crate) struct MmshGateway {
    shared: Arc<Shared>,
    input: String,
    server: Option<JoinHandle<()>>,
}
impl MmshGateway {
    pub async fn start(
        transport: NetworkTransport,
        mut source: Url,
        headers: HeaderMap,
        auth: MediaSessionAuth,
        cancel: CancellationToken,
    ) -> Result<Self, MediaError> {
        // url::Url cannot switch a non-special scheme to a special scheme in-place.
        if source.scheme() == "mmsh" {
            source = Url::parse(&format!("http:{}", &source.as_str()[5..])).map_err(|_| MediaError::InvalidUrl)?;
        }
        let source = crate::network_url(source.as_str())?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let host = listener.local_addr()?.to_string();
        let path = format!("/{}/stream", uuid::Uuid::new_v4().simple());
        let input = format!("mmsh://{host}{path}");
        let requests = Arc::new(Semaphore::new(transport.max_concurrent_requests));
        let shared =
            Arc::new(Shared { transport, source, headers, auth, cancel, host, path, failed: AtomicBool::new(false) });
        let state = shared.clone();
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = state.cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((socket, peer)) = accepted else { break; };
                        if !peer.ip().is_loopback() { continue; }
                        let Ok(permit) = requests.clone().try_acquire_owned() else { continue; };
                        let shared = state.clone();
                        connections.spawn(async move {
                            let _permit = permit;
                            let service_state = shared.clone();
                            let connection = hyper::server::conn::http1::Builder::new()
                                .timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(10))
                                .keep_alive(false).max_buf_size(16 * 1024)
                                .serve_connection(TokioIo::new(socket), hyper::service::service_fn(move |request| serve(request, service_state.clone())));
                            tokio::select! { _ = shared.cancel.cancelled() => {}, _ = connection => {} }
                        });
                    },
                    _ = connections.join_next(), if !connections.is_empty() => {},
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        Ok(Self { shared, input, server: Some(server) })
    }
    pub fn input_url(&self) -> &str {
        &self.input
    }
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }
    pub async fn shutdown(&mut self) {
        self.shared.cancel.cancel();
        if let Some(server) = self.server.take() {
            let _ = server.await;
        }
    }
}
impl Drop for MmshGateway {
    fn drop(&mut self) {
        self.shared.cancel.cancel();
    }
}
fn empty(status: StatusCode) -> Response<Body> {
    let mut response =
        Response::new(Full::new(Bytes::new()).map_err(|never: Infallible| match never {}).boxed_unsync());
    *response.status_mut() = status;
    response
}
async fn serve(request: Request<Incoming>, shared: Arc<Shared>) -> Result<Response<Body>, Infallible> {
    if request.method() != Method::GET
        || request.uri().path() != shared.path
        || request.uri().query().is_some()
        || request.headers().get(header::HOST).and_then(|v| v.to_str().ok()) != Some(shared.host.as_str())
        || request.headers().contains_key(header::ORIGIN)
    {
        return Ok(empty(StatusCode::NOT_FOUND));
    }
    let mut headers = shared.headers.clone();
    // The upstream address is fixed, and only FFmpeg's public MMSH negotiation
    // fields are forwarded. Authorization/Cookie/Host never come from loopback.
    for key in [header::USER_AGENT, header::ACCEPT, header::PRAGMA, header::RANGE] {
        if request.headers().contains_key(&key) {
            headers.remove(&key);
            for value in request.headers().get_all(&key) {
                headers.append(key.clone(), value.clone());
            }
        }
    }
    let upstream = match shared.transport.get_mmsh(shared.source.clone(), &headers, &shared.auth, &shared.cancel).await
    {
        Ok(response) if response.status().is_success() => response,
        _ => {
            if !shared.cancel.is_cancelled() {
                shared.failed.store(true, Ordering::Release);
            }
            return Ok(empty(StatusCode::BAD_GATEWAY));
        }
    };
    let status = upstream.status();
    let upstream_headers = upstream.headers().clone();
    let stream_state = shared.clone();
    let stream = upstream.bytes_stream().map(move |chunk| match chunk {
        Ok(bytes) => Ok(Frame::data(bytes)),
        Err(_) => {
            if !stream_state.cancel.is_cancelled() {
                stream_state.failed.store(true, Ordering::Release);
            }
            Err(std::io::Error::other("MMSH upstream failed"))
        }
    });
    let mut response = Response::new(StreamBody::new(stream).boxed_unsync());
    *response.status_mut() = status;
    for key in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_RANGE, header::PRAGMA] {
        for value in upstream_headers.get_all(&key) {
            response.headers_mut().append(key.clone(), value.clone());
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves `body` to every request and records the request heads.
    async fn origin(body: Vec<u8>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (seen, body) = (seen.clone(), body.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut byte = [0];
                    while !request.ends_with(b"\r\n\r\n") {
                        if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        request.push(byte[0]);
                    }
                    let request = String::from_utf8(request).unwrap();
                    let missing = request.starts_with("GET /missing ");
                    seen.lock().unwrap().push(request);
                    let status = if missing { "404 Not Found" } else { "200 OK" };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/x-mms-framed\r\nPragma: features=\"broadcast\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (address, requests)
    }
    async fn relay(address: &str, path: &str, limit_bps: u64, headers: HeaderMap) -> MmshGateway {
        let transport =
            NetworkTransport::new(&Default::default(), Duration::from_secs(5)).unwrap().for_task(limit_bps);
        let source = Url::parse(&format!("mmsh://{address}{path}")).unwrap();
        MmshGateway::start(transport, source, headers, Default::default(), CancellationToken::new()).await.unwrap()
    }
    fn local(gateway: &MmshGateway) -> String {
        gateway.input_url().replacen("mmsh://", "http://", 1)
    }

    #[tokio::test]
    async fn relays_player_negotiation_and_source_headers_through_the_limited_transport() {
        let body: Vec<u8> = (0..96 * 1024).map(|index| (index % 251) as u8).collect();
        let (address, requests) = origin(body.clone()).await;
        let mut headers = HeaderMap::new();
        headers.insert(header::REFERER, "https://example.org/".parse().unwrap());
        headers.insert(header::USER_AGENT, "Browser/1.0".parse().unwrap());
        // 96 KiB at 64 KiB/s: the body cannot arrive in much less than a second.
        let mut gateway = relay(&address, "/stream?id=7", 64 * 1024, headers).await;
        assert!(gateway.input_url().starts_with("mmsh://127.0.0.1:"));
        assert!(!gateway.input_url().contains(&address) && !gateway.input_url().contains("id=7"));
        let started = std::time::Instant::now();
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(local(&gateway))
            .header(header::USER_AGENT, "NSPlayer/4.1.0.3856")
            .header(header::PRAGMA, "no-cache,rate=1.000000,stream-time=0")
            .header(header::PRAGMA, "xPlayStrm=1")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::PRAGMA], "features=\"broadcast\"");
        assert_eq!(response.bytes().await.unwrap(), body);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(900), "speed limit ignored: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        let seen = requests.lock().unwrap()[0].to_ascii_lowercase();
        assert!(seen.starts_with("get /stream?id=7 "));
        // The player's protocol fields win; other source headers are kept.
        assert!(seen.contains("user-agent: nsplayer/4.1.0.3856\r\n") && !seen.contains("browser/1.0"));
        assert!(seen.contains("pragma: no-cache,rate=1.000000,stream-time=0\r\n"));
        assert!(seen.contains("pragma: xplaystrm=1\r\n"));
        assert!(seen.contains("referer: https://example.org/\r\n"));
        assert!(!gateway.failed());
        gateway.shutdown().await;
    }

    /// A forward proxy that demands Basic credentials and answers every
    /// authorised request itself, so the origin host never has to resolve.
    async fn authenticating_proxy(body: Vec<u8>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (seen, body) = (seen.clone(), body.clone());
                tokio::spawn(async move {
                    loop {
                        let mut request = Vec::new();
                        let mut byte = [0];
                        while !request.ends_with(b"\r\n\r\n") {
                            if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                                return;
                            }
                            request.push(byte[0]);
                        }
                        let request = String::from_utf8(request).unwrap();
                        // user:Password
                        let authorised =
                            request.to_ascii_lowercase().contains("proxy-authorization: basic dxnlcjpqyxnzd29yza==\r\n");
                        seen.lock().unwrap().push(request);
                        if !authorised {
                            let _ = socket.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"relay\"\r\nContent-Length: 0\r\n\r\n").await;
                            continue;
                        }
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/x-mms-framed\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                        return;
                    }
                });
            }
        });
        (address, requests)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_reaches_the_origin_through_the_configured_proxy_with_its_credentials() {
        use swoop_core::{AuthSecret, CredentialStorage, ProxyAuthRule, ProxyAuthScheme};
        let body: Vec<u8> = (0..4096).map(|index| (index % 251) as u8).collect();
        let (proxy, requests) = authenticating_proxy(body.clone()).await;
        let endpoint = format!("http://{proxy}");
        let rule =
            ProxyAuthRule::new(&endpoint, ProxyAuthScheme::Basic, "user".into(), CredentialStorage::Session).unwrap();
        let config = crate::MediaNetworkConfig {
            proxy: Some(crate::MediaProxyConfig { url: endpoint, bypass: vec![] }),
            proxy_auth: Some(rule.clone()),
            request_retries: 0,
            ..Default::default()
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let source = Url::parse("mmsh://media.invalid/live?id=7").unwrap();
        for (password, accepted) in [("Password", true), ("wrong", false)] {
            let credentials =
                crate::MediaProxyCredentials::session(rule.clone(), AuthSecret::new(password.into()).unwrap()).unwrap();
            let transport =
                NetworkTransport::new_with_proxy(&config, Duration::from_secs(5), Some(credentials)).unwrap();
            let mut gateway = MmshGateway::start(
                transport,
                source.clone(),
                HeaderMap::new(),
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let response = client
                .get(local(&gateway))
                .header(header::USER_AGENT, "NSPlayer/4.1.0.3856")
                .header(header::PRAGMA, "xPlayStrm=1")
                .send()
                .await
                .unwrap();
            if accepted {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.bytes().await.unwrap(), body);
                assert!(!gateway.failed());
            } else {
                assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
                assert!(gateway.failed(), "a rejected proxy login must fail the recording");
            }
            gateway.shutdown().await;
        }
        let seen = requests.lock().unwrap();
        let relayed = seen.iter().find(|request| request.to_ascii_lowercase().contains("dxnlcjpqyxnzd29yza==")).unwrap();
        // The proxy receives the absolute origin address and the player's fields.
        assert!(relayed.starts_with("GET http://media.invalid/live?id=7 "), "{relayed}");
        assert!(relayed.to_ascii_lowercase().contains("pragma: xplaystrm=1\r\n"), "{relayed}");
        // FFmpeg's loopback request never carried proxy credentials itself.
        assert!(seen.iter().all(|request| request.starts_with("GET http://media.invalid/")));
    }

    #[tokio::test]
    async fn only_the_capability_path_is_served_and_upstream_errors_mark_the_relay_failed() {
        let (address, requests) = origin(vec![1, 2, 3]).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut gateway = relay(&address, "/stream", 0, HeaderMap::new()).await;
        let url = local(&gateway);
        for request in [
            client.get(format!("{url}?extra=1")),
            client.get(url.replace("/stream", "/other")),
            client.get(&url).header(header::ORIGIN, "https://evil.example"),
            client.get(&url).header(header::HOST, "evil.example"),
            client.post(&url),
        ] {
            assert_eq!(request.send().await.unwrap().status(), StatusCode::NOT_FOUND);
        }
        assert!(requests.lock().unwrap().is_empty() && !gateway.failed());
        assert_eq!(client.get(&url).send().await.unwrap().bytes().await.unwrap(), vec![1, 2, 3]);
        gateway.shutdown().await;
        let mut gateway = relay(&address, "/missing", 0, HeaderMap::new()).await;
        assert_eq!(client.get(local(&gateway)).send().await.unwrap().status(), StatusCode::BAD_GATEWAY);
        assert!(gateway.failed());
        gateway.shutdown().await;
    }
}
