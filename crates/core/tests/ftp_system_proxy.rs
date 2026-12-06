//! FTP 跟随系统代理的端到端回归。系统代理取自进程环境变量，因此独占一个测试进程，
//! 只有一个测试函数，不与其他用例并行。
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use swoop_core::{AddOptions, Config, Engine, TaskId, TaskStatus};

struct Server {
    child: Child,
    root: tempfile::TempDir,
    port: u16,
    http_proxy: u16,
    socks_proxy: u16,
}
impl Server {
    fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let python = std::env::var_os("SWOOP_FTP_TEST_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| manifest.join("../../target/ftp-fixture-venv/bin/python"));
        let mut child = Command::new(python)
            .arg(manifest.join("../ftp/tests/server.py"))
            .arg(root.path())
            .arg("plain")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("Install target-local FTP fixture dependencies first");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let ready: serde_json::Value = serde_json::from_str(&line).expect("FTP fixture startup failed");
        let port = |name: &str| ready[name].as_u64().unwrap() as u16;
        Self { child, port: port("port"), http_proxy: port("http_proxy"), socks_proxy: port("socks_proxy"), root }
    }
    fn events(&self, name: &str) -> usize {
        std::fs::read_to_string(self.root.path().join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == format!("\"{name}\""))
            .count()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut input) = self.child.stdin.take() {
            let _ = input.write_all(b"stop\n");
        }
        for _ in 0..100 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn system_proxy(values: &[(&str, Option<&str>)]) {
    for (name, value) in values {
        // SAFETY: 本文件只有一个测试，且修改环境变量时没有任务在运行，不存在并发读写。
        unsafe {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn finished(engine: &Engine, id: TaskId) -> TaskStatus {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        let status = engine.snapshot_one(id).unwrap().status;
        if matches!(status, TaskStatus::Completed | TaskStatus::Failed(_)) {
            return status;
        }
        assert!(Instant::now() < end, "download timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn default_policy_follows_the_system_proxy_or_fails_explicitly() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = Server::start();
    let dir = tempfile::tempdir().unwrap();
    // 默认配置：FTP 代理跟随网络设置，网络设置跟随系统代理。
    let engine = Engine::new(rt.handle().clone(), Config { retries: 0, ..Default::default() });
    let add = |name: &str| AddOptions {
        url: format!("ftp://127.0.0.1:{}/payload.bin", server.port),
        dir: dir.path().into(),
        file_name: Some(name.into()),
        ..Default::default()
    };
    let body = std::fs::read(server.root.path().join("payload.bin")).unwrap();
    // 每个阶段都显式给出 HTTPS_PROXY 与非空的 NO_PROXY：两者优先于本机 Internet 选项，
    // 结果只由这里的变量决定。
    let http = format!("http://127.0.0.1:{}", server.http_proxy);
    system_proxy(&[("HTTPS_PROXY", Some(&http)), ("NO_PROXY", Some("unused.invalid"))]);
    let id = engine.add(add("http.bin")).unwrap();
    assert_eq!(finished(&engine, id), TaskStatus::Completed);
    assert_eq!(std::fs::read(dir.path().join("http.bin")).unwrap(), body);
    // 控制连接与数据连接都走 CONNECT 隧道。
    assert!(server.events("http-tunnel") >= 2);

    let socks = format!("socks5://127.0.0.1:{}", server.socks_proxy);
    system_proxy(&[("HTTPS_PROXY", Some(&socks))]);
    let tunnels = server.events("http-tunnel");
    let id = engine.add(add("socks.bin")).unwrap();
    assert_eq!(finished(&engine, id), TaskStatus::Completed);
    assert_eq!(std::fs::read(dir.path().join("socks.bin")).unwrap(), body);
    assert_eq!(server.events("http-tunnel"), tunnels);
    assert!(server.events("socks-ip") >= 2);

    // 目标在排除列表里：直连。
    system_proxy(&[("NO_PROXY", Some("127.0.0.1"))]);
    let (socks_before, users) = (server.events("socks-ip"), server.events("USER"));
    let id = engine.add(add("direct.bin")).unwrap();
    assert_eq!(finished(&engine, id), TaskStatus::Completed);
    assert_eq!(server.events("socks-ip"), socks_before);
    assert!(server.events("USER") > users);

    // 无法承载 FTP 的系统代理：明确失败，不悄悄直连。
    system_proxy(&[("HTTPS_PROXY", Some("socks4://127.0.0.1:1")), ("NO_PROXY", Some("unused.invalid"))]);
    let users = server.events("USER");
    let id = engine.add(add("unsupported.bin")).unwrap();
    assert!(matches!(finished(&engine, id), TaskStatus::Failed(message) if message.contains("系统代理")));
    assert_eq!(server.events("USER"), users);
}
