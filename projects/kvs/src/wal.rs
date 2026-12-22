//! 预写日志（Write-Ahead Log）：帧格式、后台单写者、崩溃恢复。
//!
//! ## 帧格式
//!
//! ```text
//! +--------+--------+--------+---------------+
//! | "KV" 2B| len 4B | crc 4B | payload len B |
//! +--------+--------+--------+---------------+
//! ```
//!
//! `len` 与 `crc` 均为小端序；`crc` 是 payload 的 CRC32（IEEE 多项式）。
//!
//! ## 为什么先写 WAL 再改内存
//!
//! 写操作先落 WAL，再应用到内存。这样任意时刻崩溃，重放 WAL 都能把已确认的写恢复；
//! 反之若先改内存再写 WAL，崩溃时会出现「客户端看到了成功，重启后数据没了」。
//!
//! ## 为什么后台写者用 `std::thread` 而不是 `tokio::spawn`
//!
//! `Drop` 不能 `.await`。用同步线程 + `mpsc` channel，析构时 drop sender 即可让线程
//! 排空队列并 `sync_all()`，再 `join()` 等待完成——这是确定性的 RAII 刷盘。

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 单帧最大 payload 长度。
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

const MAGIC: &[u8; 2] = b"KV";
const HEADER_LEN: usize = 10;
const OP_SET: u8 = 1;
const OP_DEL: u8 = 2;
const OP_FLUSH: u8 = 3;

/// WAL 错误。
#[derive(Debug, thiserror::Error)]
pub enum WalError {
    /// 帧头、长度、CRC 或 payload 不合法；恢复时截断损坏尾部。
    #[error("WAL 帧损坏 @ offset {offset}: {reason}")]
    CorruptFrame {
        /// 损坏帧在文件中的起始偏移。
        offset: u64,
        /// 损坏原因。
        reason: String,
    },
    /// 后台写线程异常。
    #[error("WAL 写者异常: {0}")]
    Writer(String),
    /// 底层 IO 错误。
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
}

/// 可持久化的写操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalRecord {
    /// 写入或覆盖条目。
    Set {
        /// 键。
        key: String,
        /// 值。
        value: String,
        /// 绝对过期时刻。
        expires_at: Option<SystemTime>,
    },
    /// 删除条目。
    Del {
        /// 键。
        key: String,
    },
    /// 清空数据库。
    FlushDb,
}

/// 启动重放结果。
#[derive(Debug, Default)]
pub struct ReplayReport {
    /// 成功解码的记录，按写入顺序排列。
    pub records: Vec<WalRecord>,
    /// 被截断的损坏尾部字节数。
    pub truncated_bytes: u64,
    /// 有效数据的结尾偏移。
    pub valid_end: u64,
}

/// 后台单写者：所有写请求经 channel 汇总到一个线程顺序追加，避免多写者加锁竞争。
///
/// 两个字段都用 `Option` 包裹，是为了在 `shutdown()` 中通过 `.take()`
/// 把所有权「拿走」：drop sender 通知后台线程结束，join handle 等待其刷盘完成。
/// `Sender<T>` 是 `Sync`（T: Send），所以 `WalWriter` 可以放进 `Arc` 跨线程共享。
#[derive(Debug)]
pub struct WalWriter {
    sender: Option<Sender<WalRecord>>,
    handle: Option<JoinHandle<std::io::Result<()>>>,
}

impl WalWriter {
    /// 打开（不存在则创建）WAL 文件并启动后台写线程。
    ///
    /// `sync_on_write` 为 `true` 时每条记录都 `fsync`，持久性最强但吞吐低；
    /// 为 `false` 时每条记录 `flush` 到 OS 页缓存，关闭/析构时统一 `fsync`。
    pub fn open(path: &Path, append: bool, sync_on_write: bool) -> Result<Self, WalError> {
        // append=true 用于重启恢复后接着写；append=false 用于全新开始（截断旧文件）。
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(path)?;
        // 无界 channel：append 只需把 record 移入队列即可返回，不阻塞调用方；
        // 顺序由 channel 的 FIFO 保证，因此帧在文件中的顺序与提交顺序一致。
        let (sender, receiver) = mpsc::channel::<WalRecord>();
        // 用 std::thread 而非 tokio::spawn：Drop 不能 .await，而同步线程可以 join（见模块文档）。
        let handle = thread::Builder::new()
            .name("kvs-wal".to_owned())
            // move 闭包把 file 和 receiver 的所有权移入后台线程。
            .spawn(move || write_loop(file, receiver, sync_on_write))?;
        Ok(Self {
            sender: Some(sender),
            handle: Some(handle),
        })
    }

