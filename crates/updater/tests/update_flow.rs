use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
#[cfg(any(target_os = "macos", windows))]
use std::io::{Cursor, Write};
#[cfg(any(target_os = "macos", windows))]
use std::path::Path;
use swoop_updater::{Artifact, Candidate, Channel, Release, SignedFeed, UpdateConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// 测试夹具的“新版本”：始终比当前 crate 版本高一个 patch，保证“只允许升级”校验在发版后依然成立。
fn feed_version() -> String {
    let mut parts: Vec<u64> = env!("CARGO_PKG_VERSION").split('.').map(|part| part.parse().unwrap()).collect();
    *parts.last_mut().unwrap() += 1;
    parts.iter().map(u64::to_string).collect::<Vec<_>>().join(".")
}

fn signed(url: &str, bytes: &[u8]) -> (SignedFeed, String) {
    let key = SigningKey::from_bytes(&[19; 32]); // Public deterministic test fixture only.
    let release = Release {
        version: feed_version(),
        channel: Channel::Stable,
        notes: "Test update".into(),
        platforms: BTreeMap::from([(
            swoop_updater::platform(),
            Artifact { url: url.into(), size: bytes.len() as u64, sha256: swoop_updater::hex(&Sha256::digest(bytes)) },
        )]),
    };
    let payload = serde_json::to_string(&release).unwrap();
    let signature = swoop_updater::hex(&key.sign(payload.as_bytes()).to_bytes());
    (SignedFeed { payload, signature }, swoop_updater::hex(&key.verifying_key().to_bytes()))
}
fn candidate(bytes: &[u8]) -> Candidate {
    let (feed, key) = signed("https://updates.test/download.zip", bytes);
    swoop_updater::verify(&feed, &key, env!("CARGO_PKG_VERSION"), &Channel::Stable, &swoop_updater::platform())
        .unwrap()
        .unwrap()
}

#[test]
fn signature_version_channel_platform_and_configuration_are_enforced() {
    let (feed, key) = signed("https://updates.test/p.zip", b"archive");
    let current = env!("CARGO_PKG_VERSION");
    let target = swoop_updater::platform();
    assert!(swoop_updater::verify(&feed, &key, current, &Channel::Stable, &target).unwrap().is_some());
    assert!(swoop_updater::verify(&feed, &key, &feed_version(), &Channel::Stable, &target).unwrap().is_none());
    assert!(swoop_updater::verify(&feed, &key, current, &Channel::Preview, &target).unwrap().is_none());
    assert!(swoop_updater::verify(&feed, &key, current, &Channel::Stable, "unknown-target").is_err());
    let mut changed = feed.clone();
    changed.payload.push(' ');
    assert!(swoop_updater::verify(&changed, &key, current, &Channel::Stable, &target).is_err());
    assert!(swoop_updater::verify(&feed, &"00".repeat(32), current, &Channel::Stable, &target).is_err());
    for url in
        ["file:///tmp/feed", "http://public.test/feed", "https://user:password@a.test/feed", "https://a.test/#fragment"]
    {
        assert!(
            UpdateConfig { feed_url: url.into(), public_key: key.clone(), ..Default::default() }.validate().is_err(),
            "{url}"
        );
    }
    assert!(UpdateConfig::default().validate().is_ok());
}

#[test]
fn built_in_official_defaults_need_no_user_imported_key() {
    let config = UpdateConfig::default();
    assert_eq!(config.feed_url, swoop_updater::DEFAULT_FEED_URL);
    assert_eq!(config.public_key, swoop_updater::OFFICIAL_PUBLIC_KEY);
    // 主更新源是国内又拍云 CDN，备用更新源是官方 GitHub Releases。
    assert!(config.feed_url.starts_with("https://"));
    assert!(swoop_updater::FALLBACK_FEED_URL.starts_with("https://github.com/i-mufeng/muffin-swoop/"));
    assert_ne!(config.feed_url, swoop_updater::FALLBACK_FEED_URL);
    assert_ne!(swoop_updater::OFFICIAL_PUBLIC_KEY, swoop_updater::LEGACY_PUBLIC_KEY);
    // 内置公钥必须是合法 Ed25519 公钥（validate 内部完成解码校验）。
    assert!(config.validate().is_ok());
    // 内置公钥与固定测试密钥不同，测试密钥签发的清单不能冒充官方清单。
    let (feed, fixture_key) = signed("https://updates.test/p.zip", b"archive");
    assert_ne!(fixture_key, swoop_updater::OFFICIAL_PUBLIC_KEY);
    assert!(
        swoop_updater::verify(
            &feed,
            swoop_updater::OFFICIAL_PUBLIC_KEY,
            env!("CARGO_PKG_VERSION"),
            &Channel::Stable,
            &swoop_updater::platform(),
        )
        .is_err()
    );
}

#[test]
fn migration_fills_blank_values_and_replaces_rotated_legacy_key() {
    for (feed_url, public_key, expected_feed) in [
        (String::new(), String::new(), swoop_updater::DEFAULT_FEED_URL),
        (String::new(), swoop_updater::OFFICIAL_PUBLIC_KEY.into(), swoop_updater::DEFAULT_FEED_URL),
        (
            "https://mirror.example.com/feed.json".into(),
            String::new(),
            "https://mirror.example.com/feed.json",
        ),
        (
            "https://mirror.example.com/feed.json".into(),
            swoop_updater::LEGACY_PUBLIC_KEY.into(),
            "https://mirror.example.com/feed.json",
        ),
        (
            "https://mirror.example.com/feed.json".into(),
            swoop_updater::LEGACY_PUBLIC_KEY.to_uppercase(),
            "https://mirror.example.com/feed.json",
        ),
    ] {
        let mut config = UpdateConfig { feed_url, public_key, ..Default::default() };
        config.migrate();
        assert_eq!(config.feed_url, expected_feed);
        assert_eq!(config.public_key, swoop_updater::OFFICIAL_PUBLIC_KEY);
    }
    // 自定义源与自定义公钥原样保留，不被内置值覆盖。
    let mut custom =
        UpdateConfig { feed_url: "https://mirror.example.com/feed.json".into(), public_key: "ab".repeat(32), ..Default::default() };
    custom.migrate();
    assert_eq!(custom.feed_url, "https://mirror.example.com/feed.json");
    assert_eq!(custom.public_key, "ab".repeat(32));
    // 迁移幂等。
    let before = custom.clone();
    custom.migrate();
    assert_eq!(custom, before);
}

struct Server {
    base: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server(body: Vec<u8>, declared: Option<usize>) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let mut input = [0_u8; 8192];
            let _ = stream.read(&mut input).await;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                declared.unwrap_or(body.len())
            );
            let _ = stream.write_all(headers.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.shutdown().await;
        }
    });
    Server { base, task }
}

