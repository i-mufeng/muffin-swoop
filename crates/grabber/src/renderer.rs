//! Explicit, isolated Chromium execution with a project-scoped local proxy.
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use hyper_util::client::proxy::matcher::Matcher;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use url::Url;

use crate::{Context, FetchError, allowed, canonical, pace, robots_allowed};

/// Browsers rendering at once in one run; each is a whole Chromium process tree.
pub(super) const MAX_RENDERS: usize = 2;

pub(super) async fn render(context: &Arc<Context>, url: &Url) -> Result<Vec<u8>, FetchError> {
    let _slot = tokio::select! {
        biased;
        _ = context.stop.cancelled() => return Err(FetchError::Cancelled),
        permit = context.renders.acquire() => permit.map_err(failed)?,
    };
    let options = &context.config.render;
    // Removed at the end, after the browser tree is gone.
    std::fs::create_dir_all(&context.profiles)
        .map_err(crate::Error::from)
        .and_then(|()| crate::ensure_real_dir(&context.profiles))
        .map_err(|error| FetchError::Failed(format!("无法创建隔离浏览器目录：{error}")))?;
    let profile = tempfile::Builder::new()
        .prefix("profile-")
        .tempdir_in(&context.profiles)
        .map_err(|error| FetchError::Failed(format!("无法创建隔离浏览器目录：{error}")))?;
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(failed)?;
    let address = listener.local_addr().map_err(failed)?;
    let stop = context.stop.child_token();
    // Dropping this future mid-render (its task aborted) stops the proxy too.
    let _stop_on_exit = stop.clone().drop_guard();
    let proxy = AbortOnDropHandle::new(tokio::spawn(serve_proxy(listener, context.clone(), stop.clone())));
    let mut command = Command::new(&options.executable);
    command
        .args([
            "--headless=new",
            "--dump-dom",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-sync",
            "--disable-extensions",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-breakpad",
            "--disable-quic",
            "--disable-features=MediaRouter,OptimizationHints,AutofillServerCommunication,WebTransport,DirectSockets",
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
            "--proxy-bypass-list=<-loopback>",
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
        ])
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .arg(format!("--proxy-server=http://{address}"))
        .arg(format!("--virtual-time-budget={}", options.virtual_time_ms))
        .arg(url.as_str());
    let mut browser = match Browser::spawn(command) {
        Ok(browser) => browser,
        Err(error) => {
            stop.cancel();
            let _ = proxy.await;
            return Err(FetchError::Failed(format!("无法启动动态渲染浏览器：{error}")));
        }
    };
    let limit = options.max_dom_bytes.min(context.config.max_file_bytes);
    let mut output = browser.child.stdout.take().expect("piped browser stdout").take(limit + 1);
    let mut error_output = browser.child.stderr.take().expect("piped browser stderr");
    let stderr = AbortOnDropHandle::new(tokio::spawn(async move {
        let _ = tokio::io::copy(&mut error_output, &mut tokio::io::sink()).await;
    }));
    let operation = async {
        let mut dom = Vec::new();
        let read = async { output.read_to_end(&mut dom).await.map_err(failed) };
        let exit = async {
            let status = browser.child.wait().await.map_err(failed)?;
            // Helper processes that inherited stdout would keep the pipe open
            // after the browser exits; end them so the read reaches its end.
            browser.end_descendants();
            Ok::<_, FetchError>(status)
        };
        let (_, status) = tokio::try_join!(read, exit)?;
        if dom.len() as u64 > limit {
            return Err(FetchError::Failed("动态渲染 DOM 超过配置上限".into()));
        }
        if !status.success() {
            return Err(FetchError::Failed(format!("动态渲染浏览器退出：{status}")));
        }
        let text = std::str::from_utf8(&dom).map_err(|_| FetchError::Failed("动态渲染输出不是 UTF-8 HTML".into()))?;
        if !text.to_ascii_lowercase().contains("<html") || text.contains("chrome-error://chromewebdata") {
            return Err(FetchError::Failed("动态渲染未取得有效页面 DOM".into()));
        }
        Ok(dom)
    };
    let result = tokio::select! {
        biased;
        _ = context.stop.cancelled() => Err(FetchError::Cancelled),
        _ = stop.cancelled() => Err(FetchError::Failed("动态渲染浏览器流量超过配置上限".into())),
        result = tokio::time::timeout(Duration::from_secs(options.timeout_secs), operation) => {
            result.unwrap_or_else(|_| Err(FetchError::Failed("动态渲染超时".into())))
        }
    };
    // Ends the whole tree on every outcome (cancellation while stdout or a
    // tunnel is still open included) and reaps the direct child.
    browser.terminate(result.is_err()).await;
    stop.cancel();
    let _ = proxy.await;
    drop(stderr);
    drop(browser);
    remove_profile(profile).await;
    result
}

