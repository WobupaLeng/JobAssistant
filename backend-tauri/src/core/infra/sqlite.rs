//! SQLite 实现（基础设施层）：`JobStore` 等端口的唯一实现，文件路径由调用方传入。
//! 按聚合根拆分子模块：`row`（列白名单 + 行映射）/ `jobs` / `sensitive` / `admin` / `chat_store` / `tests`。
//! 对外路径 `infra::sqlite::SqliteStore` 与全部公开方法签名不变；`conn` 是 `pub(super)`，各聚合根模块直接借用。

pub(crate) mod admin;
mod chat_store;
mod jobs;
mod row;
pub use chat_store::{ChatFriendRow, ChatMessageRow};
mod sensitive;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;

use crate::core::domain::schema::{CHAT_SCHEMA, CHAT_SCHEMA_INDEXES, SCHEMA, SCHEMA_INDEXES};

/// 列白名单与时间戳的唯一来源。各聚合根模块与 `tests` 都经这条通道取用。
#[allow(unused_imports)]
pub(crate) use row::{now_secs, SELECT_COLUMNS};

/// 存储层错误。
#[derive(Debug)]
pub enum StoreError {
    Sql(rusqlite::Error),
    /// 数据库文件无法打开，通常意味着目录不存在或权限不足
    Open { path: String, source: rusqlite::Error },
    /// 批量操作的 id 数量超过 [`MAX_BATCH_IDS`]
    BatchTooLarge { got: usize, max: usize },
    /// JSON 序列化失败（写配置项时理论上不会发生）
    Json(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Sql(e) => write!(f, "SQLite 错误：{e}"),
            StoreError::Open { path, source } => {
                write!(f, "无法打开数据库 {path}：{source}")
            }
            StoreError::BatchTooLarge { got, max } => {
                write!(f, "批量操作 id 数量 {got} 超过上限 {max}")
            }
            StoreError::Json(e) => write!(f, "JSON 序列化失败：{e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sql(e)
    }
}

pub(super) type Result<T> = std::result::Result<T, StoreError>;

/// 给 `table` 补齐 `decls` 里声明的列（SQLite 无 `ADD COLUMN IF NOT EXISTS`）。
/// 必须先 `PRAGMA table_info` 查再补，否则列已存在时报 `duplicate column name`；参数均为编译期常量，拼接安全。
fn add_missing_columns(
    conn: &Connection,
    table: &str,
    decls: Vec<(&'static str, &'static str)>,
) -> Result<()> {
    let mut existing: Vec<String> = {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, decl) in decls {
        if existing.iter().any(|c| c == name) {
            continue;
        }
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {name} {decl}"), [])?;
        existing.push(name.to_string());
    }
    Ok(())
}

/// SQLite 岗位存储。内部用 `Mutex` 而非连接池：桌面应用只有一条主线程写路径，连接池复杂度不划算。
pub struct SqliteStore {
    /// 各聚合根模块（`jobs` / `sensitive` / `admin`）直接借用这条连接。
    pub(super) conn: Mutex<Connection>,
}

impl SqliteStore {
    /// 打开（或创建）数据库并建表，随后补齐旧库缺失的列。
    /// 建表用 `IF NOT EXISTS`，对已存在的旧库安全（不删表不覆盖）；补列由 [`Self::upgrade_columns`] 负责。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let display = path.display().to_string();
        let conn = Connection::open(path).map_err(|source| StoreError::Open {
            path: display,
            source,
        })?;
        // 显式固定为 DELETE 日志模式，**不要**用 WAL：旧库被别的连接以 WAL 打开过时，
        // 只拷主库会读到「表还在、行数为 0」的空壳甚至 malformed；DELETE 模式单个 .db 即完整数据。
        conn.pragma_update(None, "journal_mode", "DELETE")?;
        // 存在多连接时（比如用户同时开着备份工具）不立即失败，等一会儿
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(CHAT_SCHEMA)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.upgrade_columns()?;
        Ok(store)
    }

