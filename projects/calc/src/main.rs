// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
// Copyright (c) 2026 zongge —— 非商业使用免费；商业使用（含商业培训）须事先书面授权，见仓库根目录 LICENSE。

//! `calc` 的命令行入口。
//!
//! 三种使用方式：
//!
//! 1. `calc '1 + 2 * 3'` —— 一次求值后退出；
//! 2. `calc` —— 交互式 REPL（终端里）；
//! 3. `printf '1+1\n2*3\n' | calc` —— 非终端时自动按行批量计算。
//!
//! 退出码：`0` 成功，`1` 求值失败，`2` 命令行用法错误。

use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;

// 能这么写，是因为lib.rs中已经重新导出了。
// lib.rs是一个独立的另外的crate,详细说明请看lib.rs中的注释
// 为什么这里是calc:: 而不是Crate::
// 核心原因：src/lib.rs 和 src/main.rs 是两个独立的 crate
// 这里的 calc:: 指的是 lib.rs 编译出来的库 crate
// lib.rs中 crate:: 指的是 library crate 的根，也就是 lib.rs 自己
// 在 main.rs 里面，crate:: 指的是 binary crate 的根，也就是 main.rs 自己
use calc::{format_number, functions, Output, Session};

// env! 是 Rust 的一个内置宏，它的作用是在编译期（而不是运行期）读取环境变量，
// 并把它的值直接硬编码（替换）到你的代码里。
// 环境变量主要有以下几个来源：
// 1. Cargo 读取 Cargo.toml，提取元数据
//    注意：Cargo 只会把 Cargo.toml 中特定的、预先定义好的字段暴露为 CARGO_PKG_* 环境变量，
//    而不是把整个文件里你写的所有键都一股脑塞进去。
// 2. Cargo 注入环境变量并调用 rustc。比如：CARGO_PKG_VERSION="0.1.0" CARGO_PKG_NAME="calc" rustc src/main.rs
// 3. 来自 Cargo 运行上下文的信息。比如：CARGO_MANIFEST_DIR - 你的 Cargo.toml 所在的绝对路径等
// 4. 来自 build.rs 的注入。如果你的项目有 build.rs（构建脚本），它可以在编译前运行，
//    并通过 println!("cargo:rustc-env=MY_VAR=123"); 强行给编译器注入自定义的环境变量。
//    这时候你用 env!("MY_VAR") 也能读到 123，这和 Cargo.toml 更是毫无关系。

// 举例：当 Cargo 编译你的代码时，看到 [package] 下的 name = "calc"，
// 它就会自动生成一个环境变量 CARGO_PKG_NAME="calc" 传给编译器。
const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
calc —— 命令行表达式计算器

用法:
  calc <表达式>            计算表达式并打印结果
  calc                     交互式 REPL（终端中）
  calc -i, --interactive   强制进入交互式 REPL
  command | calc           从标准输入逐行批量计算（管道场景自动生效）

选项:
  -h, --help               显示帮助
  -V, --version            显示版本

例子:
  calc '1 + 2 * 3'                 -> 7
  calc 'sqrt(pow(3, 2) + 4 ^ 2)'   -> 5
  echo 'x = 10\nx ^ 2' | calc      -> 10 / 100
";

const REPL_HELP: &str = "\
命令:
  :help  :h  ?        显示本帮助
  :vars               列出当前变量
  :funcs              列出内置函数
  :quit  :q  :exit    退出（也可按 Ctrl-D）

语法:
  数字       42   3.14   1e6   .5
  运算符     +  -  *  /  %  ^        （^ 是幂运算，右结合）
  一元       -x   +x
  括号       ( )
  变量       x = 1 + 2              赋值后可在后续行使用
  常量       pi   e   tau
  上次结果   ans
  函数       sqrt(2)  pow(2, 10)  max(1, 9, 3)
  注释       以 # 开头的行会被忽略
";

