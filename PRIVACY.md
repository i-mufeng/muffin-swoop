# Swoop Privacy Statement

**Updated December 12, 2026**

This statement covers the Swoop desktop download manager and its optional Chromium and Firefox extensions.

中文版见下文（Chinese version below）。

---

## English

### 1. Overview

Swoop works without a Swoop account. Downloading, checking for updates, and optional browser integration involve the connections described below.

### 2. Personal data we collect

Swoop does not send download records or browser activity to its developers. It includes no telemetry, crash reporting, usage analytics, advertising SDKs or trackers.

### 3. Data stored locally on your device

Swoop keeps tasks, progress, preferences, queues and schedules in a local database (`swoop.db`). Site-grabber projects are saved in the folders you choose.

- File tasks can include download URLs, source pages with query strings, file names, sizes and request headers. Headers can contain cookies or authorization data supplied by a browser, the CLI or a local client. These values are stored in plaintext for resuming transfers and refreshing expired links.
- Media task records can include a full manifest URL, permitted request headers and the output path. Site capture settings can include the start URL and recent project directories.
- While the desktop app is running, `.swoop-control/locator.json` in the data directory contains its local control port and a temporary access token. The app removes this file on normal exit.
- When you choose to save a site or proxy password through the credential settings, Swoop uses Windows Credential Manager or macOS Keychain. The database stores a reference to that entry.
- The database also holds the browser pairing token and any configured aria2 RPC secret. The extension keeps its pairing token and port together in local browser storage. The port, language and download rules may also sync through your browser account. The pairing token stays local.
- The extension temporarily keeps link and media candidates, page policies and handoff results in the browser session. It matches recent link clicks to downloads for up to 60 seconds to identify the source page and respect Alt/Option-click.

### 4. Network activity

- **Downloads and site capture.** The remote server and any configured proxy receive the requests needed to retrieve content. Depending on your settings and the source of a task, requests may include a user agent, referrer, cookies, authentication or custom headers. The source page saved for link refresh is separate from the HTTP referrer. Refreshing a link opens that page in your browser.
- **Browser extension.** The extension reads link clicks and response metadata locally. When you ask for links on a page it reads the link targets and labels. It sends eligible downloads and relevant request information to the paired desktop app over `127.0.0.1`. While you request a refresh, a paired extension can retrieve the waiting file's name, size and source page. A replacement requires your confirmation.
- **Local control.** The CLI and optional aria2 RPC service use loopback connections. RPC is off by default. When enabled without a secret, other local programs can query and control tasks, including viewing URLs and file paths.
- **Updates.** Manual checks and optional automatic checks contact the built-in update sources. Automatic checks are off by default. The Microsoft Store edition uses the Store for updates.

### 5. How we use data

The app and extension use this information to manage your downloads, apply your rules, and provide the functions you choose. They do not upload your task history to the project.

### 6. Sharing personal data with third parties

We do not receive, and therefore do not sell, rent, or share any personal data with third parties.

Note: when you download from a website, that website's own privacy policy governs what that site collects — Swoop has no control over remote servers.

### 7. Cookies and tracking technologies

Swoop does not use tracking cookies. With browser permission, the extension reads relevant site cookies so downloads can use your signed-in session. File tasks can retain cookies for resume. Structured cookies for media manifests stay in memory and are scoped to the manifest origin.

### 8. Security

- The desktop updater verifies signed update information and checks the package hash before installation.
- Anyone who can read your database or its backups may be able to use stored session data and tokens. Keep those files private. Reset a browser pairing token in **Settings → Integrations** to revoke old pairings. Configure a separate RPC secret if you use that service.

### 9. Children's privacy

Swoop is not directed at children and collects no personal data from anyone, including children.

### 10. Changes to this statement

If the software's behavior changes in a way that affects privacy, this statement will be updated in the project repository before the release ships.

### 11. Contact

Privacy questions: open an issue at https://github.com/i-mufeng/muffin-swoop or contact the maintainer via GitHub.

---

## 简体中文

### 1. 概述

本声明适用于 Swoop 桌面下载器及可选的 Chromium 和 Firefox 扩展。使用 Swoop 无需注册账号。下载、检查更新及浏览器集成涉及的网络连接见下文。

