//! 异步 TCP 服务端到端测试：流水线、并发客户端、协议错误与优雅关闭。

use std::num::NonZeroUsize;
use std::time::Duration;

use kvs::engine::DefaultEngine;
use kvs::protocol::parse;
use kvs::server::{serve, ServerConfig};
use kvs::store::ShardedStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// 让 OS 临时分配一个空闲端口（bind 端口 0），避免测试之间端口冲突。
fn free_port() -> Result<u16, std::io::Error> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.local_addr().map(|addr| addr.port())
}

/// 测试用短超时配置，让优雅关闭能在毫秒级完成，加快测试速度。
fn test_config() -> ServerConfig {
    ServerConfig {
        idle_timeout: Duration::from_secs(5),
        max_connections: 64,
        drain_timeout: Duration::from_millis(50),
    }
}

/// 从 TCP 流读出一个完整 RESP 帧（处理 TCP 分包：不足则继续读）。
async fn read_frame(stream: &mut TcpStream, buf: &mut Vec<u8>) -> TestResult<Vec<u8>> {
    loop {
        // 先复用协议层的 parse 判断缓冲是否已有完整帧。
        if let Some((resp, used)) = parse(buf)? {
            let bytes = resp.to_bytes(); // 转成 owned 字节，随后才能 drain buf
            buf.drain(..used);
            return Ok(bytes);
        }
        let mut chunk = [0u8; 2048];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err("连接提前关闭".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// 带超时的连接重试：spawn(serve) 与客户端 connect 并发执行，
/// 服务端可能尚未 bind 完成，直接 connect 会偶发 ConnectionRefused。
async fn connect_with_retry(addr: &str) -> TestResult<TcpStream> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match TcpStream::connect(addr).await {
            Ok(stream) => return Ok(stream),
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// 把若干参数打包成 RESP 数组请求。
fn request(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", parts.len()).into_bytes();
    for part in parts {
        out.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
        out.extend_from_slice(part);
        out.extend_from_slice(b"\r\n");
    }
    out
}

#[tokio::test]
async fn pipeline_and_responses() -> TestResult {
    let port = free_port()?;
    let addr = format!("127.0.0.1:{port}");
    let engine = DefaultEngine::new(ShardedStore::new(
        NonZeroUsize::new(4).unwrap_or(NonZeroUsize::MIN),
    ));
    let check_engine = engine.clone();
    let (tx, _rx) = watch::channel(false);
    let server_addr = addr.clone();
    let server_tx = tx.clone();
    let server =
        tokio::spawn(async move { serve(&server_addr, engine, test_config(), server_tx).await });

    let mut stream = connect_with_retry(&addr).await?;
    let mut req = request(&[b"SET", b"k", b"v"]);
    req.extend_from_slice(&request(&[b"GET", b"k"]));
    req.extend_from_slice(&request(&[b"INCR", b"n"]));
    req.extend_from_slice(&request(&[b"PING"]));
    stream.write_all(&req).await?;

    let mut buf = Vec::new();
    assert_eq!(read_frame(&mut stream, &mut buf).await?, b"+OK\r\n");
    assert_eq!(read_frame(&mut stream, &mut buf).await?, b"$1\r\nv\r\n");
    assert_eq!(read_frame(&mut stream, &mut buf).await?, b":1\r\n");
    assert_eq!(read_frame(&mut stream, &mut buf).await?, b"+PONG\r\n");

    assert_eq!(check_engine.len()?, 2);
    tx.send(true)?;
    timeout(Duration::from_secs(2), server)
        .await?
        .map_err(|_| "server task panicked")??;
    Ok(())
}

#[tokio::test]
async fn concurrent_clients_and_shutdown_command() -> TestResult {
    let port = free_port()?;
    let addr = format!("127.0.0.1:{port}");
    let engine = DefaultEngine::new(ShardedStore::new(
        NonZeroUsize::new(16).unwrap_or(NonZeroUsize::MIN),
    ));
    let engine_check = engine.clone();
    let (tx, _rx) = watch::channel(false);
    let server_addr = addr.clone();
    let server = tokio::spawn(async move { serve(&server_addr, engine, test_config(), tx).await });

    let mut clients = Vec::new();
    for writer in 0..8u8 {
        let addr = addr.clone();
        clients.push(tokio::spawn(async move {
            let mut stream = connect_with_retry(&addr).await?;
            let mut buf = Vec::new();
            for i in 0..50u16 {
                let key = format!("w{writer}:{i}");
                let value = format!("v{i}");
                stream
                    .write_all(&request(&[b"SET", key.as_bytes(), value.as_bytes()]))
                    .await?;
                assert_eq!(read_frame(&mut stream, &mut buf).await?, b"+OK\r\n");
            }
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        }));
    }
    for client in clients {
        client.await??;
    }
    assert_eq!(engine_check.len()?, 400);

    // 单独连接发送 SHUTDOWN，服务端应回 +OK 后退出。
    let mut stream = connect_with_retry(&addr).await?;
    stream.write_all(&request(&[b"SHUTDOWN"])).await?;
    let mut buf = Vec::new();
    assert_eq!(read_frame(&mut stream, &mut buf).await?, b"+OK\r\n");
    timeout(Duration::from_secs(2), server)
        .await?
        .map_err(|_| "server task panicked")??;
    Ok(())
}

#[tokio::test]
async fn protocol_error_returns_err_response() -> TestResult {
    let port = free_port()?;
    let addr = format!("127.0.0.1:{port}");
    let engine = DefaultEngine::new(ShardedStore::new(
        NonZeroUsize::new(4).unwrap_or(NonZeroUsize::MIN),
    ));
    let (tx, _rx) = watch::channel(false);
    let server_addr = addr.clone();
    let server_tx = tx.clone();
    let server =
        tokio::spawn(async move { serve(&server_addr, engine, test_config(), server_tx).await });

    let mut stream = connect_with_retry(&addr).await?;
    stream.write_all(b"?invalid\r\n").await?;
    let mut buf = Vec::new();
    let response = read_frame(&mut stream, &mut buf).await?;
    assert!(
        response.starts_with(b"-ERR "),
        "unexpected response: {response:?}"
    );
    tx.send(true)?;
    timeout(Duration::from_secs(2), server)
        .await?
        .map_err(|_| "server task panicked")??;
    Ok(())
}