#[tokio::test]
async fn real_http_signed_feed_and_verified_download() {
    let body = b"signed package payload";
    let files = server(body.to_vec(), None).await;
    let (feed, key) = signed(&format!("{}/package.zip", files.base), body);
    let feeds = server(serde_json::to_vec(&feed).unwrap(), None).await;
    let config = UpdateConfig { feed_url: feeds.base.clone(), public_key: key, ..Default::default() };
    let cancel = CancellationToken::new();
    let found = swoop_updater::check(&config, env!("CARGO_PKG_VERSION"), &cancel).await.unwrap().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = swoop_updater::download(&found, directory.path(), &cancel).await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), body);
}

#[tokio::test]
async fn primary_failure_falls_back_to_backup_feed_and_downloads() {
    let body = b"fallback package payload";
    let files = server(body.to_vec(), None).await;
    let (feed, key) = signed(&format!("{}/package.zip", files.base), body);
    let feeds = server(serde_json::to_vec(&feed).unwrap(), None).await;
    let config = UpdateConfig { public_key: key, ..Default::default() };
    let cancel = CancellationToken::new();
    // 主源指向未监听的回环端口（连接立即失败），备用源返回合法签名清单。
    let found =
        swoop_updater::check_sources(&config, env!("CARGO_PKG_VERSION"), &cancel, "http://127.0.0.1:1/feed.json", Some(
            &feeds.base,
        ))
        .await
        .unwrap()
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = swoop_updater::download(&found, directory.path(), &cancel).await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), body);
}

#[tokio::test]
async fn backup_feed_failure_reports_both_errors() {
    let config = UpdateConfig::default();
    let cancel = CancellationToken::new();
    let error = swoop_updater::check_sources(
        &config,
        env!("CARGO_PKG_VERSION"),
        &cancel,
        "http://127.0.0.1:1/a.json",
        Some("http://127.0.0.1:1/b.json"),
    )
    .await
    .unwrap_err();
    assert!(error.contains("备用更新源也失败"), "{error}");
}

#[tokio::test]
async fn cancellation_during_primary_check_never_touches_backup() {
    let body = b"backup payload";
    let files = server(body.to_vec(), None).await;
    let (feed, key) = signed(&files.base, body);
    let feeds = server(serde_json::to_vec(&feed).unwrap(), None).await;
    let config = UpdateConfig { public_key: key, ..Default::default() };
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = swoop_updater::check_sources(
        &config,
        env!("CARGO_PKG_VERSION"),
        &cancel,
        &feeds.base,
        Some(&feeds.base),
    )
    .await
    .unwrap_err();
    assert!(error.contains("取消"), "{error}");
}

#[tokio::test]
async fn primary_equal_to_backup_is_requested_once() {
    let body = b"single source payload";
    let files = server(body.to_vec(), None).await;
    let (feed, key) = signed(&format!("{}/package.zip", files.base), body);
    let feeds = server(serde_json::to_vec(&feed).unwrap(), None).await;
    let config = UpdateConfig { public_key: key, ..Default::default() };
    let cancel = CancellationToken::new();
    let found =
        swoop_updater::check_sources(&config, env!("CARGO_PKG_VERSION"), &cancel, &feeds.base, Some(&feeds.base))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(found.artifact.size, body.len() as u64);
}

/// 发布验收：对线上官方更新源执行完整「检查 → 验签 → 下载 → 哈希校验」。
/// 默认 #[ignore]；仅在显式 `--ignored` 时运行，需要可访问 GitHub 的网络。
/// 注意：download() 会用编译进二进制的真实版本复验升级资格，验收时当前版本就是
/// 最新版本，因此这里用 reqwest 直接取包并校验声明的长度与 SHA-256。
#[tokio::test]
#[ignore = "live release acceptance check against the official GitHub feed; requires network"]
async fn live_official_feed_checks_downloads_and_matches_hash_with_built_in_defaults() {
    let config = UpdateConfig::default();
    let cancel = CancellationToken::new();
    // 以低于已发布版本的假当前版本模拟「存在新版本」；不得高于线上最新版本，否则返回 None。
    let found = swoop_updater::check(&config, "0.5.0", &cancel).await.unwrap().unwrap();
    assert_eq!(found.release.channel, Channel::Stable);
    let version = semver::Version::parse(&found.release.version).unwrap();
    assert!(version > semver::Version::parse("0.5.0").unwrap());
    let bytes = reqwest::get(&found.artifact.url).await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
    assert_eq!(bytes.len() as u64, found.artifact.size);
    assert_eq!(swoop_updater::hex(&Sha256::digest(&bytes)), found.artifact.sha256.to_ascii_lowercase());
}

