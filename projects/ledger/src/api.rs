//! axum API 层：路由、extractor、中间件与 SSE 事件流。
//!
//! ## extractor 的组合规则
//!
//! axum 通过 handler 的**参数类型**自动从请求中「提取」数据，无需手写解析：
//! - `State<AppState>`：从 `.with_state()` 注入的共享状态；
//! - `Path<T>`：路径参数（axum 0.8 用 `{id}` 语法，不再是 0.7 的 `:id`）；
//! - `Query<T>`：URL 查询串，由 `serde` 反序列化；
//! - `Json<T>`：JSON 请求体，同时负责设置/校验 `content-type`；
//! - `Extension<T>`：从中间件塞进 `request.extensions_mut()` 的数据。
//!
//! 顺序上只有一条硬规则：**读取请求体的 extractor（如 `Json`）必须放最后**，
//! 因为 body 只能被消费一次；其余 extractor 顺序随意。
//!
//! ## 中间件的洋葱模型
//!
//! `.layer(A).layer(B)` 中 **B 在最外层**：请求先经过 B 再到 A，响应反向返回。
//! 这里 `request_context` 后添加，因此它包住所有路由（包括 `DefaultBodyLimit`），
//! 能记录每一个请求的耗时与状态码。
//!
//! ## 取消安全（cancellation safety）
//!
//! SSE handler 返回的 `Stream` 在客户端断开时由 axum 直接 drop，
//! 底层 `broadcast::Receiver` 随之释放；我们没有在 `select!` 里持有「取出一半」的
//! 状态，因此中断不会留下脏状态。这是异步 Rust 里容易被忽略的生产问题。

use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Extension, Path, Query, Request, State};
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive};
use axum::response::{Response, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};
use uuid::Uuid;

use crate::error::AppError;
use crate::events::publish;
use crate::model::{Account, CreateAccountRequest, LedgerEvent, Transfer, TransferRequest};
use crate::state::AppState;

/// 中间件注入的请求 id，可通过 `Extension<RequestId>` 在任何 handler 中取用。
///
/// 用 tuple struct 包一层 `String` 而不是直接用 `String` 作为 Extension 的 key，
/// 避免和 axum 内部或其他库注入的字符串扩展冲突。
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

/// `GET /healthz`：存活探针。
///
/// 不访问数据库、不需要状态，适合 K8s liveness probe。
pub async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

/// `GET /metrics`：Prometheus 风格指标。
///
/// 返回 `String` 也实现了 `IntoResponse`，默认 `text/plain; charset=utf-8`。
pub async fn metrics_handler(State(state): State<AppState>) -> String {
    state.metrics.to_prometheus()
}

/// `POST /accounts`：创建账户。
///
/// `Json(req)` 解包失败（非法 JSON / 缺字段）时 axum 自动返回 422 或 400，
/// 不会进入函数体；进入函数体后再用 `req.validate()?` 做业务校验（400）。
pub async fn create_account(
    State(state): State<AppState>,
    Json(req): Json<CreateAccountRequest>,
) -> Result<Json<Account>, AppError> {
    req.validate()?;
    let account = state.db.create_account(&req).await?;
    Ok(Json(account))
}

/// `GET /accounts`：列出账户。
pub async fn list_accounts(State(state): State<AppState>) -> Result<Json<Vec<Account>>, AppError> {
    Ok(Json(state.db.list_accounts().await?))
}

/// `GET /accounts/{id}`：查询单个账户。
///
/// `Option<Account>` → `Option<Json<Account>>`（`.map(Json)`）→ `Result<..., AppError>`：
/// 找不到时把 `None` 转成 404，避免把「查不到」和「查询出错」混为一谈。
pub async fn get_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Account>, AppError> {
    state
        .db
        .get_account(&id)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound(format!("账户 {id}")))
}

/// `GET /accounts/{id}/transfers?limit=20`：查询转账流水。
#[derive(Debug, Deserialize)]
pub struct ListTransfersQuery {
    /// 返回条数上限（1..=100）。
    pub limit: Option<i64>,
}

/// 查询某账户的转账流水。
pub async fn list_transfers(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<ListTransfersQuery>,
) -> Result<Json<Vec<Transfer>>, AppError> {
    Ok(Json(
        state
            .db
            .list_transfers(&id, query.limit.unwrap_or(20))
            .await?,
    ))
}

/// `POST /transfers`：事务转账（成功时广播 SSE 事件）。
///
/// 这里演示了 `Extension<RequestId>` 的取用：请求 id 由最外层中间件注入，
/// 业务日志带上它能把一次请求在整条链路上的日志串起来。
pub async fn create_transfer(
    State(state): State<AppState>,
    Extension(RequestId(request_id)): Extension<RequestId>,
    Json(req): Json<TransferRequest>,
) -> Result<Json<Transfer>, AppError> {
    req.validate()?;
    tracing::info!(request_id = %request_id, from = %req.from_account, to = %req.to_account, "处理转账");
    let transfer = state.db.transfer(&req).await?;
    state.metrics.inc_transfers();
    // 只在事务提交成功后广播；失败的请求不会产生事件。
    // transfer.clone() 是必要的：一份进 SSE 事件，一份作为 JSON 响应返回。
    publish(&state.events, LedgerEvent::new(transfer.clone()));
    Ok(Json(transfer))
}

