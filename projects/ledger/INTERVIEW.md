# ledger 面试答辩手册

> 与 [`kvs/INTERVIEW.md`](../kvs/INTERVIEW.md) 配套：kvs 证明「能写对 Rust 系统」，
> ledger 证明「能交付真实 Rust 服务」。这份文档聚焦后者——生态、事务、HTTP、测试工程。

---

## 0. 怎么用这份文档

### 45 秒电梯介绍（背熟）

> 「我做了两个互补的 Rust 项目。第一个 `kvs` 是从零实现的并发异步键值存储，练的是所有权、生命周期、trait、分片并发、WAL 和 tokio。第二个 `ledger` 是按生产标准做的异步 HTTP 账本服务：用 axum 提供 REST API 和 SSE 事件流，sqlx + SQLite 做事务转账与幂等，serde 做配置和 DTO，tracing 做结构化日志，并配了 proptest 属性测试和 criterion 基准。两个项目加起来，覆盖从语言核心到生产生态的完整能力面。」

### 三条答辩原则

1. **把两个项目当一套作品集讲**：先讲 kvs 的语言功底，再讲 ledger 怎么把它用在真实栈里。
2. **讲取舍而不是罗列 API**：面试官想听「为什么选 axum、为什么不直接用 ORM、为什么加写门」。
3. **主动承认边界**：这是 SQLite 单节点、非分布式真实账本；写门串行化牺牲了写并发。主动讲出来比被追问出来强。

---

## 1. 架构速览

```text
HTTP 请求
   │
   ▼
axum Router ──from_fn_with_state(request_context)──▶ 生成 request_id / 计时 / 指标
   │
   ├─ Json<DTO> extractor ──validate!(...) 宏 ──▶ 400 错误响应（AppError→IntoResponse）
   │
   ├─ State<AppState> ──▶ Db (sqlx::SqlitePool + 写门) ──▶ BEGIN → 幂等检查 → 条件更新 → INSERT → COMMIT
   │                                                       │
   │                                                       └─ 任一步失败 → tx drop 自动 ROLLBACK
   │
   └─ 成功后 publish(LedgerEvent) ──▶ broadcast ──▶ SSE /events（BroadcastStream）
                                                        │
                                                    客户端断开 → stream drop（取消安全）
```

关键文件索引：

| 文件 | 最值得讲的部分 |
| --- | --- |
| `src/db.rs` | `Db::connect`（WAL + busy_timeout）、`transfer`（事务/幂等/写门） |
| `src/api.rs` | `router`、`request_context` 中间件、`event_stream` |
| `src/error.rs` | `AppError` + `IntoResponse` 状态码映射 |
| `src/model.rs` | `Cents = i64`、`validate()`、`LedgerEvent` |
| `src/config.rs` | serde + TOML + clap 覆盖 |
| `src/telemetry.rs` | tracing 初始化、Prometheus 指标 |
| `src/macros.rs` | `validate!` 声明宏 |
| `tests/proptest.rs` | 8 条属性测试 |
| `benches/transfer.rs` | criterion 事务基准 |

---

## 2. 核心设计决策

### D1：金额为什么用 `i64` 分而不是 `f64`？

- `f64` 有二进制浮点误差（0.1 + 0.2 != 0.3），金融系统累积误差不可接受。
- 用「分」为单位的整数，`checked_add`/`checked_sub` 显式防溢出；数据库列用 `BIGINT CHECK (balance_cents >= 0)` 再加一道约束。
- 展示时再除以 100 格式化，内部绝不出现浮点。

### D2：为什么用 `sqlx` 而不是 ORM（Diesel）？

- `sqlx` 是**异步原生**的，直接和 tokio/axum 配合；查询就是参数化 SQL，不会被 ORM 的抽象遮蔽。
- `query_as::<_, Account>` 通过 `FromRow` 派生映射到领域模型，既有类型安全又保留 SQL 可控性。
- SQL 全部用 `.bind()` 传参，从机制上杜绝 SQL 注入（不是靠字符串拼接后转义）。
- 代价：手写 SQL、编译期查询检查需要数据库在线（我们用运行时 `query_as` 版本，避免 CI 依赖 DATABASE_URL）。

### D3：转账为什么额外加了「写门」？

