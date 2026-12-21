main.rs 第19行，为什么是use calc:: 而不是 user Crate::
---------------------------------------------------------
你这里的 `user Crate::` 我理解是指 `use crate::`。

核心原因：**`src/lib.rs` 和 `src/main.rs` 是两个独立的 crate**。

在这个项目里：

- `projects/calc/src/lib.rs` 编译成 **library crate**，名字叫 `calc`
- `projects/calc/src/main.rs` 编译成 **binary crate**，也就是可执行程序

所以在 `projects/calc/src/main.rs:19` 写：

```rust
use calc::{format_number, functions, Output, Session};
```

这里的 `calc::` 指的是 **lib.rs 编译出来的库 crate**。

而如果写：

```rust
use crate::{format_number, functions, Output, Session};
```

这里的 `crate::` 在 `main.rs` 里指的是 **main.rs 自己这个 binary crate 的根**。它不会指向 `lib.rs`。`main.rs` 里并没有定义或重新导出 `Session`、`Output`、`format_number` 这些项，所以会找不到。

对比一下：

```rust
// main.rs 中
use calc::Session;   // ✅ 从 lib.rs 编译出的 calc 库里导入
use crate::Session;  // ❌ 从 main.rs 这个 crate 自己内部找
```

为什么 `calc::{...}` 能直接导入这些名字？因为 `lib.rs` 里做了重新导出：

```rust
pub use crate::eval::{functions, ...};
pub use crate::fmt::format_number;
pub use crate::session::{Output, Session};
```

位置在 `projects/calc/src/lib.rs:101` 到 `projects/calc/src/lib.rs:108`。

注意：在 `lib.rs` 里面写 `crate::session::Session` 是对的，因为那里的 `crate::` 指的是 library crate 的根，也就是 `lib.rs` 自己。但在 `main.rs` 里面，`crate::` 指的是 binary crate 的根，也就是 `main.rs` 自己。

一句话总结：

> `main.rs` 和 `lib.rs` 是两个不同的 crate。  
> `main.rs` 里要访问 `lib.rs` 编译出的库，要用库名 `calc::`，不能用 `crate::`。

----------------------------------------
在本例中，如果lib.rs和 main.rs中都可以用 use crate::ast 来引用 ast模块是吗

不是“默认都可以”。要分清楚 `crate::` 指向的是哪个 crate。

### 1. 在 `lib.rs` 里，可以用 `crate::ast`

因为 `lib.rs` 里声明了：

```rust
pub mod ast;
```

位置在 `projects/calc/src/lib.rs:75`。

所以在 `lib.rs` 里写：

```rust
use crate::ast::Expr;
```

是可以的。这里的 `crate::` 指的是 **library crate 的根**，也就是 `lib.rs` 自己。

---

### 2. 在当前的 `main.rs` 里，不可以直接用 `crate::ast`

当前 `main.rs` 没有声明：

```rust
mod ast;
```

所以这里：

```rust
use crate::ast::Expr;
```

会找不到。

原因是在 `main.rs` 里，`crate::` 指的是 **binary crate 的根**，也就是 `main.rs` 自己，而不是 `lib.rs`

也就是说：

```rust
// main.rs
crate::ast  // 意思是：main.rs 这个 crate 里的 ast 模块
```

但当前 `main.rs` 里没有这个模块。

---

### 3. 如果在 `main.rs` 里加 `mod ast;`，就可以用 `crate::ast`，但不是同一个东西

比如：

```rust
mod ast;

use crate::ast::Expr;
```

这时可以编译。

但注意：这会把 `src/ast.rs` **再编译进 binary crate 一份**。于是会有两个不同的 `ast::Expr`：

```rust
calc::ast::Expr    // 来自 lib.rs 编译出的 library crate
crate::ast::Expr   // 来自 main.rs 编译出的 binary crate
```

它们源码可能一样，但在 Rust 类型系统里是**两个不同类型**，不能混用。

---

### 4. 在 `main.rs` 里想引用 `lib.rs` 的 `ast`，应该写 `calc::ast`

正确写法是：

```rust
use calc::ast::Expr;
```

或者因为 `lib.rs` 已经做过重新导出：

```rust
pub use crate::ast::{BinaryOp, Expr, Stmt, UnaryOp};
```

所以在 `main.rs` 里也可以直接用：

```rust
use calc::Expr;
```

---

### 5. 如果非想在 `main.rs` 里也写 `crate::ast`，但希望它指向 library 里的 `ast`

可以在 `main.rs` 根目录重新导出：

```rust
pub use calc::ast;
```

之后在 `main.rs` 里就可以写：

```rust
use crate::ast::Expr;
```

这时的 `crate::ast` 指的是从 `calc` 库重新导出进来的那个 `ast`，不是重新编译的一份。

---

总结一句：

> `lib.rs` 里的 `crate::ast` 和 `main.rs` 里的 `crate::ast` 默认不是同一个 crate 根。  
> `main.rs` 要访问 `lib.rs` 的模块，通常用 `calc::ast`，不是 `crate::ast`。
----------------------------------------
那 session.rs中的use crate::ast::Stmt; 是什么意思

`session.rs` 里的：

```rust
use crate::ast::Stmt;
```

意思是：**从当前 crate 的根模块开始，找到 `ast` 模块里的 `Stmt` 类型，并把它引入 `session.rs` 的作用域。**

在本例中，`session.rs` 是 **library crate** 的一部分，不是 `main.rs` 那个 binary crate。

关系是这样的：

```rust
// projects/calc/src/lib.rs

pub mod ast;      // crate::ast
pub mod session;  // crate::session
```

所以：

```rust
// projects/calc/src/session.rs

use crate::ast::Stmt;
```

这里的 `crate::` 指的是 `lib.rs` 这个 crate 根，因此：

```rust
crate::ast::Stmt
```

等价于：

> lib.rs 这个库 crate 里的 `ast` 模块中的 `Stmt` 类型。

引入之后，下面就可以简写：

```rust
match parse(line)? {
    Stmt::Expr(expr) => { ... }
    Stmt::Assign { name, expr } => { ... }
}
```

否则就要写完整路径：

```rust
match parse(line)? {
    crate::ast::Stmt::Expr(expr) => { ... }
    crate::ast::Stmt::Assign { name, expr } => { ... }
}
```

关键区别是：

```rust
// session.rs 里
use crate::ast::Stmt; // ✅ crate 指的是 lib.rs 这个 library crate

// main.rs 里
use crate::ast::Stmt; // ❌ crate 指的是 main.rs 这个 binary crate
```

所以同一句 `crate::ast::Stmt`，放在 `session.rs` 里可以，放在当前 `main.rs` 里不可以，因为两个文件的 `crate::` 指向的根不同。