/// `GET /events`：SSE 实时事件流。
///
/// 返回 `Sse<impl Stream<...>>` 展示 axum 如何与 `tokio_stream` 无缝组合；
/// `impl Stream` 是「不透明返回类型」，隐藏内部结构又保持零虚表开销
/// （区别于 `Box<dyn Stream>` 的动态分发）。
///
/// `Infallible` 是「不可能被构造」的空错误类型：本流的每条消息要么是 SSE 事件，
/// 要么被 `filter_map` 过滤掉，永远不会向 axum 报告流级错误。
pub async fn event_stream(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    // 先订阅再构造流：只接收订阅之后的新事件，避免回溯历史。
    let receiver = state.events.subscribe();
    // tokio_stream::StreamExt::filter_map 是同步闭包版本（返回 Option），
    // 区别于 futures 的异步版本；这里不需要等待，直接用 serde_json 序列化。
    // BroadcastStream 把 tokio 的 broadcast::Receiver 适配成 Stream，
    // 其 Item 是 Result<LedgerEvent, BroadcastStreamRecvError>。
    let stream = BroadcastStream::new(receiver).filter_map(|item| match item {
        Ok(event) => match serde_json::to_string(&event) {
            Ok(data) => Some(Ok(SseEvent::default().data(data))),
            Err(err) => {
                tracing::error!(%err, "SSE 事件序列化失败");
                None
            }
        },
        // 慢消费者落后：记录警告后跳过丢失的事件，不中断流。
        Err(err) => {
            tracing::warn!(%err, "SSE 订阅者落后，已跳过丢失事件");
            None
        }
    });
    // keep_alive 定期发送注释行（`:` 开头），防止中间代理因空闲关闭连接。
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

/// 中间件：生成/透传 request id，记录耗时与状态码，并填写响应头。
///
/// 典型 `from_fn` 中间件骨架：取状态 → 处理请求 → `next.run(request).await`
/// → 观察响应 → 返回 `Response`。与前/后处理相比，它必须返回 `Response`
/// 而不是 `Result`，因此错误通过 `AppError::into_response()` 已变成 JSON 响应，
/// 这里直接读 `status()` 就能统计 4xx/5xx。
pub async fn request_context(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // 信任上游传来的 x-request-id（便于网关链路追踪），但限制长度与合法性，
    // 避免把任意头部原样回显造成响应头注入；非法或缺失则生成 UUID。
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    // RequestId 放进 extensions，后续 handler 可用 Extension extractor 取出。
    request
        .extensions_mut()
        .insert(RequestId(request_id.clone()));

    state.metrics.inc_requests();
    let started = Instant::now();
    let response = next.run(request).await;
    let elapsed_ms = started.elapsed().as_millis();
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        state.metrics.inc_errors();
    }
    tracing::info!(request_id = %request_id, status = %status, elapsed_ms, "http_request");

    // Response 拆成 (Parts, Body)，改完头部再用 from_parts 装回去——
    // 这样无需消耗/重建 body，零拷贝地追加一个响应头。
    let (mut parts, body) = response.into_parts();
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        // http crate 没有 X_REQUEST_ID 常量，用 HeaderName::from_static 构造。
        parts
            .headers
            .insert(HeaderName::from_static("x-request-id"), value);
    }
    Response::from_parts(parts, body)
}

/// 构建完整路由；`max_body_bytes` 由配置传入，防御超大请求体。
///
/// `Router` 实现了 Builder 风格：每次 `.route()` / `.layer()` 都返回新的 Router，
/// 最后 `.with_state(state)` 把泛型参数 `S` 固定为 `AppState`，得到可直接服务的 `Router<()>`。
pub fn router(state: AppState, max_body_bytes: usize) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics_handler))
        // 同一个路径可以按 HTTP 方法挂多个 handler：POST 建账户，GET 列账户。
        .route("/accounts", post(create_account).get(list_accounts))
        .route("/accounts/{id}", get(get_account))
        .route("/accounts/{id}/transfers", get(list_transfers))
        .route("/transfers", post(create_transfer))
        .route("/events", get(event_stream))
        // 限制请求体大小，防止恶意大 JSON 吃光内存；超限由 axum 返回 413。
        .layer(DefaultBodyLimit::max(max_body_bytes))
        // from_fn_with_state 把 AppState 传给 middleware 的第一个参数。
        .layer(from_fn_with_state(state.clone(), request_context))
        .with_state(state)
}
