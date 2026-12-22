//! 命令枚举与参数校验。
//!
//! `Command<'a>` 持有 `Cow<'a, str>`：解析路径上直接借用 [`Resp`](crate::protocol::Resp)
//! 中的 `&'a [u8]`（零拷贝），只有当响应由程序自己构造（owned `Resp`）时才转出 `String`。
//!
//! ## 为什么不是 `&'a str`
//!
//! `TryFrom<Resp<'a>>` 拿到的是**拥有** `Vec<Resp<'a>>`，用 `split_first()` 得到的引用
//! 生命周期绑定在局部 `Vec` 上，无法放进出参为 `'a` 的 `Command<'a>`。把 `Cow` 的
//! 所有权从 `Vec` 中「移动」出来，才同时满足零拷贝与生命周期正确。

use std::borrow::Cow;

use crate::protocol::Resp;

/// 命令解析/校验错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// 顶层值不是 RESP 数组。
    #[error("期望 RESP 数组，收到其他类型")]
    ExpectedArray,
    /// 参数不是可转为文本的类型。
    #[error("命令 {command} 的参数不是字符串")]
    ExpectedString {
        /// 命令名。
        command: &'static str,
    },
    /// 未知命令。
    #[error("未知命令: {0}")]
    UnknownCommand(String),
    /// 参数个数不对（`expected` 与 `got` 均包含命令名本身）。
    #[error("命令 {command} 参数个数错误：期望 {expected}，实际 {got}")]
    WrongArity {
        /// 命令名。
        command: &'static str,
        /// 期望的个数描述。
        expected: String,
        /// 实际个数。
        got: usize,
    },
    /// 参数不是合法 UTF-8。
    #[error("命令 {command} 的参数不是合法 UTF-8")]
    InvalidUtf8 {
        /// 命令名。
        command: &'static str,
    },
    /// `SET` 不支持的可选参数。
    #[error("SET 仅支持 EX <秒数> 选项")]
    UnsupportedOption,
    /// 过期时间不是合法非负整数。
    #[error("非法的过期时间: {0}")]
    InvalidTtl(String),
}

/// 客户端命令；生命周期 `'a` 与请求缓冲区绑定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command<'a> {
    /// 探活，返回 `+PONG`。
    Ping,
    /// 读取一个 key。
    Get {
        /// 键。
        key: Cow<'a, str>,
    },
    /// 写入一个 key，可选 TTL（秒）。
    Set {
        /// 键。
        key: Cow<'a, str>,
        /// 值。
        value: Cow<'a, str>,
        /// 过期时间（秒）。
        ttl_secs: Option<u64>,
    },
    /// 删除一个或多个 key。
    Del {
        /// 键列表。
        keys: Vec<Cow<'a, str>>,
    },
    /// 判断 key 是否存在（未过期）。
    Exists {
        /// 键。
        key: Cow<'a, str>,
    },
    /// 整数自增，若不存在则视为 0。
    Incr {
        /// 键。
        key: Cow<'a, str>,
    },
    /// 查询剩余 TTL（秒）。
    Ttl {
        /// 键。
        key: Cow<'a, str>,
    },
    /// 按通配符 `*` / `?` 匹配键。
    Keys {
        /// 匹配模式。
        pattern: Cow<'a, str>,
    },
    /// 清空所有数据。
    FlushDb,
    /// 返回服务统计信息。
    Info,
    /// 关闭服务。
    Shutdown,
}

