//! 配置加载：`serde` + TOML 文件 + clap 命令行覆盖。
//!
//! 这是生产服务的标准模式：配置文件给默认值，命令行参数可以覆盖，
//! 两者都通过 `serde` 反序列化到同一个强类型 `Config`，避免散落的 `getenv` 调用。
//!
//! ## 这里用到的 serde 技巧
//!
//! - `#[serde(default = "函数路径")]`：字段缺失时调用指定函数产生默认值；
//!   函数签名必须是 `fn() -> T`，所以 `default_bind` 返回 `String` 而不是 `&str`。
//! - `#[serde(default)]`（无参数）：直接用 `T::default()`，对 `bool` 即 `false`。
//! - `#[derive(Serialize, Deserialize)]` 让 `Config` 既能读 TOML，也能在测试中
//!   序列化成 TOML 做往返校验；类型错了会在加载时报错而不是运行时静默出错。

use std::path::{Path, PathBuf};

use clap::Parser;
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// 命令行参数（clap derive 自动生成解析与 `--help`）。
///
/// 覆盖项用 `Option<String>` 而不是 `String`：
/// - `None` = 用户没传这个 flag，保留配置文件里的值；
/// - `Some(v)` = 用户显式覆盖。
///
/// 如果直接给 clap 设默认值，就无法区分「用户没传」和「用户传了和默认值相同的值」。
#[derive(Debug, Parser)]
#[command(version, about, long_about = None)]
pub struct Cli {
    /// 配置文件路径（不存在则使用内置默认值）。
    #[arg(long, short, default_value = "ledger.toml")]
    pub config: PathBuf,
    /// 覆盖监听地址，如 0.0.0.0:3000。
    #[arg(long)]
    pub bind: Option<String>,
    /// 覆盖数据库连接串，如 sqlite://ledger.db。
    #[arg(long)]
    pub db: Option<String>,
    /// 覆盖日志过滤级别，如 ledger=debug,tower_http=info。
    #[arg(long)]
    pub log_filter: Option<String>,
}

/// 运行时配置；所有字段都有 serde 默认值，配置文件可只写关心的项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// HTTP 监听地址。
    #[serde(default = "default_bind")]
    pub bind: String,
    /// 数据库连接串。
    #[serde(default = "default_db")]
    pub database_url: String,
    /// tracing 的 EnvFilter 表达式。
    #[serde(default = "default_log_filter")]
    pub log_filter: String,
    /// 是否输出 JSON 格式日志（便于容器采集）。
    #[serde(default)]
    pub log_json: bool,
    /// 请求体大小上限（字节）。
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
}

fn default_bind() -> String {
    "127.0.0.1:3000".to_owned()
}

fn default_db() -> String {
    "sqlite://ledger.db".to_owned()
}

fn default_log_filter() -> String {
    "ledger=info,tower_http=info".to_owned()
}

/// `const fn`：编译期就能求值，用在 `#[serde(default = "...")]` 里没有运行时开销。
const fn default_max_body_bytes() -> usize {
    64 * 1024
}

/// 与 serde 的默认函数保持一致，避免「空配置文件」和「无配置文件」行为不一致。
impl Default for Config {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            database_url: default_db(),
            log_filter: default_log_filter(),
            log_json: false,
            max_body_bytes: default_max_body_bytes(),
        }
    }
}

impl Config {
    /// 从 TOML 文件加载配置；文件不存在时用默认值（首次启动友好）。
    pub fn load(path: &Path) -> Result<Self, AppError> {
        // 注意这里用 `path.exists()` 区分「文件不存在」和「文件存在但读不了」：
        // 后者是权限/IO 错误，必须报错，不能悄悄退化成默认值。
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .map_err(|err| AppError::Config(format!("读取 {}: {err}", path.display())))?;
        // toml::from_str 会把缺少的字段交给 #[serde(default)] 填充，
        // 把未知字段或类型不匹配变成 Err，由调用方用 ? 转成 AppError::Config。
        toml::from_str(&text)
            .map_err(|err| AppError::Config(format!("解析 {} 失败: {err}", path.display())))
    }

    /// 用命令行参数覆盖配置文件中的值（CLI 优先级更高）。
    pub fn apply_cli(&mut self, cli: &Cli) {
        if let Some(bind) = &cli.bind {
            self.bind = bind.clone();
        }
        if let Some(db) = &cli.db {
            self.database_url = db.clone();
        }
        if let Some(filter) = &cli.log_filter {
            self.log_filter = filter.clone();
        }
    }
}
