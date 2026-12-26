use thiserror::Error;

/// 任务错误会持久化，且可能被写入日志。只按错误类型归类，不直接显示带凭据或签名的 URL。
fn request_failure(error: &reqwest::Error) -> &'static str {
    use std::error::Error as _;
    use std::io::ErrorKind;
    use swoop_i18n::tr;

    if error.is_timeout() {
        return if error.is_connect() { tr!("连接超时") } else { tr!("请求超时") };
    }
    if error.is_dns() {
        return tr!("无法解析下载服务器或代理的域名");
    }
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(tls) = cause.downcast_ref::<rustls::Error>() {
            return match tls {
                rustls::Error::InvalidCertificate(_) => tr!("HTTPS 证书验证失败，请检查系统时间和证书信任设置"),
                _ => tr!("TLS 握手失败，服务器可能不支持所选的加密方式"),
            };
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::ConnectionRefused => return tr!("连接被拒绝，请检查服务器端口和代理设置"),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe => {
                    return tr!("网络连接中断，请检查网络和代理设置");
                }
                _ => {}
            }
            if let Some(inner) = io.get_ref() {
                source = Some(inner);
                continue;
            }
        }
        source = cause.source();
    }
    if error.is_connect() {
        tr!("无法连接下载服务器，请检查网络和代理设置")
    } else if error.is_body() || error.is_decode() {
        tr!("读取下载数据失败，请稍后重试")
    } else {
        tr!("HTTP 请求失败，请检查链接和代理设置")
    }
}

fn disk_space_message(needed: u64, available: u64) -> String {
    let needed = needed.div_ceil(1 << 20);
    let available = available / (1 << 20);
    swoop_i18n::trf!("磁盘空间不足：还需 {needed} MiB，可用 {available} MiB")
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("站点认证错误: {0}")]
    Authentication(String),
    #[error("认证传输失败（libcurl 错误 {0}）")]
    AuthTransport(u32),
    #[error("{}", crate::ftp::failure_message(.0))]
    Ftp(#[from] swoop_ftp::Error),
    #[error("等待 FTP 认证，请重新输入密码后继续")]
    FtpAuthenticationRequired,
    #[error("FTP 文件大小与探测结果不一致，未接受下载结果")]
    FtpContentChanged,
    #[error("HTTP 状态码 {0}")]
    Http(u16),
    #[error("HTTP 状态码 {status}（服务器要求 {} 秒后重试）", .after.as_secs())]
    Throttled { status: u16, after: std::time::Duration },
    #[error("{}", request_failure(.0))]
    Request(#[from] reqwest::Error),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("无效的 URL: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("无效的请求头: {0}")]
    InvalidHeader(String),
    #[error("暂不支持的协议: {0}")]
    UnsupportedScheme(String),
    #[error("链接应是 {0}，服务器却返回了网页（可能需要登录、验证，或链接已失效）")]
    HtmlInsteadOfFile(String),
    #[error("服务器未接受分段下载请求")]
    RangeNotSupported,
    #[error("服务器返回的数据范围与请求的不一致，已停止写入")]
    RangeMismatch,
    #[error("下载期间远端文件发生了变化；重新开始任务会按新版本从头下载")]
    RemoteChanged,
    #[error("{}", disk_space_message(*.needed, *.available))]
    InsufficientSpace { needed: u64, available: u64 },
    #[error("SHA-256 需为 64 位十六进制")]
    InvalidChecksum,
    #[error("SHA-256 校验不符：实际为 {actual}，文件已保留")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("{mismatch}于 {}", path.display())]
    RetainedDownload {
        #[source]
        mismatch: Box<Error>,
        path: std::path::PathBuf,
    },
    #[error("服务器提前关闭了连接")]
    ShortRead,
    #[error("下载未完成")]
    Incomplete,
    #[error("任务已取消")]
    Cancelled,
    #[error("同名文件已存在，等待处理")]
    FileConflict,
    #[error("已跳过同名文件")]
    FileSkipped,
    #[error("任务不存在")]
    TaskNotFound,
    #[error("无法修改任务: {0}")]
    InvalidTaskUpdate(String),
    #[error("队列不存在")]
    QueueNotFound,
    #[error("无效的队列设置: {0}")]
    InvalidQueue(String),
    #[error("流量额度错误: {0}")]
    InvalidQuota(String),
    #[error("无效的网络设置: {0}")]
    InvalidNetwork(String),
    #[error("无法安全同步: {0}")]
    UnsafeSync(String),
    #[error("数据库由更新版本的 Swoop 创建（结构版本 {found}，本程序支持到 {supported}），请升级后再打开")]
    NewerDatabase { found: u32, supported: u32 },
    #[error("数据库错误: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("序列化错误: {0}")]
    Json(#[from] serde_json::Error),
    #[error("内部错误: {0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;
