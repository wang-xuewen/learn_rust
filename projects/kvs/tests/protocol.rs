//! 协议层集成测试：零拷贝、流水线、畸形输入与边界防护。

use std::borrow::Cow;

use kvs::protocol::{parse, ProtocolError, Resp, MAX_DEPTH, MAX_LINE};

// 带默认类型参数的别名：TestResult 等价于 TestResult<()>，
// 需要返回值的辅助函数可写 TestResult<Resp<'_>>，避免重复写冗长的 Box<dyn Error>。
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// 断言 input 恰好是**一个完整帧**（无残缺、无多余尾字节）。
fn parse_one(input: &[u8]) -> TestResult<Resp<'_>> {
    // parse 返回 Result<Option<...>>，第一个 ? 解 ProtocolError，ok_or 把 None 变成错误。
    let (resp, used) = parse(input)?.ok_or("incomplete frame")?;
    if used != input.len() {
        return Err("trailing bytes".into());
    }
    Ok(resp)
}

#[test]
fn simple_error_integer_nil_roundtrip() -> TestResult {
    assert_eq!(parse_one(b"+OK\r\n")?, Resp::ok());
    assert_eq!(parse_one(b"-ERR bad\r\n")?, Resp::err("ERR bad"));
    assert_eq!(parse_one(b":42\r\n")?, Resp::integer(42));
    assert_eq!(parse_one(b":-7\r\n")?, Resp::integer(-7));
    assert_eq!(parse_one(b"$-1\r\n")?, Resp::Nil);
    assert_eq!(parse_one(b"*-1\r\n")?, Resp::Nil);
    assert_eq!(
        Resp::err("ERR bad\r\nline").to_bytes(),
        b"-ERR bad  line\r\n"
    );
    Ok(())
}

#[test]
fn bulk_and_array_roundtrip() -> TestResult {
    let resp = Resp::array(vec![
        Resp::bulk_str("SET"),
        Resp::bulk_str("key"),
        Resp::bulk(vec![0, 0xff, 0x80, b'\r', b'\n']),
        Resp::integer(3),
        Resp::Nil,
    ]);
    let bytes = resp.to_bytes();
    assert_eq!(parse_one(&bytes)?, resp);
    Ok(())
}

#[test]
fn bulk_slice_is_zero_copy() -> TestResult {
    let buf = b"$5\r\nhello\r\n";
    let (resp, used) = parse(buf)?.ok_or("incomplete")?;
    assert_eq!(used, buf.len());
    match resp {
        Resp::Bulk(Cow::Borrowed(slice)) => {
            assert_eq!(slice, b"hello");
            let base = buf.as_ptr() as usize;
            let ptr = slice.as_ptr() as usize;
            assert!(ptr >= base && ptr < base + buf.len());
        }
        other => return Err(format!("expected borrowed bulk, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn pipeline_and_partial_frames() -> TestResult {
    let stream = b"+OK\r\n$3\r\nfoo\r\n:9\r\n";
    let mut buf = Vec::new();
    let mut responses = Vec::new();
    for &byte in stream {
        buf.push(byte);
        if let Some((resp, used)) = parse(&buf)? {
            responses.push(resp.to_bytes());
            buf.drain(..used);
        }
    }
    assert!(buf.is_empty());
    assert_eq!(
        responses,
        vec![
            b"+OK\r\n".to_vec(),
            b"$3\r\nfoo\r\n".to_vec(),
            b":9\r\n".to_vec()
        ]
    );
    Ok(())
}

#[test]
fn rejects_invalid_inputs() -> TestResult {
    assert!(matches!(
        parse(b"?bad\r\n"),
        Err(ProtocolError::InvalidLine(_))
    ));
    assert!(matches!(
        parse(b"+a\rb\r\n"),
        Err(ProtocolError::InvalidLine(_))
    ));
    assert!(matches!(
        parse(b":abc\r\n"),
        Err(ProtocolError::InvalidInteger(_))
    ));
    assert!(matches!(
        parse(b"$-2\r\n"),
        Err(ProtocolError::InvalidLength(_))
    ));
    assert!(matches!(
        parse(b"$3\r\nabcXX"),
        Err(ProtocolError::MissingBulkCrLf)
    ));
    assert!(matches!(
        parse(b"+\xff\r\n"),
        Err(ProtocolError::InvalidUtf8(_))
    ));
    assert!(matches!(
        parse(&vec![b'+'; MAX_LINE + 10]),
        Err(ProtocolError::LineTooLong { .. })
    ));
    Ok(())
}

#[test]
fn depth_and_array_limits() -> TestResult {
    let mut nested = String::from("+leaf\r\n");
    for _ in 0..MAX_DEPTH + 2 {
        nested = format!("*1\r\n{nested}");
    }
    assert!(matches!(
        parse(nested.as_bytes()),
        Err(ProtocolError::DepthLimit(_))
    ));
    assert!(matches!(
        parse(b"*99999\r\n"),
        Err(ProtocolError::ArrayTooLarge(_))
    ));
    Ok(())
}

#[test]
fn incomplete_returns_none() -> TestResult {
    assert!(parse(b"")?.is_none());
    assert!(parse(b"+OK")?.is_none());
    assert!(parse(b"$5\r\nhel")?.is_none());
    assert!(parse(b"*2\r\n+OK\r\n")?.is_none());
    Ok(())
}
