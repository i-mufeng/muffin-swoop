# 视频站下载接入 yt-dlp

**WO-16 · 待评审 · 2026-12-01**

建议在桌面「媒体下载」窗口增加网页地址入口。用户提交网页地址后，由外部 yt-dlp 列出可用格式。用户选定格式后，Swoop 负责传输、合并和发布。用户可以选择已有 yt-dlp，也可以在首次使用时从官方发行页获取。

## 已有入口和职责

| 现有实现 | 拟接入方式 |
| --- | --- |
| [媒体窗口](../../crates/app/src/ui/media.rs) 与 [MediaPreferences](../../crates/app/src/media_tasks.rs) 的 `ffmpeg` 字段 | 沿用路径输入、后台检查与设置存储。yt-dlp 使用独立配置，显式路径优先。旧 `media_preferences` 通过默认值读取。 |
| [MediaDownloader::capabilities](../../crates/media/src/lib.rs) 与 `MediaConfig.ffmpeg_path` | FFmpeg 当前经无 shell 子进程离线检查协议、解复用器和编解码器，成功结果存入共享的 `OnceCell<MediaCapabilities>`。新增无 UI 依赖的站点解析模块，采用相同的可取消探测方式，独立报告 yt-dlp 版本和能力。 |
| `crates/app/src/media_tasks.rs` 的 `MediaTasks`、`MediaJob`，以及媒体库的并发信号量 | 一段视频保留一个媒体任务、一次目标路径预约。解析、下载和合并共用媒体并发预算，每个活动任务只占一个名额。等待用户选格式时归还名额，交接给 `MediaDownloader` 时避免内外两次获取同一信号量。历史仍在 `media_history`。现有核心队列以 `TaskId` 调度普通下载，站点任务不重复登记。 |
| 媒体库的 [Publication](../../crates/media/src/publication.rs)、应用与引擎共享的 [TargetRegistry](../../crates/core/src/target.rs) | 复用目标冲突处理与同目录临时文件发布。下载或合并失败时保留已有目标。 |

下载正文沿用 [NetworkTransport](../../crates/media/src/network.rs) 的媒体共享限速与任务限速，分离音画轨共用一个 `MediaDownloader::for_task` 实例。首版沿用现有媒体任务的计费范围：媒体传输没有接入 core 的 [Quota](../../crates/core/src/quota.rs) 账本。网页解析子进程的元数据流量也不计入媒体正文限速。

## 工具发现与按需获取

