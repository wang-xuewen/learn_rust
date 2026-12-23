//! ledger 二进制入口。
//!
//! 这个文件刻意保持「只做装配」：解析参数 → 初始化可观测性 → 建连并迁移数据库 →
//! 组装共享状态与路由 → 启动 HTTP 服务并等待关闭信号。业务逻辑全部在 `ledger` 库里，
//! 因此集成测试可以直接引 `ledger::api::router` 而不必启动这个二进制。

use clap::Parser;
use ledger::api::router;
use ledger::config::{Cli, Config};
use ledger::db::Db;
use ledger::error::AppError;
use ledger::events::new_bus;
use ledger::state::AppState;
use ledger::telemetry::{init_tracing, Metrics};

/// `#[tokio::main]` 展开后创建一个多线程 Tokio 运行时，在其上 `block_on` 本函数。
///
/// 返回 `Result<(), AppError>` 利用了标准库的 `Termination` trait：
/// `Ok(())` 退出码为 0，`Err(e)` 会打印 `Debug` 形式并返回非零退出码，
/// 所以启动阶段任何失败都能通过 `?` 直接向上传播，无需手动 `process::exit`。
#[tokio::main]
async fn main() -> Result<(), AppError> {
    // 1) 配置优先级：内置默认值 < TOML 文件 < 命令行参数。
    let cli = Cli::parse();
    let mut config = Config::load(&cli.config)?;
    config.apply_cli(&cli);
    // 日志要在其余初始化之前启动，这样后续步骤的错误才不会丢失。
    init_tracing(&config)?;

    // 2) 数据库：先建连再跑迁移，确保服务启动时表结构一定就绪。
    //    `sqlx::migrate!` 在编译期读取 migrations 目录，缺失或 SQL 语法错误会编译失败。
    let db = Db::connect(&config.database_url).await?;
    db.migrate().await?;
    tracing::info!(db = %config.database_url, "数据库迁移完成");

    // 3) 组装共享状态与 Router。Router 本身是 `Clone` 的廉价句柄，
    //    内部状态通过 Arc 共享，交给 axum 后会在各连接间复用。
    let state = AppState::new(db, new_bus(), Metrics::default());
    let app = router(state, config.max_body_bytes);

    // 4) TcpListener 也由 Tokio 托管；绑定失败被包装成可读的 Config 错误。
    let listener = tokio::net::TcpListener::bind(&config.bind)
        .await
        .map_err(|err| AppError::Config(format!("无法监听 {}: {err}", config.bind)))?;
    tracing::info!(addr = %config.bind, "ledger 启动");

    // axum 的优雅关闭：信号到来后停止接受新连接，等待在途请求结束。
    // 注意 `shutdown_signal()` 是 Future，但这里**不** `.await` 它，
    // 而是把 Future 交给 axum：await 它意味着「什么时候可以关闭」。
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|err| AppError::Internal(format!("HTTP 服务异常: {err}")))?;
    tracing::info!("ledger 已优雅关闭");
    Ok(())
}

/// 等待 Ctrl-C；收到后向 axum 发出关闭信号。
///
/// 生产环境通常还会同时监听 SIGTERM（K8s 滚动更新会发 SIGTERM 而非 Ctrl-C），
/// 可以用 `tokio::signal::unix::signal(SignalKind::terminate())` 配合 `select!` 扩展。
async fn shutdown_signal() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => tracing::info!("收到 Ctrl-C，开始优雅关闭"),
        Err(err) => tracing::error!(%err, "监听 Ctrl-C 失败"),
    }
}
