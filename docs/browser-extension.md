# 浏览器扩展方案

在同一台设备上运行 Swoop 并开启「设置 → 集成 → 浏览器集成」。扩展与桌面端的端口一致（默认 `51230`）即可自动连接，无需密钥。修改端口后记得同步修改扩展设置。

Chromium 和 Firefox 都有独立构建。询问模式、分区 Cookie 和来源策略的测试范围见第 8 节。

| 决策点 | 结论 |
| --- | --- |
| 目标浏览器 | Chromium 系（Chrome / Edge / Arc / Brave 同一个 MV3 包）及 Firefox 140+ 独立 MV3 包；Safari 尚未实现 |
| 接收行为 | 可配置，默认静默加入 + 吐司；可切换为弹出新建对话框 |
| 通信方式 | Swoop 内置本地 HTTP 服务（`127.0.0.1`），不用 Native Messaging |
| 扩展技术 | TypeScript + esbuild，Chromium 产物 `extension/dist/`、Firefox 产物 `extension/dist-firefox/` |

## 1. 目标与非目标

**要解决的 IDM 痛点**

- 页内打开 PDF / 图片 / 视频被抢走变成下载。
- 每次下载都弹对话框。
- 抓流媒体分片、几十 KB 小文件，徒增噪音。
- 登录后的下载链接拿不到 Cookie 而失败。

**非目标（v0.3 不做）**

- DRM 内容解密、密钥/许可证获取、绕过站点登录或访问限制。
- 内容脚本劫持页面链接点击。
- Swoop 未运行时由扩展拉起 Swoop（本地 HTTP 做不到，留给以后的 Native Messaging 可选项）。

## 2. 拦截点：只接管浏览器自己判定为下载的请求

IDM 工作在网络层（响应头 + 扩展名），所以 `Content-Type: application/pdf` 但没有 `Content-Disposition: attachment` 的页内 PDF 也会被抓。

Swoop 扩展在 Chromium 上监听 `chrome.downloads.onDeterminingFilename`，Firefox（没有这个事件）监听 `downloads.onCreated`。两者都只在浏览器**已经决定要下载**时触发：`attachment`、用户"另存为"、浏览器无法渲染的类型。页内渲染 PDF、播放视频、显示图片都不经过它，所以机制上不会误抓。用户在 PDF 阅读器里点"保存"，才会产生一次下载事件，这时才交给 Swoop。

Chrome MV3 已经移除普通扩展的阻塞式 `webRequest`，网络层拦截对我们本来也不可行。

## 3. 交接协议：先拿住下载，确认成功再取消

```
Chromium：onDeterminingFilename(item, suggest)  —— 返回 true，异步拿住回调
Firefox ：onCreated(item)
  ├─ 过滤：总开关 / 仅 http(s) / 域名、扩展名和大小规则 / Alt 点击
  ├─ GET /ping 确认桌面在线，读取询问时限和待刷新状态
  ├─ 有待刷新任务时，GET /refresh 检查匹配项
  ├─ Firefox 在交接前暂停下载，刷新匹配时先确认可恢复
  ├─ 命中刷新 → POST /refresh，等待用户确认更新原任务（最多 10 秒）
  ├─ 普通交接 → POST /tasks {url, headers, referrer, mime, size, await_user?, handoff_timeout_ms?, …}
  │     Swoop 侧：探测（上限 10s）→ 静默模式成功 200 / 失败 4xx
  │               询问模式 + await_user：等用户在对话框里确认（200）或取消（409），受 ask_wait_secs 和剩余时限约束
  ├─ 200 → downloads.cancel + downloads.erase   （浏览器下载消失，Swoop 接管）
  └─ 4xx / 5xx / 网络错误 → suggest()（Chromium）/ downloads.resume（Firefox）（浏览器继续，用户无感）
```