1. 已选自定义路径时只探测该文件。自动模式先找上次激活的托管版本，再查系统安装（包括 macOS 常用 Homebrew 路径和可信 PATH 项）。解析到绝对路径，从搜索范围排除当前工作目录。用户或包管理器维护的副本只读。手动路径失效时保留选择，并允许重新指定。
2. 在首次检查网页、工具缺失或用户主动检查更新时提供获取入口，展示来源、版本、平台和产物许可。取得同意后才联网获取工具。启动 Swoop、检查普通文件或粘贴 HLS 清单都不触发安装。
3. 按系统和 CPU 映射具体资产。上游列出 macOS 通用独立文件 `yt-dlp_macos`、Windows x64 的 `yt-dlp.exe`，Windows ARM64 使用 `yt-dlp_arm64.exe`。托管清单仅纳入 Swoop 已验收的组合，缺少匹配项时仍可选本机文件。2026-12-01 查阅官方发行页时，latest 指向 `2026.11.23`。该标签用于溯源，实际更新以经过校验的发行版为准。[固定版本发布页](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.11.23) · [资产列表](https://github.com/yt-dlp/yt-dlp/releases/expanded_assets/2026.11.23)
4. 路径选定或文件更新后，后台用 `--version` 读取版本，从 `--help` 核对所需选项。支持情况在解析结果通过 JSON 字段校验后确认。离线探测要有超时、输出上限和取消清理，以规范路径和文件身份缓存成功结果。版本与参数兼容只说明可以调用；具体网页能否解析取决于站点当时的响应。分轨合并还需检查配置的 FFmpeg。需要额外 JavaScript 运行时的站点单独报告依赖，首版不代装运行时。[上游依赖与参数](https://github.com/yt-dlp/yt-dlp/blob/2026.11.23/README.md#dependencies)

## 托管版本的可信更新

推荐托管渠道使用官方 stable。站点变更可能先由 nightly 修复，用户可自行安装并指定其他兼容版本。托管工具的安装、升级和撤回均由桌面应用管理，禁止调用工具自更新覆盖当前文件。[上游更新渠道](https://github.com/yt-dlp/yt-dlp/blob/2026.11.23/README.md#update)

- 将选定版本固定到官方标签，全程使用 HTTPS。下载该标签的 `SHA2-256SUMS`、`SHA2-256SUMS.sig` 和对应架构的原始资产，只允许官方发布及其资产交付域。把下载写入用户私有的版本暂存目录，限制响应大小。上游在摘要清单上提供 OpenPGP 分离签名。[发布校验说明](https://github.com/yt-dlp/yt-dlp/blob/2026.11.23/README.md#release-files)
- 以随 Swoop 分发、发布前已核对完整指纹的上游公钥验证清单签名，匹配**恰好一条**所选文件名，流式核对 SHA-256。摘要清单签名不绑定发行标签，另将允许的标签、平台、资产摘要及最低安全版本绑定在 Swoop 签名的兼容清单中，先匹配再运行。兼容清单由维护者在上游发版后更新，代价是新版本不能立即由 Swoop 托管安装。上游轮换密钥由 Swoop 的受信更新发布新指纹。现有 `swoop-updater` 的 Ed25519 可用于 Swoop 自有清单，不能直接验证上游 OpenPGP 签名。[上游公钥](https://github.com/yt-dlp/yt-dlp/blob/2026.11.23/public.key) · [Swoop 更新机制](../updates.md)
- 签名、摘要、准入版本全部通过后才赋予执行权限、探测并核对实际版本。成功后原子切换当前版本指针，保留上一份已验证版本。安装加进程间锁，运行中的任务持有原版本直至退出，Windows 避免原地覆盖使用中的 exe。更新失败维持仍获准的现行版本；已撤销的版本禁止新启动，不能因网络故障或回滚重新启用。兼容清单需要有单调版本及有效期，避免重放旧准入决定；过期时保留手动配置入口并提示刷新。[上游安全公告](https://github.com/yt-dlp/yt-dlp/security/advisories)

## 网页解析与任务生命周期

仅在用户选择网页模式后接收单条 HTTP(S) 页面地址。直接文件和 HLS/DASH/MMS 可继续使用现有入口。yt-dlp 只负责解析，工作目录指向任务私有的临时目录。通过参数数组调用并关闭 stdin；固定指定 `--ignore-config`、`--no-plugin-dirs`、`--no-remote-components` 和 `--no-js-runtimes`。解析使用 `--simulate --dump-single-json --no-playlist`，用 `--` 将页面 URL 与选项分开；播放列表和直播结果须另行识别，首版只接受单条点播。限制解析时间、stdout/stderr 大小和候选格式数。仅在用户选择了受支持的本机运行时后才启用它。[上游选项](https://github.com/yt-dlp/yt-dlp/blob/2026.11.23/README.md#usage-and-options)

| 解析结果 | 桌面任务行为 |
| --- | --- |
| 单个含音视频的 HTTP(S) 文件 | 由媒体任务内的受控 HTTP 客户端下载至本次临时文件，使用同一网络策略、限速和取消令牌。已有传输逻辑需要抽出复用时，保持普通下载恢复和目标文件规则。 |
| HLS/DASH 清单 | 先由 `MediaDownloader::inspect` 重新检查清单，将用户选择映射到库实际识别的候选，再走现有选择、DRM 检查、下载和发布流程。能否交接以实际清单和所选轨道匹配为准。 |
| 独立 HTTP(S) 视频、音频轨 | 仅对已识别、允许且无保护标记的组合，按同一预算取得两轨，使用已探测的 FFmpeg 合并本地临时文件。输入及输出路径均由应用生成，检查两轨与产物后发布。若缺合并能力，展示实际存在的单文件候选供用户重选。 |
| 无可用格式、受保护内容、仅有不支持的协议或必需请求头 | 返回对应原因。保留原网页，允许换选可用候选或手动提供可访问的媒体直链。 |

解析请求和后续媒体请求都必须遵守当前直连／手动／跟随全局策略。运行子进程时清除隐式代理、配置、插件及凭据环境，禁用远程代码组件，不继承浏览器 Cookie。代理认证、排除规则等无法在解析阶段等价执行时，在联网前指出具体缺项，保持用户选定的网络路径。结构化结果视为不可信输入，逐项校验协议、头部、重定向和保护标记，只转交当前媒体入口允许的请求上下文。错误日志和历史不得记录完整解析 JSON、带签名的临时 URL 或凭据。

在 `MediaJob` 增加有默认值的来源类型与用户选择。旧历史默认走原协议；新记录保存可安全持久化的页面定位和所选格式标识。页面含敏感查询且无法无损脱敏时，只存需要重新输入的标记。停止或退出后清理临时文件、结束子进程及其后代并等待回收。重试从原网页重新解析；精确选择消失时回到选择界面。同名目标按现有冲突策略处理，退出码为零且实际文件校验、发布成功后才进入 `Completed`。

## 回退与扩展边界

获取或校验失败时提供重试、指定已有工具或使用仍受信的已安装版本。站点改版、登录限制、代理失败、缺少依赖时展示可区分的原因，回到同一草稿；用户仍可手动将普通文件或实际清单交给相应入口。HTML 网页不能当作视频保存，代理失败不能改为直连，受保护内容不能通过更换后端重试。

Chrome/Firefox 商店扩展维持现有通用 HTTP 文件及 HLS/DASH 候选交接协议，`extension/src/api.ts` 的 `media` 只表示这两种清单。网页解析由用户在桌面发起。扩展不携带站点提取器、不请求新权限、不加载远程脚本、不调用或更新 yt-dlp。Chrome MV3 与 Mozilla 均有扩展远程代码限制；上述桌面设计也不代表商店预先批准。[现有桥接契约](../browser-extension.md) · [Chrome MV3](https://developer.chrome.com/docs/extensions/develop/migrate/remote-hosted-code) · [Mozilla 附加组件政策](https://extensionworkshop.com/documentation/publish/add-on-policies/)

## 许可与验收

上游 Git 仓库和 PyPI 源码包、wheel 采用 Unlicense。官方 PyInstaller 独立可执行文件包含 GPLv3+ 代码，组合产物按 GPLv3+ 发布。Unix 的 zipimport 文件和发行源码 tarball 另含 ISC、MIT 组件。获取界面应按所选实际资产提供版本、来源、许可与第三方声明。Swoop 引导用户直接向上游获取，安装包、商店包及项目 CDN 均不收录该工具。若后续计划镜像、修改或重新分发，应按该版本产物重新评估许可声明、对应源码提供义务及依赖清单。[上游许可说明](https://github.com/yt-dlp/yt-dlp/blob/2026.11.23/README.md#licensing) · [第三方许可明细](https://github.com/yt-dlp/yt-dlp/blob/2026.11.23/THIRD_PARTY_LICENSES.txt)

实施时用本地页和可控进程夹具覆盖单文件、分离音画、实际清单与拒绝结果，核对代理、取消、重启重选和目标冲突。更新夹具覆盖错误签名、同名多条摘要、资产错架构、截断、并发安装及被撤销的旧版。macOS、Windows 各从桌面正常入口完成一次真实官方下载、签名验证、首次检查、下载和回滚，再核对安装包与扩展产物。此次核实范围为仓库源码和官方资料，未完成密钥指纹独立复核、实际资产验签、双平台运行和具体站点兼容性验收。
