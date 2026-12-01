use super::*;
use serde_json::{Value, json};
use swoop_core::TaskId;
use tokio::sync::Notify;

const PORT: u16 = 16800;
const EXTENSION: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

fn request(host: &str) -> Request<()> {
    Request::builder().method(Method::POST).uri("/jsonrpc").header(HOST, host).body(()).unwrap()
}

#[test]
fn checks_host_and_browser_origin_before_dispatch() {
    for host in ["127.0.0.1:16800", "localhost:16800", "LOCALHOST:16800"] {
        assert_eq!(allowed_origin(&request(host), PORT).unwrap(), None);
    }
    for host in ["rebind.example:16800", "127.0.0.1:6800", "localhost", "localhost@127.0.0.1:16800"] {
        assert!(allowed_origin(&request(host), PORT).is_err(), "{host}");
    }

    let mut req = request("127.0.0.1:16800");
    for origin in ["http://127.0.0.1:16800", EXTENSION, "moz-extension://aa084e20-4fdf-4e56-bab5-977888123456"] {
        let value = HeaderValue::from_static(origin);
        req.headers_mut().insert(ORIGIN, value.clone());
        assert_eq!(allowed_origin(&req, PORT).unwrap(), Some(&value));
    }
    for origin in [
        "https://example.com",
        "null",
        "http://localhost:16800",
        "http://127.0.0.1:16801",
        "https://127.0.0.1:16800",
        "chrome-extension://",
        "chrome-extension://abc/path",
    ] {
        req.headers_mut().insert(ORIGIN, HeaderValue::from_static(origin));
        assert!(allowed_origin(&req, PORT).is_err(), "{origin}");
    }

    req.headers_mut().insert(ORIGIN, HeaderValue::from_static(EXTENSION));
    req.headers_mut().append(ORIGIN, HeaderValue::from_static("null"));
    assert!(allowed_origin(&req, PORT).is_err());

    req.headers_mut().remove(ORIGIN);
    req.headers_mut().append(HOST, HeaderValue::from_static("127.0.0.1:16800"));
    assert!(allowed_origin(&req, PORT).is_err());

    let mut req = request("127.0.0.1:16800");
    *req.uri_mut() = "http://rebind.example:16800/jsonrpc".parse().unwrap();
    assert!(allowed_origin(&req, PORT).is_err());

    assert_eq!(loopback_host("localhost", 80), Some("localhost"));
    for host in ["localhost:", "localhost:bogus", "localhost:65536", "host@localhost:80"] {
        assert_eq!(loopback_host(host, 80), None);
    }
}

#[test]
fn preflight_advertises_only_supported_requests() {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("POST"));
    headers.insert(ACCESS_CONTROL_REQUEST_HEADERS, HeaderValue::from_static("accept, Content-Type"));
    let origin = HeaderValue::from_static(EXTENSION);
    let response = preflight(&headers, Some(&origin));
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_METHODS], "POST");
    assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_HEADERS], "accept, content-type");

    headers.insert(ACCESS_CONTROL_REQUEST_HEADERS, HeaderValue::from_static("authorization"));
    assert_eq!(preflight(&headers, Some(&origin)).status(), StatusCode::FORBIDDEN);
    headers.remove(ACCESS_CONTROL_REQUEST_HEADERS);
    headers.insert(ACCESS_CONTROL_REQUEST_METHOD, HeaderValue::from_static("DELETE"));
    assert_eq!(preflight(&headers, Some(&origin)).status(), StatusCode::FORBIDDEN);
    assert_eq!(preflight(&headers, None).status(), StatusCode::FORBIDDEN);
}

#[derive(Default)]
struct TestBackend {
    started: Arc<Notify>,
}

impl protocol::Backend for TestBackend {
    async fn add_uri(&self, _request: protocol::AddUri) -> Result<TaskId, String> {
        self.started.notify_one();
        std::future::pending().await
    }

    fn snapshots(&self) -> Vec<protocol::Download> {
        Vec::new()
    }

    fn control(&self, _id: TaskId, _action: protocol::Action) -> Result<(), String> {
        Err("Unknown download".into())
    }
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap()
}

fn endpoint_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/jsonrpc")
}

async fn version(client: &reqwest::Client, port: u16, secret: &str) -> Value {
    let response = client
        .post(endpoint_url(port))
        .header(ORIGIN, EXTENSION)
        .header(CONTENT_TYPE, "application/json")
        .body(
            json!({"jsonrpc":"2.0","id":7,"method":"aria2.getVersion","params":[format!("token:{secret}")]})
                .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_ORIGIN], EXTENSION);
    serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
}

#[tokio::test]
async fn listener_releases_ports_and_applies_secret_changes() {
    let mut server = Server::new(Handle::current(), TestBackend::default());
    let client = test_client();
    assert_eq!(server.port(), None);
    server.configure(true, 0, "first").unwrap();
    let first_port = server.port().unwrap();
    assert!(version(&client, first_port, "first").await["result"].is_object());

    server.configure(true, first_port, "second").unwrap();
    assert_eq!(server.port(), Some(first_port));
    assert_eq!(version(&client, first_port, "first").await["error"]["code"], 1);
    assert!(version(&client, first_port, "second").await["result"].is_object());

    let occupied = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let second_port = occupied.local_addr().unwrap().port();
    assert_eq!(server.configure(true, second_port, "").unwrap_err().kind(), io::ErrorKind::AddrInUse);
    assert_eq!(server.port(), None);
    assert!(tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, first_port)).await.is_err());

    drop(occupied);
    server.configure(true, second_port, "").unwrap();
    server.configure(false, second_port, "").unwrap();
    assert_eq!(server.port(), None);
    assert!(tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, second_port)).await.is_err());
    server.configure(true, second_port, "").unwrap();
    assert_eq!(server.port(), Some(second_port));
    assert!(version(&client, second_port, "").await["result"].is_object());
}

#[tokio::test]
async fn http_rejects_cross_site_methods_and_oversized_bodies() {
    let mut server = Server::new(Handle::current(), TestBackend::default());
    server.configure(true, 0, "").unwrap();
    let url = endpoint_url(server.port().unwrap());
    let client = test_client();

    let response = client.post(&url).header(ORIGIN, "https://example.com").body("{}").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!response.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));
    let response = client.post(&url).header(ORIGIN, EXTENSION).body("{}").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(client.get(&url).send().await.unwrap().status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        client.post(&url).body(vec![b' '; MAX_BODY + 1]).send().await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn rotating_and_stopping_cancel_requests_waiting_for_the_backend() {
    let backend = TestBackend::default();
    let started = backend.started.clone();
    let mut server = Server::new(Handle::current(), backend);
    server.configure(true, 0, "first").unwrap();
    let port = server.port().unwrap();
    let add = |secret: &str| {
        test_client()
            .post(endpoint_url(port))
            .body(
                json!({"jsonrpc":"2.0","id":1,"method":"aria2.addUri","params":[format!("token:{secret}"),["https://example.test/file"]]}).to_string(),
            )
            .send()
    };
    let request = tokio::spawn(add("first"));
    tokio::time::timeout(Duration::from_secs(2), started.notified()).await.unwrap();
    server.configure(true, port, "second").unwrap();
    assert_eq!(request.await.unwrap().unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);

    let request = tokio::spawn(add("second"));
    tokio::time::timeout(Duration::from_secs(2), started.notified()).await.unwrap();
    server.stop();
    assert!(tokio::time::timeout(Duration::from_secs(2), request).await.unwrap().unwrap().is_err());
}