### 2. 我们收集的个人数据

Swoop 不向开发者发送下载记录或浏览器活动。应用不包含遥测、崩溃上报、使用统计、广告 SDK 或追踪器。

### 3. 存储在你设备上的本地数据

桌面端在本地数据库 `swoop.db` 中保存任务、进度、设置、队列和计划。站点抓取项目保存在你选择的目录中。

- 普通文件任务可能包含下载地址、带查询参数的来源页、文件名、大小和请求头。浏览器、命令行或本机客户端提交的请求头可能含 Cookie 或认证信息。为支持续传和刷新失效链接，这些数据以明文保存。
- 媒体任务记录可能包含完整清单地址、允许保存的请求头及输出路径。站点抓取设置可能包含起始网址及最近使用的项目目录。
- 桌面端运行时，数据目录的 `.swoop-control/locator.json` 保存本机控制端口和临时访问令牌。应用正常退出时会移除该文件。
- 在凭据设置中主动保存的站点或代理密码由 Windows 凭据管理器或 macOS 钥匙串保管，数据库保存对应引用。
- 数据库还保存浏览器配对令牌和已配置的 aria2 RPC 密钥。扩展把配对令牌和端口一起保存在浏览器本地存储中。端口、语言、接管规则等偏好可能随浏览器账号同步。配对令牌仅保存在本机。
- 扩展在浏览器会话中暂存链接和媒体候选、页面来源策略及交接结果。为识别来源页和响应 Alt/Option 点击，扩展会匹配最近 60 秒内的链接点击与下载事件。

### 4. 网络活动

- **下载与站点抓取**会访问目标服务器，按设置使用代理。请求可能携带浏览器标识、来源、Cookie、认证信息和自定义请求头。为刷新保存的来源页与实际发送的 HTTP Referer 分开处理。发起刷新会用浏览器打开来源页。
- **浏览器扩展**在本地读取链接点击与响应元数据。你请求列出本页链接时，扩展会读取链接地址与文字。符合条件的下载及相关请求信息通过 `127.0.0.1` 交给已配对的桌面端。发起刷新后，已配对的扩展可以取得等待刷新的文件名、大小和来源页。替换地址需要你确认。
- **本机控制**使用回环连接。aria2 RPC 服务默认关闭。若启用并留空密钥，其他本机程序也能查询和控制任务，包括查看下载地址和文件路径。
- **软件更新**在手动检查或开启自动检查后访问内置更新源。自动检查默认关闭。Microsoft Store 版通过商店更新。

### 5. 我们如何使用数据

桌面端和扩展使用这些信息管理下载、应用规则并执行你选择的功能，不向项目方上传任务历史。

### 6. 与第三方共享

我们不接收任何个人数据，因此不会出售、出租或与第三方共享个人数据。

请注意：当你从某个网站下载内容时，该网站自身的隐私政策适用于该网站收集的数据——Swoop 无法约束远程服务器。

### 7. Cookie 与追踪技术

Swoop 不使用追踪 Cookie。扩展在获得浏览器授权后读取相关站点的 Cookie，使下载可以沿用登录状态。普通文件任务可能保存 Cookie 以便续传。媒体清单的结构化 Cookie 只在内存中使用，并限定在清单所在的源。

### 8. 安全性

- 桌面更新器会验证更新清单的签名，并在安装前核对更新包哈希。
- 能够读取数据库或其备份的程序和人员可能取得会话信息和令牌，请妥善保管这些文件。在「设置 → 集成」重置配对令牌可撤销之前的配对。启用 RPC 时建议另设独立密钥。

### 9. 儿童隐私

Swoop 不面向儿童，也不收集任何人的个人数据（包括儿童）。

### 10. 本声明的变更

如软件行为发生影响隐私的变化，将在发布前于项目仓库中更新本声明。

### 11. 联系方式

隐私问题请通过 https://github.com/i-mufeng/muffin-swoop 提交 issue 或通过 GitHub 联系维护者。

---

*This project is open source under the MIT License: https://github.com/i-mufeng/muffin-swoop*
