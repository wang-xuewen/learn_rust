//! 自研 RESP 风格协议：零拷贝解析与编码。
//!
//! 支持的类型（与 Redis RESP2 子集兼容）：
//!
//! | 类型 | 线上格式 | Rust 表示 |
//! | --- | --- | --- |
//! | Simple String | `+OK\r\n` | `Resp::Simple(Cow<'a, str>)` |
//! | Error | `-ERR bad\r\n` | `Resp::Error(Cow<'a, str>)` |
//! | Integer | `:42\r\n` | `Resp::Integer(i64)` |
//! | Bulk String | `$5\r\nhello\r\n` | `Resp::Bulk(Cow<'a, [u8]>)` |
//! | Null | `$-1\r\n` / `*-1\r\n` | `Resp::Nil` |
//! | Array | `*2\r\n...` | `Resp::Array(Vec<Resp<'a>>)` |
//!
//! ## 为什么用 `Cow<'a, _>` 而不是 `Vec<u8>` 或 `&'a [u8]`
//!
//! 解析路径上所有数据都只是 `&'a [u8]` 的借用切片（**零拷贝**），但构造响应时
//! 需要把动态生成的 `String` / `Vec<u8>` 塞进同一个 `Resp` 类型。`Cow` 让同一个
//! 枚举同时表达「借来的」与「自己的」，且只在真正需要时才分配堆内存。
//!
//! ## 为什么 `parse` 返回 `Option`
//!
//! TCP 是字节流，一次 `read` 可能只读到半个帧，也可能一次读到多个帧。
//! `Ok(None)` 表示「缓冲不完整，请继续读」，`Ok(Some((resp, consumed)))`
//! 表示解析出一个完整值并告知消费了多少字节，调用方据此支持**流水线**。

use std::borrow::Cow;
use std::io::Write;

/// 单行最大长度（防止恶意客户端发送无 CRLF 的超长行耗尽内存）。
pub const MAX_LINE: usize = 64 * 1024;
/// 单个 bulk 字符串最大长度。
pub const MAX_BULK: usize = 8 * 1024 * 1024;
/// 数组最大嵌套深度（防止递归解析栈溢出）。
pub const MAX_DEPTH: usize = 16;
/// 单个数组最多元素个数。
pub const MAX_ARRAY_LEN: usize = 1024;

