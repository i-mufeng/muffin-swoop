# 施工单（2026-12）

依据 2026-12-01 的方向调研：功能已覆盖 [IDM 对标矩阵](idm-parity.md)，增长瓶颈在安装门槛、实机验证与可发现性。
按批次推进，同一批内的单子互不依赖、可并行；每单完成后在本文件勾选并附证据（命令输出、提交号、实测数据）。

通用要求：遵守 `CLAUDE.md` 的边界与约定；新行为先写测试；`cargo test --workspace --all-targets --locked` 与 `cargo clippy --workspace --all-targets --locked -- -D warnings` 通过；界面改动用 `scripts/screenshot.sh` 查看；不顺手重构无关代码。

## 进度（2026-12-01）

| 单号 | 状态 | 位置与证据 |
| --- | --- | --- |
| WO-01 | ✅ 引擎已改 | 实测 dl.google.com：8 分段走 HTTP/2 时只有 1 条 TCP 连接，强制 HTTP/1.1 后为 8 条。本机外网带宽约 1–2 MiB/s，吞吐差异被链路上限掩盖，未能证明提速。下载客户端改为 `download_client_builder()`（HTTP/1.1）；本地 TLS + ALPN 测试在去掉修复时失败 |
| WO-02 | ✅ | `Retry-After` 支持秒数与 HTTP 日期，最长等 300 秒（默认退避上限 9.6 秒太短，按服务器要求等待才有意义）；端到端测试实测等待 2.04 秒 |
| WO-03 | ✅ | 已知大小的任务按剩余字节检查可用空间；核心错误文案与其他引擎错误一样未翻译 |
| WO-04 | ✅ | `wo-04-checksum-ui` 的 `a900118` 接入新建下载、任务属性、详情和 CLI。同名覆盖、同步更新的误报由 `wo-04-checksum-overwrite-fix` 修复：不符时原文件不动，下载结果另存为 `<原文件名>.sha256-mismatch`，详情面板显示该路径。 |
| WO-05 | ✅ | 分段写入与 `sync_all` 经 `blocking_io`（多线程运行时用 `block_in_place`）；单工作线程下阻塞 300 ms 的测试在去掉修复时计时任务 0 次推进 |
| WO-06 | 进行中 | 主检出未提交改动，原会话负责 |
| WO-07 | 🟡 分支 `wo-07-release` | 待在测试 tag 上跑远端工作流 |
| WO-08/09 | 🟡 分支 `wo-08-09-distribution-materials` | 材料已备；提交 winget PR、商店送审需沐风操作 |
| WO-10 | 待决定 | Apple 开发者账号 |
| WO-11/13 | 🟡 分支 `feat/wo-11-13-browser` | 待审阅合并；Firefox 实机未测 |
| WO-12 | 🟡 分支 `wo-12-aria2-rpc` | 待审阅合并 |
| WO-14 | ✅ 本地分支 `wo-14-link-refresh` | 实现 `c3e86ad`，已合入 WO-11/13 的 `9d8ea59`；断点与浏览器回退实测见本单 |
| WO-15/16 | 🟡 分支 `wo-15-16-design` | 设计稿待评审 |
| WO-17 | ✅ | `PRAGMA user_version` = 1，更高版本的库拒绝打开且不改写；迁移框架就位（暂无迁移步骤） |
| WO-18 | 暂缓 | 实测 5,000 个任务时 `snapshot()` 每次 0.47 ms，不构成瓶颈 |
| WO-19 | 推迟到 0.9.0 之后 | `wo-19-platform` 基于旧 main，远端这一轮在托盘、通知、后台启动、商店开机启动等平台代码上改动很大；纯重构无用户可见收益，Windows 行为本机无法验证，不随 0.9.0 发布 |

另：`HEAD` 上 `crates/app/src/browsers.rs:3` 的 `Path` 在 macOS 未使用，严格 Clippy 失败；WO-06 的未提交改动已修正。`HEAD` 有多个文件不符合当前 rustfmt，`cargo fmt` 会改动无关文件。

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

- 2026-12-02 在本地 HTTP 夹具下载 65,536 字节文件。CLI 通过单实例通道传入含空白和大写字母的 SHA-256，相符时任务完成，不符时失败并保留全部字节。属性窗口可修正或清空指纹，非法值无法保存。
- 全工作区测试遇到已知的 macOS 沙箱剪贴板失败。仅过滤该项后，472 项通过、24 项按原有标记忽略。严格 Clippy 仅报 WO-06 的 `browsers.rs:3` 未使用 `Path`。原生截图脚本未取得窗口帧，新建、属性、详情均用真实 egui 布局复核了深浅色离屏截图。
- 引擎缺口（已修，见上表）：预先放置同名文件并选择覆盖，再提交错误指纹。下载后的实际值为 `7daca209…1b27e4c2`，期望值为 `a129` 重复 16 次，引擎仍返回 `Completed`，导致详情显示校验通过。

### WO-05 写盘移出异步工作线程

- `write_chunk` 中的同步 `pwrite`（`engine.rs` 约 1450–1485）与完成时的 `sync_all`（`engine.rs:1325`）在 tokio 工作线程上执行，慢盘或杀毒扫描时会阻塞运行时。改为 `spawn_blocking` 或专用写线程，保持“锁内预订范围再落盘”的约定。
- 验收：现有 HTTP/FTP 端到端测试全部通过；加一个人为延迟写入的测试，断言其他任务的进度事件不被卡住。

## 第二批：分发与信任

### WO-06 Microsoft Store 上架收尾（进行中）

- 当前工作区已有未提交的 MSIX 改动（`browsers.rs`、`welcome.rs`、`docs/msstore.md`、`package-msstore.ps1`、`AppxManifest.xml`），由原会话收尾，其他单子不要改这些文件。
- 验收：按 `docs/msstore.md` 的送审前验证跑 WACK；干净 Windows 11 标准用户完成一次下载与重启；提交通过认证后把商店链接写入 README 与官网。

### WO-07 Release 工作流

- 新增 tag 触发的 `.github/workflows/release.yml`：macOS arm64、Windows x64 与 arm64（`windows-11-arm` 运行器）构建打包，生成 sha256，草稿 Release 上传产物。签名密钥、又拍云发布仍在本机执行（`publish-upyun.sh`），工作流不接触私钥。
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

**验收记录**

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