/// Windows can refuse to delete files of processes that just ended until
/// their handles are released, so removal is retried briefly. A profile that
/// still cannot be removed is swept by the project's next run.
async fn remove_profile(profile: tempfile::TempDir) {
    let path = profile.keep();
    for _ in 0..40 {
        match std::fs::remove_dir_all(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            _ => return,
        }
    }
}

/// The browser and every process it starts. On Windows they share a job
/// object that kills them all when its last handle closes, so they also end
/// when the application exits or crashes. Elsewhere the browser leads its own
/// process group.
struct Browser {
    child: Child,
    #[cfg(windows)]
    job: job::Job,
}
impl Browser {
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
            // Suspended until it is in the job, so no helper can start outside it.
            command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
            let job = job::Job::new()?;
            let mut child = command.spawn()?;
            let adopted = match (child.raw_handle(), child.id()) {
                (Some(handle), Some(pid)) => job.adopt(handle, pid),
                _ => Err(std::io::Error::other("浏览器进程已退出")),
            };
            if let Err(error) = adopted {
                let _ = child.start_kill();
                return Err(error);
            }
            Ok(Self { child, job })
        }
        #[cfg(not(windows))]
        Ok(Self { child: command.spawn()? })
    }

    /// Ends what is left of the tree once the browser itself has exited.
    fn end_descendants(&self) {
        #[cfg(windows)]
        self.job.terminate();
    }

    /// `failed`: the render did not finish normally, so the browser may still
    /// be running. Waits (bounded) until the tree is gone so its profile can be
    /// removed.
    async fn terminate(&mut self, failed: bool) {
        #[cfg(windows)]
        {
            let _ = failed;
            self.job.terminate();
            for _ in 0..100 {
                if self.job.active_processes() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        #[cfg(unix)]
        if failed && let Some(id) = self.child.id() {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", "--", &format!("-{id}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::RawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    pub struct Job(HANDLE);
    // SAFETY: a job object handle may be used and closed from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> std::io::Result<Self> {
            // SAFETY: the handle is checked and then owned by the returned value;
            // the limit structure outlives the call that reads it.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let job = Self(handle);
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) == 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(job)
            }
        }

        /// Puts a process created suspended into the job, then starts it.
        pub fn adopt(&self, process: RawHandle, pid: u32) -> std::io::Result<()> {
            // SAFETY: `process` is the live handle owned by the caller's Child.
            if unsafe { AssignProcessToJobObject(self.0, process as HANDLE) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            resume(pid)
        }

        pub fn terminate(&self) {
            // SAFETY: valid job handle; failure only means nothing was left to end.
            unsafe { TerminateJobObject(self.0, 1) };
        }

        pub fn active_processes(&self) -> u32 {
            // SAFETY: the output structure is sized for this information class.
            unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                if QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return 0;
                }
                info.ActiveProcesses
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // Closing the last handle kills any process still in the job.
            // SAFETY: the handle is owned by this value and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Resumes the threads of a process created with CREATE_SUSPENDED.
    fn resume(pid: u32) -> std::io::Result<()> {
        // SAFETY: snapshot and thread handles are checked and closed here; the
        // entry's dwSize is set as Thread32First requires.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut resumed = false;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed |= ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            if resumed { Ok(()) } else { Err(std::io::Error::other("无法启动挂起的浏览器进程")) }
        }
    }
}

