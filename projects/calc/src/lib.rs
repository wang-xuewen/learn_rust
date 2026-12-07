// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
// Copyright (c) 2026 zongge —— 非商业使用免费；商业使用（含商业培训）须事先书面授权，见仓库根目录 LICENSE。

//! `calc` —— 一个命令行表达式计算器，也是 Rust 练手项目 #1。
//!
//! 数据流：
//!
//! ```text
//! &str ──词法分析(lexer)──▶ Vec<Token> ──语法分析(parser)──▶ AST ──求值(eval)──▶ f64
//! ```
//!
//! 每个阶段都返回 [`Result`]，错误统一收敛到 [`CalcError`]，库里没有 `unwrap` / `panic`。
//!
//! # 快速开始
//!
//! ```
//! use calc::{eval, Output, Session};
//!
//! // 1) 一次性求值
//! assert_eq!(eval("1 + 2 * (3 - 1)").unwrap(), 5.0);
//!
//! // 2) 带状态的会话：支持变量与 `ans`
//! let mut session = Session::new();
//! session.eval_line("x = 2 + 3").unwrap();
//! assert_eq!(session.eval_line("sqrt(x * 5)").unwrap(), Output::Value(5.0));
//! ```
//!
//! # 模块一览
//!
//! | 模块 | 职责 | 主要练习点 |
//! | --- | --- | --- |
//! | [`lexer`] | 字符流 → token | 生命周期 `&'a str`、迭代器、`Peekable` |
//! | [`token`] | token 定义 | 带数据的枚举、`Display` |
//! | [`parser`] | token → AST | 递归、优先级爬升、`Box` |
//! | [`ast`] | 语法树节点 | 递归数据结构、`Display` |
//! | [`eval`] | AST → `f64` | trait、函数指针、`HashMap`、`?` |
//! | [`session`] | 一行输入 → 结果 | 状态管理、枚举建模 |
//! | [`error`] | 统一错误类型 | `thiserror`、`Result` |
//! | [`fmt`] | 结果格式化 | `String` 处理 |

// 单元测试里为了方便可以使用 unwrap / expect / panic，库代码仍然禁止
// Rust 的条件编译属性，作用是：仅在编译测试代码时，才允许使用 panic!、unwrap() 和 expect()，
// 这里的“允许使用”指的是让 Clippy 不把这些调用当作违规来报告
// 而在正常的库代码中，这些操作仍然会被 Clippy 拦截并报错
// 只是在测试代码里豁免了这些规则
// 如果没有这行条件编译：
// 当你提交代码触发 CI 时，Clippy 带着 --all-targets 扫描了你的测试代码，
// 发现里面用了 unwrap()，就会直接报错拦截，导致 CI 失败。

// 这个条件编译的开关会在编译代码时临时保存在内存，后续clippy检查时会用到，
// 如果检查结束后，不会再管这些标记，会把正式的代码写入编译后的最终文件
// 这句代码的真实作用是：当你在项目中运行 cargo clippy（尤其是带上 --all-targets 以包含测试代码）时，
// 让 Clippy 在检查测试目标（cfg(test)）时，放行 panic、unwrap_used、expect_used 这几个 lint。

// 为什么放在 lib.rs 而不是每个文件？
// 关键在于 #! 这个符号。在 Rust 中，属性分为两种：
// #[...]（外部属性）：只作用于紧跟其后的那一个项（比如一个函数、一个结构体）。
// #![...]（内部属性）：作用于包含它的整个作用域（通常是整个 crate 或整个模块）。
// 你给出的代码以 #![ 开头，这意味着它是对整个 crate 生效的全局设置。lib.rs 是库 crate 的根模块，
// 把内部属性写在根模块顶部，它的作用域就自然延伸到了该 crate 下的所有子模块和文件。因此，不需要在每个文件里重复写。

#![cfg_attr(test, allow(clippy::panic, clippy::unwrap_used, clippy::expect_used))]


// 声明一个名为 ast 的公开模块，并让编译器去加载对应的模块文件。
// 编译器会去查找对应的源文件来填充这个模块的内容。
// 如果不加 pub，ast 模块只在 crate 内部可见。
// 编译器如何找文件
// 对于 src/lib.rs 里的 pub mod ast;，Rust 会按以下顺序找：
// src/ast.rs
// src/ast/mod.rs
// 两者选其一即可，不能同时存在（否则报错）。如果 ast 还有子模块，通常用 src/ast/mod.rs 作为入口，
// 子模块放在 src/ast/ 目录下；或者用 src/ast.rs 作为入口，子模块放在 src/ast/ 目录下（Rust 2018+ 支持这种布局）。