#[tokio::test]
async fn wrong_hash_short_response_and_cancellation_never_publish_a_package() {
    for (body, declared) in [(b"BAD".to_vec(), None), (b"x".to_vec(), Some(3))] {
        let files = server(body, declared).await;
        let (feed, key) = signed(&files.base, b"ZIP");
        let found =
            swoop_updater::verify(&feed, &key, env!("CARGO_PKG_VERSION"), &Channel::Stable, &swoop_updater::platform())
                .unwrap()
                .unwrap();
        let directory = tempfile::tempdir().unwrap();
        assert!(swoop_updater::download(&found, directory.path(), &CancellationToken::new()).await.is_err());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
    let directory = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(swoop_updater::download(&candidate(b"ZIP"), directory.path(), &cancel).await.is_err());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

/// 安装布局：macOS 是 `Swoop.app` 加同级 `swoop-cli`，Windows 是并排的三件套。
#[cfg(target_os = "macos")]
mod layout {
    pub const EXECUTABLE: &str = "Swoop.app/Contents/MacOS/swoop";
    pub const CLI: &str = "swoop-cli";
    /// 可执行文件之外、同样受指纹保护的安装内容。
    pub const RESOURCE: &str = "Swoop.app/Contents/Info.plist";
    pub const TARGETS: usize = 2;
    pub fn target() -> String {
        format!("{}-apple-darwin", std::env::consts::ARCH)
    }
    pub fn backup_executable(backups: &[std::path::PathBuf]) -> std::path::PathBuf {
        backups[0].join("Contents/MacOS/swoop")
    }
}
#[cfg(windows)]
mod layout {
    pub const EXECUTABLE: &str = "swoop.exe";
    pub const CLI: &str = "swoop-cli.exe";
    pub const RESOURCE: &str = "build-info.txt";
    pub const TARGETS: usize = 3;
    pub fn target() -> String {
        format!("{}-pc-windows-msvc", std::env::consts::ARCH)
    }
    pub fn backup_executable(backups: &[std::path::PathBuf]) -> std::path::PathBuf {
        backups[0].clone()
    }
}

#[cfg(any(target_os = "macos", windows))]
fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, body) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default().unix_permissions(0o755)).unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[cfg(any(target_os = "macos", windows))]
fn installation(directory: &Path) -> std::path::PathBuf {
    let installed = directory.join("installed");
    let executable = installed.join(layout::EXECUTABLE);
    std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
    std::fs::write(&executable, b"old executable").unwrap();
    std::fs::write(installed.join(layout::RESOURCE), b"old resource").unwrap();
    std::fs::write(installed.join(layout::CLI), b"old cli").unwrap();
    std::fs::write(installed.join("user-file.txt"), b"user file").unwrap();
    executable
}
#[cfg(any(target_os = "macos", windows))]
fn build_info(executable: &[u8]) -> String {
    format!(
        "name=Swoop\napplication_id=com.muffin.swoop\nversion={}\ntarget={}\nbinary_sha256={}\ncli_sha256={}\n",
        feed_version(),
        layout::target(),
        swoop_updater::hex(&Sha256::digest(executable)),
        swoop_updater::hex(&Sha256::digest(b"new cli"))
    )
}
/// 完整更新包的条目；`extra` 追加在根目录下。
#[cfg(any(target_os = "macos", windows))]
fn package(executable: &[u8], build: &str, extra: &[(&str, &[u8])]) -> Vec<u8> {
    let root = |name: &str| format!("Swoop-test/{name}");
    let mut entries = vec![(root(layout::EXECUTABLE), executable), (root(layout::CLI), b"new cli".as_slice())];
    #[cfg(target_os = "macos")]
    entries.push((root(layout::RESOURCE), b"new plist".as_slice()));
    entries.push((root("build-info.txt"), build.as_bytes()));
    entries.extend(extra.iter().map(|(name, body)| (root(name), *body)));
    archive(&entries.iter().map(|(name, body)| (name.as_str(), *body)).collect::<Vec<_>>())
}
#[cfg(any(target_os = "macos", windows))]
fn good_archive() -> Vec<u8> {
    archive_with_executable(b"new executable")
}
#[cfg(any(target_os = "macos", windows))]
fn archive_with_executable(executable: &[u8]) -> Vec<u8> {
    package(executable, &build_info(executable), &[])
}
/// 下载目录与真实应用一致：`updates/swoop-update-<uuid>.zip`。
#[cfg(any(target_os = "macos", windows))]
fn stage_archive(directory: &Path, bytes: &[u8]) -> std::path::PathBuf {
    let updates = directory.join("updates");
    std::fs::create_dir_all(&updates).unwrap();
    let path = updates.join(format!("swoop-update-{}.zip", uuid::Uuid::new_v4()));
    std::fs::write(&path, bytes).unwrap();
    path
}
#[cfg(any(target_os = "macos", windows))]
fn plan_for(directory: &Path, executable: &Path, bytes: &[u8]) -> swoop_updater::InstallPlan {
    let path = stage_archive(directory, bytes);
    let data = directory.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let (path, _, _) = swoop_updater::prepare(&candidate(bytes), &path, executable, &data).unwrap();
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
#[cfg(any(target_os = "macos", windows))]
fn plan(directory: &Path, bytes: &[u8]) -> swoop_updater::InstallPlan {
    plan_for(directory, &installation(directory), bytes)
}
#[cfg(any(target_os = "macos", windows))]
fn journal(plan: &swoop_updater::InstallPlan) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(&plan.journal_path).unwrap()).unwrap()
}
#[cfg(any(target_os = "macos", windows))]
fn set_phase(plan: &swoop_updater::InstallPlan, phase: &str) {
    let mut journal = journal(plan);
    journal["phase"] = phase.into();
    std::fs::write(&plan.journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
}
/// 安装目录里除原有文件外的名字（备份、未发布的新版、回滚暂存）。
#[cfg(any(target_os = "macos", windows))]
fn leftovers(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory.join("installed"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".swoop-"))
        .collect();
    names.sort();
    names
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn installation_replaces_only_app_and_cli_and_keeps_backups() {
    let directory = tempfile::tempdir().unwrap();
    let plan = plan(directory.path(), &good_archive());
    let backups = swoop_updater::apply(&plan).unwrap();
    assert_eq!(std::fs::read(&plan.executable).unwrap(), b"new executable");
    assert_eq!(std::fs::read(directory.path().join("installed").join(layout::CLI)).unwrap(), b"new cli");
    assert_eq!(std::fs::read(directory.path().join("installed/user-file.txt")).unwrap(), b"user file");
    assert_eq!(backups.len(), layout::TARGETS);
    assert_eq!(std::fs::read(layout::backup_executable(&backups)).unwrap(), b"old executable");
    assert_eq!(std::fs::read(&backups[1]).unwrap(), b"old cli");
    #[cfg(windows)]
    {
        assert_eq!(plan.targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), [
            "swoop.exe",
            "swoop-cli.exe",
            "build-info.txt"
        ]);
        assert_eq!(
            std::fs::read_to_string(directory.path().join("installed/build-info.txt")).unwrap(),
            build_info(b"new executable")
        );
        assert_eq!(std::fs::read(&backups[2]).unwrap(), b"old resource");
        // 计划与助手重启应用使用普通盘符路径，而不是 canonicalize 的 \\?\ 形式。
        for path in [&plan.executable, &plan.archive, &plan.data_directory, &plan.journal_path] {
            assert!(!path.to_string_lossy().starts_with(r"\\"), "{}", path.display());
        }
    }
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn changed_installed_executable_or_archive_blocks_installation() {
    for change_executable in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let plan = plan(directory.path(), &good_archive());
        std::fs::write(if change_executable { &plan.executable } else { &plan.archive }, b"external edit").unwrap();
        assert!(swoop_updater::apply(&plan).is_err());
        assert_eq!(
            std::fs::read(&plan.executable).unwrap(),
            if change_executable { b"external edit".as_slice() } else { b"old executable".as_slice() }
        );
    }
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn traversal_and_case_aliases_are_rejected_before_modifying_app() {
    for bytes in [archive(&[("../outside", b"evil")]), archive(&[("Swoop-test/a", b"a"), ("Swoop-test/A", b"b")])] {
        let directory = tempfile::tempdir().unwrap();
        let plan = plan(directory.path(), &bytes);
        assert!(swoop_updater::apply(&plan).is_err());
        assert_eq!(std::fs::read(&plan.executable).unwrap(), b"old executable");
        assert!(!directory.path().join("outside").exists());
        assert!(!directory.path().join("updates/outside").exists());
    }
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn changed_cli_or_bundle_resource_blocks_installation_before_any_move() {
    for relative in [layout::CLI, layout::RESOURCE] {
        let directory = tempfile::tempdir().unwrap();
        let plan = plan(directory.path(), &good_archive());
        let changed = directory.path().join("installed").join(relative);
        std::fs::write(&changed, b"external resource edit").unwrap();
        assert!(swoop_updater::apply(&plan).is_err());
        assert_eq!(std::fs::read(&plan.executable).unwrap(), b"old executable");
        assert_eq!(std::fs::read(changed).unwrap(), b"external resource edit");
        assert!(!plan.journal_path.exists());
    }
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn interrupted_publication_recovers_from_durable_journal_at_each_boundary() {
    // `moved_out` 个目标的原件已移入备份，其中 `published` 个已发布新版：覆盖每个目标
    // “原件移出后”“新版发布后”两个中断点，以及全部发布但尚未记录完成。
    for moved_out in 1..=layout::TARGETS {
        for published in [moved_out - 1, moved_out] {
            let directory = tempfile::tempdir().unwrap();
            let plan = plan(directory.path(), &good_archive());
            swoop_updater::apply(&plan).unwrap();
            let recorded = journal(&plan);
            let entry = |index: usize, field: &str| {
                std::path::PathBuf::from(recorded["entries"][index][field].as_str().unwrap())
            };
            // 从完整安装的真实文件倒推出中断时的磁盘状态。
            for index in (published..layout::TARGETS).rev() {
                std::fs::rename(entry(index, "destination"), entry(index, "replacement")).unwrap();
                if index >= moved_out {
                    std::fs::rename(entry(index, "backup"), entry(index, "destination")).unwrap();
                }
            }
            set_phase(&plan, "Prepared");
            let state = format!("moved_out={moved_out} published={published}");
            assert!(swoop_updater::apply(&plan).unwrap_err().contains("已恢复原版本"), "{state}");
            assert_eq!(std::fs::read(&plan.executable).unwrap(), b"old executable", "{state}");
            assert_eq!(
                std::fs::read(directory.path().join("installed").join(layout::CLI)).unwrap(),
                b"old cli",
                "{state}"
            );
            assert_eq!(
                std::fs::read(directory.path().join("installed").join(layout::RESOURCE)).unwrap(),
                b"old resource",
                "{state}"
            );
            assert_eq!(journal(&plan)["phase"], "RolledBack", "{state}");
        }
    }
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn recovery_keeps_external_replacement_and_retains_original_backup() {
    let directory = tempfile::tempdir().unwrap();
    let plan = plan(directory.path(), &good_archive());
    let backups = swoop_updater::apply(&plan).unwrap();
    set_phase(&plan, "Prepared");
    std::fs::write(&plan.executable, b"external user replacement").unwrap();
    assert!(swoop_updater::apply(&plan).unwrap_err().contains("人工恢复"));
    assert_eq!(std::fs::read(&plan.executable).unwrap(), b"external user replacement");
    assert_eq!(std::fs::read(layout::backup_executable(&backups)).unwrap(), b"old executable");
    assert_eq!(journal(&plan)["phase"], "RecoveryRequired");
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn wrong_platform_binary_hash_and_reserved_archive_names_are_rejected() {
    for field in ["target=other-unknown-target", "binary_sha256=0000", "application_id=other.app"] {
        let field_name = field.split_once('=').unwrap().0;
        let build = build_info(b"new executable")
            .lines()
            .map(|line| if line.starts_with(&format!("{field_name}=")) { field } else { line })
            .collect::<Vec<_>>()
            .join("\n");
        let directory = tempfile::tempdir().unwrap();
        let plan = plan(directory.path(), &package(b"new executable", &build, &[]));
        assert!(swoop_updater::apply(&plan).is_err(), "{field}");
        assert_eq!(std::fs::read(&plan.executable).unwrap(), b"old executable");
        assert!(leftovers(directory.path()).is_empty(), "{field}");
    }
    for name in ["Swoop-test/CON", "Swoop-test/file.", "Swoop-test/file ", "Swoop-test/a:stream", "Swoop-test/a\\b"] {
        let directory = tempfile::tempdir().unwrap();
        let plan = plan(directory.path(), &archive(&[(name, b"invalid")]));
        assert!(swoop_updater::apply(&plan).is_err(), "{name}");
        assert_eq!(std::fs::read(&plan.executable).unwrap(), b"old executable");
    }
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn committed_journal_is_idempotent_but_never_accepts_later_external_changes() {
    let directory = tempfile::tempdir().unwrap();
    let plan = plan(directory.path(), &good_archive());
    let backups = swoop_updater::apply(&plan).unwrap();
    assert_eq!(swoop_updater::apply(&plan).unwrap(), backups);
    std::fs::write(&plan.executable, b"external edit after completion").unwrap();
    assert!(swoop_updater::apply(&plan).is_err());
    assert_eq!(std::fs::read(&plan.executable).unwrap(), b"external edit after completion");
}

#[cfg(windows)]
const PAYLOAD: [&str; 3] = ["swoop-extension.crx", "swoop-extension.xpi", "swoop-extension-info.json"];

/// 安装包与 zip 把浏览器扩展负载放在 exe 旁；自更新必须把它与程序一起换成新版本。
#[test]
#[cfg(windows)]
fn windows_update_replaces_the_bundled_extension_payload_as_a_whole() {
    let new_payload: Vec<(&str, &[u8])> = PAYLOAD.iter().map(|name| (*name, b"new payload".as_slice())).collect();
    let with_payload = package(b"new executable", &build_info(b"new executable"), &new_payload);
    let install_payload = |directory: &Path, names: &[&str]| {
        let executable = installation(directory);
        for name in names {
            std::fs::write(directory.join("installed").join(name), b"old payload").unwrap();
        }
        executable
    };
    let read = |directory: &Path, name: &str| std::fs::read(directory.join("installed").join(name)).ok();

    // 安装目录和更新包都带完整负载：六个目标一起替换，旧负载进备份。
    let directory = tempfile::tempdir().unwrap();
    let executable = install_payload(directory.path(), &PAYLOAD);
    let plan = plan_for(directory.path(), &executable, &with_payload);
    assert_eq!(plan.targets.len(), 6);
    let backups = swoop_updater::apply(&plan).unwrap();
    assert_eq!(backups.len(), 6);
    for (index, name) in PAYLOAD.iter().enumerate() {
        assert_eq!(read(directory.path(), name).as_deref(), Some(b"new payload".as_slice()), "{name}");
        assert_eq!(std::fs::read(&backups[3 + index]).unwrap(), b"old payload", "{name}");
    }
    assert_eq!(std::fs::read(&plan.executable).unwrap(), b"new executable");

    // 更新包没有负载：只换三件套，已装的旧负载原样保留。
    let directory = tempfile::tempdir().unwrap();
    let executable = install_payload(directory.path(), &PAYLOAD);
    let plan = plan_for(directory.path(), &executable, &good_archive());
    assert_eq!(plan.targets.len(), 3);
    swoop_updater::apply(&plan).unwrap();
    for name in PAYLOAD {
        assert_eq!(read(directory.path(), name).as_deref(), Some(b"old payload".as_slice()), "{name}");
    }

    // 安装目录没有负载或只有一部分：不新增，也不替换零散文件。
    for present in [&PAYLOAD[..0], &PAYLOAD[..2]] {
        let directory = tempfile::tempdir().unwrap();
        let executable = install_payload(directory.path(), present);
        let plan = plan_for(directory.path(), &executable, &with_payload);
        assert_eq!(plan.targets.len(), 3);
        swoop_updater::apply(&plan).unwrap();
        for name in PAYLOAD {
            let expected = present.contains(&name).then_some(b"old payload".as_slice());
            assert_eq!(read(directory.path(), name).as_deref(), expected, "{name}");
        }
    }
}

/// NSIS 安装目录里的 uninstall.exe 随更新换成新版；与扩展负载各自独立判断，排在最后。
#[test]
#[cfg(windows)]
fn windows_update_replaces_an_installed_uninstaller_only_when_the_package_ships_one() {
    let uninstaller: &[(&str, &[u8])] = &[("uninstall.exe", b"new uninstaller")];
    let with_uninstaller = package(b"new executable", &build_info(b"new executable"), uninstaller);
    let installed = |directory: &Path, names: &[&str]| {
        let executable = installation(directory);
        for name in names {
            std::fs::write(directory.join("installed").join(name), b"old").unwrap();
        }
        executable
    };
    let read = |directory: &Path| std::fs::read(directory.join("installed/uninstall.exe")).ok();
    let names = |plan: &swoop_updater::InstallPlan| plan.targets.iter().map(|t| t.name.clone()).collect::<Vec<_>>();

    // 安装目录和更新包都有：作为第四个目标替换，旧版进备份。
    let directory = tempfile::tempdir().unwrap();
    let executable = installed(directory.path(), &["uninstall.exe"]);
    let plan = plan_for(directory.path(), &executable, &with_uninstaller);
    assert_eq!(names(&plan), ["swoop.exe", "swoop-cli.exe", "build-info.txt", "uninstall.exe"]);
    let backups = swoop_updater::apply(&plan).unwrap();
    assert_eq!(read(directory.path()).as_deref(), Some(b"new uninstaller".as_slice()));
    assert_eq!(std::fs::read(&backups[3]).unwrap(), b"old");

    // 更新包没有：保留已装的旧版。
    let directory = tempfile::tempdir().unwrap();
    let executable = installed(directory.path(), &["uninstall.exe"]);
    let plan = plan_for(directory.path(), &executable, &good_archive());
    assert_eq!(plan.targets.len(), 3);
    swoop_updater::apply(&plan).unwrap();
    assert_eq!(read(directory.path()).as_deref(), Some(b"old".as_slice()));

    // 安装目录没有（便携目录或旧式布局）：不新增。
    let directory = tempfile::tempdir().unwrap();
    let executable = installed(directory.path(), &[]);
    let plan = plan_for(directory.path(), &executable, &with_uninstaller);
    assert_eq!(plan.targets.len(), 3);
    swoop_updater::apply(&plan).unwrap();
    assert_eq!(read(directory.path()), None);

    // 与扩展负载同时存在：负载在前，卸载程序在后。
    let both: Vec<(&str, &[u8])> =
        PAYLOAD.iter().map(|name| (*name, b"new payload".as_slice())).chain(uninstaller.iter().copied()).collect();
    let directory = tempfile::tempdir().unwrap();
    let mut present = PAYLOAD.to_vec();
    present.push("uninstall.exe");
    let executable = installed(directory.path(), &present);
    let plan = plan_for(directory.path(), &executable, &package(b"new executable", &build_info(b"new executable"), &both));
    let mut expected = vec!["swoop.exe", "swoop-cli.exe", "build-info.txt"];
    expected.extend(PAYLOAD);
    expected.push("uninstall.exe");
    assert_eq!(names(&plan), expected);

    // 计划里的目标顺序或名称被改动：拒绝执行，安装目录不变。
    let mut reordered = plan.clone();
    reordered.targets.swap(3, 6);
    let mut unknown = plan.clone();
    unknown.targets[6].name = "evil.dll".into();
    unknown.targets[6].destination = executable.with_file_name("evil.dll");
    let mut extra = plan.clone();
    extra.targets.push(plan.targets[6].clone());
    for (label, tampered) in [("reordered", reordered), ("unknown", unknown), ("extra", extra)] {
        assert!(swoop_updater::apply(&tampered).unwrap_err().contains("更新目标清单"), "{label}");
        assert_eq!(std::fs::read(&plan.executable).unwrap(), b"old executable", "{label}");
    }
    swoop_updater::apply(&plan).unwrap();
    assert_eq!(read(directory.path()).as_deref(), Some(b"new uninstaller".as_slice()));
}

/// 新版本启动后清理：暂存目录、助手副本、解压内容、下载的更新包和安装目录里的旧版备份。
#[test]
#[cfg(any(target_os = "macos", windows))]
fn cleanup_after_a_committed_update_needs_the_updated_installation_running_the_new_version() {
    let directory = tempfile::tempdir().unwrap();
    let updates = directory.path().join("updates");
    let plan = plan(directory.path(), &good_archive());
    let staging = plan.journal_path.parent().unwrap().to_owned();
    swoop_updater::apply(&plan).unwrap();
    assert_eq!(leftovers(directory.path()).len(), layout::TARGETS);
    assert!(staging.join(if cfg!(windows) { "swoop-update-helper.exe" } else { "swoop-update-helper" }).exists());

    // 仍是旧版本在运行（例如用户手动换回了旧程序）：备份要留着。
    let report = swoop_updater::cleanup(&updates, &plan.executable, env!("CARGO_PKG_VERSION"));
    assert!(report.removed.is_empty() && report.errors.is_empty(), "{report:?}");
    assert_eq!(report.kept, std::slice::from_ref(&staging));
    // 共用数据目录的另一份安装在运行：不动别人的备份。
    let other = tempfile::tempdir().unwrap();
    let other_executable = installation(other.path());
    let report = swoop_updater::cleanup(&updates, &other_executable, &feed_version());
    assert!(report.removed.is_empty() && report.errors.is_empty(), "{report:?}");
    assert_eq!(leftovers(directory.path()).len(), layout::TARGETS);
    assert!(plan.archive.exists() && plan.journal_path.exists());

    // 不认识的文件不属于更新器，留在原处。
    std::fs::write(updates.join("notes.txt"), b"user note").unwrap();
    std::fs::write(updates.join("swoop-update-not-a-uuid.zip"), b"user archive").unwrap();
    let report = swoop_updater::cleanup(&updates, &plan.executable, &feed_version());
    assert!(report.errors.is_empty() && report.kept.is_empty(), "{report:?}");
    assert!(leftovers(directory.path()).is_empty());
    assert!(!staging.exists() && !plan.archive.exists());
    assert_eq!(std::fs::read(&plan.executable).unwrap(), b"new executable");
    assert_eq!(std::fs::read(directory.path().join("installed/user-file.txt")).unwrap(), b"user file");
    let mut remaining: Vec<_> =
        std::fs::read_dir(&updates).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    remaining.sort();
    assert_eq!(remaining, ["notes.txt", "swoop-update-not-a-uuid.zip"]);
    // 重复执行是空操作。
    let report = swoop_updater::cleanup(&updates, &plan.executable, &feed_version());
    assert!(report.removed.is_empty() && report.kept.is_empty() && report.errors.is_empty(), "{report:?}");
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn cleanup_never_deletes_a_backup_that_no_longer_matches_the_journal() {
    let directory = tempfile::tempdir().unwrap();
    let plan = plan(directory.path(), &good_archive());
    let backups = swoop_updater::apply(&plan).unwrap();
    std::fs::write(&backups[1], b"someone edited the backup").unwrap();
    let report = swoop_updater::cleanup(&directory.path().join("updates"), &plan.executable, &feed_version());
    assert!(report.removed.is_empty() && report.errors.is_empty(), "{report:?}");
    assert_eq!(leftovers(directory.path()).len(), layout::TARGETS);
    assert_eq!(std::fs::read(&backups[1]).unwrap(), b"someone edited the backup");
    assert!(plan.journal_path.exists() && plan.archive.exists());
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn cleanup_removes_rolled_back_and_never_applied_attempts_with_their_archives() {
    // 回滚后：已发布过的新版被停放在 .swoop-rollback-*，原件已回到原位。
    let directory = tempfile::tempdir().unwrap();
    let updates = directory.path().join("updates");
    let rolled_back = plan(directory.path(), &good_archive());
    swoop_updater::apply(&rolled_back).unwrap();
    set_phase(&rolled_back, "Prepared");
    assert!(swoop_updater::apply(&rolled_back).unwrap_err().contains("已恢复原版本"));
    assert_eq!(leftovers(directory.path()).len(), layout::TARGETS);
    assert!(leftovers(directory.path()).iter().all(|name| name.starts_with(".swoop-rollback-")));
    // 同一安装上另一次只准备、未安装的尝试，外加一次在写 journal 前失败留下的新版副本。
    let prepared = plan_for(directory.path(), &rolled_back.executable, &good_archive());
    let stray = directory.path().join("installed").join(format!(".swoop-new-{}-0", prepared.token));
    std::fs::write(&stray, b"copied before the failure").unwrap();
    // 下载后从未准备安装的更新包。
    let orphan = stage_archive(directory.path(), b"downloaded, never installed");
    // 用户自己放在安装目录里、名字相似的文件：内容对不上记录，不删。
    let foreign = directory.path().join("installed/.swoop-rollback-user");
    std::fs::write(&foreign, b"not ours").unwrap();

    // 这两类清理不依赖当前运行的是哪份安装、哪个版本。
    let elsewhere = tempfile::tempdir().unwrap();
    let report = swoop_updater::cleanup(&updates, &installation(elsewhere.path()), "0.0.1");
    assert!(report.errors.is_empty() && report.kept.is_empty(), "{report:?}");
    assert_eq!(leftovers(directory.path()), [".swoop-rollback-user"]);
    assert_eq!(std::fs::read(&foreign).unwrap(), b"not ours");
    assert_eq!(std::fs::read_dir(&updates).unwrap().count(), 0, "{:?}", report.removed);
    assert!(!orphan.exists() && !prepared.archive.exists() && !rolled_back.archive.exists());
    assert_eq!(std::fs::read(&rolled_back.executable).unwrap(), b"old executable");
    assert_eq!(std::fs::read(directory.path().join("installed/user-file.txt")).unwrap(), b"user file");
}

#[test]
#[cfg(any(target_os = "macos", windows))]
fn cleanup_leaves_interrupted_and_manually_recoverable_updates_untouched() {
    for phase in ["Prepared", "RecoveryRequired"] {
        let directory = tempfile::tempdir().unwrap();
        let updates = directory.path().join("updates");
        let plan = plan(directory.path(), &good_archive());
        swoop_updater::apply(&plan).unwrap();
        set_phase(&plan, phase);
        let before = leftovers(directory.path());
        let report = swoop_updater::cleanup(&updates, &plan.executable, &feed_version());
        assert!(report.removed.is_empty() && report.errors.is_empty(), "{phase}: {report:?}");
        assert_eq!(report.kept.len(), 1, "{phase}");
        assert_eq!(leftovers(directory.path()), before, "{phase}");
        assert!(plan.archive.exists() && plan.journal_path.exists(), "{phase}");
        assert_eq!(journal(&plan)["phase"], phase);
    }
    // 计划损坏但 journal 还在：无法判断安装目录状态，整份保留给人工处理。
    let directory = tempfile::tempdir().unwrap();
    let plan = plan(directory.path(), &good_archive());
    swoop_updater::apply(&plan).unwrap();
    std::fs::write(plan.journal_path.with_file_name("plan.json"), b"{ damaged").unwrap();
    let report = swoop_updater::cleanup(&directory.path().join("updates"), &plan.executable, &feed_version());
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.kept.len(), 1);
    assert_eq!(leftovers(directory.path()).len(), layout::TARGETS);
}

/// 助手把结果写进 result-*.json；应用重启后读取一次并标记，不重复提示。
#[test]
fn helper_outcome_is_reported_once_and_understands_records_from_older_helpers() {
    let directory = tempfile::tempdir().unwrap();
    let updates = directory.path().join("updates");
    assert!(swoop_updater::take_outcome(&updates).is_none(), "missing directory");
    let attempt = |records: &[serde_json::Value]| {
        let staging = updates.join(format!("install-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&staging).unwrap();
        for record in records {
            let path = staging.join(format!("result-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(path, serde_json::to_vec(record).unwrap()).unwrap();
            // 保证“最新一条”按修改时间可区分。
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        staging
    };
    // 旧版助手的失败记录没有 version 字段。
    let legacy = attempt(&[serde_json::json!({
        "installed": false, "error": "待安装更新包已改变", "journal": "j", "original_restored": true
    })]);
    let outcome = swoop_updater::take_outcome(&updates).unwrap();
    assert_eq!(
        outcome,
        swoop_updater::Outcome {
            installed: false,
            version: String::new(),
            error: Some("待安装更新包已改变".into()),
            original_restored: true
        }
    );
    assert!(swoop_updater::take_outcome(&updates).is_none(), "a result is reported once");
    let names: Vec<_> =
        std::fs::read_dir(&legacy).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    assert!(names.len() == 1 && names[0].starts_with("reported-"), "{names:?}");

    // 多条未读记录只报告最新的一条，其余同样标记为已读。
    attempt(&[serde_json::json!({"version": "9.9.8", "installed": false, "error": "较早的失败", "original_restored": false})]);
    attempt(&[
        serde_json::json!({"not": "a result"}),
        serde_json::json!({"version": "9.9.9", "backups": [], "installed": true, "journal": "j"}),
    ]);
    std::fs::write(updates.join("install-not-a-uuid"), b"ignored").unwrap();
    let outcome = swoop_updater::take_outcome(&updates).unwrap();
    assert_eq!(
        outcome,
        swoop_updater::Outcome { installed: true, version: "9.9.9".into(), error: None, original_restored: true }
    );
    assert!(swoop_updater::take_outcome(&updates).is_none());
}

#[test]
#[cfg(target_os = "macos")]
fn helper_restarts_verified_original_after_install_failure() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let executable = installation(directory.path());
    let script = b"#!/bin/sh\nprintf restarted > \"$SWOOP_DATA_DIR/restarted.txt\"\n";
    std::fs::write(&executable, script).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bytes = good_archive();
    let archive = directory.path().join("update.zip");
    std::fs::write(&archive, &bytes).unwrap();
    let data = directory.path().join("data");
    std::fs::create_dir_all(data.join(".swoop-control")).unwrap();
    std::fs::write(data.join(".swoop-control/instance.lock"), b"").unwrap();
    let (plan_path, _, token) = swoop_updater::prepare(&candidate(&bytes), &archive, &executable, &data).unwrap();
    std::fs::write(&archive, b"changed after preparation").unwrap();
    assert!(swoop_updater::run_helper(&plan_path, &token).is_err());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !data.join("restarted.txt").exists() {
        assert!(std::time::Instant::now() < deadline, "verified original was not restarted");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(&executable).unwrap(), script);
    assert_eq!(std::fs::read(data.join("restarted.txt")).unwrap(), b"restarted");
}

#[cfg(target_os = "macos")]
const OLD_SCRIPT: &[u8] = b"#!/bin/sh\nprintf old > \"$SWOOP_DATA_DIR/restarted.txt\"\n";
#[cfg(target_os = "macos")]
const NEW_SCRIPT: &[u8] = b"#!/bin/sh\nprintf new > \"$SWOOP_DATA_DIR/restarted.txt\"\n";

#[cfg(target_os = "macos")]
struct HelperFixture {
    _directory: tempfile::TempDir,
    plan_path: std::path::PathBuf,
    ready_path: std::path::PathBuf,
    plan: swoop_updater::InstallPlan,
    parent_lock: std::fs::File,
}
#[cfg(target_os = "macos")]
impl HelperFixture {
    fn new() -> Self {
        use fs2::FileExt;
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let executable = installation(directory.path());
        std::fs::write(&executable, OLD_SCRIPT).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bytes = archive_with_executable(NEW_SCRIPT);
        let archive = directory.path().join("update.zip");
        std::fs::write(&archive, &bytes).unwrap();
        let data = directory.path().join("data");
        std::fs::create_dir_all(data.join(".swoop-control")).unwrap();
        let parent_lock = std::fs::OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(data.join(".swoop-control/instance.lock"))
            .unwrap();
        parent_lock.try_lock_exclusive().unwrap();
        let (plan_path, _, _) = swoop_updater::prepare(&candidate(&bytes), &archive, &executable, &data).unwrap();
        let plan = serde_json::from_slice(&std::fs::read(&plan_path).unwrap()).unwrap();
        let ready_path = plan_path.with_file_name("helper-ready.json");
        Self { _directory: directory, plan_path, ready_path, plan, parent_lock }
    }

    fn spawn(&self) -> std::thread::JoinHandle<swoop_updater::Result<()>> {
        let path = self.plan_path.clone();
        let token = self.plan.token.clone();
        let ready = self.ready_path.clone();
        std::thread::spawn(move || swoop_updater::run_helper_ready(&path, &token, &ready))
    }

    fn wait_ready(&self) {
        wait_until(|| {
            std::fs::read(&self.ready_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|ready| ready["token"] == self.plan.token)
        });
    }

    fn wait_restarted(&self, marker: &[u8]) {
        wait_until(|| std::fs::read(self.plan.data_directory.join("restarted.txt")).is_ok_and(|value| value == marker));
    }

    fn report(&self) -> serde_json::Value {
        let entry = std::fs::read_dir(self.plan_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| entry.file_name().to_string_lossy().starts_with("result-"))
            .unwrap();
        serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap()
    }
}

#[cfg(target_os = "macos")]
fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "helper did not reach the expected state");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
#[cfg(target_os = "macos")]
fn helper_ready_waits_for_parent_lock_then_installs_and_restarts() {
    let fixture = HelperFixture::new();
    let helper = fixture.spawn();
    fixture.wait_ready();
    assert_eq!(std::fs::read(&fixture.plan.executable).unwrap(), OLD_SCRIPT);
    assert!(!fixture.plan.journal_path.exists());
    assert!(!fixture.plan.data_directory.join("restarted.txt").exists());
    assert!(!helper.is_finished());
    fs2::FileExt::unlock(&fixture.parent_lock).unwrap();
    helper.join().unwrap().unwrap();
    fixture.wait_restarted(b"new");
    assert_eq!(std::fs::read(&fixture.plan.executable).unwrap(), NEW_SCRIPT);
    assert_eq!(fixture.report()["installed"], true);
}

#[test]
#[cfg(target_os = "macos")]
fn helper_preflight_failures_never_announce_ready_or_replace_existing_ready() {
    for fault in [
        "token",
        "shape",
        "signature",
        "archive",
        "original",
        "missing-lock",
        "symlink-lock",
        "ready-name",
        "ready-directory",
        "ready-exists",
    ] {
        let mut fixture = HelperFixture::new();
        let mut token = fixture.plan.token.clone();
        let mut ready_path = fixture.ready_path.clone();
        match fault {
            "token" => token = uuid::Uuid::new_v4().to_string(),
            "shape" => fixture.plan.targets[0].name = "other.app".into(),
            "signature" => fixture.plan.candidate.feed.signature = "00".repeat(64),
            "archive" => std::fs::write(&fixture.plan.archive, b"changed archive").unwrap(),
            "original" => std::fs::write(&fixture.plan.executable, b"external edit").unwrap(),
            "missing-lock" => fixture.plan.data_directory = fixture.plan.data_directory.join("missing"),
            "symlink-lock" => {
                let new_data = fixture.plan.data_directory.join("other-data");
                std::fs::create_dir_all(new_data.join(".swoop-control")).unwrap();
                std::os::unix::fs::symlink(
                    fixture.plan.data_directory.join(".swoop-control/instance.lock"),
                    new_data.join(".swoop-control/instance.lock"),
                )
                .unwrap();
                fixture.plan.data_directory = new_data;
            }
            "ready-name" => ready_path = fixture.ready_path.with_file_name("other-ready.json"),
            "ready-directory" => ready_path = fixture.plan.data_directory.join("helper-ready.json"),
            "ready-exists" => std::fs::write(&fixture.ready_path, b"existing marker").unwrap(),
            _ => unreachable!(),
        }
        std::fs::write(&fixture.plan_path, serde_json::to_vec(&fixture.plan).unwrap()).unwrap();
        assert!(swoop_updater::run_helper_ready(&fixture.plan_path, &token, &ready_path).is_err(), "{fault}");
        if fault == "ready-exists" {
            assert_eq!(std::fs::read(&fixture.ready_path).unwrap(), b"existing marker");
        } else {
            assert!(!ready_path.exists(), "{fault}");
            assert!(!fixture.ready_path.exists(), "{fault}");
        }
        assert!(!fixture.plan.journal_path.exists(), "{fault}");
        assert!(!fixture.plan.data_directory.join("restarted.txt").exists(), "{fault}");
        let expected = if fault == "original" { b"external edit".as_slice() } else { OLD_SCRIPT };
        assert_eq!(std::fs::read(&fixture.plan.executable).unwrap(), expected, "{fault}");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn helper_revalidates_after_parent_exit_and_restarts_unchanged_original_on_failure() {
    let fixture = HelperFixture::new();
    let helper = fixture.spawn();
    fixture.wait_ready();
    std::fs::write(&fixture.plan.archive, b"changed while parent was still running").unwrap();
    assert_eq!(std::fs::read(&fixture.plan.executable).unwrap(), OLD_SCRIPT);
    fs2::FileExt::unlock(&fixture.parent_lock).unwrap();
    assert!(helper.join().unwrap().unwrap_err().contains("更新包已改变"));
    fixture.wait_restarted(b"old");
    assert_eq!(std::fs::read(&fixture.plan.executable).unwrap(), OLD_SCRIPT);
    assert!(!fixture.plan.journal_path.exists());
    let report = fixture.report();
    assert_eq!(report["installed"], false);
    assert_eq!(report["original_restored"], true);
}

#[test]
#[cfg(target_os = "macos")]
fn legacy_helper_still_recovers_interrupted_journal_and_restarts_original() {
    let fixture = HelperFixture::new();
    fs2::FileExt::unlock(&fixture.parent_lock).unwrap();
    swoop_updater::apply(&fixture.plan).unwrap();
    let mut journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&fixture.plan.journal_path).unwrap()).unwrap();
    journal["phase"] = "Prepared".into();
    std::fs::write(&fixture.plan.journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert!(swoop_updater::run_helper(&fixture.plan_path, &fixture.plan.token).unwrap_err().contains("已恢复原版本"));
    fixture.wait_restarted(b"old");
    assert_eq!(std::fs::read(&fixture.plan.executable).unwrap(), OLD_SCRIPT);
    assert!(!fixture.ready_path.exists());
    assert_eq!(fixture.report()["original_restored"], true);
}
