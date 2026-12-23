//! criterion 基准测试：事务转账吞吐。
//!
//! 运行：`cargo bench -p ledger --bench transfer`。
//! 快速验证（只跑一次、不画统计图）：`cargo bench -p ledger --bench transfer -- --test`。
//!
//! 每次迭代使用不同的幂等键，避免命中幂等短路而测不到真实写路径；
//! 付款方初始余额给到 `i64::MAX / 4`，避免基准跑太久后触及余额不足或溢出。

// criterion_group! 宏生成的函数没有文档注释，与 workspace 的 missing_docs lint 冲突。
#![allow(missing_docs)]

use std::sync::atomic::{AtomicU64, Ordering};

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use ledger::db::Db;
use ledger::error::AppError;
use ledger::model::{CreateAccountRequest, TransferRequest};
use tokio::runtime::Runtime;

/// criterion 的主函数本身是同步的，而 `Db` 的操作全异步，
/// 因此这里创建一个 Tokio 运行时，用 `block_on` 在同步上下文里完成一次性初始化，
/// 再把 `(Runtime, Db)` 交给异步基准闭包使用。
fn setup() -> Result<(Runtime, Db), AppError> {
    let runtime = Runtime::new()
        .map_err(|err| AppError::Internal(format!("创建 Tokio 运行时失败: {err}")))?;
    let db = runtime.block_on(async {
        let dir = std::env::temp_dir().join(format!("ledger-bench-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .map_err(|err| AppError::Internal(format!("创建基准目录失败: {err}")))?;
        let db = Db::connect(&format!(
            "sqlite://{}?mode=rwc",
            dir.join("bench.db").display()
        ))
        .await?;
        db.migrate().await?;
        db.create_account(&CreateAccountRequest {
            id: "alice".to_owned(),
            owner: "bench".to_owned(),
            initial_cents: i64::MAX / 4,
        })
        .await?;
        db.create_account(&CreateAccountRequest {
            id: "bob".to_owned(),
            owner: "bench".to_owned(),
            initial_cents: 0,
        })
        .await?;
        // 给 block_on 一个明确的 Ok 类型，避免编译器无法推断 `?` 的错误类型。
        Ok::<Db, AppError>(db)
    })?;
    Ok((runtime, db))
}

fn bench_transfer(c: &mut Criterion) {
    let (runtime, db) = match setup() {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("基准测试初始化失败: {err}");
            return;
        }
    };
    // 原子计数器生成唯一幂等键；bench 的闭包可能被多线程/多轮复用，
    // 用 AtomicU64 而不是普通 u64 避免数据竞争。
    let counter = AtomicU64::new(0);

    c.bench_function("transfer_with_transaction", |b| {
        // to_async(&runtime) 让 criterion 在 Tokio 运行时上驱动异步迭代；
        // iter 的闭包返回 Future，criterion 会 await 它并计量单次耗时。
        b.to_async(&runtime).iter(|| {
            let key = format!("bench-{}", counter.fetch_add(1, Ordering::Relaxed));
            let req = TransferRequest {
                from_account: "alice".to_owned(),
                to_account: "bob".to_owned(),
                amount_cents: 1,
                idempotency_key: key,
            };
            let db = db.clone();
            // black_box 阻止编译器把「结果没被使用」的调用优化掉；
            // 返回的 Result 本身也测得进来（包含成功事务的完整耗时）。
            async move { black_box(db.transfer(black_box(&req)).await) }
        });
    });
}

// 两个宏把上面的基准函数注册成 criterion 的入口（生成 main 函数）。
criterion_group!(benches, bench_transfer);
criterion_main!(benches);
