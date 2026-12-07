# 签名更新

设置 → 检查与更新。官方更新源、备用源与 Ed25519 公钥内置在程序里，设置页只有「自动检查更新」开关（默认关闭，开启后每 168 小时检查一次稳定通道）。历史版本保存过的自定义更新源、公钥、通道或间隔在加载时清除，只保留开关。清单只公布已签名的版本、通道、平台、包地址、长度与 SHA-256；不会接受清单自行替换信任公钥。Microsoft Store 版本不检查站外更新源，也不运行更新助手，只查询并打开商店更新（`store_updates.rs`）。

下载前先确认当前账户能在安装目录里新建文件；装在 Program Files 等需要管理员权限的位置时，直接提示改用安装包覆盖安装，不会下载、退出或启动助手。更新包下载没有总时长限制，连续 60 秒收不到数据才判定中断。下载后再次验签并校验实际字节长度与哈希。只有用户明确选择「安装并重启」才启动更新助手；该动作需要当前任务/媒体/抓取/系统操作退出条件满足。主程序保留单实例锁，直到助手完成启动检查并发出匹配授权 token 的就绪记录后才退出；安装助手在单实例锁释放后才替换文件。

安装准备期间核心暂停接收新任务、续传及队列启动，桌面暂停浏览器桥接和下载入口。正在后台保存站点/代理凭据、导出链接或批量操作记录时不能开始安装；退出也会等待这些写入结束。取消或准备失败会恢复入口；助手确认就绪并且下载、保存与子进程全部结束后才允许主程序退出。

## 安装与恢复

