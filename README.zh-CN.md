<p align="center">
  <img src="assets/brand/swoop/png/swoop-app-256.png" width="128" alt="Swoop logo">
</p>

<h1 align="center">Swoop</h1>

<p align="center"><strong>用 Rust 和 egui 编写的 Windows 与 macOS 原生下载管理器。</strong></p>

<p align="center">
  <a href="README.md">English</a> · 简体中文
</p>

<p align="center">
  <a href="https://github.com/i-mufeng/muffin-swoop/releases/latest"><img src="https://img.shields.io/github/v/release/i-mufeng/muffin-swoop" alt="GitHub release"></a>
  <a href="https://github.com/i-mufeng/muffin-swoop/actions/workflows/ci.yml"><img src="https://github.com/i-mufeng/muffin-swoop/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/i-mufeng/muffin-swoop" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/rust-1.95%2B-orange" alt="Rust 1.95+">
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows-blue" alt="Platforms: macOS and Windows">
</p>

<p align="center">
  <a href="https://swoop.muffin.xin/">官网</a> ·
  <a href="#下载"><strong>下载</strong></a> ·
  <a href="#功能">功能</a> ·
  <a href="#开发">从源码构建</a> ·
  <a href="https://github.com/i-mufeng/muffin-swoop/issues">反馈问题</a>
</p>

下载大文件时可以先暂停，重启 Swoop 后在服务器支持分段请求的情况下继续下载。你也可以把一批任务排到夜间，设置限速，查看每个分段的实时进度。普通文件粘贴链接就能下载，无需浏览器扩展或额外运行时。

## 下载

