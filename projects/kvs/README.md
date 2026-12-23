# kvs —— 并发异步键值存储服务（Rust 练手项目 #2）

> 许可证：非商业使用免费，商业使用（含商业培训）须事先书面授权 —— 见仓库根目录 [`LICENSE`](../../LICENSE)。

一个用 Rust 从零实现的迷你数据库：自研 RESP 风格协议、分片并发存储、TTL 过期、WAL 预写日志与崩溃恢复、tokio 异步 TCP 服务。

它是 `projects/calc`（Level 1，单线程表达式计算器）之后的 **Level 2/3 进阶项目**：把 Rust 的核心特性用在一个**有状态、有并发、有 IO、有持久性**的真实系统里。面试答辩用的高频问题与完整回答见 [`INTERVIEW.md`](./INTERVIEW.md)。

```text
TCP 字节流 ──protocol::parse──▶ Resp<'a> ──TryFrom──▶ Command<'a>
                                                        │
                              ┌─────────────────────────┴─────────────────────────┐
                              ▼                                                   ▼
                     engine::execute（写顺序门）                          stats（AtomicU64）
                        │                  │
                        ▼                  ▼
              WAL（单写者 + CRC32 + Drop 刷盘）            ShardedStore（N 个 RwLock 分片）
```

## 快速开始

```bash
# 启动服务（纯内存）
cargo run -p kvs -- --addr 127.0.0.1:6379

# 启动服务并开启 WAL 持久化（崩溃/重启后可恢复）
cargo run -p kvs -- --addr 127.0.0.1:6379 --wal /tmp/kvs.wal --shards 16

# 另开终端，用 nc 手工发 RESP 命令
# RESP（Redis Serialization Protocol）
# 本命令等价于依次发送这两条命令：
# SET k v
# GET k
# nc 是 netcat 的缩写，是一个通用的网络工具，被称为“网络瑞士军刀”。
# 它可以建立 TCP/UDP 连接、发送数据、监听端口、扫描端口等。在这里，
# 它的作用很简单：把 printf 输出的字节流原样通过 TCP 连接发送给 Redis 服务器，并把服务器的回复打印到终端
printf '*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n*2\r\n$3\r\nGET\r\n$1\r\nk\r\n' | nc 127.0.0.1 6379
# 输出：+OK\r\n$1\r\nv\r\n

# 一键演示：8 任务并发写 8000 条 + TTL + 并发 INCR + WAL 崩溃恢复
cargo run -p kvs --release --example showcase

# 编译正式二进制
cargo build --release -p kvs
./target/release/kvs --addr 127.0.0.1:6379 --wal /tmp/kvs.wal
```

命令行参数（`--help` 可查看）：

| 参数 | 默认值 | 说明 |
| --- | --- | --- |
| `--addr` | `127.0.0.1:6379` | 监听地址 |
| `--shards` | `16` | 分片数（按 key 哈希分散锁竞争） |
| `--wal` | 无 | WAL 文件路径；不指定则纯内存 |
| `--sync-wal` | `false` | 每条记录 `fsync`（强持久、低吞吐） |
| `--gc-interval` | `10` | 后台过期清理间隔（秒） |

## 支持的命令

RESP 数组格式，命令名大小写不敏感，支持单连接**流水线**（一次写多条命令）。

| 命令 | 示例 | 返回 |
| --- | --- | --- |
| `PING` | `*1\r\n$4\r\nPING\r\n` | `+PONG` |
| `SET key value [EX secs]` | `SET k v EX 60` | `+OK` |
| `GET key` | `GET k` | bulk 字符串或 `$-1` |
| `DEL key [key ...]` | `DEL a b` | 删除的有效条目数 |
| `EXISTS key` | `EXISTS k` | `0` / `1` |
| `INCR key` | `INCR counter` | 自增后的整数 |
| `TTL key` | `TTL k` | 剩余秒数 / `-1`（永不过期）/ `-2`（不存在） |
| `KEYS pattern` | `KEYS user:*` | bulk 字符串数组（`*` / `?` 通配符） |
| `FLUSHDB` | `FLUSHDB` | `+OK` |
| `INFO` | `INFO` | 统计信息文本 |
| `SHUTDOWN` | `SHUTDOWN` | `+OK` 后触发优雅关闭 |

## 项目结构

```text
projects/kvs
├── Cargo.toml
├── README.md              # 本文件
├── INTERVIEW.md           # 面试高频追问与完整回答、设计决策、扩展方向
├── examples/
│   └── showcase.rs        # 一键演示并发写、TTL、INCR、WAL 恢复
├── src/
│   ├── lib.rs             # crate 根与模块导览
│   ├── main.rs            # clap CLI、WAL 恢复、后台 GC、优雅关闭
│   ├── error.rs           # 顶层错误聚合 KvsError
│   ├── protocol.rs        # 零拷贝 RESP 解析/编码（Cow、生命周期、边界防护）
│   ├── command.rs         # Command 枚举与 TryFrom 参数校验
│   ├── engine.rs          # 命令分派、写顺序门、WAL 联动、泛型依赖注入
│   ├── server.rs          # tokio 异步 TCP、流水线、select! 优雅关闭
│   ├── stats.rs           # AtomicU64 无锁统计
│   ├── store/
│   │   ├── mod.rs         # Storage trait + ShardedStore 分片并发实现
│   │   ├── entry.rs       # Entry / Ttl 建模
│   │   └── glob.rs        # KEYS 通配符匹配
│   └── wal.rs             # 帧编解码、CRC32、后台单写者、Drop 刷盘、崩溃恢复
└── tests/
    ├── protocol.rs        # 零拷贝、流水线、畸形输入、深度/长度上限
    ├── engine.rs          # 命令校验、TTL、并发原子性、故障注入、恢复
    ├── wal.rs             # CRC、损坏尾部截断、Drop 刷盘
    └── server.rs          # TCP 端到端、流水线、并发客户端、SHUTDOWN
```

