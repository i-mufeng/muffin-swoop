<p align="center">
  <img src="assets/brand/swoop/png/swoop-app-256.png" width="128" alt="Swoop logo">
</p>

<h1 align="center">Swoop</h1>

<p align="center"><strong>A fast, efficient, and lightweight download manager — written in Rust.</strong></p>

<p align="center">
  English · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="https://github.com/i-mufeng/muffin-swoop/releases/latest"><img src="https://img.shields.io/github/v/release/i-mufeng/muffin-swoop" alt="GitHub release"></a>
  <a href="https://github.com/i-mufeng/muffin-swoop/actions/workflows/ci.yml"><img src="https://github.com/i-mufeng/muffin-swoop/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/i-mufeng/muffin-swoop" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/rust-1.95%2B-orange" alt="Rust 1.95+">
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows-blue" alt="Platforms: macOS and Windows">
</p>

<p align="center">
  <a href="https://github.com/i-mufeng/muffin-swoop/releases/latest"><strong>Download</strong></a> ·
  <a href="#features"><strong>Features</strong></a> ·
  <a href="#development"><strong>Development</strong></a> ·
  <a href="docs/"><strong>Docs</strong></a>
</p>

<p align="center">
  <img src="assets/screenshots/home-dark.png" alt="Swoop main window — dark theme, English UI">
</p>

Swoop is a native download manager built around a multi-connection download engine. It downloads ordinary files with no extra runtime, takes over downloads from your browser, records streams, and mirrors whole sites — all in one small, fast binary.

## Download

