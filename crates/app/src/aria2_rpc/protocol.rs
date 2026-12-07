//! aria2 JSON-RPC 的请求分派、鉴权与任务快照映射。
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;

use hyper::header::{HeaderName, HeaderValue};
use serde_json::{Value, json};
use swoop_core::{TaskId, TaskSnapshot, TaskStatus};

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;

pub(crate) struct AddUri {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub out: Option<String>,
    pub dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Pause,
    Unpause,
    Remove,
}

pub(crate) struct Download {
    pub task: TaskSnapshot,
    pub removed: bool,
}

impl From<TaskSnapshot> for Download {
    fn from(task: TaskSnapshot) -> Self {
        Self { task, removed: false }
    }
}

pub(crate) trait Backend: Send + Sync {
    fn add_uri(&self, request: AddUri) -> impl Future<Output = Result<TaskId, String>> + Send;
    fn snapshots(&self) -> Vec<Download>;
    fn snapshot(&self, id: TaskId) -> Option<Download> {
        self.snapshots().into_iter().find(|download| download.task.id == id)
    }
    fn waiting_order(&self) -> Vec<TaskId> {
        Vec::new()
    }
    fn evicted_results(&self) -> u64 {
        0
    }
    fn control(&self, id: TaskId, action: Action) -> Result<(), String>;
}

struct Fault {
    code: i32,
    message: String,
}

impl Fault {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    fn params() -> Self {
        Self::new(-32602, "Invalid params")
    }

    fn task(message: impl Into<String>) -> Self {
        Self::new(1, message)
    }

    fn value(&self) -> Value {
        json!({"code":self.code, "message":self.message})
    }

    fn response(&self, id: &Value) -> Value {
        json!({"jsonrpc":"2.0", "id":id, "error":self.value()})
    }
}

const MAX_CALLS: usize = 128;

fn call_count(request: &Value) -> usize {
    if request["method"] == "system.multicall"
        && let Some([Value::Array(calls)]) = request["params"].as_array().map(Vec::as_slice)
    {
        return calls.len().max(1);
    }
    1
}

fn batch_limit_error() -> Fault {
    Fault::new(-32000, format!("Request exceeds the limit of {MAX_CALLS} calls"))
}

pub(super) async fn dispatch(backend: &impl Backend, secret: &str, body: &[u8]) -> Option<Value> {
    let message = match serde_json::from_slice::<Value>(body) {
        Ok(value) => value,
        Err(_) => return Some(Fault::new(-32700, "Parse error").response(&Value::Null)),
    };
    if let Value::Array(batch) = &message
        && !batch.is_empty()
    {
        if batch.len() > MAX_CALLS || batch.iter().map(call_count).sum::<usize>() > MAX_CALLS {
            let silent = batch.iter().all(|r| r.get("id").is_none() && request_method(r).is_ok());
            return (!silent).then(|| batch_limit_error().response(&Value::Null));
        }
        let mut replies = Vec::new();
        for request in batch {
            if let Some(response) = respond(backend, secret, request).await {
                replies.push(response);
            }
        }
        return (!replies.is_empty()).then_some(Value::Array(replies));
    }
    respond(backend, secret, &message).await
}

fn request_method(request: &Value) -> Result<&str, Fault> {
    let invalid = || Fault::new(-32600, "Invalid Request");
    if request["jsonrpc"] != "2.0"
        || request.get("id").is_some_and(|v| !matches!(v, Value::String(_) | Value::Number(_) | Value::Null))
        || request.get("params").is_some_and(|v| !v.is_array() && !v.is_object())
    {
        return Err(invalid());
    }
    request["method"].as_str().ok_or_else(invalid)
}