- 现象：10 个并发转账直接跑，得到 `SQLITE_BUSY (code 5) database is locked`，500 错误。
- 根因：sqlx 的 `pool.begin()` 是 DEFERRED 事务，多个连接先读后写，锁升级为写锁时 SQLite 立即返回 BUSY，`busy_timeout` 对**锁升级**无效。
- 方案：`Db` 里加 `Arc<tokio::sync::Mutex<()>>` 写门，把「开事务 → 幂等检查 → 读写 → 提交」整段串行化；读操作不拿门，仍可并发。再配合 WAL 模式提升读写并发。
- 与 kvs 的呼应：和 `Engine` 的 `write_gate` 是同一类解法——**在业务层串行化写，换取一致性**。能同时讲清两个项目里的同类设计，非常有说服力。

### D4：幂等为什么用 `idempotency_key` + UNIQUE + 先查后写？

- 网络重试会让客户端重复提交同一笔转账。若没有幂等，用户点两次按钮就扣两次钱。
- 在事务内先按 `idempotency_key` 查：
  - 存在且 `from/to/amount` 一致 → 返回原 `Transfer`（不写任何数据）；
  - 存在但内容不同 → 409 `idempotency_conflict`（防止恶意复用别人的键）。
- 数据库层 `UNIQUE(idempotency_key)` 是最终防线：即使应用层竞态，也只可能有一个成功。

### D5：为什么选 axum 而不是 actix-web？

- axum 构建在 tokio + hyper 之上，与项目里其它 tokio 组件（写门、broadcast、优雅关闭）天然一致；状态共享用 `State` extractor，类型安全且无需全局可变状态。
- `IntoResponse` trait 让错误映射集中在 `error.rs`，handler 只写 `Result<T, AppError>`。
- actix-web 有自己的 actor runtime，性能很好但模型更重；对这个项目 axum 的组合性更合适。

### D6：SSE 为什么不用 WebSocket？

- 账本事件是**单向推送**（服务器 → 客户端），SSE 基于普通 HTTP，天然支持代理、断线重连（`Last-Event-ID`）、鉴权复用现有中间件。
- WebSocket 适合双向高频通信（聊天、协同编辑），这里用不上双向能力，增加复杂度不划算。
- 实现上用 `Sse<impl Stream>` + `BroadcastStream`，展示 Rust 异步生态的组合性；`keep_alive` 防止代理因空闲断连。

### D7：为什么用 `tracing` 而不是 `log`？

- `tracing` 支持**结构化字段**（`request_id = %id, status = %status, elapsed_ms`），日志可被 Loki/ELK 直接索引；`log` 只能拼字符串。
- span 概念能表达异步任务的上下文传播（本项目的 request_id 中间件就是简化版）。
- `tracing-subscriber` 一键切换 JSON / compact 输出，配置由 `Config.log_json` 控制。

### D8：为什么同时用 proptest 和 criterion？

- 两者解决不同问题：**proptest 验证正确性**（对生成的成百上千组输入检查不变量），**criterion 测量性能**（统计分布、置信区间、回归检测）。
- 例：`id_validator_rejects_overlong` 让框架生成 65~100 字符的 id，验证校验不会漏；`transfer_with_transaction` 基准给出 ~541 µs/次的真实事务成本。
- 端到端测试（`tests/api.rs`）再补上「真实 HTTP + 真实 SQLite」的链路覆盖，三层测试各司其职。

### D9：为什么用 `macro_rules!` 而不用函数做校验？

- 校验失败需要**从调用点提前 `return Err`**，函数做不到改变调用方控制流；宏在编译期展开成 `if !cond { return Err(...) }`，消除了每个 handler 里的重复样板。
- 宏的 `format!` 风格参数（`$($msg:tt)+`）支持带插值的错误消息。
- 代价：宏没有类型检查、错误信息不如函数友好，所以只用于极简的样板消除（见 `macros.rs`）。

### D10：为什么错误响应要集中在 `AppError` + `IntoResponse`？

- 每个 handler 只返回 `Result<T, AppError>`，`?` 一路传播（sqlx 错误通过 `#[from]` 自动转换）；HTTP 状态码与 JSON 错误体只在一处定义，不会出现各 handler 返回格式不一致。
- 500 错误对外只暴露通用文案，内部细节写进 tracing 日志，避免泄露数据库结构。

