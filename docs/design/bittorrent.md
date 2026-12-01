# BitTorrent 与磁力链接接入设计

**WO-15 · 待评审 · 2026-12-01**

建议用 librqbit 9.1.0 接收本地 `.torrent` 和含 v1 infohash 的磁力链接，沿用 Swoop 的任务队列、下载限速和流量配额。下载期间允许交换已校验的分片，文件交付后默认停止上传。首版不加入按客户端品牌、IP 或分享率判别“吸血”的封禁规则。

## 选型与资源成本

| 评估项 | 依据与决定 |
| --- | --- |
| 稳定版 | 截至评审日期，最新正式发布为 9.1.0（2026-10-29）。该版本修复了混合种子的兼容性问题，并新增每个 peer 的请求窗口上限。以该版本锁定原型依赖，在项目声明的 Rust 1.95、macOS 和 Windows 上验证编译。纯 v2 种子和仅含 `btmh` 的磁力链接首版提示暂不支持。[上游发行说明](https://github.com/ikatson/rqbit/releases/tag/v9.1.0) · [crate 版本记录](https://docs.rs/crate/librqbit/latest) |
| 许可证 | crate 声明 Apache-2.0，Swoop 自有代码沿用 MIT。分发时附 Apache-2.0 正文及上游版权声明，保留适用的 NOTICE，若修改上游文件则标注修改。锁定依赖后另核传递依赖的分发条件。[crate 清单](https://raw.githubusercontent.com/ikatson/rqbit/v9.1.0/crates/librqbit/Cargo.toml) · [上游版权声明](https://raw.githubusercontent.com/ikatson/rqbit/v9.1.0/LICENSE) · [Apache-2.0 第 4 条](https://www.apache.org/licenses/LICENSE-2.0#redistribution) |
| 内存 | 作者报告独立 rqbit 服务通常占用数十 MB，未给出任务数、peer 数或测量方法。Swoop 进程的实际增量未核实。采用按需创建的共享 Session，限制活动任务、每任务 peer 数和请求窗口。最后一个活动任务退出后关闭 Session、监听和发现服务。[上游性能说明](https://github.com/ikatson/rqbit/blob/v9.1.0/README.md#performance) |

原型用同一份 release 构建分别测 GUI 空闲、仅初始化 Session、单任务、并发任务、做种及移除全部任务后的内存。用回环 peers 和固定种子，记录文件数、piece 大小、连接数、运行时长和吞吐。macOS 记录 RSS，Windows 记录 Working Set，分别在本机与空闲基线比较，报告稳定值、峰值和重复启停后的变化，再决定默认 peer 上限。

## Crate 与任务边界

- 新建 `crates/torrent`（`swoop-torrent`），仅封装 librqbit 的解析、Session、任务句柄、存储适配器和统计。依赖方向为 `swoop-app → swoop-core → swoop-torrent → librqbit`。core 向适配器注入取消信号和受控写入接口。按需启用 TLS 和哈希后端，省去 Web UI、HTTP 管理服务及 UPnP 媒体服务。[上游 feature 清单](https://raw.githubusercontent.com/ikatson/rqbit/v9.1.0/crates/librqbit/Cargo.toml)
- 保留直链的 `Engine::add(AddOptions)` 调用方式，在 [engine.rs](../../crates/core/src/engine.rs) 新增 `Engine::add_torrent` 接收元数据字节或磁力链接、输出目录和队列。app 负责选择文件和展示快照。内核把 `TaskShared` 的 URL、请求头、分段图等直链专属状态移入相应分支，两个协议共享 `TaskId`、名称、目录、状态、限速和队列成员关系。按解析出的 infohash 去重，并发添加相同种子时返回已有任务，避免两个 ID 控制同一个上游句柄。[上游 Session 源码](https://raw.githubusercontent.com/ikatson/rqbit/v9.1.0/crates/librqbit/src/session.rs)
- 一个种子对应一个任务。首版下载全部普通文件，单文件任务的 `path` 指向文件，多文件指向专属根目录。元数据就绪前 `total=None`；就绪后按交付文件长度计算总量，按经过 piece 校验的有效文件字节计算进度，排除协议填充。给 [task.rs](../../crates/core/src/task.rs) 的 `TaskSnapshot` 增加 BT 摘要，包含阶段、infohash、peer 数、上行速率及累计上传量。`TaskStatus` 继续表示任务的公共状态。列表每帧读取摘要，打开详情时另取文件清单；BT 的 HTTP 分段列表为空。[上游统计结构](https://raw.githubusercontent.com/ikatson/rqbit/v9.1.0/crates/librqbit/src/torrent_state/stats.rs)

## 队列、完成与上传

| 阶段 | 对应的引擎行为 |
| --- | --- |
| 等待和解析 | 创建记录和队列成员后置 `Queued`。[engine/queues.rs](../../crates/core/src/engine/queues.rs) 的 `dispatch` 按 [QueueRecord](../../crates/core/src/queue.rs) 的成员顺序和并发上限分配 `Inner.run_slots`。拿到槽位后，`engine.rs::spawn_run` 按来源分派；BT 才开始获取磁力元数据和校验已有分片，对外显示 `Probing`，通过 BT 详情区分这两个阶段。 |
| 传输和暂停 | `Downloading` 占一个队列槽，peer 数与 HTTP 连接数分别配置。停止队列时回到 `Queued`，单独暂停时进 `Paused`，取消元数据查找、限速与配额等待并停掉句柄。旧运行代次的回调结束后才释放槽位，使用已有 generation 检查屏蔽迟到更新。 |
| 校验和交付 | 最后一片校验完成即停上传、等待读写退出，发布成功后写 `completed_at`、释放槽位并发一次 `Event::Completed`。队列的 `queue_sync` 跳过 BT 成员，infohash 标识固定内容。重启恢复不重复发完成动作。 |
| 用户主动做种 | 首版建议通过已完成任务的操作显式启动，默认每次做种 30 分钟，到时停止，也可提前停止。内容状态保持 `Completed`，BT 详情单独记录做种状态、上传量和结束时间。按独立的做种并发位运行，默认一个；队列停止、退出和移除任务时及时关闭，重启后需再次手动启动。完成动作和队列计划都不触发做种。 |

下载中及显式做种共用一个 BT 会话上传上限，建议初值 128 KiB/s，可由用户调整。下行继续使用 Swoop 的下载限速设置。对疑似低贡献 peer 沿用协议端的交换行为，首版不维护黑名单或根据短时上传下载比封禁；刚加入的节点可能尚无分片可供交换，连接数、上行总速率和做种时长已经给出了可直接控制的资源边界。

## 下载限速与持久配额

直链由 `engine.rs` 的 `write_chunk` 在写入前申请 [Quota](../../crates/core/src/quota.rs) 许可，再依次等待任务和全局的 [Limiter::acquire_cancellable](../../crates/core/src/limiter.rs)，最后通过 `Permit::write` 结算。BT 存储适配器接入同一组实例，HTTP、FTP 与 BT 同时运行时共同消耗全局下行额度。`TaskProperties.speed_limit` 继续控制单任务。上游 Session 的下载限速只能约束 BT 流量；复制全局限值会让并行协议各用一份预算。

9.1.0 允许按任务注入 `storage_factory`。它的 `pwrite_all`、`pwrite_all_vectored` 是同步接口。建议在上游允许阻塞的写入线程和 core 的异步预算执行器之间放置有界请求队列，逐小块交接，回调在确认写完后才返回。每份请求带任务代次和取消令牌，限制排队请求数及总字节。core 等待部分许可、依次通过任务和全局令牌桶，在 `Permit::write` 内按实际写入数结算；部分许可或跨窗口失效时继续申请剩余字节。等待预算期间不得持有引擎队列锁。原型需要在窗口剩余额度耗尽且多个 peer 等待时验证上游线程、暂停和 Session 关闭均可前进；如同步路径会阻塞控制面，改在上游异步接收路径增加受控写入钩子，评估补丁维护成本后再采用。[存储接口](https://docs.rs/librqbit/9.1.0/librqbit/storage/trait.TorrentStorage.html) · [注入位置](https://raw.githubusercontent.com/ikatson/rqbit/v9.1.0/crates/librqbit/src/session.rs)

额度按已写入的下载正文计费，损坏分片重新写入也再计费。预分配、磁盘复核、元数据、协议开销和上传不进入现有下载账本。进度仅在片校验通过后推进，因此配额已用量可能大于完成量。保留 `quota.rs` 的崩溃保守记账行为；暂停返还未消费的许可，SQLite 预留失败时停止写入并报告任务错误。

## 文件归属与恢复

1. 在 [store.rs](../../crates/core/src/store.rs) 扩展 `TaskRecord`，由 `Store` 保存任务，关闭上游 Session 的自动恢复。为 `tasks` 增加来源标记，旧行默认直链；新增以 `task_id` 为主键的 BT 明细，保存 infohash（唯一）、磁力来源或原始 metainfo、暂存根、目标、交付清单、发布阶段以及累计上传量。导入本地种子时保存元数据副本，原文件移动后仍可继续；磁力解析成功即保存匹配 infohash 的元数据。新增、移除时与任务和队列成员在同一 SQLite 事务内处理。tracker URL 可能含密钥，日志和快照需脱敏。
2. 首次写入前检查全部成员路径，拒绝绝对路径、父目录引用、符号链接、Windows 保留名和会落到同一目标的名称。写入同卷、任务独占的临时文件或目录。只在已验证归属的暂存区续写，完成前不修改用户目录中的同名文件。
3. 用 [TargetRegistry](../../crates/core/src/target.rs) 预留最终顶层名称。单文件和整目录各以不覆盖方式发布，多文件不逐项合并。外部占名时进入 `FileConflict`，保留暂存并允许改名或暂停。先在 SQLite 记录待发布目标和文件凭据，再执行同卷发布，最后提交完成状态；中断后检查两处内容与凭据，匹配才认领，歧义时保留现场。
4. `Engine::load(auto_resume)` 沿用现有队列和用户暂停规则。恢复活动下载时从暂存数据重新校验分片，避开现有依赖 `SegmentMap` 计算进度的路径。做种前复核已发布文件，通过只读存储打开，文件缺失或改变则停止上传并保留下载完成记录。移除任务先停止网络与 I/O，只清理清单中属于本任务的暂存文件；保留已交付内容及用户后来加入目录的其他文件。

BT peer、tracker 和 DHT 使用独立于 HTTP 客户端的网络路径。配置了代理时，接入层须验证每个启用的通道可走指定代理，关闭不能代理的发现及入站通道；没有可用路径时报告配置错误。私有种子限制在其声明的 tracker 和相应返回的 peers 内。磁力链接在取得元数据前无法判定私有标记。带 tracker 的链接先只联系声明的 tracker；若要改用公共发现，需用户明确选择。无 tracker 的公共磁力链接可使用 DHT。[上游网络能力](https://github.com/ikatson/rqbit/blob/v9.1.0/README.md#socks-proxy-support)

## 评审后的验证

使用本地 tracker、做种端和临时 SQLite 库运行离线夹具，分别覆盖本地种子、磁力元数据获取、单文件与多文件发布、坏片重传、重复添加和暂停恢复。混跑 HTTP 与 BT，核对队列并发、两级限速、滚动窗口最后几个字节和中途下调额度；用接收端确认默认完成即停止上传、手动做种到期停止。模拟停队列、发布中断、同名占用、用户修改交付文件及重启。把跨平台内存数据和同步写入桥的取消行为带回评审，再决定是否进入实现。