async fn respond(backend: &impl Backend, secret: &str, request: &Value) -> Option<Value> {
    let method = match request_method(request) {
        Ok(method) => method,
        Err(fault) => return Some(fault.response(&Value::Null)),
    };
    let id = request.get("id");
    let result = match positional(request.get("params")) {
        Ok(params) if method == "system.multicall" => multicall(backend, secret, params).await,
        Ok(params) => execute(backend, secret, method, params).await,
        Err(fault) => Err(fault),
    };
    id.map(|id| match result {
        Ok(value) => json!({"jsonrpc":"2.0", "id":id, "result":value}),
        Err(fault) => fault.response(id),
    })
}

fn positional(params: Option<&Value>) -> Result<&[Value], Fault> {
    match params {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        _ => Err(Fault::params()),
    }
}

async fn multicall(backend: &impl Backend, secret: &str, params: &[Value]) -> Result<Value, Fault> {
    let [Value::Array(calls)] = params else { return Err(Fault::params()) };
    if calls.len() > MAX_CALLS {
        return Err(batch_limit_error());
    }
    let mut replies = Vec::with_capacity(calls.len());
    for call in calls {
        let result = match (call["methodName"].as_str(), positional(call.get("params"))) {
            (Some("system.multicall"), _) => Err(Fault::params()),
            (Some(method), Ok(params)) => execute(backend, secret, method, params).await,
            _ => Err(Fault::params()),
        };
        replies.push(match result {
            Ok(value) => json!([value]),
            Err(fault) => fault.value(),
        });
    }
    Ok(Value::Array(replies))
}

fn authorized<'a>(secret: &str, params: &'a [Value]) -> Result<&'a [Value], Fault> {
    let token = params.first().and_then(Value::as_str).and_then(|s| s.strip_prefix("token:"));
    if !secret.is_empty() {
        let token = token.ok_or_else(|| Fault::task("Unauthorized"))?;
        if token.len() != secret.len() || token.bytes().zip(secret.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) != 0 {
            return Err(Fault::task("Unauthorized"));
        }
    }
    Ok(if token.is_some() { &params[1..] } else { params })
}

async fn execute(backend: &impl Backend, secret: &str, method: &str, params: &[Value]) -> Result<Value, Fault> {
    let params = authorized(secret, params)?;
    match method {
        "aria2.getVersion" | "aria2.getGlobalStat" if !params.is_empty() => Err(Fault::params()),
        "aria2.getVersion" => Ok(json!({"version": env!("CARGO_PKG_VERSION"), "enabledFeatures":["HTTPS"]})),
        "aria2.getGlobalStat" => Ok(global_stat(&backend.snapshots(), backend.evicted_results())),
        "aria2.addUri" => {
            let id = backend.add_uri(add_request(params)?).await.map_err(Fault::task)?;
            Ok(json!(gid(id)))
        }
        "aria2.tellStatus" => {
            let [id, rest @ ..] = params else { return Err(Fault::params()) };
            let keys = field_names(rest)?;
            let task = backend.snapshot(task_id(backend, id)?).ok_or_else(|| Fault::task("Unknown GID"))?;
            Ok(status(&task, keys))
        }
        "aria2.tellActive" => Ok(list(backend, Group::Active, 0, usize::MAX, field_names(params)?)),
        "aria2.tellWaiting" | "aria2.tellStopped" => {
            let [offset, num, rest @ ..] = params else { return Err(Fault::params()) };
            let offset = offset.as_i64().ok_or_else(Fault::params)?;
            let num = num.as_u64().ok_or_else(Fault::params)?;
            let group = if method == "aria2.tellWaiting" { Group::Waiting } else { Group::Stopped };
            Ok(list(backend, group, offset, usize::try_from(num).unwrap_or(usize::MAX), field_names(rest)?))
        }
        "aria2.pause" | "aria2.unpause" | "aria2.remove" => {
            let [id] = params else { return Err(Fault::params()) };
            let id = task_id(backend, id)?;
            let action = match method {
                "aria2.pause" => Action::Pause,
                "aria2.unpause" => Action::Unpause,
                _ => Action::Remove,
            };
            backend.control(id, action).map_err(Fault::task)?;
            Ok(json!(gid(id)))
        }
        _ => Err(Fault::new(-32601, "Method not found")),
    }
}