Grab the latest build from [GitHub Releases](https://github.com/i-mufeng/muffin-swoop/releases/latest):

| Platform | Package |
| --- | --- |
| macOS (Apple Silicon) | `macos-arm64` DMG and ZIP |
| Windows x64 | `windows-x86_64` NSIS installer and ZIP |
| Windows ARM64 | `windows-arm64` NSIS installer and ZIP |

- Installs per user by default — no system directories required; a single UAC prompt is only used for system-level steps such as registering the browser extension.
- Every installer and ZIP on the release page has a matching `.sha256` checksum file.
- Windows packages are built natively on Windows and published with the release; they are not Authenticode-signed yet, so SmartScreen may warn on first run. Interactive desktop validation items remain open; see [desktop validation](docs/desktop-validation.md).
- **Signed auto-update** (Ed25519) from the built-in official feed and public key; the only setting is the automatic check (off by default). For per-machine installs under Program Files, use the installer. The Microsoft Store edition uses Store updates. See [updates](docs/updates.md).
- **FFmpeg is only needed for media downloads** (HLS/DASH/MMS) and is not bundled; an installed copy is found automatically (next to Swoop, `PATH`, WinGet, scoop, Chocolatey, common install folders) or can be picked by hand. Ordinary file downloads run entirely on Swoop's own engine.

## Features

### Download engine

- **Multi-connection segmented downloads** — 8 connections by default, adjustable from 1 to 32 per task.
- **Dynamic segment rebalancing** — a connection that finishes early steals half of the largest remaining segment, so a single slow connection never holds the whole file hostage.
- **Resumable HTTP downloads** — per-segment progress is persisted continuously; pause, quit, and continue from the exact byte. Before resuming, Swoop re-validates ETag and file size and restarts cleanly if the remote file changed.
- **Safe in-place writes** — files are pre-allocated and written through `.swoop` temporary files; removing an unfinished task cleans up its partial data. On Windows, finished downloads are marked as coming from the internet (Mark-of-the-Web, can be turned off).
- **Integrity & resilience** — optional SHA-256 verification (a mismatch fails the task and keeps the file); free disk space is checked before starting; `Retry-After` is honoured when a server throttles with 429/503.
- **FTP / FTPS** with the same queues, speed limits, quotas, and name-collision handling as HTTP; pause and retry resume with `REST` after checking size, modification time, and a 64 KiB overlap, and follow the manual or system proxy. See [FTP](docs/ftp.md).

### Media & sites

- **Stream recording** — HLS (including AES-128) and DRM-free DASH, with quality, audio-track, and subtitle selection (TTML/IMSC text and MP4-boxed WebVTT subtitles are converted to WebVTT for on-demand streams); live recording with a duration cap; MMSH/MMST; remux to MP4/MKV via FFmpeg. Configure a cache directory to reuse verified fragments. See [media](crates/media/README.md).
- **Site grabber** — mirrors HTML/CSS/SVG pages, media and subtitle references, and lazy-loaded images with domain/depth/type filters, robots.txt support (including Crawl-delay), optional sitemap discovery, budget limits, and resumable projects. Dynamic pages can be rendered with an isolated Chromium instance. See [grabber](docs/grabber.md).

### Browser integration

For version 0.9.0, update both Swoop and the extension. In **Settings → Integrations**, copy the pairing token, paste it into the extension settings and save. Repeat for each browser profile. Resetting the token revokes previous pairings.

- **Chromium & Firefox extension (MV3)** hands off eligible downloads. Chromium waits at the filename step. Firefox pauses downloads after they start. The browser continues if Swoop cannot take over or you cancel the confirmation dialog. See [protocol & security](docs/browser-extension.md).
  Edge users can install it in one click from the [Edge Add-ons store](https://microsoftedge.microsoft.com/addons/detail/swoop/ecoapkmgaijhekboiplkojnpefddffkh); other Chromium-based browsers (360 Extreme/Secure, QQ, etc.) can drag the `.crx` from Releases onto the extensions page (360 Secure: `se://extensions/`; 360 Extreme: `chrome://myextensions/`).
- **Passive media detection** records video/audio candidates on the page for you to pick; nothing downloads automatically.
- A **pairing token** guards the local bridge; include/exclude takeover by file extension, Alt/Option-click leaves a download to the browser, and a task whose link expired (403/410) can be refreshed from the browser.
- **aria2-compatible RPC** (off by default, 127.0.0.1 only) lets tools that send downloads to aria2 hand them to Swoop instead. See [aria2 RPC](docs/aria2-rpc.md).
- Right-click any link, image, or video to send it to Swoop; the popup lists all links on the current page.

### Organization & control

- **Named queues with a scheduler** — per-queue concurrency, task order, start/stop times, and periodic schedules, all persisted across restarts.
- **Categories** route files by extension or domain into the right folder (on for new installs); a link added without a file name is filed again once the server reveals the real name.
- **Batch tools** — numeric/alphabetic URL ranges with dedup preview, text and shortcut-file import, native drag & drop of links and files, multi-select operations, and link export.
- **Speed limits** — token-bucket limiting, globally and per task, adjustable while running; download quotas shared per period.
- **Network policy** — connect/read/total timeouts, retries with backoff, manual or system HTTP(S)/SOCKS proxies with authentication, and per-site credentials (Basic, Digest, NTLM, Negotiate; session, account, or OS credential store). See [site auth](docs/site-auth.md) and [proxy auth](docs/proxy-auth.md).
- **Name collisions** — ask, overwrite, auto-rename, or cancel; overwrites are staged and only swapped in on success. See [file conflicts](docs/file-conflicts.md).

### Experience

- **Native UI** (egui + wgpu) with dark and light themes, card/table layouts, customizable columns and toolbar, and Simplified Chinese / English (a new install follows the system language).
- **Detail panel** slides out per task: live speed graph (average/peak), resume support, and per-segment progress.
- **Menu bar / tray presence** — close the window and downloads keep running; the menu and the Windows tray tooltip show total speed, and a left click on the Windows tray icon brings the window back.
- **System notifications** for completion and failure (configurable, off when the window is focused), plus optional sound.
- **Completion actions** — scan, open file/folder, or a countdown to quit/shut down after everything finishes. See [completion actions](docs/completion-actions.md).
- **Single instance & CLI** — rerunning Swoop hands off to the existing window; `swoop-cli` manages files (with request headers, cookies, referer, and user agent), media, grabber projects, and queues from a terminal, and `swoop-cli exit` quits the app. Global options go before the command. See [CLI](docs/cli.md).
- **Embedded CJK font subset** (~1.5 MB) so Chinese text renders identically on any system. See [font notice](assets/fonts/NOTICE.md).

## Project structure

```
crates/core     swoop-core      Download engine (pure library, no UI dependencies)
crates/app      swoop-app       egui desktop app + swoop-cli console
crates/media    swoop-media     HLS/DASH/MMS inspection and cancellable FFmpeg downloads
crates/grabber  swoop-grabber   Resumable site grabbing and offline mirroring
crates/ftp      swoop-ftp       Cancellable FTP/FTPS transport
crates/updater  swoop-updater   Signed updates, install, and recovery
crates/i18n     swoop-i18n      Desktop language resources (compile-time checked)
extension/      Chromium / Firefox MV3 extension (TypeScript + esbuild)
crates/browser-bridge  Browser detection & extension install strategies (policy table: crates/browser-bridge/browsers.toml)
docs/           Design and validation docs
assets/         Brand assets, screenshots, embedded font subsets
scripts/        Packaging, installer, and font-subset tooling
```

## Development

Requires **Rust 1.95+** (eframe/egui 0.36 minimum).

```bash
cargo run -p swoop-app --locked

# Install FTP test dependencies in a virtual environment
python3 -m venv target/ftp-fixture-venv
export SWOOP_FTP_TEST_PYTHON="$PWD/target/ftp-fixture-venv/bin/python"
"$SWOOP_FTP_TEST_PYTHON" -m pip install -r crates/ftp/tests/requirements.txt
cargo test --workspace --all-targets --locked
```

Useful switches when working on the UI (Windows: use `set` instead of `env` prefix):

```bash
SWOOP_DEMO=1 cargo run -p swoop-app                        # seed 8 fake tasks covering every state
SWOOP_THEME=light cargo run -p swoop-app                   # start in light theme
SWOOP_DATA_DIR=tmp/manual-check cargo run -p swoop-app     # isolated database for manual testing
scripts/screenshot.sh home dark out.png                    # capture any screen, then exit (demo data, temp dir)
```

Browser extension:

```bash
cd extension
npm install
npm run build       # Chromium -> dist/, Firefox -> dist-firefox/
npm test            # unit tests for pure functions
npm run package     # store-ready zips under target/packages/ (with .sha256)
```

Without the git-ignored `extension/dist.pem`, packaging signs the `.crx` with a throwaway key (random extension ID) that is only fit for testing; release packaging passes `--require-key` and fails without the real key.

CI runs tests and packaging on macOS and Windows for every push and pull request. Passing local fixture tests does **not** mean every website, media format, or enterprise environment is compatible — the [feature matrix](docs/idm-parity.md) records what is implemented and how it was validated.

## Configuration

The desktop app saves settings and tasks in a SQLite database (WAL) in the current user’s application data directory by default. You can override this directory with `SWOOP_DATA_DIR`. See [configuration](docs/configuration.md) for defaults and when changes take effect.

| Setting | Default | When it takes effect |
| --- | --- | --- |
| Connections per task | 8 (1–32) | New tasks and resumes; running connections are untouched |
| Interface language | System language on first run | Immediately |
| Categories | On for new installs | New tasks |
| Mark downloads as from the internet (Windows) | On | Downloads finished afterwards |
| Completion / failure notifications | On | Future events; pauses never notify |
| Notification timing | Background only | Optionally "always" |
| Notification sound | Off | Future system notifications |
| Post-download scan / open / dialog | Off | Future completed downloads |
| Quit / shut down when all done | Off (30 s countdown, cancellable) | After every job succeeds |

## Privacy notes

- Keep the data directory private. While the app is running, `.swoop-control/locator.json` contains the local control port and a temporary token.
- For resume and link refresh, file tasks may store request headers (including cookies) and the source page URL in plaintext. The local database also contains the pairing token and any configured RPC secret. See [Privacy](PRIVACY.md).
- System notifications omit error details.
- Passwords entered in site or proxy settings can stay in memory or be saved to the OS credential store. The database may retain the username and credential reference.

## Contributing

Issues and pull requests are welcome. Before opening a PR:

```bash
cargo fmt --all -- --check
cargo test --workspace --all-targets --locked
cargo test --workspace --doc --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cd extension && npm test && npm run typecheck
```

## License

[MIT](LICENSE)