    /// 投递一条写记录（非阻塞，顺序由 channel 保证）。
    pub fn append(&self, record: WalRecord) -> Result<(), WalError> {
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| WalError::Writer("写者已关闭".to_owned()))?;
        // send 返回 Err 的唯一原因是接收端已 drop（后台线程已退出），转成领域错误。
        sender
            .send(record)
            .map_err(|_| WalError::Writer("后台写线程已退出".to_owned()))
    }

    /// 显式关闭并等待所有记录刷盘；返回后台线程的 IO 结果。
    pub fn shutdown(&mut self) -> Result<(), WalError> {
        // drop sender 使后台线程的 `for record in rx` 自然结束（channel 关闭）。
        // Option::take 把 sender 置为 None，保证幂等：重复调用 shutdown 不会出错。
        self.sender.take();
        if let Some(handle) = self.handle.take() {
            // join() 返回 Result<线程返回值, Box<dyn Any>>：
            // 外层 Err 表示线程 panic，内层 Ok/Err 是 write_loop 的 io::Result。
            match handle.join() {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(WalError::Io(err)),
                Err(_) => Err(WalError::Writer("后台写线程 panic".to_owned())),
            }
        } else {
            Ok(())
        }
    }
}

impl Drop for WalWriter {
    fn drop(&mut self) {
        // RAII 兜底：即使调用方忘记 shutdown，析构时也要排空队列并刷盘。
        // Drop 无法返回 Result，显式刷盘的错误请通过 shutdown() 获取。
        if let Err(err) = self.shutdown() {
            eprintln!("kvs: WAL 刷盘失败: {err}");
        }
    }
}

/// 后台线程主循环：顺序消费 channel，把每条记录编码成帧写入文件。
fn write_loop(
    file: File,
    receiver: Receiver<WalRecord>,
    sync_on_write: bool,
) -> std::io::Result<()> {
    // BufWriter 聚合小写，减少系统调用；这里每条记录仍主动 flush 一次，
    // 保证「append 返回后记录已离开用户态缓冲」。
    let mut writer = BufWriter::new(file);
    for record in receiver {
        // 当所有 Sender 都 drop 后，for 循环自然结束。
        let frame = encode_frame(&record);
        writer.write_all(&frame)?;
        writer.flush()?;
        if sync_on_write {
            // get_ref() 拿到内部 File 引用，sync_all 对应 fsync，确保落盘到物理存储。
            writer.get_ref().sync_all()?;
        }
    }
    // 无论 sync_on_write 如何，线程结束前都做一次最终 flush + fsync。
    writer.flush()?;
    writer.get_ref().sync_all()?;
    Ok(())
}

/// 将一条记录编码为带长度与 CRC32 的完整帧。
///
/// 帧布局（共 10 字节头 + payload）：
/// ```text
/// 偏移:  0..2      2..6          6..10          10..
///       "KV"      len(u32 LE)   crc(u32 LE)    payload
/// ```
/// 先算 payload 长度预留 Vec 容量，避免多次扩容。
pub fn encode_frame(record: &WalRecord) -> Vec<u8> {
    let payload = encode_payload(record);
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(MAGIC);
    // usize -> u32 理论可能超限（payload 上限 16MB 远小于 u32::MAX），用 try_from 兜底不 panic。
    push_u32_le(&mut frame, u32::try_from(payload.len()).unwrap_or(u32::MAX));
    push_u32_le(&mut frame, crc32(&payload));
    frame.extend_from_slice(&payload);
    frame
}

/// 编码帧 payload（长度前缀，二进制安全）。
///
/// 每种记录以 1 字节操作码开头，字符串用「4 字节长度 + 原始字节」表示，
/// 因此 key/value 可以包含任意字节（含 \0、换行、非 UTF-8），无需转义。
pub fn encode_payload(record: &WalRecord) -> Vec<u8> {
    let mut out = Vec::new();
    match record {
        WalRecord::Set {
            key,
            value,
            expires_at,
        } => {
            out.push(OP_SET);
            push_str(&mut out, key);
            push_str(&mut out, value);
            // 过期时间用 1 字节标志位 + 可选 8 字节毫秒时间戳表示。
            match expires_at {
                Some(at) => {
                    out.push(1);
                    push_u64_le(&mut out, system_time_to_millis(*at));
                }
                None => out.push(0),
            }
        }
        WalRecord::Del { key } => {
            out.push(OP_DEL);
            push_str(&mut out, key);
        }
        WalRecord::FlushDb => out.push(OP_FLUSH),
    }
    out
}

/// 解码帧 payload（与 encode_payload 严格对称）。
pub fn decode_payload(payload: &[u8]) -> Result<WalRecord, String> {
    let mut cursor = Cursor::new(payload);
    let op = cursor.next_u8().ok_or("缺少操作码")?;
    match op {
        OP_SET => {
            let key = cursor.next_string()?;
            let value = cursor.next_string()?;
            let has_exp = cursor.next_u8().ok_or("缺少过期标记")?;
            let expires_at = match has_exp {
                0 => None,
                1 => {
                    let millis = cursor.next_u64().ok_or("缺少过期时间")?;
                    Some(millis_to_system_time(millis))
                }
                _ => return Err("非法的过期标记".to_owned()),
            };
            Ok(WalRecord::Set {
                key,
                value,
                expires_at,
            })
        }
        OP_DEL => {
            let key = cursor.next_string()?;
            Ok(WalRecord::Del { key })
        }
        OP_FLUSH => Ok(WalRecord::FlushDb),
        _ => Err(format!("未知操作码 {op}")),
    }
}

