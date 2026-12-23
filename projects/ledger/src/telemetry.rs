//! 可观测性：tracing 初始化 + Prometheus 风格运行时指标。
//!
//! kvs 用 `AtomicU64` 做统计，这里延续同样的无锁思路，并额外输出
//! 标准 Prometheus 文本格式，方便被监控系统抓取——这是生产服务的常见要求。
//!
//! ## 关于 `Ordering::Relaxed`
//!
//! 计数器只做「单调递增的统计」，不参与任何其他数据的同步，也不用于做决策，
//! 所以最弱的内存序 `Relaxed` 就够了：它保证原子性（不会丢自增），
//! 但不建立跨线程的内存可见性顺序，代价最低。
//! 一旦要用计数器去「 gate 」别的内存操作（比如发布/消费标志），就必须升级到 Acquire/Release。

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

use crate::config::Config;
use crate::error::AppError;

/// 运行时指标（单调递增的原子计数器）。
///
/// 字段私有：只能通过 `inc_*` / getter 访问，避免外部直接赋值破坏单调性。
#[derive(Debug, Default)]
pub struct Metrics {
    requests: AtomicU64,
    transfers: AtomicU64,
    errors: AtomicU64,
}

impl Metrics {
    /// 记录一次 HTTP 请求。
    pub fn inc_requests(&self) {
        self.requests.fetch_add(1, Relaxed);
    }

    /// 记录一次成功转账。
    pub fn inc_transfers(&self) {
        self.transfers.fetch_add(1, Relaxed);
    }

    /// 记录一次错误响应。
    pub fn inc_errors(&self) {
        self.errors.fetch_add(1, Relaxed);
    }

    /// 当前请求数。
    pub fn requests(&self) -> u64 {
        self.requests.load(Relaxed)
    }

    /// 当前成功转账数。
    pub fn transfers(&self) -> u64 {
        self.transfers.load(Relaxed)
    }

    /// 当前错误数。
    pub fn errors(&self) -> u64 {
        self.errors.load(Relaxed)
    }

    /// 渲染为 Prometheus 文本格式。
    ///
    /// `std::fmt::Write` 与 `std::io::Write` 同名，所以上面用 `use ... as _` 匿名导入，
    /// 只为让 `writeln!(out, ...)` 能找到 trait 方法，又不占用 `Write` 这个名字。
    /// 往 `String` 写格式化文本 infallible，这里用 `let _ =` 显式忽略 Result 以满足 lint。
    pub fn to_prometheus(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "ledger_requests_total {}", self.requests());
        let _ = writeln!(out, "ledger_transfers_total {}", self.transfers());
        let _ = write!(out, "ledger_errors_total {}", self.errors());
        out
    }
}

/// 初始化 tracing 订阅者；重复调用（测试中）会返回错误，调用方可忽略。
///
/// - `EnvFilter` 解析 `RUST_LOG` 风格的过滤串（如 `ledger=debug,tower_http=info`）；
///   写错时退化为 `ledger=info`，不让一条配错的日志规则导致服务起不来。
/// - `registry().with(filter).with(layer)` 是 tracing-subscriber 的 **layer 组合**模式：
///   可按需叠加 stdout、JSON、OpenTelemetry 等多层，而不用替换全局 subscriber。
/// - 用 `try_init()` 而不是 `init()`：后者在已有全局 subscriber 时会 panic，
///   前者返回 `Err`，测试里多次初始化也安全。
pub fn init_tracing(config: &Config) -> Result<(), AppError> {
    let filter =
        EnvFilter::try_new(&config.log_filter).unwrap_or_else(|_| EnvFilter::new("ledger=info"));
    let registry = tracing_subscriber::registry().with(filter);
    if config.log_json {
        // JSON 格式便于容器日志采集（ELK / Loki）。
        registry.with(fmt::layer().json()).try_init()
    } else {
        registry
            .with(fmt::layer().with_target(false).compact())
            .try_init()
    }
    .map_err(|err| AppError::Config(format!("初始化 tracing 失败: {err}")))
}