/// 协议解析与编码错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    /// 一行超过 [`MAX_LINE`]。
    #[error("行过长（上限 {limit} 字节）")]
    LineTooLong {
        /// 允许的字节上限。
        limit: usize,
    },
    /// 行内含非法字符（如裸 CR/LF）或格式不对。
    #[error("非法行: {0}")]
    InvalidLine(&'static str),
    /// 长度字段无法解析或超出范围。
    #[error("非法长度: {0}")]
    InvalidLength(&'static str),
    /// bulk 字符串缺少结尾 CRLF。
    #[error("批量字符串缺少结尾 CRLF")]
    MissingBulkCrLf,
    /// bulk 字符串超过 [`MAX_BULK`]。
    #[error("批量字符串超过上限 {0} 字节")]
    BulkTooLarge(usize),
    /// 数组元素个数超过 [`MAX_ARRAY_LEN`]。
    #[error("数组元素超过上限 {0}")]
    ArrayTooLarge(usize),
    /// 嵌套深度超过 [`MAX_DEPTH`]。
    #[error("嵌套深度超过上限 {0}")]
    DepthLimit(usize),
    /// Simple / Error 行不是合法 UTF-8。
    #[error("非法 UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    /// Integer 行不是合法整数。
    #[error("非法整数: {0}")]
    InvalidInteger(#[from] std::num::ParseIntError),
}

/// 一个 RESP 值；生命周期 `'a` 只绑定在输入缓冲区上。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resp<'a> {
    /// `+` 开头的简单字符串。
    Simple(Cow<'a, str>),
    /// `-` 开头的错误消息。
    Error(Cow<'a, str>),
    /// `:` 开头的整数。
    Integer(i64),
    /// `$` 开头的二进制安全批量字符串。
    Bulk(Cow<'a, [u8]>),
    /// `$-1` 或 `*-1` 表示空值。
    Nil,
    /// `*` 开头的数组。
    Array(Vec<Resp<'a>>),
}

impl<'a> Resp<'a> {
    // 下面这组构造器都返回 `Resp<'static>`：它们产生的是响应（要发回客户端），
    // 内容由程序自己拥有，所以生命周期是 `'static`，与请求缓冲区 `'a` 无关。
    // `impl Into<String>` / `impl Into<Vec<u8>>` 让调用方既能传字面量也能传 String。

    /// 构造成功响应 `+OK`。
    pub fn ok() -> Resp<'static> {
        // "OK" 是编译期字面量，借用它即可，连堆分配都省了。
        Resp::Simple(Cow::Borrowed("OK"))
    }

    /// 构造错误响应，把消息中的 CR/LF 替换为空格以防协议注入。
    pub fn err(message: impl Into<String>) -> Resp<'static> {
        // 关键安全点：Simple/Error 行内不允许裸 CR/LF。若直接把 `message` 写入，
        // 消息里的 "\r\n" 会被客户端当成帧边界，从而伪造出额外响应（协议注入）。
        let sanitized = message.into().replace(['\r', '\n'], " ");
        Resp::Error(Cow::Owned(sanitized))
    }

    /// 构造整数响应。
    pub fn integer(value: i64) -> Resp<'static> {
        Resp::Integer(value)
    }

    /// 构造二进制安全的 bulk 响应。
    pub fn bulk(bytes: impl Into<Vec<u8>>) -> Resp<'static> {
        Resp::Bulk(Cow::Owned(bytes.into()))
    }

    /// 构造文本 bulk 响应。
    pub fn bulk_str(text: impl Into<String>) -> Resp<'static> {
        // String -> Vec<u8> 是零拷贝的所有权转换（只是把底层字节缓冲换个类型包装）。
        Resp::bulk(text.into().into_bytes())
    }

    /// 构造数组响应。
    pub fn array(items: Vec<Resp<'static>>) -> Resp<'static> {
        Resp::Array(items)
    }

    /// 若自身是 `Simple` / `Error` / `Bulk` 且内容为合法 UTF-8，借出文本视图。
    pub fn as_str(&self) -> Option<&str> {
        // 注意：`Bulk` 是字节类型，可能含任意二进制数据，所以用 from_utf8 校验，
        // 非法 UTF-8 返回 None 而不是报错——「借出文本」本身是可选的。
        match self {
            Resp::Simple(s) | Resp::Error(s) => Some(s.as_ref()),
            Resp::Bulk(b) => std::str::from_utf8(b.as_ref()).ok(),
            Resp::Integer(_) | Resp::Nil | Resp::Array(_) => None,
        }
    }

    /// 编码为线上字节格式。
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    /// 追加编码到已有缓冲区，避免额外分配。
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        // 响应通常一次发送多条（流水线），调用方复用同一个 `out` 缓冲区，
        // 因此提供「追加」版本，比每条响应都 to_bytes() 再拼接更高效。
        match self {
            Resp::Simple(s) => {
                out.push(b'+');
                out.extend_from_slice(s.as_bytes());
                out.extend_from_slice(CRLF);
            }
            Resp::Error(s) => {
                out.push(b'-');
                out.extend_from_slice(s.as_bytes());
                out.extend_from_slice(CRLF);
            }
            Resp::Integer(n) => {
                // `Vec<u8>` 实现了 `std::io::Write`，所以可以用 write! 直接格式化追加。
                // 向 Vec 写入不会失败（只会 OOM，那时进程已无法继续），故 `let _ =` 忽略 Result；
                // 这样也满足 clippy::let_underscore_must_use 与「不 unwrap」的约定。
                let _ = write!(out, ":{n}\r\n");
            }
            Resp::Bulk(b) => {
                // bulk 先写字节长度，再写原始字节（可含 \0、\r\n、非 UTF-8），最后补 CRLF。
                let _ = write!(out, "${}\r\n", b.len());
                out.extend_from_slice(b.as_ref());
                out.extend_from_slice(CRLF);
            }
            Resp::Nil => out.extend_from_slice(b"$-1\r\n"),
            Resp::Array(items) => {
                let _ = write!(out, "*{}\r\n", items.len());
                // 递归编码每个元素；数组可嵌套，协议层用 MAX_DEPTH 限制解析深度。
                for item in items {
                    item.encode_into(out);
                }
            }
        }
    }
}