fn main() -> ExitCode {
    match run() {
        // ok中为什么有个括号
        // 因为run()返回一个result,定义是：
        // enum Result<T, E> {
        //     Ok(T),
        //     Err(E),
        // }
        // Ok 变体需要一个类型参数 T。当 run() 成功时不需要返回任何有用数据，
        // 但我们仍然得给 T 填一个类型——这时就用单元类型 ()，表示"没有有意义的值"。
        // 严格说，() 的官方名称是单元类型（unit type），不是"空元组"。
        // 虽然它在语法上长得像元组，但两者在 Rust 里是区分开的。
        // 而 () 是零元组，Rust 专门给它一个名字叫 unit type，并且它是唯一一个"零元组"的特例
        // 从类型系统角度，它的正式称谓和语义角色是"单元类型"，代表"无信息的值"。
        // 语法形态上：() 是零元组，你也可以口语叫它"空元组"；
        // 正式术语和语义上：它是单元类型。
        // 所以严格来说，它是单元类型，"空元组"只是对它形态的通俗描述，不是 Rust 的正式叫法。
        Ok(()) => ExitCode::SUCCESS,
        Err(code) => ExitCode::from(code),
    }
}

// 为什么用run()函数，而不是把逻辑写在main()里？
// 这样做的好处：
// 1.资源能正常释放	函数返回时，局部变量的 Drop 会正常执行，文件、锁、连接都能清理。
// 2.可测试	你可以直接调用 run() 并断言它返回 Ok 还是 Err(2)，不会杀掉测试进程。
// 3.控制流清晰	所有错误出口都通过返回值体现，一眼能看出程序可能以哪些码退出。
// 4.职责单一	run() 只负责业务逻辑，main 只负责“把结果翻译成进程退出码”。
// 5.可复用	run() 可以被别的代码当普通函数调用，不绑死在“进程入口”这个角色上。

/// 程序主体：把「退出码」显式建模成 `Result<(), u8>`，避免到处 `process::exit`。
fn run() -> Result<(), u8> {
    let mut interactive = false;
    let mut expr_parts: Vec<String> = Vec::new();

    // 直接消费 args 迭代器，避免无谓的 clone
    // std::env::args() 的第一个元素永远是程序自身的路径/名字，而不是用户传入的参数
    for arg in std::env::args().skip(1) {
        // match 的匹配是按顺序的
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}"); // print! 输出到标准输出（stdout）
                return Ok(());
            }
            "-V" | "--version" => {
                println!("calc {VERSION}");
                return Ok(());
            }
            // let 是用来声明新变量的，而这里 interactive 已经存在了，只是在赋值
            "-i" | "--interactive" => interactive = true,
            // other:一个绑定变量，把当前匹配的值绑定到 other 上（相当于 _ 的具名版本）
            // if ... 守卫条件，只有条件为 true 时才走这个分支
            // 为什么要有 other != "-" ：单独的 - 在命令行里是一个约定俗成的特殊值，
            //     通常表示“标准输入/标准输出”，而不是一个选项
            // 这个变量只在守卫条件和该分支的代码块内有效，出了这个分支就不存在
            other if other.starts_with('-') && other != "-" => {
                eprintln!("未知选项: {other}\n"); // eprintln！输出到标准错误（stderr）
                eprint!("{USAGE}");
                return Err(2);
            }
            _ => expr_parts.push(arg),
        }
    }

    let mut session = Session::new();

    // 1) 命令行直接给了表达式：算完就走
    if !expr_parts.is_empty() {
        let line = expr_parts.join(" ");

        return match session.eval_line(&line) {
            Ok(output) => {
                print_output(&output);
                Ok(())
            }
            Err(err) => {
                eprintln!("错误: {err}");
                Err(1)
            }
        };
    }

    // 2) 终端（或显式 -i）：交互式 REPL
    // is_terminal: 判断标准输入（stdin）当前是否连接着一个交互式终端（TTY）。
    // 如果连着终端，它就返回 true；如果是被管道或文件重定向了，就返回 false
    // 典型用途：区分“手动输入”和“管道输入”
    if interactive || io::stdin().is_terminal() {
        // map_err: Result 上的一个方法，作用是：当 Result 是 Err 时，
        // 把错误值用闭包转换成另一种类型；如果是 Ok，则原样透传。
        // map_err 把 Err 里原来装的值，替换成闭包返回的新值。
        return repl(&mut session).map_err(|err| {
            eprintln!("读取输入失败: {err}");
            1
        });
    }

    // 3) 管道：逐行批量计算
    batch(&mut session)
}

