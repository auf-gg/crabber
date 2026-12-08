//! Local SQLite storage: one database per account plus a small app-level settings file.
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

fn portable_data(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    dir.join("portable").is_file().then(|| dir.join("data"))
}

pub fn portable_dir() -> Option<PathBuf> {
    portable_data(&std::env::current_exe().ok()?)
}

#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let res = if encrypt {
            CryptProtectData(&input, windows::core::PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        res.ok()?;
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(bytes)
    }
}

#[cfg(windows)]
fn protect(password: &str) -> Option<String> {
    use base64::Engine;
    dpapi(password.as_bytes(), true).map(|b| format!("dpapi:{}", base64::engine::general_purpose::STANDARD.encode(b)))
}

#[cfg(windows)]
fn unprotect(stored: &str) -> Option<String> {
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.decode(stored.strip_prefix("dpapi:")?).ok()?;
    String::from_utf8(dpapi(&b, false)?).ok()
}

#[cfg(not(windows))]
fn protect(password: &str) -> Option<String> {
    Some(password.to_string())
}

#[cfg(not(windows))]
fn unprotect(_: &str) -> Option<String> {
    None
}

pub fn read_passwords(dir: &Path) -> std::collections::HashMap<String, String> {
    let raw: std::collections::HashMap<String, String> = std::fs::read(dir.join("passwords.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let legacy = raw.values().any(|v| !v.starts_with("dpapi:"));
    let map = raw.into_iter().filter_map(|(jid, v)| if v.starts_with("dpapi:") { unprotect(&v).map(|p| (jid, p)) } else { Some((jid, v)) }).collect();
    if legacy && cfg!(windows) {
        write_passwords(dir, &map);
    }
    map
}

pub fn write_passwords(dir: &Path, map: &std::collections::HashMap<String, String>) {
    let stored: std::collections::HashMap<&String, String> = map.iter().filter_map(|(jid, p)| protect(p).map(|s| (jid, s))).collect();
    let _ = std::fs::write(dir.join("passwords.json"), serde_json::to_vec(&stored).unwrap_or_default());
}

pub fn data_dir() -> PathBuf {
    // RUST_EJABBER_DATA lets several instances (e.g. two test accounts) run side by side.
    let dir = std::env::var_os("RUST_EJABBER_DATA")
        .map(PathBuf::from)
        .or_else(portable_dir)
        .unwrap_or_else(|| {
            let base = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
            let dir = base.join("Crabber");
            // Keep accounts, history and keys from before the rename.
            let old = base.join("rust-ejabber");
            if !dir.exists() && old.exists() && std::fs::rename(&old, &dir).is_err() {
                // Old version still running (files locked): keep using the old folder this time.
                return old;
            }
            dir
        });
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Per-account folder for the database, avatars and downloaded files.
pub fn account_dir(account: &str) -> PathBuf {
    let safe: String = account.chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '@' { c } else { '_' }).collect();
    let dir = data_dir().join(safe);
    let _ = std::fs::create_dir_all(dir.join("avatars"));
    dir
}

pub fn avatar_path(dir: &Path, jid: &str) -> PathBuf {
    dir.join("avatars").join(format!("{}.img", sanitize(jid)))
}

/// Where received attachments are saved: <Downloads>\CrabberDesktop.
pub fn downloads_dir() -> PathBuf {
    let dir = portable_dir().map(|d| d.join("Downloads")).unwrap_or_else(|| dirs::download_dir().unwrap_or_else(data_dir).join("CrabberDesktop"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Human, Windows-safe file name from an attachment URL ("%D1%84.txt" -> "ф.txt").
pub fn attachment_name(url: &str) -> String {
    let raw = url.split(['?', '#']).next().unwrap_or(url).rsplit('/').next().unwrap_or("");
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(b) = raw.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            decoded.push(b);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let name: String = String::from_utf8_lossy(&decoded)
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    let name = name.trim().trim_end_matches(['.', ' ']).to_string();
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4);
    match name {
        n if n.is_empty() => "file".into(),
        n if reserved => format!("_{n}"),
        n => n,
    }
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || ".-_@".contains(c) { c } else { '_' }).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Msg {
    pub msg_id: String,
    pub sender: String,
    pub outgoing: bool,
    pub body: String,
    pub url: Option<String>,
    /// unix millis
    pub ts: i64,
    /// 0 = sending/sent, 1 = delivered, 2 = read, -1 = failed
    pub status: i32,
    /// 0 = plain, 1 = OMEMO, 2 = OpenPGP
    pub enc: u8,
    /// Corrected after sending (XEP-0308).
    pub edited: bool,
    /// XEP-0461: local id of the message this one answers (or the raw id if we don't have it).
    pub reply_to: Option<String>,
    /// Deleted for everyone (XEP-0424/0425): shown as a placeholder.
    pub retracted: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ChatRow {
    pub peer: String,
    pub name: String,
    pub is_room: bool,
    pub nick: String,
    pub unread: u32,
    pub in_roster: bool,
    pub subscription: String,
    pub last: Option<Msg>,
    /// "auto" (OMEMO 2 or legacy OMEMO when the contact supports it), "omemo2", "omemo-legacy",
    /// "pgp" or "plain". "" (never chosen) and the former "omemo" mean "omemo-legacy".
    pub enc: String,
    /// Unsent text of the composer, back in it when the chat is opened again.
    pub draft: String,
}

pub struct Store {
    db: Connection,
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS messages(
                peer TEXT NOT NULL, msg_id TEXT NOT NULL, sender TEXT NOT NULL,
                outgoing INTEGER NOT NULL, body TEXT NOT NULL, url TEXT,
                ts INTEGER NOT NULL, status INTEGER NOT NULL DEFAULT 0,
                UNIQUE(peer, msg_id));
             CREATE INDEX IF NOT EXISTS messages_peer_ts ON messages(peer, ts);
             CREATE TABLE IF NOT EXISTS chats(
                peer TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '', is_room INTEGER NOT NULL DEFAULT 0,
                nick TEXT NOT NULL DEFAULT '', unread INTEGER NOT NULL DEFAULT 0,
                in_roster INTEGER NOT NULL DEFAULT 0, subscription TEXT NOT NULL DEFAULT '');
             CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS files(url TEXT PRIMARY KEY, path TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS reactions(peer TEXT NOT NULL, msg_id TEXT NOT NULL, sender TEXT NOT NULL, emoji TEXT NOT NULL,
                UNIQUE(peer, msg_id, sender, emoji));",
        )?;
        // Columns added after the first release; "duplicate column" errors mean already migrated.
        let _ = db.execute_batch("ALTER TABLE messages ADD COLUMN enc INTEGER NOT NULL DEFAULT 0");
        let _ = db.execute_batch("ALTER TABLE chats ADD COLUMN enc TEXT NOT NULL DEFAULT ''");
        let _ = db.execute_batch("ALTER TABLE messages ADD COLUMN edited INTEGER NOT NULL DEFAULT 0");
        // MUC-assigned stanza-id (XEP-0359): what groupchat reactions point at.
        let _ = db.execute_batch("ALTER TABLE messages ADD COLUMN sid TEXT");
        let _ = db.execute_batch("ALTER TABLE messages ADD COLUMN reply_to TEXT");
        let _ = db.execute_batch("ALTER TABLE messages ADD COLUMN retracted INTEGER NOT NULL DEFAULT 0");
        // XEP-0421 occupant-id of the author in a room: what corrections and retractions must match.
        let _ = db.execute_batch("ALTER TABLE messages ADD COLUMN occupant TEXT");
        // XEP-0428 quote a reply came with: all we show of an original we do not have.
        let _ = db.execute_batch("ALTER TABLE messages ADD COLUMN reply_quote TEXT");
        let _ = db.execute_batch("ALTER TABLE chats ADD COLUMN draft TEXT NOT NULL DEFAULT ''");
        // SQLite's LOWER/LIKE only fold ASCII; search needs Cyrillic too.
        db.create_scalar_function("ulower", 1, rusqlite::functions::FunctionFlags::SQLITE_UTF8 | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
            Ok(ctx.get::<String>(0)?.to_lowercase())
        })?;
        Ok(Self { db })
    }

    pub fn begin(&self) {
        let _ = self.db.execute_batch("BEGIN");
    }
    pub fn commit(&self) {
        let _ = self.db.execute_batch("COMMIT");
    }

    pub fn get(&self, k: &str) -> Option<String> {
        self.db.query_row("SELECT v FROM kv WHERE k=?1", [k], |r| r.get(0)).optional().ok().flatten()
    }
    pub fn set(&self, k: &str, v: &str) {
        let _ = self.db.execute("INSERT OR REPLACE INTO kv(k, v) VALUES(?1, ?2)", [k, v]);
    }
    pub fn del(&self, k: &str) {
        let _ = self.db.execute("DELETE FROM kv WHERE k=?1", [k]);
    }

    /// Local file for an attachment URL: a download target or the original of something we sent.
    pub fn file_for(&self, url: &str) -> Option<PathBuf> {
        self.db.query_row("SELECT path FROM files WHERE url=?1", [url], |r| r.get::<_, String>(0)).optional().ok().flatten().map(PathBuf::from)
    }

    pub fn set_file(&self, url: &str, path: &Path) {
        let _ = self.db.execute("INSERT OR REPLACE INTO files(url, path) VALUES(?1, ?2)", params![url, path.to_string_lossy()]);
    }

    /// Picks the download target for `url` in `dir`: "a.png", then "a (1).png", ... skipping names
    /// that exist on disk or are already promised to another download.
    pub fn reserve_file(&self, dir: &Path, url: &str) -> PathBuf {
        if let Some(p) = self.file_for(url) {
            return p;
        }
        let name = attachment_name(url);
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        let taken = |p: &Path| {
            p.exists() || self.db.query_row("SELECT 1 FROM files WHERE path=?1", [p.to_string_lossy()], |_| Ok(())).optional().ok().flatten().is_some()
        };
        let mut path = dir.join(&name);
        let mut n = 1;
        while taken(&path) {
            path = dir.join(format!("{stem} ({n}){ext}"));
            n += 1;
        }
        self.set_file(url, &path);
        path
    }

    /// Returns false when a message with this id was already stored (MAM/carbon/MUC echo duplicates),
    /// or when the chat was cleared after it.
    pub fn insert_msg(&self, peer: &str, m: &Msg) -> bool {
        if self.cleared(peer).is_some_and(|ts| m.ts <= ts) {
            return false;
        }
        self.db
            .execute(
                "INSERT OR IGNORE INTO messages(peer, msg_id, sender, outgoing, body, url, ts, status, enc, reply_to) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![peer, m.msg_id, m.sender, m.outgoing, m.body, m.url, m.ts, m.status, m.enc, m.reply_to],
            )
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    /// Only raises the status (a late "delivered" must not override "read").
    pub fn set_status(&self, peer: &str, msg_id: &str, status: i32) -> bool {
        self.db
            .execute("UPDATE messages SET status=?3 WHERE peer=?1 AND msg_id=?2 AND status<?3", params![peer, msg_id, status])
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    /// Marks every outgoing message up to and including `msg_id` as read (XEP-0333 semantics).
    pub fn mark_read_until(&self, peer: &str, msg_id: &str) {
        let _ = self.db.execute(
            "UPDATE messages SET status=2 WHERE peer=?1 AND outgoing=1 AND status>=0 AND status<2
             AND ts <= (SELECT ts FROM messages WHERE peer=?1 AND msg_id=?2)",
            params![peer, msg_id],
        );
    }

    /// Returns false when no stored message has this id (e.g. an error bounce for a typing notification).
    pub fn set_failed(&self, peer: &str, msg_id: &str) -> bool {
        self.db
            .execute("UPDATE messages SET status=-1 WHERE peer=?1 AND msg_id=?2 AND outgoing=1", params![peer, msg_id])
            .is_ok_and(|n| n > 0)
    }

    pub fn set_enc(&self, peer: &str, msg_id: &str, enc: u8) {
        let _ = self.db.execute("UPDATE messages SET enc=?3 WHERE peer=?1 AND msg_id=?2", params![peer, msg_id, enc]);
    }

    pub fn set_url(&self, peer: &str, msg_id: &str, url: &str) {
        let _ = self.db.execute("UPDATE messages SET url=?3, body=?3 WHERE peer=?1 AND msg_id=?2", params![peer, msg_id, url]);
    }

    /// Records the XEP-0421 author of a message once: a later stanza reusing its id (a forged
    /// duplicate) must not take it over.
    pub fn set_occupant(&self, peer: &str, msg_id: &str, sender: &str, occupant: &str) {
        let _ = self.db.execute(
            "UPDATE messages SET occupant=?4 WHERE peer=?1 AND msg_id=?2 AND sender=?3 AND occupant IS NULL",
            params![peer, msg_id, sender, occupant],
        );
    }

    /// XEP-0308: replaces the text of a message, only if `sender` wrote it. In a room that stamps
    /// XEP-0421 occupant-ids both must carry the same one: a nick can change hands.
    pub fn correct(&self, peer: &str, msg_id: &str, sender: &str, body: &str, occupant: Option<&str>) -> bool {
        self.db
            .execute(
                "UPDATE messages SET body=?4, edited=1 WHERE peer=?1 AND msg_id=?2 AND sender=?3 AND url IS NULL AND (?5 IS NULL OR occupant IS NULL OR occupant=?5)",
                params![peer, msg_id, sender, body, occupant],
            )
            .is_ok_and(|n| n > 0)
    }

    /// XEP-0424: blanks a message deleted for everyone. `sender: None` = a moderator (XEP-0425) did it.
    /// `occupant`: as for `correct`.
    pub fn retract(&self, peer: &str, msg_id: &str, sender: Option<&str>, occupant: Option<&str>) -> bool {
        let n = self
            .db
            .execute(
                "UPDATE messages SET body='', url=NULL, retracted=1 WHERE peer=?1 AND msg_id=?2 AND (?3 IS NULL OR sender=?3) AND (?3 IS NULL OR ?4 IS NULL OR occupant IS NULL OR occupant=?4)",
                params![peer, msg_id, sender, occupant],
            )
            .unwrap_or(0);
        if n > 0 {
            let _ = self.db.execute("DELETE FROM reactions WHERE peer=?1 AND msg_id=?2", [peer, msg_id]);
        }
        n > 0
    }

    pub fn set_sid(&self, peer: &str, msg_id: &str, sid: &str) {
        let _ = self.db.execute("UPDATE messages SET sid=?3 WHERE peer=?1 AND msg_id=?2", params![peer, msg_id, sid]);
    }

    /// Stanza-id of the newest message that has one (what XEP-0490 markers point at).
    pub fn last_sid(&self, peer: &str) -> Option<String> {
        self.db.query_row("SELECT sid FROM messages WHERE peer=?1 AND sid IS NOT NULL ORDER BY ts DESC LIMIT 1", [peer], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn sid(&self, peer: &str, msg_id: &str) -> Option<String> {
        self.db.query_row("SELECT sid FROM messages WHERE peer=?1 AND msg_id=?2", [peer, msg_id], |r| r.get(0)).optional().ok().flatten().flatten()
    }

    pub fn set_reply_quote(&self, peer: &str, msg_id: &str, quote: &str) {
        let _ = self.db.execute("UPDATE messages SET reply_quote=?3 WHERE peer=?1 AND msg_id=?2", params![peer, msg_id, quote]);
    }

    pub fn reply_quote(&self, peer: &str, msg_id: &str) -> Option<String> {
        self.db.query_row("SELECT reply_quote FROM messages WHERE peer=?1 AND msg_id=?2", [peer, msg_id], |r| r.get(0)).optional().ok().flatten().flatten()
    }

    /// Local id of the message that `id` (our id or the MUC stanza-id) refers to.
    pub fn resolve(&self, peer: &str, id: &str) -> Option<String> {
        self.db
            .query_row("SELECT msg_id FROM messages WHERE peer=?1 AND (msg_id=?2 OR sid=?2) LIMIT 1", [peer, id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// XEP-0444: `emojis` is the sender's full set for the message (empty removes all).
    pub fn set_reactions(&self, peer: &str, msg_id: &str, sender: &str, emojis: &[String]) {
        let _ = self.db.execute("DELETE FROM reactions WHERE peer=?1 AND msg_id=?2 AND sender=?3", [peer, msg_id, sender]);
        for e in emojis {
            let _ = self.db.execute("INSERT OR IGNORE INTO reactions(peer, msg_id, sender, emoji) VALUES(?1,?2,?3,?4)", [peer, msg_id, sender, e]);
        }
    }

    /// msg_id -> (sender, emoji) of a chat, in arrival order.
    pub fn reactions(&self, peer: &str) -> std::collections::HashMap<String, Vec<(String, String)>> {
        let mut out: std::collections::HashMap<String, Vec<(String, String)>> = Default::default();
        let mut stmt = self.db.prepare("SELECT msg_id, sender, emoji FROM reactions WHERE peer=?1 ORDER BY rowid").unwrap();
        let rows = stmt.query_map([peer], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))).unwrap();
        for (id, sender, emoji) in rows.filter_map(Result::ok) {
            out.entry(id).or_default().push((sender, emoji));
        }
        out
    }

    /// One message by local id (e.g. the original of a reply that is not loaded).
    pub fn msg(&self, peer: &str, msg_id: &str) -> Option<Msg> {
        self.db
            .query_row("SELECT msg_id, sender, outgoing, body, url, ts, status, enc, edited, reply_to, retracted FROM messages WHERE peer=?1 AND msg_id=?2", [peer, msg_id], row_to_msg)
            .optional()
            .ok()
            .flatten()
    }

    /// Incoming messages newer than `ts`: the unread count after a read marker.
    /// Local call lines and file offers ("call-" / "jingle-" ids) don't count: the marker can never
    /// move past them.
    pub fn incoming_after(&self, peer: &str, ts: i64) -> u32 {
        self.db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE peer=?1 AND outgoing=0 AND ts>?2 AND msg_id NOT LIKE 'call-%' AND msg_id NOT LIKE 'jingle-%'",
                params![peer, ts],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    pub fn history(&self, peer: &str, limit: usize) -> Vec<Msg> {
        let mut stmt = self
            .db
            .prepare("SELECT msg_id, sender, outgoing, body, url, ts, status, enc, edited, reply_to, retracted FROM messages WHERE peer=?1 ORDER BY ts DESC, rowid DESC LIMIT ?2")
            .unwrap();
        let mut v: Vec<Msg> = stmt
            .query_map(params![peer, limit as i64], row_to_msg)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        v.reverse();
        v
    }

    /// Case-insensitive text search over all chats, newest first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<(String, Msg)> {
        self.search_in(None, query, limit)
    }

    /// `peer`: restrict to one chat.
    pub fn search_in(&self, peer: Option<&str>, query: &str, limit: usize) -> Vec<(String, Msg)> {
        let escaped: String = query.to_lowercase().chars().flat_map(|c| if "%_\\".contains(c) { vec!['\\', c] } else { vec![c] }).collect();
        let mut stmt = self
            .db
            .prepare(
                "SELECT peer, msg_id, sender, outgoing, body, url, ts, status, enc, edited, reply_to, retracted FROM messages
                 WHERE url IS NULL AND ulower(body) LIKE ?1 ESCAPE '\\' AND (?3 IS NULL OR peer = ?3) ORDER BY ts DESC LIMIT ?2",
            )
            .unwrap();
        stmt.query_map(params![format!("%{escaped}%"), limit as i64, peer], |r| {
            Ok((r.get(0)?, Msg { msg_id: r.get(1)?, sender: r.get(2)?, outgoing: r.get(3)?, body: r.get(4)?, url: r.get(5)?, ts: r.get(6)?, status: r.get(7)?, enc: r.get(8)?, edited: r.get(9)?, reply_to: r.get(10)?, retracted: r.get(11)? }))
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    /// Messages at or after `ts` in a chat (to size the history window around a search hit).
    pub fn count_since(&self, peer: &str, ts: i64) -> usize {
        self.db.query_row("SELECT COUNT(*) FROM messages WHERE peer=?1 AND ts>=?2", params![peer, ts], |r| r.get::<_, i64>(0)).unwrap_or(0) as usize
    }

    /// Attachments of a chat, oldest first.
    pub fn attachments(&self, peer: &str) -> Vec<Msg> {
        let mut stmt = self
            .db
            .prepare("SELECT msg_id, sender, outgoing, body, url, ts, status, enc, edited, reply_to, retracted FROM messages WHERE peer=?1 AND url IS NOT NULL ORDER BY ts")
            .unwrap();
        stmt.query_map([peer], row_to_msg).unwrap().filter_map(Result::ok).collect()
    }

    /// Text messages of a chat that contain links, newest first.
    pub fn link_messages(&self, peer: &str) -> Vec<Msg> {
        let mut stmt = self
            .db
            .prepare("SELECT msg_id, sender, outgoing, body, url, ts, status, enc, edited, reply_to, retracted FROM messages WHERE peer=?1 AND url IS NULL AND (body LIKE '%http://%' OR body LIKE '%https://%') ORDER BY ts DESC LIMIT 500")
            .unwrap();
        stmt.query_map([peer], row_to_msg).unwrap().filter_map(Result::ok).collect()
    }

    pub fn last_msg(&self, peer: &str) -> Option<Msg> {
        self.history(peer, 1).pop()
    }

    /// Time of the newest message we have; after a clear, catching up starts where the cleared history ended.
    pub fn last_ts(&self, peer: &str) -> Option<i64> {
        let newest: Option<i64> = self.db.query_row("SELECT MAX(ts) FROM messages WHERE peer=?1", [peer], |r| r.get(0)).ok().flatten();
        newest.max(self.cleared(peer))
    }

    /// Time up to which the chat was cleared.
    fn cleared(&self, peer: &str) -> Option<i64> {
        self.get(&format!("cleared:{peer}"))?.parse().ok()
    }

    pub fn chats(&self) -> Vec<ChatRow> {
        let mut stmt = self.db.prepare("SELECT peer, name, is_room, nick, unread, in_roster, subscription, enc, draft FROM chats").unwrap();
        let rows: Vec<ChatRow> = stmt
            .query_map([], |r| {
                Ok(ChatRow {
                    peer: r.get(0)?,
                    name: r.get(1)?,
                    is_room: r.get(2)?,
                    nick: r.get(3)?,
                    unread: r.get(4)?,
                    in_roster: r.get(5)?,
                    subscription: r.get(6)?,
                    last: None,
                    enc: r.get(7)?,
                    draft: r.get(8)?,
                })
            })
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        rows.into_iter().map(|mut c| {
            c.last = self.last_msg(&c.peer);
            c
        }).collect()
    }

    pub fn save_chat(&self, c: &ChatRow) {
        let _ = self.db.execute(
            "INSERT OR REPLACE INTO chats(peer, name, is_room, nick, unread, in_roster, subscription, enc, draft) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![c.peer, c.name, c.is_room, c.nick, c.unread, c.in_roster, c.subscription, c.enc, c.draft],
        );
    }

    /// Removes one message locally (the server archive and the peer keep theirs).
    pub fn delete_msg(&self, peer: &str, msg_id: &str) {
        let _ = self.db.execute("DELETE FROM messages WHERE peer=?1 AND msg_id=?2", params![peer, msg_id]);
        let _ = self.db.execute("DELETE FROM reactions WHERE peer=?1 AND msg_id=?2", params![peer, msg_id]);
    }

    /// Deletes the messages of a chat but keeps the chat. An archive or a room's history sending
    /// them again later doesn't bring them back: nothing up to the newest one deleted is stored.
    pub fn clear_chat(&self, peer: &str) {
        if let Some(ts) = self.last_ts(peer) {
            self.set(&format!("cleared:{peer}"), &ts.to_string());
        }
        let _ = self.db.execute("DELETE FROM messages WHERE peer=?1", [peer]);
        let _ = self.db.execute("DELETE FROM reactions WHERE peer=?1", [peer]);
    }

    /// Drops the chat from the list but keeps its messages.
    pub fn forget_chat(&self, peer: &str) {
        let _ = self.db.execute("DELETE FROM chats WHERE peer=?1", [peer]);
    }

    pub fn delete_chat(&self, peer: &str) {
        let _ = self.db.execute("DELETE FROM chats WHERE peer=?1", [peer]);
        let _ = self.db.execute("DELETE FROM messages WHERE peer=?1", [peer]);
        let _ = self.db.execute("DELETE FROM reactions WHERE peer=?1", [peer]);
    }
}

fn row_to_msg(r: &rusqlite::Row<'_>) -> rusqlite::Result<Msg> {
    Ok(Msg {
        msg_id: r.get(0)?,
        sender: r.get(1)?,
        outgoing: r.get(2)?,
        body: r.get(3)?,
        url: r.get(4)?,
        ts: r.get(5)?,
        status: r.get(6)?,
        enc: r.get(7)?,
        edited: r.get(8)?,
        reply_to: r.get(9)?,
        retracted: r.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn passwords_file_is_encrypted_and_migrates_plaintext() {
        let dir = std::env::temp_dir().join(format!("crabber-passwords-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("passwords.json");
        std::fs::write(&file, r#"{"a@x.org":"hunter2"}"#).unwrap();
        let map = super::read_passwords(&dir);
        assert_eq!(map.get("a@x.org").map(String::as_str), Some("hunter2"));
        let on_disk = std::fs::read_to_string(&file).unwrap();
        if cfg!(windows) {
            assert!(!on_disk.contains("hunter2") && on_disk.contains("dpapi:"), "{on_disk}");
        }
        assert_eq!(super::read_passwords(&dir), map);
        std::fs::write(&file, r#"{"b@x.org":"dpapi:AAAA"}"#).unwrap();
        assert!(super::read_passwords(&dir).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn portable_marker_puts_data_next_to_exe() {
        let dir = std::env::temp_dir().join(format!("crabber-portable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("crabber.exe");
        assert_eq!(super::portable_data(&exe), None);
        std::fs::write(dir.join("portable"), "").unwrap();
        assert_eq!(super::portable_data(&exe), Some(dir.join("data")));
        let _ = std::fs::remove_dir_all(dir);
    }

    use super::*;

    fn msg(id: &str, ts: i64, outgoing: bool) -> Msg {
        Msg { msg_id: id.into(), sender: "a".into(), outgoing, body: id.into(), url: None, ts, status: 0, enc: 0, edited: false, reply_to: None, retracted: false }
    }

    #[test]
    fn dedup_status_and_history_order() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        assert!(s.insert_msg("bob", &msg("1", 10, true)));
        assert!(!s.insert_msg("bob", &msg("1", 10, true)), "duplicate id is ignored");
        assert!(s.insert_msg("bob", &msg("2", 20, true)));
        assert!(s.insert_msg("bob", &msg("3", 30, true)));

        s.mark_read_until("bob", "2");
        assert!(!s.set_status("bob", "1", 1), "read must not downgrade to delivered");
        let h = s.history("bob", 10);
        assert_eq!(h.iter().map(|m| (m.msg_id.as_str(), m.status)).collect::<Vec<_>>(), [("1", 2), ("2", 2), ("3", 0)]);
        assert_eq!(s.history("bob", 2).first().unwrap().msg_id, "2", "limit keeps the newest");
    }

    #[test]
    fn cleared_chat_stays_cleared() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        s.insert_msg("bob", &msg("1", 10, false));
        s.insert_msg("bob", &msg("2", 20, true));
        s.insert_msg("eve", &msg("3", 15, false));
        s.clear_chat("bob");
        assert!(s.history("bob", 10).is_empty());
        assert_eq!(s.history("eve", 10).len(), 1, "other chats keep theirs");
        assert_eq!(s.last_ts("bob"), Some(20), "catching up starts after the cleared history");
        assert!(!s.insert_msg("bob", &msg("1", 10, false)), "the archive can't bring an old one back");
        assert!(!s.insert_msg("bob", &msg("9", 20, false)));
        assert!(s.insert_msg("bob", &msg("4", 30, false)), "new messages come in");
        s.clear_chat("bob");
        assert!(!s.insert_msg("bob", &msg("4", 30, false)), "a second clear moves the mark");
        s.clear_chat("eve");
        s.clear_chat("eve");
        assert_eq!(s.last_ts("eve"), Some(15), "clearing an empty chat keeps the mark");
    }

    #[test]
    fn unread_after_marker_skips_call_lines() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        s.insert_msg("bob", &msg("1", 10, false));
        s.insert_msg("bob", &msg("call-a", 20, false));
        s.insert_msg("bob", &msg("call-b", 30, false));
        s.insert_msg("bob", &msg("jingle-c", 35, false));
        assert_eq!(s.incoming_after("bob", 10), 0, "missed calls and file offers are not unread messages");
        s.insert_msg("bob", &msg("2", 40, false));
        assert_eq!(s.incoming_after("bob", 10), 1);
    }

    #[test]
    fn corrections_and_reactions() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        s.insert_msg("room", &msg("1", 10, false));
        assert!(!s.correct("room", "1", "mallory", "x", None), "only the author may correct");
        s.set_occupant("room", "1", "a", "occ-a");
        s.set_occupant("room", "1", "a", "occ-m");
        assert!(!s.correct("room", "1", "a", "x", Some("occ-m")), "the nick passed to someone else (XEP-0421)");
        assert!(!s.retract("room", "1", Some("a"), Some("occ-m")), "same for deleting it");
        assert!(s.correct("room", "1", "a", "fixed", Some("occ-a")));
        let m = s.history("room", 1).pop().unwrap();
        assert_eq!((m.body.as_str(), m.edited), ("fixed", true));

        s.set_sid("room", "1", "sid-1");
        assert_eq!(s.resolve("room", "sid-1").as_deref(), Some("1"));
        assert_eq!(s.resolve("room", "1").as_deref(), Some("1"));
        s.set_reactions("room", "1", "bob", &["👍".into(), "❤".into()]);
        s.set_reactions("room", "1", "bob", &["👍".into()]);
        s.set_reactions("room", "1", "eve", &["👍".into()]);
        assert_eq!(s.reactions("room")["1"], [("bob".into(), "👍".into()), ("eve".into(), "👍".into())]);
        assert!(!s.retract("room", "1", Some("mallory"), None), "only the author may retract");
        assert!(s.retract("room", "1", None, None), "a moderator may");
        let m = s.history("room", 1).pop().unwrap();
        assert!(m.retracted && m.body.is_empty());
        assert!(s.reactions("room").is_empty(), "reactions go with the message");
    }

    #[test]
    fn draft_survives_a_restart() {
        let path = std::env::temp_dir().join(format!("crabber-draft-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // A database from before drafts.
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE chats(peer TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '', is_room INTEGER NOT NULL DEFAULT 0,
                    nick TEXT NOT NULL DEFAULT '', unread INTEGER NOT NULL DEFAULT 0,
                    in_roster INTEGER NOT NULL DEFAULT 0, subscription TEXT NOT NULL DEFAULT '');
                 INSERT INTO chats(peer) VALUES('bob');",
            )
            .unwrap();
        let s = Store::open(&path).unwrap();
        let mut bob = s.chats().pop().unwrap();
        assert_eq!(bob.draft, "");
        bob.draft = "не отправлено\nещё".into();
        s.save_chat(&bob);
        drop(s);
        assert_eq!(Store::open(&path).unwrap().chats().pop().unwrap().draft, "не отправлено\nещё");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn search_is_case_insensitive_for_cyrillic() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        s.insert_msg("bob", &Msg { body: "Привет, МИР 100%".into(), ..msg("1", 10, false) });
        s.insert_msg("eve", &msg("2", 20, true));
        let hits = s.search("мир", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "bob");
        assert_eq!(s.search("0%", 10).len(), 1, "% is literal");
        assert!(s.search("_", 10).is_empty(), "_ is literal");
        assert!(s.search_in(Some("eve"), "мир", 10).is_empty(), "scoped to one chat");
        assert_eq!(s.search_in(Some("bob"), "мир", 10).len(), 1);
    }

    #[test]
    fn attachment_names_and_reservation() {
        assert_eq!(attachment_name("https://h/upload/x/%D1%84%D0%BE%D1%82%D0%BE.png?a=1"), "фото.png");
        assert_eq!(attachment_name("https://h/u/a%3Cb%3E.txt"), "a_b_.txt");
        assert_eq!(attachment_name("https://h/u/con.txt"), "_con.txt");
        assert_eq!(attachment_name("https://h/u/"), "file");

        let s = Store::open(Path::new(":memory:")).unwrap();
        let dir = std::env::temp_dir().join(format!("re-reserve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), b"x").unwrap();
        let first = s.reserve_file(&dir, "https://h/1/a.png");
        let second = s.reserve_file(&dir, "https://h/2/a.png");
        assert_eq!(first, dir.join("a (1).png"), "existing file is not overwritten");
        assert_eq!(second, dir.join("a (2).png"), "in-flight name is not reused");
        assert_eq!(s.reserve_file(&dir, "https://h/1/a.png"), first, "same url maps to the same file");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
