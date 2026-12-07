# 站点抓取与动态页面

入口为工具栏「站点抓取」。项目、原始对象与镜像保存在用户选择的目录；已保存条目或镜像选项有变化时生成新的独立镜像，不覆盖旧镜像和其他文件，没有变化的运行沿用上一份镜像。支持 HTTP(S) 公开页面，默认仅起始 origin（协议、主机和端口均相同），可增加精确允许域名；额外域名只匹配默认端口（HTTP 80、HTTPS 443）。

项目目录右侧的文件夹按钮选择目录，「打开已有项目」用系统文件夹选择框打开项目。项目打开后起始网址与目录固定，点目录右侧的关闭按钮卸下项目后才能新建；打开失败（如状态快照损坏）显示具体原因。项目中的渲染浏览器被移动或卸载后，项目仍可打开和修改配置，只有运行渲染时报告找不到浏览器。

## 可配置行为

| 选项 | 默认 | 含义 |
| --- | --- | --- |
| 深度 / 页面与资源总数 / 并发 | 2 / 200 / 4 | 页面导航增加深度，引用资源和递归 CSS 保持当前深度 |
| 抓取预算 / 单文件 / 请求超时 | 100 MiB / 16 MiB / 20 秒 | 原始抓取、robots 和导入 DOM 累计，重启不清零 |
| robots | 开启 | 网络抓取的每次请求及重定向检查，按 RFC 9309：robots.txt 的重定向在允许范围内最多跟随 5 次，4xx（429 除外）视为没有规则，5xx、429 和网络错误视为整个 origin 禁止，只解析前 500 KiB；遵循匹配组的 Crawl-delay（上限 30 秒） |
| 站点地图中的页面 | 关闭 | 读取起始 origin 的 robots.txt 中位于允许范围内的 `Sitemap:`，没有则读取 `/sitemap.xml`；站点地图索引继续展开，gzip 在单文件上限内解压。站点地图在同一深度的其他条目抓完后才读取，所列页面不挤占首页自身样式和图片的名额；其中页面以深度 1 加入，仍受范围、robots、预算和页数上限约束；站点不存在的站点地图（404/410，或返回 HTML 页面，如应用外壳或重定向到首页）记为跳过、不交给渲染浏览器，站点地图本身不进入镜像 |
| 重定向上限 | 5 | 可设 0–20 |
| 资源扩展名 | 不限制 | 对引用资源过滤；页面导航不受扩展名过滤 |
| 脚本 / 音视频与字幕 / 嵌入文档 / 网页清单 / 懒加载图片 | 开启 | 控制后续链接发现；已有下载对象不会被删除 |
| 从镜像移除 script 元素 | 关闭 | 只删除 script 标签；事件属性等仍保留，不是 HTML 安全过滤或隔离执行 |
| URL 排除 | 空 | 每行一条，`*` 任意字符、`?` 一个字节；`/` 开头匹配路径和查询，其他匹配完整 URL；区分大小写 |

所有选项随项目保存，桌面最近项目和新项目默认值保存在应用设置中。未知旧字段缺省为兼容值。

## 资源范围

除 HTML 链接、iframe、脚本、CSS 的 `url()`/`@import`、图片和 srcset 外，还处理：

- CSS `image-set()` / `-webkit-image-set()` 的 URL 字符串（`type("image/png")` 不当成资源）。
- 内联及独立 SVG 的 image/use/feImage 的 href、xlink:href，保留本地 `#id`，递归处理 SVG 内样式引用。
- input 图片按钮、传统 background 属性、音视频 source/poster、track 字幕、object/embed。
- 常见 data-src、data-original、data-srcset 懒加载图片属性。重写属性不代替页面自身的懒加载逻辑。
- `link rel=manifest` 声明的 JSON（不要求 `.webmanifest` 后缀），以及正确声明类型的 webmanifest；处理图标、截图、start_url、快捷方式页面与图标。scope/id 保留线上绝对标识，不注册 Service Worker。

成功引用改为本地相对路径，未下载/失败/超界引用保留绝对线上地址；HTML base 元素移除。镜像文件的扩展名按响应的 Content-Type 决定（`/style.php` 返回 `text/css` 时保存为 `.css`），只有 `application/octet-stream`、`text/plain` 等通用或未知类型才沿用 URL 的扩展名。独立 SVG 采用 HTML 兼容解析，不支持任意 XML DTD、实体扩展、xml:base 和 XML 专用编码声明。媒体仅抓文件引用；流媒体分段和受保护播放请使用媒体下载功能。模块脚本 import、运行时 API 缓存、canvas 像素、blob URL、完整 PWA/SPA 离线应用不属于静态镜像能力。

## 可选自动动态渲染

「动态页面 → 使用隔离浏览器渲染」默认关闭。启用时若浏览器路径为空，自动填入在常见安装位置找到的浏览器（Windows 依次 Edge、Chrome、Chromium；macOS 依次 Chrome、Edge、Chromium 的 `.app`；其他系统在 PATH 中查找），也可手动填写或用右侧按钮选择可执行文件（macOS 选择 `.app` 时取其中的可执行文件）。浏览器不是随应用打包的依赖，缺失或启动失败会记录该页面失败，不退回静态 HTML 冒称渲染成功。

| 渲染选项 | 默认 | 范围 |
| --- | --- | --- |
| 渲染范围 | 仅首页 | 可启用每个 HTML 页面 |
| 虚拟时间预算 | 3000 ms | 100–60000 ms；不等价于全部网络已空闲 |
| 总超时 | 30 秒 | 1–120 秒 |
| DOM 大小 | 8 MiB | 1 字节–64 MiB，同时受项目单文件上限约束 |
| 浏览器网络预算 | 100 MiB | 单独累计和显示，重启继续累计；HTTPS 包括 TLS 开销 |