const CRLF: &[u8; 2] = b"\r\n";

/// 尝试从 `input` 解析出**第一个**完整 RESP 值。
///
/// - `Ok(Some((resp, consumed)))`：解析成功，`consumed` 为消耗的字节数；
/// - `Ok(None)`：`input` 还不完整，需要继续从 socket 读取；
/// - `Err(e)`：格式非法。
///
/// 示例：
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use kvs::protocol::{parse, Resp};
///
/// let input = b"+OK\r\n:42\r\n";
/// let (resp, used) = parse(input)?.ok_or("incomplete")?;
/// assert_eq!(resp, Resp::ok());
/// assert_eq!(used, 5);
///
/// let (resp, used) = parse(&input[used..])?.ok_or("incomplete")?;
/// assert_eq!(resp, Resp::integer(42));
/// assert_eq!(used, 5);
/// # Ok(())
/// # }
/// ```
pub fn parse(input: &[u8]) -> Result<Option<(Resp<'_>, usize)>, ProtocolError> {
    // 对外入口只传 depth = 0；递归深度由内部的 parse_one 跟踪。
    parse_one(input, 0)
}

/// 递归解析核心：返回「解析出的值 + 消耗的字节数」。
///
/// 三个返回分支的含义：
/// - `Ok(None)`：协议格式目前合法，但字节还不够（半个帧），调用方应继续读 socket；
/// - `Ok(Some((resp, used)))`：成功解析出一个完整值；
/// - `Err(_)`：格式非法，无论再读多少字节都不会变合法，应直接回复 `-ERR`。
///
/// 注意 `let Some(x) = ... else { return ... }` 是 Rust 的 let-else 语法：
/// 匹配成功则把 `Some` 内的值绑定到 `x`，否则走 else 分支提前返回，
/// 避免深层缩进，也把「数据还没到齐」和「格式错误」清晰区分开。
fn parse_one(input: &[u8], depth: usize) -> Result<Option<(Resp<'_>, usize)>, ProtocolError> {
    // input 为空说明还没读到任何字节，不是错误。
    let Some(&prefix) = input.first() else {
        return Ok(None);
    };
    // 在递归入口处拦截过深嵌套：恶意构造 "*1\r\n*1\r\n..." 会耗尽调用栈。
    if depth > MAX_DEPTH {
        return Err(ProtocolError::DepthLimit(MAX_DEPTH));
    }

    // 首字节决定 RESP 类型：+ Simple、- Error、: Integer、$ Bulk、* Array。
    match prefix {
        // 这三类都是「一行文本 + CRLF」的结构，先统一找行尾 CRLF。
        b'+' | b'-' | b':' => {
            let Some(end) = find_crlf(input)? else {
                return Ok(None);
            };
            // 从 1 开始跳过类型前缀；Simple/Error 按 RESP 规范必须是 UTF-8 文本。
            let line = std::str::from_utf8(&input[1..end])?;
            // find_crlf 只保证 end 处有 CRLF，行中间若还有裸 CR/LF 仍是非法的。
            if line.contains(['\r', '\n']) {
                return Err(ProtocolError::InvalidLine("行内包含裸 CR/LF"));
            }
            let consumed = end + CRLF.len();
            let resp = match prefix {
                b'+' => Resp::Simple(Cow::Borrowed(line)), // 借用输入，零拷贝
                b'-' => Resp::Error(Cow::Borrowed(line)),
                _ => Resp::Integer(line.parse::<i64>()?), // 整数是值类型，无借用
            };
            Ok(Some((resp, consumed)))
        }
        // Bulk 格式：$<len>\r\n<len 字节数据>\r\n；len = -1 表示 Nil。
        b'$' => {
            let Some(end) = find_crlf(input)? else {
                return Ok(None);
            };
            let line = std::str::from_utf8(&input[1..end])?;
            let len = parse_len(line)?;
            if len == -1 {
                return Ok(Some((Resp::Nil, end + CRLF.len())));
            }
            // parse_len 已排除 < -1，所以这里一定 >= 0；转成 usize 才能做长度比较与切片。
            let len = usize::try_from(len).map_err(|_| ProtocolError::InvalidLength("负数"))?;
            if len > MAX_BULK {
                return Err(ProtocolError::BulkTooLarge(MAX_BULK));
            }
            // 计算整帧边界：头部 CRLF 之后是 body，body 之后还有一个 CRLF。
            let body_start = end + CRLF.len();
            let body_end = body_start + len;
            let total = body_end + CRLF.len();
            // 数据尚未收齐（可能是 TCP 分包），不能报错，返回 None 等下一次 read。
            if input.len() < total {
                return Ok(None);
            }
            if &input[body_end..total] != CRLF {
                return Err(ProtocolError::MissingBulkCrLf);
            }
            // 零拷贝的关键：Cow::Borrowed 只保存切片指针+长度，不复制 body 字节。
            // 生命周期 'a 由编译器绑定到 input，input 在 Resp 存活期间不可被修改。
            Ok(Some((
                Resp::Bulk(Cow::Borrowed(&input[body_start..body_end])),
                total,
            )))
        }
        // Array 格式：*<count>\r\n<count 个 RESP 值>；count = -1 表示 Nil。
        b'*' => {
            let Some(end) = find_crlf(input)? else {
                return Ok(None);
            };
            let line = std::str::from_utf8(&input[1..end])?;
            let len = parse_len(line)?;
            if len == -1 {
                return Ok(Some((Resp::Nil, end + CRLF.len())));
            }
            let len = usize::try_from(len).map_err(|_| ProtocolError::InvalidLength("负数"))?;
            if len > MAX_ARRAY_LEN {
                return Err(ProtocolError::ArrayTooLarge(MAX_ARRAY_LEN));
            }
            let mut pos = end + CRLF.len();
            // 先按声明个数预留容量，避免逐个 push 时反复扩容。
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                // 递归解析每个元素，depth + 1 触发深度限制；
                // 只要有一个元素不完整，整个数组就不完整，返回 Ok(None)。
                let Some((item, used)) = parse_one(&input[pos..], depth + 1)? else {
                    return Ok(None);
                };
                items.push(item);
                pos += used; // 推进游标到下一个元素起点
            }
            Ok(Some((Resp::Array(items), pos)))
        }
        _ => Err(ProtocolError::InvalidLine("未知的类型前缀")),
    }
}