### D11：为什么配置要分 TOML + clap 两层？

- TOML 适合表达结构化配置且可读；clap 适合部署时用命令行快速覆盖（容器场景尤其常见）。
- 两者都反序列化到同一个 `Config` 结构体，`apply_cli()` 做覆盖，逻辑简单可测。

### D12：为什么 `AppState` 用 `Arc<Metrics>` 而不是 `Metrics`？

- `Metrics` 内部是 `AtomicU64`，原子类型不实现 `Clone`；而 axum 的 `State` 提取要求状态可克隆。
- 用 `Arc<Metrics>` 包一层，克隆 `AppState` 只增加引用计数，所有 handler 共享同一组计数器。手写这个结构比 derive Clone 更精确（与 kvs 的 `Engine` 手写 Clone 同一思路）。

---

## 3. 高频追问 Q&A

### A. axum / HTTP

**Q1：axum 的 extractor 是怎么工作的？为什么 `State` 能拿到共享状态？**
> Extractor 是实现 `FromRequestParts` / `FromRequest` 的类型，axum 在调用 handler 前按参数类型依次从请求里提取。`State<AppState>` 从 router 的 `.with_state(state)` 里取出克隆的句柄；`Path` 从路由参数提取，`Query` 反序列化查询串，`Json` 读取并反序列化请求体（失败自动返回 400）。类型系统保证 handler 只声明自己需要的输入。

**Q2：`IntoResponse` 的作用？如何给自定义错误统一映射状态码？**
> 实现 `impl IntoResponse for AppError`，返回 `(StatusCode, Json<ErrorBody>)`。这样 handler 可以直接 `Result<T, AppError>`，框架自动转换；状态码、错误码、日志级别集中在 `status_and_code()` 一处维护。

**Q3：中间件 `from_fn_with_state` 和 `from_fn` 的区别？**
> `from_fn` 包装无状态中间件；`from_fn_with_state` 额外把 `AppState` 注入中间件，我们的 `request_context` 需要访问 `Metrics` 计数器，所以用后者。中间件里 `next.run(request).await` 前后可以分别做预处理与后处理（生成 request_id、计时、写响应头）。

**Q4：SSE 的取消安全是什么意思？怎么写才算安全？**
> 取消安全指「任务被中途取消时，不会留下半更新状态或资源泄漏」。`event_stream` 返回的 `Stream` 在客户端断开时被 axum drop，`broadcast::Receiver` 随之释放；我们没有在 `select!` 里持有跨 await 的可变借用，也没有在 stream 里缓存半条消息。所以取消只意味着「不再收事件」，不影响账本状态。

**Q5：`impl Stream` 作为返回类型有什么好处？和 `Box<dyn Stream>` 比？**
> `impl Stream` 是不透明类型（opaque type）：调用方知道它实现了 `Stream` 但看不到具体类型，编译器仍然单态化、零虚表调用；`Box<dyn Stream>` 是动态分发，有一次间接调用且需要堆分配，但可以在运行时切换不同实现。这里实现固定，用 `impl Stream` 更合适。

### B. sqlx / 事务 / SQLite

**Q6：`sqlx::Transaction` 如何保证崩溃/异常时回滚？**
> `Transaction` 实现了 RAII：离开作用域时 drop 会发起 ROLLBACK。代码里任何 `?` 返回 Err 都会提前结束函数、drop tx，因此不会出现「扣了款没写流水」的中间状态。显式 `tx.commit()` 成功后事务才落地。

**Q7：为什么 SQL 要用 `.bind()` 而不是 `format!` 拼字符串？**
> `format!` 拼接会把用户输入当 SQL 代码执行（注入攻击）。`.bind()` 走数据库驱动的参数化查询协议，值永远只是值。这也是用 `sqlx::query(...).bind(...)` 而不是拼字符串的根本原因。

**Q8：SQLite 的 `database is locked` 是怎么解决的？**
> 见 D3。核心是理解 DEFERRED 事务的锁升级不受 `busy_timeout` 保护，因此用业务层写门串行化写事务，并启用 WAL 模式让读不阻塞写。

