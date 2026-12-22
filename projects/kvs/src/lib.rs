//! kvs —— 并发异步键值存储服务。
//!
//! 这是一个把 Rust 核心特性用在真实系统里的展示项目：自研 RESP 风格协议、分片并发
//! 存储、WAL 持久化与崩溃恢复、tokio 异步网络服务。
//!
//! 按数据流分层：
//!
//! ```text
//! &[u8] ──protocol::parse──▶ Resp<'a> ──TryFrom──▶ Command<'a>
//!       ──engine::execute──▶ Storage (分片 RwLock) + WAL ──encode──▶ Vec<u8>
//! ```
//!
//! 设计取舍与面试问答见项目根目录下的 `INTERVIEW.md`。

/// 命令枚举与参数校验。
pub mod command;
/// 命令执行引擎。
pub mod engine;
/// 顶层错误聚合。
pub mod error;
/// 自研 RESP 协议解析与编码。
pub mod protocol;
/// 异步 TCP 服务。
pub mod server;
/// 原子统计计数器。
pub mod stats;
/// 存储抽象与分片并发实现。
pub mod store;
/// 预写日志与崩溃恢复。
pub mod wal;
