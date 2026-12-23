//! sqlx 数据层：连接池、迁移与事务转账。
//!
//! ## 为什么事务是这里的重点
//!
//! 转账必须原子：扣款、加款、写流水要么全成功，要么全回滚。
//! 用 `sqlx::Transaction` + `commit()` 保证这一点；中途任何 `?` 返回 Err，
//! transaction drop 时自动 ROLLBACK（RAII 在异步里同样成立）。
//!
//! ## 幂等
//!
//! `POST /transfers` 可能被客户端重试。用 `idempotency_key` 的 UNIQUE 约束 +
//! 事务内先查后写：相同键 + 相同内容返回原转账；相同键 + 不同内容返回 409。
//!
//! ## 三个容易踩的 sqlx / SQLite 细节
//!
//! 1. `query_as::<_, Account>` 的第一个泛型参数是「输出类型」，`_` 让编译器根据
//!    返回的 `Result<Option<Account>, _>` 推断；`Account` 派生了 `sqlx::FromRow`，
//!    因此列名与字段名匹配时无需手写行映射。
//! 2. 在事务里执行语句要传 `&mut *tx` 而不是 `&mut tx`：`Transaction` 本身不实现
//!    `Executor`，解引用后得到内部的 `&mut SqliteConnection` 才实现；这样 sqlx
//!    也无法在拿到连接后偷偷再调用 `tx.commit()`，保证借用安全。
//! 3. 参数化查询用 `.bind(...)` / `?` 占位符，绝不拼字符串，从根上杜绝 SQL 注入。

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Pool, Sqlite, SqlitePool};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::error::AppError;
use crate::model::{now_secs, Account, CreateAccountRequest, Transfer, TransferRequest};

/// 数据库连接池封装。
///
/// SQLite 同一时刻只允许一个写者，而 sqlx 的 `pool.begin()` 是 DEFERRED 事务：
/// 多个事务先读后写时，锁升级会立即返回 `SQLITE_BUSY`（busy_timeout 对此无效）。
/// 因此用一个异步写门把业务层的写事务串行化；读操作不受影响，仍可并发。
///
/// 这里的写门与 `kvs` 的 `Engine::write_gate` 是同一个思路（读并行、写串行），
/// 但用的是 `tokio::sync::Mutex` 而非 `std::sync::Mutex`：写门需要**跨 `.await` 持有**，
/// `std::MutexGuard` 不是 `Send`，跨 await 会直接编译不过；Tokio 的异步互斥锁则专为
/// 这种场景设计，等锁时让出任务而不是阻塞工作线程。
#[derive(Debug, Clone)]
pub struct Db {
    pool: SqlitePool,
    /// `Arc` 包裹使得 `Db::clone()` 后所有副本共享同一把门，否则并发就失去意义。
    write_gate: Arc<Mutex<()>>,
}

impl Db {
    /// 连接数据库；WAL 模式提升读写并发，`busy_timeout` 等待普通锁竞争。
    ///
    /// - `create_if_missing(true)`：首次启动时自动创建 SQLite 文件；
    /// - `SqliteJournalMode::Wal`：写事务追加到 WAL 文件，读事务可继续读旧快照，
    ///   读写不再互相阻塞（默认 DELETE 模式下写会阻塞所有读）；
    /// - `busy_timeout(5s)`：普通锁冲突时 SQLite 自己重试等待 5 秒；
    /// - `max_connections(8)`：池大小上限，复用连接避免每次请求都打开/关闭文件。
    pub async fn connect(database_url: &str) -> Result<Self, AppError> {
        let options = SqliteConnectOptions::from_str(database_url)
            .map_err(|err| AppError::Config(format!("非法数据库 URL: {err}")))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await?;
        Ok(Self {
            pool,
            write_gate: Arc::new(Mutex::new(())),
        })
    }

