# ledger —— 异步 HTTP 账本服务（Rust 练手项目 #3）

> 许可证：非商业使用免费，商业使用（含商业培训）须事先书面授权 —— 见仓库根目录 [`LICENSE`](../../LICENSE)。

一个按**生产服务**标准组织的 Rust 项目：用 `axum` 提供 REST API，用 `sqlx` 操作 SQLite，用 `serde` 做配置与 JSON DTO，用 `tracing` 做结构化日志，支持 SSE 实时事件流、事务转账、幂等重试、属性测试与基准测试。

它与 [`projects/kvs`](../kvs) 是**互补关系**：

| 项目 | 练什么 | 覆盖的能力面 |
| --- | --- | --- |
| `kvs` | Rust 语言与系统功底 | 所有权 / 生命周期 / trait / 并发 / 异步 / WAL / 零拷贝 / 零 unwrap |
| `ledger` | 生产生态与工程实践 | axum / sqlx / serde / tracing / SSE / 属性测试 / 基准测试 / 分层与中间件 |

两者合起来，覆盖「能写正确的 Rust 系统」+「能交付真实 Rust 服务」两层面。面试问答见 [`INTERVIEW.md`](./INTERVIEW.md)。

## 快速开始

```bash
# 启动（默认 127.0.0.1:3000，SQLite 文件 ledger.db，自动迁移）
cd /Users/zongge/rust/learn_rust
cargo run -p ledger

# 指定配置与监听地址（CLI 覆盖配置文件）
cargo run -p ledger -- --config ledger.toml --bind 127.0.0.1:8080 --db sqlite://demo.db

# 转账演示
curl -X POST 127.0.0.1:3000/accounts -H 'content-type: application/json' \
  -d '{"id":"alice","owner":"Alice","initial_cents":10000}'
curl -X POST 127.0.0.1:3000/accounts -H 'content-type: application/json' \
  -d '{"id":"bob","owner":"Bob","initial_cents":0}'
curl -X POST 127.0.0.1:3000/transfers -H 'content-type: application/json' \
  -d '{"from_account":"alice","to_account":"bob","amount_cents":2500,"idempotency_key":"tx-1"}'
curl 127.0.0.1:3000/accounts/alice         # 余额 7500
curl 127.0.0.1:3000/accounts/bob/transfers # 流水

# SSE 实时事件流（另开终端）
curl -N 127.0.0.1:3000/events

# 指标与探针
curl 127.0.0.1:3000/metrics
curl 127.0.0.1:3000/healthz
```

`ledger.toml`（可选，所有字段都有默认值）：

```toml
bind = "127.0.0.1:3000"
database_url = "sqlite://ledger.db"
log_filter = "ledger=info,tower_http=info"
log_json = false
max_body_bytes = 65536
```

## API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/healthz` | 存活探针 |
| `GET` | `/metrics` | Prometheus 风格指标 |
| `POST` | `/accounts` | 创建账户（`id`, `owner`, `initial_cents`） |
| `GET` | `/accounts` | 账户列表 |
| `GET` | `/accounts/{id}` | 查询单个账户 |
| `GET` | `/accounts/{id}/transfers?limit=20` | 查询流水 |
| `POST` | `/transfers` | 事务转账（`from_account`, `to_account`, `amount_cents`, `idempotency_key`） |
| `GET` | `/events` | SSE 实时转账事件流 |

错误统一返回 JSON：`{"code":"insufficient_funds","message":"余额不足"}`，并映射为 400 / 404 / 409 / 500。

## 项目结构

