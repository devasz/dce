use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

use serde::{Deserialize, Serialize};

use crate::error::{DceError, Result};
use crate::fast_writer::write_u64_into;
use crate::linux::xdg_data_dir;
use crate::models::{Channel, Guild, Message};
use crate::snowflake::Snowflake;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

#[repr(C)]
struct Sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3Stmt {
    _private: [u8; 0],
}

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        pp_db: *mut *mut Sqlite3,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
    fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
    fn sqlite3_exec(
        db: *mut Sqlite3,
        sql: *const c_char,
        callback: *const c_void,
        arg: *mut c_void,
        errmsg: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_free(ptr: *mut c_void);
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut Sqlite3Stmt,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_reset(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_changes(db: *mut Sqlite3) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut Sqlite3Stmt,
        idx: c_int,
        val: *const c_char,
        n: c_int,
        destructor: isize,
    ) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
    fn sqlite3_bind_null(stmt: *mut Sqlite3Stmt, idx: c_int) -> c_int;
    fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
    fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
}

const SQLITE_TRANSIENT: isize = -1;
const SQLITE_STATIC: isize = 0;
const SQLITE_NULL: c_int = 5;

struct RawDb {
    ptr: *mut Sqlite3,
}

unsafe impl Send for RawDb {}

impl Drop for RawDb {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                sqlite3_close_v2(self.ptr);
            }
        }
    }
}

impl RawDb {
    fn open(path: &Path) -> Result<Self> {
        let cpath = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| DceError::Sqlite("Path contains NUL byte".into()))?;
        let mut ptr_db: *mut Sqlite3 = ptr::null_mut();
        let rc = unsafe {
            sqlite3_open_v2(
                cpath.as_ptr(),
                &mut ptr_db,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
                ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            let msg = if ptr_db.is_null() {
                format!("sqlite3_open_v2 failed ({rc})")
            } else {
                let s = unsafe { CStr::from_ptr(sqlite3_errmsg(ptr_db)) }
                    .to_string_lossy()
                    .into_owned();
                unsafe {
                    sqlite3_close_v2(ptr_db);
                }
                s
            };
            return Err(DceError::Sqlite(msg));
        }
        Ok(Self { ptr: ptr_db })
    }

    fn last_err(&self) -> DceError {
        let msg = unsafe { CStr::from_ptr(sqlite3_errmsg(self.ptr)) }
            .to_string_lossy()
            .into_owned();
        DceError::Sqlite(msg)
    }

    fn exec_batch(&self, sql: &str) -> Result<()> {
        let csql = CString::new(sql).map_err(|_| DceError::Sqlite("SQL contains NUL".into()))?;
        let mut errmsg: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            sqlite3_exec(
                self.ptr,
                csql.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                &mut errmsg,
            )
        };
        if rc != SQLITE_OK {
            let msg = if !errmsg.is_null() {
                let s = unsafe { CStr::from_ptr(errmsg) }
                    .to_string_lossy()
                    .into_owned();
                unsafe {
                    sqlite3_free(errmsg.cast());
                }
                s
            } else {
                format!("sqlite3_exec failed ({rc})")
            };
            return Err(DceError::Sqlite(msg));
        }
        Ok(())
    }

    fn prepare(&self, sql: &str) -> Result<RawStmt> {
        let mut stmt: *mut Sqlite3Stmt = ptr::null_mut();
        let rc = unsafe {
            sqlite3_prepare_v2(
                self.ptr,
                sql.as_ptr().cast(),
                sql.len() as c_int,
                &mut stmt,
                ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK || stmt.is_null() {
            return Err(self.last_err());
        }
        Ok(RawStmt { ptr: stmt })
    }
}

struct RawStmt {
    ptr: *mut Sqlite3Stmt,
}

impl Drop for RawStmt {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                sqlite3_finalize(self.ptr);
            }
        }
    }
}

impl RawStmt {
    #[inline]
    fn reset(&mut self) {
        unsafe {
            sqlite3_reset(self.ptr);
            sqlite3_clear_bindings(self.ptr);
        }
    }

