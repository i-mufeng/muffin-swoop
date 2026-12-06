# 代理认证

设置 → 网络与重试 → 代理选“手动”或“系统” → 代理认证。HTTP/HTTPS 代理可选 Basic、Digest、NTLM、Negotiate；SOCKS5/SOCKS5h 使用独立用户名密码。默认不启用认证，密码可以仅保留本次会话或存入 macOS Keychain / Windows Credential Manager；系统支持时，NTLM/Negotiate 可选当前系统身份。

代理地址仍只能填写协议、主机与端口，禁止把用户名密码写进 URL。凭据按规范化代理端点、认证方式、用户名和存储模式隔离；改变这些选项后需要重新输入密码。未修改身份且密码框留空时保留原凭据。会话密码不会跨应用重启恢复。

## 系统代理

选择“系统”时，带认证的请求（libcurl 通道）与普通请求（reqwest 通道）用同一个解析器决定代理：先读 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` 环境变量，没有再读 Windows“Internet 选项”的注册表设置（`ProxyEnable`、`ProxyServer`、`ProxyOverride`）或 macOS 系统配置。每次请求按目标地址解析一次。两条通道都不执行 PAC 脚本，也不做 WPAD 自动发现；只配置了“自动检测”或脚本地址的系统视为没有代理。

系统代理解析为固定地址时，设置里显示该地址并可开启代理认证。凭据绑定这个地址：系统代理改成别的地址后不会把原凭据发给新代理，请求按无认证方式到达新代理，设置里仍显示凭据绑定的原地址，关闭再开启代理认证即可为新地址重新填写；被系统排除规则放行的目标直连，不读取也不需要代理密码。环境变量里内嵌的账号密码（`http://user:pass@host`）仅在没有为该地址保存代理认证时使用。SOCKS4 系统代理可以使用，但不能配置账号。HTTP 与 HTTPS 目标使用不同的系统代理时，设置里只为 HTTPS 目标所用的那个保存认证。

## 存储与生效

`NetworkPolicy.proxy_auth` 只保存身份和不透明系统凭据引用。`Engine::save_network_policy(policy, password)` 在后台准备新系统凭据，成功提交一条 `network_policy` 记录后再替换运行配置；数据库失败保留旧配置并清理新凭据。下载启动时冻结网络配置，正在运行的下载持有旧凭据，直到最后一个旧运行释放后才删除退役系统条目。`set_network_policy` 保留为加载和临时配置接口，不写入密码。

普通 HTTP(S) 下载通过系统 libcurl 的专用代理认证选项发送凭据，代理认证不进入源站请求头。跨站重定向继续使用同一个已授权代理，站点 Authorization、Cookie 和私有请求头仍剥离，跳回原站也不恢复。排除代理的目标既不读取代理密码，也不附带代理认证。HTTPS 代理和 HTTPS 源站均保持证书与主机名校验，不能关闭验证。NTLM、SPNEGO 和当前系统身份按运行库能力检测，不支持时明确失败。Windows 上系统 SSPI 拒绝代理握手（例如代理的 NTLM 质询缺少计算机名）时，错误会注明是代理、SSPI 状态码和处理办法；Windows 的证书吊销检查为尽力而为。两者的细节见 [站点认证](site-auth.md)。

认证代理适用于普通 HTTP(S) 下载、HLS/DASH 媒体下载和 MMSH 录制。媒体跟随全局时继承同一份凭据；手动代理的密码默认仅在会话内有效，也可选择保存到系统凭据库，见 [媒体说明](../crates/media/README.md)。FTP 继承全局代理，或独立指定同一个代理时，沿用这份代理账号：支持 Basic、Digest 和 SOCKS5 用户名/密码，账号只发给代理，不发给 FTP 服务器；NTLM / Negotiate 不支持，FTP 任务会失败并提示改用直连或其他代理，详见 [FTP 说明](ftp.md)。MMSH（含默认映射的 `mms://`）经本机中转走同一代理和代理凭据；MMST 是 FFmpeg 直连的裸 TCP，配置了代理时明确拒绝。

验证：

```bash
cargo test -p swoop-core --lib --test proxy_auth --test site_auth --test system_proxy --test network_policy --locked
cargo test -p swoop-app ui::network::tests --locked
```

本地测试使用只监听回环地址的真实 HTTP 407 / SOCKS5 服务：Basic、Digest、NTLMv2 Type 1/2/3 证明验证、SOCKS5 密码握手、错误密码拒绝及分段下载；质询缺少计算机名的 NTLM 代理只允许认证成功或带 SSPI 状态码的明确拒绝；验证代理认证不透传源站、跨站跳转剥离站点秘密、代理排除规则不读取缺失的会话密码、数据库提交失败、系统凭据恢复（fake vault）及活动配置快照保护。`system_proxy` 测试用环境变量把系统代理指向夹具，验证已保存凭据只发给对应地址、地址不符时得到 407、排除目标直连且不读取密码、仅有站点认证时同样经过系统代理。注册表读取走的是与 reqwest 相同的第三方解析器，没有为它改写本机代理设置做测试；Windows 11 26300 上实际读到了本机注册表中的代理地址。没有真实企业 Kerberos/SSPI 域环境验收。
