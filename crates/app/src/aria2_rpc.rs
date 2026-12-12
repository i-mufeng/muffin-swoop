//! aria2 JSON-RPC 的回环 HTTP 服务。

pub(crate) mod protocol;

#[cfg(test)]
mod transport_tests;

use std::convert::Infallible;
use std::future::poll_fn;
use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_REQUEST_HEADERS, ACCESS_CONTROL_REQUEST_METHOD, ALLOW, CACHE_CONTROL, CONTENT_TYPE, HOST,
    HeaderName, HeaderValue, ORIGIN, VARY,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpSocket};
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_PORT: u16 = 16800;
const MAX_BODY: usize = 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
const READ_TIMEOUT: Duration = Duration::from_secs(10);

struct Endpoint {
    port: u16,
    // stop 同步取出监听 socket，调用返回后旧端口即可重新配置。
    listener: Mutex<Option<TcpListener>>,
    credentials: Mutex<Credentials>,
    cancel: CancellationToken,
}

#[derive(Clone)]
struct Credentials {
    secret: Arc<str>,
    revoked: CancellationToken,
}

impl Credentials {
    fn new(secret: &str) -> Self {
        Self { secret: secret.into(), revoked: CancellationToken::new() }
    }
}

pub struct Server<B> {
    handle: Handle,
    backend: Arc<B>,
    endpoint: Option<Arc<Endpoint>>,
}

impl<B: protocol::Backend + 'static> Server<B> {
    pub fn new(handle: Handle, backend: B) -> Self {
        Self { handle, backend: Arc::new(backend), endpoint: None }
    }

    pub fn configure(&mut self, enabled: bool, port: u16, secret: &str) -> io::Result<()> {
        if !enabled {
            self.stop();
            return Ok(());
        }
        if let Some(endpoint) = self.endpoint.as_ref().filter(|endpoint| endpoint.port == port) {
            let mut credentials = endpoint.credentials.lock().unwrap();
            if credentials.secret.as_ref() != secret {
                credentials.revoked.cancel();
                *credentials = Credentials::new(secret);
            }
            return Ok(());
        }

        self.stop();
        let listener = {
            let _runtime = self.handle.enter();
            let socket = TcpSocket::new_v4()?;
            // Unix 可立即重新监听仍有 TIME_WAIT 连接的端口。Windows 的同名选项允许劫持监听。
            #[cfg(unix)]
            socket.set_reuseaddr(true)?;
            socket.bind((Ipv4Addr::LOCALHOST, port).into())?;
            socket.listen(128)?
        };
        let port = listener.local_addr()?.port();
        let endpoint = Arc::new(Endpoint {
            port,
            listener: Mutex::new(Some(listener)),
            credentials: Mutex::new(Credentials::new(secret)),
            cancel: CancellationToken::new(),
        });
        self.handle.spawn(serve(endpoint.clone(), self.backend.clone()));
        self.endpoint = Some(endpoint);
        Ok(())
    }

    pub fn port(&self) -> Option<u16> {
        self.endpoint.as_ref().map(|endpoint| endpoint.port)
    }
}

impl<B> Server<B> {
    pub fn stop(&mut self) {
        if let Some(endpoint) = self.endpoint.take() {
            endpoint.cancel.cancel();
            endpoint.listener.lock().unwrap().take();
        }
    }
}

impl<B> Drop for Server<B> {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn serve(endpoint: Arc<Endpoint>, backend: Arc<impl protocol::Backend + 'static>) {
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            biased;
            _ = endpoint.cancel.cancelled() => return,
            _ = connections.join_next(), if !connections.is_empty() => continue,
            accepted = poll_fn(|cx| match endpoint.listener.lock().unwrap().as_ref() {
                Some(listener) => listener.poll_accept(cx).map(Some),
                None => Poll::Ready(None),
            }), if connections.len() < MAX_CONNECTIONS => accepted,
        };
        match accepted {
            Some(Ok((stream, _))) => {
                let endpoint = endpoint.clone();
                let backend = backend.clone();
                connections.spawn(async move {
                    let service = service_fn(move |req| handle_request(endpoint.clone(), backend.clone(), req));
                    let _ = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(READ_TIMEOUT)
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
            Some(Err(error)) => {
                tracing::warn!(port = endpoint.port, %error, "aria2 RPC accept failed");
                tokio::select! {
                    _ = endpoint.cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(200)) => (),
                }
            }
            None => return,
        }
    }
}

fn single_header(headers: &HeaderMap, name: HeaderName) -> Result<Option<&HeaderValue>, ()> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let first = values.next();
    if values.next().is_some() { Err(()) } else { Ok(first) }
}

