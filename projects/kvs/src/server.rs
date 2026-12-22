//! 基于 tokio 的异步 TCP 服务。
//!
//! - 每条连接一个异步任务，互不阻塞；
//! - 支持单连接流水线（一次 `read` 可包含多条命令）；
//! - `select!` 同时监听新连接、连接任务结束与停机信号；
//! - 关机时给在途连接一个排空窗口，超时后 `abort_all()`。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::command::Command;
use crate::engine::DefaultEngine;
use crate::error::KvsError;
use crate::protocol::{parse, Resp};

/// 服务配置。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// 连接空闲超时，超时后主动断开。
    pub idle_timeout: Duration,
    /// 同时服务的最大连接数，超过时直接拒绝新连接。
    pub max_connections: usize,
    /// 收到停机信号后等待在途连接结束的时长。
    pub drain_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(300),
            max_connections: 512,
            drain_timeout: Duration::from_secs(2),
        }
    }
}

/// 启动服务并监听 `addr`，直到 `shutdown_tx` 发出 `true`（或所有发送端被 drop）。
///
/// 测试可通过 `watch::channel(false).0` 主动停机；实际运行请用 [`serve_with_signal`]。
pub async fn serve(
    addr: &str,
    engine: DefaultEngine,
    config: ServerConfig,
    shutdown_tx: watch::Sender<bool>,
) -> Result<(), KvsError> {
    // 绑定端口（await 点：可能等待内核分配地址）。
    let listener = TcpListener::bind(addr).await?;
    // 主循环自己也订阅停机信号，shutdown_tx 则克隆给每个连接任务。
    let mut shutdown = shutdown_tx.subscribe();
    // JoinSet 管理所有连接任务：结束的任务自动移除，支持统一 abort_all。
    let mut tasks = JoinSet::new();

    loop {
        // select! 同时等待多个异步分支，哪个先就绪就执行哪个。
        tokio::select! {
            // biased 让分支按书写顺序优先轮询：停机信号优先于接收新连接。
            biased;
            // changed() 返回 Result<(), RecvError>：Err 表示所有发送端已 drop。
            // 注意这里只调用一次 changed() 并用 `changed` 变量接收结果，
            // 不能在分支体里再调一次（那会消费掉变更标记导致误判）。
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            // accept() 等待新连接；每个连接交给一个独立异步任务处理。
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        engine.stats().inc_connections();
                        if tasks.len() >= config.max_connections {
                            // 超过连接上限，直接 drop stream 关闭该连接。
                            drop(stream);
                            continue;
                        }
                        // clone 的都是 Arc 句柄，共享同一份存储/WAL/统计。
                        let engine = engine.clone();
                        let cfg = config.clone();
                        let rx = shutdown_tx.subscribe();
                        let tx = shutdown_tx.clone();
                        // async move 把所有权移入任务，满足 tokio::spawn 的 'static 要求。
                        tasks.spawn(async move {
                            if let Err(err) = handle_connection(stream, engine, cfg, rx, tx).await {
                                eprintln!("kvs: 连接 {peer} 异常: {err}");
                            }
                        });
                    }
                    // 单次 accept 失败（如瞬时资源不足）不应让整个服务退出。
                    Err(err) => eprintln!("kvs: accept 失败: {err}"),
                }
            }
            // 后台收割已结束的连接任务；`if !tasks.is_empty()` 是 select! 的守卫条件，
            // 防止 JoinSet 为空时 join_next() 立即返回 None 造成忙循环。
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(err) = joined {
                    eprintln!("kvs: 连接任务异常结束: {err}");
                }
            }
        }
    }

    // 优雅排空：等待在途连接自然结束，超时后强制取消。
    let sleep = tokio::time::sleep(config.drain_timeout);
    // tokio::time::Sleep 是 !Unpin，要跨 select! 轮询必须 pin 到栈上，防止被移动。
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            // &mut sleep 允许多次轮询同一个 timer，直到超时。
            _ = &mut sleep => {
                tasks.abort_all();
                break;
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            // 所有任务都结束（join_next 返回 None）则提前退出，不必等满超时。
            else => break,
        }
    }
    Ok(())
}