- macOS 安装目标是完整 `Swoop.app`，若同级有 `swoop-cli` 则一并更新；Windows 安装目标是 `swoop.exe`、`swoop-cli.exe`、`build-info.txt`，安装目录和新更新包都带浏览器扩展负载（`swoop-extension.crx`、`.xpi`、`swoop-extension-info.json`）时三者作为一组一起替换，只有一部分时不新增也不替换零散文件；安装目录和更新包都带 `uninstall.exe` 时另行替换（排在最后），便携目录或旧式布局里没有它时不新增。其他同级用户文件保留。
- Windows zip 根目录的 `uninstall.exe` 由 `scripts/package-windows.ps1` 在 NSIS 编译时（`!uninstfinalize`，排在签名之后）复制出来，与安装包写入安装目录的卸载程序逐字节相同，新版卸载程序的清理逻辑因此能随应用内更新生效。替换清单由正在运行的旧版计算，所以从不认识这个目标的版本升级时这一次不替换，下一次更新起生效。卸载程序只处理与登记的 `InstallLocation` 相同的目录，在便携目录运行会提示并退出，不动已登记安装的卸载项。
- 计划、助手和重启使用普通盘符路径（Windows `canonicalize` 的 `\\?\` 前缀只在去掉后仍指向同一文件时去掉），重启的应用与 `--background`、启动项和通知图标看到的路径一致。
- 准备阶段记录所有目标内容/目录结构指纹；安装前及实际移出原件后再次核对。CLI 或应用资源被其他程序修改也会阻止安装。
- GUI 使用 `run_helper_ready(plan_path, token, ready_path)`：助手先校验授权、计划形状、签名、更新包、原件及实例锁可用性，再以 `create_new` 写入计划同目录的固定文件 `helper-ready.json`，内容为 `{"token":"本次授权 token"}`。初检失败不发布就绪；已有记录不覆盖。GUI 只接受完整 JSON 和本次 token，并在此之前保持实例锁；取消或等待超时时应先结束自己启动的助手，再回收状态。助手拿到锁后仍重新校验更新包和原件，避免等待期间的外部改动。
- ZIP 先复制到私有暂存区，核对实际快照后解压。拒绝越界、链接、特殊文件、大小写别名、Windows 保留名称、超限文件和解压内容。
- 构建信息必须匹配应用 ID、签名版本、目标平台，以及实际 GUI/CLI 二进制哈希。
- 每个目标的新版本和备份在同一文件系统准备；发布使用“不替换已有目标”的系统原语。原件、新版及冲突副本均保留，避免删除外部改动。
- 首次移动前持久化 `journal.json`。进程中断后重跑同一助手会根据记录恢复原件；已经完成的记录可安全重入。外部改动发生在恢复期间时停止自动覆盖，并保留备份及恢复路径。
- 原 `run_helper(plan_path, token)` 保留供中断恢复使用，不要求首次移动前的原件仍全部位于原路径；新的就绪接口用于 GUI 发起的全新安装。
- Windows 发布用 `MoveFileExW`（不替换已有目标）。杀毒软件扫描刚写出的可执行文件时会短暂占用，遇到共享冲突/锁冲突/拒绝访问时在 3 秒内退避重试；目标已存在时立即失败，不重试也不覆盖。
- 安装失败后，仅确认原版本完整恢复时才自动重启旧应用；无法确认时留下记录供恢复。不会自动提权，不会关闭其他进程。重启的应用不继承助手的 `installer.log` 输出。
- 助手每次结束（包括应用两分钟内没有退出而放弃安装）都在暂存目录写一份 `result-<uuid>.json`，带目标版本。应用下次启动时读取最新一份并改名为 `reported-*`，用吐司报告「已更新到 X」或失败原因；失败原因同时留在设置页，原件需要手动恢复时标题会说明。每份结果只报告一次。

新版本启动并持有实例锁后，后台清理已结束的更新：

- 已完成（`Committed`）的更新：只有运行中的就是该计划更新的那份安装、版本不低于目标版本时，才删除安装目录里的 `.swoop-backup-*`，且每个备份必须仍与 journal 记录的原件哈希一致；内容对不上的备份、其他安装共用数据目录时的备份都保留。
- 已回滚（`RolledBack`）的更新：删除与记录哈希一致的未发布新版和回滚暂存（`.swoop-rollback-*`）。
- 从未开始安装的准备：删除带本次 token 的 `.swoop-new-*` 副本。
- 以上情况连同暂存目录（计划、助手副本、解压内容、结果记录）和计划引用的更新包一起删除；没有计划引用的 `swoop-update-<uuid>.zip` 也删除。中断（`Prepared`）、需要人工恢复（`RecoveryRequired`）或计划损坏但有 journal 的目录原样保留。刚退出的助手还占着自己的副本时 3 秒后重试一次，仍失败就留到下次启动。
- 助手从发布就绪之前到写完结果一直锁着暂存目录里的 `helper.lock`。应用退出后若另一个 Swoop 进程先拿到实例锁，它的清理看到这把锁仍被持有，就保留该目录和更新包，留给仍在等待的助手安装。
- Windows 当前用户安装（NSIS 卸载登记 `HKCU\…\Uninstall\Swoop` 的 `InstallLocation` 就是正在运行的目录）在启动时把 `DisplayVersion` 改成当前版本，「已安装的应用」与安装包的升级判断不再停留在安装时的版本。按机器安装（HKLM）本来就不能应用内更新，不处理。

## 验证与发布边界

`cargo test -p swoop-updater --locked` 覆盖签名、版本、通道与平台，内置官方更新源/公钥默认值，空值与已轮换旧公钥的迁移及幂等，真实 HTTP 下载、错误哈希/短响应/取消、安装目标外改、ZIP 路径边界、no-replace 原语、三个发布中断边界的真实文件恢复、恢复时外部改动保护、已完成记录重入，以及安装失败后启动临时旧应用脚本。就绪握手使用真实文件锁验证：持锁期间发出就绪但不替换、十类初检失败不发布或覆盖就绪记录、释放锁后安装并启动新版、等待期间更新包外改时保留并启动旧版，以及旧接口恢复中断 journal。

Windows 上同一组 `update_flow` 安装测试用真实文件运行（三件套布局、扩展负载整体替换、每个目标“原件移出后/新版发布后”的中断恢复、外部改动保护、已完成记录重入，以及各阶段的清理与保留）；单元测试覆盖 `\\?\` 路径去前缀、真实共享冲突下的重命名重试与持续占用时失败、用 `icacls` 拒绝写入的安装目录预检，以及更新包限速传输与静默连接的停滞超时。应用侧测试覆盖结果吐司和测试注册表键下的 `DisplayVersion` 同步。

本机测试只操作临时安装树和测试注册表键，不替换当前开发应用。journal 测试模拟进程中断，没有宣称物理断电验证。Windows 上还没有以真实 `swoop.exe` 走完「应用内下载 → 助手接管 → 替换 → 重启」的实机验收，助手就绪握手与重启的端到端测试仍只在 macOS 运行。没有完成 macOS notarization 或 Windows Authenticode 签名。

## 官方 GitHub 更新源（v0.6.0 起内置）

正式更新源托管在 GitHub Releases，v0.6.0 起客户端「设置 → 检查与更新」无需任何配置即可使用（自动检查默认关闭，由用户自行开启）：

| 配置项 | 值 |
| --- | --- |
| 主更新源（内置默认） | `https://cdn.muffin.xin/swoop/latest/feed.json`（又拍云 CDN 绑定域名，国内直连） |
| 备用更新源（自动回退） | `https://github.com/i-mufeng/muffin-swoop/releases/latest/download/feed.json`（主源请求失败时自动切换，两源同一把内置公钥验签） |
| Ed25519 公钥（内置） | `20cf8eda8be4fd6654093f05c5bd5abe794b60c12762832152ffe440c08a3673` |
| 通道 | stable |

