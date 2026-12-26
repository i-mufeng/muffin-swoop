# 施工单（2026-12）

依据 2026-12-01 的方向调研：功能已覆盖 [IDM 对标矩阵](idm-parity.md)，增长瓶颈在安装门槛、实机验证与可发现性。
按批次推进，同一批内的单子互不依赖、可并行；每单完成后在本文件勾选并附证据（命令输出、提交号、实测数据）。

通用要求：遵守 `CLAUDE.md` 的边界与约定；新行为先写测试；`cargo test --workspace --all-targets --locked` 与 `cargo clippy --workspace --all-targets --locked -- -D warnings` 通过；界面改动用 `scripts/screenshot.sh` 查看；不顺手重构无关代码。

## 进度（2026-12-12）

`main` 已合入 0.9.0 集成版本 `dff8b07`，供 Windows 验收，尚未打标签或正式发布。该版本包含原主线 `3c1a74e` 和本地发布分支 `742d5b1`，补入 SHA-256 界面、浏览器配对与规则、原任务刷新，并保留主线的媒体、FTP、重定向和 aria2 兼容行为。下表区分实现、实测和需要外部环境的验收。后文保留各单立项时的需求和历史记录。

| 单号 | 进度 | 证据与余项 |
| --- | --- | --- |
| WO-01 | 已修复连接复用，提速待验证 | `7c60ebf` 的下载客户端固定走 HTTP/1.1。此前在 dl.google.com 的 8 分段下载中，TCP 连接从 1 条变为 8 条。本地 TLS + ALPN 测试覆盖连接数。外网约 1–2 MiB/s，尚需在不同 CDN 和更高带宽下比较吞吐。 |
| WO-02 | 已实现 | `Retry-After` 解析秒数和 HTTP 日期。服务器指定的等待单独限制在 300 秒，普通退避仍受默认 9.6 秒上限约束。原端到端记录为 2.04 秒。 |
| WO-03 | 已实现 | 按已知文件的剩余字节检查空间。`6b8bd45` 补齐中英文错误消息和取整测试。 |
| WO-04 | 已集成 | `e3f8a22` 合入新建下载、属性、详情及 CLI。`10c5021` 覆盖同名文件和同步更新前校验，不符时保留原件，另存 `.sha256-mismatch`。 |
| WO-05 | 已实现 | 分段写入与 `sync_all` 通过 `blocking_io` 执行。单工作线程测试覆盖写盘阻塞时的计时任务推进。 |
| WO-06 | 待 Windows 认证 | `d309fc9` 移除 MSIX 的 `unvirtualizedResources`，扩展由用户主动安装。待 [WACK 和干净账户验证](msstore.md)。 |
| WO-07 | 待远端运行 | `b03d51c` 合入[标签发布工作流](../.github/workflows/release.yml)。`45e1f4f` 兼容 macOS 自带 Bash 和 BSD 工具。离线模拟发布已通过，尚未生成远端草稿。 |
| WO-08 | 待正式包 | `a818b3a` 提供 [winget](../packaging/winget/) 和 [Scoop](../packaging/scoop/) 清单，目前指向 0.8.2。待正式地址、哈希、安装和卸载测试。 |
| WO-09 | 待签名与送审 | [商店文案](store-listing.md)与[隐私说明](../PRIVACY.md)已更新。`710d7b9` 修正 CRX3 签名头。临时密钥 CRX、未签名 XPI 只能用于验证。 |
| WO-10 | 待决定 | macOS Developer ID 签名与公证需先确定开发者账号。 |
| WO-11/13 | 已集成，部分实测 | `1cbbdca` 合入令牌配对、重置撤回、扩展名规则及 Alt/Option 绕过。`a5c661c` 让 Chromium 的探测和询问共用剩余时间，超时交回浏览器。[协议与验证](browser-extension.md)。 |
| WO-12 | 已集成并实测 | `bb6b974` 合入[本机 aria2 RPC](aria2-rpc.md)，默认关闭。`0cd808a` 用独立进程验证密钥、提交、状态查询和文件内容。 |
| WO-14 | 已集成 | 403/410 后按文件名、大小、来源页匹配，确认后更新原任务。仅强 ETag、大小和 Range 支持均满足时续传。原分支实测见下，集成版仍需双浏览器刷新联测。 |
| WO-15/16 | 设计待评审 | `e94020f` 提供 [BT/磁力](design/bittorrent.md) 和 [yt-dlp](design/yt-dlp.md) 方案，尚未实施。 |
| WO-17 | 已迁移到版本 2 | `PRAGMA user_version = 2`，新增 `browser_source`。测试覆盖从版本 1 升级时保留分类和校验值，以及拒绝且不改写更高版本库。 |
| WO-18 | 暂缓 | 此前 5,000 个任务的 `snapshot()` 每次 0.47 ms，按原计划保留当前实现。 |
| WO-19 | 0.9.0 后再做 | `8eb3c9a` 推迟平台代码整理，届时按最新托盘、通知和启动行为重新验证。 |

