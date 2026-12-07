use super::*;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

#[derive(Default)]
struct Recording {
    added: Mutex<Vec<AddUri>>,
    tasks: Vec<TaskSnapshot>,
    removed: Vec<TaskSnapshot>,
    evicted: u64,
    order: Vec<TaskId>,
    actions: Mutex<Vec<(TaskId, Action)>>,
}

impl Backend for Recording {
    async fn add_uri(&self, request: AddUri) -> Result<TaskId, String> {
        self.added.lock().unwrap().push(request);
        Ok(TaskId(0xab))
    }

    fn snapshots(&self) -> Vec<Download> {
        self.tasks
            .iter()
            .cloned()
            .map(Download::from)
            .chain(self.removed.iter().cloned().map(|task| Download { task, removed: true }))
            .collect()
    }

    fn waiting_order(&self) -> Vec<TaskId> {
        self.order.clone()
    }

    fn evicted_results(&self) -> u64 {
        self.evicted
    }

    fn control(&self, id: TaskId, action: Action) -> Result<(), String> {
        if !self.tasks.iter().any(|task| task.id == id) {
            return Err("Unknown download".into());
        }
        self.actions.lock().unwrap().push((id, action));
        Ok(())
    }
}

fn request(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":"client-3","method":method,"params":params})
}

async fn send(backend: &Recording, secret: &str, body: Value) -> Option<Value> {
    dispatch(backend, secret, &serde_json::to_vec(&body).unwrap()).await
}

async fn call(backend: &Recording, method: &str, params: Value) -> Value {
    send(backend, "", request(method, params)).await.unwrap()
}

