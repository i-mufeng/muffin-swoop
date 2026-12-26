# Swoop 浏览器扩展上架资料

## Chrome Web Store

商品名称为 **Swoop**。简短说明取自扩展的清单本地化，详细说明分别填入简体中文和英语商品页。扩展需配合桌面端使用。[Chrome 商品页填写指南](https://developer.chrome.com/docs/webstore/cws-dashboard-listing)

### 简体中文

**简短说明**

把浏览器下载交给 Swoop 多连接下载器；Swoop 未运行时不影响浏览器下载。

**详细说明**

用 Swoop 桌面端管理浏览器里的下载。符合规则的 HTTP(S) 下载会自动交给 Swoop。桌面端未运行或无法接手时，浏览器会继续下载。

- 右键发送链接、图片、音频或视频，也可以从当前网页选取多个文件链接，一次交给 Swoop。
- 在工具栏打开「网页媒体」，查看当前页检测到的音视频文件及 HLS、DASH 候选，选择后交给桌面端。
- 按网站、扩展名或文件大小设置接管规则。按住 Alt（macOS 为 Option）点击链接，让浏览器直接下载。

为使已登录站点的下载继续有效，扩展会把下载 URL 和相关站点的 Cookie 等请求信息交给本机 Swoop。

需要在同一台设备上安装并运行 [Swoop 桌面端](https://github.com/i-mufeng/muffin-swoop/releases)。开启桌面端的浏览器集成后，两端端口一致即可自动连接，无需密钥。

### English

**Short description**

Send browser downloads to Swoop. Downloads stay in the browser when Swoop is not running.

**Detailed description**

Manage browser downloads with the Swoop desktop app. Eligible HTTP(S) downloads are handed off automatically. If the desktop app is closed or cannot accept a download, Chrome continues it.

- Right-click a link, image, audio file, or video to send it to Swoop, or select several file links from the current page and send them together.
- Open Page media from the toolbar to see audio and video files and HLS or DASH streams detected on the current page. Choose which ones to send to the desktop app.
- Filter downloads by site, file extension or size. Hold Alt (Option on macOS) when clicking a link to keep the download in your browser.

To keep downloads working on sites where you are signed in, the extension sends the download URL and relevant request information, including site cookies, to the local Swoop app.

Requires the [Swoop desktop app](https://github.com/i-mufeng/muffin-swoop/releases) running on the same device. Enable browser integration in the desktop app. The extension connects automatically when both ports match. No key is required.

## Firefox Add-ons（AMO）

商品名称为 **Swoop**。以下文案可用于自分发安装页，也适用于将来选择 AMO 公开上架时的 Summary 和 Description。

### 简体中文

**摘要**

把 Firefox 下载和网页文件链接交给本机 Swoop 下载器。

**详细说明**

Swoop 把符合规则的 HTTP(S) 下载交给同一台设备上的 Swoop 桌面端。桌面端未运行或无法接手时，Firefox 会继续下载。你可以右键发送单个链接，或从当前页选取多个文件链接批量发送。「网页媒体」可列出当前标签页检测到的音视频文件和 HLS、DASH 候选，供你选择。扩展设置提供排除网站、最小下载大小、接管开关和媒体检测开关。

交接时，扩展会把下载 URL 和相关请求信息发给本机桌面端。请求信息可能含来源页和目标站点的 Cookie，用于保持站点登录状态。

需要 Firefox 140 或更新的桌面版，以及已启动的 [Swoop 桌面端](https://github.com/i-mufeng/muffin-swoop/releases)。开启桌面端的浏览器集成后，两端端口一致即可自动连接，无需密钥。

### English

**Summary**

Send Firefox downloads and page links to the Swoop download manager on your device.

**Description**

Swoop hands eligible HTTP(S) downloads to the Swoop desktop app on the same device. Firefox continues the download if the app is closed or cannot accept it. Right-click to send an individual link, or select multiple file links from the current page and send them together. Page media lists audio and video files and HLS or DASH streams detected in the current tab so you can choose what to send. Settings let you exclude sites, specify a minimum download size, and turn off handoff or media detection.

The extension sends the download URL and relevant request information to the local app. This may include the referring page and cookies for the download site to preserve your signed-in session.

Requires Firefox 140 or later for desktop and the [Swoop desktop app](https://github.com/i-mufeng/muffin-swoop/releases) running on the same device. Enable browser integration in the desktop app. The extension connects automatically when both ports match. No key is required.

## 单一用途与权限理由

**单一用途** · 将浏览器下载和用户选择的网页文件交给同一设备上的 Swoop 桌面下载器。

**Single purpose** · Hand off browser downloads and files selected on web pages to the Swoop desktop download manager on the same device.

| 清单权限 | 简体中文 | English |
| --- | --- | --- |
| `downloads` | 识别浏览器发起的下载，在桌面端成功接手后取消该下载并清除对应的浏览器记录。交接失败时放行，Firefox 会恢复为交接而暂停的下载。 | Detect browser downloads, then cancel and clear the corresponding entry once the desktop app accepts the handoff. If the handoff fails, let the browser continue or resume the paused download in Firefox. |
| `cookies` | 提交 HTTP(S) 下载时，读取匹配目标 URL 的 Cookie，交给本机桌面端保持站点登录。浏览器下载跨源重定向时，可另外传递目标源的 Cookie，供该源请求使用。 | When handing off an HTTP(S) download, read cookies that match the target URL so the local app can preserve the website session. A cross-origin browser download redirect can carry cookies scoped to the redirect destination. |
| `contextMenus` | 添加右键入口，用于发送链接或媒体、打开本页链接选择列表。 | Add context menu actions to send a link or media item and to open the current page's link picker. |
| `storage` | 通过浏览器的同步存储保存偏好，在会话存储中暂存连接状态、交接结果、本页链接和媒体候选。 | Save preferences in sync storage and keep connection status, handoff results, page links, and detected media in browser session storage. |
| `alarms` | 定期检查本机 Swoop 是否在线，更新工具栏连接状态并清理过期的媒体候选。 | Periodically check whether the local Swoop app is available, update the toolbar status, and clear expired media entries. |
| `activeTab` | 响应用户在工具栏或右键菜单选择「下载本页链接」的操作，定位当前标签页。 | Access the current tab when the user opens the page link picker from the toolbar or context menu. |
| `scripting` | 用户打开本页链接入口时，在当前页主文档运行随扩展打包的链接提取函数，读取链接供用户筛选。 | Run the packaged link extractor in the current page's main document when the user opens the link picker. |
| `webRequest` | 只读观察 HTTP(S) 响应状态、URL 和响应头，识别当前标签页的音视频或清单候选。媒体需用户选择后才交给桌面端。 | Observe HTTP(S) response status, URLs, and headers to identify media files or manifests for the current tab. Media is handed off only after the user selects it. |
| `<all_urls>` | 下载链接、重定向和媒体资源可能来自不同站点或 CDN。扩展在 HTTP(S) 页面识别来源页和 Alt/Option 点击，查询匹配的 Cookie 并检测媒体响应。 | Downloads, redirects, and media assets can use different sites or CDNs. The extension uses host access on HTTP(S) pages to match source pages and Alt/Option-clicks, look up relevant cookies and detect media responses. |
| `http://127.0.0.1/*` | 显式声明本机桥接地址。扩展通过此地址检查桌面端状态和发送任务，端口由用户设置。此地址也在 `<all_urls>` 的匹配范围内。 | Declare the loopback address for checking desktop app availability and sending tasks on the configured port. This address is also covered by the all-hosts pattern. |

Chrome 的远程代码字段选否。执行的代码随扩展打包，媒体检测只读取响应元数据。 [Chrome 隐私字段指南](https://developer.chrome.com/docs/webstore/cws-dashboard-privacy)

## 隐私披露

隐私政策 URL 使用项目公开的 [PRIVACY.md](https://github.com/i-mufeng/muffin-swoop/blob/main/PRIVACY.md)。送审前核对公开版本已包含本机桥接、链接点击、来源页、Cookie 与本地存储说明。Chrome 要求披露在本机处理的用户数据，按实际用途覆盖身份验证信息（Cookie）、网页浏览活动（URL、来源页）和网站内容（用户选取的链接及响应元数据）。同时核对开发者后台的其他数据类别，并在公开政策中明确遵守 Chrome Web Store User Data Policy 的 Limited Use 要求。 [Chrome 用户数据常见问题](https://developer.chrome.com/docs/webstore/program-policies/user-data-faq) · [Chrome Web Store 政策](https://developer.chrome.com/docs/webstore/program-policies/policies)

**简体中文**

扩展通过本机回环地址 `127.0.0.1` 将下载交给 Swoop 桌面端。交接时会发送下载 URL，并视下载类型附带来源页、浏览器 User-Agent、文件类型、大小和相关站点的 Cookie。桌面端使用这些数据请求目标站点，任务记录可能在本机保留来源页、请求头和 Cookie，以便续传和刷新过期地址。桥接无需密钥，其他本机程序和扩展也能提交下载，并读取待刷新任务的文件名、大小和完整来源页 URL。网页媒体检测和链接选择在浏览器内运行，候选和交接结果暂存在浏览器会话中。扩展偏好可按浏览器账号的同步设置在设备间同步。Swoop 开发者不会收到这些数据。扩展没有广告、追踪或遥测。

**English**

The extension hands downloads to the Swoop desktop app over the loopback address `127.0.0.1`. A handoff includes the download URL and may include the referring page, browser user agent, file type and size, and relevant website cookies. The desktop app uses this information to request the download. Local task records may retain source pages, request headers and cookies to resume downloads and refresh expired links. The bridge requires no key. Other local programs and extensions can also submit downloads and read the file name, size and full source page URL of tasks awaiting a link refresh. Media detection and link selection run in the browser. Detected items and handoff results are kept in browser session storage. Preferences may sync across devices according to your browser account settings. The Swoop developers do not receive this data. The extension has no ads, tracking, or telemetry.

### 送审前核对

- Chrome 的安全处理条款要求安全传输用户数据。审核前核对 HTTP 回环桥接以及桌面任务中 Cookie 的保存方式，按实际实现披露。 [Chrome Web Store 安全处理条款](https://developer.chrome.com/docs/webstore/program-policies/policies#handling-requirements)
- Firefox 构建目前声明 `authenticationInfo` 和 `browsingActivity`。Firefox 将交给本机应用的数据也纳入传输范围，并将 Cookie 列在 `websiteContent` 示例下。提交前按实际发送的 Cookie、URL 和请求上下文复核 `data_collection_permissions` 的分类。若扩展获准在隐私窗口运行，自动接管和媒体检测会跳过该窗口，但手动入口仍可暂存链接或结果、把 URL 交给桌面端建任务。送审前处理这条路径，确保符合 Mozilla 对隐私浏览数据的存储限制。 [Firefox 内建数据同意](https://extensionworkshop.com/documentation/develop/firefox-builtin-data-consent/) · [Mozilla 附加组件政策](https://extensionworkshop.com/documentation/publish/add-on-policies/#63-additional-privacy-protocols)

## Chrome 提交

在 `extension/` 执行 `npm ci`、`npm run build`、`node scripts/package.mjs`。在开发者后台上传生成的 `../target/packages/swoop-extension-chromium-<版本>.zip`，填写简体中文和英文详细说明、隐私字段，提供 128 × 128 图标和至少一张实际操作截图。审核说明提供桌面端下载地址，并说明先启动桌面端、再安装扩展，以及如何用普通文件下载验证交接和回退。商店开发者注册、缴费及提交审核由沐风操作。 [Chrome 开发者注册](https://developer.chrome.com/docs/webstore/register/) · [Chrome 商品页填写指南](https://developer.chrome.com/docs/webstore/cws-dashboard-listing)

## Firefox 自分发签名

AMO 的 `unlisted` 渠道用于签发可自行分发的 XPI。该流程不会生成 AMO 公开商品页。更新沿用 Gecko ID `swoop@muffin.imufeng.cn`，每次提交递增 `extension/package.json` 与 `extension/public/manifest.json` 中的版本。 [Mozilla 签名与分发指南](https://extensionworkshop.com/documentation/publish/signing-and-distribution-overview/)

1. 使用 Node.js 24（与项目 CI 一致），从仓库根目录执行以下构建和检查命令。准备一个同版本的源码 ZIP 放到 `target/packages/swoop-firefox-source.zip`。压缩包应包含 TypeScript 源码、`public/`、构建脚本、`package.json`、锁文件，以及说明 Node/npm 版本、运行 `npm ci` 与 `npm run build:firefox` 并在 `dist-firefox/` 查找结果的 README。 [Mozilla 源码提交指南](https://extensionworkshop.com/documentation/publish/source-code-submission/)

    ```sh
    cd extension
    npm ci
    npm run build:firefox
    npx --yes web-ext@10.8.0 lint --source-dir dist-firefox
    mkdir -p ../target/packages/firefox-signed
    ```

2. 在 AMO 开发者账号创建 JWT issuer 和 JWT secret，分别注入本次 Shell 的 `WEB_EXT_API_KEY` 和 `WEB_EXT_API_SECRET` 环境变量。凭据保留在本机秘密存储中。沐风在 `extension/` 执行签名命令，签名后清除会话中的环境变量。若等待超时，先到 AMO 开发者后台查看该版本状态。 [AMO API 凭据](https://addons.mozilla.org/developers/addon/api/key/) · [web-ext sign 命令](https://extensionworkshop.com/documentation/develop/web-ext-command-reference/#web-ext-sign)

    ```sh
    npx --yes web-ext@10.8.0 sign --channel unlisted \
      --source-dir dist-firefox \
      --artifacts-dir ../target/packages/firefox-signed \
      --upload-source-code ../target/packages/swoop-firefox-source.zip
    unset WEB_EXT_API_KEY WEB_EXT_API_SECRET
    ```

3. 在 Firefox 正式版的新配置文件中通过「从文件安装附加组件」安装返回的 XPI，核对权限提示、重启后保留、下载交接和回退。以签名 XPI 替换发布包及安装器负载中的未签名版本，重算校验值，并更新官网、README 和 `crates/browser-bridge/browsers.toml` 所用的安装指引或策略。通过网站直接触发安装时，响应类型使用 `application/x-xpinstall`。当前清单没有 `update_url`，自分发新版本需提供新的签名 XPI 供用户安装。 [Mozilla 自分发指南](https://extensionworkshop.com/documentation/publish/self-distribution/)
