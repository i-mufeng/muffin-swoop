use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::segment::SegmentState;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Queued,
    Probing,
    Downloading,
    Paused,
    FileConflict,
    Completed,
    Failed(String),
}

impl TaskStatus {
    /// 兼容已有数据库中保存的 HTTP 错误，只匹配完整状态码。
    pub fn is_expired_link(&self) -> bool {
        matches!(self, Self::Failed(reason)
            if *reason == crate::Error::Http(403).to_string() || *reason == crate::Error::Http(410).to_string())
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Queued | Self::Probing | Self::Downloading)
    }
}

/// 浏览器看到的来源页、远端文件名和字节数。来源页仅用于匹配，不随 HTTP 请求发送。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserDownload {
    pub source_page: Option<String>,
    pub file_name: Option<String>,
    pub size: Option<u64>,
}

/// 用户开始刷新时的任务信息；每次重新运行或修改地址后，旧凭据失效。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkRefreshTarget {
    pub(crate) id: TaskId,
    pub(crate) generation: u64,
    pub url: String,
    pub file_name: String,
    pub size: Option<u64>,
    pub referrer: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SegmentSnapshot {
    pub start: u64,
    pub end: u64,
    pub pos: u64,
    pub state: SegmentState,
}

/// UI 每帧读取的只读快照。
#[derive(Clone, Debug)]
pub struct TaskSnapshot {
    pub id: TaskId,
    pub url: String,
    pub file_name: String,
    pub path: PathBuf,
    /// None 表示大小未知
    pub total: Option<u64>,
    pub downloaded: u64,
    pub speed_bps: f64,
    pub status: TaskStatus,
    /// 服务器是否支持 Range（断点续传/多连接）；探测前为 false
    pub resumable: bool,
    pub segments: Vec<SegmentSnapshot>,
    pub active_connections: usize,
    pub created_at: SystemTime,
    pub completed_at: Option<SystemTime>,
    /// 用户填写的期望 SHA-256；完成时已据此校验
    pub sha256: Option<String>,
}

impl TaskSnapshot {
    pub fn progress(&self) -> Option<f32> {
        self.total.filter(|t| *t > 0).map(|t| (self.downloaded as f64 / t as f64).clamp(0.0, 1.0) as f32)
    }

    /// 预计剩余秒数
    pub fn eta_secs(&self) -> Option<f64> {
        let total = self.total?;
        if self.speed_bps < 1.0 || !self.status.is_active() {
            return None;
        }
        Some(total.saturating_sub(self.downloaded) as f64 / self.speed_bps)
    }
}

/// 任务级可编辑属性；0 表示不额外限制该任务的下载速率。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskProperties {
    pub description: String,
    pub speed_limit: u64,
    /// 期望的 SHA-256；空表示不校验。之后完成的下载才会按新值校验
    pub sha256: Option<String>,
}