    /// 内存库，仅用于测试。
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(CHAT_SCHEMA)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.upgrade_columns()?;
        Ok(store)
    }

    /// 补齐旧库缺失的列（先 `PRAGMA table_info` 查再补，否则列已存在时报 `duplicate column name`）。
    /// 补列完成后才建索引——索引引用的列刚由本步骤保证存在。
    fn upgrade_columns(&self) -> Result<()> {
        let conn = self.conn.lock().expect("存储锁中毒");
        add_missing_columns(
            &conn,
            "job_queue",
            crate::core::domain::schema::upgrade_column_decls(),
        )?;
        // 决策表同样要补列：新版界面显示「旧分 → 新分」，旧库没有这两列。
        // 只做 `ADD COLUMN`（可空），不动任何既有数据。
        add_missing_columns(
            &conn,
            "jd_decisions",
            crate::core::domain::schema::upgrade_decision_columns(),
        )?;
        // 会话表：`last_ts`（最后聊天时刻）用于「只有更新才落库」的判新旧。
        add_missing_columns(
            &conn,
            "chat_friends",
            crate::core::domain::schema::CHAT_UPGRADE_COLUMNS.to_vec(),
        )?;

        conn.execute_batch(SCHEMA_INDEXES)?;
        conn.execute_batch(CHAT_SCHEMA_INDEXES)?;
        // 索引可能与表失去同步（`wrong # of entries in index` 让所有查询直接失败）。
        // `REINDEX` 按主库现有数据重建全部索引，代价是启动扫一遍表——表很小，可接受。
        conn.execute_batch("REINDEX")?;
        Ok(())
    }

    /// 执行十分制→百分制迁移。幂等：重复调用无副作用；返回 `true` 表示本次确实做了换算。
    /// 第 1 条是加列语句，必须先查 `PRAGMA table_info` 只在列缺失时执行。
    /// **必须在单个事务内完成**：崩在「分数已乘 10、标记仍是 '10'」之间重跑会 ×100 且不可逆，失败即整体回滚。
    pub fn migrate(&self) -> Result<bool> {
        let conn = self.conn.lock().expect("存储锁中毒");
        let has_scale = {
            let mut stmt = conn.prepare("PRAGMA table_info(job_queue)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
                .iter()
                .any(|c| c == "score_scale")
        };

        let tx = conn.unchecked_transaction()?;
        let mut changed = false;
        for (i, stmt) in crate::core::domain::migration::migration_statements()
            .into_iter()
            .enumerate()
        {
            // 第 0 条是加列语句，列已存在时跳过
            if i == 0 && has_scale {
                continue;
            }
            let affected = tx.execute(stmt, [])?;
            // 换算语句会改动行数，加列/打标记也可能改动；任一非零即视为变更
            if affected > 0 {
                changed = true;
            }
        }
        // 配置门槛同样要换算（`min_score` / `llm_prefilter`）——漏了会让 llm_prefilter 永远停在十分制。
        if migrate_config_thresholds(&tx)? {
            changed = true;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// 统计各分数区间的岗位数，供 UI 展示。
    pub fn count_by_scale(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock().expect("存储锁中毒");
        let mut stmt = conn.prepare(
            "SELECT COALESCE(score_scale, 'null'), COUNT(*) FROM job_queue GROUP BY score_scale",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// 读出整张 `app_config` 表。
    /// 沿用「键值对平表」结构原样搬运——键名语义属于调用方，core 不解释具体内容。
    pub fn config_pairs(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().expect("存储锁中毒");
        let mut stmt = conn.prepare("SELECT key, value FROM app_config")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                // value 允许为 NULL（老数据），统一成空串，避免调用方到处判空
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }
}

/// 把 `app_config` 里以十分制存的门槛换算成百分制。
/// 只处理 `SCALE_CONFIG_KEYS` 列出的键且该键存在时才改写；`convert_legacy_threshold` 返回 `None`（已大于 10 / 非数字 / 空）时不动。返回 `true` 表示至少改写了一个键。
fn migrate_config_thresholds(tx: &rusqlite::Transaction<'_>) -> Result<bool> {
    let mut changed = false;
    for (key, _) in crate::core::domain::migration::SCALE_CONFIG_KEYS {
        let current: Option<String> = tx
            .query_row("SELECT value FROM app_config WHERE key = ?1", [key], |r| {
                Ok(r.get::<_, Option<String>>(0)?)
            })
            .ok()
            .flatten();
        let Some(raw) = current else { continue };
        if let Some(new_value) = crate::core::domain::migration::convert_legacy_threshold(&raw) {
            tx.execute(
                "UPDATE app_config SET value = ?1 WHERE key = ?2",
                rusqlite::params![new_value, key],
            )?;
            changed = true;
        }
    }
    Ok(changed)
}
