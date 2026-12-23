use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct DeviceSummary {
    pub id: i64,
    pub lid: String,
    pub pn: String,
    pub push_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContactRecord {
    pub jid: String,
    pub name: String,
    pub phone: String,
    pub lid: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatRecord {
    pub jid: String,
    pub title: String,
    pub kind: String,
    pub last_message: String,
    pub last_ts: i64,
    pub participant_count: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageRecord {
    pub chat_jid: String,
    pub message_id: String,
    pub sender_jid: String,
    pub sender_name: String,
    pub from_me: bool,
    pub ts: i64,
    pub body: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheStats {
    pub contacts: i64,
    pub chats: i64,
    pub messages: i64,
    pub lid_mappings: i64,
}

/// Resolve default state paths (`~/.local/state/zapfast-cli/` or ZapFast desktop profile).
pub fn resolve_paths(
    db_opt: Option<&Path>,
    cache_opt: Option<&Path>,
    use_zapfast_account: Option<&str>,
) -> Result<(PathBuf, PathBuf, bool)> {
    let base_state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .context("neither XDG_STATE_HOME nor HOME is set")?;

    let (db_path, reusing_zapfast) = if let Some(p) = db_opt {
        (p.to_path_buf(), false)
    } else if let Some(acc) = use_zapfast_account {
        if acc.is_empty()
            || acc.contains('/')
            || acc.contains('\\')
            || acc.contains("..")
            || !acc.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid ZapFast account id: {acc:?}");
        }
        (
            base_state.join("zapfast").join("accounts").join(acc).join("session.db"),
            true,
        )
    } else {
        (base_state.join("zapfast-cli").join("session.db"), false)
    };

    let cache_path = if let Some(c) = cache_opt {
        c.to_path_buf()
    } else if reusing_zapfast {
        base_state
            .join("zapfast-cli")
            .join(format!(
                "zapfast-acct-{}-cache.db",
                use_zapfast_account.unwrap_or("1")
            ))
    } else {
        db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("cli_cache.db")
    };

    Ok((db_path, cache_path, reusing_zapfast))
}

/// Persistent SQLite index of synced contacts, groups, chats, and message summaries.
pub struct CliCache {
    conn: Connection,
}

impl CliCache {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create cache dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open cache db {}", path.display()))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS contacts (
                jid TEXT PRIMARY KEY,
                name TEXT NOT NULL DEFAULT '',
                phone TEXT NOT NULL DEFAULT '',
                lid TEXT NOT NULL DEFAULT '',
                updated_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS chats (
                jid TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL DEFAULT 'dm',
                last_message TEXT NOT NULL DEFAULT '',
                last_ts INTEGER NOT NULL DEFAULT 0,
                participant_count INTEGER
            );
            CREATE TABLE IF NOT EXISTS messages (
                chat_jid TEXT NOT NULL,
                message_id TEXT NOT NULL,
                sender_jid TEXT NOT NULL DEFAULT '',
                sender_name TEXT NOT NULL DEFAULT '',
                from_me INTEGER NOT NULL DEFAULT 0,
                ts INTEGER NOT NULL DEFAULT 0,
                body TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (chat_jid, message_id)
            );
            CREATE INDEX IF NOT EXISTS idx_messages_chat_ts ON messages(chat_jid, ts DESC);
            ",
        )?;
        Ok(Self { conn })
    }

    pub fn upsert_contact(
        &self,
        jid: &str,
        name: &str,
        phone: &str,
        lid: &str,
        ts: i64,
    ) -> Result<()> {
        self.conn.execute(
            "
            INSERT INTO contacts (jid, name, phone, lid, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(jid) DO UPDATE SET
                name = CASE WHEN excluded.name != '' THEN excluded.name ELSE contacts.name END,
                phone = CASE WHEN excluded.phone != '' THEN excluded.phone ELSE contacts.phone END,
                lid = CASE WHEN excluded.lid != '' THEN excluded.lid ELSE contacts.lid END,
                updated_at = MAX(contacts.updated_at, excluded.updated_at)
            ",
            params![jid, name, phone, lid, ts],
        )?;
        Ok(())
    }

    pub fn upsert_chat(
        &self,
        jid: &str,
        title: &str,
        kind: &str,
        last_message: &str,
        last_ts: i64,
        participant_count: Option<u32>,
    ) -> Result<()> {
        self.conn.execute(
            "
            INSERT INTO chats (jid, title, kind, last_message, last_ts, participant_count)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(jid) DO UPDATE SET
                title = CASE WHEN excluded.title != '' THEN excluded.title ELSE chats.title END,
                kind = CASE WHEN excluded.kind != '' THEN excluded.kind ELSE chats.kind END,
                last_message = CASE
                    WHEN excluded.last_ts >= chats.last_ts AND excluded.last_message != '' THEN excluded.last_message
                    WHEN chats.last_message = '' THEN excluded.last_message
                    ELSE chats.last_message
                END,
                last_ts = MAX(chats.last_ts, excluded.last_ts),
                participant_count = COALESCE(excluded.participant_count, chats.participant_count)
            ",
            params![
                jid,
                title,
                kind,
                last_message,
                last_ts,
                participant_count.map(|v| v as i64)
            ],
        )?;
        Ok(())
    }

    pub fn insert_message(&self, msg: &MessageRecord) -> Result<()> {
        self.conn.execute(
            "
            INSERT INTO messages (chat_jid, message_id, sender_jid, sender_name, from_me, ts, body)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(chat_jid, message_id) DO UPDATE SET
                sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE messages.sender_name END,
                body = CASE WHEN excluded.body != '' THEN excluded.body ELSE messages.body END
            ",
            params![
                msg.chat_jid,
                msg.message_id,
                msg.sender_jid,
                msg.sender_name,
                if msg.from_me { 1i64 } else { 0i64 },
                msg.ts,
                msg.body
            ],
        )?;
        Ok(())
    }

    pub fn list_contacts(&self, query: Option<&str>) -> Result<Vec<ContactRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT jid, name, phone, lid, updated_at FROM contacts ORDER BY LOWER(CASE WHEN name != '' THEN name ELSE jid END)",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ContactRecord {
                    jid: r.get(0)?,
                    name: r.get(1)?,
                    phone: r.get(2)?,
                    lid: r.get(3)?,
                    updated_at: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(filter_contacts(rows, query))
    }

    pub fn list_groups(&self, query: Option<&str>) -> Result<Vec<ChatRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT jid, title, kind, last_message, last_ts, participant_count
             FROM chats WHERE kind = 'group'
             ORDER BY LOWER(CASE WHEN title != '' THEN title ELSE jid END)",
        )?;
        let rows = stmt
            .query_map([], map_chat_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(filter_chats(rows, query))
    }

    pub fn list_chats(&self, query: Option<&str>, limit: usize) -> Result<Vec<ChatRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT jid, title, kind, last_message, last_ts, participant_count
             FROM chats
             ORDER BY last_ts DESC, LOWER(title)",
        )?;
        let rows = stmt
            .query_map([], map_chat_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(filter_chats(rows, query).into_iter().take(limit).collect())
    }

    pub fn list_messages(&self, chat_jid: &str, limit: usize) -> Result<Vec<MessageRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT chat_jid, message_id, sender_jid, sender_name, from_me, ts, body
             FROM messages WHERE chat_jid = ?1
             ORDER BY ts DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![chat_jid, limit as i64], |r| {
                Ok(MessageRecord {
                    chat_jid: r.get(0)?,
                    message_id: r.get(1)?,
                    sender_jid: r.get(2)?,
                    sender_name: r.get(3)?,
                    from_me: r.get::<_, i64>(4)? != 0,
                    ts: r.get(5)?,
                    body: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.reverse();
        Ok(rows)
    }

    pub fn stats(&self, session_db: &Path) -> Result<CacheStats> {
        let contacts: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM contacts", [], |r| r.get(0))?;
        let chats: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))?;
        let messages: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        let lid_mappings = count_lid_mappings(session_db).unwrap_or(0);
        Ok(CacheStats {
            contacts,
            chats,
            messages,
            lid_mappings,
        })
    }
}

