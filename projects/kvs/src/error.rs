//! 顶层错误聚合。
//!
//! 各子模块定义自己的领域错误，此处用 `#[from]` 汇总成可展示的错误链；
//! 全程用 `?` 向上传播，库代码零 `unwrap` / `expect` / `panic`。

use crate::command::CommandError;
use crate::engine::EngineError;
use crate::protocol::ProtocolError;
use crate::wal::WalError;

/// 顶层错误。
#[derive(Debug, thiserror::Error)]
pub enum KvsError {
    /// 协议解析或编码错误。
    #[error("协议错误: {0}")]
    Protocol(#[from] ProtocolError),
    /// 命令解析或参数校验错误。
    #[error("命令错误: {0}")]
    Command(#[from] CommandError),
    /// 引擎执行错误。
    #[error("引擎错误: {0}")]
    Engine(#[from] EngineError),
    /// WAL 读写或恢复错误。
    #[error("WAL 错误: {0}")]
    Wal(#[from] WalError),
    /// 底层 IO 错误。
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
}
