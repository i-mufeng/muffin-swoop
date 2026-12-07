//! 引擎事件转发与补齐。
//!
//! 引擎用容量有限的广播通道发事件，窗口隐藏到托盘时 `logic` 每秒才跑一次；批量小文件同时完成时，
//! 界面直接 `try_recv` 会遇到 Lagged，被挤掉的完成/失败事件就再也处理不到（完成动作、自动安装、通知全丢）。
//! 这里在运行时上起一个常驻任务随到随转：只留界面关心的事件，放进无界通道并唤醒界面。
//! 转发任务自己也落后时发 [`Incoming::Resync`]，界面再用 [`Ledger`] 对照快照补发漏掉的事件。

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::SystemTime;

use swoop_core::{Event, TaskId, TaskSnapshot, TaskStatus};
use tokio::runtime::Handle;
use tokio::sync::broadcast::{self, error::RecvError};

pub enum Incoming {
    Event(Event),
    /// 转发任务漏收了事件，需要按快照补齐
    Resync,
}

pub struct EngineEvents {
    rx: mpsc::Receiver<Incoming>,
}

impl EngineEvents {
    pub fn spawn(handle: &Handle, mut events: broadcast::Receiver<Event>, wake: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        handle.spawn(async move {
            loop {
                let item = match events.recv().await {
                    // 进度事件很密，界面每帧读快照即可，不转发
                    Ok(Event::Changed(_)) => continue,
                    Ok(event) => Incoming::Event(event),
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "引擎事件积压，按快照补齐");
                        Incoming::Resync
                    }
                    Err(RecvError::Closed) => break,
                };
                if tx.send(item).is_err() {
                    break;
                }
                wake();
            }
        });
        Self { rx }
    }

    pub fn drain(&self) -> Vec<Incoming> {
        self.rx.try_iter().collect()
    }
}

fn terminal(status: &TaskStatus) -> bool {
    matches!(status, TaskStatus::Completed | TaskStatus::Failed(_))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    /// 在快照里见过它未结束，还没处理过它的结束事件；记下当时的完成时间
    Waiting(Option<SystemTime>),
    /// 结束事件已处理或已补发
    Settled,
}

/// 记录每个任务是否还欠一个完成/失败事件，事件漏掉时据此按快照补发，且只补一次。
///
/// 引擎只在内容有变化时刷新完成时间并发 `Completed`；同步检查发现远端未变时只置完成、发 `Changed`
/// （转发时丢弃）。所以完成时间没比等待时新的完成本来就没有事件，不能补发。
#[derive(Default)]
pub struct Ledger {
    /// 不在表里的是还没在快照里见过的新任务
    armed: HashMap<TaskId, Arm>,
    /// 本轮和上一轮按快照补发过的任务：补发之后才到的真实事件不再重复处理
    synthesized: HashSet<TaskId>,
    previous: HashSet<TaskId>,
}

impl Ledger {
    /// 启动时已结束的历史任务不算漏掉的事件
    pub fn new(tasks: &[TaskSnapshot]) -> Self {
        let armed = tasks.iter().map(|t| (t.id, if terminal(&t.status) { Arm::Settled } else { waiting(t) })).collect();
        Self { armed, ..Default::default() }
    }

    /// 每轮处理事件之前调用：快照里还没结束的任务都在等结束事件
    pub fn observe(&mut self, tasks: &[TaskSnapshot]) {
        self.previous = std::mem::take(&mut self.synthesized);
        for task in tasks.iter().filter(|t| !terminal(&t.status)) {
            self.armed.insert(task.id, waiting(task));
            self.previous.remove(&task.id);
        }
    }

    /// 收到真实事件；返回 false 表示它已经按快照补发过，应当忽略
    pub fn accept(&mut self, event: &Event) -> bool {
        match event {
            Event::Completed(id) | Event::Failed(id, _) => {
                let duplicate = self.previous.remove(id) | self.synthesized.remove(id);
                self.armed.insert(*id, Arm::Settled);
                !duplicate
            }
            Event::Removed(id) => {
                self.armed.remove(id);
                true
            }
            Event::Changed(_) | Event::FileConflict(_) => true,
        }
    }

    /// 事件漏掉之后对照最新快照：已结束但还欠着结束事件的任务补发一次，快照里已经没有的任务补发删除
    pub fn missed(&mut self, now: &[TaskSnapshot]) -> Vec<Event> {
        let present: HashSet<TaskId> = now.iter().map(|t| t.id).collect();
        let mut vanished: Vec<TaskId> = self.armed.keys().filter(|id| !present.contains(id)).copied().collect();
        vanished.sort_by_key(|id| id.0);
        let mut events = Vec::new();
        for id in vanished {
            self.armed.remove(&id);
            events.push(Event::Removed(id));
        }
        for task in now {
            let since = match self.armed.get(&task.id) {
                _ if !terminal(&task.status) => continue,
                Some(Arm::Settled) => continue,
                Some(Arm::Waiting(since)) => *since,
                None => None,
            };
            self.armed.insert(task.id, Arm::Settled);
            let event = match &task.status {
                TaskStatus::Failed(reason) => Event::Failed(task.id, reason.clone()),
                // 内容没变的完成：引擎没发完成事件，也就没有漏掉什么
                _ if task.completed_at <= since => continue,
                _ => Event::Completed(task.id),
            };
            self.synthesized.insert(task.id);
            events.push(event);
        }
        events
    }
}

