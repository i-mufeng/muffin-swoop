//! FTP 的单连接传输适配；文件归属、队列和发布仍由引擎管理。
use std::fs::File;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use hyper_util::client::proxy::matcher::Matcher;
use swoop_ftp::{FtpClient, FtpProxyAuth, FtpProxyCredentials, FtpRequest};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{Engine, Inner, TaskShared, record_of};
use crate::auth::system_proxy::resolve_with as resolve_system_proxy;
use crate::network::{NetworkPolicy, NetworkRuntime, retryable, wait_retry};
use crate::probe::{ProbeInfo, file_name_from_url};
use crate::segment::SegmentState;
use crate::util::sanitize_file_name;
use crate::{
    Error, FtpCredentials, FtpProxy, FtpProxyKind, FtpProxyPolicy, FtpTaskOptions, ProxyAuthRule, ProxyAuthScheme,
    Result, TaskId,
};

impl Engine {
    pub fn ftp_defaults(&self) -> FtpTaskOptions {
        self.inner.ftp_defaults.lock().unwrap().clone()
    }

    /// 默认配置不得携带站点用户名，密码也不存在于该类型中；只影响以后创建的任务。
    pub fn set_ftp_defaults(&self, mut options: FtpTaskOptions) -> Result<()> {
        if options.username.is_some() {
            return Err(Error::InvalidTaskUpdate("FTP 默认配置不能包含用户名".into()));
        }
        options.default_port_written = false;
        options.validate("ftp://localhost/default")?;
        options.check_ca()?;
        let mut defaults = self.inner.ftp_defaults.lock().unwrap();
        if let Some(store) = &self.inner.store {
            store.set_setting("ftp_defaults", &serde_json::to_string(&options)?)?;
        }
        *defaults = options;
        Ok(())
    }

    pub(super) fn ftp_options_for_url(&self, url: &Url) -> Result<FtpTaskOptions> {
        let mut options = self.ftp_defaults();
        if url.scheme() == "ftps" {
            options.tls = crate::FtpTlsMode::Implicit;
        }
        options.validate(url.as_str())?;
        Ok(options)
    }

    pub fn ftp_task_options(&self, id: TaskId) -> Result<Option<FtpTaskOptions>> {
        let tasks = self.inner.tasks.lock().unwrap();
        let task = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        Ok(task.shared.ftp_options.lock().unwrap().clone())
    }

    pub fn ftp_auth_required(&self, id: TaskId) -> Result<bool> {
        let tasks = self.inner.tasks.lock().unwrap();
        let task = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        Ok(task.shared.ftp_options.lock().unwrap().as_ref().is_some_and(|options| options.username.is_some())
            && task.shared.ftp_credentials.lock().unwrap().is_none())
    }

