//! Runs the real `swoop-cli` executable as a child process against a control service hosted
//! by this test process: the instance lock, the locator and the loopback HTTP channel are
//! the production ones, and stdout is a pipe, as it is for any script.
#[path = "../src/checksum.rs"]
mod checksum;
#[allow(dead_code)] // Only the server half and a few commands are exercised here.
#[path = "../src/instance.rs"]
mod instance;

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use instance::{Command, ControlServer, InstanceGuard};
use serde_json::Value;
use swoop_core::{Engine, TaskId, TaskStatus};

const BODY: &[u8] = b"swoop cli fixture";

/// A running "desktop": engine, instance lock and control service, minus the window.
struct Desktop {
    // Dropped in this order: the service and its runtime first, the lock next, and the
    // directory last, once nothing holds a file in it.
    server: ControlServer,
    engine: Arc<Engine>,
    desktop_commands: Arc<Mutex<Vec<Command>>>,
    runtime: tokio::runtime::Runtime,
    guard: InstanceGuard,
    data: tempfile::TempDir,
}

impl Desktop {
    fn start() -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let data = tempfile::tempdir().unwrap();
        let guard = InstanceGuard::acquire(data.path()).unwrap().unwrap();
        let engine = Arc::new(Engine::new(runtime.handle().clone(), swoop_core::Config::default()));
        let desktop_commands = Arc::new(Mutex::new(Vec::new()));
        let received = desktop_commands.clone();
        let downloads = data.path().join("downloads");
        let server = ControlServer::start(
            &guard,
            engine.clone(),
            runtime.handle(),
            Arc::new(|| true),
            Arc::new(move |_, _| (downloads.clone(), None)),
            Arc::new(move |request| {
                request.respond(|command| {
                    let quit = command == Command::Quit;
                    received.lock().unwrap().push(command);
                    if quit { Ok(serde_json::json!({"accepted":true})) } else { Err("not a desktop".into()) }
                });
                true
            }),
        )
        .unwrap();
        Self { server, engine, desktop_commands, runtime, guard, data }
    }

    /// The instance exits; its data directory stays.
    fn stop(self) -> tempfile::TempDir {
        let Self { server, engine, runtime, guard, data, .. } = self;
        drop((server, engine, runtime, guard));
        data
    }

    fn cli(&self, arguments: &[&str]) -> Output {
        cli(self.data.path(), &[], arguments)
    }

    /// Serves `BODY` for every request and records the request headers it was sent.
    fn file_server(&self) -> (String, Arc<Mutex<Vec<hyper::HeaderMap>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let address = self.runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let recorded = recorded.clone();
                    tokio::spawn(async move {
                        let service =
                            hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                                recorded.lock().unwrap().push(request.headers().clone());
                                async {
                                    Ok::<_, Infallible>(
                                        hyper::Response::builder()
                                            .header("Content-Length", BODY.len())
                                            .body(Full::new(Bytes::from_static(BODY)))
                                            .unwrap(),
                                    )
                                }
                            });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
            address
        });
        (format!("http://{address}"), seen)
    }

    fn wait_completed(&self, id: u64) -> swoop_core::TaskSnapshot {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let task = self.engine.snapshot_one(TaskId(id)).unwrap();
            if task.status == TaskStatus::Completed {
                return task;
            }
            assert!(Instant::now() < deadline, "{:?}", task.status);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn cli(data: &Path, environment: &[(&str, &str)], arguments: &[&str]) -> Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_swoop-cli"));
    command.env_remove("SWOOP_LANG").env_remove("SWOOP_DATA_DIR").envs(environment.iter().copied());
    command.arg("--data-dir").arg(data).args(arguments);
    command.output().unwrap()
}

