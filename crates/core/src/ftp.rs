//! FTP 任务的非敏感持久化选项。密码始终使用独立的会话凭据。
use serde::{Deserialize, Serialize};
use swoop_ftp::{FtpClient, FtpConfig, FtpProxy, FtpRequest, FtpTlsMode};
use url::Url;

use crate::{Error, Result};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FtpProxyPolicy {
    /// 遵循 NetworkPolicy 的手动代理；不支持自动系统代理时明确失败。
    #[default]
    Network,
    /// 用户明确选择 FTP 直连，不隐式忽略已有网络代理。
    Direct,
    Custom(FtpProxy),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FtpTaskOptions {
    /// FTP 专用超时、主动/被动连接、CA、缓冲配置。proxy 必须留空，代理由 proxy 字段选择。
    pub config: FtpConfig,
    pub tls: FtpTlsMode,
    /// Some 表示必须有匹配的会话凭据；恢复任务时不得退回匿名登录。
    pub username: Option<String>,
    pub proxy: FtpProxyPolicy,
    /// 地址原文写明了 `ftp://` 的默认端口 `:21`。URL 规范化会丢掉它，隐式 TLS 据此连 21
    /// 而不是 990。由引擎按任务地址维护，调用方传入的值不起作用。
    pub default_port_written: bool,
}

/// 把传输错误归类成用户能据此操作的提示。只使用 libcurl 结果码与 FTP 状态码，
/// 不含服务器回复原文、地址或账号；数字码作为附注保留，便于排查。
pub(crate) fn failure_message(error: &swoop_ftp::Error) -> String {
    use swoop_i18n::{tr, trf};
    let (code, status) = match error {
        swoop_ftp::Error::Transfer { code, status } => (i64::from(*code), *status),
        swoop_ftp::Error::CaUnreadable => return tr!("CA 证书文件无法读取").into(),
        swoop_ftp::Error::CaInvalid => return tr!("CA 证书文件中没有 PEM 证书").into(),
        swoop_ftp::Error::ActiveProxy => return tr!("FTP 主动模式不能通过代理使用").into(),
        other => return trf!("FTP 传输失败：{other}"),
    };
    let message = match (code, status) {
        (67, _) | (_, 530) => tr!("FTP 登录失败，用户名或密码不正确"),
        (78, _) | (9, _) | (_, 550) => tr!("FTP 服务器上没有这个文件，或当前账号无权读取"),
        (_, 421) => tr!("FTP 服务器繁忙或连接数已满，请稍后再试"),
        (5 | 6, _) => tr!("无法解析 FTP 服务器或代理的地址"),
        (97, _) | (_, 407) => tr!("代理拒绝了连接，请检查代理地址和账号"),
        (7, _) => tr!("无法连接 FTP 服务器，请检查地址、端口和代理设置"),
        (28, _) => tr!("FTP 连接或传输超时"),
        (60, _) => tr!("FTP 服务器证书未通过验证"),
        (77, _) => tr!("CA 证书文件无法读取"),
        (35 | 64, _) => tr!("TLS 握手失败，服务器可能不支持所选的加密方式"),
        (10 | 12 | 13 | 14 | 15 | 30, _) | (_, 425) => tr!("FTP 数据连接建立失败，可尝试切换主动或被动模式"),
        (18 | 52 | 55 | 56, _) | (_, 426 | 451) => tr!("FTP 传输中断，文件不完整"),
        _ => return trf!("FTP 传输失败（libcurl {code}，FTP {status}）"),
    };
    let note = trf!("（libcurl {code}，FTP {status}）");
    format!("{message}{note}")
}

impl FtpTaskOptions {
    pub fn for_url(value: &str) -> Result<Self> {
        let request = FtpRequest::new(value)?;
        let url = Url::parse(value)?;
        Ok(Self {
            default_port_written: request.default_port_written(),
            tls: if url.scheme() == "ftps" {
                FtpTlsMode::Implicit
            } else {
                FtpTlsMode::Plain
            },
            ..Self::default()
        })
    }

    pub fn validate(&self, url: &str) -> Result<()> {
        FtpRequest::new(url)?.with_tls(self.tls)?;
        if self
            .username
            .as_ref()
            .is_some_and(|name| name.is_empty() || name.contains(['\0', '\r', '\n']))
        {
            return Err(Error::InvalidTaskUpdate("FTP 用户名无效".into()));
        }
        if self.config.proxy.is_some() {
            return Err(Error::InvalidNetwork(
                "FTP 代理须通过 FtpProxyPolicy 选择".into(),
            ));
        }
        let mut config = self.config.clone();
        if let FtpProxyPolicy::Custom(proxy) = &self.proxy {
            config.proxy = Some(proxy.clone());
        }
        FtpClient::new(config)?;
        Ok(())
    }

    /// 用户保存配置时提前检查 CA 文件，免得到连接时才以证书错误失败。不放进 `validate`：
    /// 加载历史任务时文件可能已被移走，那只应让该任务在连接时失败。
    pub fn check_ca(&self) -> Result<()> {
        let Some(path) = &self.config.ca_certificate else { return Ok(()) };
        if !path.is_absolute() {
            return Err(Error::InvalidTaskUpdate("CA 证书须填写完整路径".into()));
        }
        swoop_ftp::read_ca_bundle(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{FtpTaskOptions, failure_message};
    use swoop_ftp::Error;

    #[test]
    fn transfer_failures_are_classified_without_raw_library_text() {
        let _locale = crate::test_locale(swoop_i18n::Language::Chinese);
        let message = |code, status| failure_message(&Error::Transfer { code, status });
        for (code, status, expected) in [
            (67, 530, "用户名或密码"),
            (0, 530, "用户名或密码"),
            (78, 550, "没有这个文件"),
            (0, 421, "繁忙"),
            (6, 0, "无法解析"),
            (7, 0, "无法连接"),
            (28, 0, "超时"),
            (60, 234, "证书未通过验证"),
            (77, 234, "CA 证书文件无法读取"),
            (64, 500, "TLS 握手失败"),
            (30, 500, "数据连接"),
            (18, 150, "文件不完整"),
            (97, 0, "代理拒绝"),
        ] {
            let text = message(code, status);
            assert!(text.contains(expected), "{code}/{status}: {text}");
            assert!(text.contains(&format!("libcurl {code}，FTP {status}")), "{text}");
            assert!(!text.contains("operation failed"), "{text}");
        }
        assert_eq!(message(2, 0), "FTP 传输失败（libcurl 2，FTP 0）");
        assert_eq!(failure_message(&Error::CaInvalid), "CA 证书文件中没有 PEM 证书");
    }

    #[test]
    fn ca_path_is_checked_when_the_user_saves_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = FtpTaskOptions::default();
        options.check_ca().unwrap();
        options.config.ca_certificate = Some("ca.pem".into());
        assert!(options.check_ca().unwrap_err().to_string().contains("完整路径"));
        let path = dir.path().join("证书.pem");
        options.config.ca_certificate = Some(path.clone());
        assert!(options.check_ca().unwrap_err().to_string().contains("无法读取"));
        std::fs::write(&path, "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n").unwrap();
        options.check_ca().unwrap();
        // 历史任务的校验不依赖文件仍然存在。
        std::fs::remove_file(&path).unwrap();
        options.validate("ftp://localhost/file").unwrap();
    }
}