### 本轮验证

- 在 `02b7907` 和格式整理后的 `f71c991` 上分别执行 `cargo test --workspace --all-targets --locked --no-fail-fast`，745 项通过，0 失败，25 项默认忽略。`cargo clippy --workspace --all-targets --locked -- -D warnings` 和 `cargo test --workspace --doc --locked` 均成功。使用 [README](../README.zh-CN.md#开发) 的 `SWOOP_FTP_TEST_PYTHON` 和仅对测试进程生效的 `NO_PROXY=127.0.0.1,localhost,::1`、`no_proxy=127.0.0.1,localhost,::1`，避免系统代理转发本地请求。
- 单独运行默认忽略项中的 21 项，真实 Chromium 抓取 3 项和真实 FFmpeg 媒体 18 项通过。其余 4 项涉及系统通知、DMG 弹出后移到废纸篓、实际发行 ZIP 安装和在线官方更新源，本轮未执行。
- Homebrew FFmpeg 9.0.2 缺少 DASH 解复用器，最初有 8 项媒体测试无法通过。核对[媒体验证记录](../crates/media/README.md)中的源码 SHA-256 后，在 `target/media-tools/` 单独编译 FFmpeg 9.0.1，指定 `FFMPEG_BINARY` 后通过。系统默认程序未替换。
- `02b7907` 修复抓取任务延迟唤醒后同源请求间隔缩短、共享文件描述符导致项目锁未及时释放的问题。新增用例在修复前分别复现，修复后 17 项单元测试和 28 项 HTTP 集成测试通过，后者并行复跑 3 轮均通过。
- 使用桌面测试库的副本模拟版本 1，移除 `browser_source` 列并重设版本。用真实应用启动、从 CLI 确认 6 个任务、正常退出后检查版本为 2，SQLite 完整性检查通过。任务 ID、状态、目录、文件名、SHA-256、分类路径、已下载字节和请求头均与升级前一致。
- macOS 上用隔离数据目录验证了未配对返回 401、已过期的提交返回 409 且没有任务、文件分类、CLI 校验、RPC 下载及 FTP 同名覆盖失败时保护原件。HTTP 样本 1,048,595 字节，FTP 样本 1,048,576 字节。
- Chrome for Testing 153.0.8010.12 加载 0.9.0 扩展，配对本地桌面进程。静默接手时桌面任务 1 个，浏览器记录 0 条。询问超时后桌面任务 0 个，浏览器完整保存 524,288 字节。两端文件 SHA-256 均为 `0d57ce7e6f299b77f1aa75b8b0198aaaa910b6fd2ea09bfc4a5fcc4d2023f5d2`。
- 扩展类型检查及 126 项测试通过。两种浏览器构建、打包和四份 SHA-256 清单复核通过。CRX3 测试独立解码、验签并拒绝篡改。
- 使用 `scripts/screenshot.sh` 查看中文浅色和英文深色的集成设置、校验失败详情及地址刷新确认框，另检查了中文 SHA-256 新建下载和 403 刷新入口。`6ec9368` 修复了英文界面仍显示中文 HTTP 状态和校验错误的问题。
- `/bin/bash scripts/test-publish-upyun.sh` 已通过。测试使用模拟凭据及命令，没有对外上传。
- 与本地发布分支比较，改动的 Rust 文件仍有 22 处原有格式差异。已检查本轮新增和修改的代码，保留不相关的旧格式。

### 下一步验收

当前浏览器桥接已取消配对要求。上方实测和下方 WO-11 记录的是当时的集成版本，现行行为见[浏览器桥接协议](browser-extension.md)。

1. 用正式旧版创建独立的测试库，再用候选发布包验证升级。请在升级前退出应用并备份完整数据目录，便于回退。升级桌面与扩展后，检查浏览器集成已开启、两端端口一致且扩展自动连接。
2. 在 Firefox 和 Windows 上复测接管、关闭桥接后的回退、重定向与登录态，在两种浏览器验证刷新旧任务。按[桌面验收清单](desktop-validation.md)完成 Windows 安装、卸载、更新和 MSIX 认证检查。
3. 经确认后运行远端标签工作流，核对三平台包和固定扩展签名。用正式 URL 和哈希更新分发清单，送审前复核数据披露及隐私窗口行为。

## 第一批：引擎卖点与低成本补强

### WO-01 HTTP/2 下多连接是否失效（先实测，再修）

- 背景：reqwest 已启用 `http2` 特性，`NetworkRuntime` 只持有一个 `Client`（`crates/core/src/network.rs:173`），未设 `http1_only`。对支持 h2 的 CDN，同一任务的各分段可能被复用到同一条 TCP 连接，多连接加速失效。本地夹具只跑 HTTP/1.1，测不出来。
- 实测：选 2–3 个支持 h2 的公开大文件（不同 CDN），分别以 1 / 8 连接下载，记录协商协议、实际 TCP 连接数（`lsof -nP -iTCP` 或 `nettop`）与平均速度。
- 若确认：分段下载请求强制 HTTP/1.1（或按分段使用独立连接池），探测与单连接下载可保留 h2；在 `crates/core/tests/` 加一个 TLS + ALPN 的本地夹具，断言 N 分段建立 N 条连接。
- 验收：修复前后对比表写入本单；8 连接在 h2 站点上的连接数与吞吐明显高于单连接。

### WO-02 `Retry-After` 与退避

- `network.rs` 的退避目前只按 `retry_delay_ms` 指数增长。429/503 带 `Retry-After`（秒数或 HTTP 日期）时按其等待，上限仍受 `retry_max_delay_ms` 约束。
- 验收：本地服务器返回 429 + `Retry-After` 的端到端测试，断言等待时长与重试次数。

### WO-03 磁盘空间预检

- 已知大小的任务在预分配（`engine.rs:1282` 的 `set_len`）前检查目标卷可用空间，不足时以明确错误失败，不留部分文件；未知大小的任务跳过检查。
- 平台实现：macOS `statvfs`，Windows `GetDiskFreeSpaceExW`；可选用现成 crate（如 `fs4`/`fs2` 已在依赖中则复用）。
- 验收：单元测试覆盖判断逻辑；界面失败文案走 `tr!` 并补英文译文。

### WO-04 用户提供的文件校验

- 新建下载与任务属性中可填 SHA-256（可选 MD5/SHA-1），完成后校验，不符则标记失败并保留文件，详情面板显示结果。
- 存储：任务表新增可空列（`ALTER TABLE ADD COLUMN`，向后兼容）。CLI `add` 增加 `--sha256`。
- 验收：端到端测试覆盖相符、不符、大小写与空白输入。

**原分支历史验收（2026-12-02）**

- 在本地 HTTP 夹具下载 65,536 字节文件。CLI 通过单实例通道传入含空白和大写字母的 SHA-256，相符时任务完成，不符时失败并保留全部字节。属性窗口可修正或清空指纹，非法值无法保存。
- 全工作区测试遇到已知的 macOS 沙箱剪贴板失败。仅过滤该项后，472 项通过、24 项按原有标记忽略。严格 Clippy 仅报 WO-06 的 `browsers.rs:3` 未使用 `Path`。原生截图脚本未取得窗口帧，新建、属性、详情均用真实 egui 布局复核了深浅色离屏截图。
- 引擎缺口（已修，见上表）：预先放置同名文件并选择覆盖，再提交错误指纹。下载后的实际值为 `7daca209…1b27e4c2`，期望值为 `a129` 重复 16 次，引擎仍返回 `Completed`，导致详情显示校验通过。

### WO-05 写盘移出异步工作线程

- `write_chunk` 中的同步 `pwrite`（`engine.rs` 约 1450–1485）与完成时的 `sync_all`（`engine.rs:1325`）在 tokio 工作线程上执行，慢盘或杀毒扫描时会阻塞运行时。改为 `spawn_blocking` 或专用写线程，保持“锁内预订范围再落盘”的约定。
- 验收：现有 HTTP/FTP 端到端测试全部通过；加一个人为延迟写入的测试，断言其他任务的进度事件不被卡住。

## 第二批：分发与信任

### WO-06 Microsoft Store 上架收尾（进行中）

- MSIX 已改为引导用户主动安装扩展，商店包中不再申请目录虚拟化例外。
- 验收：按 `docs/msstore.md` 的送审前验证跑 WACK；干净 Windows 11 标准用户完成一次下载与重启；提交通过认证后把商店链接写入 README 与官网。

### WO-07 Release 工作流

- 新增 tag 触发的 `.github/workflows/release.yml`：macOS arm64、Windows x64 与 arm64（`windows-11-arm` 运行器）构建打包，生成 sha256，草稿 Release 上传产物。桌面更新清单签名与又拍云发布保留在本机。扩展另用 `SWOOP_EXTENSION_CRX_KEY`，缺少该密钥会跳过正式 CRX 和 Store MSIX。
- 验收：在测试 tag 上跑通，三平台产物齐全且哈希可校验；README 中 ARM64 的说明与实际产物一致。

### WO-08 winget 与 Scoop

- 依赖 WO-07 的稳定下载地址。准备 winget 清单（静默安装/卸载参数对应 NSIS 的按用户安装）并向 `microsoft/winget-pkgs` 提 PR；Scoop 先建自有 bucket，后续再申请 Extras。
- 对外提交（PR）前须经沐风确认。
- 验收：本机 `winget install --manifest` 与 `scoop install` 安装、启动、卸载通过。

### WO-09 扩展上架 Chrome Web Store 与 Firefox 签名

- Chrome：准备商店说明、权限理由（`<all_urls>`、`webRequest`、`cookies` 逐项说明用途与本机桥接），隐私政策链接 `PRIVACY.md`；确认不含针对 YouTube 的功能。
- Firefox：用 `web-ext sign` 走 AMO unlisted 签名，替换目前未签名的 XPI 分发。
- 上架后更新 `crates/browser-bridge/browsers.toml` 的安装策略、官网与 README 链接。
- 提交审核、支付 5 美元注册费须沐风本人操作。

### WO-10 macOS 签名与公证（待决定）

- 需要 Apple Developer Program（99 美元/年），由沐风决定是否开通。开通后：`package-macos.sh` 接入 `codesign --options runtime` 与 `notarytool`，DMG 与更新 ZIP 均公证并 staple；更新器验证流程不变。
- 不公证则无法进入 Homebrew 官方 cask（2026-09-01 起停用未过 Gatekeeper 的 cask），只能用自有 tap。

## 第三批：安全与生态接入

### WO-11 浏览器桥接加配对令牌

- 现状：`bridge.rs:298` 的 `authorize` 在没有 Origin 时放行，本机任意进程可直接 POST `/tasks`。
- 做法：首次连接时扩展从 `/ping` 无法取得令牌，需用户在 Swoop 中确认配对（或由安装流程写入），之后请求携带令牌；令牌可在设置中重置。协议变更同步 `extension/src/api.ts` 与 `docs/browser-extension.md`，旧扩展给出升级提示而不是静默失败。
- 验收：桥接单元测试覆盖无令牌、错误令牌、重置；扩展测试覆盖配对状态。

### WO-12 aria2 JSON-RPC 兼容端口

- 目的：让“网盘直链下载助手”、Aria2 Explorer 等已有脚本和扩展可直接把任务发给 Swoop。
- 范围：默认关闭的设置项，监听 127.0.0.1（端口可配，提示可设 16800），支持 `--rpc-secret` 风格的 `token:` 鉴权；实现 `aria2.addUri`（含 `header`、`out`、`dir`、`referer`）、`aria2.tellStatus`、`aria2.tellActive`、`aria2.tellWaiting`、`aria2.tellStopped`、`aria2.pause`、`aria2.unpause`、`aria2.remove`、`aria2.getGlobalStat`、`aria2.getVersion`、`system.multicall`；其他方法返回标准错误。
- 新任务走与浏览器桥接相同的添加流程（询问模式、分类、同名策略）。
- 验收：用真实脚本或 Aria2 Explorer 发送任务成功；协议测试覆盖鉴权、批量调用和错误码；文档 `docs/aria2-rpc.md`。

### WO-13 接管策略细化

- 扩展已有排除域名与最小大小（`extension/src/rules.ts`）。补：按扩展名的包含/排除列表、按住 Alt（macOS Option）点击链接时不接管、应用未运行时直接交还浏览器的现有行为保持。
- 规则写成纯函数并在 `rules.test.ts` 加测试。

### WO-14 失效链接刷新

- `Engine::update_task_url`（`engine.rs:851`）已支持手动改地址。补：任务因 403/410 失败时，详情面板提供“从浏览器刷新地址”，扩展在用户再次点击同一下载时把新地址与请求头交给原任务而非新建（按文件名 + 大小 + 来源页匹配，需用户确认）。
- 验收：端到端测试覆盖强 ETag 相同时续传、不同时重下；扩展匹配逻辑为纯函数并有测试。

**原分支历史验收（本轮复测范围见顶部）**

- 本地 HTTP 端到端测试记录实际 Range。刷新 403 后，相同强 ETag 和大小从非零偏移继续；刷新 410 后，ETag 改变从零请求，最终文件内容与 SHA-256 均匹配。两种情况下都保留原任务 ID。
- 配对扩展与本地协议夹具实测：Chromium 156 在第 9 秒确认后取消浏览器下载，确认超时后由浏览器下载完整的 524,288 字节；Firefox ESR 153 拒绝后从 65,536 字节处恢复，最终内容一致。两组场景都只有首次新建时调用 `POST /tasks`。
- 扩展测试 104 项通过，类型检查通过。工作区测试仅遇到已知 macOS 沙箱 NSPasteboard 失败；单独排除此项后 468 项通过、24 项按仓库设置忽略。严格 Clippy 只报 WO-06 的 `browsers.rs:3` 未使用导入。
- 桌面详情、等待状态与确认框均已检查深浅色。沙箱内原生截图脚本未取得窗口帧，使用同一 egui 界面离屏截图，并通过点击验证确认会更新原任务、取消会保留原地址。

## 第四批：新能力（先出设计，再施工）

### WO-15 BT/磁力（设计稿）

- 评估 librqbit（许可证、稳定版本、内存占用、与现有队列/限速/配额的对接方式），输出 `docs/design/bittorrent.md`：crate 边界（新 `crates/torrent`，不依赖 UI）、任务模型扩展、做种策略默认值、防吸血是否纳入。设计经确认后再拆施工单。

### WO-16 视频站下载接入 yt-dlp（设计稿）

- 外部可替换二进制，与 FFmpeg 相同的配置与能力探测方式；按需下载并校验，不随安装包分发。商店版扩展不加入站点专用逻辑。输出 `docs/design/yt-dlp.md`，覆盖更新、许可证与失败回退。

## 第五批：工程健康

### WO-17 数据库 schema 版本

- 引入 `PRAGMA user_version` 与按序迁移函数，保留现有 `IF NOT EXISTS` / `ADD COLUMN` 作为第 1 版基线；旧程序打开更高版本数据库时提示并只读退出，不破坏数据。

### WO-18 快照增量化

- `Engine::snapshot()`（`engine.rs:922`）每帧克隆全部任务及分段。改为带版本号的增量或按需取分段（列表只取摘要，详情面板取完整分段）。
- 验收：加一个 5,000 任务的基准（criterion 或 ignored 测试），记录修改前后耗时。

### WO-19 平台代码收拢

- 把散落在 `app.rs`、`main.rs`、`completion.rs`、`tray.rs`、`notifications.rs`、`ui/task_list.rs` 的 `#[cfg(windows)]` / `#[cfg(target_os = "macos")]` 实现收进 `crates/app/src/platform/{macos,windows,other}.rs`，行为不变。这是以后做 Linux 的前置，本单不做 Linux 支持。

## 暂不排期

Linux 发行、HTTP/3（reqwest 仍需 `reqwest_unstable`）、Web UI / 无头模式、移动端、`SwoopApp` 大结构体拆分（随相关功能顺带进行）。