/// 交互式循环。
fn repl(session: &mut Session) -> io::Result<()> {
    println!("calc {VERSION} —— 输入表达式，:help 查看帮助，:quit 退出");

    let mut input = String::new();
    loop {
        print!("> ");
        // REPL 里必须手动 flush，否则提示符可能不显示
        io::stdout().flush()?;

        input.clear();
        let read = io::stdin().read_line(&mut input)?;
        // 在 Rust 中，当你在终端按下 Ctrl-D（表示 EOF，即输入流结束）后，read_line 返回的 read 值确实是 0。
        if read == 0 {
            // EOF（Ctrl-D），友好地退出
            println!();
            break;
        }

        // read_line 是从标准输入流 stdin 读取内容
        // print!("> ") 是写到标准输出流 stdout，只负责显示提示符，不会进入 stdin。
        // 所以 line中不会包含 > 这个符号
        let line = input.trim();
        match line {
            "" => continue,
            ":q" | ":quit" | ":exit" => break,
            ":h" | ":help" | "?" => print!("{REPL_HELP}"),
            ":vars" => print_vars(session), // `:vars`：按名字排序打印变量（HashMap 本身无序，展示时需要排序）。
            ":funcs" => print_funcs(),      // `:funcs`：列出内置函数及其说明。
            _ => match session.eval_line(line) {
                Ok(output) => print_output(&output),
                Err(err) => eprintln!("错误: {err}"),
            },
        }
    }
    Ok(())
}

/// 批量模式：逐行读取 stdin 并计算，遇到错误继续（最后返回非零退出码）。
fn batch(session: &mut Session) -> Result<(), u8> {
    let mut failed = false;
    // 为什么用lock
    // .lock() 的作用是获取标准输入流（Stdin）的独占访问权
    // .lines() 返回的是一个迭代器，它的本质是：每次 next() 时才去底层缓冲区读一行。
    // 也就是说，读取动作分散在多次 next() 调用里，跨越了迭代器的整个生命周期，而不是集中在一次方法调用中
    // 性能考量：如果在循环中逐行读取，显式加锁一次比每次调用都隐式加锁更高效，避免了反复争抢锁的开销

    // 从 Rust 1.62 开始，Stdin 自身提供了一个 lines() 方法。它的内部实现是 self.lock().lines()，
    // 也就是帮你隐式完成了加锁，并返回一个持有锁的迭代器。
    // 所以 io::stdin().lines() 和 io::stdin().lock().lines() 在功能上是等价的，前者只是更简短
    for line in io::stdin().lock().lines() {
        match line {
            Ok(line) => match session.eval_line(&line) {
                Ok(output) => print_output(&output),
                Err(err) => {
                    eprintln!("错误: {err}");
                    failed = true;
                }
            },
            Err(err) => {
                eprintln!("读取输入失败: {err}");
                return Err(1);
            }
        }
    }
    if failed {
        Err(1)
    } else {
        Ok(())
    }
}

/// 统一的结果打印逻辑：CLI 与 REPL 共用。
fn print_output(output: &Output) {
    match output {
        Output::Value(value) => println!("{}", format_number(*value)),
        Output::Assignment { name, value } => println!("{name} = {}", format_number(*value)),
        Output::Nothing => {}
    }
}

/// `:vars`：按名字排序打印变量（HashMap 本身无序，展示时需要排序）。
fn print_vars(session: &Session) {
    // Vec<_> 告诉 collect 收集成 Vec，元素类型 _ 由迭代器元素自动推断，即 (&str, T)。最终得到 Vec<(&str, T)>。
    let mut vars: Vec<_> = session
        .context()
        .vars()
        .iter() // 迭代器：产出 (&String, &T) ，官方库中定义，只要你调用 iter()，拿到的就是一对引用，而不是所有权值
        .map(|(name, value)| (name.as_str(), *value)) // map 是惰性的。它只定义“怎么转换”，并不立刻执行。真正执行发生在下游消费迭代器时
        .collect(); // 把每个元素依次取出、转换，然后放进目标容器。消费者：驱动执行，收集成 Vec<(&str,T)>
    vars.sort_by(|a, b| a.0.cmp(b.0));

    if vars.is_empty() {
        println!("（暂无变量）");
        return;
    }
    for (name, value) in vars {
        println!("{name} = {}", format_number(value));
    }
}

/// `:funcs`：列出内置函数及其说明。
fn print_funcs() {
    for func in functions() {
        // 按左对齐、宽度 7 个字符打印 func.name，然后打印 func.help
        println!("{:<7} {}", func.name, func.help);
    }
}