    /// 同时更新配置与会话认证，不给已排队任务留下配置/密码不一致的调度窗口。
    /// credentials=None 仅在用户名和 TLS 模式未变时保留已有会话凭据。
    pub fn configure_ftp_task(
        &self,
        id: TaskId,
        mut options: FtpTaskOptions,
        credentials: Option<FtpCredentials>,
    ) -> Result<()> {
        let tasks = self.inner.tasks.lock().unwrap();
        let task = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        if task.running {
            return Err(Error::InvalidTaskUpdate("请先暂停 FTP 任务并等待运行结束".into()));
        }
        if let Some(credentials) = &credentials {
            if options.username.as_deref().is_some_and(|name| name != credentials.username()) {
                return Err(Error::InvalidTaskUpdate("FTP 凭据用户名与任务配置不符".into()));
            }
            options.username = Some(credentials.username().to_owned());
        }
        options.validate(task.shared.url.as_str())?;
        options.check_ca()?;
        let previous = task
            .shared
            .ftp_options
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::InvalidTaskUpdate("不是 FTP 任务".into()))?;
        // 端口写法属于地址，不随这里的配置改动；之后切到隐式 TLS 仍连用户写明的 21。
        options.default_port_written = previous.default_port_written;
        let credentials = credentials.or_else(|| {
            (previous.username == options.username && previous.tls == options.tls)
                .then(|| task.shared.ftp_credentials.lock().unwrap().clone())
                .flatten()
        });
        // 换账号可能看到另一份文件，已有片段必须作废；只改传输设置或重新登录同一账号时，
        // 续传仍由 SIZE/MDTM 与重叠字节校验把关。
        let account_changed = previous.username != options.username;
        let mut record = record_of(&task.shared);
        record.ftp_options = Some(options.clone());
        record.source_changed |= account_changed;
        if let Some(store) = &self.inner.store {
            store.save_task(&record)?;
        }
        *task.shared.ftp_options.lock().unwrap() = Some(options);
        *task.shared.ftp_credentials.lock().unwrap() = credentials;
        if account_changed {
            task.shared.source_changed.store(true, Ordering::Relaxed);
        }
        let _ = self.inner.events.send(super::Event::Changed(id));
        Ok(())
    }

    /// 只修改未运行任务。用户名或 TLS 模式变化时清除会话密码。
    pub fn set_ftp_task_options(&self, id: TaskId, options: FtpTaskOptions) -> Result<()> {
        self.configure_ftp_task(id, options, None)
    }

    /// 会话凭据只进内存；首次指定用户名时仅把用户名记入任务，重启后要求再次认证。
    /// 设置凭据不会自动启动任务，调用方仍需显式 resume。
    pub fn set_ftp_credentials(&self, id: TaskId, credentials: Option<FtpCredentials>) -> Result<()> {
        let tasks = self.inner.tasks.lock().unwrap();
        let task = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        if task.running {
            return Err(Error::InvalidTaskUpdate("请先暂停 FTP 任务并等待运行结束".into()));
        }
        let mut options = task
            .shared
            .ftp_options
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::InvalidTaskUpdate("不是 FTP 任务".into()))?;
        let mut account_changed = false;
        if let Some(credentials) = &credentials {
            if options.username.as_deref().is_some_and(|name| name != credentials.username()) {
                return Err(Error::InvalidTaskUpdate("FTP 凭据用户名与任务配置不符".into()));
            }
            // 匿名任务首次指定账号才算换源；重启后为同一账号重新输入密码不作废已有片段。
            account_changed = options.username.is_none();
            options.username = Some(credentials.username().to_owned());
        }
        let mut record = record_of(&task.shared);
        record.ftp_options = Some(options.clone());
        record.source_changed |= account_changed;
        if let Some(store) = &self.inner.store {
            store.save_task(&record)?;
        }
        *task.shared.ftp_options.lock().unwrap() = Some(options);
        *task.shared.ftp_credentials.lock().unwrap() = credentials;
        if account_changed {
            task.shared.source_changed.store(true, Ordering::Relaxed);
        }
        let _ = self.inner.events.send(super::Event::Changed(id));
        Ok(())
    }
}

/// 地址原文是否写明了 `ftp://` 的默认端口 `:21`；记入任务的 [`FtpTaskOptions`]。
pub(super) fn default_port_written(address: &str) -> bool {
    FtpRequest::new(address.trim()).is_ok_and(|request| request.default_port_written())
}

/// 任务地址已规范化，写明的 `:21` 由配置带回，隐式 TLS 才不会改连 990。
fn request_for(url: &Url, options: &FtpTaskOptions) -> Result<FtpRequest> {
    Ok(FtpRequest::new(url.as_str())?.with_default_port_written(options.default_port_written).with_tls(options.tls)?)
}

/// 续传前与本地尾部逐字节比对的重叠长度；本地进度不超过它时直接从头下载。
const RESUME_OVERLAP: u64 = 64 * 1024;

/// 本次运行探测到的 MDTM 与 REST 能力。
#[derive(Clone, Copy, Default)]
struct Probed {
    modified_unix: Option<i64>,
    rest_supported: Option<bool>,
}

