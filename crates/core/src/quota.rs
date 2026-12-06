//! 全任务共享的滚动时间窗口额度。探测不计费，重启不清账。
//! 设有额度时，定位写入前磁盘账本必须已经记下预留（成批记录，见 [`LEASE_BLOCK`]）；
//! 不设额度时用量只在内存里累计并定期落盘，下载路径上没有 SQLite 写入。
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{Error, QueueClock, Result, Store};

const SETTING_KEY: &str = "core.traffic_quota";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaPolicy {
    /// 0 表示关闭额度限制；关闭后仍保留本窗口已经发生的计费。
    pub max_bytes: u64,
    pub window_secs: u64,
}
impl Default for QuotaPolicy {
    fn default() -> Self {
        Self {
            max_bytes: 0,
            window_secs: 86400,
        }
    }
}
impl QuotaPolicy {
    pub fn validate(&self) -> Result<()> {
        if !(1..=31_536_000).contains(&self.window_secs) {
            return Err(Error::InvalidQuota(
                "额度窗口需要介于 1 秒和 365 天之间".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct QuotaSnapshot {
    pub policy: QuotaPolicy,
    pub window_started_at: i64,
    pub resets_at: i64,
    pub used_bytes: u64,
    pub remaining_bytes: Option<u64>,
    pub waiting: bool,
    pub error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Ledger {
    policy: QuotaPolicy,
    window_started_at: i64,
    /// 磁盘账本包含尚未提交的预留，崩溃后保守计入已用量。
    used_bytes: u64,
}
struct State {
    ledger: Ledger,
    reserved: u64,
    /// 正在落盘、尚未结算的字节：写入在锁外进行，调低额度时仍要把它们算在内。
    writing: u64,
    /// 磁盘账本上的已用量。设有额度时始终不小于 `used_bytes + reserved`，
    /// 多出的部分是提前记下的一批预留，免得每个网络块都写一次 SQLite。
    durable_charged: u64,
    /// 不设额度时用量只需定期落盘。
    flushed_at: Instant,
    error: Option<String>,
}

/// 设有额度时每次向磁盘账本多预留的字节数；崩溃后最多多算这么多，绝不少算。
const LEASE_BLOCK: u64 = 4 * 1024 * 1024;
/// 不设额度时用量落盘的最小间隔。
const UNLIMITED_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) struct Quota {
    state: Mutex<State>,
    cached_snapshot: Mutex<QuotaSnapshot>,
    changed: Notify,
    store: Option<Arc<Store>>,
    clock: Arc<dyn QueueClock>,
}

impl Quota {
    pub fn new(store: Option<Arc<Store>>, clock: Arc<dyn QueueClock>) -> Arc<Self> {
        let now = unix_secs(clock.as_ref());
        let loaded = (|| -> Result<Option<Ledger>> {
            let Some(store) = &store else { return Ok(None) };
            let Some(value) = store.get_setting(SETTING_KEY)? else {
                return Ok(None);
            };
            let ledger: Ledger = serde_json::from_str(&value)?;
            ledger.policy.validate()?;
            if ledger.window_started_at < 0 {
                return Err(Error::InvalidQuota("额度窗口起点无效".into()));
            }
            Ok(Some(ledger))
        })();
        let (ledger, error) = match loaded {
            Ok(Some(ledger)) => (ledger, None),
            Ok(None) => (
                Ledger {
                    policy: QuotaPolicy::default(),
                    window_started_at: now,
                    used_bytes: 0,
                },
                None,
            ),
            Err(error) => (
                Ledger {
                    policy: QuotaPolicy::default(),
                    window_started_at: now,
                    used_bytes: 0,
                },
                Some(format!("读取额度账本失败: {error}")),
            ),
        };
        let state = State {
            durable_charged: ledger.used_bytes,
            ledger,
            reserved: 0,
            writing: 0,
            flushed_at: Instant::now(),
            error,
        };
        let cached_snapshot = Self::snapshot_of(&state, now);
        Arc::new(Self {
            state: Mutex::new(state),
            cached_snapshot: Mutex::new(cached_snapshot),
            changed: Notify::new(),
            store,
            clock,
        })
    }

    /// 把账本连同 `reserved` 字节的预留写入磁盘，返回磁盘上记下的已用量。
    fn persist(&self, ledger: &Ledger, reserved: u64) -> Result<u64> {
        let charged = ledger
            .used_bytes
            .checked_add(reserved)
            .ok_or_else(|| Error::InvalidQuota("额度计数超出范围".into()))?;
        if let Some(store) = &self.store {
            let mut durable = ledger.clone();
            durable.used_bytes = charged;
            store.set_setting(SETTING_KEY, &serde_json::to_string(&durable)?)?;
        }
        Ok(charged)
    }

    /// 把磁盘账本对齐到内存中的准确用量，放掉提前预留但没用上的部分。
    /// 每次下载运行结束时调用：没有任务在跑时，磁盘上的数字就是真实用量。
    pub fn flush(&self) {
        let mut state = self.state.lock().unwrap();
        if state.error.is_some() {
            return;
        }
        self.flush_locked(&mut state);
    }

    fn flush_locked(&self, state: &mut State) {
        state.flushed_at = Instant::now();
        if state.durable_charged == state.ledger.used_bytes.saturating_add(state.reserved) {
            return;
        }
        // 设有额度时磁盘上只会多记不会少记，失败无损于额度；不设额度时只影响统计。
        match self.persist(&state.ledger, state.reserved) {
            Ok(charged) => state.durable_charged = charged,
            Err(error) => tracing::warn!("保存流量用量失败: {error}"),
        }
    }

    fn refresh(&self, state: &mut State) -> Result<()> {
        if let Some(error) = &state.error {
            return Err(Error::InvalidQuota(error.clone()));
        }
        let now = unix_secs(self.clock.as_ref());
        let period = state.ledger.policy.window_secs as i64;
        let elapsed = now.saturating_sub(state.ledger.window_started_at);
        if elapsed >= period {
            let mut updated = state.ledger.clone();
            updated.window_started_at = updated
                .window_started_at
                .saturating_add((elapsed / period) * period);
            updated.used_bytes = 0;
            state.durable_charged = self.persist(&updated, 0)?;
            state.flushed_at = Instant::now();
            state.ledger = updated;
            state.reserved = 0;
            self.changed.notify_waiters();
        }
        Ok(())
    }

    fn snapshot_of(state: &State, now: i64) -> QuotaSnapshot {
        let mut ledger = state.ledger.clone();
        let mut reserved = state.reserved;
        let period = ledger.policy.window_secs as i64;
        let elapsed = now.saturating_sub(ledger.window_started_at);
        // 只计算显示状态，不在 UI 读取路径执行 SQLite I/O；真正获取额度时先持久化窗口。
        if state.error.is_none() && elapsed >= period {
            ledger.window_started_at = ledger
                .window_started_at
                .saturating_add((elapsed / period) * period);
            ledger.used_bytes = 0;
            reserved = 0;
        }
        let charged = ledger.used_bytes.saturating_add(reserved);
        let remaining =
            (ledger.policy.max_bytes > 0).then(|| ledger.policy.max_bytes.saturating_sub(charged));
        QuotaSnapshot {
            policy: ledger.policy.clone(),
            window_started_at: ledger.window_started_at,
            resets_at: ledger.window_started_at.saturating_add(period),
            used_bytes: ledger.used_bytes,
            remaining_bytes: remaining,
            waiting: state.error.is_some() || remaining == Some(0),
            error: state.error.clone(),
        }
    }

    fn cache(&self, state: &State) {
        *self.cached_snapshot.lock().unwrap() =
            Self::snapshot_of(state, unix_secs(self.clock.as_ref()));
    }

    /// UI 不等后台磁盘写入或 SQLite 事务；繁忙时返回最近一次完整快照。
    pub fn snapshot(&self) -> QuotaSnapshot {
        if let Ok(state) = self.state.try_lock() {
            self.cache(&state);
        }
        self.cached_snapshot.lock().unwrap().clone()
    }

    pub fn set_policy(&self, policy: QuotaPolicy) -> Result<()> {
        policy.validate()?;
        let mut state = self.state.lock().unwrap();
        self.refresh(&mut state)?;
        let mut updated = state.ledger.clone();
        updated.policy = policy;
        state.durable_charged = self.persist(&updated, state.reserved)?;
        state.flushed_at = Instant::now();
        state.ledger = updated;
        self.cache(&state);
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    /// 返回本次可写入的字节数，可能小于请求量；调用者保留剩余响应体等待下一窗口。
    pub async fn acquire(
        self: &Arc<Self>,
        bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Permit> {
        loop {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap();
                self.refresh(&mut state)?;
                let charged = state.ledger.used_bytes.saturating_add(state.reserved);
                let available = if state.ledger.policy.max_bytes == 0 {
                    u64::MAX - charged
                } else {
                    state.ledger.policy.max_bytes.saturating_sub(charged)
                };
                let granted = available.min(bytes as u64);
                if granted > 0 {
                    let reserved = state
                        .reserved
                        .checked_add(granted)
                        .ok_or_else(|| Error::InvalidQuota("额度预留超出范围".into()))?;
                    let limit = state.ledger.policy.max_bytes;
                    let needed = state.ledger.used_bytes.saturating_add(reserved);
                    // 不设额度时没有需要守住的上限，用量定期落盘即可。设有额度时写入前磁盘账本必须
                    // 已经记下这些字节：一次多记一批，用完再记下一批；记不下去就不发放，绝不出现未计费的写入。
                    if limit > 0 && needed > state.durable_charged {
                        let lease = needed.saturating_add(LEASE_BLOCK).min(limit) - state.ledger.used_bytes;
                        state.durable_charged = self.persist(&state.ledger, lease)?;
                    }
                    state.reserved = reserved;
                    self.cache(&state);
                    return Ok(Permit {
                        quota: self.clone(),
                        bytes: granted,
                        window: state.ledger.window_started_at,
                        settled: false,
                        writing: 0,
                    });
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                _ = &mut changed => {},
                // 系统时钟和测试注入时钟都会在下次轮询生效；不占用 UI 线程。
                _ = tokio::time::sleep(Duration::from_millis(100)) => {},
            }
        }
    }

    fn settle_locked(&self, state: &mut State, bytes: u64, written: u64) -> Result<()> {
        let reserved = state.reserved.saturating_sub(bytes);
        let mut updated = state.ledger.clone();
        updated.used_bytes = updated
            .used_bytes
            .checked_add(written)
            .ok_or_else(|| Error::InvalidQuota("额度计数超出范围".into()))?;
        // 结算只在内存里把预留转成已用、退回没写的部分：磁盘账本此时只多不少，
        // 由下一批预留、运行结束时的 flush 或窗口切换对齐。
        state.ledger = updated;
        state.reserved = reserved;
        if state.ledger.policy.max_bytes == 0 && state.flushed_at.elapsed() >= UNLIMITED_FLUSH_INTERVAL {
            self.flush_locked(state);
        }
        self.cache(state);
        self.changed.notify_waiters();
        Ok(())
    }

    fn settle(&self, bytes: u64, written: u64, window: i64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.ledger.window_started_at != window {
            return Ok(());
        }
        self.settle_locked(&mut state, bytes, written)
    }
}

pub(crate) struct Permit {
    quota: Arc<Quota>,
    bytes: u64,
    window: i64,
    settled: bool,
    /// 已获准、正在锁外落盘的字节
    writing: u64,
}
impl Permit {
    pub fn bytes(&self) -> usize {
        self.bytes as usize
    }
    /// 许可在加锁时按当前窗口和当前额度重新核定，落盘本身在锁外进行：各连接、各任务的磁盘写入
    /// 互不排队。若等待限速时窗口过期，返回 None，调用者重新取得本窗口配额。
    pub fn write(
        mut self,
        write: impl FnOnce(usize) -> (usize, std::io::Result<()>),
    ) -> Result<Option<std::io::Result<()>>> {
        let allowed = {
            let mut state = self.quota.state.lock().unwrap();
            self.quota.refresh(&mut state)?;
            if state.ledger.window_started_at != self.window {
                return Ok(None);
            }
            // 等待限速期间可能调低额度：旧许可也必须遵守当前上限，连同其它正在落盘的写入一起不能超支新策略。
            let allowed = if state.ledger.policy.max_bytes == 0 {
                self.bytes
            } else {
                self.bytes.min(
                    state
                        .ledger
                        .policy
                        .max_bytes
                        .saturating_sub(state.ledger.used_bytes.saturating_add(state.writing)),
                )
            };
            if allowed == 0 {
                self.settled = true;
                self.quota.settle_locked(&mut state, self.bytes, 0)?;
                return Ok(None);
            }
            state.writing += allowed;
            self.writing = allowed;
            allowed
        };
        let (written, result) = write(allowed as usize);
        let mut state = self.quota.state.lock().unwrap();
        state.writing -= std::mem::take(&mut self.writing);
        self.settled = true;
        // 写入期间窗口切换：这些字节凭旧窗口的许可写入，记在旧窗口，不占新窗口的额度。
        if state.ledger.window_started_at == self.window {
            self.quota
                .settle_locked(&mut state, self.bytes, written as u64)?;
        }
        Ok(Some(result))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if self.writing > 0 {
            // 写入回调 panic 时也要放掉占位，否则之后的许可会被永久压低。
            let mut state = self.quota.state.lock().unwrap();
            state.writing -= std::mem::take(&mut self.writing);
        }
        if !self.settled
            && let Err(error) = self.quota.settle(self.bytes, 0, self.window)
        {
            tracing::error!("返还下载额度失败: {error}");
        }
    }
}
fn unix_secs(clock: &dyn QueueClock) -> i64 {
    clock
        .now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::SystemTime;

    struct Clock(AtomicI64);
    impl QueueClock for Clock {
        fn now(&self) -> SystemTime {
            UNIX_EPOCH + Duration::from_secs(self.0.load(Ordering::SeqCst) as u64)
        }
    }

    #[test]
    fn ui_snapshots_do_not_wait_for_a_busy_writer() {
        let quota = Quota::new(None, Arc::new(Clock(AtomicI64::new(1000))));
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 8,
                window_secs: 10,
            })
            .unwrap();
        let guard = quota.state.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = quota.clone();
        let thread = std::thread::spawn(move || {
            send.send(reader.snapshot()).unwrap();
        });
        let snapshot = receive
            .recv_timeout(Duration::from_millis(200))
            .expect("UI 快照被后台写锁阻塞");
        assert_eq!(snapshot.policy.max_bytes, 8);
        drop(guard);
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn unused_reservations_are_returned_and_policy_changes_do_not_clear_usage() {
        let quota = Quota::new(None, Arc::new(Clock(AtomicI64::new(1000))));
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 8,
                window_secs: 10,
            })
            .unwrap();
        let cancel = CancellationToken::new();
        let permit = quota.acquire(6, &cancel).await.unwrap();
        assert_eq!(quota.snapshot().remaining_bytes, Some(2));
        drop(permit);
        assert_eq!(quota.snapshot().remaining_bytes, Some(8));
        quota
            .acquire(6, &cancel)
            .await
            .unwrap()
            .write(|_| (4, Ok(())))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(quota.snapshot().used_bytes, 4);
        assert_eq!(quota.snapshot().remaining_bytes, Some(4));
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 0,
                window_secs: 10,
            })
            .unwrap();
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 3,
                window_secs: 10,
            })
            .unwrap();
        assert_eq!(quota.snapshot().used_bytes, 4);
        assert!(quota.snapshot().waiting);
        cancel.cancel();
        assert!(matches!(
            quota.acquire(1, &cancel).await,
            Err(Error::Cancelled)
        ));
    }