pub mod ast;
pub mod error;
pub mod eval;
pub mod fmt;
pub mod lexer;
pub mod parser;
pub mod session;
pub mod token;

// 容易混淆的是 use。pub mod ast; 是定义/声明模块并把文件内容挂进来；而 use crate::ast::Node; 
// 只是把某个项引入当前作用域，不创建模块。模块树是由 mod 声明构建的，lib.rs 作为 crate 根，
// 它的 mod 声明决定了整个库的模块结构。

// 把 crate::ast 模块中的 BinaryOp、Expr、Stmt、UnaryOp 以公开方式重新导出到 crate 根，
// 使它们在 lib.rs 内部可直接用短名访问，同时对外暴露为 your_crate::Expr 等便捷路径。
// 因为lib.rs的作用域是crate（恰巧是根）
// 它不改变原路径。your_crate::ast::Expr 依然可用（前提是 ast 模块和 Expr 本身都是 pub）。
// 如果 Expr 在 ast 里不是 pub，pub use 会报错（不能 re-export 私有项）。
// 所以这行能成立，说明这几个项在 ast 里是 pub 的。
// 常见用途：这是 Rust 库设计里很常见的“扁平化 API”手法——内部用 ast::Expr 组织代码，
// 对外提供 your_crate::Expr 这种更短的路径，方便使用者。
// lib.rs是默认的根范围模块，其他同级的，比如ast.rs模块的范围只是他自己
// 可以把 Rust 的模块系统想成一棵树，lib.rs 是这棵树的根节点，其他文件是挂在根下面的子节点。

// 举例：lib.rs中写pub use crate::session::{Output, Session};，有俩个作用，
// 一个是外部crate可以用当前crate名::Session的方式引用session,同时lib.rs中可以直接使用Session
pub use crate::ast::{BinaryOp, Expr, Stmt, UnaryOp};
pub use crate::error::CalcError;
pub use crate::eval::{functions, lookup_function, Arity, Context, Evaluate, Function, ANS};
pub use crate::fmt::format_number;
pub use crate::lexer::{tokenize, Lexer};
pub use crate::parser::{parse, Parser};
pub use crate::session::{Output, Session};
pub use crate::token::{Token, TokenKind};

// 同时有 lib.rs 和 main.rs（混合 crate）
// 这是最容易混淆的情况。Cargo 会把它们当成两个独立的 crate：
// src/lib.rs 编译成 library crate（crate 名通常是包名）；
// src/main.rs 编译成 binary crate（可执行文件）。
// 它们是两个 crate，各自有自己的 crate root。所以：
// main.rs 是 binary crate 的根，crate:: 在 main.rs 里指 binary crate，不是 library；
// lib.rs 是 library crate 的根，crate:: 在库代码里指 library；
// main.rs 默认不能直接用 crate::ast::Expr 去访问库里的 ast，因为那是另一个 crate。
// 要访问库，得写 use 包名::ast::Expr;（包名在 Cargo.toml 里定义，- 会转成 _）。
// 或者如果库根做了 pub use crate::ast::Expr;，就写 use 包名::Expr;。
// 换句话说：main.rs 的 crate:: 和 lib.rs 的 crate:: 是两个不同的根，不共享模块树。
// main.rs 里写 mod ast; 会再加载一份 ast.rs 到 binary crate 里，和库里的那份是两份独立编译的模块（类型也不相等），
// 通常不是想要的效果，混合 crate 一般避免在 main.rs 里重复 mod 库已有的模块。

/// 便捷函数：用空上下文一次性求值一个表达式。
///
/// # Errors
///
/// 词法 / 语法 / 求值错误，或输入为空时返回 [`CalcError`]。
///
/// # 例子
///
/// ```
/// use calc::eval;
///
/// assert_eq!(eval("(1 + 2) * 3").unwrap(), 9.0);
/// assert!(eval("1 / 0").is_err());
/// ```
pub fn eval(input: &str) -> Result<f64, CalcError> {
    let mut session = Session::new();
    match session.eval_line(input)? {
        Output::Value(value) => Ok(value),
        Output::Assignment { value, .. } => Ok(value),
        Output::Nothing => Err(CalcError::EmptyExpression),
    }
}