pub(super) struct Runtime {
    client: FtpClient,
    request: FtpRequest,
    url: Url,
    probed: Mutex<Probed>,
    resume: AtomicBool,
}
impl Runtime {
    pub(super) async fn new(
        url: &Url,
        options: &FtpTaskOptions,
        credentials: Option<FtpCredentials>,
        network: &NetworkRuntime,
    ) -> Result<Self> {
        options.validate(url.as_str())?;
        if let Some(username) = &options.username
            && credentials.as_ref().is_none_or(|credentials| credentials.username() != username)
        {
            return Err(Error::FtpAuthenticationRequired);
        }
        let policy = &network.policy;
        let (proxy, embedded) = match &options.proxy {
            FtpProxyPolicy::Direct => (None, None),
            FtpProxyPolicy::Custom(proxy) => (Some(proxy.clone()), None),
            FtpProxyPolicy::Network => match &policy.proxy {
                Some(proxy) => (Some(manual_proxy(proxy)?), None),
                None if policy.use_system_proxy => {
                    match system_proxy(&Matcher::from_system(), url, pac_configured())? {
                        Some((proxy, login)) => (Some(proxy), login),
                        None => (None, None),
                    }
                }
                None => (None, None),
            },
        };
        let proxy_credentials = match (&proxy, &policy.proxy_auth) {
            (Some(proxy), Some(rule)) if rule_matches(rule, proxy)? => Some(rule_credentials(rule, network).await?),
            (Some(_), _) => embedded,
            (None, _) => None,
        };
        let mut config = options.config.clone();
        config.proxy = proxy;
        let mut client = FtpClient::new(config)?;
        if let Some(credentials) = proxy_credentials {
            client = client.with_proxy_credentials(credentials)?;
        }
        let mut request = request_for(url, options)?;
        if let Some(credentials) = credentials {
            request = request.with_credentials(credentials);
        }
        Ok(Self {
            client,
            request,
            url: url.clone(),
            probed: Mutex::new(Probed::default()),
            resume: AtomicBool::new(false),
        })
    }

    /// 探测到的 MDTM；服务器不提供时为 None，此时续传只靠大小与重叠字节校验。
    pub(super) fn validator(&self) -> Option<String> {
        self.probed.lock().unwrap().modified_unix.map(|modified| format!("ftp-mdtm:{modified}"))
    }

    /// 服务器在本次探测中接受了 `REST`。
    pub(super) fn rest_supported(&self) -> bool {
        self.probed.lock().unwrap().rest_supported == Some(true)
    }

    pub(super) fn allow_resume(&self, allowed: bool) -> bool {
        self.resume.store(allowed, Ordering::Relaxed);
        allowed
    }