#[tokio::test]
async fn envelope_errors_preserve_ids_and_notifications_execute_silently() {
    let backend = Recording::default();
    let parse = dispatch(&backend, "", b"{").await.unwrap();
    assert_eq!(parse["error"]["code"], -32700);
    assert_eq!(parse["id"], Value::Null);
    for malformed in [json!({}), json!([]), json!({"jsonrpc":"2.0","method":"aria2.getVersion","id":false})] {
        assert_eq!(send(&backend, "", malformed).await.unwrap()["error"]["code"], -32600);
    }
    let unknown = call(&backend, "aria2.addTorrent", json!([])).await;
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(unknown["id"], "client-3");
    assert_eq!(call(&backend, "aria2.addUri", json!({"uris":[]})).await["error"]["code"], -32602);

    let notification = json!({"jsonrpc":"2.0","method":"aria2.addUri","params":[["https://example.test/file"]]});
    let batch = send(&backend, "", json!([notification, 3, request("aria2.getVersion", json!([]))])).await.unwrap();
    assert_eq!(batch.as_array().unwrap().len(), 2);
    assert_eq!(batch[0]["error"]["code"], -32600);
    assert!(batch[1]["result"]["version"].is_string());
    assert_eq!(send(&backend, "", json!([notification])).await, None);
    assert_eq!(backend.added.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn token_is_checked_per_call_including_nested_multicall() {
    let backend = Recording::default();
    let uri = json!(["https://example.test/file"]);
    for token in [json!([uri]), json!(["token:incorrect", uri])] {
        let failure = send(&backend, "correct", request("aria2.addUri", token)).await.unwrap();
        assert_eq!(failure["error"]["code"], 1);
    }
    let calls = json!([
        {"methodName":"aria2.addUri","params":["token:correct",uri]},
        {"methodName":"aria2.addUri","params":[uri]},
        {"methodName":"aria2.noSuchMethod","params":["token:correct"]},
        {"methodName":"system.multicall","params":[[]]}
    ]);
    let reply = send(&backend, "correct", request("system.multicall", json!([calls]))).await.unwrap();
    assert_eq!(reply["result"][0], json!(["00000000000000ab"]));
    assert_eq!(reply["result"][1]["code"], 1);
    assert_eq!(reply["result"][2]["code"], -32601);
    assert!(reply["result"][3]["code"].is_number());
    assert_eq!(backend.added.lock().unwrap().len(), 1);
    assert!(call(&backend, "aria2.getVersion", json!(["token:optional"])).await["result"].is_object());
}

#[tokio::test]
async fn add_uri_decodes_options_without_losing_header_values() {
    let backend = Recording::default();
    let uris = json!(["https://example.test/file", "https://mirror.test/file"]);
    let directory = std::env::temp_dir().join("files");
    let options = json!({"dir":directory,"out":"name.pdf","header":["Cookie: a=b:c", "User-Agent: test"],
                         "referer":"https://example.test/"});
    assert_eq!(call(&backend, "aria2.addUri", json!([uris, options])).await["result"], "00000000000000ab");
    let options = json!({"header":"referer: https://override.test/", "referer":"https://unused.test/"});
    call(&backend, "aria2.addUri", json!([uris, options])).await;
    let empty = json!({"out":"", "dir":"", "header":[""]});
    assert_eq!(call(&backend, "aria2.addUri", json!([uris, empty])).await["result"], "00000000000000ab");
    let added = backend.added.lock().unwrap();
    assert_eq!(added[2].dir, None);
    assert_eq!(added[2].out, None);
    assert!(added[2].headers.is_empty());
    assert_eq!(added[0].url, "https://example.test/file");
    assert_eq!(added[0].dir, Some(directory));
    assert_eq!(added[0].out.as_deref(), Some("name.pdf"));
    assert_eq!(
        added[0].headers,
        [
            ("Cookie".into(), "a=b:c".into()),
            ("User-Agent".into(), "test".into()),
            ("Referer".into(), "https://example.test/".into())
        ]
    );
    assert_eq!(added[1].headers, [("referer".into(), "https://override.test/".into())]);
}

#[tokio::test]
async fn malformed_add_requests_do_not_reach_the_backend() {
    let backend = Recording::default();
    let uris = json!(["https://example.test/file"]);
    for params in [
        json!([[]]),
        json!([[1]]),
        json!([uris, []]),
        json!([uris, {"out":42}]),
        json!([uris,{"header":["no colon"]}]),
        json!([uris,{"header":"X: a\r\nBad: b"}]),
        json!([uris,{"out":"../escape"}]),
        json!([uris, {}, 0]),
        json!([uris, {"dir":"relative/path"}]),
    ] {
        assert_eq!(call(&backend, "aria2.addUri", params.clone()).await["error"]["code"], -32602, "{params}");
    }
    assert!(backend.added.lock().unwrap().is_empty());
}

fn task(id: u64, status: TaskStatus) -> TaskSnapshot {
    TaskSnapshot {
        id: TaskId(id),
        status,
        url: "https://example.test/file".into(),
        file_name: "file".into(),
        path: PathBuf::from("/tmp/file"),
        total: Some(42),
        downloaded: 8,
        speed_bps: 5.0,
        resumable: true,
        segments: vec![],
        active_connections: 2,
        created_at: SystemTime::UNIX_EPOCH + Duration::from_secs(id),
        completed_at: None,
        sha256: None,
    }
}

#[tokio::test]
async fn lists_use_aria2_status_groups_pagination_and_field_selection() {
    let mut unnamed = task(2, TaskStatus::Queued);
    unnamed.file_name.clear();
    unnamed.path = std::env::temp_dir().join("downloads");
    let expected_dir = unnamed.path.clone();
    let backend = Recording {
        tasks: vec![
            task(6, TaskStatus::Completed),
            task(5, TaskStatus::Paused),
            task(4, TaskStatus::Failed("lost".into())),
            task(3, TaskStatus::FileConflict),
            unnamed,
            task(1, TaskStatus::Downloading),
        ],
        ..Default::default()
    };
    let active = call(&backend, "aria2.tellActive", json!([["gid", "status"]])).await;
    assert_eq!(active["result"], json!([{"gid":"0000000000000001","status":"active"}]));
    let waiting = call(&backend, "aria2.tellWaiting", json!([-1, 2, ["gid"]])).await;
    assert_eq!(waiting["result"], json!([{"gid":"0000000000000005"},{"gid":"0000000000000003"}]));
    let stopped = call(&backend, "aria2.tellStopped", json!([0, 2, ["status"]])).await;
    assert_eq!(stopped["result"], json!([{"status":"error"},{"status":"complete"}]));
    assert_eq!(call(&backend, "aria2.tellWaiting", json!([i64::MIN, 20])).await["result"], json!([]));
    assert_eq!(call(&backend, "aria2.tellStopped", json!([0, -1])).await["error"]["code"], -32602);
    let status = call(&backend, "aria2.tellStatus", json!(["0000000000000004", []])).await;
    assert_eq!(status["result"]["errorMessage"], "lost");
    assert_eq!(status["result"]["files"][0]["completedLength"], "8");
    let waiting = call(&backend, "aria2.tellStatus", json!(["0000000000000002"])).await;
    assert_eq!(waiting["result"]["dir"], json!(expected_dir));
    assert_eq!(waiting["result"]["files"][0]["path"], "");
    let stats = call(&backend, "aria2.getGlobalStat", json!([])).await;
    assert_eq!(
        stats["result"],
        json!({"numActive":"1","numWaiting":"3","numStopped":"2","numStoppedTotal":"2",
                                       "downloadSpeed":"5","uploadSpeed":"0"})
    );
}

#[tokio::test]
async fn controls_return_canonical_gid_and_report_invalid_or_missing_gids() {
    let backend = Recording { tasks: vec![task(0xab, TaskStatus::Paused)], ..Default::default() };
    for method in ["aria2.unpause", "aria2.pause", "aria2.remove"] {
        assert_eq!(call(&backend, method, json!(["00000000000000AB"])).await["result"], "00000000000000ab");
    }
    assert_eq!(
        *backend.actions.lock().unwrap(),
        [(TaskId(0xab), Action::Unpause), (TaskId(0xab), Action::Pause), (TaskId(0xab), Action::Remove)]
    );
    assert_eq!(call(&backend, "aria2.pause", json!(["invalid"])).await["error"]["code"], -32602);
    assert_eq!(call(&backend, "aria2.tellStatus", json!(["0000000000000009"])).await["error"]["code"], 1);
}

#[tokio::test]
async fn batch_and_multicall_share_one_limit_before_any_task_is_added() {
    let backend = Recording::default();
    let sub = json!({"methodName":"aria2.addUri","params":[["https://example.test/file"]]});
    let many = request("system.multicall", json!([vec![sub.clone(); 128]]));
    let single = request("aria2.addUri", json!([["https://example.test/file"]]));
    let rejected = send(&backend, "", json!([single, many])).await.unwrap();
    assert_eq!(rejected["error"]["code"], -32000);
    let oversized = request("system.multicall", json!([vec![sub; 129]]));
    assert_eq!(send(&backend, "", oversized.clone()).await.unwrap()["id"], "client-3");
    let mut notice = oversized;
    notice.as_object_mut().unwrap().remove("id");
    assert_eq!(send(&backend, "", notice.clone()).await, None);
    assert_eq!(send(&backend, "", json!([notice])).await, None);
    assert!(backend.added.lock().unwrap().is_empty());
    assert_eq!(send(&backend, "", many).await.unwrap()["result"].as_array().unwrap().len(), 128);
    assert_eq!(backend.added.lock().unwrap().len(), 128);
}

#[tokio::test]
async fn removed_downloads_remain_queryable_and_count_in_stopped_totals() {
    let backend = Recording {
        tasks: vec![task(3, TaskStatus::Completed)],
        removed: vec![task(2, TaskStatus::Downloading)],
        evicted: 17,
        ..Default::default()
    };
    let removed = call(&backend, "aria2.tellStatus", json!(["0000000000000002"])).await;
    assert_eq!(removed["result"]["status"], "removed");
    assert_eq!(removed["result"]["downloadSpeed"], "0");
    assert_eq!(removed["result"]["connections"], "0");
    let stopped = call(&backend, "aria2.tellStopped", json!([0, 10, ["status"]])).await;
    assert_eq!(stopped["result"], json!([{"status":"removed"},{"status":"complete"}]));
    let stat = call(&backend, "aria2.getGlobalStat", json!([])).await;
    assert_eq!(stat["result"]["numStopped"], "2");
    assert_eq!(stat["result"]["numStoppedTotal"], "19");
    assert_eq!(stat["result"]["numActive"], "0");
}

#[tokio::test]
async fn waiting_pages_follow_reordered_queues_then_unqueued_paused_tasks() {
    let backend = Recording {
        tasks: vec![task(3, TaskStatus::Queued), task(2, TaskStatus::Queued), task(1, TaskStatus::Paused)],
        order: vec![TaskId(3), TaskId(2)],
        ..Default::default()
    };
    let waiting = call(&backend, "aria2.tellWaiting", json!([0, 3, ["gid"]])).await;
    assert_eq!(
        waiting["result"],
        json!([{"gid":"0000000000000003"},{"gid":"0000000000000002"},{"gid":"0000000000000001"}])
    );
}
