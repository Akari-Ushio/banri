//! SQLite 存储：缓存、Mikan 对应关系、订阅、每集认领、决定记录。

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, config::DbConfig, params};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// 连接加锁，网页和后台扫描可以共用一个 Store。每次操作只短暂持锁。
pub struct Store {
    conn: Mutex<Connection>,
}

/// 正常的决定记录保留多少天；跳过和挂起的问题记录不自动清理。
const KEEP_NORMAL_DAYS: i64 = 90;
/// 通知超过这么久还没发出去就不再发
const NOTICE_MAX_AGE_SECS: i64 = 86400;

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone)]
pub struct MikanEpisode {
    pub bangumi_id: u32,
    pub subgroup_id: Option<u32>,
    pub subgroup_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubState {
    Active,
    Archived,
    Unsubscribed,
}

#[derive(Debug, Clone)]
pub struct SubRow {
    pub mikan_bangumi_id: u32,
    pub subgroup_id: u32,
    pub subject_id: Option<u32>,
    pub archived: bool,
    pub unsubscribed_at: Option<i64>,
    pub unsubscribed_ignored: bool,
    pub mikan_title: Option<String>,
    pub subgroup_name: Option<String>,
    pub last_seen: i64,
    /// 非 Mikan 订阅的 RSS 链接
    pub source: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DecisionRow {
    pub id: i64,
    pub created_at: i64,
    pub title: String,
    pub guid: String,
    pub kind: String,
    pub reason: Option<String>,
    pub target: Option<String>,
    pub subject_id: Option<u32>,
    pub push_mode: Option<String>,
    pub push_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClaimRow {
    pub episode_id: u32,
    pub target: Option<String>,
    pub push_mode: Option<String>,
    pub pushed: bool,
    pub push_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NoticeOpen {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub since: i64,
    pub reminded_at: i64,
}

pub struct PendingPush {
    pub decision_id: i64,
    pub torrent_url: String,
    pub target: String,
}

pub struct NewDecision<'a> {
    pub guid: &'a str,
    pub source: &'a str,
    pub title: &'a str,
    pub torrent_url: Option<&'a str>,
    pub pub_date: Option<String>,
    pub pub_raw: Option<&'a str>,
    pub mikan_bangumi_id: Option<u32>,
    pub subgroup_id: Option<u32>,
    pub bgm_subject_id: Option<u32>,
    pub bgm_episode_id: Option<u32>,
    pub parsed: Option<String>,
    pub kind: &'a str,
    pub reason: Option<&'a str>,
    pub target: Option<&'a str>,
}

pub fn rss_key(url: &str) -> String {
    sha1_smol::Sha1::from(url).digest().to_string()
}

const SCHEMA_VERSION: i64 = 6;
const KEEP_MIGRATION_BACKUPS: usize = 3;

// 下标 0 对应迁移到版本 1；新增迁移时同步提高 SCHEMA_VERSION。
const MIGRATIONS: [&str; SCHEMA_VERSION as usize] = [
    "ALTER TABLE decision ADD COLUMN pushed_at INTEGER;
     ALTER TABLE decision ADD COLUMN qb_hash TEXT;
     ALTER TABLE decision ADD COLUMN push_error TEXT;",
    "ALTER TABLE decision ADD COLUMN pub_raw TEXT;
     ALTER TABLE decision ADD COLUMN push_mode TEXT;
     ALTER TABLE decision ADD COLUMN push_plan TEXT;",
    "ALTER TABLE subscription ADD COLUMN source TEXT;",
    "ALTER TABLE subscription ADD COLUMN origin TEXT NOT NULL DEFAULT 'unknown';
     ALTER TABLE subscription ADD COLUMN missing_guid TEXT;
     ALTER TABLE subscription ADD COLUMN missing_since INTEGER;
     ALTER TABLE subscription ADD COLUMN missing_confirmed_at INTEGER;
     ALTER TABLE subscription ADD COLUMN unsubscribed_at INTEGER;
     ALTER TABLE subscription ADD COLUMN unsubscribed_ignored INTEGER NOT NULL DEFAULT 0;
     CREATE TABLE rss_health(
         key TEXT PRIMARY KEY, label TEXT NOT NULL,
         failed_since INTEGER, last_checked INTEGER NOT NULL);",
    "CREATE TABLE status_issue(id TEXT PRIMARY KEY, since INTEGER NOT NULL);",
    "CREATE TABLE notification_open(
         id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL,
         since INTEGER NOT NULL, reminded_at INTEGER NOT NULL);
     CREATE TABLE notification_event(
         key TEXT PRIMARY KEY, body TEXT NOT NULL, category TEXT NOT NULL,
         created_at INTEGER NOT NULL);
     CREATE TABLE notification_delivery(
         event_key TEXT NOT NULL, channel TEXT NOT NULL, sent_at INTEGER,
         last_error TEXT, next_part INTEGER NOT NULL DEFAULT 0,
         PRIMARY KEY(event_key, channel));
     CREATE TABLE notification_channel(
         channel TEXT PRIMARY KEY, last_at INTEGER NOT NULL, last_result TEXT NOT NULL);",
];

fn schema_version(conn: &Connection) -> Result<i64> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

fn initialize_schema(conn: &mut Connection, version: i64, target: i64) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // 备份期间如果有其他进程改了库版本，停止本次启动，避免沿用旧判断。
    if schema_version(&tx)? != version {
        bail!("数据库版本在打开期间发生变化，请重新启动。");
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS cache(
                 key TEXT PRIMARY KEY, value TEXT NOT NULL, fetched_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS mikan_episode(
                 hash TEXT PRIMARY KEY, bangumi_id INTEGER NOT NULL,
                 subgroup_id INTEGER, subgroup_name TEXT);
             CREATE TABLE IF NOT EXISTS mikan_bangumi(
                 bangumi_id INTEGER PRIMARY KEY, bgm_subject_id INTEGER, title TEXT);
             CREATE TABLE IF NOT EXISTS subscription(
                 mikan_bangumi_id INTEGER NOT NULL, subgroup_id INTEGER NOT NULL,
                 bgm_subject_id INTEGER, state TEXT NOT NULL DEFAULT 'active',
                 first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
                 PRIMARY KEY(mikan_bangumi_id, subgroup_id));
             CREATE TABLE IF NOT EXISTS episode_claim(
                 bgm_episode_id INTEGER PRIMARY KEY, bgm_subject_id INTEGER NOT NULL,
                 decision_id INTEGER NOT NULL, claimed_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS decision(
                 id INTEGER PRIMARY KEY, created_at INTEGER NOT NULL,
                 guid TEXT NOT NULL, source TEXT NOT NULL, title TEXT NOT NULL,
                 torrent_url TEXT, pub_date TEXT,
                 mikan_bangumi_id INTEGER, subgroup_id INTEGER,
                 bgm_subject_id INTEGER, bgm_episode_id INTEGER,
                 parsed TEXT, kind TEXT NOT NULL, reason TEXT, target TEXT);
             CREATE INDEX IF NOT EXISTS decision_guid ON decision(guid);",
    )?;
    if version < target {
        for sql in &MIGRATIONS[version.max(0) as usize..target as usize] {
            tx.execute_batch(sql)?;
        }
        tx.pragma_update(None, "user_version", target)?;
    }
    tx.commit()?;
    Ok(())
}

fn backup_before_migration(conn: &Connection, path: &Path, version: i64) -> Result<()> {
    let path = std::path::absolute(path)?;
    let dir = path.parent().context("数据库没有父目录")?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("数据库文件名无效")?;
    let prefix = format!("{name}.bak-v");
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // SQLite 允许 VACUUM INTO 写入空文件；先独占占位，避免覆盖同秒备份。
    let (backup, file) = (0..=999)
        .find_map(|n| {
            let suffix = if n == 0 {
                String::new()
            } else {
                format!("-{n:03}")
            };
            let backup = dir.join(format!("{prefix}{version}-{stamp}{suffix}"));
            match options.open(&backup) {
                Ok(file) => Some(Ok((backup, file))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e).with_context(|| format!("无法创建 {}", backup.display()))),
            }
        })
        .context("同一秒的备份文件名已用完")??;
    let result = (|| -> Result<()> {
        let dest = backup.to_str().context("备份路径不是有效的 UTF-8")?;
        conn.execute("VACUUM INTO ?1", [dest])?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = result {
        if let Err(cleanup) = fs::remove_file(&backup) {
            eprintln!(
                "清理失败的数据库备份 {} 时出错：{cleanup}",
                backup.display()
            );
        }
        return Err(e).with_context(|| format!("无法备份到 {}", backup.display()));
    }
    eprintln!(
        "数据库迁移前已备份到 {}（文件名时间为 UTC）",
        backup.display()
    );
    if let Err(e) = prune_migration_backups(dir, &prefix) {
        eprintln!("清理旧数据库备份失败：{e:#}");
    }
    Ok(())
}

fn prune_migration_backups(dir: &Path, prefix: &str) -> Result<()> {
    let mut backups: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((version, stamp)) = name
            .to_str()
            .and_then(|s| s.strip_prefix(prefix))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        let Some(time) = stamp.get(..15) else {
            continue;
        };
        let suffix = &stamp[15..];
        if version.parse::<u32>().is_ok()
            && chrono::NaiveDateTime::parse_from_str(time, "%Y%m%d-%H%M%S").is_ok()
            && (suffix.is_empty()
                || (suffix.len() == 4
                    && suffix.starts_with('-')
                    && suffix[1..].bytes().all(|b| b.is_ascii_digit())))
            && entry.file_type()?.is_file()
        {
            backups.push((stamp.to_owned(), entry.path()));
        }
    }
    // 时间在版本号之后；不能直接按文件名排序。
    backups.sort_unstable();
    for (_, path) in backups.iter().rev().skip(KEEP_MIGRATION_BACKUPS) {
        fs::remove_file(path).with_context(|| format!("无法删除旧备份 {}", path.display()))?;
    }
    Ok(())
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        // 拒绝打开时，连接析构也不能把未 checkpoint 的 WAL 写回主库。
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        let version = schema_version(&conn)?;
        if version > SCHEMA_VERSION {
            bail!(
                "数据库版本 {version} 比本程序支持的 {SCHEMA_VERSION} 新，可能是回滚了镜像。请换回新版本镜像；本程序不会改动这个库。"
            );
        }
        if (1..SCHEMA_VERSION).contains(&version) && path != Path::new(":memory:") {
            backup_before_migration(&conn, path, version)
                .context("数据库迁移前备份失败，已停止迁移")?;
        }
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        initialize_schema(&mut conn, version, SCHEMA_VERSION)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        let s = Store {
            conn: Mutex::new(conn),
        };
        s.prune()?;
        Ok(s)
    }

    fn c(&self) -> MutexGuard<'_, Connection> {
        // 持锁的线程 panic 后锁会“中毒”；连接本身没坏，继续用
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn prune(&self) -> Result<()> {
        let cutoff = now() - KEEP_NORMAL_DAYS * 86400;
        self.c().execute(
            "DELETE FROM decision WHERE kind = 'download' AND created_at < ?1
             AND id NOT IN (SELECT decision_id FROM episode_claim)",
            params![cutoff],
        )?;
        // 跳过的记录也只留 90 天（删掉后种子若还在 RSS 里，会重新判一次跳过，无害）；
        // 挂起的是问题现场，留着等人看。
        self.c().execute(
            "DELETE FROM decision WHERE kind = 'skip' AND created_at < ?1",
            params![cutoff],
        )?;
        // 通知记录同样只留 90 天，免得无限变大
        self.c().execute(
            "DELETE FROM notification_delivery WHERE event_key IN
             (SELECT key FROM notification_event WHERE created_at < ?1)",
            params![cutoff],
        )?;
        self.c().execute(
            "DELETE FROM notification_event WHERE created_at < ?1",
            params![cutoff],
        )?;
        Ok(())
    }

    // ---- 缓存 ----

    /// 缓存内容和写入时间（不管过没过期）
    pub fn cache_entry(&self, key: &str) -> Result<Option<(String, i64)>> {
        Ok(self
            .c()
            .query_row(
                "SELECT value, fetched_at FROM cache WHERE key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// 不管过没过期都读（界面显示用，不为了显示去联网）
    pub fn cache_get_any(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .c()
            .query_row(
                "SELECT value FROM cache WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn cache_put(&self, key: &str, value: &str) -> Result<()> {
        self.c().execute(
            "INSERT INTO cache(key, value, fetched_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, fetched_at = excluded.fetched_at",
            params![key, value, now()],
        )?;
        Ok(())
    }

    // ---- Mikan 对应关系（永久） ----

    pub fn mikan_episode(&self, hash: &str) -> Result<Option<MikanEpisode>> {
        Ok(self
            .c()
            .query_row(
                "SELECT bangumi_id, subgroup_id, subgroup_name FROM mikan_episode WHERE hash = ?1",
                params![hash],
                |r| {
                    Ok(MikanEpisode {
                        bangumi_id: r.get(0)?,
                        subgroup_id: r.get(1)?,
                        subgroup_name: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn put_mikan_episode(&self, hash: &str, e: &MikanEpisode) -> Result<()> {
        self.c().execute(
            "INSERT OR REPLACE INTO mikan_episode(hash, bangumi_id, subgroup_id, subgroup_name)
             VALUES(?1, ?2, ?3, ?4)",
            params![hash, e.bangumi_id, e.subgroup_id, e.subgroup_name],
        )?;
        Ok(())
    }

    /// 返回 (Bangumi 条目 ID, Mikan 上的番名)
    pub fn mikan_bangumi(&self, bangumi_id: u32) -> Result<Option<(Option<u32>, Option<String>)>> {
        Ok(self
            .c()
            .query_row(
                "SELECT bgm_subject_id, title FROM mikan_bangumi WHERE bangumi_id = ?1",
                params![bangumi_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn mikan_subgroup_name(&self, bangumi_id: u32, subgroup_id: u32) -> Result<Option<String>> {
        Ok(self
            .c()
            .query_row(
                "SELECT subgroup_name FROM mikan_episode
             WHERE bangumi_id = ?1 AND subgroup_id = ?2 AND subgroup_name IS NOT NULL LIMIT 1",
                params![bangumi_id, subgroup_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn put_mikan_bangumi(
        &self,
        bangumi_id: u32,
        subject: Option<u32>,
        title: Option<&str>,
    ) -> Result<()> {
        self.c().execute(
            "INSERT OR REPLACE INTO mikan_bangumi(bangumi_id, bgm_subject_id, title) VALUES(?1, ?2, ?3)",
            params![bangumi_id, subject, title],
        )?;
        Ok(())
    }

    // ---- 订阅 ----

    /// 登记订阅。非 Mikan 的 RSS 用 mikan_bangumi_id = 0、subgroup_id = 链接的哈希，source 记链接。
    pub fn touch_subscription(
        &self,
        mikan_bangumi_id: u32,
        subgroup_id: u32,
        subject: Option<u32>,
        source: Option<&str>,
    ) -> Result<SubState> {
        let t = now();
        self.c().execute(
            "INSERT INTO subscription(mikan_bangumi_id, subgroup_id, bgm_subject_id, first_seen, last_seen, source)
             VALUES(?1, ?2, ?3, ?4, ?4, ?5)
             ON CONFLICT(mikan_bangumi_id, subgroup_id) DO UPDATE SET
                 last_seen = excluded.last_seen,
                 bgm_subject_id = COALESCE(excluded.bgm_subject_id, bgm_subject_id),
                 source = COALESCE(excluded.source, source)",
            params![mikan_bangumi_id, subgroup_id, subject, t, source],
        )?;
        let (state, unsubscribed_at): (String, Option<i64>) = self.c().query_row(
            "SELECT state, unsubscribed_at FROM subscription WHERE mikan_bangumi_id = ?1 AND subgroup_id = ?2",
            params![mikan_bangumi_id, subgroup_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if unsubscribed_at.is_some() {
            return Ok(SubState::Unsubscribed);
        }
        Ok(match state.as_str() {
            "archived" => SubState::Archived,
            "unsubscribed" => SubState::Unsubscribed,
            _ => SubState::Active,
        })
    }

    /// 仅聚合 RSS 中实际出现过的订阅有退订检测资格；手动归档不自动恢复。
    pub fn aggregate_seen(&self, bangumi: u32, group: u32) -> Result<()> {
        self.c().execute(
            "INSERT INTO subscription(mikan_bangumi_id, subgroup_id, first_seen, last_seen, origin)
             VALUES(?1, ?2, ?3, ?3, 'aggregate')
             ON CONFLICT(mikan_bangumi_id, subgroup_id) DO UPDATE SET
                origin = 'aggregate', missing_guid = NULL, missing_since = NULL,
                missing_confirmed_at = NULL, unsubscribed_at = NULL,
                unsubscribed_ignored = 0, state = CASE WHEN state = 'unsubscribed' THEN 'active' ELSE state END",
            params![bangumi, group, now()],
        )?;
        Ok(())
    }

    pub fn direct_seen(&self, bangumi: u32, group: u32) -> Result<()> {
        self.c().execute(
            "UPDATE subscription SET origin = 'direct', state = CASE
               WHEN state = 'unsubscribed' THEN 'active' ELSE state END,
               unsubscribed_at = NULL, unsubscribed_ignored = 0, missing_guid = NULL, missing_since = NULL,
               missing_confirmed_at = NULL
             WHERE mikan_bangumi_id = ?1 AND subgroup_id = ?2",
            params![bangumi, group],
        )?;
        Ok(())
    }

    /// 时间从首次看到单番的新条目算；只在成功读取且缺席的聚合 RSS 中确认。
    pub fn solo_missing(
        &self,
        bangumi: u32,
        group: u32,
        guid: &str,
        aggregate_succeeded: bool,
        at: i64,
    ) -> Result<bool> {
        let c = self.c();
        c.execute(
            "UPDATE subscription SET missing_guid = ?3, missing_since = ?4
             WHERE mikan_bangumi_id = ?1 AND subgroup_id = ?2 AND origin = 'aggregate'
               AND state IN ('active', 'archived') AND unsubscribed_at IS NULL AND missing_since IS NULL",
            params![bangumi, group, guid, at],
        )?;
        if aggregate_succeeded {
            c.execute(
                "UPDATE subscription SET missing_confirmed_at = COALESCE(missing_confirmed_at, ?3)
                 WHERE mikan_bangumi_id = ?1 AND subgroup_id = ?2 AND origin = 'aggregate'
                   AND state IN ('active', 'archived') AND unsubscribed_at IS NULL AND missing_since <= ?3",
                params![bangumi, group, at],
            )?;
        }
        Ok(c.execute(
            "UPDATE subscription SET state = CASE WHEN state = 'archived' THEN state ELSE 'unsubscribed' END, unsubscribed_at = ?3
             WHERE mikan_bangumi_id = ?1 AND subgroup_id = ?2 AND origin = 'aggregate'
               AND state IN ('active', 'archived') AND unsubscribed_at IS NULL AND missing_confirmed_at IS NOT NULL
               AND missing_since <= ?3 - 21600",
            params![bangumi, group, at],
        )? > 0)
    }

    pub fn ignore_unsubscribed(&self, bangumi: u32, group: u32) -> Result<()> {
        self.c().execute(
            "UPDATE subscription SET unsubscribed_ignored = 1
             WHERE mikan_bangumi_id = ?1 AND subgroup_id = ?2 AND unsubscribed_at IS NOT NULL",
            params![bangumi, group],
        )?;
        Ok(())
    }

    pub fn subject_archived(&self, subject: u32) -> Result<bool> {
        let n: i64 = self.c().query_row(
            "SELECT COUNT(*) FROM subscription WHERE bgm_subject_id = ?1 AND state = 'archived'",
            params![subject],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn archive_subject(&self, subject: u32) -> Result<()> {
        self.c().execute(
            "UPDATE subscription SET state = 'archived' WHERE bgm_subject_id = ?1 AND state = 'active'",
            params![subject],
        )?;
        Ok(())
    }

    pub fn active_subscriptions(&self) -> Result<Vec<(u32, u32)>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT mikan_bangumi_id, subgroup_id FROM subscription WHERE state = 'active' AND mikan_bangumi_id != 0",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---- 每集认领 ----

    pub fn claimed(&self, bgm_episode_id: u32) -> Result<bool> {
        Ok(self
            .c()
            .query_row(
                "SELECT 1 FROM episode_claim WHERE bgm_episode_id = ?1",
                params![bgm_episode_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn claim(&self, bgm_episode_id: u32, subject: u32, decision_id: i64) -> Result<()> {
        self.c().execute(
            "INSERT OR IGNORE INTO episode_claim(bgm_episode_id, bgm_subject_id, decision_id, claimed_at)
             VALUES(?1, ?2, ?3, ?4)",
            params![bgm_episode_id, subject, decision_id, now()],
        )?;
        Ok(())
    }

    pub fn claimed_count(&self, subject: u32, episode_ids: &[u32]) -> Result<usize> {
        let mut n = 0;
        for id in episode_ids {
            let hit: Option<i64> = self
                .c()
                .query_row(
                    "SELECT 1 FROM episode_claim WHERE bgm_episode_id = ?1 AND bgm_subject_id = ?2",
                    params![id, subject],
                    |r| r.get(0),
                )
                .optional()?;
            n += hit.is_some() as usize;
        }
        Ok(n)
    }

    // ---- 决定记录 ----

    /// 这个种子是否已经有了最终决定（下载或跳过）。挂起的每次都重新判断。
    pub fn finally_decided(&self, guid: &str) -> Result<bool> {
        let kind: Option<String> = self
            .c()
            .query_row(
                "SELECT kind FROM decision WHERE guid = ?1 ORDER BY id DESC LIMIT 1",
                params![guid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(matches!(kind.as_deref(), Some("download" | "skip")))
    }

    /// 写一条决定。和这个种子上一条决定完全相同（类型和原因都一样）时不重复写，返回上一条的 id。
    pub fn record(&self, d: &NewDecision) -> Result<i64> {
        let last: Option<(i64, String, Option<String>)> = self
            .c()
            .query_row(
                "SELECT id, kind, reason FROM decision WHERE guid = ?1 ORDER BY id DESC LIMIT 1",
                params![d.guid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((id, kind, reason)) = last {
            if kind == d.kind && reason.as_deref() == d.reason {
                return Ok(id);
            }
        }
        let c = self.c();
        c.execute(
            "INSERT INTO decision(created_at, guid, source, title, torrent_url, pub_date, pub_raw,
                 mikan_bangumi_id, subgroup_id, bgm_subject_id, bgm_episode_id, parsed, kind, reason, target)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                now(), d.guid, d.source, d.title, d.torrent_url, d.pub_date, d.pub_raw,
                d.mikan_bangumi_id, d.subgroup_id, d.bgm_subject_id, d.bgm_episode_id,
                d.parsed, d.kind, d.reason, d.target
            ],
        )?;
        Ok(c.last_insert_rowid())
    }

    // ---- 推送 ----

    /// 已决定下载、还没推给 qB 的（按发布时间先后）。
    pub fn pending_pushes(&self, limit: Option<usize>) -> Result<Vec<PendingPush>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT d.id, d.torrent_url, d.target FROM decision d
             JOIN episode_claim c ON c.decision_id = d.id
             WHERE d.kind = 'download' AND d.pushed_at IS NULL AND d.torrent_url IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM subscription s
                   WHERE s.mikan_bangumi_id = d.mikan_bangumi_id
                     AND s.subgroup_id = d.subgroup_id AND s.unsubscribed_at IS NOT NULL)
             ORDER BY d.pub_date, d.id LIMIT ?1",
        )?;
        let lim = limit.map_or(-1, |l| l as i64);
        let rows = st.query_map(params![lim], |r| {
            Ok(PendingPush {
                decision_id: r.get(0)?,
                torrent_url: r.get(1)?,
                target: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// mode：real 真推；dry 模拟（只算改名方案，不碰 qB）
    pub fn mark_pushed(&self, decision_id: i64, hash: &str, mode: &str, plan: &str) -> Result<()> {
        self.c().execute(
            "UPDATE decision SET pushed_at = ?1, qb_hash = ?2, push_error = NULL, push_mode = ?3, push_plan = ?4
             WHERE id = ?5",
            params![now(), hash, mode, plan, decision_id],
        )?;
        Ok(())
    }

    pub fn mark_push_error(&self, decision_id: i64, err: &str) -> Result<()> {
        self.c().execute(
            "UPDATE decision SET push_error = ?1 WHERE id = ?2",
            params![err, decision_id],
        )?;
        Ok(())
    }

    /// 把所有已决定下载的标记成“已推送”，不真的推。用于接手时跳过历史集数（需要人明确执行）。
    pub fn mark_all_pushed_without_pushing(&self) -> Result<usize> {
        Ok(self.c().execute(
            "UPDATE decision SET pushed_at = ?1, push_mode = 'baseline'
             WHERE kind = 'download' AND pushed_at IS NULL",
            params![now()],
        )?)
    }

    // ---- 界面用 ----

    pub fn subscriptions(&self) -> Result<Vec<SubRow>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT s.mikan_bangumi_id, s.subgroup_id, s.bgm_subject_id, s.state, b.title,
                    (SELECT subgroup_name FROM mikan_episode e
                     WHERE e.bangumi_id = s.mikan_bangumi_id AND e.subgroup_id = s.subgroup_id
                       AND subgroup_name IS NOT NULL LIMIT 1),
                    s.last_seen, s.source, s.unsubscribed_at, s.unsubscribed_ignored
             FROM subscription s LEFT JOIN mikan_bangumi b ON b.bangumi_id = s.mikan_bangumi_id
             ORDER BY s.state, s.last_seen DESC",
        )?;
        let rows = st.query_map([], |r| {
            Ok(SubRow {
                mikan_bangumi_id: r.get(0)?,
                subgroup_id: r.get(1)?,
                subject_id: r.get(2)?,
                archived: r.get::<_, String>(3)? == "archived",
                unsubscribed_at: r.get(8)?,
                unsubscribed_ignored: r.get::<_, i64>(9)? != 0,
                mikan_title: r.get(4)?,
                subgroup_name: r.get(5)?,
                last_seen: r.get(6)?,
                source: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_subscription_state(
        &self,
        mikan_bangumi_id: u32,
        subgroup_id: u32,
        archived: bool,
    ) -> Result<()> {
        self.c().execute(
            "UPDATE subscription SET state = ?1, unsubscribed_at = NULL, unsubscribed_ignored = 0,
                 missing_guid = NULL, missing_since = NULL, missing_confirmed_at = NULL
             WHERE mikan_bangumi_id = ?2 AND subgroup_id = ?3",
            params![
                if archived { "archived" } else { "active" },
                mikan_bangumi_id,
                subgroup_id
            ],
        )?;
        Ok(())
    }

    /// 整季归档或恢复：同一条目的各个字幕组一起改。已在 Mikan 退订的不动。
    pub fn set_subject_state(&self, subject: u32, archived: bool) -> Result<()> {
        let (from, to) = if archived {
            ("active", "archived")
        } else {
            ("archived", "active")
        };
        self.c().execute(
            "UPDATE subscription SET state = ?1, missing_guid = NULL, missing_since = NULL,
                 missing_confirmed_at = NULL
             WHERE bgm_subject_id = ?2 AND state = ?3",
            params![to, subject, from],
        )?;
        Ok(())
    }

    fn decision_rows(
        &self,
        where_sql: &str,
        p: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<DecisionRow>> {
        let sql = format!(
            "SELECT id, created_at, title, kind, reason, target, bgm_subject_id, push_mode, push_error, guid
             FROM decision d WHERE {where_sql}"
        );
        let c = self.c();
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(p, |r| {
            Ok(DecisionRow {
                id: r.get(0)?,
                created_at: r.get(1)?,
                title: r.get(2)?,
                guid: r.get(9)?,
                kind: r.get(3)?,
                reason: r.get(4)?,
                target: r.get(5)?,
                subject_id: r.get(6)?,
                push_mode: r.get(7)?,
                push_error: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// 最近的动作（跳过和临时等待不是动作，不占首页空间）。
    pub fn recent_decisions(&self, limit: u32) -> Result<Vec<DecisionRow>> {
        self.decision_rows(
            "kind NOT IN ('skip', 'wait_dependency') AND COALESCE(push_mode, '') != 'baseline' ORDER BY id DESC LIMIT ?1",
            &[&limit],
        )
    }

    /// 问题：仍挂起的（每个种子最新一条是挂起），以及推送失败的。
    pub fn problems(&self) -> Result<Vec<DecisionRow>> {
        let mut rows = self.decision_rows(
            "((kind = 'hold' AND id = (SELECT MAX(id) FROM decision WHERE guid = d.guid))
               OR (kind = 'download' AND push_error IS NOT NULL AND pushed_at IS NULL))
             AND NOT EXISTS (SELECT 1 FROM subscription s
                 WHERE s.mikan_bangumi_id = d.mikan_bangumi_id
                   AND s.subgroup_id = d.subgroup_id AND s.unsubscribed_at IS NOT NULL)
             ORDER BY id DESC",
            &[],
        )?;
        rows.retain(|d| match d.kind.as_str() {
            "hold" => !d
                .reason
                .as_deref()
                .is_some_and(crate::health::is_legacy_network_hold),
            _ => !d
                .push_error
                .as_deref()
                .is_some_and(|e| e.starts_with(crate::health::WAIT_PUSH_PREFIX)),
        });
        Ok(rows)
    }

    /// 从旧版迁入、或转为等待依赖的种子，关闭旧通知时不逐条宣布「已解除」。
    pub fn silent_hold_notice_ids(&self) -> Result<std::collections::HashSet<String>> {
        let c = self.c();
        let mut stmt = c.prepare(
            "SELECT guid, kind, reason FROM decision d
             WHERE (kind = 'wait_dependency' OR (kind = 'hold' AND reason LIKE '出错：%'))
                AND id = (SELECT MAX(id) FROM decision WHERE guid = d.guid AND kind IN ('hold', 'wait_dependency'))",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut ids = std::collections::HashSet::new();
        for row in rows {
            let (guid, kind, reason) = row?;
            if kind == "wait_dependency"
                || reason
                    .as_deref()
                    .is_some_and(crate::health::is_legacy_network_hold)
            {
                ids.insert(format!("hold:{}", rss_key(&guid)));
            }
        }
        Ok(ids)
    }

    pub fn silent_push_notice_ids(&self) -> Result<std::collections::HashSet<String>> {
        let c = self.c();
        let mut stmt = c.prepare("SELECT guid FROM decision WHERE kind='download' AND pushed_at IS NULL AND push_error LIKE ?1")?;
        let prefix = format!("{}%", crate::health::WAIT_PUSH_PREFIX);
        let rows = stmt.query_map([prefix], |r| {
            let guid: String = r.get(0)?;
            Ok(format!("push_failed:{}", rss_key(&guid)))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// 完整问题行包含 guid，API 用它的哈希产生跨轮次稳定 ID。
    pub fn status_decisions(&self) -> Result<Vec<DecisionRow>> {
        self.problems()
    }

    /// RSS 失败窗口在成功读取（含合法空 RSS）时重置；密钥只存哈希。
    pub fn rss_result(&self, url: &str, label: &str, success: bool, at: i64) -> Result<()> {
        let key = rss_key(url);
        self.c().execute(
            "INSERT INTO rss_health(key, label, failed_since, last_checked)
             VALUES(?1, ?2, CASE WHEN ?3 THEN NULL ELSE ?4 END, ?4)
             ON CONFLICT(key) DO UPDATE SET label = excluded.label,
               failed_since = CASE WHEN ?3 THEN NULL
                   ELSE COALESCE(rss_health.failed_since, ?4) END,
               last_checked = ?4",
            params![key, crate::http::redact(label), success, at],
        )?;
        Ok(())
    }

    pub fn rss_failure(&self, url: &str, at: i64) -> Result<Option<(String, i64)>> {
        Ok(self
            .c()
            .query_row(
                "SELECT label, failed_since FROM rss_health
             WHERE key = ?1 AND failed_since < ?2",
                params![rss_key(url), at - 7200],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// 只追踪当前的缺集/停更，解决后删掉；同一问题重现会重计时间。
    pub fn issue_since(
        &self,
        ids: &[String],
        at: i64,
    ) -> Result<std::collections::HashMap<String, i64>> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let mut since = std::collections::HashMap::new();
        for id in ids {
            tx.execute(
                "INSERT OR IGNORE INTO status_issue(id, since) VALUES(?1, ?2)",
                params![id, at],
            )?;
            since.insert(
                id.clone(),
                tx.query_row(
                    "SELECT since FROM status_issue WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?,
            );
        }
        // 仅此接口维护的动态问题使用该表。
        let mut st = tx.prepare("SELECT id FROM status_issue")?;
        let old: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        drop(st);
        for id in old {
            if !since.contains_key(&id) {
                tx.execute("DELETE FROM status_issue WHERE id = ?1", params![id])?;
            }
        }
        tx.commit()?;
        Ok(since)
    }

    pub fn week_downloads(&self, at: i64) -> Result<Vec<(String, i64, Option<u32>)>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT target, created_at, bgm_subject_id FROM decision WHERE kind = 'download'
             AND target IS NOT NULL AND created_at >= ?1 ORDER BY created_at DESC",
        )?;
        Ok(st
            .query_map(params![at - 7 * 86400], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn problem_count(&self) -> Result<usize> {
        Ok(self.problems()?.len())
    }

    /// 人工忽略一个挂起项：写一条“跳过”，之后不再判断它。
    pub fn ignore(&self, decision_id: i64) -> Result<()> {
        let c = self.c();
        c.execute(
            "INSERT INTO decision(created_at, guid, source, title, torrent_url, pub_date, pub_raw,
                 mikan_bangumi_id, subgroup_id, bgm_subject_id, bgm_episode_id, parsed, kind, reason)
             SELECT ?1, guid, source, title, torrent_url, pub_date, pub_raw,
                 mikan_bangumi_id, subgroup_id, bgm_subject_id, bgm_episode_id, parsed, 'skip', 'Akari 在界面上忽略'
             FROM decision WHERE id = ?2 AND kind = 'hold'",
            params![now(), decision_id],
        )?;
        Ok(())
    }

    /// 某一季每一集的认领情况
    pub fn claims_for(&self, subject: u32) -> Result<Vec<ClaimRow>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT c.bgm_episode_id, d.target, d.push_mode, d.pushed_at IS NOT NULL, d.push_error
             FROM episode_claim c LEFT JOIN decision d ON d.id = c.decision_id
             WHERE c.bgm_subject_id = ?1",
        )?;
        let rows = st.query_map(params![subject], |r| {
            Ok(ClaimRow {
                episode_id: r.get(0)?,
                target: r.get(1)?,
                push_mode: r.get(2)?,
                pushed: r.get(3)?,
                push_error: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// 手动补集：直接写一条下载决定并认领。这一集已被认领时返回 Ok(None)。
    pub fn record_manual(
        &self,
        guid: &str,
        title: &str,
        torrent_url: &str,
        subject: u32,
        episode_id: u32,
        target: &str,
    ) -> Result<Option<i64>> {
        if self.claimed(episode_id)? {
            return Ok(None);
        }
        let id = self.record(&NewDecision {
            guid,
            source: "manual",
            title,
            torrent_url: Some(torrent_url),
            pub_date: None,
            pub_raw: None,
            mikan_bangumi_id: None,
            subgroup_id: None,
            bgm_subject_id: Some(subject),
            bgm_episode_id: Some(episode_id),
            parsed: None,
            kind: "download",
            reason: Some("手动补集"),
            target: Some(target),
        })?;
        self.claim(episode_id, subject, id)?;
        Ok(Some(id))
    }

    pub fn notification_open(&self) -> Result<Vec<NoticeOpen>> {
        let c = self.c();
        let mut st =
            c.prepare("SELECT id, kind, title, since, reminded_at FROM notification_open")?;
        Ok(st
            .query_map([], |r| {
                Ok(NoticeOpen {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    title: r.get(2)?,
                    since: r.get(3)?,
                    reminded_at: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn notice_open(&self, id: &str, kind: &str, title: &str, at: i64) -> Result<()> {
        self.c().execute(
            "INSERT OR IGNORE INTO notification_open(id, kind, title, since, reminded_at)
            VALUES(?1, ?2, ?3, ?4, ?4)",
            params![id, kind, title, at],
        )?;
        Ok(())
    }

    pub fn notice_close(&self, id: &str) -> Result<()> {
        self.c()
            .execute("DELETE FROM notification_open WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn notice_reminded(&self, id: &str, at: i64) -> Result<()> {
        self.c().execute(
            "UPDATE notification_open SET reminded_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }

    pub fn queue_notice(&self, key: &str, category: &str, body: &str, at: i64) -> Result<()> {
        self.c().execute(
            "INSERT OR IGNORE INTO notification_event(key, category, body, created_at)
            VALUES(?1, ?2, ?3, ?4)",
            params![key, category, body, at],
        )?;
        Ok(())
    }

    pub fn pending_notices(&self, channel: &str) -> Result<Vec<(String, String, usize)>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT e.key, e.body, COALESCE(d.next_part, 0) FROM notification_event e
           LEFT JOIN notification_delivery d ON d.event_key = e.key AND d.channel = ?1
           WHERE d.sent_at IS NULL AND e.created_at >= ?2
           ORDER BY e.created_at, e.key LIMIT 20",
        )?;
        // 只投递一天内的：后开的渠道不补发旧通知，长期发不出去的也不会攒一大堆
        let since = now() - NOTICE_MAX_AGE_SECS;
        Ok(st
            .query_map(params![channel, since], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn notice_progress(&self, channel: &str, key: &str, next_part: usize) -> Result<()> {
        self.c().execute(
            "INSERT INTO notification_delivery(event_key, channel, next_part)
            VALUES(?1, ?2, ?3) ON CONFLICT(event_key, channel) DO UPDATE SET
            next_part = excluded.next_part",
            params![key, channel, next_part],
        )?;
        Ok(())
    }

    pub fn notice_result(
        &self,
        channel: &str,
        key: Option<&str>,
        error: Option<&str>,
        at: i64,
    ) -> Result<()> {
        if let Some(key) = key {
            self.c().execute(
                "INSERT INTO notification_delivery(event_key, channel, sent_at, last_error)
                VALUES(?1, ?2, ?3, ?4) ON CONFLICT(event_key, channel) DO UPDATE SET
                sent_at = excluded.sent_at, last_error = excluded.last_error",
                params![key, channel, error.is_none().then_some(at), error],
            )?;
        }
        self.c().execute(
            "INSERT INTO notification_channel(channel, last_at, last_result)
            VALUES(?1, ?2, ?3) ON CONFLICT(channel) DO UPDATE SET
            last_at = excluded.last_at, last_result = excluded.last_result",
            params![channel, at, error.unwrap_or("发送成功")],
        )?;
        Ok(())
    }

    pub fn notice_channel_status(&self, channel: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .c()
            .query_row(
                "SELECT last_at, last_result FROM notification_channel WHERE channel = ?1",
                [channel],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn set_status(&self, key: &str, value: &str) -> Result<()> {
        self.cache_put(&format!("status:{key}"), value)
    }

    pub fn status(&self, key: &str) -> Result<Option<(String, i64)>> {
        Ok(self
            .c()
            .query_row(
                "SELECT value, fetched_at FROM cache WHERE key = ?1",
                params![format!("status:{key}")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// 当前仍挂起的问题：每个种子取最新一条，最新一条是挂起的才算。
    pub fn open_problems(&self) -> Result<Vec<(String, String, String)>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT d.title, COALESCE(d.reason, ''), COALESCE(d.pub_date, '') FROM decision d
             WHERE d.kind = 'hold' AND d.id = (SELECT MAX(id) FROM decision WHERE guid = d.guid)
             ORDER BY d.pub_date DESC",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut rows: Vec<(String, String, String)> = rows.collect::<Result<_, _>>()?;
        rows.retain(|(_, reason, _)| !crate::health::is_legacy_network_hold(reason));
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "banri-migration-{}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort_unstable();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn table_exists(conn: &Connection, table: &str) -> bool {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
            [table],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn new_db_needs_no_backup() {
        let dir = TempDir::new();
        let store = Store::open(&dir.0.join("banri.db")).unwrap();
        assert_eq!(schema_version(&store.c()).unwrap(), 6);
        drop(store);
        assert_eq!(dir.names(), ["banri.db"]);
    }

    #[test]
    fn old_db_backup_includes_uncheckpointed_wal_before_migration() {
        let dir = TempDir::new();
        let path = dir.0.join("banri.db");
        let mut old = Connection::open(&path).unwrap();
        initialize_schema(&mut old, 0, 3).unwrap();
        old.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             INSERT INTO cache VALUES ('wal-test', 'preserved', 1);",
        )
        .unwrap();
        assert!(dir.0.join("banri.db-wal").metadata().unwrap().len() > 0);

        let store = Store::open(&path).unwrap();
        assert_eq!(schema_version(&store.c()).unwrap(), 6);
        assert!(table_exists(&store.c(), "notification_delivery"));
        let backups: Vec<_> = dir
            .names()
            .into_iter()
            .filter(|s| s.starts_with("banri.db.bak-v3-"))
            .collect();
        assert_eq!(backups.len(), 1);
        let backup = Connection::open(dir.0.join(&backups[0])).unwrap();
        assert_eq!(schema_version(&backup).unwrap(), 3);
        assert!(!table_exists(&backup, "rss_health"));
        let value: String = backup
            .query_row("SELECT value FROM cache WHERE key='wal-test'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(value, "preserved");
    }

    #[test]
    fn newer_db_is_rejected_without_writes() {
        for wal in [false, true] {
            let dir = TempDir::new();
            let path = dir.0.join("banri.db");
            let conn = Connection::open(&path).unwrap();
            if wal {
                conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
                    .unwrap();
                conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                    .unwrap();
            }
            conn.pragma_update(None, "user_version", 99).unwrap();
            drop(conn);
            let before = fs::read(&path).unwrap();
            let wal_before = wal.then(|| fs::read(dir.0.join("banri.db-wal")).unwrap());

            let error = Store::open(&path)
                .err()
                .expect("应拒绝新版本库")
                .to_string();
            assert!(
                error.contains("数据库版本 99") && error.contains("支持的 6"),
                "{error}"
            );
            assert_eq!(fs::read(&path).unwrap(), before);
            if let Some(wal_before) = wal_before {
                assert_eq!(fs::read(dir.0.join("banri.db-wal")).unwrap(), wal_before);
            }
            let conn = Connection::open(&path).unwrap();
            assert_eq!(schema_version(&conn).unwrap(), 99);
            assert!(!table_exists(&conn, "cache"));
        }
    }

    #[test]
    fn migration_keeps_three_newest_backups_for_this_db() {
        let dir = TempDir::new();
        for name in [
            "banri.db.bak-v5-20200101-000000",
            "banri.db.bak-v2-20200102-000000",
            "banri.db.bak-v1-20200103-000000",
            "banri.db.bak-v2-20200104-000000",
            "banri.db.bak-v3-manual",
            "other.db.bak-v5-20200101-000000",
        ] {
            fs::write(dir.0.join(name), []).unwrap();
        }
        let path = dir.0.join("banri.db");
        let mut old = Connection::open(&path).unwrap();
        initialize_schema(&mut old, 0, 3).unwrap();
        drop(old);
        drop(Store::open(&path).unwrap());

        let names = dir.names();
        let new_backups: Vec<_> = names
            .iter()
            .filter(|s| s.starts_with("banri.db.bak-v3-") && *s != "banri.db.bak-v3-manual")
            .collect();
        assert_eq!(new_backups.len(), 1);
        assert_eq!(
            names,
            [
                "banri.db",
                "banri.db.bak-v1-20200103-000000",
                "banri.db.bak-v2-20200104-000000",
                new_backups[0].as_str(),
                "banri.db.bak-v3-manual",
                "other.db.bak-v5-20200101-000000",
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_backup_stops_migration() {
        let dir = TempDir::new();
        // 240 字节的库名可创建，带备份后缀后超过 Linux 常见文件系统的 255 字节上限。
        let path = dir.0.join("x".repeat(240));
        let mut old = Connection::open(&path).unwrap();
        initialize_schema(&mut old, 0, 3).unwrap();
        drop(old);
        let before = fs::read(&path).unwrap();

        let error = Store::open(&path)
            .err()
            .expect("备份创建失败应停止迁移")
            .to_string();
        assert!(error.contains("备份失败，已停止迁移"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn stale_notices_are_not_delivered_and_get_pruned() {
        let st = Store::open(Path::new(":memory:")).unwrap();
        st.queue_notice("old", "problem", "旧通知", now() - 2 * 86400)
            .unwrap();
        st.queue_notice("new", "problem", "新通知", now()).unwrap();
        let keys: Vec<String> = st
            .pending_notices("qq")
            .unwrap()
            .into_iter()
            .map(|x| x.0)
            .collect();
        assert_eq!(keys, vec!["new".to_string()]);
        st.queue_notice("ancient", "problem", "很旧", now() - 100 * 86400)
            .unwrap();
        st.prune().unwrap();
        let n: i64 = st
            .c()
            .query_row("SELECT COUNT(*) FROM notification_event", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn mikan_unsubscribe_requires_six_hours_and_successful_absence() {
        let st = Store::open(Path::new(":memory:")).unwrap();
        st.aggregate_seen(12, 34).unwrap();
        let t = 1_800_000_000;
        assert!(!st.solo_missing(12, 34, "new", true, t).unwrap());
        assert!(!st.solo_missing(12, 34, "new", false, t + 21599).unwrap());
        // 初始同轮成功读取已是窗口内证据，后续一轮失败不撤销它。
        assert!(st.solo_missing(12, 34, "new", false, t + 21600).unwrap());
        assert!(st.active_subscriptions().unwrap().is_empty());
        assert!(st.subscriptions().unwrap()[0].unsubscribed_at.is_some());
        // 停止推送尚未下发的队列；重新订阅后继续处理。
        let id = st
            .record(&NewDecision {
                guid: "new",
                source: "mikan",
                title: "集数",
                torrent_url: Some("https://example.org/1.torrent"),
                pub_date: None,
                pub_raw: None,
                mikan_bangumi_id: Some(12),
                subgroup_id: Some(34),
                bgm_subject_id: Some(5),
                bgm_episode_id: Some(9),
                parsed: None,
                kind: "download",
                reason: None,
                target: Some("/tmp/S01E01.mkv"),
            })
            .unwrap();
        st.claim(9, 5, id).unwrap();
        assert!(st.pending_pushes(None).unwrap().is_empty());
        st.aggregate_seen(12, 34).unwrap();
        assert_eq!(st.active_subscriptions().unwrap(), vec![(12, 34)]);
        assert!(st.subscriptions().unwrap()[0].unsubscribed_at.is_none());
        assert_eq!(st.pending_pushes(None).unwrap().len(), 1);
    }

    #[test]
    fn mikan_failed_aggregate_never_confirms_and_direct_feed_is_exempt() {
        let st = Store::open(Path::new(":memory:")).unwrap();
        st.aggregate_seen(12, 34).unwrap();
        let t = 1_800_000_000;
        assert!(!st.solo_missing(12, 34, "new", false, t).unwrap());
        assert!(!st.solo_missing(12, 34, "new", false, t + 86400).unwrap());
        assert_eq!(st.active_subscriptions().unwrap(), vec![(12, 34)]);
        st.direct_seen(12, 34).unwrap();
        assert!(!st.solo_missing(12, 34, "other", true, t + 90000).unwrap());
        assert!(st.subscriptions().unwrap()[0].unsubscribed_at.is_none());
    }

    #[test]
    fn archived_never_resumes_and_ignored_unsubscribed_disappears() {
        let st = Store::open(Path::new(":memory:")).unwrap();
        st.aggregate_seen(12, 34).unwrap();
        st.set_subscription_state(12, 34, true).unwrap();
        st.aggregate_seen(12, 34).unwrap();
        assert!(st.subscriptions().unwrap()[0].archived);
        st.set_subscription_state(12, 34, false).unwrap();
        let t = 1_800_000_000;
        st.solo_missing(12, 34, "new", true, t).unwrap();
        st.solo_missing(12, 34, "new", true, t + 21601).unwrap();
        st.ignore_unsubscribed(12, 34).unwrap();
        assert!(st.subscriptions().unwrap()[0].unsubscribed_ignored);
        st.touch_subscription(12, 35, Some(123), None).unwrap();
        st.touch_subscription(12, 34, Some(123), None).unwrap();
        st.archive_subject(123).unwrap();
        assert!(
            st.subscriptions()
                .unwrap()
                .iter()
                .any(|s| s.subgroup_id == 34 && s.unsubscribed_at.is_some())
        );
        st.aggregate_seen(12, 34).unwrap();
        assert!(!st.subscriptions().unwrap()[0].unsubscribed_ignored);
    }

    #[test]
    fn rss_failure_resets_on_success() {
        let st = Store::open(Path::new(":memory:")).unwrap();
        let url = "https://example.org/rss?token=secret";
        let t = 1_800_000_000;
        st.rss_result(url, url, false, t).unwrap();
        assert!(st.rss_failure(url, t + 7200).unwrap().is_none());
        assert_eq!(st.rss_failure(url, t + 7201).unwrap().unwrap().1, t);
        assert!(
            !st.rss_failure(url, t + 7201)
                .unwrap()
                .unwrap()
                .0
                .contains("secret")
        );
        st.rss_result(url, url, true, t + 7202).unwrap();
        assert!(st.rss_failure(url, t + 20000).unwrap().is_none());
    }

    #[test]
    fn record_keeps_pub_raw() {
        let path = std::env::temp_dir().join(format!("banri-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let st = Store::open(&path).unwrap();
        let id = st
            .record(&NewDecision {
                guid: "g",
                source: "s",
                title: "t",
                torrent_url: None,
                pub_date: Some("2026-11-21".into()),
                pub_raw: Some("2026-11-21T13:20:05.123"),
                mikan_bangumi_id: None,
                subgroup_id: None,
                bgm_subject_id: None,
                bgm_episode_id: None,
                parsed: None,
                kind: "download",
                reason: None,
                target: Some("x"),
            })
            .unwrap();
        let raw: Option<String> = st
            .c()
            .query_row("SELECT pub_raw FROM decision WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(raw.as_deref(), Some("2026-11-21T13:20:05.123"));
        drop(st);
        let _ = std::fs::remove_file(&path);
    }
}