    #[tokio::test]
    async fn reducing_the_limit_also_bounds_already_reserved_writes() {
        let quota = Quota::new(None, Arc::new(Clock(AtomicI64::new(1000))));
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 8,
                window_secs: 10,
            })
            .unwrap();
        let permit = quota.acquire(8, &CancellationToken::new()).await.unwrap();
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 3,
                window_secs: 10,
            })
            .unwrap();
        permit
            .write(|allowed| {
                assert_eq!(allowed, 3);
                (allowed, Ok(()))
            })
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(quota.snapshot().used_bytes, 3);
        assert_eq!(quota.snapshot().remaining_bytes, Some(0));
    }

    #[tokio::test]
    async fn expired_reservations_cannot_write_into_the_new_window() {
        let clock = Arc::new(Clock(AtomicI64::new(1000)));
        let quota = Quota::new(None, clock.clone());
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 4,
                window_secs: 10,
            })
            .unwrap();
        let permit = quota.acquire(4, &CancellationToken::new()).await.unwrap();
        clock.0.store(1010, Ordering::SeqCst);
        assert!(
            permit
                .write(|_| panic!("旧窗口许可不能写新窗口"))
                .unwrap()
                .is_none()
        );
        assert_eq!(quota.snapshot().used_bytes, 0);
        assert_eq!(quota.snapshot().remaining_bytes, Some(4));
    }

    fn durable_used(store: &Store) -> Option<u64> {
        let value = store.get_setting(SETTING_KEY).unwrap()?;
        Some(serde_json::from_str::<Ledger>(&value).unwrap().used_bytes)
    }

    #[tokio::test]
    async fn limited_reservations_are_durable_before_writes_in_batches_and_flush_to_the_exact_usage() {
        let store = Arc::new(Store::in_memory().unwrap());
        let quota = Quota::new(Some(store.clone()), Arc::new(Clock(AtomicI64::new(1000))));
        let limit = 3 * LEASE_BLOCK;
        quota
            .set_policy(QuotaPolicy {
                max_bytes: limit,
                window_secs: 3600,
            })
            .unwrap();
        let cancel = CancellationToken::new();
        let permit = quota.acquire(1000, &cancel).await.unwrap();
        let leased = durable_used(&store).unwrap();
        assert_eq!(leased, 1000 + LEASE_BLOCK, "写入前磁盘账本已记下这次预留和一批余量");
        permit.write(|bytes| (bytes, Ok(()))).unwrap().unwrap().unwrap();
        // 余量之内的后续网络块不再触发账本写入。
        for _ in 0..1000 {
            let permit = quota.acquire(1000, &cancel).await.unwrap();
            permit.write(|bytes| (bytes, Ok(()))).unwrap().unwrap().unwrap();
            assert_eq!(durable_used(&store).unwrap(), leased);
        }
        assert_eq!(quota.snapshot().used_bytes, 1_001_000);
        // 余量用完后先记下一批再发放，磁盘上的数字始终不小于内存中的已用加预留。
        let big = quota.acquire(LEASE_BLOCK as usize, &cancel).await.unwrap();
        assert!(durable_used(&store).unwrap() >= 1_001_000 + LEASE_BLOCK);
        drop(big);
        quota.flush();
        assert_eq!(durable_used(&store).unwrap(), 1_001_000, "没有任务在跑时磁盘账本是准确用量");
        // 接近上限时预留不超过额度。
        let rest = quota.acquire(usize::MAX, &cancel).await.unwrap();
        assert_eq!(rest.bytes() as u64, limit - 1_001_000);
        assert_eq!(durable_used(&store).unwrap(), limit);
    }

    #[tokio::test]
    async fn usage_without_a_limit_is_tracked_in_memory_and_reaches_disk_on_flush() {
        let store = Arc::new(Store::in_memory().unwrap());
        let quota = Quota::new(Some(store.clone()), Arc::new(Clock(AtomicI64::new(1000))));
        let cancel = CancellationToken::new();
        for _ in 0..100 {
            let permit = quota.acquire(4096, &cancel).await.unwrap();
            permit.write(|bytes| (bytes, Ok(()))).unwrap().unwrap().unwrap();
        }
        assert_eq!(quota.snapshot().used_bytes, 409_600);
        assert_eq!(durable_used(&store), None, "不设额度时不为每个网络块写 SQLite");
        quota.flush();
        assert_eq!(durable_used(&store), Some(409_600));
    }

    #[tokio::test]
    async fn disk_writes_run_outside_the_quota_lock_and_still_respect_a_lowered_limit() {
        let quota = Quota::new(None, Arc::new(Clock(AtomicI64::new(1000))));
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 8,
                window_secs: 10,
            })
            .unwrap();
        let cancel = CancellationToken::new();
        let first = quota.acquire(4, &cancel).await.unwrap();
        let second = quota.acquire(4, &cancel).await.unwrap();
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 6,
                window_secs: 10,
            })
            .unwrap();
        // 第一个写入尚未返回时，第二个写入照常进行（旧实现在这里自锁），且两者合计不超过新上限。
        first
            .write(|allowed| {
                assert_eq!(allowed, 4);
                second
                    .write(|allowed| {
                        assert_eq!(allowed, 2);
                        (allowed, Ok(()))
                    })
                    .unwrap()
                    .unwrap()
                    .unwrap();
                (allowed, Ok(()))
            })
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(quota.snapshot().used_bytes, 6);
        assert_eq!(quota.snapshot().remaining_bytes, Some(0));
    }

    #[tokio::test]
    async fn restart_counts_durable_reservations_and_corrupt_ledgers_fail_closed() {
        let store = Arc::new(Store::in_memory().unwrap());
        let clock = Arc::new(Clock(AtomicI64::new(1000)));
        let quota = Quota::new(Some(store.clone()), clock.clone());
        quota
            .set_policy(QuotaPolicy {
                max_bytes: 8,
                window_secs: 10,
            })
            .unwrap();
        let permit = quota.acquire(8, &CancellationToken::new()).await.unwrap();
        // 模拟进程在写入前崩溃：复制当时磁盘账本，不执行内存许可的 Drop。
        let crash_store = Arc::new(Store::in_memory().unwrap());
        crash_store
            .set_setting(
                SETTING_KEY,
                &store.get_setting(SETTING_KEY).unwrap().unwrap(),
            )
            .unwrap();
        drop(permit);
        let restarted = Quota::new(Some(crash_store.clone()), clock.clone());
        assert_eq!(restarted.snapshot().used_bytes, 8);
        assert!(restarted.snapshot().waiting);
        crash_store.set_setting(SETTING_KEY, "{broken").unwrap();
        let broken = Quota::new(Some(crash_store), clock);
        let error = broken.snapshot().error;
        assert!(error.is_some());
        assert_eq!(
            broken.snapshot().error,
            error,
            "状态读取不得反复叠加错误前缀"
        );
        assert!(matches!(
            broken.acquire(1, &CancellationToken::new()).await,
            Err(Error::InvalidQuota(_))
        ));
    }
}