/// Every control answer is exactly one JSON line. On Windows a pipe has no encoding its
/// reader can rely on, so the bytes must be ASCII; the parsed document is the same everywhere.
fn json(output: &Output) -> Value {
    assert!(output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
    #[cfg(windows)]
    assert!(output.stdout.is_ascii(), "{}", String::from_utf8_lossy(&output.stdout));
    let text = std::str::from_utf8(&output.stdout).unwrap();
    assert_eq!(text.matches('\n').count(), 1, "{text}");
    serde_json::from_str(text).unwrap()
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap()
}

fn path_text(path: PathBuf) -> String {
    path.into_os_string().into_string().unwrap()
}

#[test]
fn help_version_and_usage_errors_follow_the_requested_language() {
    let data = tempfile::tempdir().unwrap();
    let english = cli(data.path(), &[], &["--lang", "en-US", "--help"]);
    assert_eq!(code(&english), 0);
    let text = String::from_utf8(english.stdout).unwrap();
    assert!(text.is_ascii(), "{text}");
    for expected in
        ["Usage:", "Global options:", "Pause a task", "add URL [--dir PATH]", "--header 'Name: Value'", "exit"]
    {
        assert!(text.contains(expected), "{expected}: {text}");
    }

    // Keys and command syntax stay the same; only the description text changes.
    let chinese = json(&cli(data.path(), &[], &["--lang", "zh-CN", "--json", "--help"]));
    assert_eq!(chinese["ok"], true);
    let help = chinese["data"]["help"].as_str().unwrap();
    for expected in ["用法：", "全局选项：", "暂停任务", "add URL [--dir PATH]", "--header 'Name: Value'"] {
        assert!(help.contains(expected), "{expected}: {help}");
    }
    let from_environment = json(&cli(data.path(), &[("SWOOP_LANG", "en-US")], &["--json", "--help"]));
    assert!(from_environment["data"]["help"].as_str().unwrap().contains("Usage:"));
    // The option wins over the environment.
    let overridden = json(&cli(data.path(), &[("SWOOP_LANG", "en-US")], &["--lang", "zh", "--json", "--help"]));
    assert!(overridden["data"]["help"].as_str().unwrap().contains("用法："));

    let version = json(&cli(data.path(), &[], &["--json", "--version"]));
    assert_eq!(version, serde_json::json!({"ok":true,"data":{"version":env!("CARGO_PKG_VERSION")}}));
    let plain = cli(data.path(), &[], &["--version"]);
    assert_eq!(String::from_utf8(plain.stdout).unwrap().trim_end(), concat!("swoop ", env!("CARGO_PKG_VERSION")));

    for (language, message) in [("en-US", "ID must be a positive integer"), ("zh-CN", "ID 必须是正整数")] {
        let output = cli(data.path(), &[], &["--lang", language, "pause", "0"]);
        assert_eq!(code(&output), 2);
        assert_eq!(json(&output), serde_json::json!({"ok":false,"error":{"code":"usage","message":message}}));
    }
    let invalid = cli(data.path(), &[], &["--lang", "fr-FR", "status"]);
    assert_eq!((code(&invalid), json(&invalid)["error"]["code"].as_str()), (2, Some("usage")));
    let misplaced = cli(data.path(), &[], &["--lang", "en-US", "status", "--json"]);
    assert_eq!(code(&misplaced), 2);
    assert!(json(&misplaced)["error"]["message"].as_str().unwrap().contains("--json"));
}

#[test]
fn without_an_instance_commands_fail_and_leave_the_data_directory_untouched() {
    let data = tempfile::tempdir().unwrap();
    for arguments in [&["status"][..], &["exit"], &["add", "https://example.invalid/a.zip"]] {
        let output = cli(data.path(), &[], arguments);
        assert_eq!(code(&output), 3, "{arguments:?}");
        assert_eq!(json(&output)["error"]["code"], "unavailable");
    }
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}

#[test]
fn control_commands_report_exit_codes_across_processes_until_the_instance_is_gone() {
    let desktop = Desktop::start();
    let status = desktop.cli(&["status"]);
    assert_eq!(code(&status), 0);
    let status = json(&status);
    assert_eq!(status["data"]["tasks"], serde_json::json!([]));
    assert_eq!(status["data"]["version"], env!("CARGO_PKG_VERSION"));

    let rejected = desktop.cli(&["pause", "999"]);
    assert_eq!((code(&rejected), json(&rejected)["error"]["code"].as_str()), (4, Some("command_failed")));
    let usage = desktop.cli(&["status", "unexpected"]);
    assert_eq!((code(&usage), json(&usage)["error"]["code"].as_str()), (2, Some("usage")));
    assert_eq!(code(&desktop.cli(&["show"])), 0);
    assert!(desktop.desktop_commands.lock().unwrap().is_empty());

    let data = desktop.stop();
    let gone = cli(data.path(), &[], &["status"]);
    assert_eq!((code(&gone), json(&gone)["error"]["code"].as_str()), (3, Some("unavailable")));
}

#[test]
fn exit_and_quit_reach_the_desktop_as_one_quit_request_each() {
    let desktop = Desktop::start();
    for name in ["exit", "quit"] {
        let output = desktop.cli(&[name]);
        assert_eq!(code(&output), 0);
        assert_eq!(json(&output), serde_json::json!({"ok":true,"data":{"accepted":true}}));
    }
    assert_eq!(*desktop.desktop_commands.lock().unwrap(), [Command::Quit, Command::Quit]);
}

#[test]
fn add_sends_request_headers_with_the_download_and_never_prints_them() {
    let desktop = Desktop::start();
    let (base, seen) = desktop.file_server();
    let downloads = desktop.data.path().join("下载 目录");
    let header_file = desktop.data.path().join("headers.txt");
    std::fs::write(&header_file, "X-From-File: secret-from-file\r\nAccept-Language: zh-CN\r\n").unwrap();
    let url = format!("{base}/archive.bin?token=secret-in-url");
    let referer = format!("{base}/page");
    let added = desktop.cli(&[
        "add",
        &url,
        "--dir",
        &path_text(downloads.clone()),
        "--name",
        "文件 名.bin",
        "--cookie",
        "session=secret-cookie; theme=dark",
        "--referer",
        &referer,
        "--user-agent",
        "SwoopCliTest/1.0",
        "--header",
        "X-Token: secret-token",
        "--header-file",
        &path_text(header_file),
    ]);
    assert_eq!(code(&added), 0, "{}", String::from_utf8_lossy(&added.stdout));
    let id = json(&added)["data"]["id"].as_u64().unwrap();
    let task = desktop.wait_completed(id);
    assert_eq!(std::fs::read(&task.path).unwrap(), BODY);
    assert_eq!(task.path, downloads.join("文件 名.bin"));

    let requests = seen.lock().unwrap().clone();
    assert!(!requests.is_empty());
    for request in &requests {
        for (name, value) in [
            ("cookie", "session=secret-cookie; theme=dark"),
            ("referer", referer.as_str()),
            ("user-agent", "SwoopCliTest/1.0"),
            ("x-token", "secret-token"),
            ("x-from-file", "secret-from-file"),
            ("accept-language", "zh-CN"),
        ] {
            assert_eq!(request.get(name).and_then(|value| value.to_str().ok()), Some(value), "{name}");
        }
    }

    // Non-ASCII names survive the pipe; neither answer repeats the URL or any header value.
    let status = desktop.cli(&["status"]);
    let listed = json(&status);
    assert_eq!(listed["data"]["tasks"][0]["name"], "文件 名.bin");
    assert_eq!(listed["data"]["tasks"][0]["status"], "completed");
    for output in [&added, &status] {
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!text.contains("secret") && !text.contains("SwoopCliTest"), "{text}");
    }

    // Rejected before anything is sent: usage errors name the header, not its value.
    let before = seen.lock().unwrap().len();
    for arguments in [
        &["--header", "secret-without-a-name"][..],
        &["--header", "Range: bytes=0-1"],
        &["--cookie", "a=1", "--cookie", "secret-second"],
    ] {
        let mut all = vec!["add", url.as_str()];
        all.extend_from_slice(arguments);
        let output = desktop.cli(&all);
        assert_eq!(code(&output), 2, "{arguments:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("secret"), "{arguments:?}");
    }
    assert_eq!(seen.lock().unwrap().len(), before);
    assert_eq!(desktop.engine.snapshot().len(), 1);
}