每次渲染在系统临时目录下该项目专属的 `swoop-render-<项目路径摘要>` 中创建新的临时用户目录，渲染结束即删除；被中断运行遗留的目录由该项目下一次运行清除。保留 Chromium sandbox，关闭扩展/同步和常见后台联网；不读取现有浏览器 profile，不传入应用登录凭据或 Cookie。页面 JavaScript 会执行。一次运行最多同时渲染 2 个页面。需要渲染的页面只读取静态响应的状态和类型，不读取正文；渲染完成后抓取的是实际输出 DOM 中的资源，只有 DOM 入账项目字节预算；成功浏览器快照可恢复复用，修改渲染配置后重新渲染所选范围。

浏览器通过绑定 127.0.0.1 随机端口的有界代理访问网络，关闭代理回退、QUIC 和非代理 WebRTC UDP，并阻止直接 DNS。代理最多 32 条连接，只接纳配置允许的 origin/额外域。HTTP 只允许 GET/HEAD，继续检查 URL 排除和 robots（与抓取共用同一 origin 的 Crawl-delay 间隔），且不传 Cookie/Authorization。HTTPS 使用 CONNECT 加密隧道，仅能检查目标 origin，**无法检查隧道内路径、方法、Cookie、robots（含 Crawl-delay）和排除规则**；新 profile 仍可接收当前页面产生的匿名会话 Cookie。浏览器流量和 robots 等抓取流量分别计数，不声称捕获器预算是网卡流量精确上限，也不将这些 Chromium 开关视为操作系统网络沙箱。

抓取请求和渲染的 HTTPS 隧道使用同一上游代理，来自应用网络设置：手动代理（含排除列表）、系统/环境代理或直连。隧道对 HTTP 代理发送 CONNECT（代理 URL 中的账号以 Basic 认证发送），对 socks5/socks5h 代理使用 SOCKS5 CONNECT；`https://` 上游代理不支持，相应隧道失败而不是绕过代理直连。保存在系统凭据库中的代理密码不会传给抓取器，要求认证的代理会以 407 拒绝请求并记为失败。

取消、超时、输出过大和预算耗尽都会终止本次浏览器的整个进程树，然后停止代理连接。Windows 上浏览器以挂起状态创建并放入“关闭即结束”的作业对象后才开始运行，不弹出控制台窗口；正常结束时主进程退出后也结束作业中残留的子进程；应用退出或崩溃时作业句柄关闭，系统会结束仍在运行的浏览器进程。macOS/Linux 上浏览器自成进程组，异常结束时按组终止。失败页面有明确错误，不生成伪成功 DOM。脚本导航到不同 URL、运行期登录/挑战、直播应用、Service Worker 离线缓存仍不保证可镜像；对需要精确最终 URL 的页面使用下方手动快照方式。

## 导入已渲染 HTML

已有项目可在「动态页面」选择项目中的 URL，再点「导入已渲染 HTML」。选择 UTF-8 HTML 文件后，应用在后台导入并继续抓取其中资源；文件选择框打开期间不算项目操作，不会阻止退出应用。应导入浏览器渲染后的 DOM，浏览器“查看源代码”的 HTML 不代表渲染结果。文件内容会原样写入项目，导入前自行移除不希望保存的表单值等页面内容。

库 API：`Grabber::import_rendered_html(url, html)`。该 API 不启动浏览器、不执行 JS、不导入浏览器凭据；URL 必须已在项目中、不是站点地图，且仍满足允许域/排除配置，受项目锁、页数/深度及字节预算约束。重复导入相同快照不会重复计费；新快照保留旧对象与旧镜像，下一次 `run` 生成新镜像。`PageRecord.source` 区分 `Network`、`RenderedSnapshot` 与 `BrowserRendered`，旧项目默认 `Network`。

## 验证与保留项

普通回归：`cargo test -p swoop-grabber --locked`；实际本地 HTTP 夹具覆盖资源引用、配置过滤、跨 origin/重定向、robots 状态码与 Crawl-delay、站点地图、镜像命名与复用、预算、取消、恢复、快照导入和损坏 manifest；渲染隧道的 HTTP CONNECT、SOCKS5h、拒绝与排除直连由本地假代理单元测试覆盖。

实际 Chrome 回归（须显式选择本机浏览器）：

```sh
SWOOP_GRABBER_CHROMIUM='/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' \
  cargo test -p swoop-grabber --locked --test http -- --ignored --nocapture
```

Windows（PowerShell）：`$env:SWOOP_GRABBER_CHROMIUM='C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe'; cargo test -p swoop-grabber --locked --test http -- --ignored --test-threads=1`。

2026-10-11 macOS 的 3 项真实 Chrome 测试通过：JS 动态节点形成并进入镜像、跨 origin 请求未到达服务端；无限 JS 超时、DOM/网络预算错误；运行中取消后项目锁可重新使用。2026-12-06 在 Windows 11 上分别用 Edge（msedge.exe）和 Chrome（chrome.exe）运行同样 3 项测试通过，并额外确认：渲染、超时、各类预算失败和取消之后，没有命令行带该项目临时目录的浏览器进程残留，临时用户目录已删除；只有 DOM 计入项目字节。另测得两种浏览器在主进程退出时 `--dump-dom` 的标准输出都会正常结束，不依赖结束子进程。默认测试不自动启动浏览器。

尚未实机验证：渲染中应用被强制结束（作业对象“关闭即结束”的设计行为，未实际杀进程测试）、经真实上游代理的 HTTPS 隧道、系统文件选择框；本轮改动后未在 macOS 上重跑真实浏览器测试。HTTPS CONNECT 的站点兼容、任意线上网站/PWA 完整离线不在这些本地夹具的证明范围。