impl<'a> TryFrom<Resp<'a>> for Command<'a> {
    type Error = CommandError;

    fn try_from(resp: Resp<'a>) -> Result<Self, Self::Error> {
        // 客户端命令一定是一个 RESP 数组，形如 ["SET", "k", "v"]。
        let Resp::Array(items) = resp else {
            return Err(CommandError::ExpectedArray);
        };
        // total 是「含命令名在内」的 token 总数，例如 SET k v 是 3。
        let total = items.len();
        // 关键：用 into_iter() 消费 Vec，把每个 Resp<'a> 的所有权取出来。
        // 若改用 items.split_first() 拿到引用，其生命周期绑定在局部 Vec 上，
        // 无法存进返回类型 Command<'a>（编译报 E0515 悬垂引用）。
        let mut iter = items.into_iter();
        let Some(raw_name) = iter.next() else {
            return Err(CommandError::UnknownCommand(String::new()));
        };

        // 命令名单独转成 owned String：这里分配一次小字符串是值得的，
        // 因为下一步要统一大小写；它只在 match 期间存在，不影响后面参数的 'a 生命周期。
        let name = match raw_name {
            Resp::Simple(s) | Resp::Error(s) => s.into_owned(),
            Resp::Bulk(b) => {
                // 命令名非法 UTF-8 时转成一个占位串，最终落入 UnknownCommand 分支。
                String::from_utf8(b.into_owned()).unwrap_or_else(|_| "<invalid-utf8>".to_owned())
            }
            _ => {
                return Err(CommandError::ExpectedString {
                    command: "<command>",
                })
            }
        };

        // to_ascii_uppercase 实现大小写不敏感的命令名（"set"、"SET"、"Set" 等价）；
        // as_str() 借用这个临时 String，仅在 match 表达式内有效，不逃逸到 Command<'a>。
        match name.to_ascii_uppercase().as_str() {
            "PING" => {
                check_arity("PING", total, 1, 1)?;
                Ok(Command::Ping)
            }
            "GET" => {
                check_arity("GET", total, 2, 2)?;
                Ok(Command::Get {
                    key: take_text(&mut iter, "GET")?,
                })
            }
            "SET" => {
                // SET 有两种合法形态：SET k v（3 个 token）或 SET k v EX 5（5 个 token）。
                if total != 3 && total != 5 {
                    return Err(CommandError::WrongArity {
                        command: "SET",
                        expected: "3 或 5".to_owned(),
                        got: total,
                    });
                }
                let key = take_text(&mut iter, "SET")?;
                let value = take_text(&mut iter, "SET")?;
                // 只有 5 个 token 时才有 EX 选项，按协议顺序依次取出选项名和秒数。
                let ttl_secs = if total == 5 {
                    let option = take_text(&mut iter, "SET")?;
                    if !option.eq_ignore_ascii_case("EX") {
                        return Err(CommandError::UnsupportedOption);
                    }
                    let raw = take_text(&mut iter, "SET")?;
                    let secs = raw
                        .parse::<u64>()
                        .map_err(|_| CommandError::InvalidTtl(raw.into_owned()))?;
                    Some(secs)
                } else {
                    None
                };
                Ok(Command::Set {
                    key,
                    value,
                    ttl_secs,
                })
            }
            "DEL" => {
                if total < 2 {
                    return Err(CommandError::WrongArity {
                        command: "DEL",
                        expected: "至少 2".to_owned(),
                        got: total,
                    });
                }
                // 迭代器惯用法：map 把每个 Resp 转为 Result<Cow<str>>，
                // collect::<Result<Vec<_>, _>>() 遇到第一个 Err 就短路返回，
                // 否则收集所有成功项，全程无需手写循环和临时 Vec。
                let keys = iter
                    .map(|resp| into_text(resp, "DEL"))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Command::Del { keys })
            }
            "EXISTS" => {
                check_arity("EXISTS", total, 2, 2)?;
                Ok(Command::Exists {
                    key: take_text(&mut iter, "EXISTS")?,
                })
            }
            "INCR" => {
                check_arity("INCR", total, 2, 2)?;
                Ok(Command::Incr {
                    key: take_text(&mut iter, "INCR")?,
                })
            }
            "TTL" => {
                check_arity("TTL", total, 2, 2)?;
                Ok(Command::Ttl {
                    key: take_text(&mut iter, "TTL")?,
                })
            }
            "KEYS" => {
                check_arity("KEYS", total, 2, 2)?;
                Ok(Command::Keys {
                    pattern: take_text(&mut iter, "KEYS")?,
                })
            }
            "FLUSHDB" => {
                check_arity("FLUSHDB", total, 1, 1)?;
                Ok(Command::FlushDb)
            }
            "INFO" => {
                check_arity("INFO", total, 1, 1)?;
                Ok(Command::Info)
            }
            "SHUTDOWN" => {
                check_arity("SHUTDOWN", total, 1, 1)?;
                Ok(Command::Shutdown)
            }
            _ => Err(CommandError::UnknownCommand(name)),
        }
    }
}

/// 从迭代器取出下一个参数并转为文本。
///
/// 泛型约束 `I: Iterator<Item = Resp<'a>>` 把迭代器的元素生命周期与返回值 `Cow<'a, str>`
/// 关联起来：从 `items.into_iter()` 取出的 `Resp<'a>` 里能借出活到 `'a` 的文本。
fn take_text<'a, I>(args: &mut I, command: &'static str) -> Result<Cow<'a, str>, CommandError>
where
    I: Iterator<Item = Resp<'a>>,
{
    match args.next() {
        Some(resp) => into_text(resp, command),
        // 正常情况下 arity 已先校验过；这里兜底，避免任何 unwrap。
        None => Err(CommandError::ExpectedString { command }),
    }
}

/// 消费一个 `Resp` 并借出其文本（Borrowed 变体零拷贝）。
///
/// 分两条路径处理 `Cow`，因为 `from_utf8` 对 `&[u8]` 和 `Vec<u8>` 的返回类型不同：
/// - `Borrowed(bytes)`：校验后仍返回 `Cow::Borrowed(&'a str)`，零分配；
/// - `Owned(bytes)`：校验后返回 `Cow::Owned(String)`，把已有缓冲转成 String，不重复拷贝。
fn into_text<'a>(resp: Resp<'a>, command: &'static str) -> Result<Cow<'a, str>, CommandError> {
    match resp {
        Resp::Simple(s) | Resp::Error(s) => Ok(s),
        Resp::Bulk(Cow::Borrowed(bytes)) => Ok(Cow::Borrowed(
            std::str::from_utf8(bytes).map_err(|_| CommandError::InvalidUtf8 { command })?,
        )),
        Resp::Bulk(Cow::Owned(bytes)) => Ok(Cow::Owned(
            String::from_utf8(bytes).map_err(|_| CommandError::InvalidUtf8 { command })?,
        )),
        // 整数/Nil/数组不能当字符串参数用（例如 "GET :42" 是非法的）。
        Resp::Integer(_) | Resp::Nil | Resp::Array(_) => {
            Err(CommandError::ExpectedString { command })
        }
    }
}

/// 校验参数总数 `got`（含命令名）是否落在闭区间 `[min, max]` 内。
fn check_arity(
    command: &'static str,
    got: usize,
    min: usize,
    max: usize,
) -> Result<(), CommandError> {
    // 用 RangeInclusive::contains 而不是 got >= min && got <= max，更贴近意图。
    if (min..=max).contains(&got) {
        Ok(())
    } else {
        let expected = if min == max {
            min.to_string()
        } else {
            format!("{min}..={max}")
        };
        Err(CommandError::WrongArity {
            command,
            expected,
            got,
        })
    }
}
