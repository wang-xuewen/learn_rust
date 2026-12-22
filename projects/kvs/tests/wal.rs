//! WAL 层集成测试：帧编解码、CRC、损坏尾部截断与 RAII 刷盘。

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use kvs::wal::{crc32, decode_payload, encode_frame, encode_payload, replay, WalRecord, WalWriter};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// 每个测试用「进程号 + 测试名」生成独立路径，避免并行测试互相覆盖文件。
fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("kvs-test-{}-{name}.wal", std::process::id()))
}

/// 覆盖三种记录类型（含 TTL 与二进制内容）的样本数据。
fn sample_records() -> Vec<WalRecord> {
    // WAL 以毫秒精度持久化绝对时间，测试样本也对齐到毫秒。
    let now_millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    let expires_at = SystemTime::UNIX_EPOCH + Duration::from_millis(now_millis + 60_000);
    vec![
        WalRecord::Set {
            key: "k1".to_owned(),
            value: "v1".to_owned(),
            expires_at: None,
        },
        WalRecord::Del {
            key: "k2".to_owned(),
        },
        WalRecord::Set {
            key: "k3".to_owned(),
            value: "二进制\0内容".to_owned(),
            expires_at: Some(expires_at),
        },
        WalRecord::FlushDb,
    ]
}

#[test]
fn crc32_standard_vector() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

#[test]
fn payload_roundtrip() -> TestResult {
    for record in sample_records() {
        let payload = encode_payload(&record);
        assert_eq!(decode_payload(&payload)?, record);
    }
    assert!(decode_payload(&[255]).is_err());
    Ok(())
}

#[test]
fn frame_roundtrip_and_replay() -> TestResult {
    let path = temp_path("roundtrip");
    let _ = fs::remove_file(&path);
    let records = sample_records();

    let mut writer = WalWriter::open(&path, false, false)?;
    for record in &records {
        let frame = encode_frame(record);
        assert_eq!(&frame[..2], b"KV");
        writer.append(record.clone())?;
    }
    writer.shutdown()?;

    let report = replay(&path)?;
    assert_eq!(report.records, records);
    assert_eq!(report.truncated_bytes, 0);
    assert_eq!(report.valid_end, fs::metadata(&path)?.len());
    fs::remove_file(&path)?;
    Ok(())
}

#[test]
fn replay_truncates_corrupt_tail() -> TestResult {
    let path = temp_path("corrupt");
    let _ = fs::remove_file(&path);
    let records = sample_records();

    let mut writer = WalWriter::open(&path, false, false)?;
    for record in &records[..3] {
        writer.append(record.clone())?;
    }
    writer.shutdown()?;

    // 模拟崩溃时只写了一半的帧：追加半个 magic + 随机字节。
    let mut bytes = fs::read(&path)?;
    let valid_len = bytes.len();
    bytes.extend_from_slice(b"K\x00\x01\x02");
    fs::write(&path, &bytes)?;

    let report = replay(&path)?;
    assert_eq!(report.records, records[..3]);
    assert_eq!(report.valid_end, valid_len as u64);
    assert_eq!(report.truncated_bytes, 4);
    assert_eq!(fs::metadata(&path)?.len(), valid_len as u64);

    // 截断后应能继续追加新记录。
    let mut writer = WalWriter::open(&path, true, false)?;
    writer.append(records[3].clone())?;
    writer.shutdown()?;
    assert_eq!(replay(&path)?.records.len(), 4);
    fs::remove_file(&path)?;
    Ok(())
}

#[test]
fn drop_flushes_pending_records() -> TestResult {
    let path = temp_path("drop");
    let _ = fs::remove_file(&path);
    let records = sample_records();

    {
        let writer = Arc::new(WalWriter::open(&path, false, false)?);
        for record in &records {
            writer.append(record.clone())?;
        }
        // 不调用 shutdown，仅 drop 最后一个 Arc。
    }
    assert_eq!(replay(&path)?.records, records);
    fs::remove_file(&path)?;
    Ok(())
}

#[test]
fn missing_file_reports_empty() -> TestResult {
    let path = temp_path("missing");
    let _ = fs::remove_file(&path);
    let report = replay(&path)?;
    assert!(report.records.is_empty());
    assert_eq!(report.valid_end, 0);
    Ok(())
}