fn gid(id: TaskId) -> String {
    format!("{:016x}", id.0)
}

fn task_id(backend: &impl Backend, value: &Value) -> Result<TaskId, Fault> {
    let text = value.as_str().ok_or_else(Fault::params)?;
    if text.is_empty() || text.len() > 16 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Fault::params());
    }
    if text.len() == 16 {
        return u64::from_str_radix(text, 16).map(TaskId).map_err(|_| Fault::params());
    }
    let prefix = text.to_ascii_lowercase();
    let mut ids = backend.snapshots().into_iter().map(|d| d.task.id).filter(|id| gid(*id).starts_with(&prefix));
    let id = ids.next().ok_or_else(|| Fault::task("Unknown GID"))?;
    if ids.next().is_some() {
        return Err(Fault::task("Ambiguous GID"));
    }
    Ok(id)
}

fn add_request(params: &[Value]) -> Result<AddUri, Fault> {
    let (uris, options) = match params {
        [uris] => (uris, None),
        [uris, Value::Object(options)] => (uris, Some(options)),
        _ => return Err(Fault::params()),
    };
    let uris = uris.as_array().ok_or_else(Fault::params)?;
    if !uris.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
        return Err(Fault::params());
    }
    let url = uris.first().and_then(Value::as_str).ok_or_else(Fault::params)?.to_owned();
    let string = |key| -> Result<Option<&str>, Fault> {
        options.and_then(|opts| opts.get(key)).map(|v| v.as_str().ok_or_else(Fault::params)).transpose()
    };
    let out = string("out")?.filter(|s| !s.is_empty());
    if out.is_some_and(|s| {
        s.contains(['/', '\\', '\0']) || s.trim_matches(|c: char| c == '.' || c.is_whitespace()).is_empty()
    }) {
        return Err(Fault::new(-32602, "out must be a single file name"));
    }
    let dir = string("dir")?.filter(|s| !s.is_empty());
    if dir.is_some_and(|s| s.contains('\0') || !std::path::Path::new(s).is_absolute()) {
        return Err(Fault::new(-32602, "dir must be an absolute path"));
    }
    let dir = dir.map(PathBuf::from);
    let mut headers = Vec::new();
    if let Some(value) = options.and_then(|opts| opts.get("header")) {
        let values = match value {
            Value::String(_) => std::slice::from_ref(value),
            Value::Array(values) => values.as_slice(),
            _ => return Err(Fault::params()),
        };
        for value in values {
            let line = value.as_str().ok_or_else(Fault::params)?;
            if line.is_empty() {
                continue;
            }
            let (name, value) = line.split_once(':').ok_or_else(Fault::params)?;
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| Fault::params())?;
            let value = value.trim_matches([' ', '\t']);
            HeaderValue::from_str(value).map_err(|_| Fault::params())?;
            headers.push((name.to_owned(), value.to_owned()));
        }
    }
    if let Some(referer) = string("referer")?.filter(|s| !s.is_empty())
        && !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("referer"))
    {
        HeaderValue::from_str(referer).map_err(|_| Fault::params())?;
        headers.push(("Referer".into(), referer.into()));
    }
    Ok(AddUri { url, headers, out: out.map(str::to_owned), dir })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Active,
    Waiting,
    Stopped,
}

fn state(download: &Download) -> (Group, &'static str) {
    if download.removed {
        return (Group::Stopped, "removed");
    }
    match download.task.status {
        TaskStatus::Probing | TaskStatus::Downloading => (Group::Active, "active"),
        TaskStatus::Queued => (Group::Waiting, "waiting"),
        TaskStatus::Paused | TaskStatus::FileConflict => (Group::Waiting, "paused"),
        TaskStatus::Failed(_) => (Group::Stopped, "error"),
        TaskStatus::Completed => (Group::Stopped, "complete"),
    }
}