fn map_chat_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChatRecord> {
    Ok(ChatRecord {
        jid: r.get(0)?,
        title: r.get(1)?,
        kind: r.get(2)?,
        last_message: r.get(3)?,
        last_ts: r.get(4)?,
        participant_count: r.get::<_, Option<i64>>(5)?.map(|v| v as u32),
    })
}

fn filter_contacts(rows: Vec<ContactRecord>, query: Option<&str>) -> Vec<ContactRecord> {
    let Some(q) = query.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) else {
        return rows;
    };
    rows.into_iter()
        .filter(|r| {
            r.name.to_lowercase().contains(&q)
                || r.phone.to_lowercase().contains(&q)
                || r.jid.to_lowercase().contains(&q)
                || r.lid.to_lowercase().contains(&q)
        })
        .collect()
}

fn filter_chats(rows: Vec<ChatRecord>, query: Option<&str>) -> Vec<ChatRecord> {
    let Some(q) = query.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) else {
        return rows;
    };
    rows.into_iter()
        .filter(|r| r.title.to_lowercase().contains(&q) || r.jid.to_lowercase().contains(&q))
        .collect()
}

/// Read the linked account summary directly from a `whatsapp-rust` `session.db` (read-only).
pub fn read_device_summary(session_db: &Path) -> Result<Option<DeviceSummary>> {
    if !session_db.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        session_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let row = conn
        .query_row(
            "SELECT id, lid, pn, push_name FROM device ORDER BY id ASC LIMIT 1",
            [],
            |r| {
                Ok(DeviceSummary {
                    id: r.get(0)?,
                    lid: r.get(1)?,
                    pn: r.get(2)?,
                    push_name: r.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Read `lid_pn_mapping` entries stored by `whatsapp-rust` inside `session.db`.
pub fn read_session_lid_mappings(session_db: &Path) -> Result<Vec<(String, String, i64)>> {
    if !session_db.is_file() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(
        session_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mut stmt = conn.prepare(
        "SELECT lid, phone_number, updated_at FROM lid_pn_mapping ORDER BY updated_at DESC",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn count_lid_mappings(session_db: &Path) -> Result<i64> {
    if !session_db.is_file() {
        return Ok(0);
    }
    let conn = Connection::open_with_flags(
        session_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM lid_pn_mapping", [], |r| r.get(0))?;
    Ok(n)
}