    #[inline]
    fn reset_only(&mut self) {
        unsafe {
            sqlite3_reset(self.ptr);
        }
    }

    #[inline]
    fn bind_str(&mut self, idx: c_int, s: &str) -> Result<()> {
        let rc = unsafe {
            sqlite3_bind_text(
                self.ptr,
                idx,
                s.as_ptr().cast(),
                s.len() as c_int,
                SQLITE_TRANSIENT,
            )
        };
        if rc != SQLITE_OK {
            return Err(DceError::Sqlite(format!("bind_text failed ({rc})")));
        }
        Ok(())
    }

    #[inline]
    fn bind_bytes_static(&mut self, idx: c_int, b: &[u8]) -> Result<()> {
        let rc = unsafe {
            sqlite3_bind_text(
                self.ptr,
                idx,
                b.as_ptr().cast(),
                b.len() as c_int,
                SQLITE_STATIC,
            )
        };
        if rc != SQLITE_OK {
            return Err(DceError::Sqlite(format!("bind_text static failed ({rc})")));
        }
        Ok(())
    }

    #[inline]
    fn bind_opt_str(&mut self, idx: c_int, val: Option<&str>) -> Result<()> {
        match val {
            Some(s) => self.bind_str(idx, s),
            None => {
                let rc = unsafe { sqlite3_bind_null(self.ptr, idx) };
                if rc != SQLITE_OK {
                    return Err(DceError::Sqlite(format!("bind_null failed ({rc})")));
                }
                Ok(())
            }
        }
    }

    #[inline]
    fn bind_i64(&mut self, idx: c_int, val: i64) -> Result<()> {
        let rc = unsafe { sqlite3_bind_int64(self.ptr, idx, val) };
        if rc != SQLITE_OK {
            return Err(DceError::Sqlite(format!("bind_int64 failed ({rc})")));
        }
        Ok(())
    }

    #[inline]
    fn step(&mut self) -> c_int {
        unsafe { sqlite3_step(self.ptr) }
    }

    fn col_string(&self, col: c_int) -> String {
        let ptr = unsafe { sqlite3_column_text(self.ptr, col) };
        if ptr.is_null() {
            return String::new();
        }
        let len = unsafe { sqlite3_column_bytes(self.ptr, col) } as usize;
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        String::from_utf8_lossy(slice).into_owned()
    }

    fn col_opt_string(&self, col: c_int) -> Option<String> {
        if unsafe { sqlite3_column_type(self.ptr, col) } == SQLITE_NULL {
            return None;
        }
        Some(self.col_string(col))
    }