fn field_names(params: &[Value]) -> Result<&[Value], Fault> {
    match params {
        [] => Ok(&[]),
        [Value::Array(keys)] if keys.iter().all(Value::is_string) => Ok(keys),
        _ => Err(Fault::params()),
    }
}

fn status(download: &Download, keys: &[Value]) -> Value {
    let task = &download.task;
    let (group, status) = state(download);
    let active = group == Group::Active;
    let uri_status = if group == Group::Waiting { "waiting" } else { "used" };
    let length = task.total.unwrap_or_default().to_string();
    let completed = task.downloaded.to_string();
    let (directory, path) = if task.file_name.is_empty() {
        (Some(task.path.as_path()), None)
    } else {
        (task.path.parent(), Some(task.path.as_path()))
    };
    let mut value = json!({
        "gid": gid(task.id),
        "status": status,
        "totalLength": length,
        "completedLength": completed,
        "downloadSpeed": (if active { task.speed_bps as u64 } else { 0 }).to_string(),
        "uploadLength": "0",
        "uploadSpeed": "0",
        "connections": (if active { task.active_connections } else { 0 }).to_string(),
        "dir": directory.map(|dir| dir.to_string_lossy()).unwrap_or_default(),
        "files": [{
            "index": "1",
            "path": path.map(|path| path.to_string_lossy()).unwrap_or_default(),
            "length": length,
            "completedLength": completed,
            "selected": "true",
            "uris": [{"uri": task.url, "status": uri_status}],
        }]
    });
    match (download.removed, &task.status) {
        (true, _) => value["errorCode"] = json!("31"),
        (false, TaskStatus::Failed(message)) => {
            value["errorCode"] = json!("1");
            value["errorMessage"] = json!(message);
        }
        (false, TaskStatus::Completed) => value["errorCode"] = json!("0"),
        _ => {}
    }
    if !keys.is_empty() {
        value.as_object_mut().unwrap().retain(|k, _| keys.iter().any(|v| v.as_str() == Some(k)));
    }
    value
}

fn list(backend: &impl Backend, group: Group, offset: i64, count: usize, keys: &[Value]) -> Value {
    let mut tasks = backend.snapshots();
    tasks.retain(|download| state(download).0 == group);
    if group == Group::Waiting {
        let order: HashMap<_, _> = backend.waiting_order().into_iter().enumerate().map(|(i, id)| (id, i)).collect();
        tasks.sort_by_key(|d| (order.get(&d.task.id).copied().unwrap_or(usize::MAX), d.task.created_at, d.task.id));
    } else {
        tasks.sort_by_key(|download| {
            let task = &download.task;
            let time =
                if group == Group::Stopped { task.completed_at.unwrap_or(task.created_at) } else { task.created_at };
            (time, task.id)
        });
    }
    let skip = if offset < 0 {
        tasks.reverse();
        offset.unsigned_abs() - 1
    } else {
        offset as u64
    };
    let skip = usize::try_from(skip).unwrap_or(usize::MAX);
    Value::Array(tasks.iter().skip(skip).take(count).map(|task| status(task, keys)).collect())
}

fn global_stat(downloads: &[Download], evicted: u64) -> Value {
    let (mut active, mut waiting, mut stopped, mut speed) = (0u64, 0u64, 0u64, 0.0);
    for download in downloads {
        match state(download).0 {
            Group::Active => {
                active += 1;
                speed += download.task.speed_bps;
            }
            Group::Waiting => waiting += 1,
            Group::Stopped => stopped += 1,
        }
    }
    json!({"downloadSpeed":(speed as u64).to_string(), "uploadSpeed":"0", "numActive":active.to_string(),
           "numWaiting":waiting.to_string(), "numStopped":stopped.to_string(), "numStoppedTotal":stopped.saturating_add(evicted).to_string()})
}