/// 查找 CRLF，最多扫描 `MAX_LINE + 2` 字节。
///
/// `windows(2)` 产生长度为 2 的滑动窗口迭代器（如 `[b'\r', b'\n']`），
/// `.position(...)` 返回第一个匹配窗口的起始下标，找不到返回 None。
/// 这样既不用手写下标循环，也不会越界。
fn find_crlf(input: &[u8]) -> Result<Option<usize>, ProtocolError> {
    let limit = MAX_LINE + CRLF.len();
    // 只扫描前 limit 字节；若超过 limit 仍没找到 CRLF，说明是超长行，判定为错误，
    // 而不是一直返回 Ok(None) 等待更多数据（那样会被恶意客户端拖住内存）。
    let scan_end = input.len().min(limit);
    match input[..scan_end]
        .windows(CRLF.len())
        .position(|w| w == CRLF)
    {
        Some(pos) => Ok(Some(pos)),
        None if input.len() > limit => Err(ProtocolError::LineTooLong { limit: MAX_LINE }),
        None => Ok(None),
    }
}

/// 解析长度字段：合法值为 -1（Nil）或非负整数。
fn parse_len(line: &str) -> Result<i64, ProtocolError> {
    let value = line.parse::<i64>()?;
    if value < -1 {
        return Err(ProtocolError::InvalidLength("小于 -1"));
    }
    Ok(value)
}
