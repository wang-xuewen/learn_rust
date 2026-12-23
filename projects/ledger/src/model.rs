//! 领域模型与请求 DTO。
//!
//! 金额统一用「分」为单位的 `i64`（`Cents`），绝不用 `f64`——
//! 这是金融系统的基本原则：整数不会累积浮点误差，且 `checked_add/checked_sub` 能防溢出。
//!
//! 所有 DTO 派生 `serde::{Serialize, Deserialize}`，直接承接 axum 的 `Json<T>` extractor。
//!
//! ## 「领域模型」与「请求 DTO」为什么要分开
//!
//! - `Account` / `Transfer` 是**存储与响应的形状**：含 `created_at`、`id` 等服务端生成字段，
//!   并额外派生 `sqlx::FromRow`，可直接由 `query_as::<_, Account>` 从 SQL 行构造；
//! - `CreateAccountRequest` / `TransferRequest` 是**客户端输入的形状**，只含允许传入的字段，
//!   并且有 `validate()` 做边界校验。
//! 如果把两者混用，客户端就能伪造 `created_at` 或绕过校验，也难以独立演进 API 与表结构。

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::AppError;

/// 金额（单位：分）。
///
/// `type` 只是**类型别名**，不是新类型（newtype）：它与 `i64` 完全等价，
/// 编译期不做区分。想让编译器强制「金额不能和秒数混用」需要 `struct Cents(i64)`，
/// 这里为了保持简洁，用命名 + 校验 + `checked_*` 来约束。
pub type Cents = i64;
/// UNIX 时间戳（秒）。
pub type Timestamp = i64;

/// 账户领域模型。
///
/// 字段顺序、名称与 `migrations/*.sql` 中 `accounts` 表的列名一一对应，
/// 这样 `sqlx::FromRow` 才能按列名把查询结果映射到结构体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Account {
    /// 账户 id（主键）。
    pub id: String,
    /// 账户持有人。
    pub owner: String,
    /// 余额（分）。
    pub balance_cents: Cents,
    /// 创建时间（UNIX 秒）。
    pub created_at: Timestamp,
}

/// 转账领域模型（对应 `transfers` 表与 JSON 响应）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Transfer {
    /// 转账 id（UUID 字符串）。
    pub id: String,
    /// 付款账户。
    pub from_account: String,
    /// 收款账户。
    pub to_account: String,
    /// 金额（分）。
    pub amount_cents: Cents,
    /// 客户端提供的幂等键。
    pub idempotency_key: String,
    /// 创建时间（UNIX 秒）。
    pub created_at: Timestamp,
}

/// `POST /accounts` 请求体。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CreateAccountRequest {
    /// 账户 id。
    pub id: String,
    /// 持有人。
    pub owner: String,
    /// 初始余额（分），缺省为 0。
    ///
    /// `#[serde(default)]`：JSON 里不写这个字段时用 `Cents::default()`（即 0），
    /// 但写了 `"initial_cents": "abc"` 仍会由 serde 报反序列化错误（400）。
    #[serde(default)]
    pub initial_cents: Cents,
}

impl CreateAccountRequest {
    /// 校验请求字段，失败返回 `AppError::Validation`。
    ///
    /// `crate::validate!` 是本项目定义的声明宏，会在条件不成立时提前 `return Err(...)`；
    /// 相比手写 4 个 `if ... { return Err(...); }`，把「条件 + 错误消息」集中在调用点。
    pub fn validate(&self) -> Result<(), AppError> {
        crate::validate!(is_valid_id(&self.id), "账户 id 必须为 1..=64 个可见字符");
        crate::validate!(
            is_valid_id(&self.owner),
            "持有人名称必须为 1..=64 个可见字符"
        );
        crate::validate!(self.initial_cents >= 0, "初始余额不能为负数");
        Ok(())
    }
}

/// `POST /transfers` 请求体。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TransferRequest {
    /// 付款账户 id。
    pub from_account: String,
    /// 收款账户 id。
    pub to_account: String,
    /// 金额（分）。
    pub amount_cents: Cents,
    /// 幂等键：同一键重复请求返回同一笔转账，避免网络重试导致重复扣款。
    pub idempotency_key: String,
}

impl TransferRequest {
    /// 校验请求字段。
    ///
    /// 业务不变量在这里一次性挡住：id 合法、不能自转、金额为正、幂等键合法。
    /// 下游 `Db::transfer` 因此可以专注于「事务 + 数据库约束」，不必重复做参数体检。
    pub fn validate(&self) -> Result<(), AppError> {
        crate::validate!(is_valid_id(&self.from_account), "付款账户 id 非法");
        crate::validate!(is_valid_id(&self.to_account), "收款账户 id 非法");
        crate::validate!(self.from_account != self.to_account, "不能向同一个账户转账");
        crate::validate!(self.amount_cents > 0, "转账金额必须大于 0 分");
        crate::validate!(
            is_valid_id(&self.idempotency_key),
            "幂等键必须为 1..=64 个可见字符"
        );
        Ok(())
    }

    /// 判断已有转账是否与本次请求「语义相同」（用于幂等校验）。
    ///
    /// 幂等的判定标准是「同一幂等键 + 同样的业务内容」：
    /// 相同则返回原转账（成功），相同键但内容不同则是客户端误用，返回 409 冲突。
    /// 注意不比较 `id` 与 `created_at`，它们是服务端生成的。
    pub fn matches(&self, existing: &Transfer) -> bool {
        existing.from_account == self.from_account
            && existing.to_account == self.to_account
            && existing.amount_cents == self.amount_cents
    }
}

/// SSE 广播的账本事件（只序列化为 JSON，不从 JSON 反序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LedgerEvent {
    /// 事件 id（UUID）。
    pub event_id: String,
    /// 新建的转账记录。
    pub transfer: Transfer,
    /// 事件时间（UNIX 秒）。
    pub timestamp: Timestamp,
}

impl LedgerEvent {
    /// 为转账创建一个事件。
    pub fn new(transfer: Transfer) -> Self {
        Self {
            event_id: Uuid::new_v4().to_string(),
            transfer,
            timestamp: now_secs(),
        }
    }
}

/// 当前 UNIX 秒。
///
/// 注意这里没有用 `expect`/`unwrap`：系统时钟早于 UNIX_EPOCH 或超出 `i64` 范围时
/// 分别退化为 0 / `i64::MAX`，满足 workspace 的 `clippy::unwrap_used` 约束，
/// 也避免时间戳获取这种「非关键路径」把请求打挂。
pub fn now_secs() -> Timestamp {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
    .unwrap_or(i64::MAX)
}

/// 通用 id 校验：1..=64 个非空白字符。
///
/// `value.len()` 数的是 **UTF-8 字节数**而不是字符数，对中文等宽字符更严格；
/// 这里还排除了 `is_control()`（如 `\0`、`\n`），避免日志注入与协议串扰。
pub fn is_valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| !ch.is_whitespace() && !ch.is_control())
}