| 平台 | [v0.8.2 桌面版](https://github.com/i-mufeng/muffin-swoop/releases/tag/v0.8.2) | 安装说明 |
| --- | --- | --- |
| Windows x64 | [ZIP 压缩包](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-windows-x86_64-release.zip) · [安装程序](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-windows-x86_64-release-setup.exe) | 安装程序会[尝试登记浏览器扩展](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/scripts/windows-installer/installer.nsi#L598-L606)，可能请求管理员权限。想跳过安装流程可选 ZIP。 |
| macOS（Apple Silicon） | [DMG](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-macos-arm64-release.dmg) · [ZIP 压缩包](https://github.com/i-mufeng/muffin-swoop/releases/download/v0.8.2/Swoop-0.8.2-macos-arm64-release.zip) | 适用于搭载 Apple 芯片的 Mac。 |

Windows 安装程序尚未进行 Authenticode 签名，Mac 构建尚未进行 Developer ID 签名和公证。可查看[发布说明、扩展和 SHA-256 校验文件](https://github.com/i-mufeng/muffin-swoop/releases/tag/v0.8.2)或[检查新版](https://github.com/i-mufeng/muffin-swoop/releases/latest)。媒体下载需要另行安装 FFmpeg。

<p align="center">
  <img src="website/public/shots/home-dark-zh.png" alt="Swoop 中文界面，展示示例下载任务、分段进度和速度曲线">
  <br><sub>演示数据 · <a href="website/public/shots/home-light-zh.png">查看浅色主题</a></sub>
</p>

### 选了覆盖，旧文件什么时候会被替换？

Swoop 先把新文件下载到同一目录的暂存位置。中途暂停时，旧文件仍然可读。只有下载成功、确认原件未变后，程序才会替换它。如果你在下载期间编辑了旧文件，程序会保留改动，停止替换。

可以在空目录放一个可丢弃的样例文件，添加同名下载，仅对本次任务选择**覆盖**。暂停后检查旧文件，再继续下载。参见[同名处理说明](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/docs/file-conflicts.md)和[可复现的测试](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/crates/core/tests/local_server.rs#L1457-L1577)。

## 功能

> **版本说明** · 下文介绍开发分支。使用已发布的客户端请参考 [v0.8.2 指南](https://github.com/i-mufeng/muffin-swoop/blob/v0.8.2/README.zh-CN.md)。Windows ARM64 构建、从浏览器刷新过期链接、扩展配对、本机 aria2 RPC 和自填 SHA-256 校验值属于 [0.9.0 开发内容](https://github.com/i-mufeng/muffin-swoop/blob/main/docs/releases/v0.9.0.md)。

### 版本更新

- 内置**签名自动更新**（Ed25519），使用内置的官方更新源与公钥，设置里只有「自动更新」开关（默认关闭）；装在 Program Files 的按机器安装请用安装包覆盖升级。Microsoft Store 版通过商店更新。见 [更新说明](docs/updates.md)。

### 下载引擎

- **多连接分段下载**——默认 8 连接，每任务可调 1–32。
- **动态分段再平衡**——空闲连接可以分担剩余字节最多的区段，拆分后的两段都要达到最小长度。
- **HTTP 断点续传**——按区段持续落盘进度；暂停、退出后从断点继续。续传前重新校验 ETag 与文件大小，远端文件变化则完整重下。
- **安全的原地写入**——文件预分配，经 `.swoop` 临时文件写入；移除未完成任务自动清理部分数据。Windows 上下载完成的文件会标记为来自互联网（Mark-of-the-Web，可关闭）。
- **完整性与容错**——可选 SHA-256 校验（不符则失败并保留文件）；开始前检查磁盘空间；服务器限流（429/503）时按 `Retry-After` 等待。
- **FTP / FTPS** 与 HTTP 共用队列、限速、配额与同名处理；暂停和重试按 `REST` 续传，先校验大小、修改时间与 64 KiB 重叠字节，并跟随手动或系统代理。见 [FTP 说明](docs/ftp.md)。

### 媒体与站点

- **流媒体录制**——HLS（含 AES-128）与无 DRM 的 DASH，可选清晰度、音轨与字幕（点播的 TTML/IMSC 文本字幕和 MP4 封装的 WebVTT 会转成 WebVTT）；带时长上限的直播录制；MMSH/MMST；经 FFmpeg 转封装为 MP4/MKV。配置缓存目录后，可复用校验过的分片。见 [媒体说明](crates/media/README.md)。
- **站点抓取**——镜像 HTML/CSS/SVG 页面、媒体与字幕引用、懒加载图片；支持域名/深度/类型过滤、robots.txt（含 Crawl-delay）、可选的站点地图发现、预算限制与可恢复项目。动态页面可用隔离的 Chromium 实例渲染。见 [抓取说明](docs/grabber.md)。

### 浏览器集成

在同一台设备上运行 Swoop，开启「设置 → 集成 → 浏览器集成」。桌面端与扩展端口一致（默认 `51230`）即可自动连接，无需密钥。

- **Chromium 与 Firefox 扩展（MV3）**会接管符合规则的下载。Chromium 在确定文件名时等待交接，Firefox 在下载开始后暂停下载并尝试交接。Swoop 无法接管或你在确认对话框里取消时，浏览器会继续下载。见 [协议与安全](docs/browser-extension.md)。
  Edge 用户可从 [Edge 加载项商店一键安装](https://microsoftedge.microsoft.com/addons/detail/swoop/ecoapkmgaijhekboiplkojnpefddffkh)；360 极速/安全、QQ 等国产 Chromium 浏览器可将 Releases 中的 `.crx` 拖入扩展管理页安装（360 安全浏览器用 `se://extensions/`，360 极速用 `chrome://myextensions/`）。
- **被动媒体检测**记录页面上的音视频候选供你选择；不会自动开始下载。
- **接管规则**可按扩展名包含或排除文件。按住 Alt（macOS 为 Option）点击可将下载留给浏览器。链接过期（403/410）的任务可从浏览器刷新地址继续。
- **aria2 RPC 兼容接口**（默认关闭，仅 127.0.0.1）——网盘直链下载助手、Aria2 Explorer 等工具可直接投递任务。见 [aria2 RPC 说明](docs/aria2-rpc.md)。
- 右键任意链接、图片、视频即可发送到 Swoop；扩展弹窗可列出当前页全部链接。

### 组织与控制

- **命名队列与计划**——每队列并发、任务顺序、启动/停止时间与周期调度，重启后全部保留。
- **分类**按扩展名或域名把文件归入对应目录（新装默认开启）；没有文件名的链接在服务器给出真实文件名后再归类一次。
- **批量工具**——数字/字母 URL 范围展开与去重预览、文本与快捷方式文件导入、原生拖放链接与文件、多选操作、链接导出。
- **限速**——令牌桶算法，全局与每任务独立，运行中可调；按周期共享下载配额。
- **网络策略**——连接/读取/总时长超时、重试与退避、手动或系统 HTTP(S)/SOCKS 代理及认证、按站点凭据（Basic、Digest、NTLM、Negotiate；会话、账户或系统凭据库）。见 [站点认证](docs/site-auth.md) 与 [代理认证](docs/proxy-auth.md)。
- **同名冲突**——询问、覆盖、自动重命名或取消；覆盖采用暂存机制，成功后才替换。见 [同名处理](docs/file-conflicts.md)。

### 使用体验

- **原生 UI**（egui + wgpu），深/浅主题，卡片/表格布局，可自定义列与工具栏，简体中文 / English（新装时跟随系统语言）。
- **详情面板**右滑展开：实时速度曲线（平均/峰值）、续传支持、各区段进度。
- **菜单栏 / 托盘驻留**——关闭窗口下载继续；菜单和托盘悬停提示显示总速度，Windows 上左键单击托盘图标即可调出窗口。
- **系统通知**完成与失败事件可分别开关（前台聚焦时不打扰），声音可选。
- **完成后动作**——扫描、打开文件/目录，或全部完成后倒计时退出/关机。见 [动作说明](docs/completion-actions.md)。
- **单实例与 CLI**——重复启动交给已有窗口；`swoop-cli` 在终端管理文件（可带请求头、Cookie、Referer、User-Agent）、媒体、抓取项目与队列，`swoop-cli exit` 让桌面应用退出；全局选项写在命令之前。见 [命令行说明](docs/cli.md)。
- **内嵌 CJK 字体子集**（约 1.5 MB），中文在任何系统上渲染一致。见 [字体声明](assets/fonts/NOTICE.md)。

## 项目结构

```
crates/core     swoop-core      下载引擎（纯库，无 UI 依赖）
crates/app      swoop-app       egui 桌面应用 + swoop-cli 控制台
crates/media    swoop-media     HLS/DASH/MMS 检查与可取消的 FFmpeg 下载
crates/grabber  swoop-grabber   可恢复站点抓取与离线镜像
crates/ftp      swoop-ftp       可取消的 FTP/FTPS 传输
crates/updater  swoop-updater   签名更新、安装与恢复
crates/i18n     swoop-i18n      桌面语言资源（编译期检查）
extension/      Chromium / Firefox MV3 扩展（TypeScript + esbuild）
crates/browser-bridge  浏览器识别与扩展安装策略（策略表：crates/browser-bridge/browsers.toml）
docs/           设计与验收文档
assets/         品牌资源、截图、内嵌字体子集
scripts/        打包、安装包与字体子集工具
```

## 开发

需要 **Rust 1.95+**（eframe/egui 0.36 的最低要求）。

```bash
cargo run -p swoop-app --locked

# 在虚拟环境中安装 FTP 测试依赖
python3 -m venv target/ftp-fixture-venv
export SWOOP_FTP_TEST_PYTHON="$PWD/target/ftp-fixture-venv/bin/python"
"$SWOOP_FTP_TEST_PYTHON" -m pip install -r crates/ftp/tests/requirements.txt
cargo test --workspace --all-targets --locked
```

调试界面的常用开关（Windows 用 `set` 设置环境变量）：

```bash
SWOOP_DEMO=1 cargo run -p swoop-app                        # 混入 8 条覆盖所有状态的假任务
SWOOP_LANG=en-US cargo run -p swoop-app                    # 本次运行强制英文界面，不写回设置
SWOOP_THEME=light cargo run -p swoop-app                   # 以浅色主题启动
SWOOP_DATA_DIR=tmp/manual-check cargo run -p swoop-app     # 独立数据库，便于手工验收
scripts/screenshot.sh home dark out.png                    # 截取任意界面后退出（演示数据、临时目录）
```

浏览器扩展：

```bash
cd extension
npm install
npm run build       # Chromium -> dist/，Firefox -> dist-firefox/
npm test            # 纯函数单元测试
npm run package     # 产出商店包 zip 到 target/packages/（附 .sha256）
```

没有未入库的 `extension/dist.pem` 时，打包会用一次性密钥签名 `.crx`（扩展 ID 随机），只能用于测试；发布打包带 `--require-key`，缺少正式密钥直接失败。

每次推送与 Pull Request 都会在 macOS 和 Windows 上运行测试与打包。通过本地夹具测试**不代表**所有网站、媒体格式或企业环境都兼容——已实现项与验收范围逐项记录在 [功能矩阵](docs/idm-parity.md)。

## 配置

桌面端默认在当前用户的应用数据目录下用 SQLite 数据库（WAL）保存设置和任务。可通过 `SWOOP_DATA_DIR` 指定其他目录。默认值与生效时间见[配置说明](docs/configuration.md)。

| 设置 | 默认值 | 生效时机 |
| --- | --- | --- |
| 每任务连接数 | 8（1–32 可调） | 新任务与继续时；运行中的连接数不变 |
| 界面语言 | 新装时跟随系统语言 | 立即 |
| 分类 | 新装开启 | 新任务 |
| 标记文件来自互联网（Windows） | 开 | 之后完成的下载 |
| 完成 / 失败通知 | 开 | 后续事件；暂停不提醒 |
| 通知时机 | 仅后台 | 可选「始终」 |
| 通知声音 | 关 | 后续系统通知 |
| 完成后扫描 / 打开 / 弹窗 | 关 | 后续完成的下载 |
| 全部完成后退出 / 关机 | 关（倒计时 30 秒，可取消） | 所有任务成功后 |

## 隐私说明

- 请妥善保管数据目录。应用运行时，`.swoop-control/locator.json` 含本机控制端口和临时令牌。
- 浏览器桥接只监听 `127.0.0.1`。开启后，其他本机程序也能提交下载，并读取待刷新任务的文件名、大小和完整来源页 URL。
- 为支持续传和刷新地址，普通文件任务可能在本地数据库中明文保存请求头（含 Cookie）与来源页 URL。数据库还保存已设置的 RPC 密钥，详见[隐私说明](PRIVACY.md)。
- 系统通知不显示错误详情。
- 在站点或代理设置输入的密码可仅保留在内存中，也可保存到系统凭据库。数据库可能保留用户名和凭据引用。

## 参与贡献

欢迎 Issue 与 Pull Request。提交 PR 前请确保：

```bash
cargo fmt --all -- --check
cargo test --workspace --all-targets --locked
cargo test --workspace --doc --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cd extension && npm test && npm run typecheck
```

## 许可证

[MIT](LICENSE)
