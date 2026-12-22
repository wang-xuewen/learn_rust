//! 命令层与引擎层集成测试：参数校验、TTL、并发一致性、依赖注入与恢复。

use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use kvs::command::{Command, CommandError};
use kvs::engine::{DefaultEngine, Engine, EngineError};
use kvs::protocol::{parse, Resp};
use kvs::store::{Entry, ShardedStore, Storage, StorageError, Ttl};
use kvs::wal::{replay, WalWriter};

// 测试统一返回 Result，全程用 ? 传播错误，遵守 workspace 的零 unwrap 约定。
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// 构造 owned 的 SET 命令（'static 生命周期，便于跨线程/存储到 Vec）。
fn cmd_set(key: &str, value: &str, ttl_secs: Option<u64>) -> Command<'static> {
    Command::Set {
        key: Cow::Owned(key.to_owned()),
        value: Cow::Owned(value.to_owned()),
        ttl_secs,
    }
}

fn cmd_get(key: &str) -> Command<'static> {
    Command::Get {
        key: Cow::Owned(key.to_owned()),
    }
}

fn parse_cmd(input: &[u8]) -> Result<Command<'_>, CommandError> {
    let Some((resp, _)) = parse(input).map_err(|_| CommandError::ExpectedArray)? else {
        return Err(CommandError::ExpectedArray);
    };
    Command::try_from(resp)
}

#[test]
fn command_parsing_and_validation() -> TestResult {
    assert_eq!(parse_cmd(b"*1\r\n$4\r\nPING\r\n")?, Command::Ping);
    assert_eq!(
        parse_cmd(b"*5\r\n$3\r\nset\r\n$1\r\nk\r\n$1\r\nv\r\n$2\r\nEX\r\n$1\r\n5\r\n")?,
        cmd_set("k", "v", Some(5))
    );
    assert!(matches!(
        parse_cmd(b"*1\r\n$3\r\nFOO\r\n"),
        Err(CommandError::UnknownCommand(_))
    ));
    assert!(matches!(
        parse_cmd(b"*1\r\n$3\r\nGET\r\n"),
        Err(CommandError::WrongArity { .. })
    ));
    assert!(matches!(
        parse_cmd(b"*5\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n$2\r\nEX\r\n$1\r\nx\r\n"),
        Err(CommandError::InvalidTtl(_))
    ));
    assert!(matches!(
        parse_cmd(b"+OK\r\n"),
        Err(CommandError::ExpectedArray)
    ));
    assert!(matches!(
        parse_cmd(b"*2\r\n$3\r\nGET\r\n$1\r\n\xff\r\n"),
        Err(CommandError::InvalidUtf8 { .. })
    ));
    Ok(())
}

#[test]
fn crud_ttl_keys_and_stats() -> TestResult {
    let engine = DefaultEngine::new(ShardedStore::new(
        NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN),
    ));
    assert_eq!(
        engine.execute(Command::Ping)?,
        Resp::Simple(Cow::Borrowed("PONG"))
    );
    assert_eq!(engine.execute(cmd_get("a"))?, Resp::Nil);
    assert_eq!(engine.execute(cmd_set("a", "1", None))?, Resp::ok());
    assert_eq!(engine.execute(cmd_get("a"))?, Resp::bulk_str("1"));
    assert_eq!(
        engine.execute(Command::Exists {
            key: Cow::Borrowed("a")
        })?,
        Resp::integer(1)
    );
    assert_eq!(
        engine.execute(Command::Incr {
            key: Cow::Borrowed("a")
        })?,
        Resp::integer(2)
    );
    assert_eq!(
        engine.execute(Command::Ttl {
            key: Cow::Borrowed("a")
        })?,
        Resp::integer(-1)
    );
    assert_eq!(
        engine.execute(Command::Ttl {
            key: Cow::Borrowed("missing")
        })?,
        Resp::integer(-2)
    );

    assert_eq!(engine.execute(cmd_set("user:1", "x", None))?, Resp::ok());
    assert_eq!(engine.execute(cmd_set("user:2", "y", None))?, Resp::ok());
    assert_eq!(engine.execute(cmd_set("order:1", "z", None))?, Resp::ok());
    let keys = engine.execute(Command::Keys {
        pattern: Cow::Borrowed("user:*"),
    })?;
    assert_eq!(
        keys,
        Resp::array(vec![Resp::bulk_str("user:1"), Resp::bulk_str("user:2")])
    );

    assert_eq!(
        engine.execute(Command::Del {
            keys: vec![Cow::Borrowed("a"), Cow::Borrowed("missing")]
        })?,
        Resp::integer(1)
    );
    assert_eq!(engine.execute(cmd_get("a"))?, Resp::Nil);
    assert_eq!(engine.execute(Command::FlushDb)?, Resp::ok());
    assert!(engine.is_empty()?);
    assert_eq!(engine.stats_snapshot().writes, 7);
    Ok(())
}