/// 从头重放 WAL 文件；遇到损坏或截断帧时停止，并截断损坏尾部以便后续追加。
///
/// 文件不存在时返回空报告（首次启动）。
pub fn replay(path: &Path) -> Result<ReplayReport, WalError> {
    // 首次启动 WAL 文件还不存在，返回空报告即可，不算错误。
    if !path.exists() {
        return Ok(ReplayReport::default());
    }
    // 需要写权限，因为发现损坏尾部时要 set_len 截断。
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let file_len = file.metadata()?.len();
    let mut report = ReplayReport::default();
    // offset 指向「下一帧的起始位置」，也是目前为止确认有效的字节数。
    let mut offset = 0u64;

    loop {
        // 1) 读 10 字节帧头。read_exact 要么填满缓冲，要么返回 UnexpectedEof。
        let mut header = [0u8; HEADER_LEN];
        match file.read_exact(&mut header) {
            Ok(()) => {}
            // 读到半截头：这是崩溃时没写完的最后一帧，截断尾部并正常结束。
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                report.truncated_bytes = file_len - offset;
                break;
            }
            Err(err) => return Err(WalError::Io(err)),
        }
        // 2) 校验 magic，防止把随机垃圾或旧版本文件当作 WAL。
        if &header[..MAGIC.len()] != MAGIC {
            report.truncated_bytes = file_len - offset;
            break;
        }
        // 3) 解析长度与 CRC，先拦下异常大的长度，避免 vec![0u8; len] 分配过大内存。
        let len = read_u32_le(&header[2..6]) as usize;
        let expected_crc = read_u32_le(&header[6..10]);
        if len > MAX_FRAME {
            report.truncated_bytes = file_len - offset;
            break;
        }
        // 4) 读 payload。
        let mut payload = vec![0u8; len];
        match file.read_exact(&mut payload) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                report.truncated_bytes = file_len - offset;
                break;
            }
            Err(err) => return Err(WalError::Io(err)),
        }
        // 5) CRC 校验：不匹配说明这一帧在写入途中损坏，丢弃它及之后的所有字节。
        if crc32(&payload) != expected_crc {
            report.truncated_bytes = file_len - offset;
            break;
        }
        // 6) CRC 都对却解码失败，说明是格式/版本 bug，不静默吞数据，显式报错。
        let record = match decode_payload(&payload) {
            Ok(record) => record,
            Err(reason) => return Err(WalError::CorruptFrame { offset, reason }),
        };
        report.records.push(record);
        offset += (HEADER_LEN + len) as u64;
    }

    // 7) 若存在损坏尾部，把文件截断到最后一个完整帧的结尾，
    //    并移动文件游标到末尾，保证后续 WalWriter::open(append=true) 从正确位置追加。
    report.valid_end = offset;
    if offset < file_len {
        file.set_len(offset)?;
        file.seek(SeekFrom::End(0))?;
    }
    Ok(report)
}

/// IEEE CRC32（const fn 预生成查表，零运行时初始化开销）。
///
/// 初始 crc 取反（!0）、末尾再取反是 CRC32 的标准做法；
/// 每次用 `(crc ^ byte) & 0xFF` 索引 256 项查表，再右移 8 位异或查表值。
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// 编译期生成的 CRC32 查找表（256 个多项式余数）。
const CRC_TABLE: [u32; 256] = make_crc_table();

/// const fn：在编译期完成 256×8 次位运算，运行时零初始化成本。
/// const 上下文不能用 for 循环，故用 while。
const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0usize;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

// 以下编码器统一使用小端序（to_le_bytes / from_le_bytes），跨平台一致。
fn push_u32_le(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u64_le(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// 写入「4 字节长度 + UTF-8 字节」。
fn push_str(out: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    push_u32_le(out, u32::try_from(bytes.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(bytes);
}

fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// SystemTime -> UNIX epoch 毫秒（WAL 只持久化到毫秒精度）。
fn system_time_to_millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0) // 早于 epoch 的时间按 0 处理
}

fn millis_to_system_time(millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(millis)
}

/// payload 的顺序游标，集中处理边界检查，避免任何 `unwrap`。
///
/// 所有取字节的方法都返回 `Option` / `Result`，通过 `.get()` 和 `.checked_add()`
/// 保证畸形 payload（长度字段超大、数据被截断）只会返回 None/Err，绝不越界 panic。
struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// 取出接下来 len 个字节并前进游标；checked_add 防止 pos + len 整数溢出。
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn next_u8(&mut self) -> Option<u8> {
        let byte = self.bytes.get(self.pos).copied()?;
        self.pos += 1;
        Some(byte)
    }

    fn next_u32(&mut self) -> Option<u32> {
        let bytes = self.take(4)?;
        Some(read_u32_le(bytes))
    }

    fn next_u64(&mut self) -> Option<u64> {
        let bytes = self.take(8)?;
        Some(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn next_string(&mut self) -> Result<String, String> {
        let len = self.next_u32().ok_or("缺少字符串长度")? as usize;
        let bytes = self.take(len).ok_or("字符串长度超出 payload")?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "字符串不是合法 UTF-8".to_owned())
    }
}