    /// 运行编译期嵌入的迁移（`sqlx::migrate!` 在编译期读取 migrations 目录）。
    ///
    /// 宏会把 SQL 文件编译进二进制，因此部署时不需要额外携带 migrations 目录。
    /// sqlx 用 `_sqlx_migrations` 表记录已执行的版本，重复调用是幂等的（已跑过的跳过）。
    pub async fn migrate(&self) -> Result<(), AppError> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    /// 创建账户。
    ///
    /// 单条 `INSERT` 也在写门内，和事务转账保持同一把写锁，避免与转账交错。
    /// 主键重复时 SQLite 报 UNIQUE violation，被 `AppError` 映射成 409。
    pub async fn create_account(&self, req: &CreateAccountRequest) -> Result<Account, AppError> {
        let _gate = self.write_gate.lock().await;
        let account = Account {
            id: req.id.clone(),
            owner: req.owner.clone(),
            balance_cents: req.initial_cents,
            created_at: now_secs(),
        };
        sqlx::query(
            "INSERT INTO accounts (id, owner, balance_cents, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&account.id)
        .bind(&account.owner)
        .bind(account.balance_cents)
        .bind(account.created_at)
        .execute(&self.pool)
        .await?;
        Ok(account)
    }

    /// 按 id 查询账户。
    ///
    /// `fetch_optional`：0 行返回 `None`、1 行返回 `Some(Account)`、多行报错；
    /// 由 API 层把 `None` 转成 `AppError::NotFound`（404）。读操作不拿写门。
    pub async fn get_account(&self, id: &str) -> Result<Option<Account>, AppError> {
        let account = sqlx::query_as::<_, Account>(
            "SELECT id, owner, balance_cents, created_at FROM accounts WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(account)
    }

    /// 列出所有账户（按 id 排序，输出稳定）。
    pub async fn list_accounts(&self) -> Result<Vec<Account>, AppError> {
        let accounts = sqlx::query_as::<_, Account>(
            "SELECT id, owner, balance_cents, created_at FROM accounts ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(accounts)
    }

    /// 事务转账：防透支、防重复、保证账本守恒。
    ///
    /// 完整执行顺序（理解这段就理解了本项目的核心）：
    /// 1. 拿写门 → 2. `begin()` → 3. 幂等检查 → 4. 余额与溢出检查 →
    /// 5. 条件扣款 + 加款 → 6. 写流水 → 7. `commit()`（任一步失败自动 ROLLBACK）。
    pub async fn transfer(&self, req: &TransferRequest) -> Result<Transfer, AppError> {
        // 写门：把「开启事务 + 读写 + 提交」整段串行化，避免 SQLite 锁升级冲突。
        // 注意 guard 活到函数结束（RAII），不能写成 `let _ = ...lock().await`（会立即释放）。
        // 绑定为 `_gate` 而不是 `_` 是为了让 guard 活到作用域末尾。
        let _gate = self.write_gate.lock().await;
        // 开启事务；后续任何 Err 都会让 tx 在 drop 时自动 ROLLBACK。
        let mut tx = self.pool.begin().await?;

        // 1) 幂等检查：同一键重复请求返回原记录，避免重复扣款。
        let existing = sqlx::query_as::<_, Transfer>(
            "SELECT id, from_account, to_account, amount_cents, idempotency_key, created_at
             FROM transfers WHERE idempotency_key = ?",
        )
        .bind(&req.idempotency_key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(existing) = existing {
            if req.matches(&existing) {
                // 语义相同的重试：直接返回原结果（不写任何数据）。
                // 注意这里提前 return 时 tx 被 drop → ROLLBACK，是个无写入的空事务，
                // 既没有副作用，也顺带释放了事务持有的资源。
                return Ok(existing);
            }
            return Err(AppError::IdempotencyConflict);
        }

        // 2) 检查付款方余额（读在事务内，避免脏读）。
        // `fetch_optional(...).await?.ok_or_else(...)` 是「Option → Result」的惯用转换：
        // 查不到账户时把 None 变成带账户名的 NotFound 错误。
        let from: Account = sqlx::query_as::<_, Account>(
            "SELECT id, owner, balance_cents, created_at FROM accounts WHERE id = ?",
        )
        .bind(&req.from_account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("付款账户 {}", req.from_account)))?;

        let to: Account = sqlx::query_as::<_, Account>(
            "SELECT id, owner, balance_cents, created_at FROM accounts WHERE id = ?",
        )
        .bind(&req.to_account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("收款账户 {}", req.to_account)))?;

        if from.balance_cents < req.amount_cents {
            return Err(AppError::InsufficientFunds);
        }
        // 收款方余额溢出检查：整数金额必须显式防溢出，绝不让 i64 wrap。
        // checked_add 返回 Option<i64>；这里只检查不赋值，真正的加法在下面的 SQL 里执行。
        // 在 debug 模式溢出会 panic，release 模式会静默回绕成负数，所以必须主动检查。
        to.balance_cents
            .checked_add(req.amount_cents)
            .ok_or_else(|| AppError::Validation("收款账户余额溢出".to_owned()))?;

        // 3) 条件更新：WHERE 带余额条件，即使有并发写入也能保证不会透支。
        // 「先检查再扣款」在并发下可能有 TOCTOU 竞态，因此扣款 SQL 自身再兜一次底：
        // 只有当 rows_affected() == 1 才认为扣款成功，否则回滚并返回余额不足。
        let updated = sqlx::query(
            "UPDATE accounts SET balance_cents = balance_cents - ?
             WHERE id = ? AND balance_cents >= ?",
        )
        .bind(req.amount_cents)
        .bind(&req.from_account)
        .bind(req.amount_cents)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(AppError::InsufficientFunds);
        }
        sqlx::query("UPDATE accounts SET balance_cents = balance_cents + ? WHERE id = ?")
            .bind(req.amount_cents)
            .bind(&req.to_account)
            .execute(&mut *tx)
            .await?;

        // 4) 写流水并提交。
        // 流水记录是「账本守恒」的证据：任一账户的余额变化都能由流水逐笔复算出来。
        let transfer = Transfer {
            id: Uuid::new_v4().to_string(),
            from_account: req.from_account.clone(),
            to_account: req.to_account.clone(),
            amount_cents: req.amount_cents,
            idempotency_key: req.idempotency_key.clone(),
            created_at: now_secs(),
        };
        sqlx::query(
            "INSERT INTO transfers
             (id, from_account, to_account, amount_cents, idempotency_key, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&transfer.id)
        .bind(&transfer.from_account)
        .bind(&transfer.to_account)
        .bind(transfer.amount_cents)
        .bind(&transfer.idempotency_key)
        .bind(transfer.created_at)
        .execute(&mut *tx)
        .await?;

        // 只有所有写都成功才提交；commit 本身失败（如磁盘满）也会通过 ? 返回错误。
        tx.commit().await?;
        Ok(transfer)
    }

    /// 查询某账户相关的转账流水（最多 `limit` 条）。
    ///
    /// `from_account = ? OR to_account = ?` 覆盖「我付出的」和「我收到的」两个方向；
    /// `created_at` 只精确到秒，所以用 `id DESC` 做二级排序保证顺序确定；
    /// `limit.clamp(1, 100)` 把外部传入的任意整数收敛到安全区间，防止一次拉爆内存。
    pub async fn list_transfers(
        &self,
        account_id: &str,
        limit: i64,
    ) -> Result<Vec<Transfer>, AppError> {
        let transfers = sqlx::query_as::<_, Transfer>(
            "SELECT id, from_account, to_account, amount_cents, idempotency_key, created_at
             FROM transfers WHERE from_account = ? OR to_account = ?
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(account_id)
        .bind(account_id)
        .bind(limit.clamp(1, 100))
        .fetch_all(&self.pool)
        .await?;
        Ok(transfers)
    }

    /// 供基准测试直接访问连接池（测试专用，不在 API 暴露）。
    #[doc(hidden)]
    pub fn pool(&self) -> &Pool<Sqlite> {
        &self.pool
    }
}