fn failed(error: impl std::fmt::Display) -> FetchError {
    FetchError::Failed(format!("动态渲染：{error}"))
}
fn charge(context: &Context, count: usize, stop: &CancellationToken) -> std::io::Result<()> {
    if context
        .rendered_used
        .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(count as u64).filter(|used| *used <= context.config.render.max_network_bytes)
        })
        .is_err()
    {
        stop.cancel();
        return Err(std::io::Error::other("browser response budget exceeded"));
    }
    Ok(())
}
async fn serve_proxy(listener: TcpListener, context: Arc<Context>, stop: CancellationToken) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            connection = listener.accept(), if connections.len() < 32 => {
                let Ok((socket, _)) = connection else { break; };
                let context = context.clone();
                let stop = stop.clone();
                connections.spawn(async move {
                    tokio::select! {
                        _ = stop.cancelled() => {},
                        _ = tokio::time::timeout(Duration::from_secs(context.config.render.timeout_secs), handle(socket, &context, &stop)) => {},
                    }
                });
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}
async fn deny(socket: &mut TcpStream) -> std::io::Result<()> {
    socket.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await
}
/// An HTTP message head up to the blank line; `None` at end of stream or past 16 KiB.
async fn read_head(socket: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= 16384 || socket.read(&mut byte).await? == 0 {
            return Ok(None);
        }
        head.push(byte[0]);
    }
    String::from_utf8(head).map(Some).map_err(std::io::Error::other)
}
async fn handle(mut socket: TcpStream, context: &Context, stop: &CancellationToken) -> std::io::Result<()> {
    let Some(headers) = read_head(&mut socket).await? else {
        return Ok(());
    };
    let mut first = headers.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let target = first.next().unwrap_or("");
    if method == "CONNECT" {
        let Ok(url) = canonical(&format!("https://{target}/")) else {
            return deny(&mut socket).await;
        };
        if !allowed(context, &url) {
            return deny(&mut socket).await;
        }
        let authority = format!("{}:{}", url.host_str().unwrap_or(""), url.port_or_known_default().unwrap_or(443));
        let mut upstream = connect_upstream(context.tunnel.as_ref(), &authority).await?;
        socket.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
        let (mut browser_read, mut browser_write) = socket.split();
        let (mut server_read, mut server_write) = upstream.split();
        let upload = tokio::io::copy(&mut browser_read, &mut server_write);
        let download = async {
            let mut buffer = [0u8; 16384];
            loop {
                let size = server_read.read(&mut buffer).await?;
                if size == 0 {
                    break;
                }
                charge(context, size, stop)?;
                browser_write.write_all(&buffer[..size]).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        tokio::select! { _ = upload => {}, _ = download => {} }
        return Ok(());
    }
    if !matches!(method, "GET" | "HEAD") {
        return deny(&mut socket).await;
    }
    let Ok(url) = canonical(target) else {
        return deny(&mut socket).await;
    };
    if url.scheme() != "http" || !allowed(context, &url) {
        return deny(&mut socket).await;
    }
    let Ok(delay) = robots_allowed(context, &url).await else {
        return deny(&mut socket).await;
    };
    // The browser's requests share the origin's Crawl-delay schedule with the crawl.
    if let Some(delay) = delay
        && pace(context, &url, delay).await.is_err()
    {
        return Ok(());
    }
    // Browser cookies/auth are not forwarded over HTTP. HTTPS runs only in the
    // independent profile; CONNECT can constrain origin but not encrypted paths.
    let request = if method == "HEAD" { context.client.head(url) } else { context.client.get(url) };
    let mut response = request.send().await.map_err(std::io::Error::other)?;
    let mut response_headers = format!("HTTP/1.1 {} Render\r\nConnection: close\r\n", response.status().as_u16());
    for (name, value) in response.headers() {
        if ["connection", "transfer-encoding", "set-cookie", "proxy-authenticate"].contains(&name.as_str()) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            response_headers.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    response_headers.push_str("\r\n");
    charge(context, response_headers.len(), stop)?;
    socket.write_all(response_headers.as_bytes()).await?;
    while let Some(bytes) = response.chunk().await.map_err(std::io::Error::other)? {
        charge(context, bytes.len(), stop)?;
        socket.write_all(&bytes).await?;
    }
    Ok(())
}

/// A TCP stream to `authority` (host:port) through the upstream proxy that
/// applies to it, the same choice the crawl's HTTP client makes. HTTP proxies
/// get a CONNECT request and SOCKS5 proxies a CONNECT command; other proxy
/// kinds fail the tunnel rather than bypass the proxy.
async fn connect_upstream(tunnel: Option<&Matcher>, authority: &str) -> std::io::Result<TcpStream> {
    let destination = format!("https://{authority}/").parse::<http::Uri>().map_err(std::io::Error::other)?;
    let Some(proxy) = tunnel.and_then(|matcher| matcher.intercept(&destination)) else {
        return TcpStream::connect(authority).await;
    };
    let uri = proxy.uri();
    let scheme = uri.scheme_str().unwrap_or("");
    let host = uri.host().ok_or_else(|| std::io::Error::other("上游代理地址缺少主机"))?;
    let port = uri.port_u16().unwrap_or(if scheme == "http" { 80 } else { 1080 });
    if !matches!(scheme, "http" | "socks5" | "socks5h") {
        return Err(std::io::Error::other(format!("动态渲染的 HTTPS 隧道不支持 {scheme} 上游代理")));
    }
    let mut stream = TcpStream::connect(format!("{host}:{port}")).await?;
    if scheme == "http" {
        http_connect(&mut stream, authority, proxy.basic_auth()).await?;
    } else {
        socks5_connect(&mut stream, authority, scheme == "socks5h", proxy.raw_auth()).await?;
    }
    Ok(stream)
}
async fn http_connect(
    stream: &mut TcpStream,
    authority: &str,
    auth: Option<&http::HeaderValue>,
) -> std::io::Result<()> {
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(value) = auth.and_then(|value| value.to_str().ok()) {
        request.push_str(&format!("Proxy-Authorization: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    let head = read_head(stream).await?.ok_or_else(|| std::io::Error::other("上游代理未返回隧道响应"))?;
    let status = head.lines().next().unwrap_or("");
    if !status.split_whitespace().nth(1).is_some_and(|code| code.starts_with('2')) {
        return Err(std::io::Error::other(format!("上游代理拒绝建立隧道：{status}")));
    }
    Ok(())
}
async fn socks5_connect(
    stream: &mut TcpStream,
    authority: &str,
    remote_dns: bool,
    auth: Option<(&str, &str)>,
) -> std::io::Result<()> {
    let refused = |reason: &str| std::io::Error::other(format!("SOCKS5 代理{reason}"));
    let (host, port) = authority.rsplit_once(':').ok_or_else(|| refused("目标地址无效"))?;
    let port = port.parse::<u16>().map_err(|_| refused("目标端口无效"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    stream.write_all(if auth.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] }).await?;
    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await?;
    match (choice, auth) {
        ([5, 0], _) => {}
        ([5, 2], Some((user, password))) if user.len() <= 255 && password.len() <= 255 => {
            let mut request = vec![1, user.len() as u8];
            request.extend_from_slice(user.as_bytes());
            request.push(password.len() as u8);
            request.extend_from_slice(password.as_bytes());
            stream.write_all(&request).await?;
            let mut reply = [0u8; 2];
            stream.read_exact(&mut reply).await?;
            if reply[1] != 0 {
                return Err(refused("认证失败"));
            }
        }
        _ => return Err(refused("不接受可用的认证方式")),
    }
    let address = match host.parse::<IpAddr>() {
        Ok(ip) => Some(ip),
        Err(_) if remote_dns => None,
        Err(_) => Some(
            tokio::net::lookup_host(authority).await?.next().ok_or_else(|| refused("目标主机无法解析"))?.ip(),
        ),
    };
    let mut request = vec![5, 1, 0];
    match address {
        Some(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        Some(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
        None => {
            let name = u8::try_from(host.len()).map_err(|_| refused("目标主机名过长"))?;
            request.extend_from_slice(&[3, name]);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await?;
    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await?;
    if reply[0] != 5 || reply[1] != 0 {
        return Err(refused(&format!("拒绝连接（代码 {}）", reply[1])));
    }
    let bound = match reply[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length).await?;
            usize::from(length[0])
        }
        _ => return Err(refused("返回了无效地址")),
    };
    let mut rest = vec![0u8; bound + 2];
    stream.read_exact(&mut rest).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Echoes four bytes after `handshake` has run on the accepted connection.
    async fn fake_proxy<F, Fut>(handshake: F) -> (u16, tokio::task::JoinHandle<String>)
    where
        F: FnOnce(TcpStream) -> Fut + Send + 'static,
        Fut: Future<Output = (TcpStream, String)> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (mut socket, seen) = handshake(socket).await;
            let mut ping = [0u8; 4];
            if socket.read_exact(&mut ping).await.is_ok() {
                socket.write_all(&ping).await.unwrap();
            }
            seen
        });
        (port, task)
    }
    async fn ping(stream: &mut TcpStream) {
        stream.write_all(b"ping").await.unwrap();
        let mut pong = [0u8; 4];
        stream.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"ping");
    }

    #[tokio::test]
    async fn tunnels_use_the_http_proxy_with_its_credentials() {
        let (port, seen) = fake_proxy(|mut socket| async move {
            let head = read_head(&mut socket).await.unwrap().unwrap();
            socket.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.unwrap();
            (socket, head)
        })
        .await;
        let matcher = Matcher::builder().all(format!("http://user:secret@127.0.0.1:{port}")).build();
        let mut stream = connect_upstream(Some(&matcher), "site.test:443").await.unwrap();
        ping(&mut stream).await;
        let head = seen.await.unwrap();
        assert!(head.starts_with("CONNECT site.test:443 HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("Proxy-Authorization: Basic dXNlcjpzZWNyZXQ=\r\n"), "{head}");
    }

    #[tokio::test]
    async fn refused_proxy_tunnels_fail_instead_of_going_direct() {
        let (port, _seen) = fake_proxy(|mut socket| async move {
            let head = read_head(&mut socket).await.unwrap().unwrap();
            socket.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await.unwrap();
            (socket, head)
        })
        .await;
        let matcher = Matcher::builder().all(format!("http://127.0.0.1:{port}")).build();
        let error = connect_upstream(Some(&matcher), "site.test:443").await.unwrap_err();
        assert!(error.to_string().contains("407"), "{error}");
        let https = Matcher::builder().all("https://127.0.0.1:1").build();
        assert!(connect_upstream(Some(&https), "site.test:443").await.is_err());
    }

    #[tokio::test]
    async fn tunnels_use_socks5h_with_remote_names() {
        let (port, seen) = fake_proxy(|mut socket| async move {
            let mut greeting = [0u8; 3];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).await.unwrap();
            let mut request = [0u8; 5];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(request[..4], [5, 1, 0, 3]);
            let mut name = vec![0u8; usize::from(request[4]) + 2];
            socket.read_exact(&mut name).await.unwrap();
            socket.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            let port = u16::from_be_bytes([name[name.len() - 2], name[name.len() - 1]]);
            (socket, format!("{}:{port}", String::from_utf8_lossy(&name[..name.len() - 2])))
        })
        .await;
        let matcher = Matcher::builder().all(format!("socks5h://127.0.0.1:{port}")).build();
        let mut stream = connect_upstream(Some(&matcher), "site.test:8443").await.unwrap();
        ping(&mut stream).await;
        assert_eq!(seen.await.unwrap(), "site.test:8443");
    }

    #[tokio::test]
    async fn browser_requests_keep_the_crawl_delay() {
        // Origin with a 300 ms Crawl-delay that records when each page request arrives.
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", origin.local_addr().unwrap());
        let arrivals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = arrivals.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = origin.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let head = read_head(&mut socket).await.unwrap().unwrap();
                    let body = if head.starts_with("GET /robots.txt ") {
                        "User-agent: *\nCrawl-delay: 0.3\n"
                    } else {
                        seen.lock().unwrap().push(std::time::Instant::now());
                        "ok"
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
                });
            }
        });
        let start = Url::parse(&format!("{base}/")).unwrap();
        let config = crate::GrabberConfig { start_url: start.to_string(), ..Default::default() };
        let context = Arc::new(Context {
            config,
            start,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            stop: CancellationToken::new(),
            used: Default::default(),
            rendered_used: Default::default(),
            limited: Default::default(),
            robots: Default::default(),
            pace: Default::default(),
            renders: tokio::sync::Semaphore::new(MAX_RENDERS),
            profiles: std::env::temp_dir(),
            tunnel: None,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let _stop = stop.clone().drop_guard();
        tokio::spawn(serve_proxy(listener, context, stop));
        for path in ["/", "/style.css", "/image.png"] {
            let mut browser = TcpStream::connect(proxy).await.unwrap();
            browser.write_all(format!("GET {base}{path} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = String::new();
            browser.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        }
        let arrivals = arrivals.lock().unwrap().clone();
        assert_eq!(arrivals.len(), 3);
        for pair in arrivals.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(gap >= Duration::from_millis(280), "requests {gap:?} apart");
        }
    }

    #[tokio::test]
    async fn bypassed_and_unproxied_tunnels_connect_directly() {
        for bypass in [true, false] {
            let (port, seen) = fake_proxy(|socket| async move { (socket, String::new()) }).await;
            let authority = format!("127.0.0.1:{port}");
            let matcher = Matcher::builder().all("http://127.0.0.1:9").no("127.0.0.1").build();
            let mut stream = connect_upstream(bypass.then_some(&matcher), &authority).await.unwrap();
            ping(&mut stream).await;
            seen.await.unwrap();
        }
    }
}