fn loopback_host(authority: &str, port: u16) -> Option<&str> {
    let (name, requested_port) = match authority.split_once(':') {
        Some((name, raw_port)) if raw_port.bytes().all(|ch| ch.is_ascii_digit()) => (name, raw_port.parse().ok()?),
        Some(_) => return None,
        None => (authority, 80),
    };
    (requested_port == port && (name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1")).then_some(name)
}

fn allowed_origin<T>(request: &Request<T>, port: u16) -> Result<Option<&HeaderValue>, ()> {
    if request.uri().authority().is_some() {
        return Err(());
    }
    let headers = request.headers();
    let host = single_header(headers, HOST)?.and_then(|host| host.to_str().ok()).ok_or(())?;
    let host = loopback_host(host, port).ok_or(())?;

    if let Some(origin) = single_header(headers, ORIGIN)? {
        let (scheme, authority) = origin.to_str().map_err(|_| ())?.split_once("://").ok_or(())?;
        let allowed = match scheme {
            "http" => loopback_host(authority, port).is_some_and(|origin| origin.eq_ignore_ascii_case(host)),
            "chrome-extension" | "moz-extension" => {
                !authority.is_empty() && authority.bytes().all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
            }
            _ => false,
        };
        return allowed.then_some(Some(origin)).ok_or(());
    }
    Ok(None)
}

fn preflight(headers: &HeaderMap, origin: Option<&HeaderValue>) -> Response<Full<Bytes>> {
    let method_allowed = single_header(headers, ACCESS_CONTROL_REQUEST_METHOD)
        .is_ok_and(|method| method.is_some_and(|method| method == "POST"));
    let headers_allowed = single_header(headers, ACCESS_CONTROL_REQUEST_HEADERS).is_ok_and(|headers| {
        headers.is_none_or(|headers| {
            headers.to_str().is_ok_and(|headers| {
                headers.split(',').all(|header| {
                    let header = header.trim();
                    header.eq_ignore_ascii_case("accept") || header.eq_ignore_ascii_case("content-type")
                })
            })
        })
    });
    if origin.is_none() || !method_allowed || !headers_allowed {
        return empty(StatusCode::FORBIDDEN);
    }

    let mut response = empty(StatusCode::NO_CONTENT);
    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("POST"));
    headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("accept, content-type"));
    response
}

async fn handle_request(
    endpoint: Arc<Endpoint>,
    backend: Arc<impl protocol::Backend>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let Ok(origin) = allowed_origin(&request, endpoint.port) else {
        return Ok(empty(StatusCode::FORBIDDEN));
    };
    let origin = origin.cloned();
    let mut response = match (request.uri().path(), request.method()) {
        ("/jsonrpc", &Method::POST) if origin.is_some() && !is_json(request.headers()) => {
            empty(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        }
        ("/jsonrpc", &Method::POST) => post(&endpoint, backend.as_ref(), request.into_body()).await,
        ("/jsonrpc", &Method::OPTIONS) => preflight(request.headers(), origin.as_ref()),
        ("/jsonrpc", _) => {
            let mut response = empty(StatusCode::METHOD_NOT_ALLOWED);
            response.headers_mut().insert(ALLOW, HeaderValue::from_static("POST, OPTIONS"));
            response
        }
        _ => empty(StatusCode::NOT_FOUND),
    };
    let headers = response.headers_mut();
    headers.insert(VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = origin {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    Ok(response)
}

fn is_json(headers: &HeaderMap) -> bool {
    single_header(headers, CONTENT_TYPE).is_ok_and(|content_type| {
        content_type.and_then(|value| value.to_str().ok()).is_some_and(|value| {
            let media_type = value.split_once(';').map_or(value, |(media_type, _)| media_type);
            media_type.trim().eq_ignore_ascii_case("application/json")
        })
    })
}

async fn post(endpoint: &Endpoint, backend: &impl protocol::Backend, body: Incoming) -> Response<Full<Bytes>> {
    let body = match tokio::time::timeout(READ_TIMEOUT, Limited::new(body, MAX_BODY).collect()).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(error)) if error.is::<LengthLimitError>() => return empty(StatusCode::PAYLOAD_TOO_LARGE),
        Ok(Err(_)) => return empty(StatusCode::BAD_REQUEST),
        Err(_) => return empty(StatusCode::REQUEST_TIMEOUT),
    };
    let credentials = endpoint.credentials.lock().unwrap().clone();
    let result = tokio::select! {
        biased;
        _ = credentials.revoked.cancelled() => return empty(StatusCode::SERVICE_UNAVAILABLE),
        result = protocol::dispatch(backend, &credentials.secret, &body) => result,
    };
    let Some(result) = result else {
        return empty(StatusCode::NO_CONTENT);
    };
    let mut response = Response::new(Full::new(Bytes::from(result.to_string())));
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn empty(status: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::default());
    *response.status_mut() = status;
    response
}