fn waiting(task: &TaskSnapshot) -> Arm {
    Arm::Waiting(task.completed_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 完成的任务带上完成时间（引擎在内容有变化的完成时写入）
    fn task(id: u64, status: TaskStatus) -> TaskSnapshot {
        let completed_at = (status == TaskStatus::Completed).then(|| at(100 + id));
        task_at(id, status, completed_at)
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    fn task_at(id: u64, status: TaskStatus, completed_at: Option<SystemTime>) -> TaskSnapshot {
        TaskSnapshot {
            id: TaskId(id),
            url: format!("https://example.test/{id}"),
            file_name: format!("{id}.bin"),
            path: format!("{id}.bin").into(),
            total: Some(1),
            downloaded: 0,
            speed_bps: 0.0,
            status,
            resumable: true,
            segments: vec![],
            active_connections: 0,
            created_at: std::time::SystemTime::UNIX_EPOCH,
            completed_at,
            sha256: None,
        }
    }

    fn ids(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                Event::Completed(id) => format!("done {}", id.0),
                Event::Failed(id, reason) => format!("fail {} {reason}", id.0),
                Event::Removed(id) => format!("removed {}", id.0),
                Event::Changed(id) | Event::FileConflict(id) => format!("other {}", id.0),
            })
            .collect()
    }

    #[test]
    fn history_at_startup_is_never_replayed() {
        let tasks = [task(1, TaskStatus::Completed), task(2, TaskStatus::Failed("old".into()))];
        let mut ledger = Ledger::new(&tasks);
        ledger.observe(&tasks);
        assert!(ledger.missed(&tasks).is_empty());
    }

    #[test]
    fn lost_terminal_events_are_replayed_once_from_the_snapshot() {
        let mut ledger = Ledger::new(&[task(1, TaskStatus::Downloading), task(2, TaskStatus::Downloading)]);
        // 一帧之间：1 完成、2 失败、3 新加入并已完成，事件全被挤掉；帧首快照已经是结束状态
        let now =
            [task(1, TaskStatus::Completed), task(2, TaskStatus::Failed("403".into())), task(3, TaskStatus::Completed)];
        ledger.observe(&now);
        assert_eq!(ids(&ledger.missed(&now)), ["done 1", "fail 2 403", "done 3"]);
        assert!(ledger.missed(&now).is_empty(), "同一结果只补一次");
        // 补发之后才到的真实事件被忽略
        ledger.observe(&now);
        assert!(!ledger.accept(&Event::Completed(TaskId(3))));
    }

    #[test]
    fn delivered_events_are_not_replayed_and_restarts_arm_again() {
        let mut ledger = Ledger::new(&[task(1, TaskStatus::Downloading)]);
        ledger.observe(&[task(1, TaskStatus::Downloading)]);
        assert!(ledger.accept(&Event::Completed(TaskId(1))));
        // 新加入的任务事件按时到达，之后再积压也不补
        assert!(ledger.accept(&Event::Completed(TaskId(2))));
        let now = [task(1, TaskStatus::Completed), task(2, TaskStatus::Completed)];
        ledger.observe(&now);
        assert!(ledger.missed(&now).is_empty());
        // 重新下载：快照里见到它再次运行，之后的结束事件丢了就要补
        ledger.observe(&[task(1, TaskStatus::Downloading), task(2, TaskStatus::Completed)]);
        assert_eq!(ids(&ledger.missed(&[task(1, TaskStatus::Completed), task(2, TaskStatus::Completed)])), ["done 1"]);
        // 真实的后续结果照常处理
        ledger.observe(&[task(1, TaskStatus::Downloading)]);
        ledger.observe(&[task(1, TaskStatus::Downloading)]);
        assert!(ledger.accept(&Event::Failed(TaskId(1), "x".into())));
    }

    #[test]
    fn unchanged_sync_completions_are_not_replayed() {
        // 已完成的任务重新检查：远端未变时引擎不刷新完成时间，只发 Changed（转发时丢弃）
        let checking = task_at(1, TaskStatus::Downloading, Some(at(5)));
        let unchanged = task_at(1, TaskStatus::Completed, Some(at(5)));
        let mut ledger = Ledger::new(std::slice::from_ref(&unchanged));
        ledger.observe(std::slice::from_ref(&checking));
        ledger.observe(std::slice::from_ref(&unchanged));
        assert!(ledger.missed(std::slice::from_ref(&unchanged)).is_empty(), "没有完成事件，也就没有可补的");
        // 内容有变化的完成刷新了完成时间，它的事件被挤掉了照样要补
        ledger.observe(std::slice::from_ref(&checking));
        assert_eq!(ids(&ledger.missed(&[task_at(1, TaskStatus::Completed, Some(at(9)))])), ["done 1"]);
    }

    #[test]
    fn vanished_tasks_are_reported_as_removed() {
        let mut ledger = Ledger::new(&[task(1, TaskStatus::Paused), task(2, TaskStatus::Completed)]);
        ledger.observe(&[]);
        assert_eq!(ids(&ledger.missed(&[])), ["removed 1", "removed 2"]);
        assert!(ledger.accept(&Event::Removed(TaskId(1))));
    }

    #[test]
    fn forwarder_drops_progress_and_reports_lag() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (tx, rx) = broadcast::channel(2);
        // 先塞满，让转发任务第一次 recv 就遇到 Lagged
        for id in 0..4 {
            tx.send(Event::Changed(TaskId(id))).unwrap();
        }
        let events = EngineEvents::spawn(runtime.handle(), rx, || {});
        runtime.block_on(async {
            tx.send(Event::Completed(TaskId(9))).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });
        let items = events.drain();
        assert!(matches!(items.first(), Some(Incoming::Resync)));
        assert!(matches!(items.last(), Some(Incoming::Event(Event::Completed(TaskId(9))))));
        assert_eq!(items.len(), 2, "Changed 不转发");
    }
}