客户端「设置 → 关于」留空即用上述内置源；主更新源传输或清单失败时自动回退备用源，用户主动取消不回退。`swoop/latest/feed.json` 是稳定地址，每次发版用 `--latest` 覆盖同步它即成为「最新」；带版本号的副本保留在 `swoop/vX.Y.Z/` 便于追溯。

`releases/latest/download/` 始终解析到最新 Release；每个 Release 上传固定文件名的 `feed.json`（签名清单）与 `swoop-update-public-key.hex`（公钥），同时保留带版本号的副本便于追溯。清单只覆盖有产物的平台。

**密钥轮换**：v0.7.0 起内置公钥轮换为 `20cf8eda…`（v0.6.0 使用的旧公钥 `76f5ee41…` 的生产私钥已不可用，作为 `LEGACY_PUBLIC_KEY` 保留迁移逻辑）。**0.6.0 及更早版本的内置公钥仍是旧值，无法验签 v0.7.0 清单，需手动下载 v0.7.0 安装包升级，之后即可恢复自动更新**。存量配置中等于旧公钥的值在加载时自动迁移到内置新公钥（`UpdateConfig::migrate`，幂等）。更早的历史：v0.1.0 曾公布旧公钥 `f2946392673b322aacfc47046a7ab71e205fc75efe845c61c56e3b24c73d6a7a`，v0.6.0 起已轮换。

发布流程（无 CI 额度时全本地执行）：打包脚本产出 ZIP（Windows ZIP 条目名使用正斜杠，符合 ZIP 规范与验签要求）→ 用 `sign_feed` 与生产私钥签名生成 `feed.json` → 扩展包与应用同版本构建（`extension/package.json` 与 `public/manifest.json` 版本必须等于应用版本，`scripts/package.mjs` 会校验）→ 打 tag 推送 → `gh release create` 上传应用包、扩展包、清单与公钥。生产签名密钥由发行方本地保管于项目外目录，权限仅限发行账户，不入库；公钥以内置常量、上表和 Release 资产形式分发。

在启用应用程序控制策略（WDAC）的机器上，`target\examples` 下的独立签名 exe 可能被拦截；此时改用 `sign_feed` 内置的环境变量门控测试入口执行同一签名流程（`SWOOP_RELEASE_SIGN=1` 加上 `SWOOP_SIGN_*` 参数，见 `crates/updater/examples/sign_feed.rs`），测试宿主不受该限制。

## 国内更新源（又拍云主源 + GitHub 自动回退）

GitHub 在国内访问不稳定，又拍云（Upyun）云存储 + CDN 是内置**主更新源**，GitHub 官方源作为**备用源**：主源请求失败时客户端自动回退，两源清单用同一把内置 Ed25519 公钥验签。清单带签名，托管方无需可信，CDN 回源或缓存不一致不会影响验签安全，最多导致检查失败。

- 内置主源地址：`https://cdn.muffin.xin/swoop/latest/feed.json`（`crates/updater/src/lib.rs` 的 `DEFAULT_FEED_URL`）。
- 又拍云需要**绑定已备案域名**后才对外开放访问；绑定自有域名后默认 `b0.upaiyun.com` 域名会被关闭（请求返回 405），所以 `DEFAULT_FEED_URL` 必须写绑定域名（`cdn.muffin.xin`），不能写默认域名。换域名只需改这一处常量，备用回退逻辑不变。
- 每次发版除了上传 `swoop/vX.Y.Z/` 版本目录，最新版再同步一份到 `latest/` 目录方便直接下载。签名 + 上传 + 刷新缓存一条龙：
  `bash scripts/publish-upyun.sh --dir /releases/0.7.0 --remote-prefix swoop/v0.7.0 --latest --sign-key <私钥路径> --cdn-base https://cdn.muffin.xin`
  `--sign-key` 在 `feed.json` 缺失时用 `sign_feed` 离线签名（自动从文件名映射平台键、用 `--cdn-base` + `--remote-prefix` 拼产物 URL；需要 cargo）。`--latest` 会先**清空** `latest/` 目录再上传（先删再发，旧文件不会残留），文件名去掉版本段和 `-release` 并转小写，架构部分原样保留（`Swoop-0.7.0-windows-x86_64-release-setup.exe` → `swoop-windows-x86_64-setup.exe`），`feed.json`、公钥等无版本文件名字不变。`--remote-prefix` 最后一段必须是版本号。固定下载地址示例：`https://cdn.muffin.xin/swoop/latest/swoop-windows-x86_64-setup.exe`。
