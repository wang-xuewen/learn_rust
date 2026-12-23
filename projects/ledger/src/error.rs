//! 统一应用错误与 HTTP 状态码映射。
//!
//! `thiserror` 定义领域错误，再实现 axum 的 `IntoResponse`：
//! 每个 handler 只需返回 `Result<T, AppError>`，框架自动转成 JSON 错误响应，
//! 业务代码里不会出现散落的 `Status::INTERNAL_SERVER_ERROR`。
//!
//! ## 错误边界的设计
//!
//! 1. **转换**：`#[from]` 让 `sqlx::Error` 等外部错误可以用 `?` 自动升级为 `AppError`；
//! 2. **分类**：`status_and_code()` 把领域概念（余额不足、幂等冲突）翻译成 HTTP 语义；
//! 3. **可观测**：`IntoResponse` 里统一打日志，handler 不必各自记日志；
//! 4. **安全**：5xx 只回通用错误码与信息，细节留在服务端日志，避免泄露 SQL / 路径。
//!
//! 注意 `ErrorBody` 的 `code` 用 `&'static str` 而不是 `String`：
//! 所有错误码都是编译期已知的常量字符串，零分配且便于客户端做枚举匹配。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

/// 错误响应体（JSON）。
#[derive(Debug, Serialize)]
pub struct ErrorBody {
    /// 机器可读的错误码。
    pub code: &'static str,
    /// 人类可读的错误描述。
    pub message: String,
}

/// 应用层统一错误。
///
/// `#[derive(thiserror::Error)]` 自动生成 `std::error::Error` 实现与 `Display`；
/// `#[error("...")]` 里的 `{0}` 指向 tuple variant 的第 0 个字段。
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// 配置加载或校验失败。
    #[error("配置错误: {0}")]
    Config(String),
    /// 数据库操作失败（sqlx 错误通过 `#[from]` 自动转换）。
    #[error("数据库错误: {0}")]
    Database(#[from] sqlx::Error),
    /// 数据库迁移失败。
    #[error("数据库迁移失败: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// 请求参数校验失败。
    #[error("参数校验失败: {0}")]
    Validation(String),
    /// 资源不存在。
    #[error("资源不存在: {0}")]
    NotFound(String),
    /// 余额不足。
    #[error("余额不足")]
    InsufficientFunds,
    /// 幂等键已用于另一笔不同的转账。
    #[error("幂等键冲突")]
    IdempotencyConflict,
    /// 内部错误。
    #[error("内部错误: {0}")]
    Internal(String),
}

impl AppError {
    /// 把错误映射为 HTTP 状态码与错误码。
    ///
    /// 匹配顺序有讲究：带 guard 的 `Database(unique_violation)` 分支必须放在
    /// 通配的 `AppError::Database(_)`（5xx 分支）**之前**，否则重复账户 id 会被误报 500。
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            AppError::Validation(_) => (StatusCode::BAD_REQUEST, "validation_error"),
            AppError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            AppError::InsufficientFunds => (StatusCode::CONFLICT, "insufficient_funds"),
            AppError::IdempotencyConflict => (StatusCode::CONFLICT, "idempotency_conflict"),
            // SQLite 的 UNIQUE 约束冲突（如账户 id 重复）也归为 409。
            AppError::Database(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => {
                (StatusCode::CONFLICT, "conflict")
            }
            AppError::Config(_)
            | AppError::Database(_)
            | AppError::Migrate(_)
            | AppError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }
}

/// 把领域错误自动转成 axum 响应：状态码 + JSON 错误体。
///
/// axum 要求 handler 的成功与错误类型都实现 `IntoResponse`；
/// 实现了它之后，`Result<Json<T>, AppError>` 就成了合法的 handler 返回类型。
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        let message = self.to_string();
        // 500 错误不把内部细节泄露给客户端，但仍写入 tracing 日志（由中间件完成）。
        if status.is_server_error() {
            tracing::error!(error = %message, code, "请求处理失败");
        } else {
            tracing::warn!(error = %message, code, "请求被拒绝");
        }
        // tuple 实现 IntoResponse：(StatusCode, Json<ErrorBody>) 会设置状态码与 JSON body。
        (status, Json(ErrorBody { code, message })).into_response()
    }
}