**Q9：`migrate!` 宏为什么能在编译期读 SQL 文件？**
> `sqlx::migrate!("./migrations")` 是过程宏，编译期读取目录里的 SQL 文件并生成嵌入的迁移列表，运行时无需携带 `.sql` 文件；文件名里的版本号决定执行顺序，`CREATE TABLE IF NOT EXISTS` 保证幂等。

**Q10：为什么 `max_connections(8)` 还要写门？**
> 连接池解决的是「复用连接、降低建连开销」，不是「允许并发写 SQLite」。SQLite 的文件级写锁决定同一时刻只有一个写者，所以池大小与写并发是两件事。

### C. serde / 配置

**Q11：`#[serde(default)]` 在这有什么用？**
> 让 DTO/配置里缺省字段有默认值：`initial_cents` 不传则为 0，`max_body_bytes` 不配则用函数返回的默认常量。避免客户端漏字段就 400。

**Q12：`FromRow` 派生宏做了什么？**
> `sqlx::FromRow` 为结构体生成「从数据库行按列名取值」的代码，字段名与 SELECT 列对齐即可。比手写逐列 `row.try_get` 简洁，且列名不匹配在编译期/运行时都能发现。

**Q13：为什么 `Config` 既要 Serialize 又要 Deserialize？**
> Deserialize 用于读 TOML；Serialize 便于把当前生效配置输出（排障时能看到程序实际用的值），也方便写测试。不是必需，但成本为零（`derive`）。

### D. 可观测性

**Q14：request_id 是怎么贯穿一次请求的？**
> 中间件读取 `x-request-id` 请求头或生成 UUID，插入 `Request::extensions()` 并写入响应头；`create_transfer` 用 `Extension<RequestId>` extractor 取出来放进 tracing 事件字段。这样日志可以按 request_id 串联整条链路。

**Q15：为什么 500 错误不把 `message` 原样返回？**
> `AppError::Database` 的 `Display` 可能含 SQL 语句或表结构，泄露给客户端有安全风险。内部错误只返回通用文案，细节写进 `tracing::error!`。

### E. 测试与基准

**Q16：proptest 和普通单元测试的区别？怎么设置用例数？**
> 单元测试验证固定样例；proptest 按策略生成输入并缩小失败用例（shrinking），验证「性质」。默认每个属性跑 256 个案例，可通过 `PROPTEST_CASES` 环境变量调整。它特别适合校验函数、解析器、序列化往返这类「不变量明确」的代码。

**Q17：criterion 比 `std::time::Instant` 手写计时好在哪？**
> criterion 做预热、多次采样、统计分布与置信区间，还能检测性能回归；手写计时容易受冷启动、JIT/缓存影响，数字不可靠。

**Q18：端到端测试为什么用 `oneshot` 而不是真起服务器？**
> `tower::ServiceExt::oneshot` 直接驱动 Router，完整走 extractor → 中间件 → handler → sqlx，但不用绑端口、不用进程间通信，测试更快更稳；需要真实网络栈时再起 `axum::serve` 做少量 smoke test。

### F. 综合 / 两个项目

**Q19：kvs 和 ledger 最大的区别是什么？**
> kvs 是「从零造轮子」：协议、存储、WAL、并发都自己写，证明理解 Rust 的底层机制；ledger 是「用生态造服务」：axum/sqlx/serde/tracing 都是生产标准库，证明能把能力落到真实工程。一个证明深度，一个证明广度。

**Q20：这两个项目如果继续扩展成分布式系统，你会怎么做？**
> 把 `WalRecord` / `LedgerEvent` 抽象成复制日志，用 Raft 保证多副本一致；账本按账户分片，跨分片转账用两阶段提交或 saga；用 `tokio::sync::mpsc` 做节点间消息，把现在的写门替换成「全局序号 + 分片并行执行」。会涉及 CAP 取舍、幂等重放、时钟与租约——这是下一步的进阶方向。

**Q21：写门串行化会不会成为瓶颈？怎么优化？**
> 会。当前单节点 SQLite 下写吞吐约 1848 ops/s（含 fsync）。优化方向：按账户分片并行（不同分片之间无锁）、批量提交（group commit）、换成 PostgreSQL 并用行级锁、把幂等检查放到 Redis 前置。面试时讲「知道瓶颈在哪、有哪些取舍」比「声称高并发」更重要。

---

## 4. 真实踩坑记录

