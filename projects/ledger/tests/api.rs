//! HTTP 端到端测试：真实 axum Router + 临时 SQLite 文件。
//!
//! 用 `tower::ServiceExt::oneshot` 直接在内存里驱动 Router，
//! 不需要真正绑定端口，但完整走 extractor → 中间件 → handler → sqlx 的链路。
//!
//! ## 测试友好性是怎么设计出来的
//!
//! `main.rs` 只负责装配，真正的路由构造在 `ledger::api::router(state, max_body_bytes)`，
//! 所以测试可以传入「临时数据库 + 独立事件总线 + 新 Metrics」组成的状态，
//! 与生产共用同一套代码路径，又不依赖外部服务或全局单例。
//!
//! `#[tokio::test]` 为每个测试创建一个 Tokio 运行时；`#[test]` 用于纯同步测试。

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use ledger::api::router;
use ledger::config::Config;
use ledger::db::Db;
use ledger::error::AppError;
use ledger::events::{new_bus, publish};
use ledger::model::{CreateAccountRequest, LedgerEvent, TransferRequest};
use ledger::state::AppState;
use ledger::telemetry::Metrics;
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

/// 测试辅助函数的统一错误类型：用 trait object 装下 `sqlx::Error`、`serde_json::Error`、
/// `axum::Error` 等不同错误，这样测试里可以一路 `?`，失败时打印具体原因。
///
/// 默认泛型参数 `T = ()` 让「不返回值」的测试可以直接写 `-> TestResult`，
/// 需要返回值的（如 `send`）写 `-> TestResult<(StatusCode, Value, HeaderMap)>`。
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// 每个测试创建独立临时目录与 SQLite 文件，避免并行测试互相干扰。
///
/// `?mode=rwc` = read-write-create，允许 sqlx 创建尚不存在的数据库文件；
/// 文件名带 UUID，保证 `cargo test` 多线程并发跑时彼此隔离。
async fn test_app() -> Result<axum::Router, AppError> {
    let dir = std::env::temp_dir().join(format!("ledger-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir)
        .map_err(|err| AppError::Internal(format!("创建测试目录失败: {err}")))?;
    let url = format!("sqlite://{}?mode=rwc", dir.join("ledger.db").display());
    let db = Db::connect(&url).await?;
    db.migrate().await?;
    let state = AppState::new(db, new_bus(), Metrics::default());
    Ok(router(state, Config::default().max_body_bytes))
}

/// 构造一个 HTTP 请求并驱动 Router，返回 `(状态码, 解析后的 JSON, 响应头)`。
///
/// `oneshot` 会**消费**传入的 `app`（Router 实现了 `Service<Request>`），
/// 所以需要在同一测试里发多次请求时，调用方要传 `app.clone()`；
/// 克隆的是廉价的 Arc 句柄，底层数据库与状态仍是同一份。
async fn send(
    app: axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value, axum::http::HeaderMap)> {
    let builder = Request::builder().method(method).uri(uri);
    let request = match body {
        Some(value) => builder
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))?,
        None => builder.body(Body::empty())?,
    };
    let response = app.oneshot(request).await?;
    let status = response.status();
    let headers = response.headers().clone();
    // to_bytes 把 axum 的流式 Body 收集为字节；上限 usize::MAX 仅用于受控的测试响应。
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, json, headers))
}