/// 启动服务并监听 Ctrl-C 作为停机信号。
pub async fn serve_with_signal(
    addr: &str,
    engine: DefaultEngine,
    config: ServerConfig,
) -> Result<(), KvsError> {
    let (tx, _rx) = watch::channel(false);
    let ctrl_tx = tx.clone();
    // 另起一个任务等待 Ctrl-C：收到后广播 true，主循环的 shutdown.changed() 被唤醒。
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = ctrl_tx.send(true);
        }
    });
    serve(addr, engine, config, tx).await
}

/// 处理单条连接：读缓冲 → 流水线解析 → 执行 → 写回。
async fn handle_connection(
    mut stream: TcpStream,
    engine: DefaultEngine,
    config: ServerConfig,
    mut shutdown: watch::Receiver<bool>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<(), KvsError> {
    // buf 累积尚未解析完的入站字节；out 汇总本轮所有响应的字节，一次性写回。
    let mut buf = Vec::new();
    let mut out = Vec::new();

    loop {
        // 每轮开始清空响应缓冲，复用其堆容量。
        out.clear();
        // 同一条连接上同时等待「停机」与「读数据」。
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            // timeout 把 read_buf 包起来，防止空闲连接长期占用任务资源。
            // 两层 Result：外层 Err 是超时，内层 Result 是 IO 结果。
            read = tokio::time::timeout(config.idle_timeout, stream.read_buf(&mut buf)) => {
                match read {
                    // read_buf 返回 0 表示对端关闭连接（EOF），正常结束。
                    Ok(Ok(0)) => break,
                    // 读到了新字节，追加到 buf 后交给下面的解析循环。
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => return Err(err.into()),
                    Err(_) => break, // 空闲超时，断开连接
                }
            }
        }

        // 解析 buf 中**所有**已完整到达的帧（流水线）：consumed 累计已消费字节数。
        let mut consumed = 0usize;
        let mut stopping = false;
        loop {
            // 之后每轮都从 buf[consumed..] 开始解析，避免重复解析同一帧。
            match parse(&buf[consumed..]) {
                Ok(Some((resp, used))) => {
                    // 协议值 -> 命令 -> 执行 -> 响应；三种错误统一转成 -ERR 响应，
                    // 而不是断开连接或服务崩溃（单个坏请求不影响其它请求）。
                    let response = match Command::try_from(resp) {
                        Ok(Command::Shutdown) => {
                            stopping = true;
                            // 广播停机，让 serve 主循环与其它连接任务都退出。
                            let _ = shutdown_tx.send(true);
                            Resp::ok()
                        }
                        Ok(command) => match engine.execute(command) {
                            Ok(response) => response,
                            Err(err) => {
                                engine.stats().inc_errors();
                                Resp::err(format!("ERR {err}"))
                            }
                        },
                        Err(err) => {
                            engine.stats().inc_errors();
                            Resp::err(format!("ERR {err}"))
                        }
                    };
                    // 追加编码到 out，不立即写 socket，实现流水线批量写回。
                    response.encode_into(&mut out);
                    consumed += used;
                }
                // 缓冲里只剩下半条命令：退出解析循环，等下次 read 补齐。
                Ok(None) => break,
                Err(err) => {
                    engine.stats().inc_errors();
                    Resp::err(format!("ERR {err}")).encode_into(&mut out);
                    // 协议失去同步，无法可靠跳过：丢弃缓冲区剩余字节。
                    consumed = buf.len();
                    break;
                }
            }
        }
        // 把已消费字节从 buf 前移移除，保留尚未解析完整的半帧。
        // 注意必须在上面的解析循环结束后才能 drain（此时 resp 的借用已结束）。
        if consumed > 0 {
            buf.drain(..consumed);
        }
        // 一次 write_all 发回本轮所有响应，减少系统调用次数。
        if !out.is_empty() {
            stream.write_all(&out).await?;
        }
        if stopping {
            break;
        }
    }
    Ok(())
}
