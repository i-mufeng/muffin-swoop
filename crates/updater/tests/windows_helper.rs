//! Windows 更新助手端到端：真实实例锁、就绪记录、替换与重启。
//! 被重启的“新版 swoop.exe”就是本测试程序的副本：它在带标记的数据目录里启动时，
//! 只由 `restarted_copy_reports_itself` 写入 restarted.txt，其余测试立即返回。
#![cfg(windows)]
use ed25519_dalek::{Signer, SigningKey};
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use swoop_updater::{Artifact, Candidate, Channel, Release, SignedFeed};

const MARKER: &str = "expect-restart";

fn relaunched() -> bool {
    std::env::var_os("SWOOP_DATA_DIR").is_some_and(|data| Path::new(&data).join(MARKER).is_file())
}

/// 只在助手重启的副本里做事。
#[test]
fn restarted_copy_reports_itself() {
    if relaunched() {
        let data = PathBuf::from(std::env::var_os("SWOOP_DATA_DIR").unwrap());
        let exe = std::env::current_exe().unwrap();
        std::fs::write(data.join("restarted.txt"), exe.to_string_lossy().as_bytes()).unwrap();
    }
}

fn feed_version() -> String {
    let mut version = semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    version.patch += 1;
    version.to_string()
}
fn candidate(bytes: &[u8]) -> Candidate {
    let key = SigningKey::from_bytes(&[29; 32]); // Public deterministic test fixture only.
    let release = Release {
        version: feed_version(),
        channel: Channel::Stable,
        notes: String::new(),
        platforms: BTreeMap::from([(
            swoop_updater::platform(),
            Artifact {
                url: "https://updates.test/download.zip".into(),
                size: bytes.len() as u64,
                sha256: swoop_updater::hex(&Sha256::digest(bytes)),
            },
        )]),
    };
    let payload = serde_json::to_string(&release).unwrap();
    let feed = SignedFeed { signature: swoop_updater::hex(&key.sign(payload.as_bytes()).to_bytes()), payload };
    let public = swoop_updater::hex(&key.verifying_key().to_bytes());
    swoop_updater::verify(&feed, &public, env!("CARGO_PKG_VERSION"), &Channel::Stable, &swoop_updater::platform())
        .unwrap()
        .unwrap()
}
fn package(executable: &[u8]) -> Vec<u8> {
    let build = format!(
        "name=Swoop\napplication_id=com.muffin.swoop\nversion={}\ntarget={}-pc-windows-msvc\nbinary_sha256={}\ncli_sha256={}\n",
        feed_version(),
        std::env::consts::ARCH,
        swoop_updater::hex(&Sha256::digest(executable)),
        swoop_updater::hex(&Sha256::digest(b"new cli"))
    );
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, body) in [
        ("Swoop-test/swoop.exe", executable),
        ("Swoop-test/swoop-cli.exe", b"new cli".as_slice()),
        ("Swoop-test/build-info.txt", build.as_bytes()),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

struct Fixture {
    _directory: tempfile::TempDir,
    executable: PathBuf,
    data: PathBuf,
    plan: PathBuf,
    token: String,
}
/// 安装三件套、数据目录（含实例锁与重启标记）和已准备好的更新计划。
fn fixture(new_executable: &[u8]) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let installed = directory.path().join("installed");
    std::fs::create_dir(&installed).unwrap();
    let executable = installed.join("swoop.exe");
    std::fs::write(&executable, b"old executable").unwrap();
    std::fs::write(installed.join("swoop-cli.exe"), b"old cli").unwrap();
    std::fs::write(installed.join("build-info.txt"), b"old build").unwrap();
    let data = directory.path().join("data");
    std::fs::create_dir_all(data.join(".swoop-control")).unwrap();
    std::fs::write(data.join(".swoop-control/instance.lock"), b"").unwrap();
    std::fs::write(data.join(MARKER), b"").unwrap();
    std::fs::create_dir(data.join("updates")).unwrap();
    let bytes = package(new_executable);
    let archive = data.join("updates").join(format!("swoop-update-{}.zip", uuid::Uuid::new_v4()));
    std::fs::write(&archive, &bytes).unwrap();
    let (plan, _, token) = swoop_updater::prepare(&candidate(&bytes), &archive, &executable, &data).unwrap();
    let executable = serde_json::from_slice::<swoop_updater::InstallPlan>(&std::fs::read(&plan).unwrap())
        .unwrap()
        .executable;
    Fixture { _directory: directory, executable, data, plan, token }
}
/// 模拟仍在运行的应用：独立句柄持有实例锁。
fn hold_instance_lock(data: &Path) -> std::fs::File {
    let lock = std::fs::OpenOptions::new().read(true).write(true).open(data.join(".swoop-control/instance.lock")).unwrap();
    lock.try_lock_exclusive().unwrap();
    lock
}
fn wait_for(path: &Path, limit: Duration) -> Vec<u8> {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(bytes) = std::fs::read(path)
            && !bytes.is_empty()
        {
            return bytes;
        }
        assert!(Instant::now() < deadline, "{} never appeared", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn helper_waits_for_the_instance_lock_then_replaces_and_restarts_the_new_version() {
    if relaunched() {
        return;
    }
    let new_executable = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let fixture = fixture(&new_executable);
    let app = hold_instance_lock(&fixture.data);
    let ready = fixture.plan.with_file_name("helper-ready.json");
    let helper = {
        let (plan, token, ready) = (fixture.plan.clone(), fixture.token.clone(), ready.clone());
        std::thread::spawn(move || swoop_updater::run_helper_ready_within(&plan, &token, &ready, Duration::from_secs(60)))
    };
    let announced: serde_json::Value = serde_json::from_slice(&wait_for(&ready, Duration::from_secs(10))).unwrap();
    assert_eq!(announced["token"], fixture.token.as_str());
    // 应用还持有锁：助手只能等待，安装目录保持原样。
    std::thread::sleep(Duration::from_millis(400));
    assert!(!helper.is_finished());
    assert_eq!(std::fs::read(&fixture.executable).unwrap(), b"old executable");

    FileExt::unlock(&app).unwrap();
    drop(app);
    helper.join().unwrap().unwrap();
    assert_eq!(std::fs::read(&fixture.executable).unwrap(), new_executable);
    assert_eq!(std::fs::read(fixture.executable.with_file_name("swoop-cli.exe")).unwrap(), b"new cli");

    // 重启的是安装目录里的新版本，路径是普通盘符形式。
    let restarted = String::from_utf8(wait_for(&fixture.data.join("restarted.txt"), Duration::from_secs(60))).unwrap();
    assert!(!restarted.starts_with(r"\\"), "{restarted}");
    assert!(Path::new(&restarted) == fixture.executable, "{restarted} != {}", fixture.executable.display());

    let outcome = swoop_updater::take_outcome(&fixture.data.join("updates")).unwrap();
    assert!(outcome.installed && outcome.error.is_none(), "{outcome:?}");
    assert_eq!(outcome.version, feed_version());
    // 新版本启动后的清理：暂存目录（含解压内容）、更新包与旧版备份都删除。
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let report = swoop_updater::cleanup(&fixture.data.join("updates"), &fixture.executable, &feed_version());
        if report.errors.is_empty() {
            assert!(report.kept.is_empty(), "{report:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{report:?}");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(std::fs::read_dir(fixture.data.join("updates")).unwrap().count(), 0);
    let mut installed: Vec<_> = std::fs::read_dir(fixture.executable.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    installed.sort();
    assert_eq!(installed, ["build-info.txt", "swoop-cli.exe", "swoop.exe"]);
}

/// 应用收到就绪后退出，另一个 Swoop 进程抢先拿到实例锁：它启动时的清理不能删掉
/// 助手还要用的暂存目录和更新包；助手拿到锁后照常安装。
#[test]
fn cleanup_keeps_what_a_helper_waiting_for_the_instance_lock_still_needs() {
    if relaunched() {
        return;
    }
    let new_executable = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let fixture = fixture(&new_executable);
    let updates = fixture.data.join("updates");
    let staging = fixture.plan.parent().unwrap().to_owned();
    let archive =
        serde_json::from_slice::<swoop_updater::InstallPlan>(&std::fs::read(&fixture.plan).unwrap()).unwrap().archive;
    let other = hold_instance_lock(&fixture.data);
    let ready = fixture.plan.with_file_name("helper-ready.json");
    let helper = {
        let (plan, token, ready) = (fixture.plan.clone(), fixture.token.clone(), ready.clone());
        std::thread::spawn(move || swoop_updater::run_helper_ready_within(&plan, &token, &ready, Duration::from_secs(60)))
    };
    wait_for(&ready, Duration::from_secs(10));

    let report = swoop_updater::cleanup(&updates, &fixture.executable, env!("CARGO_PKG_VERSION"));
    assert!(report.removed.is_empty() && report.errors.is_empty(), "{report:?}");
    assert_eq!(report.kept, std::slice::from_ref(&staging));
    assert!(fixture.plan.exists() && ready.exists() && archive.exists());
    assert!(!helper.is_finished());

    FileExt::unlock(&other).unwrap();
    drop(other);
    helper.join().unwrap().unwrap();
    assert_eq!(std::fs::read(&fixture.executable).unwrap(), new_executable);
    wait_for(&fixture.data.join("restarted.txt"), Duration::from_secs(60));
    assert!(swoop_updater::take_outcome(&updates).unwrap().installed);
    // 助手记录结果后放开了自己的锁：同样的清理这次把暂存目录和更新包一并删除。
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let report = swoop_updater::cleanup(&updates, &fixture.executable, &feed_version());
        if report.errors.is_empty() {
            assert!(report.kept.is_empty(), "{report:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{report:?}");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(!staging.exists() && !archive.exists());
}

#[test]
fn helper_gives_up_without_touching_files_when_the_app_keeps_its_lock() {
    if relaunched() {
        return;
    }
    let fixture = fixture(b"new executable");
    let _app = hold_instance_lock(&fixture.data);
    let ready = fixture.plan.with_file_name("helper-ready.json");
    let error = swoop_updater::run_helper_ready_within(&fixture.plan, &fixture.token, &ready, Duration::from_millis(600))
        .unwrap_err();
    assert!(error.contains("未安装更新"), "{error}");
    assert_eq!(std::fs::read(&fixture.executable).unwrap(), b"old executable");
    assert_eq!(std::fs::read(fixture.executable.with_file_name("swoop-cli.exe")).unwrap(), b"old cli");
    assert!(!fixture.data.join("restarted.txt").exists());
    let outcome = swoop_updater::take_outcome(&fixture.data.join("updates")).unwrap();
    assert!(!outcome.installed && outcome.original_restored, "{outcome:?}");
    assert_eq!(outcome.version, feed_version());
    assert_eq!(outcome.error.as_deref(), Some(error.as_str()));
    // 放弃的助手已放开自己的锁：暂存目录与更新包不再有人要用。
    let report = swoop_updater::cleanup(&fixture.data.join("updates"), &fixture.executable, env!("CARGO_PKG_VERSION"));
    assert!(report.kept.is_empty() && report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read_dir(fixture.data.join("updates")).unwrap().count(), 0);
}