Chromium 的[文件名回调最多等待 15 秒](https://github.com/chromium/chromium/blob/main/chrome/browser/extensions/api/downloads/downloads_api.cc#L965-L966)，[浏览器先计时，再分发事件](https://github.com/chromium/chromium/blob/main/chrome/browser/extensions/api/downloads/downloads_api.cc#L1858-L1867)。扩展从下载开始时间 `startTime` 算起，最多给自动交接 13.5 秒。后台唤醒、事件排队、读取设置、连接检测、Cookie 查询和匹配刷新候选都占用这段时间。

提交新任务或刷新地址前，扩展重新查询浏览器中的下载项。仅当下载仍在进行、未暂停且尚未确定保存路径时才提交。交接失败或时间不足时调用 `suggest` 让浏览器继续。已过期的成功回包不能再取消浏览器下载。

桌面接手后，扩展调用 [`downloads.cancel`](https://developer.chrome.com/docs/extensions/reference/api/downloads#method-cancel) 并核对结果。若浏览器仍在等待文件名且时间充足，最多重试一次取消。只清理确认为 `USER_CANCELED` 的中断记录。若浏览器已保存文件，保留文件和下载记录，在扩展中提示用户检查是否重复。

要点：

- **失败一定可回退**。拿住（Chromium 未 `suggest` / Firefox `pause`）期间浏览器下载还在，只有 Swoop 探测成功才 `cancel`。POST 表单结果、`401`、服务器拒绝 Range 探测等情况都回到浏览器。
- `blob:` / `data:` 直接放行；Firefox `pause` 失败（小文件已完成）直接放行。
- 自动接管同时检查原始链接和最终链接的排除域名。扩展名包含和排除列表默认均为空。可填 `zip`、`.pdf`、`*.tar.gz` 等，以空格、逗号或换行分隔，忽略大小写。排除优先；填写包含列表后，未匹配的文件（含无扩展名文件）由浏览器下载。优先使用浏览器给出的文件名，缺失时取最终 URL 或原 URL 的路径，不用查询参数猜后缀。手动交接仍可选择这些文件。
- 在 HTTP(S) 网页中按住 Alt（macOS 为 Option）点击下载链接，该次下载留在浏览器。内容脚本保留原生点击，记录一次有效期 60 秒的选择。匹配时使用下载开始时间、原始 URL（保留查询参数）和浏览器提供的来源，并在匹配后移除记录。同一链接随后被普通点击时，后一次下载按常规处理。下载事件缺少标签 ID 和来源时，不同标签几乎同时下载同一 URL 的情况只能按时间和 URL 匹配。
- **HTTP(S) 浏览器上下文**：扩展用 `cookies` 权限取该 URL 的 Cookie（含 HttpOnly），连同 `Referer`、浏览器 `User-Agent` 一起传给 Swoop。Cookie 存储：Firefox 自动接管用下载项自带的 `cookieStoreId`（容器），手动提交匹配原标签的 store，无法确认容器时不回退到默认会话；Chromium 自动接管用默认 store（隐身下载不接管）。分区 Cookie（CHIPS）另按顶层站点查询一次并与未分区 Cookie 合并：手动提交在 Chromium 132+ 用 `cookies.getPartitionKey` 取原标签顶层框架的分区键，其余情况按顶层页面的源推断：手动提交为标签 URL；自动接管的下载是顶层导航，浏览器按请求地址自己的站点分区，所以用下载链接（跳转目标用目标自己）的源，而不是发起页面 `DownloadItem.referrer`；浏览器拒绝这个分区站点（例如要求是可注册域名而源带子域名）时，查询失败只会少了分区 Cookie，未分区 Cookie 照常发送。这部分尚未在真实浏览器里验证。隐身手动提交不带 Cookie。
- **手动 FTP(S)**：普通 HTTP(S) 网页的右键链接和本页链接列表可提交 FTP(S) 文件。扩展不查询 Cookie，且不发送 `Referer`、UA 或任何 HTTP 请求头；浏览器下载自动接管与媒体检测仍仅限 HTTP(S)。
- `Referer` 删除凭据与片段，跨源仅保留来源站点，HTTPS 降级不发送；本页链接还按“链接属性（含 `noreferrer`）> 页面 meta（多个时后出现的生效）> 文档响应头 `Referrer-Policy`”的优先级尊重更严格的来源策略。响应头由后台对 `main_frame` 响应记录在 `storage.session`（按标签，只认会成为网页的 HTML/XHTML 或未声明类型的响应；`attachment` 和 `application/octet-stream` 等会变成下载的响应不覆盖，关标签清理），只用于同源的当前页面；逗号分隔时取最后一个可识别的值，meta 旧关键字（`never` 等）按规范映射。UA / Cookie 含控制字符时不发送对应头值。
- 接收模式：Swoop 都先探测，成功后"静默"模式直接加入队列（复用这次探测，按设置在屏幕右下角弹出下载卡片）。"询问"模式下探测 100ms 内没结束就先弹出新建对话框（显示"正在获取文件信息…"，暂不能开始），探测成功再补上文件名/大小，提交时用 `Engine::enqueue_browser_download` 复用这次探测、加入用户选的队列，不再请求一次链接；探测失败或与浏览器的下载对不上时撤下这条链接，交回浏览器下载。
- 询问模式的取消。桌面通过 `/ping` 声明 `ask_wait_secs` 时，自动接管发送 `await_user: true`。用户确认后桌面返回 200 和任务 ID。取消、关窗、删除草稿中的链接或等待超时均返回 409，浏览器继续下载。超时会撤下对应交接。同一链接的多次交接可分别撤回。若确认时所有等待方均已断开或超时，桌面会移除刚建的任务。
- Chromium 普通交接在剩余时间中预留 500 毫秒接收结果，再把剩余毫秒数发给桌面。探测与询问共用这段时间。时间不足时不提交。窗口显示最早到期的倒计时。
- Firefox 暂停下载后可等待桌面确认，询问上限为 120 秒。扩展请求另有 15 秒用于探测和回包，等待时每 20 秒调用一次扩展 API 保持事件页活跃。
- 手动提交（右键、本页链接）没有浏览器下载可以恢复。省略 `await_user` 时，桌面在探测成功后立即返回 200。

### 刷新失效的下载地址

HTTP(S) 下载因服务器返回 403 或 410 失败时，可在任务详情点击「从浏览器刷新地址」。Swoop 打开原来源页，在已开启接管的浏览器中重新点击同一个下载。桌面收到匹配项后，会显示原地址和新地址供用户确认。来源页、文件名或大小缺失时，可在下载属性中手动更新地址。

扩展用浏览器提供的文件名、总大小和来源页匹配原任务。文件名取末级名称并精确比较，大小须为已知正数且相同，来源页比较规范化后的完整 HTTP(S) URL，保留路径和查询参数，移除片段。符合多个任务时交由浏览器下载，并提示先在 Swoop 中取消多余的等待项。信息不全且仍可能对应某个等待任务时，浏览器继续下载。没有匹配项时按普通接管规则处理。

确认后，Swoop 将新地址和请求头用于原任务并重新排队。存在旧分段时，只有强 ETag 与已知大小都相符且服务器支持 Range 才续传，否则从头下载。遇到拒绝、超时、连接中断或待刷新任务已变化，浏览器继续下载。桌面取消或确认到期后，再次尝试前需重新发起刷新。Chromium 刷新地址与普通交接共用从下载开始计算的 13.5 秒时限，剩余不足 11 秒时不提交刷新。Firefox 在下载仍在进行且已接收部分数据时，依据浏览器的可恢复状态、206 响应或 `Accept-Ranges: bytes` 判断能否暂停等待确认。无法可靠恢复时，原下载留在浏览器。

## 4. 本地 HTTP 接口

绑定 `127.0.0.1:51230`（可在设置里改），hyper 实现（reqwest 已依赖 hyper，编译成本近零）。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/ping` | 返回 `{ "app": "swoop", "version": "…", "protocol": 2, "refresh_pending": false, "media_handoff": true, "media_cookies": true, "ask_wait_secs": 120 }`。桌面记录心跳，有任务等待刷新时 `refresh_pending` 为 `true`。 |
| `POST` | `/tasks` | 普通文件、FTP 和媒体共用此接口。200 返回 `{ "id": 12, "file_name": "...", "size": 1234 }`（询问模式不等用户时 `id` 为 `null`），4xx/5xx 返回 `{ "error": "..." }` |
| `GET` | `/refresh` | 200 返回 `{ "candidates": [{ "id": 12, "filename": "file.zip", "size": 1234, "referrer": "https://example.com/page" }] }`。仅包含桌面已登记的待刷新任务，`referrer` 为完整来源页。 |
| `POST` | `/refresh` | 提交与待刷新任务匹配的浏览器下载，请求等待桌面用户确认。更新原任务并重新排队后返回 200 `{ "id": 12 }`。 |

以上接口均无需 `Authorization` 请求头。新版扩展支持协议 2，也能识别未声明协议版本的 0.8.x 桌面端。若旧测试版的 `/ping` 返回 `paired: false`，扩展会提示更新桌面端，并在读取 Cookie 前将自动下载交还浏览器。提交或查询刷新候选时收到 401 也会提示更新桌面端。

`POST /tasks` 请求体示例

```json
{
  "url": "https://files.example.com/file.zip",
  "referrer": "https://example.com/",
  "source_page": "https://example.com/page",
  "filename": "file.zip",
  "headers": [["Cookie", "a=1; b=2"], ["User-Agent", "Mozilla/5.0 ..."]],
  "mime": "application/zip",
  "size": 1234,
  "redirect_cookies": [["https://cdn.example.com", "s=1"]],
  "await_user": true,
  "handoff_timeout_ms": 12500
}
```

协议样例集中在 `extension/test-fixtures/bridge-protocol.json`：扩展测试断言自己发出的请求与样例逐字段相同，`bridge.rs` 测试断言桌面认得样例里的每个字段（测试构建拒绝未知字段，发布构建仍忽略未知字段以兼容更新的扩展）、`/ping` 声明的能力与样例一致。改协议先改这个文件。

- `redirect_cookies`（可选）：浏览器下载跳转到其他源时，附带那个源的 Cookie。跳转目标取 `DownloadItem.finalUrl`；Firefox 的下载项没有这个字段，且 `url` 已是跳转后的地址，扩展用 `webRequest.onBeforeRedirect` 在内存里记最近 60 秒、最多 200 条重定向，按这个地址倒着找回原始链接（同一地址由几处跳来时取最近一次），原始链接交给 Swoop，跳转后的地址作为跳转目标。已登录站点常这样跳（download.oracle.com → edelivery.oracle.com）。Swoop 跨域跳转时照旧丢弃原 Cookie，只在请求对应源时带上它自己的 Cookie；任务里以内部头 `x-swoop-redirect-cookie: <origin> <cookie>` 持久化，从不原样发出。
- `await_user`（可选）：见第 3 节“询问模式的取消”。409 的 `error` 说明是用户取消还是等待超时。
- `handoff_timeout_ms` 是可选的整数，范围为 1–13000。从桌面收到请求起计时，不能延长原有各阶段的上限。0 表示已过期，返回 409。负数、超出上限或类型错误返回 400。省略时只应用各阶段上限。
- `source_page`（可选）：完整的 HTTP(S) 来源页，去掉凭据与片段，仅作为任务元数据保存和匹配。实际 HTTP 请求的 `Referer` 仍由 `referrer` 与浏览器来源策略决定。

- FTP(S) 仅通过手动入口发送，例如 `{ "url": "ftp://files.example.com/archive.zip", "headers": [] }`，不带 `referrer`。桌面按 FTP 默认配置探测并接收匿名下载；`ftps://` 使用隐式 TLS 且验证证书。需要账号的站点应在桌面新建任务中填写独立 FTP 凭据，不能把用户名或密码放进 URL。扩展不接受 FTP 目录、查询参数、控制字符或 `;type=` 指令；被拒绝的凭据 URL 不写入链接列表，最近结果也会清除用户名和密码。
- `mime` / `size` 可选，来自 `DownloadItem`。Swoop 用 GET 重探后核对：浏览器下的不是网页、Swoop 却拿到 `text/html`（POST 表单、未登录跳转页），或两边大小都已知但不相等，就返回 422，浏览器继续下。右键菜单不传这两个字段。
- `filename`（可选）是浏览器的末级文件名，用于之后的刷新匹配。原任务保存时的默认名称仍由 Swoop 探测结果（Content-Disposition / URL）决定。
- `media` 可选，且只能为 `"hls"` 或 `"dash"`：网页媒体候选中的清单必须携带此字段，交给桌面媒体窗口由用户继续操作，不能把清单文本作为普通下载完成。成功仍返回有效的 `file_name`、`size`（可空），表示桌面已接收，不代表下载完成。普通音视频不传此字段。媒体窗口如果拒绝凭据头、受保护内容或不支持的输入，扩展逐项显示实际错误；不擅自丢掉 Cookie 后重试。
- `media_cookies`（可选，仅与 `media` 同用）：`[{ "name", "value", "path", "secure", "expires"? }]`，`expires` 为 Unix 秒。桌面 `/ping` 声明 `media_cookies: true` 时，扩展把清单 URL 的 Cookie 以这个字段交出，`headers` 里不再带 `Cookie`；桌面转成只授予清单精确源的 `MediaSessionAuth`（按路径、Secure、过期时间逐请求核对，子域名不继承），只在内存里交给媒体窗口，不写数据库，用户改了媒体地址即作废，手动填写的“本次登录”优先。名称或值含 `;`、`,`、引号、空白、非 ASCII 等无法安全发送的字符的 Cookie 逐条丢弃，超过 64 条或总长 32 KB 的部分也丢弃，其余照常授予；浏览器照常发送这类 Cookie（例如同意横幅的 `cookieyes-consent`），不能因为它让整个清单交接失败。旧桌面没有这个能力时仍按 `Cookie` 头发送（旧桌面对带 Cookie 的清单返回 422）。
- 发出带 `media` 的任务前，扩展必须确认 `/ping` 的 `media_handoff` 严格为 `true`；未声明的旧桌面仅提示更新，不能依靠旧服务忽略未知 JSON 字段的行为。

刷新提交沿用常规下载的 `url`、`referrer`、`headers`、`redirect_cookies` 字段，并要求 `id`、`filename`、`size`、`source_page`。扩展在 `/ping` 明确返回 `refresh_pending: true` 时才读取候选，提交命中项后等待桌面确认。等待确认超时返回 408，用户取消、任务失效、另有确认进行或匹配存在歧义时返回 409，匹配信息或地址无效、更新失败时返回 422。确认成功表示重新入队，浏览器此时才取消自有下载。

**安全边界**

- 只绑定回环地址。开启后，其他本机程序和扩展也可以提交下载，查看待刷新任务的文件名、大小和完整来源页 URL。替换地址仍需在桌面确认。
- `Host` 必须为 `127.0.0.1` 或 `localhost`，端口须与监听端口一致。
- `Origin` 允许缺省（本机脚本），或以 `chrome-extension://`、`moz-extension://` 开头。网页的 `http(s)://` 来源和 `null` 来源均返回 403。
- `POST /tasks` 与 `POST /refresh` 要求 `Content-Type: application/json`，网页的"简单请求"表单带不了这个类型。
- 桌面 CLI 和 aria2 RPC 使用各自的控制端口和凭据设置，独立于浏览器桥接。
- 请求体上限 64 KB。超时按请求计：请求头 10s（空闲的 keep-alive 连接也按它关闭）、请求体 10s、探测 10s、询问等待 `ask_wait_secs`、刷新确认 10s；不给整条连接设寿命，复用连接上的探测不会被半路截断。
- 关闭集成或改端口时停止监听，进行中的请求回 503（等待中的对话框撤下这条链接），已打开的 keep-alive 连接随即关闭，不会再建任务。
- 绑定失败时区分原因：端口被其它程序占用，或落在 Windows 保留的端口段里（Hyper-V、WSL、Docker 等会保留动态端口区的若干段，绑定返回权限不足）；两种情况都在提示里给出一个当前能绑定、位于动态端口区之下的端口，需要在桌面设置和扩展设置里同时改。

**本机数据**

为支持续传与地址刷新，桌面将任务的 Cookie 请求头和来源页保存在用户数据目录的 `swoop.db` 中。扩展端口和接管规则等偏好可随浏览器账号同步。详见[隐私说明](../PRIVACY.md)。

## 5. 代码改动

### 5.1 `crates/core`

- `AddOptions` 新增 `headers: Vec<(String, String)>`；`probe` 和 `engine.rs` 的分段请求（`client.get(...)` 处）都附加这些头。按请求设置的 `User-Agent` 会覆盖 `Config.user_agent`。
- `TaskRecord` / `TaskShared` 增加 `headers`；`tasks` 表加列 `headers TEXT NOT NULL DEFAULT '[]'`（JSON）。按现有约定用 `CREATE TABLE IF NOT EXISTS` + 启动时 `ALTER TABLE ... ADD COLUMN` 的幂等补列。
- 新增 `Engine::probe_url(url, headers) -> Result<ProbeInfo>`，供 bridge 在不建任务的情况下探测。`ProbeInfo` 导出到 crate 根。
- 测试（`crates/core/tests/`）：本地服务器要求 `Cookie: token=1` 否则 403，验证带 headers 的任务能完成、不带的失败；验证 `probe_url` 返回文件名和大小。

### 5.2 `crates/app`

- `bridge.rs`：在 tokio runtime 上起 hyper 服务，持有 `Arc<Engine>` 和一个 `mpsc::Sender<BridgeEvent>`。事件：`Added`（静默模式已入队）、`AskPending`（询问模式先弹对话框）、`Ask { probe, reply }`（探测结果；`reply` 只在浏览器等用户决定时存在，丢弃即取消）、`AskWithdrawn`（探测失败、等待超时、浏览器断开或集成关闭时撤下链接）、`Media { source, auth }`（媒体清单与浏览器 Cookie）、`RefreshProposed` / `RefreshFinished`（刷新确认及收尾）。
- `app.rs`：`poll_bridge()` 在 `logic` 里轮询。静默模式只弹卡片或吐司；询问模式把事件交给 `AddDialog`，提交时 `Engine::enqueue_browser_download` 复用探测并回答等待中的扩展。
- 设置页的浏览器扫描、一键安装与引导都在后台线程执行（扫描要枚举卸载注册表，MSIX 仅在用户请求引导时导出扩展包；引导会解压扩展、打开浏览器扩展页和资源管理器），完成后唤醒界面。
- 设置键有 `bridge_enabled`（默认开）、`bridge_port`（默认 51230）、`bridge_mode`（`silent` / `ask`，默认 `silent`）。
- 「设置 → 集成」可修改端口与接收模式，查看最近一次心跳。
- 端口被占用或被系统保留时吐司报错（附可用端口建议），不阻塞启动。

### 5.3 `extension/`

```
extension/
├── package.json          # esbuild、typescript、vitest、@types/chrome
├── tsconfig.json
├── esbuild.config.mjs    # 产出 dist/，--watch 开发
├── public/
│   ├── manifest.json     # MV3
│   ├── popup.html / options.html / welcome.html
│   └── icons/
└── src/
    ├── background.ts     # service worker：下载接管流程、右键菜单、ping 心跳
    ├── api.ts            # /ping、/tasks、/refresh 封装
    ├── rules.ts          # 纯函数：接管规则与刷新匹配
    ├── cookies.ts        # 按 store / 分区取 Cookie，拼 header 或给媒体结构化 Cookie
    ├── page-policy.ts    # 记录文档响应头 Referrer-Policy
    ├── popup.ts          # 总开关、连接状态、最近一次结果
    ├── options.ts        # 端口、域名与扩展名规则、大小阈值
    ├── welcome.ts        # 欢迎页：连接检测、功能速览
    └── rules.test.ts
```

- `manifest.json` 权限：`downloads`、`cookies`、`contextMenus`、`storage`、`alarms`、`activeTab`、`scripting`、`webRequest`；`host_permissions`：`<all_urls>`（Cookie / 响应元数据）、`http://127.0.0.1/*`。HTTP(S) 页面及其 HTTP(S) 子框架加载点击监听器。仅在用户点击批量下载入口时提取网页链接；媒体监听为非阻塞只读，不申请 `webRequestBlocking`。
- 每次接管前都现 ping 一次（800ms 超时）再决定是否拿住下载，不依赖可能过期的心跳缓存；本机端口未监听时连接被拒是瞬时的。
- 交给 Swoop 的是原始链接（Chromium 的 `item.url`，Firefox 由重定向记录倒推）而不是跳转后的地址：重定向后的签名链接常常几分钟就过期，续传时需要从原始链接重新走一遍。
- 隐身窗口的下载不接管；右键菜单在隐身窗口里可用但不带 Cookie，避免把隐身会话写进 `swoop.db`。
- 右键菜单"用 Swoop 下载"：`contexts: ["link", "image", "video", "audio"]`，直接 POST，不经过 `downloads`。
- 徽标：已连接无标；断开显示灰点；上一次交接失败显示 `!`，popup 里给出原因。询问模式下用户在 Swoop 里取消或没有确认（409）是交回浏览器，不算失败，不显示 `!`，也不覆盖上一次结果。
- 排除域名默认空；大小阈值默认关闭，规则保持可预期。

### 5.4 本页链接与双浏览器构建

- 弹窗与网页右键菜单均提供「下载本页链接…」。仅读取主文档的 `a[href]`、`area[href]`，支持相对路径及 `<base>`，不扫描脚本、图片、音视频资源或 iframe。
- 来源页面仍须为 HTTP(S)，目标保留 HTTP(S) 和 FTP(S) 文件链接；删除片段后去重，排除当前页面。HTTP(S) 查询参数保留；FTP(S) 含查询参数时拒绝。默认不勾选，支持名称/网址搜索、扩展名过滤、当前结果全选/取消；网页标题一律按纯文本渲染。
- 并发数可配置 1–6（默认 2），去重后链接上限 100–10000（默认 2000）；扫描最多为该上限的 10 倍，达到限制时显示截断。每条调用原有 `/tasks`，显示真实响应；停止仅停止后续提交，已发出项等待响应。
- 成功与失败结果保留在 `storage.session`，刷新列表仍能识别成功项；同一批次同一链接并发提交共享请求，失败项可以手动重试。超时或响应丢失无法证明桌面端没有建任务，界面提示先检查桌面任务列表，不自动重试。
- 链接上下文最多保留 4 批、有效期 24 小时，浏览器退出清空；不在扩展 session 中保存 Cookie。原页面关闭、URL 变化、链接不属于该批次时拒绝新的提交。停用时入口和提交均受限，运行中的批次停止后续任务。
- `npm run build` 同时产出两个包；`npm run build:chromium`、`npm run build:firefox` 可单独构建。Firefox 使用 `background.scripts`、稳定 Gecko ID、数据传输声明；Chromium 使用 `background.service_worker`。开发监视默认只构建 Chromium。
- Chromium 通过扩展管理页加载 `dist/`；Firefox 开发验证通过 `about:debugging` 临时加载 `dist-firefox/manifest.json`。Firefox 正式分发签名与商店发布未完成。[Firefox 清单规则](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/browser_specific_settings)

### 5.5 网页媒体候选

- 通过 `webRequest.onHeadersReceived` 查看 HTTP(S) GET 的 200/206 响应元数据，以 URL 后缀或 Content-Type 识别普通音视频、HLS、DASH。只读观察在 MV3 可用；无需阻塞权限。[Chrome webRequest 文档](https://developer.chrome.com/docs/extensions/reference/api/webRequest)
- 不取响应体、不获取密钥/许可证、不自动建立下载。忽略后台请求（tabId < 0）、隐身标签、排除域名、失败响应、HTML/JSON、常见媒体分片和 `.key`。仅有响应元数据不能判断清单是否含 DRM，具体支持与保护检查由桌面媒体流程处理。
- 候选按标签页和完整请求 URL（去片段、保留查询签名）去重，最新检测置前；Range 响应从 Content-Range 取总大小，不把局部 Content-Length 当总大小。HLS/DASH 不传清单文本大小。
- 弹窗「网页媒体」显示当前页候选数，点击打开可筛选多选的媒体列表。普通音视频进入 HTTP 下载；HLS/DASH 附 `media` 字段进入桌面媒体窗口。实际提交前再次检查原页/总开关/媒体开关，成功项遵循已有批次防重规则。
- 可配置检测开关（默认开）、每页 10–500 条（默认 100）、保留 1–1440 分钟（默认 60）。总缓存再限制为 24 个标签页、2000 条、约 2 MiB 候选 JSON；达到上限优先清理较旧标签。关闭标签、导航离开、关闭检测或全局接管时清理；心跳及打开弹窗时清理过期记录。只存在浏览器 session，不保存响应体或 Cookie。

### 5.6 欢迎页

- `welcome.html` 在首次安装、或主/次版本号变化的更新时由后台打开（`rules.ts` 的 `shouldOpenWelcome`；0.x 阶段次版本即视为大版本）。补丁更新、浏览器更新不打开。弹窗顶部「使用指南」可随时再进入。
- 内容：桌面端下载入口（GitHub Releases）、实时连接检测、四项功能速览（自动接管、右键、本页链接、网页媒体）和小贴士。页头可切换语言（立即写入 `storage.sync.language`）并进入设置。
- 连接检测复用后台的 `refresh` 消息（同时刷新徽标）；未连接时每 3 秒重试，标签页不可见时暂停，切回立即检测；已连接后停止轮询。总开关关闭时提示到弹窗开启，不发起检测。

### 5.7 中英文界面

- 设置页可选择「简体中文 / English」，对应 `storage.sync.language = "zh-CN" / "en-US"`，默认中文。缺失或非法值回到中文；选择后先预览，点击「保存」持久化，重开页面与重启浏览器后恢复。
- 弹窗、链接/媒体选择页、设置页、工具栏状态、右键菜单及扩展自身错误支持双语；保存语言时已打开的页面同步刷新。切换语言保留筛选、选择、进行中的批次和提交结果。文件名、网页标题、URL 与外部服务返回的错误原文保留。
- 安装、浏览器启动、语言变更都会刷新右键菜单；重建按顺序执行，菜单 ID 与消息/下载协议不变。网页提取函数仍自包含，不依赖翻译模块或扩展闭包。
- 两种构建均携带 `_locales/zh_CN`、`_locales/en` 和 `default_locale: "zh_CN"`。浏览器扩展管理页的清单描述由浏览器自身语言选择；扩展页面和菜单使用上面的独立设置。[Chrome i18n 规则](https://developer.chrome.com/docs/extensions/reference/api/i18n)、[Firefox default_locale](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/default_locale)。

## 6. 边界情况

| 情况 | 处理 |
| --- | --- |
| Swoop 未运行、浏览器集成关闭或端口不一致 | 探测未通过即放行（Chromium `suggest` / Firefox 不 `pause`），浏览器正常下载 |
| 下载来自 POST 表单 | Swoop 用 GET 探测失败 → 4xx → 浏览器 `resume` |
| 需要登录 | Cookie 已透传；仍 401 → 回退浏览器 |
| 服务器不支持 Range | 探测成功（200 + 单连接）→ Swoop 单线程下载 |
| `blob:` / `data:` | 放行 |
| FTP(S) 文件 | 仅手动右键/本页链接提交，无 HTTP 上下文；自动下载事件放行 |
| Firefox `pause` 报错（已完成） | 放行 |
| 同一 URL 已在 Swoop 队列 | 同一页面批次已成功项不重复提交；不同批次、右键与自动接管不作全局去重 |
| 端口被其它程序占用 / 被系统保留 | 启动吐司报错并给出可用端口，设置页显示原因并可改端口；不把开关写成关闭，下次启动端口空出来会自动恢复 |
| GET 重探拿到网页 / 大小不符 | 422 → 浏览器 `resume` |
| 询问模式下用户取消、关窗或删掉这条链接 | 自动接管并请求等待确认时返回 409，浏览器继续下载 |
| 询问等待超过 `ask_wait_secs` 或用完 `handoff_timeout_ms` | 返回 409 并撤下对应交接，浏览器继续下载。对话框保留其他仍在等待的交接。 |
| 用户关闭集成时有请求在等 | 503 → 浏览器继续下载，对话框撤下这条链接 |
| Firefox 下载在 `pause` 前已完成（本机/极快的小文件） | `pause` 报错 → 放行 |

## 7. 分阶段与验收

1. **core：headers 透传**。`cargo test --workspace` 新增用例通过；现有 db 升级后 `headers` 列存在且旧任务可加载。
2. **app：桥接服务和设置**。不带 `Authorization` 即可访问 `/ping`、向 `/tasks` 提交有效下载、查询和提交 `/refresh`。确认替换地址前，原任务不变。携带网页来源或错误 `Host` 的请求返回 403。
3. **extension：Chromium 版**。开发者模式加载 `extension/dist/`；验收清单：
   - 页内打开 PDF 不触发任何事；在阅读器点保存 → Swoop 接管。
   - 普通 `attachment` 下载 → 浏览器下载栏闪一下后消失，Swoop 吐司出现。
   - 退出 Swoop 后下载 → 浏览器正常完成。
   - 需要登录的站点（如 GitHub 私有 release）→ Swoop 下载成功。
   - 右键链接 → "用 Swoop 下载"可用。
4. **Firefox**。已产出 `background.scripts` 变体；`browser.*` 命名空间使用 `globalThis.browser ?? chrome`。需加载到 Firefox 实测权限授予、Cookie、右键菜单、暂停/接管/回退。

## 8. 验证记录

### 2026-12-27 · Windows 免密钥桥接

- 37 项桌面桥接测试和 141 项扩展测试通过，覆盖无认证头的探测、下载提交、刷新候选查询和地址更新。桌面仍会拒绝网页来源，更新原任务地址仍需确认。
- 在隔离环境中用 Chromium 156 加载 `extension/dist/`，与 Swoop 桌面进程联调。两端存有不同的旧令牌，仅设置相同端口就能连接。静默接管后，桌面保存了一个与样本逐字节一致的 524,288 字节文件，浏览器没有留下文件或下载记录。
- [Chromium 扩展烟测](../scripts/smoke-chromium-extension.cjs)的模拟桌面会拒绝带有 `Authorization` 的请求。首次与编译并行运行时，交接成功后浏览器目录仍有文件。用临时扩展副本延迟文件名事件，等 Chromium 报告下载完成后再交给原处理器，复现了重复提交和误清历史。修复后该场景没有发出 `POST`，浏览器保留一份完整文件和对应记录。正常接管时浏览器进入 `interrupted`，409 和响应迟到时浏览器均能继续下载。

### 2026-12-12 · 0.9.0 早期集成版（历史记录）

- 扩展 13 个测试文件共 126 项通过。桥接覆盖未配对请求、重置令牌、探测和询问共用时限、超时撤回及迟到确认。对话框测试覆盖同一链接的不同请求头、来源页及分别撤回。
- 在 macOS 上用 Chrome for Testing 153.0.8010.12 加载 `extension/dist`，从设置页配对运行中的本地桌面测试进程。静默模式仅桌面保存文件，询问超时仅浏览器保存文件。两份样本均为 524,288 字节且 SHA-256 一致。
- [Chromium 扩展烟测](../scripts/smoke-chromium-extension.cjs)使用临时浏览器配置和本机模拟桌面，分别检查成功、409 和响应迟到。三个场景各提交一次。成功时浏览器记录和文件均清空，两次回退的内容逐字节对应同一个样本。脚本不启动 Swoop，也不连接正在使用的桌面实例。
- 更新后仍需实测 Firefox、Windows、登录站点、交互取消与过期链接刷新。旧分支的刷新验收见[施工单](work-orders.md)。

在仓库根目录运行以下命令。需要已安装扩展开发依赖、可由 Node 找到的 Playwright 和能加载扩展的完整 Chromium。可用 `NODE_PATH` 指向已有的 `node_modules`，用 `SWOOP_GRABBER_CHROMIUM` 指定 Chrome for Testing 的可执行路径。

```bash
(cd extension && npm run build)
node scripts/smoke-chromium-extension.cjs
```

### 2026-10-11 与 2026-12-06 的历史结果

以下第一组为既有接管功能的历史记录，不能代替新增批量入口与 Firefox 的实测：

- `cargo test --workspace`：含带 Cookie 的端到端下载、`probe_url`、旧库补列、桥接的 Origin/Host/请求体/端口占用等用例。
- 实机：Swoop（隔离 HOME）+ curl：建任务、文件一致、恶意 Origin/Host 403、探测 404 → 422、端口被占用只报错不崩。
- 扩展：Chrome for Testing 无头加载 `extension/dist/`，限速本地服务器上点 `download` 链接：
  - Swoop 在线 → 浏览器下载被取消并清除，Swoop 下完与源文件逐字节一致，UA / Referer 已透传；
  - Swoop 未运行 → 浏览器正常下载，徽标灰点；
  - Swoop 在线但探测 403 → 浏览器下载恢复（`paused: false`），徽标 `!`，popup 显示原因。
- 尚未实测：真实登录站点（如 GitHub 私有 release）、页内 PDF 阅读器点保存、右键菜单、Chrome「下载前询问保存位置」开启时的行为、询问模式下的对话框（需要实际看界面）。

本轮新增功能验证：

- 中英文收尾验证：`cd extension && npm test` 共 10 个测试文件、65 项通过；`npm run typecheck` 通过。测试包含设置页真实 `change/click` 事件、存储失败、保存后模块重载恢复语言、弹窗状态与错误切换、运行中批次切换语言保留选择/停止/结果、菜单安装/启动/并发语言事件、静态文案及占位符覆盖、自包含注入函数执行。测试中实际运行 esbuild 的双目标构建，核验两包 manifest、语言 JSON、页面脚本与图标资源齐全。测试使用 DOM 和浏览器 API 替身，不作为浏览器实机验收。
- `cd extension && npm test`：8 个测试文件、53 个测试通过，覆盖链接提取/去重/过滤、真实 DOM 交互、总开关、并发与停止、失败重试、刷新后成功防重、后台入口权限、Cookie 容器选择、来源策略、接口数据、媒体识别/Range 大小/去重/过期/并发捕获/禁用/关标签清理、HLS 显式媒体交接/旧桌面能力保护与双 manifest。新增 FTP(S) 文件目标过滤、右键/本页链接的空请求头、无 Cookie 查询、来源页限制、凭据拒绝与记录脱敏；自动接管仍排除 FTP(S)。
- `npm run typecheck`、`npm run build`：通过；产出 Chromium `dist/` 与 Firefox `dist-firefox/`。
- `cargo test -p swoop-app --bin swoop --locked bridge::tests::`：12 项通过，含真实回环 FTP 控制服务的匿名探测和 Ask 事件（文件名/大小/空 headers），以及 FTP/FTPS 携 UA、Cookie、Referer、内嵌凭据或媒体标记时在联网前拒绝。无外部 FTP 依赖；此处不代表 FTPS TLS 握手或浏览器菜单已经实机验收。
- 后台测试使用浏览器 API 与 HTTP 响应替身，验证请求 JSON 与 Rust 桥接协议一致；不代表 Firefox、Windows 或新增批量入口已通过真实浏览器验收。
- 待验：macOS Chrome/Firefox 的新批量、手动 FTP(S) 和媒体入口、真实播放响应捕获、清单进入桌面媒体窗口、真实 Cookie 登录/容器/分区 Cookie、浏览器权限拒绝与服务工作线程回收、中英文菜单/页面实机切换；Windows 上的浏览器与桌面联动实机验收同样尚未进行。

2026-12-06 补充（仅自动化，未做真实浏览器验收）：

- 扩展单元测试覆盖共享协议样例（自动接管、Firefox 容器 + 重定向还原、本页链接、FTP、媒体结构化 Cookie）、询问模式 409 回退与旧桌面不发 `await_user`、分区 Cookie 查询、响应头来源策略的记录/优先级/清理、meta 只查一次、重定向记录的过期/成环/容量。`scripts/package-crx.test.mjs` 用临时密钥独立解析并验证 CRX3 签名，覆盖篡改检测。正式发布须使用固定密钥。
- `bridge.rs` 测试覆盖：`/ping` 能力与样例一致、样例请求字段全部可识别、媒体 Cookie 转 `MediaSessionAuth`、无法安全发送或超量的 Cookie 逐条丢弃而交接照常成功、询问模式等待确认后只探测一次（本地文件服务器计数：探测 1 次 + 下载 1 次）、取消回 409、等待超时撤下、停止时等待中的请求回 503 且旧 keep-alive 连接不再被服务、保留端口的报错与端口建议。
- 未验：真实 Chromium/Firefox 中询问模式取消后浏览器继续下载、Firefox `cookieStoreId` 与重定向还原、CHIPS 分区 Cookie 的实际命中、页面响应头策略、Hyper-V 保留端口下的真实报错。

## 9. 待定项

- 默认端口 `51230` 位于 Windows 动态端口区（49152–65535），可能被 Hyper-V/WSL 保留；目前给出明确报错和可用端口建议。若要迁出动态区，桌面与扩展的默认值必须一起迁移，且要照顾已装旧扩展（例如扩展在默认端口失败时探测少量候选端口）。
- 扩展是否发布到 Chrome Web Store。不影响代码，先以开发者模式加载。
