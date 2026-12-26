//! The system proxy is read from process-wide environment variables here, so this binary
//! holds exactly one test.
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use swoop_core::{
    AddOptions, AuthSecret, Config, CredentialStorage, Engine, Error, HttpAuthScheme, NetworkPolicy, ProxyAuthRule,
    ProxyAuthScheme, SiteAuthRule, TaskId, TaskStatus,
};

struct Server {
    child: Child,
    ports: BTreeMap<String, u16>,
}
impl Server {
    fn start() -> Self {
        let mut child = Command::new(std::env::var("SWOOP_FTP_TEST_PYTHON").unwrap_or_else(|_| "python3".into()))
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/proxy_auth_server.py"))
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        Self { child, ports: serde_json::from_str(&line).expect("proxy fixture failed to start") }
    }
    fn endpoint(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}", self.ports[name])
    }
    async fn history(&self) -> Vec<serde_json::Value> {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let text = client.get(format!("{}/history", self.endpoint("origin"))).send().await.unwrap().text().await;
        serde_json::from_str(&text.unwrap()).unwrap()
    }
    async fn through_proxy(&self) -> Vec<serde_json::Value> {
        self.history().await.into_iter().filter(|entry| entry["kind"] == "proxy").collect()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn system_proxy(proxy: &str, excluded: &str) {
    // SAFETY: this is the only test in the process and it changes the variables only between
    // requests, so nothing reads the environment concurrently.
    // All three are set so nothing falls through to the machine's own proxy settings.
    unsafe {
        std::env::set_var("HTTP_PROXY", proxy);
        std::env::set_var("HTTPS_PROXY", proxy);
        std::env::set_var("NO_PROXY", excluded);
    }
}
fn secret(password: &str) -> Option<AuthSecret> {
    Some(AuthSecret::new(password.into()).unwrap())
}
fn following_system(proxy_auth: Option<ProxyAuthRule>) -> NetworkPolicy {
    let policy = NetworkPolicy { proxy_auth, retries: 0, ..Default::default() };
    assert!(policy.use_system_proxy && policy.proxy.is_none());
    policy
}
fn saved_for(endpoint: &str) -> Option<ProxyAuthRule> {
    Some(ProxyAuthRule::new(endpoint, ProxyAuthScheme::Basic, "user".into(), CredentialStorage::Session).unwrap())
}

async fn terminal(engine: &Engine, id: TaskId) -> TaskStatus {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = engine.snapshot_one(id).unwrap().status;
            if matches!(status, TaskStatus::Completed | TaskStatus::Failed(_)) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("download timed out")
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_follow_system_proxy_changes_and_keep_saved_credentials_scoped_to_it() {
    let server = Server::start();
    let proxy = server.endpoint("basic");
    let data = format!("{}/data", server.endpoint("origin"));
    system_proxy(&server.endpoint("digest"), "unrelated.invalid");
    let engine = Engine::new(tokio::runtime::Handle::current(), Config { retries: 0, ..Default::default() });

    // Switch proxies after construction without changing any engine settings. Both a standalone
    // probe and a new download must visit the new endpoint and must not bypass a 407.
    system_proxy(&proxy, "unrelated.invalid");
    assert!(matches!(engine.probe_url(&data, &[]).await, Err(Error::Http(407))));
    let dir = tempfile::tempdir().unwrap();
    let id = engine.add(AddOptions { url: data.clone(), dir: dir.path().into(), ..Default::default() }).unwrap();
    assert_eq!(terminal(&engine, id).await, TaskStatus::Failed(Error::Http(407).to_string()));
    let attempts = server.through_proxy().await;
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().all(|entry| entry["method"] == "basic" && entry["auth_scheme"] == ""));

    // A resumed task also picks up the new exclusion list.
    system_proxy(&proxy, "127.0.0.1");
    engine.resume(id).unwrap();
    assert_eq!(terminal(&engine, id).await, TaskStatus::Completed);
    assert_eq!(server.through_proxy().await.len(), attempts.len());

    // Credentials saved for the proxy the system assigns are used on the libcurl transport.
    system_proxy(&proxy, "unrelated.invalid");
    assert_eq!(swoop_core::system_proxy_endpoints(), [format!("{proxy}/")]);
    engine.save_network_policy(following_system(saved_for(&proxy)), secret("Password")).unwrap();
    engine.probe_url(&data, &[]).await.unwrap();
    let relayed = server.through_proxy().await;
    assert!(relayed.iter().any(|entry| entry["method"] == "basic" && entry["auth_scheme"] == "Basic"));

    // Credentials saved for a different endpoint are never offered to it.
    engine.save_network_policy(following_system(saved_for(&server.endpoint("digest"))), secret("Password")).unwrap();
    let result = engine.probe_url(&data, &[]).await;
    assert!(matches!(result, Err(Error::Http(407))), "{result:?}");
    assert!(server.through_proxy().await[relayed.len()..].iter().all(|entry| entry["auth_scheme"] == ""));

    // An excluded destination goes direct and does not need the absent session password.
    system_proxy(&proxy, "127.0.0.1");
    assert!(swoop_core::system_proxy_endpoints().contains(&format!("{proxy}/")));
    engine.set_network_policy(following_system(saved_for(&proxy))).unwrap();
    let relayed = server.through_proxy().await.len();
    engine.probe_url(&data, &[]).await.unwrap();
    assert_eq!(server.through_proxy().await.len(), relayed);

    // Site authentication alone follows the system proxy too, with the credentials the
    // environment variable embeds; neither secret reaches the other party.
    system_proxy(&proxy.replace("http://", "http://user:Password@"), "unrelated.invalid");
    assert_eq!(swoop_core::system_proxy_endpoints(), [format!("{proxy}/")]);
    engine.set_network_policy(following_system(None)).unwrap();
    let mut site =
        SiteAuthRule::new(&server.endpoint("origin"), HttpAuthScheme::Basic, "user".into(), CredentialStorage::Session)
            .unwrap();
    site.allow_insecure_http = true;
    engine.set_site_auth(site, secret("Password")).unwrap();
    engine.probe_url(&format!("{}/basic", server.endpoint("origin")), &[]).await.unwrap();
    let history = server.history().await;
    assert!(history[..].iter().any(|entry| {
        entry["kind"] == "proxy"
            && entry["path"].as_str().unwrap().ends_with("/basic")
            && entry["auth_scheme"] == "Basic"
    }));
    assert!(history.iter().any(|entry| {
        entry["kind"] == "origin" && entry["path"] == "/basic" && entry["auth"].as_str().unwrap().starts_with("Basic ")
    }));
    assert!(history.iter().filter(|entry| entry["kind"] == "origin").all(|entry| entry["proxy_auth"] == ""));
}