/// 前置条件辅助：创建一个账户并断言成功，让各测试聚焦自己要验证的行为。
async fn create_account(app: axum::Router, id: &str, initial: i64) -> TestResult {
    let (status, _, _) = send(
        app,
        Method::POST,
        "/accounts",
        Some(json!({ "id": id, "owner": "测试用户", "initial_cents": initial })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// 探针无需数据库即可返回 200，且中间件为所有响应补上 x-request-id。
#[tokio::test]
async fn healthz_and_request_id_header() -> TestResult {
    let (status, body, headers) = send(test_app().await?, Method::GET, "/healthz", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert!(headers.contains_key("x-request-id"));
    Ok(())
}

/// 创建 → 按 id 查询 → 列表查询，验证 JSON 序列化与 sqlx::FromRow 映射一致。
#[tokio::test]
async fn create_and_get_account() -> TestResult {
    let app = test_app().await?;
    create_account(app.clone(), "alice", 10_000).await?;

    let (status, body, _) = send(app.clone(), Method::GET, "/accounts/alice", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["balance_cents"], 10_000);

    let (status, list, _) = send(app, Method::GET, "/accounts", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().map(Vec::len), Some(1));
    Ok(())
}

/// 核心业务路径：一次转账同时更新双方余额并写一条流水（全在事务内）。
#[tokio::test]
async fn transfer_updates_balances_and_writes_ledger() -> TestResult {
    let app = test_app().await?;
    create_account(app.clone(), "alice", 10_000).await?;
    create_account(app.clone(), "bob", 500).await?;

    let (status, transfer, _) = send(
        app.clone(),
        Method::POST,
        "/transfers",
        Some(json!({
            "from_account": "alice",
            "to_account": "bob",
            "amount_cents": 2_500,
            "idempotency_key": "tx-1"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(transfer["amount_cents"], 2_500);

    let (_, alice, _) = send(app.clone(), Method::GET, "/accounts/alice", None).await?;
    let (_, bob, _) = send(app.clone(), Method::GET, "/accounts/bob", None).await?;
    assert_eq!(alice["balance_cents"], 7_500);
    assert_eq!(bob["balance_cents"], 3_000);

    let (_, ledger, _) = send(app, Method::GET, "/accounts/alice/transfers", None).await?;
    assert_eq!(ledger.as_array().map(Vec::len), Some(1));
    Ok(())
}

/// 余额不足返回 409 + `insufficient_funds`，且不会改动任何账户余额。
#[tokio::test]
async fn insufficient_funds_returns_409() -> TestResult {
    let app = test_app().await?;
    create_account(app.clone(), "alice", 100).await?;
    create_account(app.clone(), "bob", 0).await?;

    let (status, body, _) = send(
        app,
        Method::POST,
        "/transfers",
        Some(json!({
            "from_account": "alice",
            "to_account": "bob",
            "amount_cents": 101,
            "idempotency_key": "tx-2"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "insufficient_funds");
    Ok(())
}

/// 幂等性两重语义：同键同内容返回同一笔转账（只扣一次），同键不同内容返回 409。
#[tokio::test]
async fn idempotent_retry_returns_same_transfer() -> TestResult {
    let app = test_app().await?;
    create_account(app.clone(), "alice", 1_000).await?;
    create_account(app.clone(), "bob", 0).await?;
    let payload = json!({
        "from_account": "alice", "to_account": "bob",
        "amount_cents": 300, "idempotency_key": "tx-3"
    });

    let (_, first, _) = send(
        app.clone(),
        Method::POST,
        "/transfers",
        Some(payload.clone()),
    )
    .await?;
    let (_, second, _) = send(app.clone(), Method::POST, "/transfers", Some(payload)).await?;
    assert_eq!(first["id"], second["id"]);

    // 幂等键相同但金额不同 → 409。
    let (status, _, _) = send(
        app.clone(),
        Method::POST,
        "/transfers",
        Some(json!({
            "from_account": "alice", "to_account": "bob",
            "amount_cents": 400, "idempotency_key": "tx-3"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);

    let (_, alice, _) = send(app, Method::GET, "/accounts/alice", None).await?;
    assert_eq!(alice["balance_cents"], 700); // 只扣了一次
    Ok(())
}

/// 领域校验失败应映射为 400，而不是漏到数据库层变成 500。
#[tokio::test]
async fn validation_errors_return_400() -> TestResult {
    let (status, body, _) = send(
        test_app().await?,
        Method::POST,
        "/transfers",
        Some(json!({
            "from_account": "alice", "to_account": "bob",
            "amount_cents": -1, "idempotency_key": "tx-4"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "validation_error");
    Ok(())
}

/// `Option::None` 由 handler 转成 `AppError::NotFound` → 404。
#[tokio::test]
async fn not_found_returns_404() -> TestResult {
    let (status, body, _) = send(test_app().await?, Method::GET, "/accounts/nobody", None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_found");
    Ok(())
}

/// 并发压力测试：10 个 tokio 任务同时转账，验证事务 + 写门保证账本守恒。
///
/// 这个测试正是当初暴露 SQLite DEFERRED 事务锁升级 `database is locked` 的场景：
/// 仅配 `busy_timeout` 不够，必须配合 WAL + 写门串行化写事务。
#[tokio::test]
async fn concurrent_transfers_keep_ledger_conserved() -> TestResult {
    let app = test_app().await?;
    create_account(app.clone(), "alice", 10_000).await?;
    create_account(app.clone(), "bob", 0).await?;

    let mut handles = Vec::new();
    for i in 0..10 {
        // tokio::spawn 要求 Future 是 `Send + 'static`：
        // 所以先 clone 出属于本任务的 Router（共享同一连接池），再用 `move` 捕获。
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            send(
                app,
                Method::POST,
                "/transfers",
                Some(json!({
                    "from_account": "alice", "to_account": "bob",
                    "amount_cents": 100, "idempotency_key": format!("conc-{i}")
                })),
            )
            .await
        }));
    }
    for handle in handles {
        let (status, body, _) = handle.await??;
        if status != StatusCode::OK {
            eprintln!("并发转账失败: {status} {body}");
        }
        assert_eq!(status, StatusCode::OK);
    }

    let (_, alice, _) = send(app.clone(), Method::GET, "/accounts/alice", None).await?;
    let (_, bob, _) = send(app, Method::GET, "/accounts/bob", None).await?;
    assert_eq!(alice["balance_cents"], 9_000);
    assert_eq!(bob["balance_cents"], 1_000);
    Ok(())
}

/// 直接验证事件总线：转账成功后应广播一条 LedgerEvent。
///
/// 注意订阅顺序：必须在发转账请求**之前** `bus.subscribe()`，
/// 因为 broadcast 只推送订阅之后的消息（不回放历史）。
#[tokio::test]
async fn transfer_publishes_event() -> TestResult {
    let dir = std::env::temp_dir().join(format!("ledger-event-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir)
        .map_err(|err| AppError::Internal(format!("创建测试目录失败: {err}")))?;
    let db = Db::connect(&format!(
        "sqlite://{}?mode=rwc",
        dir.join("db.sqlite").display()
    ))
    .await?;
    db.migrate().await?;
    let bus = new_bus();
    let mut receiver = bus.subscribe();
    let state = AppState::new(db, bus.clone(), Metrics::default());
    let app = router(state, 64 * 1024);

    create_account(app.clone(), "alice", 500).await?;
    create_account(app.clone(), "bob", 0).await?;
    let (status, _, _) = send(
        app,
        Method::POST,
        "/transfers",
        Some(json!({
            "from_account": "alice", "to_account": "bob",
            "amount_cents": 100, "idempotency_key": "event-1"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let event = receiver.try_recv()?;
    assert_eq!(event.transfer.amount_cents, 100);

    // 无订阅者时发布不应报错（SSE 客户端全部断开的场景）。
    drop(receiver);
    publish(&bus, LedgerEvent::new(event.transfer.clone()));
    Ok(())
}

/// 确保 DTO 的 serde 派生正常工作（JSON 往返）。
#[test]
fn dto_json_roundtrip() -> TestResult {
    let req = CreateAccountRequest {
        id: "acc".to_owned(),
        owner: "张三".to_owned(),
        initial_cents: 42,
    };
    let json = serde_json::to_string(&req)?;
    let back: CreateAccountRequest = serde_json::from_str(&json)?;
    assert_eq!(back.id, req.id);
    assert_eq!(back.initial_cents, 42);

    let transfer = TransferRequest {
        from_account: "a".to_owned(),
        to_account: "b".to_owned(),
        amount_cents: 1,
        idempotency_key: "k".to_owned(),
    };
    let json = serde_json::to_string(&transfer)?;
    let back: TransferRequest = serde_json::from_str(&json)?;
    assert_eq!(back.idempotency_key, "k");
    Ok(())
}