## 这个项目练到了哪些 Rust 特性
Cow 是 Rust 标准库中的一种写时克隆（Clone-on-Write）智能指针。
它可以在“借用数据”和“拥有数据”之间灵活切换，核心目的是延迟克隆：只在真正需要修改数据时才进行复制，从而避免不必要的内存分配。
Cow 实现了 Deref，因此你可以像使用普通引用一样直接调用只读方法，不会触发克隆
Cow 常用于函数参数或结构体字段，当你不确定是否需要修改数据，或者希望在只读场景下避免复制开销时，它是一个很好的选择。
| 特性 | 代码位置与体现 |
| --- | --- |
| **所有权 / 借用 / 生命周期** | `protocol::parse<'a>(&'a [u8]) -> Result<Option<(Resp<'a>, usize)>, _>` 全程零拷贝；`command::Command<'a>` 借出 `Cow<'a, str>`；测试验证切片指针仍在输入缓冲区内 |
| **Cow 智能指针** | `Resp<'a>` 用 `Cow<'a, [u8]>` / `Cow<'a, str>`：解析时 `Borrowed`，构造响应时按需 `Owned` |
| **枚举 + 模式匹配** | `Resp`、`Command`、`WalRecord`、`Ttl`、`Entry`、`KvsError` 全用带数据的枚举建模，状态机解析与 exhaustive `match` |
| **trait / 泛型 / 关联类型** | `Storage` trait 的 `type Error`；`Engine<S: Storage<Error = StorageError>>` 静态分发 + 依赖注入（测试注入 `FailingStore`）；手写 `Clone` 避免多余 `S: Clone` 约束 |
| **错误处理** | 各模块领域错误 + `thiserror` `#[from]` 聚合、`?` 传播；workspace clippy 强制库代码零 `unwrap` / `expect` / `panic` |
| **并发与 Send / Sync** | `Arc<ShardedStore>` + 每片 `RwLock<HashMap>`、`Arc<AtomicU64>` 无锁统计、`Mutex<()>` 写顺序门、`Send + Sync` 编译期保证无数据竞争 |
| **异步 tokio** | `tokio::spawn` 每连接一任务、`select!` 复用 accept/任务结束/停机信号、`watch` 广播、`JoinSet` 管理、`timeout` 空闲控制、`AsyncReadExt::read_buf` |
| **RAII / Drop** | `WalWriter::drop` 兜底刷盘：drop channel sender → 后台写线程排空 → `sync_all` → `join` |
| **迭代器与惰性** | `windows(2).position()` 找 CRLF、`collect::<Result<Vec<_>, _>>()`、`filter_map`、`retain`、`(min..=max).contains()` |
| **const fn / 位运算** | `const CRC_TABLE` 在编译期生成 IEEE CRC32 查表 |
| **类型级不变量** | `NonZeroUsize` 做分片数，排除除零，CLI 用 `NonZeroUsize::MIN` 兜底避免 `unwrap` |
| **宏** | `#[derive]`、`clap` derive、`thiserror` derive |
| **工程化** | workspace 共享 lint、`cargo fmt`、`cargo clippy -D warnings`、集成/端到端/文档测试、GitHub Actions CI |

## 实测数据（macOS，`cargo run --release --example showcase`）

```text
[1] 8 任务并发写入 8000 条: 35.4ms (225844 ops/s)
[2] TTL 惰性删除生效
[3] 8 任务并发 INCR 1000 次 = 1000
[4] INFO: commands=9003, writes=9001, errors=0
[5] WAL 恢复 9001 条 / 373055 字节: 29.0ms
[6] 数据与计数器均完整恢复
```

> 这是引擎层（含 WAL 写队列，刷盘到 OS 页缓存）的数字，不含网络与 `fsync`；开启 `--sync-wal` 后吞吐会显著下降，见 [`INTERVIEW.md`](./INTERVIEW.md) 的持久性权衡。

## 测试与质量门禁

```bash
cargo test -p kvs                 # 3 个单元测试 + 22 个集成/端到端测试 + 1 个文档测试
cargo test -p kvs --test server   # TCP 端到端测试
cargo run -p kvs --example showcase

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo build --workspace --release
```

## 还能继续加什么

按难度递增，每加一个都会逼出新的 Rust 特性：

1. **WAL 段文件滚动 + Compaction**：`BufReader` 链式迭代多个段文件，练 `Iterator` 组合与文件句柄 RAII。
2. **并发过期清理的锁粒度优化**：把过期 key 收集与删除分离，减少写锁持有时间。
3. **客户端连接池与 backpressure**：有界 `mpsc::channel` + `tokio::sync::Semaphore`，练异步背压。
4. **Raft 复制**：把 `WalRecord` 作为日志条目广播，练状态机复制与异步网络。
5. **零拷贝协议解析改用 `bytes::BytesMut`**：把 `Vec::drain` 的 O(n) 前移换成 `advance`，练外部 crate 与字节缓冲区设计。