    pub(super) async fn probe_with_retry(
        &self,
        policy: &NetworkPolicy,
        cancel: &CancellationToken,
    ) -> Result<ProbeInfo> {
        let mut attempt = 0;
        loop {
            let mut probe = self.client.probe(self.request.clone())?;
            let result = tokio::select! {
                result = probe.finish() => result.map_err(Error::from),
                _ = cancel.cancelled() => {
                    probe.cancel().await?;
                    return Err(Error::Cancelled);
                }
            };
            match result {
                Ok(info) => {
                    *self.probed.lock().unwrap() =
                        Probed { modified_unix: info.modified_unix, rest_supported: info.rest_supported };
                    return Ok(ProbeInfo {
                        final_url: self.url.clone(),
                        file_name: sanitize_file_name(
                            &file_name_from_url(&self.url).unwrap_or_else(|| "download".into()),
                        ),
                        size: info.size,
                        // 引擎的多连接 Range 续传不适用于 FTP；断点续传由 download 自行校验，
                        // 任务快照里的 resumable 另按 rest_supported 填写。
                        resumable: false,
                        // SIZE/MDTM 均不是强内容身份，不能让同步快捷分支跳过实际下载。
                        etag: None,
                        last_modified: None,
                        content_type: None,
                    });
                }
                Err(error) if attempt < policy.retries && retryable(&error) => {
                    attempt += 1;
                    wait_retry(policy, attempt, &error, cancel).await?;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn default_port(kind: FtpProxyKind) -> u16 {
    match kind {
        FtpProxyKind::HttpTunnel => 80,
        FtpProxyKind::HttpsTunnel => 443,
        FtpProxyKind::Socks5 | FtpProxyKind::Socks5Hostname => 1080,
    }
}

fn proxy_kind(scheme: &str) -> Option<FtpProxyKind> {
    Some(match scheme {
        "http" => FtpProxyKind::HttpTunnel,
        "https" => FtpProxyKind::HttpsTunnel,
        "socks5" => FtpProxyKind::Socks5,
        "socks5h" => FtpProxyKind::Socks5Hostname,
        _ => return None,
    })
}

fn manual_proxy(proxy: &crate::network::ProxyConfig) -> Result<FtpProxy> {
    let url = Url::parse(&proxy.url).map_err(|_| Error::InvalidNetwork(swoop_i18n::tr!("代理地址无效").into()))?;
    let kind = proxy_kind(url.scheme()).ok_or_else(|| Error::InvalidNetwork("FTP 代理类型无效".into()))?;
    Ok(FtpProxy {
        kind,
        host: url.host_str().ok_or_else(|| Error::InvalidNetwork(swoop_i18n::tr!("代理地址无效").into()))?.to_owned(),
        port: url.port().unwrap_or(default_port(kind)),
        bypass_hosts: proxy.bypass.clone(),
    })
}

/// 保留域名下的主机，不会出现在用户的代理排除列表里。
const PROXY_PROBE: &str = "https://proxy-probe.invalid/";

/// 与 HTTP 共用同一个系统代理解析（环境变量、Windows Internet 选项、macOS 系统配置）。
/// FTP 只能走 CONNECT 隧道或 SOCKS5，因此按 HTTPS 目标的规则取代理；目标在排除列表中或
/// 系统未配置代理时返回 None（直连）。代理地址里自带的账号只交给该代理。只配置了自动配置
/// 脚本时无法判断目标该走哪条路，除本机回环地址外报错。
fn system_proxy(
    matcher: &Matcher,
    url: &Url,
    pac_configured: bool,
) -> Result<Option<(FtpProxy, Option<FtpProxyCredentials>)>> {
    let invalid = || Error::InvalidNetwork("FTP 地址无效".into());
    let host = url.host_str().ok_or_else(invalid)?;
    let port = url.port().unwrap_or(if url.scheme() == "ftps" { 990 } else { 21 });
    let target = Url::parse(&format!("https://{host}:{port}/")).map_err(|_| invalid())?;
    let Some(system) = resolve_system_proxy(matcher, &target) else {
        // 匹配器不区分“没有静态代理”和“目标在排除列表里”：拿一个不会被排除的主机再问一次，
        // 有代理就说明本目标是用户明确排除的，直连。本机回环地址任何代理都到不了，也直连。
        let excluded = Url::parse(PROXY_PROBE).is_ok_and(|probe| resolve_system_proxy(matcher, &probe).is_some());
        let loopback = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        if pac_configured && !excluded && !loopback {
            return Err(Error::InvalidNetwork(
                "系统代理使用自动配置脚本，FTP 无法使用，请为 FTP 选择直连或指定代理".into(),
            ));
        }
        return Ok(None);
    };
    let unsupported = || Error::InvalidNetwork("系统代理类型不支持 FTP，请为 FTP 选择直连或指定代理".into());
    let uri: http::Uri = system.address.parse().map_err(|_| unsupported())?;
    let kind = uri.scheme_str().and_then(proxy_kind).ok_or_else(unsupported)?;
    let proxy = FtpProxy {
        kind,
        host: uri.host().ok_or_else(unsupported)?.to_owned(),
        port: uri.port_u16().unwrap_or(default_port(kind)),
        // 排除规则已由系统代理匹配器对本任务的主机判定过。
        bypass_hosts: Vec::new(),
    };
    let login = system
        .embedded
        .map(|(username, password)| FtpProxyCredentials::new(username.as_str(), password.as_str(), FtpProxyAuth::Basic))
        .transpose()?;
    Ok(Some((proxy, login)))
}

/// Windows 的「使用自动配置脚本」。脚本需要脚本引擎才能求值，HTTP 与 FTP 都不执行它；
/// HTTP 此时直连，FTP 明确报错而不是悄悄绕过用户配置的代理。
#[cfg(windows)]
fn pac_configured() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings");
    let name = wide("AutoConfigURL");
    let mut bytes = 0u32;
    // SAFETY: 两个字符串都以 NUL 结尾；数据指针为空时只查询长度，`bytes` 在调用期间有效。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    // 仅含结尾 NUL 的空字符串不算已配置。
    status == 0 && bytes > 2
}

#[cfg(not(windows))]
fn pac_configured() -> bool {
    false
}

/// 网络设置里的代理账号只属于它登记的那个代理端点。
fn rule_matches(rule: &ProxyAuthRule, proxy: &FtpProxy) -> Result<bool> {
    let endpoint = Url::parse(&rule.endpoint)?;
    let Some(kind) = proxy_kind(endpoint.scheme()) else { return Ok(false) };
    let socks = |kind| matches!(kind, FtpProxyKind::Socks5 | FtpProxyKind::Socks5Hostname);
    Ok((kind == proxy.kind || (socks(kind) && socks(proxy.kind)))
        && endpoint.host_str().is_some_and(|host| host.eq_ignore_ascii_case(&proxy.host))
        && endpoint.port().unwrap_or(default_port(kind)) == proxy.port)
}

async fn rule_credentials(rule: &ProxyAuthRule, network: &NetworkRuntime) -> Result<FtpProxyCredentials> {
    let auth = match rule.scheme {
        ProxyAuthScheme::Basic | ProxyAuthScheme::Socks5 => FtpProxyAuth::Basic,
        ProxyAuthScheme::Digest => FtpProxyAuth::Digest,
        ProxyAuthScheme::Ntlm | ProxyAuthScheme::Negotiate => {
            return Err(Error::InvalidNetwork(
                "FTP 不支持 NTLM / Negotiate 代理认证，请为 FTP 选择直连或其他代理".into(),
            ));
        }
    };
    let secret = network
        .auth
        .proxy_credentials(rule)
        .await?
        .ok_or_else(|| Error::InvalidNetwork("FTP 代理认证需要用户名和密码".into()))?;
    Ok(FtpProxyCredentials::new(rule.username.clone(), secret.expose(), auth)?)
}

#[derive(PartialEq, Eq)]
enum Outcome {
    Done,
    /// 尚未写入任何字节：重叠校验不符、REST 被拒或远端短于本地进度。
    Restart,
}

pub(super) async fn download(
    inner: &Inner,
    shared: &TaskShared,
    file: &File,
    idx: usize,
    cancel: &CancellationToken,
    runtime: &Runtime,
) -> Result<()> {
    let expected = shared.sync_probe.lock().unwrap().as_ref().and_then(|info| info.size);
    let local = shared.segments.lock().unwrap().segments[idx].pos;
    // SIZE 与 MDTM 未变（由 run_task 判定）只说明“可能是同一文件”；真正的把关是把本地末尾
    // RESUME_OVERLAP 字节与远端逐字节比对。暂停后继续与失败重试都走这里。
    let resume = runtime.resume.load(Ordering::Relaxed)
        && runtime.probed.lock().unwrap().rest_supported != Some(false)
        && expected.is_some_and(|size| local > RESUME_OVERLAP && local <= size);
    if resume {
        shared.segments.lock().unwrap().segments[idx].state = SegmentState::Active;
        if transfer(inner, shared, file, idx, cancel, runtime, expected, local).await? == Outcome::Done {
            return Ok(());
        }
        tracing::info!(task = shared.id.0, "FTP 续传未通过校验或服务器不支持 REST，从头下载");
    }
    {
        let mut map = shared.segments.lock().unwrap();
        map.segments[idx].start = 0;
        map.segments[idx].pos = 0;
        map.segments[idx].state = SegmentState::Active;
        shared.downloaded.store(0, Ordering::Relaxed);
    }
    // 每次重置也先存进度；失败时禁止截断旧的部分文件。
    if let Some(store) = &inner.store {
        store.save_task(&record_of(shared))?;
    }
    file.set_len(expected.unwrap_or(0))?;
    match transfer(inner, shared, file, idx, cancel, runtime, expected, 0).await? {
        Outcome::Done => Ok(()),
        Outcome::Restart => Err(Error::FtpContentChanged),
    }
}

/// 从 `start` 起写入文件。`start > 0` 时先用 REST 回退 RESUME_OVERLAP 字节，重叠部分只读入
/// 内存与本地比对，不落盘、不计配额与限速。
#[allow(clippy::too_many_arguments)]
async fn transfer(
    inner: &Inner,
    shared: &TaskShared,
    file: &File,
    idx: usize,
    cancel: &CancellationToken,
    runtime: &Runtime,
    expected: Option<u64>,
    start: u64,
) -> Result<Outcome> {
    let overlap = if start > 0 { RESUME_OVERLAP as usize } else { 0 };
    let mut download = runtime.client.download(runtime.request.clone(), start - overlap as u64)?;
    let result = async {
        let mut pos = start;
        let mut remote_tail = Vec::with_capacity(overlap);
        let mut verified = overlap == 0;
        loop {
            let chunk = tokio::select! {
                chunk = download.next_chunk() => chunk,
                _ = cancel.cancelled() => return Err(Error::Cancelled),
            };
            let Some(chunk) = chunk else { break };
            let mut body = &chunk[..];
            if !verified {
                let take = (overlap - remote_tail.len()).min(body.len());
                remote_tail.extend_from_slice(&body[..take]);
                body = &body[take..];
                if remote_tail.len() < overlap {
                    continue;
                }
                if !local_tail_matches(file, start - overlap as u64, &remote_tail)? {
                    return Ok(Outcome::Restart);
                }
                verified = true;
                remote_tail = Vec::new();
                if body.is_empty() {
                    continue;
                }
            }
            if expected.is_some_and(|size| pos + body.len() as u64 > size) {
                return Err(Error::FtpContentChanged);
            }
            super::write_chunk(inner, shared, file, idx, body, &mut pos, cancel).await?;
        }
        let finished = tokio::select! {
            result = download.finish() => result,
            _ = cancel.cancelled() => return Err(Error::Cancelled),
        };
        if !verified {
            return match finished {
                // 传输层的暂态故障照常交给重试；其余情况（REST 被拒、偏移越界、重叠区未读满）
                // 都没有可信的续传点。REST 被接受、随后的 RETR 却被永久拒绝的服务器同样只能
                // 从头下载，否则每次继续都在这里以同一个错误失败。
                Err(error) if !error.is_resume_rejected() && !error.is_retrieve_rejected() => Err(error.into()),
                _ => Ok(Outcome::Restart),
            };
        }
        let metadata = finished?;
        if expected.is_some_and(|size| size != pos) || metadata.size.is_some_and(|size| size != pos) {
            return Err(Error::FtpContentChanged);
        }
        file.set_len(pos)?;
        let mut map = shared.segments.lock().unwrap();
        let segment = &mut map.segments[idx];
        segment.end = pos;
        segment.state = SegmentState::Done;
        shared.total.store(pos, Ordering::Relaxed);
        Ok(Outcome::Done)
    }
    .await;
    if !matches!(result, Ok(Outcome::Done)) {
        // 包括 quota/限速等待取消、写入故障、校验不符和最终 FTP 响应失败；租约释放前确认线程退出。
        download.cancel().await?;
    }
    result
}

fn local_tail_matches(file: &File, offset: u64, remote: &[u8]) -> std::io::Result<bool> {
    let mut local = vec![0u8; remote.len()];
    let mut filled = 0;
    while filled < local.len() {
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, &mut local[filled..], offset + filled as u64)?;
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, &mut local[filled..], offset + filled as u64)?;
        if read == 0 {
            return Ok(false);
        }
        filled += read;
    }
    Ok(local == remote)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Url {
        Url::parse("ftp://files.example.test/pub/a.bin").unwrap()
    }

    #[test]
    fn implicit_tls_connects_to_the_port_written_in_the_address() {
        use crate::FtpTlsMode::{Explicit, Implicit};
        let connect = |address: &str, tls, written| {
            let options = FtpTaskOptions { tls, default_port_written: written, ..Default::default() };
            request_for(&Url::parse(address).unwrap(), &options).unwrap().connection_url()
        };
        assert!(default_port_written(" ftp://files.example.test:21/a.bin "));
        for address in
            ["ftp://files.example.test/a.bin", "ftp://files.example.test:2121/a.bin", "ftps://files.example.test:21/a.bin"]
        {
            assert!(!default_port_written(address), "{address}");
        }
        let address = "ftp://files.example.test/a.bin";
        assert_eq!(connect(address, Implicit, true), "ftps://files.example.test:21/a.bin");
        assert_eq!(connect(address, Implicit, false), "ftps://files.example.test/a.bin");
        assert_eq!(connect(address, Explicit, true), address);
    }

    #[test]
    fn system_proxy_uses_the_tunnel_rule_and_honors_exclusions() {
        let matcher = Matcher::builder().https("http://proxy.example.test:3128").no("internal.example.test").build();
        let (proxy, login) = system_proxy(&matcher, &target(), false).unwrap().unwrap();
        assert_eq!((proxy.kind, proxy.host.as_str(), proxy.port), (FtpProxyKind::HttpTunnel, "proxy.example.test", 3128));
        assert!(proxy.bypass_hosts.is_empty() && login.is_none());
        let excluded = Url::parse("ftp://internal.example.test/a.bin").unwrap();
        assert!(system_proxy(&matcher, &excluded, false).unwrap().is_none());

        let socks = Matcher::builder().all("socks5h://user:secret-pass@127.0.0.1").build();
        let (proxy, login) = system_proxy(&socks, &target(), false).unwrap().unwrap();
        assert_eq!((proxy.kind, proxy.port), (FtpProxyKind::Socks5Hostname, 1080));
        assert!(login.is_some());

        // HTTP 隧道代理地址里自带的账号同样交给该代理，地址本身不带账号。
        let tunnel = Matcher::builder().https("http://user:secret-pass@proxy.example.test:3128").build();
        let (proxy, login) = system_proxy(&tunnel, &target(), false).unwrap().unwrap();
        assert_eq!(
            (proxy.kind, proxy.host.as_str(), proxy.port),
            (FtpProxyKind::HttpTunnel, "proxy.example.test", 3128)
        );
        assert!(login.is_some());
    }

    #[test]
    fn system_proxy_that_cannot_carry_ftp_is_an_explicit_error() {
        let none = Matcher::builder().build();
        assert!(system_proxy(&none, &target(), false).unwrap().is_none());
        // 只有 PAC：不能悄悄直连。
        assert!(matches!(system_proxy(&none, &target(), true), Err(Error::InvalidNetwork(_))));
        // 本机回环地址没有代理可走，有 PAC 也直连。
        for local in ["ftp://127.0.0.1:2121/a.bin", "ftp://[::1]/a.bin", "ftp://localhost/a.bin"] {
            assert!(system_proxy(&none, &Url::parse(local).unwrap(), true).unwrap().is_none(), "{local}");
        }
        // PAC 与静态代理并存：排除列表里的主机是用户明确要求直连的，其余照常走静态代理。
        let both =
            Matcher::builder().https("http://proxy.example.test:3128").no(".corp.example.test, 10.0.0.0/8").build();
        for excluded in ["ftp://nas.corp.example.test/a.bin", "ftp://10.1.2.3/a.bin"] {
            assert!(system_proxy(&both, &Url::parse(excluded).unwrap(), true).unwrap().is_none(), "{excluded}");
        }
        assert!(system_proxy(&both, &target(), true).unwrap().is_some());
        let socks4 = Matcher::builder().all("socks4://127.0.0.1:1080").build();
        assert!(matches!(system_proxy(&socks4, &target(), false), Err(Error::InvalidNetwork(_))));
        // 只为 http:// 目标配置的代理不承担隧道，FTP 直连，与 HTTPS 下载一致。
        let http_only = Matcher::builder().http("http://127.0.0.1:8080").build();
        assert!(system_proxy(&http_only, &target(), false).unwrap().is_none());
    }

    #[test]
    fn proxy_account_only_matches_its_own_endpoint() {
        let rule = |endpoint: &str| ProxyAuthRule {
            endpoint: endpoint.into(),
            scheme: ProxyAuthScheme::Basic,
            username: "user".into(),
            storage: crate::CredentialStorage::Session,
            credential_ref: None,
        };
        let proxy =
            |kind, host: &str, port| FtpProxy { kind, host: host.into(), port, bypass_hosts: Vec::new() };
        let http = proxy(FtpProxyKind::HttpTunnel, "Proxy.example.test", 80);
        assert!(rule_matches(&rule("http://proxy.example.test"), &http).unwrap());
        assert!(!rule_matches(&rule("http://proxy.example.test:8080"), &http).unwrap());
        assert!(!rule_matches(&rule("https://proxy.example.test:80"), &http).unwrap());
        assert!(!rule_matches(&rule("http://other.example.test"), &http).unwrap());
        let socks = proxy(FtpProxyKind::Socks5Hostname, "127.0.0.1", 1080);
        assert!(rule_matches(&rule("socks5://127.0.0.1"), &socks).unwrap());
    }
}