- 签名 `feed.json` 时各 `--artifact` 的 URL 应使用又拍云域名（国内用户下载安装包也走 CDN），例如 `https://cdn.muffin.xin/swoop/v0.7.0/Swoop-0.7.0-windows-x86_64-release.zip`。

脚本按「安装包 → feed.json」的顺序上传（客户端永远不会看到指向未完成上传的清单），`--cdn-base` 会在上传后自动刷新 feed 与各包的 CDN 缓存。建议为发布单独创建一个仅云存储权限的 API 操作员，密码只放在发行账户的环境变量里。

## 离线生成签名清单

仓库提供 `crates/updater/examples/sign_feed.rs`。它只读取本地发行 ZIP 和显式指定的私钥文件，计算长度与 SHA-256，生成现有客户端可直接读取的 `SignedFeed`；不会联网、上传、生成生产密钥，也不在终端打印任何密钥。一个清单可重复传入 `--artifact`，同时包含 macOS 与 Windows 包。

私钥文件须事先安全准备，格式为 **32 字节 Ed25519 seed** 或 **64 个十六进制字符**（允许末尾换行），不是 PEM、OpenSSH 文件或 64 字节扩展私钥。Unix 文件权限必须禁止组及其他用户访问，例如 `0600`；Windows 请将文件 ACL 限制为发行账户。不要把私钥放进仓库或下载发布目录。工具会清零读取私钥的临时缓冲区，签名对象使用库自带的 zeroize 支持。

先将项目版本提升并使用现有打包脚本生成对应版本 ZIP。工具会检查包内 `build-info.txt` 的版本、应用 ID、平台 triplet 及 GUI/CLI 哈希，参数与包不一致时拒绝签名。示例（路径、URL 和版本按实际发行修改）：

```bash
cargo run -p swoop-updater --example sign_feed --locked -- \
  --private-key /secure/swoop-ed25519-seed.hex \
  --version 0.2.0 --channel stable \
  --artifact macos-aarch64 /releases/Swoop-0.2.0-macos-arm64-release.zip https://updates.example.com/Swoop-0.2.0-macos-arm64-release.zip \
  --artifact windows-x86_64 /releases/Swoop-0.2.0-windows-x64-release.zip https://updates.example.com/Swoop-0.2.0-windows-x64-release.zip \
  --notes-file /releases/notes.txt \
  --output /releases/feed-0.2.0.json \
  --public-key-out /releases/feed-public-key-0.2.0.hex
```

`--notes-file` 可省略，通道默认 `stable`；预发布版本使用 `--channel preview`。支持的平台标识为 `macos-aarch64`、`macos-x86_64`、`windows-x86_64`、`windows-aarch64`。输出目录必须已存在，两项输出均不能覆盖已有文件。若写第二项输出时发生磁盘错误，先前成功写出的公钥文件会保留；改用新的输出文件名重试。

生成的公钥文件用于独立可信渠道分发，客户端填入其去掉末尾换行后的十六进制内容。不要将 feed 自报公钥当作信任依据。正式发布 ZIP、feed 与公钥的渠道仍由发行方另行安排；本工具不执行发布动作。

验证命令：

```bash
cargo run -p swoop-updater --example sign_feed --locked -- --help
cargo test -p swoop-updater --example sign_feed --locked
```

示例测试在临时目录创建已公开的测试 seed，完成「本地 ZIP → SignedFeed → 生产 `verify` → 生产 `prepare`」闭环，确认旧应用未被替换；另验证原始/十六进制 seed 一致、不覆盖输出、平台不符、不安全 URL 及宽松私钥权限拒绝。临时测试密钥随测试目录清理，不是生产密钥。

## 真实打包产物的兼容检查

macOS 可对打包脚本生成的原样 ZIP 执行：

```bash
SWOOP_UPDATE_PACKAGE="$PWD/target/packages/Swoop-0.1.0-macos-arm64-release.zip" \
  cargo test -p swoop-updater --test package_smoke --locked -- --ignored --nocapture
```

测试使用临时安装目录与公开的固定测试 seed，对实际 ZIP 执行生产 `verify → prepare → apply`，逐文件检查完整应用内容、执行权限、CLI 哈希、原版本备份和其他用户文件保留。包与测试程序同版本时，测试在临时 workspace 中使用相同生产源码构建版本号为 `0.0.0` 的旧宿主，保持生产“只允许升级”校验；不改变原 ZIP，不启动或修改用户现有安装，不冒充旧正式发行版的升级实测。独立编译缓存位于 `target/updater-package-smoke`，依赖解析离线执行。