```text
projects/ledger
├── Cargo.toml
├── README.md
├── INTERVIEW.md            # 面试追问与回答、设计取舍
├── migrations/
│   └── 20260101000001_init.sql   # sqlx::migrate! 编译期嵌入
├── benches/transfer.rs     # criterion 基准
├── tests/
│   ├── api.rs              # 端到端：Router + 临时 SQLite
│   └── proptest.rs         # 属性测试（8 条不变量）
└── src/
    ├── lib.rs              # 模块导览
    ├── main.rs             # CLI + 启动 + 优雅关闭
    ├── config.rs           # serde + TOML + clap 分层配置
    ├── model.rs            # 领域模型与 DTO（金额用整数分）
    ├── error.rs            # thiserror + axum IntoResponse
    ├── macros.rs           # macro_rules! 校验宏
    ├── db.rs               # sqlx 连接池、迁移、事务转账、写门
    ├── events.rs           # broadcast 事件总线
    ├── state.rs            # 共享 AppState
    ├── telemetry.rs        # tracing 初始化 + Prometheus 指标
    └── api.rs              # axum 路由、中间件、SSE 流
```

## Rust 特性与生产生态对照

| 目标 | 代码位置 | 体现 |
| --- | --- | --- |
| **serde** | `config.rs` `model.rs` | TOML 配置、JSON DTO、`#[serde(default)]`、`FromRow` 派生 |
| **axum** | `api.rs` | 路由、`State`/`Path`/`Query`/`Json`/`Extension` extractor、`from_fn_with_state` 中间件、`Sse`、`IntoResponse` |
| **sqlx** | `db.rs` | 连接池、`migrate!` 编译期迁移、`query_as` 类型映射、`Transaction` 与 RAII 回滚、参数绑定防注入 |
| **tracing** | `telemetry.rs` `api.rs` | EnvFilter、JSON/compact 输出、request_id 贯穿、耗时与状态码结构化日志 |
| **取消安全 / Stream** | `api.rs::event_stream` | `Sse<impl Stream>` + `BroadcastStream`、`keep_alive`、客户端断开即 drop |
| **macro_rules!** | `macros.rs` | `validate!` 在调用点 `return Err`，`validation_error!` 格式化转发 |
| **proptest** | `tests/proptest.rs` | 8 条属性：校验规则、JSON 往返、幂等自反性 |
| **criterion** | `benches/transfer.rs` | 事务转账吞吐基准，`to_async` + 原子幂等键 |
| **错误处理** | `error.rs` | 领域错误 → HTTP 状态码/错误码，`#[from]` 错误链 |
| **整数金额** | `model.rs` | `Cents = i64`（分），`checked_add` 防溢出，绝不用浮点存钱 |
| **事务与并发** | `db.rs` | SQLite 写门串行化、WAL 模式、条件更新防透支 |
| **优雅关闭** | `main.rs` | `axum::serve().with_graceful_shutdown(Ctrl-C)` |

## 实测数据

```text
# macOS，SQLite 文件数据库，事务转账（含 WAL 写盘）
cargo bench -p ledger --bench transfer
transfer_with_transaction   time: [525.34 µs 541.06 µs 553.27 µs]   ≈ 1848 ops/s
```

这个数字体现的是**真实持久化事务**的成本（对比 kvs 内存引擎约 23 万 ops/s），面试时可据此讨论「持久性 vs 吞吐」的权衡。

## 测试与质量门禁

```bash
cargo test -p ledger                 # 10 端到端 + 8 属性 + 1 文档测试
cargo bench -p ledger --bench transfer -- --test   # 基准冒烟
cargo run -p ledger -- --db sqlite://demo.db

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo build --workspace --release
```

## 两个项目合起来的能力地图

```text
kvs（语言与系统）                    ledger（生态与工程）
─────────────────                    ─────────────────
所有权/生命周期/零拷贝                serde/axum/sqlx/tracing
trait/泛型/依赖注入                  REST/中间件/SSE/优雅关闭
并发(Arc/RwLock/原子)/异步tokio       事务/幂等/属性测试/基准
WAL/崩溃恢复/RAII                   配置分层/错误映射/可观测性
```

这正是 Rust 后端 / 基础设施岗位的两大块能力：**写对**并发系统，**交付**生产服务。
