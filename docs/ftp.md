# FTP / FTPS 下载

下载引擎支持 `ftp://` 与 `ftps://` 文件地址，新建、批量范围、文本/`.url` 导入、剪贴板和 CLI 共用队列与同名策略。SFTP、MMS 不在本实现范围内。

## 连接与登录

在新建下载中输入 FTP 链接后显示登录栏和折叠的连接设置。支持被动/主动连接、主动地址及端口范围、明文/显式 TLS/隐式 TLS、代理与排除、连接/读取超时、自定义 CA。

- `ftp://` 默认明文；可选择显式 TLS。`ftps://` 始终使用隐式 TLS，不能降级。隐式 TLS 的缺省端口是 990；链接里写明的端口（包括 `:21`）原样使用，从哪个入口添加、之后是否在下载属性里改成隐式 TLS 都一样。新建下载里选择隐式 TLS 的 `ftp://` 链接保存为 `ftps://` 地址；其余入口保存 `ftp://` 地址，写明的 `:21` 记在任务的连接设置里，换成没写端口的地址后不再保留。
- 在下载属性里把 `ftps://` 改成 `ftp://` 时 TLS 回到“无”，不再沿用隐式 TLS；HTTP 任务改成 FTP 地址时采用保存的 FTP 默认设置。
- 默认跟随网络设置：
  - 手动代理直接使用（HTTP/HTTPS CONNECT 或 SOCKS5）。
  - 选择系统代理时，读取系统为 HTTPS 目标配置的代理和排除列表（`HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` 环境变量、Windows 的 Internet 选项、macOS 系统设置），与 HTTPS 下载的取用规则一致；系统没有配置代理或目标在排除列表内则直连。
  - 系统代理无法承载 FTP 时任务失败并说明原因，不会悄悄直连：Windows 上只配置了自动配置脚本（PAC），或代理类型不是 HTTP/HTTPS/SOCKS5（例如 SOCKS4）。PAC 与手动代理并存时按手动代理和它的排除列表处理，排除列表内的主机直连；本机回环地址（`127.0.0.1`、`::1`、`localhost`）始终直连。macOS 上不检测 PAC，只有 PAC 时按“未配置代理”直连。
- 代理账号：FTP 沿用网络设置里保存的代理账号，支持 HTTP 代理的 Basic、Digest 和 SOCKS5 用户名/密码；系统代理地址里自带的账号按 Basic 使用。NTLM / Negotiate 不支持，任务会失败并提示为 FTP 选择直连或其他代理。代理账号只发给代理，不发给 FTP 服务器；账号与代理地址、类型不匹配时不发送。
- 独立代理支持 HTTP/HTTPS CONNECT、SOCKS5、本地/远端 DNS。主动连接不能配代理。
- “记住连接设置”保存到 `ftp_defaults`，后续普通添加入口和 CLI 共用。已有任务保留创建时配置；可暂停后在下载属性中修改。
- 用户名、密码通过独立输入栏提交；链接中嵌入用户名或密码会被拒绝。默认配置不保存登录身份。任务记录仅保存用户名，密码只留在会话中。
- 重启后私有任务显示需要重新登录；点击“继续”会直接打开下载属性并把焦点放在密码框，输入密码回车即登录并继续下载。认证失败不会改用匿名账户。需要登录的批量链接必须属于同一协议、主机和端口。

证书和主机名验证始终启用；自定义 CA 同时适用于 FTPS 服务和 HTTPS 代理。CA 须填写 PEM 文件的完整路径，粘贴时带上的首尾引号会被去掉；保存设置或添加任务时就读取并检查该文件，读不到或其中没有 PEM 证书会当场提示。Windows 上证书内容直接交给 Schannel，路径可以包含中文等非 ASCII 字符。

FTP 失败按原因显示本地化的说明（登录失败、文件不存在或无权读取、服务器繁忙、无法解析或连接、代理拒绝、超时、证书未通过验证、TLS 握手失败、数据连接失败、传输中断），末尾附 libcurl 错误码和 FTP 状态码供排查。原始服务端错误文本不会显示，以免泄漏服务端附加的敏感信息。

## 队列、暂停与文件保护

FTP 使用单连接传输，计入任务/队列并发、全局/任务限速与共用流量配额。取消时等待传输线程退出后才释放槽位和目标文件占用。

暂停后继续、失败重试和重启后继续都会尝试断点续传，条件全部满足才使用旧片段：

1. 服务器在探测时接受 `REST`，并用 `SIZE` 报告了文件大小；
2. 文件大小与上次相同；服务器提供 `MDTM` 时修改时间也相同（不提供时只靠下面的字节比对）；
3. 本地已有超过 64 KiB，且不超过远端大小；
4. 从断点前 64 KiB 处 `REST`，把服务器重发的这 64 KiB 与本地文件末尾逐字节比对一致。

比对用的 64 KiB 只读入内存，不落盘，也不计入限速和流量配额；配额只计实际写入的新字节。任一条件不满足（大小或时间变了、重叠字节不一致、服务器拒绝该偏移或拒绝续传的 `RETR`、服务器不支持 `REST`）就丢弃旧片段从 0 重新下载，重下的数据照常计入配额。这是 64 KiB 抽样校验，不是整文件校验：远端文件在大小、修改时间和断点前 64 KiB 都不变的情况下改了更早的内容，续传无法发现。周期同步和覆盖已有文件每次都完整暂存并比较，不续传。

默认同名询问与 HTTP、媒体共用：可覆盖、重命名或跳过。覆盖和同步先完整暂存，检查 FTP 最终响应和文件归属后发布。收到全部字节后最终 `426` 仍视为失败，保留原文件；取消、配额中断和持久化失败也不能提前覆盖原件。

## 开发验证

首次运行 workspace 测试前安装本地 FTP 夹具：

```bash
python3 -m venv target/ftp-fixture-venv
target/ftp-fixture-venv/bin/python -m pip install -r crates/ftp/tests/requirements.txt
cargo test --workspace --locked
```

Windows（PowerShell）：

```powershell
python -m venv target\ftp-fixture-venv
target\ftp-fixture-venv\Scripts\python.exe -m pip install -r crates\ftp\tests\requirements.txt
cargo test --workspace --locked
```

测试默认使用上述 venv（Windows 为 `Scripts\python.exe`），找不到时直接 panic 并提示路径；需要其他解释器时设置 `SWOOP_FTP_TEST_PYTHON`。CI 已配置 Python 与夹具依赖；缺少依赖时测试会失败，不会静默跳过。

实际应用冒烟验证：

```bash
cargo build -p swoop-app --bins --locked
python3 scripts/smoke-ftp-desktop.py target/debug/swoop
```

Windows（PowerShell）：

```powershell
cargo build -p swoop-app --bins --locked
python scripts\smoke-ftp-desktop.py target\debug\swoop.exe
```

脚本使用独立数据目录和本地 FTP 服务，验证 CLI、队列、保存的 FTP 默认值、同名询问、覆盖以及最终失败保原件。它不代表原生弹窗手势、系统集成或 Windows 实机验收。

续传、系统代理和代理账号由 `crates/core/tests/ftp_engine.rs`、`crates/core/tests/ftp_system_proxy.rs` 和 `crates/ftp/tests/local_ftp.rs` 覆盖，对象是本机 pyftpdlib 服务和夹具自带的认证 HTTP CONNECT / SOCKS5 代理；系统代理测试通过环境变量注入。没有对真实公网 FTP 服务器、企业代理或 Windows / macOS 的系统代理设置界面做过验收。带 FTP 连接设置的新建下载界面用 `scripts/screenshot.sh add-ftp` 查看。
