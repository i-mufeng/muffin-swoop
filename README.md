<p align="center">
  <img src="assets/brand/swoop/png/swoop-app-256.png" width="128" alt="Swoop logo">
</p>

<h1 align="center">Swoop</h1>

<p align="center"><strong>A native download manager for Windows and macOS, built with Rust and egui.</strong></p>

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
  <a href="https://swoop.muffin.xin/">Website</a> ·
  <a href="#download"><strong>Download</strong></a> ·
  <a href="#features">Features</a> ·
  <a href="#development">Build from source</a> ·
  <a href="https://github.com/i-mufeng/muffin-swoop/issues">Report an issue</a>
</p>

Pause a large download and resume it after restarting Swoop when the server supports byte ranges. Schedule a batch for later, limit its speed, or watch individual segments in the desktop app. Paste a link to get started. Ordinary downloads need no browser extension or extra runtime.

## Download

| Platform | [v0.8.2 desktop builds](https://github.com/i-mufeng/muffin-swoop/releases/tag/v0.8.2) | Installation notes |
| --- | --- | --- |
| Windows x64 | [ZIP](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-windows-x86_64-release.zip) · [Installer](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-windows-x86_64-release-setup.exe) | The installer [attempts to register browser extensions](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/scripts/windows-installer/installer.nsi#L598-L606) and may request administrator access. Choose the ZIP to skip the installer. |
| macOS on Apple Silicon | [DMG](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-macos-arm64-release.dmg) · [ZIP](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-macos-arm64-release.zip) | Requires an Apple Silicon Mac. |

The Windows installer lacks Authenticode signing. The Mac builds lack Developer ID signing and notarization. See [release notes, extensions and SHA-256 checksums](https://github.com/i-mufeng/muffin-swoop/releases/tag/v0.8.2) or [check for a newer release](https://github.com/i-mufeng/muffin-swoop/releases/latest). Media downloads require a separate installation of FFmpeg.

<p align="center">
  <img src="website/public/shots/home-dark-en.png" alt="Swoop with sample downloads, individual progress bars and a speed graph">
  <br><sub>Sample tasks · <a href="website/public/shots/home-light-en.png">Light theme</a></sub>
</p>

### What happens when you choose Overwrite?

Swoop stages the new download in the same directory. Pause the transfer and the original is still readable. Before replacing it, Swoop checks that the download succeeded and the original is unchanged. If you edit the file during the download, Swoop preserves your edit and stops the replacement.

Try this with a disposable file in an empty folder. Add a download with the same name, choose **Overwrite** for this task, then pause and inspect the original before continuing. See the [implementation notes](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/docs/file-conflicts.md) and [reproducible tests](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/crates/core/tests/local_server.rs#L1457-L1577).

## Features

> **Version guide** · The sections below describe the development branch. For the released app, see the [v0.8.2 guide](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/README.md). Windows ARM64 builds, browser-based link refresh, extension pairing, local aria2 RPC and expected SHA-256 checks are part of [0.9.0 development](https://github.com/i-mufeng/muffin-swoop/blob/main/docs/releases/v0.9.0.md).

### Updates

- **Signed auto-update** (Ed25519) from the built-in official feed and public key; the only setting is the automatic check (off by default). For per-machine installs under Program Files, use the installer. The Microsoft Store edition uses Store updates. See [updates](docs/updates.md).

### Download engine

- **Multi-connection segmented downloads** — 8 connections by default, adjustable from 1 to 32 per task.
- **Dynamic segment rebalancing** — an idle worker can split the largest remaining range in half when both parts are large enough.
- **Resumable HTTP downloads** — per-segment progress is persisted continuously; pause, quit, and continue from the exact byte. Before resuming, Swoop re-validates ETag and file size and restarts cleanly if the remote file changed.
- **Safe in-place writes** — files are pre-allocated and written through `.swoop` temporary files; removing an unfinished task cleans up its partial data. On Windows, finished downloads are marked as coming from the internet (Mark-of-the-Web, can be turned off).
- **Integrity & resilience** — optional SHA-256 verification (a mismatch fails the task and keeps the file); free disk space is checked before starting; `Retry-After` is honoured when a server throttles with 429/503.
- **FTP / FTPS** with the same queues, speed limits, quotas, and name-collision handling as HTTP; pause and retry resume with `REST` after checking size, modification time, and a 64 KiB overlap, and follow the manual or system proxy. See [FTP](docs/ftp.md).

### Media & sites

- **Stream recording** — HLS (including AES-128) and DRM-free DASH, with quality, audio-track, and subtitle selection (TTML/IMSC text and MP4-boxed WebVTT subtitles are converted to WebVTT for on-demand streams); live recording with a duration cap; MMSH/MMST; remux to MP4/MKV via FFmpeg. Configure a cache directory to reuse verified fragments. See [media](crates/media/README.md).
- **Site grabber** — mirrors HTML/CSS/SVG pages, media and subtitle references, and lazy-loaded images with domain/depth/type filters, robots.txt support (including Crawl-delay), optional sitemap discovery, budget limits, and resumable projects. Dynamic pages can be rendered with an isolated Chromium instance. See [grabber](docs/grabber.md).

### Browser integration

Run Swoop on the same device and enable **Settings → Integrations → Browser integration**. The extension connects automatically when both ports match (default `51230`). No key is required.

- **Chromium & Firefox extension (MV3)** hands off eligible downloads. Chromium waits at the filename step. Firefox pauses downloads after they start. The browser continues if Swoop cannot take over or you cancel the confirmation dialog. See [protocol & security](docs/browser-extension.md).
  Edge users can install it in one click from the [Edge Add-ons store](https://microsoftedge.microsoft.com/addons/detail/swoop/ecoapkmgaijhekboiplkojnpefddffkh); other Chromium-based browsers (360 Extreme/Secure, QQ, etc.) can drag the `.crx` from Releases onto the extensions page (360 Secure: `se://extensions/`; 360 Extreme: `chrome://myextensions/`).
- **Passive media detection** records video/audio candidates on the page for you to pick; nothing downloads automatically.
- **Download rules** let you include or exclude file extensions. Alt/Option-click keeps a download in your browser. You can also refresh an expired link (403/410) from the browser.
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
- The browser bridge listens only on `127.0.0.1`. While it is enabled, other local programs can submit downloads and read the file name, size and full source page URL of tasks awaiting a link refresh.
- For resume and link refresh, file tasks may store request headers (including cookies) and the source page URL in plaintext. The local database also contains any configured RPC secret. See [Privacy](PRIVACY.md).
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