1. **axum 0.8 路由语法**：早期按 0.7 写 `/accounts/:id`，0.8 改为 `{id}`。→ 按编译错误修正，并注意到依赖大版本升级会改语法。
2. **`SseEvent::json()` 不存在**：axum 0.8 的 `Event` 没有便捷 JSON 方法。→ 改用 `serde_json::to_string` + `SseEvent::default().data(...)`。
3. **`Request` 缺泛型**：中间件签名用了 `axum::http::Request`，0.8 需要 `axum::extract::Request`（已绑定 Body 类型）。→ 换 import。
4. **`StreamExt::filter_map` 同步 vs 异步**：`tokio_stream` 的版本要求同步闭包返回 `Option`，`futures` 的版本要求返回 Future。→ 按实际 trait 实现改同步闭包。
5. **`Metrics` 不实现 Clone**：`AppState` derive Clone 失败，因为原子类型不可克隆。→ 改成 `Arc<Metrics>`，手写共享语义。
6. **SQLite `database is locked`**：并发转账 500。→ 定位 DEFERRED 事务锁升级，加写门 + WAL（见 D3），测试重跑全绿。

> 答辩时讲第 6 个最有价值：它体现「从报错现象 → 读文档定位根因 → 设计层修复」的完整排查能力。

---

## 5. 面试叙事：如何把两个项目讲成一套

建议按这个顺序讲（约 3 分钟）：

1. **开头一句话**：「我做了两个互补项目，一个练语言内核，一个练生产生态。」
2. **kvs（90 秒）**：零拷贝协议 → 分片并发 → 写顺序门 → WAL/Drop 刷盘 → 崩溃恢复。重点讲「为什么写要全局有序」。
3. **ledger（90 秒）**：axum 分层 → serde 配置/DTO → sqlx 事务与幂等 → 写门解决 SQLite BUSY → tracing/SSE → proptest/criterion。重点讲「真实服务的正确性靠事务与幂等，可观测性靠 tracing，信心靠测试」。
4. **收尾**：「两个项目里都有写门，说明我理解一致性在内存和数据库两种场景下的共性问题；一个零 unwrap，一个有完整错误映射，说明我重视错误处理。」

### 简历条目示例

> **kvs｜并发异步键值存储引擎**（个人项目，Rust）
> - 自研 RESP 协议、分片 RwLock、WAL + CRC32 + 崩溃恢复，tokio 异步 TCP 服务；库代码零 unwrap，clippy -D warnings 全绿。
>
> **ledger｜异步 HTTP 账本服务**（个人项目，Rust）
> - axum + sqlx(SQLite) + serde + tracing；事务转账、幂等键、SSE 事件流、request_id 链路日志；
> - 写门串行化解决 SQLite 并发锁升级，8 条 proptest 属性 + criterion 基准（~541µs/事务），端到端测试覆盖余额守恒与幂等。

### 现场演示脚本

```bash
# 启动服务
cargo run -p ledger --release -- --db sqlite://demo.db

# 另开终端：创建账户、转账、看余额与流水
curl -sS -X POST 127.0.0.1:3000/accounts -H 'content-type: application/json' \
  -d '{"id":"alice","owner":"Alice","initial_cents":10000}'
curl -sS -X POST 127.0.0.1:3000/transfers -H 'content-type: application/json' \
  -d '{"from_account":"alice","to_account":"bob","amount_cents":2500,"idempotency_key":"tx-1"}'
curl -sS 127.0.0.1:3000/accounts/alice
curl -sS 127.0.0.1:3000/metrics

# 跑测试与基准
cargo test -p ledger
cargo bench -p ledger --bench transfer
```

---

## 6. 继续扩展的方向

| 方向 | 新知识点 |
| --- | --- |
| 拆成多 crate（api / domain / infra） | workspace 依赖管理、可见性边界、编译缓存 |
| 用 PostgreSQL 替换 SQLite | sqlx 的池化、行级锁、迁移回滚、连接隔离级别 |
| 手写过程宏生成 DTO | `syn` / `quote` / `proc_macro` |
| OpenAPI 文档 | `utoipa` / `axum-openapi`、文档即测试 |
| Raft 复制与跨分片转账 | 共识算法、幂等重放、两阶段提交 |
| 混沌测试与故障注入 | `toxiproxy`、超时/重试/熔断、可观测性联动 |
