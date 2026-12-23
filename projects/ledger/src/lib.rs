//! ledger —— 异步 HTTP 账本服务。
//!
//! 与 `projects/kvs` 互补：kvs 打磨 Rust 语言与并发系统功底，
//! ledger 补齐生产生态（axum / sqlx / serde / tracing / SSE / 属性测试 / 基准测试）。
//!
//! 模块分层：
//! ```text
//! config    配置（serde + TOML + clap）
//! model     领域模型与 DTO（金额用整数分）
//! error     领域错误 + axum IntoResponse
//! macros    声明宏（校验样板代码）
//! db        sqlx 数据层与事务转账
//! events    broadcast 事件总线（SSE 数据源）
//! state     路由共享状态（Arc 组合）
//! telemetry tracing 初始化与运行时指标
//! api       axum 路由、中间件与 SSE
//! ```
//!
//! ## 建议阅读顺序
//!
//! 1. `model` → `error` → `config`：先看数据长什么样、错误如何表达、配置怎么加载；
//! 2. `db`：核心业务（事务转账 + 幂等 + SQLite 写门），这是全项目最值得细读的部分；
//! 3. `state` → `api`：看状态如何共享、请求如何经 extractor / 中间件到达 handler；
//! 4. `events` → `telemetry`：看 SSE 广播与可观测性这两个「横切关注点」；
//! 5. `tests/api.rs`、`tests/proptest.rs`、`benches/transfer.rs`：看如何验证与压测。
//!
//! ## 和 `kvs` 的架构对照
//!
//! | 关注点 | `kvs` | `ledger` |
//! | --- | --- | --- |
//! | 网络层 | 手写 TCP + RESP 协议 | axum 托管 HTTP/1.1 + SSE |
//! | 并发写顺序 | `Arc<Mutex<()>>` 写门保护 WAL 与内存 | `Arc<tokio::sync::Mutex<()>>` 写门保护 SQLite 事务 |
//! | 错误传递 | `thiserror` + 自定义协议错误 | `thiserror` + `IntoResponse` 自动映射状态码 |
//! | 共享状态 | `Arc<Engine<S>>` | `AppState`（Db + 事件总线 + `Arc<Metrics>`） |
//!
//! 两者都刻意「不使用 `unwrap`」，把错误沿调用链显式传出去。

/// axum API 层。
pub mod api;
/// 配置加载。
pub mod config;
/// sqlx 数据层。
pub mod db;
/// 应用错误与 HTTP 映射。
pub mod error;
/// SSE 事件总线。
pub mod events;
/// 声明宏。
pub mod macros;
/// 领域模型与请求 DTO。
pub mod model;
/// 应用状态，供路由与测试共享。
pub mod state;
/// 可观测性。
pub mod telemetry;