#[test]
fn ttl_expires_and_evicts() -> TestResult {
    let store = ShardedStore::new(NonZeroUsize::new(4).unwrap_or(NonZeroUsize::MIN));
    let engine = DefaultEngine::new(store);
    engine.execute(cmd_set("short", "v", Some(1)))?;
    assert_eq!(
        engine.execute(Command::Ttl {
            key: Cow::Borrowed("short")
        })?,
        Resp::integer(1)
    );
    std::thread::sleep(Duration::from_millis(1_100));
    assert_eq!(engine.execute(cmd_get("short"))?, Resp::Nil);
    assert_eq!(
        engine.execute(Command::Ttl {
            key: Cow::Borrowed("short")
        })?,
        Resp::integer(-2)
    );
    assert!(engine.is_empty()?);
    Ok(())
}

#[test]
fn concurrent_incr_is_atomic() -> TestResult {
    let engine = Arc::new(DefaultEngine::new(ShardedStore::new(
        NonZeroUsize::new(16).unwrap_or(NonZeroUsize::MIN),
    )));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let engine = Arc::clone(&engine);
        handles.push(std::thread::spawn(move || -> Result<(), EngineError> {
            for _ in 0..250 {
                engine.execute(Command::Incr {
                    key: Cow::Borrowed("counter"),
                })?;
            }
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().map_err(|_| "worker panicked")??;
    }
    assert_eq!(engine.execute(cmd_get("counter"))?, Resp::bulk_str("2000"));
    Ok(())
}

#[test]
fn wal_replay_restores_state() -> TestResult {
    let path = std::env::temp_dir().join(format!("kvs-engine-replay-{}.wal", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let shards = NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN);
    let wal = Arc::new(WalWriter::open(&path, false, false)?);
    let engine = DefaultEngine::with_wal(ShardedStore::new(shards), Arc::clone(&wal));

    engine.execute(cmd_set("a", "1", None))?;
    engine.execute(Command::Incr {
        key: Cow::Borrowed("a"),
    })?;
    engine.execute(cmd_set("b", "2", None))?;
    engine.execute(Command::Del {
        keys: vec![Cow::Borrowed("b")],
    })?;
    drop(engine);
    Arc::try_unwrap(wal)
        .map_err(|_| "wal still shared")?
        .shutdown()?;

    let report = replay(&path)?;
    let restored = DefaultEngine::new(ShardedStore::new(shards));
    assert_eq!(restored.replay_into(report.records)?, 4);
    assert_eq!(restored.execute(cmd_get("a"))?, Resp::bulk_str("2"));
    assert_eq!(restored.execute(cmd_get("b"))?, Resp::Nil);
    std::fs::remove_file(&path)?;
    Ok(())
}

/// 依赖注入：用故障存储验证错误沿 `?` 传播，且不会 panic。
#[derive(Debug)]
struct FailingStore;

impl Storage for FailingStore {
    type Error = StorageError;

    fn get(&self, _key: &str) -> Result<Option<Entry>, StorageError> {
        Ok(None)
    }
    fn set(
        &self,
        _key: &str,
        _value: String,
        _expires_at: Option<SystemTime>,
    ) -> Result<(), StorageError> {
        Err(StorageError::Overflow)
    }
    fn remove(&self, _key: &str) -> Result<bool, StorageError> {
        Ok(false)
    }
    fn incr(&self, _key: &str) -> Result<i64, StorageError> {
        Err(StorageError::Overflow)
    }
    fn ttl(&self, _key: &str) -> Result<Ttl, StorageError> {
        Ok(Ttl::NoKey)
    }
    fn keys(&self, _pattern: &str) -> Result<Vec<String>, StorageError> {
        Ok(Vec::new())
    }
    fn flush(&self) -> Result<(), StorageError> {
        Ok(())
    }
    fn evict_expired(&self) -> Result<usize, StorageError> {
        Ok(0)
    }
    fn len(&self) -> Result<usize, StorageError> {
        Ok(0)
    }
}

#[test]
fn injected_failure_propagates_as_error() -> TestResult {
    let engine = Engine::new(FailingStore);
    assert!(matches!(
        engine.execute(cmd_set("a", "1", None)),
        Err(EngineError::Storage(StorageError::Overflow))
    ));
    assert_eq!(engine.execute(cmd_get("a"))?, Resp::Nil);
    Ok(())
}
