//! SSE 事件总线：基于 `tokio::sync::broadcast` 的发布-订阅。
//!
//! 为什么用 broadcast 而不是 mpsc：
//! - mpsc 是「一条消息只被一个消费者取走」（负载分发，适合任务队列）；
//! - broadcast 是「每条消息复制给所有订阅者」（事件广播），正适合 SSE 多客户端。
//!
//! 慢消费者会被 `Lagged` 通知（缓冲区满），我们在 SSE 层记录警告并继续，
//! 而不是让一个慢客户端拖垮整个服务——这是一次显式的「可用性优先于完整性」取舍。
//!
//! ## 生命周期细节
//!
//! `broadcast::Sender` 内部是 `Arc` 包装的共享缓冲区，克隆很廉价；
//! 只要 `AppState` 里还持有 `Sender`，即使没有任何 `/events` 连接，总线也不会销毁。
//! 每次 `subscribe()` 返回的 `Receiver` 只收**订阅之后**发布的事件，不回放历史。

use tokio::sync::broadcast;

use crate::model::LedgerEvent;

/// 广播队列容量（超出后慢订阅者收到 Lagged）。
///
/// 256 是客户端数与容忍延迟的折中：太小容易丢事件，太大会在无消费者时占用更多内存。
const CHANNEL_CAPACITY: usize = 256;

/// 事件发送端类型别名（用别名避免各处重复写泛型参数）。
pub type EventSender = broadcast::Sender<LedgerEvent>;
/// 事件接收端类型别名。
pub type EventReceiver = broadcast::Receiver<LedgerEvent>;

/// 新建事件总线；`broadcast::channel` 返回 `(Sender, Receiver)`，
/// 我们只保留 `Sender`（`Receiver` 立即 drop，后续由每个 SSE 连接各自 `subscribe()`）。
pub fn new_bus() -> EventSender {
    broadcast::channel(CHANNEL_CAPACITY).0
}

/// 发布事件；没有订阅者时 `send` 返回 Err（返回值为已发送的消息数），
/// 但对业务来说不是错误，记录 debug 日志后忽略即可——转账本身已经提交成功。
pub fn publish(sender: &EventSender, event: LedgerEvent) {
    if let Err(err) = sender.send(event) {
        tracing::debug!(%err, "没有 SSE 订阅者，事件已丢弃");
    }
}
