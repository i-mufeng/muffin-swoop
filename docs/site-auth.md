# 站点认证

设置 → 站点认证。每项仅匹配完整来源（协议、主机、端口），默认不向 HTTP 明文连接发送凭据。可配置 Basic、Digest、NTLM、Negotiate；界面根据链接的 libcurl 能力禁用不可用方式。

- 本次会话：密码只在进程内存，退出后需重新输入。
- 系统凭据库：macOS Keychain / Windows Credential Manager。SQLite 仅保存来源、用户名、方式、随机凭据引用；密码不序列化，没有明文后备存储。
- 当前系统身份：Negotiate 使用已有 Kerberos/GSS-API/SSPI 身份；NTLM 当前身份仅允许 Windows SSPI。不会创建域账户或执行 kinit。票据、域配置及服务器兼容性需要企业环境验收。

HTTP 认证请求使用 libcurl 原生挑战处理，下载数据继续经过统一分段引擎、配额、限速、文件冲突和安全发布流程。macOS 使用系统 libcurl，Windows 使用带 NTLM/SPNEGO 支持的 vendored libcurl；均在运行时检查功能位。没有所需能力时明确失败，不降级为另一种认证。

Windows 上 NTLM/Negotiate 的握手由系统 SSPI 完成。系统安全组件拒绝握手时 libcurl 只返回 `CURLE_AUTH_ERROR`（94）；传输层据 libcurl 自身的诊断文本（不保留请求头和正文）给出具体原因：区分站点与代理，带 SSPI 状态码和处理办法。已确认的一种情况：NTLM 质询（Type 2）的 TargetInfo 缺少 `MsvAvNbComputerName` 时，Windows 11 26300 的 SSPI 返回 `SEC_E_INVALID_TOKEN`（0x80090308）且不发送 Type 3，而 GitHub `windows-latest` 仍接受同样的质询。该机器未配置 `RestrictSendingNTLMTraffic` 和 `LmCompatibilityLevel`，与本机 NTLM 策略无关；遇到这类服务器只能改用 Negotiate、Digest 或 Basic，或由服务器补全质询。没有另写一套不经 SSPI 的 NTLM：那会绕过系统的 NTLM 策略与审计，并要求在进程内自行计算 NT 哈希。

Windows 的证书吊销检查为尽力而为（`CURLSSLOPT_REVOKE_BEST_EFFORT`）：吊销服务（CRL/OCSP）不可达时不再让握手失败，已知被吊销的证书仍然拒绝并明确提示，证书链与主机名校验不变。

跨来源跳转会移除认证、Cookie 和其他私密头，后续跳回原来源也不恢复。HTTPS 降为 HTTP、重定向 URL 带账号密码、同时配置站点认证与自定义 Authorization 均拒绝。代理使用现有网络策略；站点凭据不作为代理凭据发送。

修改认证只影响后续运行的网络快照。正在下载的旧快照保留其凭据引用，旧系统凭据在最后一个活动快照释放后清理；当前已保存的凭据不会在正常退出时删除。保存、删除凭据时对系统凭据库的读写不占用下载启动要用的网络状态锁；一次下载的多个连接和重定向在 30 秒内共用同一次凭据库读取，条目不存在或读取失败不缓存。

每个数据目录在 SQLite 里记录自己写过的凭据引用（`credential_refs_issued`，只有引用，没有密码），引用先于密码写入。启动加载后在后台清理：已记录但站点规则、代理设置和其他已保存设置（如媒体下载的手动代理登录）都不再引用的条目会被删除，包括写入密码后保存规则前崩溃留下的，以及上次系统库拒绝删除的；删除再次失败则保留记录，下次启动重试。其他数据目录的条目和本功能加入前留下的条目不在记录里，不会被碰。卸载应用或直接删除数据目录后，系统凭据库中的条目仍需在“凭据管理器”/“钥匙串访问”里手动删除（名称以 `xin.muffin.swoop.http-auth` 开头）。

## 验证边界

`cargo test -p swoop-core --test site_auth --locked` 使用本机 HTTP 夹具验证 Basic、Digest 的响应摘要及 NTLMv2 Type 1 → 2 → 3 的 NT proof，最终检查多分段下载内容。夹具的 `/ntlm` 质询带 NetBIOS 域名和计算机名；`/ntlm-legacy` 只带域名，测试要求结果只能是认证成功，或带 SSPI 状态码的明确拒绝。包含错误密码、跨源往返、Authorization 冲突、fake vault 的重启恢复、SQLite 写失败回滚。单元测试覆盖来源规范化、密码 Debug 隐藏、未知配置字段拒绝、活跃凭据版本生命周期、凭据库读取复用、凭据库写入期间网络状态不被占用，以及未引用条目的清理（含删除失败后重试、不碰其他数据目录的条目）。

启动时日志会输出一行“HTTP 认证能力”（libcurl 版本、NTLM、Negotiate、SSPI、系统凭据库）；缺少本平台安装包应有的能力时另有一条警告。单元测试要求 Windows 构建同时具备 NTLM、SPNEGO 和 SSPI，macOS 具备 NTLM 和 SPNEGO，少一项即失败。

Windows 上有一项测试直接读写真实的 Credential Manager：使用每次运行唯一的 `xin.muffin.swoop.vault-test.*` 名称，覆盖写入、覆盖、读取、删除、空密码和最长密码，结束时（包括断言失败时）删除自己写的条目，不涉及 Swoop 的正式条目；已在 Windows 11 26300 上通过。其余测试使用 fake vault。macOS Keychain 适配器没有对应的真实读写测试。两端的原生安全库授权交互及真实企业 Negotiate/Kerberos 域登录继续保留实机验收项。该项不能以本地 NTLM 夹具替代真实域登录验收。

实现依据：[libcurl HTTPAUTH](https://curl.se/libcurl/c/CURLOPT_HTTPAUTH.html)、[libcurl 跨源认证边界](https://curl.se/libcurl/c/CURLOPT_UNRESTRICTED_AUTH.html)、[Windows CredWriteW](https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-credwritew)。
