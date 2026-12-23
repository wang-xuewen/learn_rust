//! 自定义声明宏（`macro_rules!`）。
//!
//! 这是 kvs 项目没有覆盖的 Rust 元编程基础：宏在**编译期展开**，
//! 用来消除跨模块重复的「校验 + 提前返回」样板代码。
//!
//! 与函数相比，宏能搞定两件函数做不到的事：
//! 1. 在调用点执行 `return` / `?`（改变控制流）；
//! 2. 接受任意格式字符串与可变参数（`format!` 风格的 `$($msg:tt)+`）。

/// 条件不成立时立刻返回 `AppError::Validation`。
///
/// 使用前提：所在函数返回 `Result<_, AppError>`（或能转换的类型）。
///
/// 宏展开的三个关键点：
/// - `return` 写在**调用点**所在的函数里（宏不是函数，不会创建新的栈帧或返回作用域）；
/// - `$crate` 是「定义该宏的 crate」的路径，即使调用方没有 `use ledger` 也能正确解析，
///   这是编写可导出宏时避免路径污染的标准做法；
/// - `$($msg:tt)+` 捕获任意 token 树并原样交给 `format!`，所以支持 `"余额 {n} 不足"` 这类插值。
///
/// ```
/// use ledger::error::AppError;
///
/// fn check(value: i64) -> Result<(), AppError> {
///     ledger::validate!(value > 0, "值必须为正，实际 {value}");
///     Ok(())
/// }
///
/// assert!(check(-1).is_err());
/// assert!(check(1).is_ok());
/// ```
#[macro_export]
macro_rules! validate {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err($crate::error::AppError::Validation(format!($($msg)+)));
        }
    };
}

/// 用 `format!` 语法构造 `AppError::Validation`，常用于辅助函数里。
///
/// 与 `validate!` 的区别：这个宏**返回一个错误值而不 `return`**，
/// 适合放进 `ok_or_else(|| validation_error!(...))` 这类需要表达式的场合。
#[macro_export]
macro_rules! validation_error {
    ($($msg:tt)+) => {
        $crate::error::AppError::Validation(format!($($msg)+))
    };
}
