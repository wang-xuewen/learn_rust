//! 应用状态：在 axum 路由之间共享的组件。
//!
//! `AppState` 全部由 `Arc` / 池 / 原子计数组成，克隆只增加引用计数，
//! 因此可安全地放进每一层的 `State` extractor。
//!
//! ## 为什么 axum 用 `State<T>` 而不是全局变量
//!
//! axum 的 Router 是 `Router<S>` 泛型：`<S>` 就是「handler 可以从 `State<S>` 提取的状态类型」。
//! `.with_state(state)` 把状态注入 Router，之后每个请求的处理过程中，
//! `State<AppState>` extractor 会克隆一份 `AppState` 交给 handler。
//! 因为这里的克隆都是廉价的 `Arc` 引用计数增加，所以每个请求都拿得到**同一份**
//! 连接池、事件总线与计数器，而不需要 `static` / `OnceLock` 全局可变状态。
//!
//! 这也让测试非常容易：每个测试构造自己的 `AppState`（独立临时数据库、独立事件总线），
//! 并行跑测试也不会互相污染。

use std::sync::Arc;

use crate::db::Db;
use crate::events::EventSender;
use crate::telemetry::Metrics;

/// 路由共享状态。
#[derive(Debug, Clone)]
pub struct AppState {
    /// 数据库连接池（内部 `SqlitePool` 与 `Arc<Mutex<()>>` 本身就是可克隆句柄）。
    pub db: Db,
    /// SSE 事件总线（`broadcast::Sender` 内部是 `Arc`，可克隆）。
    pub events: EventSender,
    /// 运行时指标（`Arc` 包裹，克隆状态时共享同一组计数器）。
    ///
    /// 为什么必须包一层 `Arc`：`Metrics` 里是 `AtomicU64`，它不是 `Clone`
    /// （原子类型不能「复制」出独立且一致的值），而 `#[derive(Clone)]` 又要求所有字段可克隆。
    /// 用 `Arc<Metrics>` 后，克隆状态只是在共享同一组原子计数器。
    pub metrics: Arc<Metrics>,
}

impl AppState {
    /// 组装应用状态；把传入的 `Metrics` 放进 `Arc` 统一管理。
    pub fn new(db: Db, events: EventSender, metrics: Metrics) -> Self {
        Self {
            db,
            events,
            metrics: Arc::new(metrics),
        }
    }
}
