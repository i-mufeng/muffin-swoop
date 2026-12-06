//! 扩展包信息加载与跨平台共享的安装逻辑（Firefox policies.json 合并是纯函数，可测试）。

use std::path::{Path, PathBuf};

use crate::{BridgeError, ExtensionInfoFile};

/// 随安装包携带的 Swoop 扩展。
#[derive(Debug, Clone)]
pub struct ExtensionInfo {
    pub chromium_id: String,
    pub version: String,
    pub crx: PathBuf,
    pub xpi: Option<PathBuf>,
}

/// 扩展在某浏览器里的登记状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionStatus {
    /// 已静默登记（注册表 / policies.json）。
    Installed,
    NotInstalled,
    /// 引导类策略无法自动判断。
    Unknown,
}

pub const INFO_FILE: &str = "swoop-extension-info.json";
pub const CRX_FILE: &str = "swoop-extension.crx";
pub const XPI_FILE: &str = "swoop-extension.xpi";

pub(crate) fn load_extension(dir: &Path) -> Result<ExtensionInfo, BridgeError> {
    let info_path = dir.join(INFO_FILE);
    let file: ExtensionInfoFile = serde_json::from_str(
        &std::fs::read_to_string(&info_path)
            .map_err(|_| BridgeError::MissingExtension(format!("{} 不存在（目录 {}）", INFO_FILE, dir.display())))?,
    )?;
    let crx = dir.join(CRX_FILE);
    if !crx.is_file() {
        return Err(BridgeError::MissingExtension(format!("{} 不存在（目录 {}）", CRX_FILE, dir.display())));
    }
    let xpi = dir.join(XPI_FILE);
    Ok(ExtensionInfo { chromium_id: file.chromium_id, version: file.version, crx, xpi: xpi.is_file().then_some(xpi) })
}

/// XPI 是否带 Mozilla 签名（AMO 签名后会加入 `META-INF/mozilla.rsa` 或 `META-INF/cose.sig`）。
/// 只看签名文件是否存在，不做密码学校验：用来识别打包脚本产出的未签名 zip，
/// 正式版 Firefox 一律拒绝安装这类附加组件。
pub fn xpi_is_signed(xpi: &Path) -> Result<bool, BridgeError> {
    let file = std::fs::File::open(xpi)?;
    let archive = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|e| BridgeError::Other(format!("{} 不是有效的 XPI：{e}", xpi.display())))?;
    let signed = archive.file_names().any(|name| {
        name.eq_ignore_ascii_case("META-INF/mozilla.rsa") || name.eq_ignore_ascii_case("META-INF/cose.sig")
    });
    Ok(signed)
}

// ---- Firefox distribution/policies.json 合并（纯函数） ----

/// 解析 policies.json 的原始字节：容忍 UTF-8 BOM（PowerShell 5 默认写法，Firefox 也接受）；
/// 无法解析时报错而不是当作空文件，否则写回会抹掉已有的企业策略。
#[cfg(any(windows, test))]
pub(crate) fn parse_firefox_policies(bytes: &[u8]) -> Result<serde_json::Value, String> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    serde_json::from_slice(bytes).map_err(|e| e.to_string())
}

/// 把 xpi 路径合并进已有的 policies.json 内容（None 表示文件不存在）。
/// 已有内容的结构不是 Firefox 约定的形状时报错，不改动文件。
#[cfg(any(windows, test))]
pub(crate) fn merge_firefox_policy(
    existing: Option<serde_json::Value>,
    xpi: &str,
) -> Result<serde_json::Value, String> {
    let mut root = existing.unwrap_or_else(|| serde_json::json!({}));
    let object = root.as_object_mut().ok_or("policies.json 顶层不是对象")?;
    let policies =
        object.entry("policies").or_insert_with(|| serde_json::json!({})).as_object_mut().ok_or("policies 不是对象")?;
    let extensions = policies
        .entry("Extensions")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or("policies.Extensions 不是对象")?;
    let list = extensions
        .entry("Install")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or("policies.Extensions.Install 不是数组")?;
    if !list.iter().any(|v| v.as_str() == Some(xpi)) {
        list.push(serde_json::Value::String(xpi.to_string()));
    }
    Ok(root)
}

/// 从 policies 内容里移除指定 xpi 路径；返回清理后的内容和是否真的改动过。
/// 结构与约定不符时视为其中没有 Swoop 的条目，原样返回。
#[cfg(any(windows, test))]
pub(crate) fn remove_firefox_policy(mut root: serde_json::Value, xpi: &str) -> (serde_json::Value, bool) {
    let Some(policies) = root.get_mut("policies").and_then(|v| v.as_object_mut()) else {
        return (root, false);
    };
    let Some(extensions) = policies.get_mut("Extensions").and_then(|v| v.as_object_mut()) else {
        return (root, false);
    };
    let Some(list) = extensions.get_mut("Install").and_then(|v| v.as_array_mut()) else {
        return (root, false);
    };
    let before = list.len();
    list.retain(|v| v.as_str() != Some(xpi));
    if list.len() == before {
        return (root, false);
    }
    if list.is_empty() {
        extensions.remove("Install");
    }
    if extensions.is_empty() {
        policies.remove("Extensions");
    }
    (root, true)
}

/// 读取当前 Install 列表（仅当结构完整时）。
#[cfg(any(windows, test))]
pub(crate) fn firefox_install_list(root: &serde_json::Value) -> Option<Vec<String>> {
    let list = root.get("policies")?.get("Extensions")?.get("Install")?.as_array()?;
    Some(list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
}