    fn col_i64(&self, col: c_int) -> i64 {
        unsafe { sqlite3_column_int64(self.ptr, col) }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedDirectoryEntry {
    pub account_alias: String,
    pub guild_id: String,
    pub guild_name: String,
    pub channel_id: String,
    pub channel_name: String,
    pub is_thread: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub account_alias: String,
    pub guild_id: String,
    pub guild_name: String,
    pub channel_id: String,
    pub channel_name: String,
    pub message_id: String,
    pub author_name: String,
    pub timestamp: String,
    pub content: String,
    pub jump_url: String,
}

pub struct LocalCache {
    db: RawDb,
}

impl LocalCache {
    pub fn default_path() -> PathBuf {
        xdg_data_dir().join("dce").join("cache.db")
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let db = RawDb::open(path)?;
        db.exec_batch(
            "PRAGMA page_size = 8192;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -8000;",
        )?;

        let mut uv_stmt = db.prepare("PRAGMA user_version;")?;
        let user_version = if uv_stmt.step() == SQLITE_ROW {
            uv_stmt.col_i64(0)
        } else {
            0
        };
        drop(uv_stmt);

        if user_version < 2 {
            let mut tbl_stmt = db.prepare(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages'",
            )?;
            let has_old_messages = tbl_stmt.step() == SQLITE_ROW;
            drop(tbl_stmt);

            if has_old_messages {
                db.exec_batch(
                    "BEGIN IMMEDIATE;
                     ALTER TABLE messages RENAME TO messages_v1;
                     DROP TABLE IF EXISTS messages_fts;
                     CREATE TABLE messages (
                         message_id INTEGER PRIMARY KEY,
                         account_alias TEXT NOT NULL,
                         guild_id TEXT NOT NULL,
                         channel_id TEXT NOT NULL,
                         author_id TEXT NOT NULL,
                         author_name TEXT NOT NULL,
                         timestamp TEXT NOT NULL,
                         content TEXT NOT NULL,
                         is_bot_copy INTEGER NOT NULL DEFAULT 0
                     );
                     CREATE VIRTUAL TABLE messages_fts USING fts5(
                         content,
                         author_name,
                         content='messages',
                         content_rowid='message_id',
                         tokenize = 'unicode61'
                     );
                     INSERT OR IGNORE INTO messages
                         (message_id, account_alias, guild_id, channel_id, author_id, author_name, timestamp, content, is_bot_copy)
                     SELECT CAST(message_id AS INTEGER), account_alias, guild_id, channel_id, author_id, author_name, timestamp, content,
                            CASE WHEN account_alias = '__bot__' THEN 1 ELSE 0 END
                     FROM messages_v1;
                     INSERT INTO messages_fts (rowid, content, author_name)
                     SELECT message_id, content, author_name FROM messages;
                     DROP TABLE messages_v1;
                     PRAGMA user_version = 3;
                     COMMIT;",
                )?;
            }
        } else if user_version == 2 {
            let mut col_stmt = db.prepare("PRAGMA table_info(messages);")?;
            let mut has_bot_col = false;
            while col_stmt.step() == SQLITE_ROW {
                if col_stmt.col_string(1) == "is_bot_copy" {
                    has_bot_col = true;
                }
            }
            drop(col_stmt);
            if !has_bot_col {
                db.exec_batch(
                    "ALTER TABLE messages ADD COLUMN is_bot_copy INTEGER NOT NULL DEFAULT 0;
                     UPDATE messages SET is_bot_copy = 1 WHERE account_alias = '__bot__';",
                )?;
            }
        }

        db.exec_batch(
            "CREATE TABLE IF NOT EXISTS guilds (
                 account_alias TEXT NOT NULL,
                 guild_id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 PRIMARY KEY (account_alias, guild_id)
             );
             CREATE TABLE IF NOT EXISTS channels (
                 account_alias TEXT NOT NULL,
                 channel_id TEXT NOT NULL,
                 guild_id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 parent_name TEXT,
                 is_thread INTEGER NOT NULL DEFAULT 0,
                 last_synced_id TEXT,
                 PRIMARY KEY (account_alias, channel_id)
             );
             CREATE TABLE IF NOT EXISTS messages (
                 message_id INTEGER PRIMARY KEY,
                 account_alias TEXT NOT NULL,
                 guild_id TEXT NOT NULL,
                 channel_id TEXT NOT NULL,
                 author_id TEXT NOT NULL,
                 author_name TEXT NOT NULL,
                 timestamp TEXT NOT NULL,
                 content TEXT NOT NULL,
                 is_bot_copy INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_messages_channel_id ON messages (channel_id, message_id);
             CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                 content,
                 author_name,
                 content='messages',
                 content_rowid='message_id',
                 tokenize = 'unicode61'
             );
             PRAGMA user_version = 3;",
        )?;
        Ok(Self { db })
    }

    pub fn upsert_guild(&self, account_alias: &str, guild: &Guild) -> Result<()> {
        let mut stmt = self.db.prepare(
            "INSERT INTO guilds (account_alias, guild_id, name) VALUES (?1, ?2, ?3)
             ON CONFLICT(account_alias, guild_id) DO UPDATE SET name = excluded.name",
        )?;
        let gid = guild.id.to_string();
        stmt.bind_str(1, account_alias)?;
        stmt.bind_str(2, &gid)?;
        stmt.bind_str(3, &guild.name)?;
        let rc = stmt.step();
        if rc != SQLITE_DONE {
            return Err(self.db.last_err());
        }
        Ok(())
    }

    pub fn upsert_channel(&self, account_alias: &str, channel: &Channel) -> Result<()> {
        let mut stmt = self.db.prepare(
            "INSERT INTO channels (account_alias, channel_id, guild_id, name, parent_name, is_thread)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(account_alias, channel_id) DO UPDATE SET
               guild_id = excluded.guild_id,
               name = excluded.name,
               parent_name = excluded.parent_name,
               is_thread = excluded.is_thread",
        )?;
        let cid = channel.id.to_string();
        let gid = channel.guild_id.to_string();
        let parent_name = channel.parent.as_ref().map(|p| p.name.as_str());
        stmt.bind_str(1, account_alias)?;
        stmt.bind_str(2, &cid)?;
        stmt.bind_str(3, &gid)?;
        stmt.bind_str(4, &channel.name)?;
        stmt.bind_opt_str(5, parent_name)?;
        stmt.bind_i64(6, if channel.is_thread() { 1 } else { 0 })?;
        let rc = stmt.step();
        if rc != SQLITE_DONE {
            return Err(self.db.last_err());
        }
        Ok(())
    }

    pub fn get_last_synced_id(
        &self,
        account_alias: &str,
        channel_id: Snowflake,
    ) -> Result<Option<Snowflake>> {
        let mut stmt = self.db.prepare(
            "SELECT last_synced_id FROM channels WHERE account_alias = ?1 AND channel_id = ?2",
        )?;
        let cid = channel_id.to_string();
        stmt.bind_str(1, account_alias)?;
        stmt.bind_str(2, &cid)?;
        if stmt.step() == SQLITE_ROW {
            let raw = stmt.col_opt_string(0);
            Ok(raw.and_then(|s| s.parse::<Snowflake>().ok()))
        } else {
            Ok(None)
        }
    }

    pub fn set_last_synced_id(
        &self,
        account_alias: &str,
        channel_id: Snowflake,
        last_id: Snowflake,
    ) -> Result<()> {
        let mut stmt = self.db.prepare(
            "UPDATE channels SET last_synced_id = ?3 WHERE account_alias = ?1 AND channel_id = ?2",
        )?;
        let cid = channel_id.to_string();
        let lid = last_id.to_string();
        stmt.bind_str(1, account_alias)?;
        stmt.bind_str(2, &cid)?;
        stmt.bind_str(3, &lid)?;
        let rc = stmt.step();
        if rc != SQLITE_DONE {
            return Err(self.db.last_err());
        }
        Ok(())
    }

    pub fn insert_messages_batch(
        &mut self,
        account_alias: &str,
        guild_id: Snowflake,
        channel_id: Snowflake,
        messages: &[Message],
    ) -> Result<usize> {
        let is_bot = account_alias == "__bot__";
        self.insert_messages_batch_with_flag(account_alias, guild_id, channel_id, messages, is_bot)
    }

    pub fn insert_messages_batch_with_flag(
        &mut self,
        account_alias: &str,
        guild_id: Snowflake,
        channel_id: Snowflake,
        messages: &[Message],
        is_bot_copy: bool,
    ) -> Result<usize> {
        if messages.is_empty() {
            return Ok(0);
        }
        self.db.exec_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<usize> {
            let mut stmt_msg = self.db.prepare(
                "INSERT OR IGNORE INTO messages
                 (message_id, account_alias, guild_id, channel_id, author_id, author_name, timestamp, content, is_bot_copy)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            let mut stmt_fts = self.db.prepare(
                "INSERT INTO messages_fts (rowid, content, author_name) VALUES (?1, ?2, ?3)",
            )?;
            let mut stmt_mark_bot = self.db.prepare(
                "UPDATE messages SET is_bot_copy = 1 WHERE message_id = ?1 AND is_bot_copy = 0",
            )?;
            let mut stmt_promote_alias = self.db.prepare(
                "UPDATE messages SET account_alias = ?2 WHERE message_id = ?1 AND account_alias = '__bot__'",
            )?;

            let mut gid_buf = Vec::with_capacity(20);
            write_u64_into(guild_id.0, &mut gid_buf);
            let mut cid_buf = Vec::with_capacity(20);
            write_u64_into(channel_id.0, &mut cid_buf);

            stmt_msg.bind_bytes_static(2, account_alias.as_bytes())?;
            stmt_msg.bind_bytes_static(3, &gid_buf)?;
            stmt_msg.bind_bytes_static(4, &cid_buf)?;
            stmt_msg.bind_i64(9, if is_bot_copy { 1 } else { 0 })?;

            let mut aid_buf = Vec::with_capacity(24);
            let mut aname_buf = Vec::with_capacity(64);
            let mut ts_buf = Vec::with_capacity(32);
            let mut inserted = 0usize;

            for m in messages {
                let rowid = m.id.0 as i64;
                aid_buf.clear();
                write_u64_into(m.author.id.0, &mut aid_buf);
                aname_buf.clear();
                m.author.write_full_name_into(&mut aname_buf);
                ts_buf.clear();
                m.timestamp.write_rfc3339_into(true, &mut ts_buf);

                stmt_msg.reset_only();
                stmt_msg.bind_i64(1, rowid)?;
                stmt_msg.bind_bytes_static(5, &aid_buf)?;
                stmt_msg.bind_bytes_static(6, &aname_buf)?;
                stmt_msg.bind_bytes_static(7, &ts_buf)?;
                stmt_msg.bind_bytes_static(8, m.content.as_bytes())?;

                let rc = stmt_msg.step();
                if rc != SQLITE_DONE {
                    return Err(self.db.last_err());
                }
                if unsafe { sqlite3_changes(self.db.ptr) } > 0 {
                    stmt_fts.reset_only();
                    stmt_fts.bind_i64(1, rowid)?;
                    stmt_fts.bind_bytes_static(2, m.content.as_bytes())?;
                    stmt_fts.bind_bytes_static(3, &aname_buf)?;
                    let frc = stmt_fts.step();
                    if frc != SQLITE_DONE {
                        return Err(self.db.last_err());
                    }
                    inserted += 1;
                } else if is_bot_copy {
                    stmt_mark_bot.reset_only();
                    stmt_mark_bot.bind_i64(1, rowid)?;
                    let _ = stmt_mark_bot.step();
                } else {
                    stmt_promote_alias.reset_only();
                    stmt_promote_alias.bind_i64(1, rowid)?;
                    stmt_promote_alias.bind_bytes_static(2, account_alias.as_bytes())?;
                    let _ = stmt_promote_alias.step();
                }
            }
            Ok(inserted)
        })();

        match res {
            Ok(n) => {
                self.db.exec_batch("COMMIT;")?;
                Ok(n)
            }
            Err(e) => {
                let _ = self.db.exec_batch("ROLLBACK;");
                Err(e)
            }
        }
    }

    pub fn list_directory(&self, limit: usize) -> Result<Vec<CachedDirectoryEntry>> {
        let mut stmt = self.db.prepare(
            "SELECT c.account_alias, c.guild_id, COALESCE(g.name, 'Direct Messages'),
                    c.channel_id, c.name, c.is_thread
             FROM channels c
             LEFT JOIN guilds g ON g.account_alias = c.account_alias AND g.guild_id = c.guild_id
             LIMIT ?1",
        )?;
        stmt.bind_i64(1, limit as i64)?;
        let mut out = Vec::new();
        while stmt.step() == SQLITE_ROW {
            out.push(CachedDirectoryEntry {
                account_alias: stmt.col_string(0),
                guild_id: stmt.col_string(1),
                guild_name: stmt.col_string(2),
                channel_id: stmt.col_string(3),
                channel_name: stmt.col_string(4),
                is_thread: stmt.col_i64(5) != 0,
            });
        }
        stmt.reset();
        Ok(out)
    }

    pub fn search_fts(
        &self,
        query: &str,
        guild_filter: Option<&str>,
        channel_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.search_fts_filtered(
            query,
            None,
            false,
            guild_filter,
            channel_filter,
            None,
            None,
            None,
            limit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_fts_filtered(
        &self,
        query: &str,
        account_filter: Option<&str>,
        bot_only: bool,
        guild_filter: Option<&str>,
        channel_filter: Option<&str>,
        author_filter: Option<&str>,
        after_id: Option<Snowflake>,
        before_id: Option<Snowflake>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let sanitized = sanitize_fts_query(query);
        if sanitized.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.db.prepare(
            "SELECT m.account_alias, m.guild_id,
                    COALESCE((SELECT g.name FROM guilds g WHERE g.guild_id = m.guild_id LIMIT 1), 'Direct Messages'),
                    m.channel_id,
                    COALESCE((SELECT c.name FROM channels c WHERE c.channel_id = m.channel_id LIMIT 1), m.channel_id),
                    m.message_id, m.author_name, m.timestamp, m.content
             FROM messages_fts f
             JOIN messages m ON m.message_id = f.rowid
             WHERE messages_fts MATCH ?1
               AND (?2 = 0 OR m.is_bot_copy = 1)
               AND (?3 IS NULL OR m.account_alias = ?3)
               AND (?4 IS NULL OR m.guild_id = ?4 OR LOWER(COALESCE((SELECT g.name FROM guilds g WHERE g.guild_id = m.guild_id LIMIT 1), '')) LIKE '%' || LOWER(?4) || '%')
               AND (?5 IS NULL OR m.channel_id = ?5 OR LOWER(COALESCE((SELECT c.name FROM channels c WHERE c.channel_id = m.channel_id LIMIT 1), '')) LIKE '%' || LOWER(?5) || '%')
               AND (?6 IS NULL OR m.author_id = ?6 OR LOWER(m.author_name) LIKE '%' || LOWER(?6) || '%')
               AND (?7 IS NULL OR m.message_id > ?7)
               AND (?8 IS NULL OR m.message_id < ?8)
             ORDER BY bm25(messages_fts)
             LIMIT ?9",
        )?;
        stmt.bind_str(1, &sanitized)?;
        stmt.bind_i64(2, if bot_only { 1 } else { 0 })?;
        stmt.bind_opt_str(3, account_filter)?;
        stmt.bind_opt_str(4, guild_filter)?;
        stmt.bind_opt_str(5, channel_filter)?;
        stmt.bind_opt_str(6, author_filter)?;
        match after_id {
            Some(s) => stmt.bind_i64(7, s.0 as i64)?,
            None => stmt.bind_opt_str(7, None)?,
        }
        match before_id {
            Some(s) => stmt.bind_i64(8, s.0 as i64)?,
            None => stmt.bind_opt_str(8, None)?,
        }
        stmt.bind_i64(9, limit as i64)?;

        let mut out = Vec::new();
        while stmt.step() == SQLITE_ROW {
            let gid = stmt.col_string(1);
            let cid = stmt.col_string(3);
            let mid = (stmt.col_i64(5) as u64).to_string();
            let jump_gid = if gid == "0" { "@me" } else { gid.as_str() };
            let jump_url = format!("https://discord.com/channels/{jump_gid}/{cid}/{mid}");
            out.push(SearchHit {
                account_alias: stmt.col_string(0),
                guild_id: gid,
                guild_name: stmt.col_string(2),
                channel_id: cid,
                channel_name: stmt.col_string(4),
                message_id: mid,
                author_name: stmt.col_string(6),
                timestamp: stmt.col_string(7),
                content: stmt.col_string(8),
                jump_url,
            });
        }
        Ok(out)
    }

    pub fn read_context_local(
        &self,
        channel_id: Snowflake,
        message_id: Snowflake,
        before_count: usize,
        after_count: usize,
    ) -> Result<Vec<SearchHit>> {
        let cid_str = channel_id.to_string();
        let target = message_id.0 as i64;
        let mut before_rows = Vec::new();
        {
            let mut stmt = self.db.prepare(
                "SELECT m.account_alias, m.guild_id,
                        COALESCE((SELECT g.name FROM guilds g WHERE g.guild_id = m.guild_id LIMIT 1), 'Direct Messages'),
                        m.channel_id,
                        COALESCE((SELECT c.name FROM channels c WHERE c.channel_id = m.channel_id LIMIT 1), m.channel_id),
                        m.message_id, m.author_name, m.timestamp, m.content
                 FROM messages m
                 WHERE m.channel_id = ?1 AND m.message_id <= ?2
                 ORDER BY m.message_id DESC
                 LIMIT ?3",
            )?;
            stmt.bind_str(1, &cid_str)?;
            stmt.bind_i64(2, target)?;
            stmt.bind_i64(3, (before_count + 1) as i64)?;
            while stmt.step() == SQLITE_ROW {
                let gid = stmt.col_string(1);
                let cid = stmt.col_string(3);
                let mid = (stmt.col_i64(5) as u64).to_string();
                let jump_gid = if gid == "0" { "@me" } else { gid.as_str() };
                let jump_url = format!("https://discord.com/channels/{jump_gid}/{cid}/{mid}");
                before_rows.push(SearchHit {
                    account_alias: stmt.col_string(0),
                    guild_id: gid,
                    guild_name: stmt.col_string(2),
                    channel_id: cid,
                    channel_name: stmt.col_string(4),
                    message_id: mid,
                    author_name: stmt.col_string(6),
                    timestamp: stmt.col_string(7),
                    content: stmt.col_string(8),
                    jump_url,
                });
            }
        }
        before_rows.reverse();

        {
            let mut stmt = self.db.prepare(
                "SELECT m.account_alias, m.guild_id,
                        COALESCE((SELECT g.name FROM guilds g WHERE g.guild_id = m.guild_id LIMIT 1), 'Direct Messages'),
                        m.channel_id,
                        COALESCE((SELECT c.name FROM channels c WHERE c.channel_id = m.channel_id LIMIT 1), m.channel_id),
                        m.message_id, m.author_name, m.timestamp, m.content
                 FROM messages m
                 WHERE m.channel_id = ?1 AND m.message_id > ?2
                 ORDER BY m.message_id ASC
                 LIMIT ?3",
            )?;
            stmt.bind_str(1, &cid_str)?;
            stmt.bind_i64(2, target)?;
            stmt.bind_i64(3, after_count as i64)?;
            while stmt.step() == SQLITE_ROW {
                let gid = stmt.col_string(1);
                let cid = stmt.col_string(3);
                let mid = (stmt.col_i64(5) as u64).to_string();
                let jump_gid = if gid == "0" { "@me" } else { gid.as_str() };
                let jump_url = format!("https://discord.com/channels/{jump_gid}/{cid}/{mid}");
                before_rows.push(SearchHit {
                    account_alias: stmt.col_string(0),
                    guild_id: gid,
                    guild_name: stmt.col_string(2),
                    channel_id: cid,
                    channel_name: stmt.col_string(4),
                    message_id: mid,
                    author_name: stmt.col_string(6),
                    timestamp: stmt.col_string(7),
                    content: stmt.col_string(8),
                    jump_url,
                });
            }
        }
        Ok(before_rows)
    }

    pub fn stats(&self) -> Result<(u64, u64, u64)> {
        let mut s1 = self.db.prepare("SELECT COUNT(*), COALESCE(SUM(is_bot_copy), 0) FROM messages")?;
        let (total, bot_msgs) = if s1.step() == SQLITE_ROW {
            (s1.col_i64(0) as u64, s1.col_i64(1) as u64)
        } else {
            (0, 0)
        };
        drop(s1);
        let mut s2 = self.db.prepare("SELECT COUNT(DISTINCT channel_id) FROM channels")?;
        let chans = if s2.step() == SQLITE_ROW {
            s2.col_i64(0) as u64
        } else {
            0
        };
        Ok((total, bot_msgs, chans))
    }
}

pub fn sanitize_fts_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for tok in raw.split_whitespace() {
        let mut clean = String::new();
        for c in tok.chars() {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                clean.push(c);
            }
        }
        if !clean.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push('"');
            out.push_str(&clean);
            out.push('"');
        }
    }
    out
}
