//! What is kept on this computer: accounts and their settings, chats, names and
//! messages. One SQLite file for all accounts.
use crate::rules::Rule;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Everything the extension keeps is for the user's eyes only.
pub fn private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("can't make {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS accounts(
  id TEXT PRIMARY KEY, label TEXT NOT NULL, accepted_at INTEGER NOT NULL, accepted_version INTEGER NOT NULL,
  linked INTEGER NOT NULL DEFAULT 0, phone TEXT NOT NULL DEFAULT '', problem TEXT NOT NULL DEFAULT '',
  background TEXT NOT NULL DEFAULT 'asked', access TEXT NOT NULL DEFAULT 'draft',
  keep_days INTEGER NOT NULL DEFAULT 30, notify TEXT NOT NULL DEFAULT 'off', window TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS chats(
  account TEXT NOT NULL, jid TEXT NOT NULL, name TEXT NOT NULL DEFAULT '', unread INTEGER NOT NULL DEFAULT 0,
  archived INTEGER NOT NULL DEFAULT 0, pinned INTEGER NOT NULL DEFAULT 0, muted_until INTEGER NOT NULL DEFAULT 0,
  hidden INTEGER NOT NULL DEFAULT 0, last_ts INTEGER NOT NULL DEFAULT 0, vanish INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(account, jid)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS chats_by_time ON chats(last_ts DESC);
CREATE TABLE IF NOT EXISTS people(
  account TEXT NOT NULL, jid TEXT NOT NULL, name TEXT NOT NULL DEFAULT '', push TEXT NOT NULL DEFAULT '',
  PRIMARY KEY(account, jid)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS aliases(
  account TEXT NOT NULL, lid TEXT NOT NULL, pn TEXT NOT NULL, PRIMARY KEY(account, lid)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS messages(
  seq INTEGER PRIMARY KEY AUTOINCREMENT, account TEXT NOT NULL, chat TEXT NOT NULL, id TEXT NOT NULL,
  sender TEXT NOT NULL, from_me INTEGER NOT NULL, ts INTEGER NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL,
  file TEXT NOT NULL DEFAULT '', mime TEXT NOT NULL DEFAULT '', size INTEGER NOT NULL DEFAULT 0,
  quote TEXT NOT NULL DEFAULT '', edited INTEGER NOT NULL DEFAULT 0, deleted INTEGER NOT NULL DEFAULT 0,
  live INTEGER NOT NULL, gone_at INTEGER NOT NULL DEFAULT 0, sent_to TEXT NOT NULL DEFAULT '', sent_by TEXT NOT NULL DEFAULT '',
  raw BLOB NOT NULL, UNIQUE(account, chat, id, sender));
CREATE INDEX IF NOT EXISTS messages_by_time ON messages(account, chat, ts DESC, seq DESC);
CREATE INDEX IF NOT EXISTS messages_by_age ON messages(account, ts);
CREATE TABLE IF NOT EXISTS reactions(
  account TEXT NOT NULL, chat TEXT NOT NULL, id TEXT NOT NULL, sender TEXT NOT NULL, emoji TEXT NOT NULL,
  PRIMARY KEY(account, chat, id, sender)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS cursors(
  thread TEXT NOT NULL, account TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY(thread, account)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS drafts(
  id INTEGER PRIMARY KEY AUTOINCREMENT, account TEXT NOT NULL, chat TEXT NOT NULL, text TEXT NOT NULL,
  file TEXT NOT NULL DEFAULT '', file_name TEXT NOT NULL DEFAULT '', reply TEXT NOT NULL DEFAULT '', made INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS gone(
  account TEXT NOT NULL, chat TEXT NOT NULL, id TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY(account, chat, id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS emptied(
  account TEXT NOT NULL, chat TEXT NOT NULL, until INTEGER NOT NULL, at INTEGER NOT NULL, PRIMARY KEY(account, chat)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS automation(
  account TEXT PRIMARY KEY, mode TEXT NOT NULL, away INTEGER NOT NULL, accepted INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS rules(
  id INTEGER PRIMARY KEY AUTOINCREMENT, account TEXT NOT NULL, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS targets(
  id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, label TEXT NOT NULL COLLATE NOCASE UNIQUE, address TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS runs(
  run INTEGER PRIMARY KEY AUTOINCREMENT, rule INTEGER NOT NULL, name TEXT NOT NULL, action TEXT NOT NULL,
  account TEXT NOT NULL, chat TEXT NOT NULL, id TEXT NOT NULL, at INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'waiting',
  why TEXT NOT NULL DEFAULT '', UNIQUE(rule, account, chat, id));
CREATE INDEX IF NOT EXISTS runs_by_time ON runs(account, at);
CREATE VIRTUAL TABLE IF NOT EXISTS words USING fts5(
  text, file, content='messages', content_rowid='seq', tokenize='unicode61 remove_diacritics 2', prefix='2 3');
CREATE TRIGGER IF NOT EXISTS words_in AFTER INSERT ON messages BEGIN
  INSERT INTO words(rowid, text, file) VALUES(new.seq, new.text, new.file); END;
CREATE TRIGGER IF NOT EXISTS words_out AFTER DELETE ON messages BEGIN
  INSERT INTO words(words, rowid, text, file) VALUES('delete', old.seq, old.text, old.file); END;
CREATE TRIGGER IF NOT EXISTS words_change AFTER UPDATE OF text, file ON messages BEGIN
  INSERT INTO words(words, rowid, text, file) VALUES('delete', old.seq, old.text, old.file);
  INSERT INTO words(rowid, text, file) VALUES(new.seq, new.text, new.file); END;
";

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub id: String,
    pub label: String,
    pub accepted_at: i64,
    pub accepted_version: i64,
    pub linked: bool,
    pub phone: String,
    pub problem: String,
    /// off, asked or always
    pub background: String,
    /// none, read, draft or send
    pub access: String,
    /// 0 keeps everything
    pub keep_days: i64,
    /// off, direct or all
    pub notify: String,
    /// Storage of its own for the WhatsApp Web window
    pub window: String,
}

impl Account {
    fn from(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            label: row.get("label")?,
            accepted_at: row.get("accepted_at")?,
            accepted_version: row.get("accepted_version")?,
            linked: row.get("linked")?,
            phone: row.get("phone")?,
            problem: row.get("problem")?,
            background: row.get("background")?,
            access: row.get("access")?,
            keep_days: row.get("keep_days")?,
            notify: row.get("notify")?,
            window: row.get("window")?,
        })
    }
    pub fn may_read(&self) -> bool {
        self.access != "none"
    }
    pub fn may_draft(&self) -> bool {
        self.access == "draft" || self.access == "send"
    }
    pub fn may_send(&self) -> bool {
        self.access == "send"
    }
}

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub seq: i64,
    pub account: String,
    pub chat: String,
    pub id: String,
    pub sender: String,
    pub from_me: bool,
    pub ts: i64,
    pub kind: String,
    pub text: String,
    pub file: String,
    pub mime: String,
    pub size: i64,
    /// The start of the message this one answers
    pub quote: String,
    pub edited: bool,
    pub deleted: bool,
    /// Arrived now, as opposed to coming with the history
    pub live: bool,
    /// When a disappearing message disappears here too, or 0
    pub gone_at: i64,
    /// The chat and sender as WhatsApp addressed them, which is what reactions
    /// and replies have to point at
    pub sent_to: String,
    pub sent_by: String,
    pub raw: Vec<u8>,
}

const MESSAGE: &str = "m.seq, m.account, m.chat, m.id, m.sender, m.from_me, m.ts, m.kind, m.text, m.file, m.mime, m.size, m.quote, m.edited, m.deleted, m.live, m.gone_at, m.sent_to, m.sent_by";

fn message(row: &Row) -> rusqlite::Result<Message> {
    Ok(Message {
        seq: row.get(0)?,
        account: row.get(1)?,
        chat: row.get(2)?,
        id: row.get(3)?,
        sender: row.get(4)?,
        from_me: row.get(5)?,
        ts: row.get(6)?,
        kind: row.get(7)?,
        text: row.get(8)?,
        file: row.get(9)?,
        mime: row.get(10)?,
        size: row.get(11)?,
        quote: row.get(12)?,
        edited: row.get(13)?,
        deleted: row.get(14)?,
        live: row.get(15)?,
        gone_at: row.get(16)?,
        sent_to: row.get(17)?,
        sent_by: row.get(18)?,
        raw: Vec::new(),
    })
}

#[derive(Clone, Debug, Default)]
pub struct Chat {
    pub account: String,
    pub jid: String,
    pub name: String,
    pub unread: i64,
    pub archived: bool,
    pub pinned: bool,
    pub muted_until: i64,
    pub hidden: bool,
    pub last_ts: i64,
    /// Seconds after which messages here disappear, or 0
    pub vanish: i64,
}

impl Chat {
    pub fn is_group(&self) -> bool {
        self.jid.ends_with("@g.us")
    }
}

/// A person's name: theirs from the address book, or the one they gave
/// themselves with a ~ before it, as WhatsApp shows it.
const PERSON: &str = "CASE WHEN p.name<>'' THEN p.name WHEN p.push<>'' THEN '~'||p.push ELSE '' END";

fn chat(row: &Row) -> rusqlite::Result<Chat> {
    let jid: String = row.get(1)?;
    let name: String = row.get(2)?;
    Ok(Chat {
        account: row.get(0)?,
        name: if name.is_empty() { plain_name(&jid) } else { name },
        jid,
        unread: row.get(3)?,
        archived: row.get(4)?,
        pinned: row.get(5)?,
        muted_until: row.get(6)?,
        hidden: row.get(7)?,
        last_ts: row.get(8)?,
        vanish: row.get(9)?,
    })
}

fn chat_query() -> String {
    format!(
        "SELECT c.account, c.jid, CASE WHEN p.name<>'' THEN p.name WHEN c.name<>'' THEN c.name ELSE {PERSON} END AS shown,
         c.unread, c.archived, c.pinned, c.muted_until, c.hidden, c.last_ts, c.vanish
         FROM chats c LEFT JOIN people p ON p.account=c.account AND p.jid=c.jid"
    )
}

/// What to call someone without a name.
pub fn plain_name(jid: &str) -> String {
    match jid.split_once('@') {
        Some((user, "s.whatsapp.net")) => format!("+{user}"),
        Some((_, "g.us")) => "Unnamed group".into(),
        _ => "Unknown person".into(),
    }
}

pub struct Draft {
    pub id: i64,
    pub account: String,
    pub chat: String,
    pub text: String,
    pub file: String,
    pub file_name: String,
    pub reply: String,
    pub made: i64,
}

/// Whether an account's rules run.
pub struct Automation {
    /// off, test or on
    pub mode: String,
    pub away: bool,
    /// The version of the warning about replies the user accepted, or 0
    pub accepted: i64,
}

/// A place of the user's that messages may be forwarded to.
#[derive(Clone)]
pub struct Target {
    pub id: i64,
    /// whatsapp or imessage
    pub kind: String,
    pub label: String,
    /// A WhatsApp address, or a phone number or email for iMessage
    pub address: String,
}

/// What a rule did about a message. Never holds what was written.
pub struct Run {
    pub name: String,
    pub action: String,
    pub chat: String,
    pub at: i64,
    /// waiting, sent, done, test, skipped, stopped, failed or unsure
    pub state: String,
    pub why: String,
}

#[derive(Default)]
pub struct Search<'a> {
    pub words: &'a str,
    pub accounts: &'a [String],
    pub chat: Option<&'a str>,
    pub sender: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub limit: i64,
}

pub struct Store {
    db: Mutex<Connection>,
    pub home: PathBuf,
    bell: watch::Sender<u64>,
}

impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        private_dir(home)?;
        for folder in ["accounts", "media", "outbox", "pictures"] {
            private_dir(&home.join(folder))?;
        }
        let db = Connection::open(home.join("messages.db")).context("can't open the message database")?;
        // Deleted messages are overwritten, not just forgotten.
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA secure_delete=ON; PRAGMA busy_timeout=5000;")?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db: Mutex::new(db), home: home.to_path_buf(), bell: watch::channel(1).0 })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Something a page or a waiting agent may want to know about.
    pub fn changed(&self) {
        self.bell.send_modify(|n| *n += 1);
    }
    pub fn listen(&self) -> watch::Receiver<u64> {
        self.bell.subscribe()
    }

    fn write<T>(&self, work: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let result = work(&tx)?;
        tx.commit()?;
        drop(db);
        self.changed();
        Ok(result)
    }

    // ── Accounts ──────────────────────────────────────────────────
    pub fn accounts(&self) -> Result<Vec<Account>> {
        let db = self.db();
        let mut query = db.prepare_cached("SELECT * FROM accounts ORDER BY rowid")?;
        Ok(query.query_map([], Account::from)?.collect::<rusqlite::Result<_>>()?)
    }
    pub fn account(&self, id: &str) -> Result<Account> {
        self.db()
            .query_row("SELECT * FROM accounts WHERE id=?", [id], Account::from)
            .optional()?
            .context("That account isn't here any more")
    }
    pub fn add_account(&self, label: &str, version: i64) -> Result<Account> {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        self.write(|tx| {
            tx.execute(
                "INSERT INTO accounts(id, label, accepted_at, accepted_version, window) VALUES(?,?,?,?,?)",
                params![id, label, now(), version, uuid::Uuid::new_v4().to_string()],
            )?;
            Ok(())
        })?;
        self.account(&id)
    }
    /// Changes one setting, if the value is one it can have.
    pub fn set(&self, account: &str, key: &str, value: &str) -> Result<()> {
        let fine = match key {
            "background" => ["off", "asked", "always"].contains(&value),
            "access" => ["none", "read", "draft", "send"].contains(&value),
            "notify" => ["off", "direct", "all"].contains(&value),
            "keep_days" => ["1", "7", "30", "365", "0"].contains(&value),
            "label" => !value.trim().is_empty() && value.chars().count() <= 40,
            _ => false,
        };
        if !fine {
            bail!("{key} can't be “{value}”");
        }
        let value = value.trim();
        self.write(|tx| {
            // `key` is one of the names above.
            tx.execute(&format!("UPDATE accounts SET {key}=? WHERE id=?"), params![value, account])?;
            Ok(())
        })
    }
    pub fn set_linked(&self, account: &str, phone: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute("UPDATE accounts SET linked=1, phone=?, problem='' WHERE id=?", params![phone, account])?;
            Ok(())
        })
    }
    pub fn set_unlinked(&self, account: &str, problem: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute("UPDATE accounts SET linked=0, problem=? WHERE id=?", params![problem, account])?;
            Ok(())
        })
    }
    pub fn set_problem(&self, account: &str, problem: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute("UPDATE accounts SET problem=? WHERE id=?", params![problem, account])?;
            Ok(())
        })
    }
    pub fn remove_account(&self, account: &str) -> Result<()> {
        self.write(|tx| {
            for table in ["messages", "chats", "people", "aliases", "reactions", "cursors", "drafts", "gone", "emptied", "automation", "rules", "runs"] {
                tx.execute(&format!("DELETE FROM {table} WHERE account=?"), [account])?;
            }
            tx.execute("DELETE FROM accounts WHERE id=?", [account])?;
            Ok(())
        })?;
        // The write-ahead log still has what was just deleted.
        self.db().execute_batch("INSERT INTO words(words) VALUES('optimize'); PRAGMA wal_checkpoint(TRUNCATE);")?;
        self.sweep_pictures()
    }

    // ── What arrives ──────────────────────────────────────────────
    /// WhatsApp knows most people by two addresses, a number and a hidden id.
    /// The number is used once both are known, so nobody shows up twice.
    pub fn same_person(&self, account: &str, pairs: &[(String, String)]) -> Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        self.write(|tx| pairs.iter().try_for_each(|(lid, pn)| join(tx, account, lid, pn)))
    }
    pub fn canonical(&self, account: &str, jid: &str) -> Result<String> {
        canonical(&self.db(), account, jid)
    }

    /// Stores messages, all or none. Ones already here are left alone. Answers
    /// with the ones that were new.
    pub fn add(&self, messages: Vec<Message>) -> Result<Vec<Message>> {
        self.write(|tx| {
            let mut fresh = Vec::new();
            for mut m in messages {
                if m.gone_at > 0 && m.gone_at <= now() {
                    continue;
                }
                (m.sent_to, m.sent_by) = (m.chat.clone(), m.sender.clone());
                m.chat = canonical(tx, &m.account, &m.chat)?;
                m.sender = canonical(tx, &m.account, &m.sender)?;
                if is_gone(tx, &m)? {
                    continue;
                }
                let added = tx
                    .prepare_cached(
                        "INSERT INTO messages(account, chat, id, sender, from_me, ts, kind, text, file, mime, size, quote, live, gone_at, sent_to, sent_by, raw)
                         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT DO NOTHING",
                    )?
                    .execute(params![m.account, m.chat, m.id, m.sender, m.from_me, m.ts, m.kind, m.text, m.file, m.mime, m.size, m.quote, m.live, m.gone_at, m.sent_to, m.sent_by, m.raw])?;
                if added == 0 {
                    continue;
                }
                m.seq = tx.last_insert_rowid();
                // Answering a chat means having read it. What comes with the
                // history has its unread count sent along.
                let unread = if m.live && !m.from_me { "unread+1" } else if m.live { "0" } else { "unread" };
                tx.prepare_cached(&format!(
                    "INSERT INTO chats(account, jid, last_ts, unread) VALUES(?1,?2,?3,?4)
                     ON CONFLICT DO UPDATE SET last_ts=max(last_ts, ?3), unread={unread}, archived=CASE WHEN ?4 THEN 0 ELSE archived END"
                ))?
                .execute(params![m.account, m.chat, m.ts, m.live && !m.from_me])?;
                fresh.push(m);
            }
            Ok(fresh)
        })
    }
    pub fn edit(&self, account: &str, chat: &str, sender: &str, id: &str, text: &str) -> Result<()> {
        self.write(|tx| {
            let (chat, sender) = (canonical(tx, account, chat)?, canonical(tx, account, sender)?);
            tx.execute(
                "UPDATE messages SET text=?, edited=1 WHERE account=? AND chat=? AND id=? AND sender=? AND deleted=0",
                params![text, account, chat, id, sender],
            )?;
            Ok(())
        })
    }
    /// Only who wrote a message can take it back here. WhatsApp also lets group
    /// admins, but nothing in the request proves that someone is one.
    pub fn delete(&self, account: &str, chat: &str, sender: &str, id: &str) -> Result<()> {
        self.write(|tx| {
            let (chat, sender) = (canonical(tx, account, chat)?, canonical(tx, account, sender)?);
            tx.execute(
                "UPDATE messages SET text='', file='', mime='', quote='', raw=x'', deleted=1 WHERE account=? AND chat=? AND id=? AND sender=?",
                params![account, chat, id, sender],
            )?;
            Ok(())
        })?;
        self.wipe(account)
    }
    /// The user deleted a message for themselves on another device.
    pub fn forget_message(&self, account: &str, chat: &str, id: &str) -> Result<()> {
        self.write(|tx| {
            let chat = canonical(tx, account, chat)?;
            tx.execute("INSERT OR REPLACE INTO gone VALUES(?,?,?,?)", params![account, chat, id, now()])?;
            drop_gone(tx, account, &chat)
        })?;
        self.wipe(account)
    }
    /// The user cleared or deleted a chat on another device: everything up to
    /// `until` goes, and the messages in `ids`. What came later stays.
    pub fn empty_chat(&self, account: &str, chat: &str, until: i64, ids: &[String], deleted: bool) -> Result<()> {
        self.write(|tx| {
            let chat = canonical(tx, account, chat)?;
            for id in ids {
                tx.execute("INSERT OR REPLACE INTO gone VALUES(?,?,?,?)", params![account, chat, id, now()])?;
            }
            tx.execute(
                "INSERT INTO emptied VALUES(?,?,?,?) ON CONFLICT DO UPDATE SET until=max(until, excluded.until), at=excluded.at",
                params![account, chat, until, now()],
            )?;
            drop_gone(tx, account, &chat)?;
            if deleted {
                tx.execute("DELETE FROM runs WHERE account=? AND chat=? AND state<>'waiting'", params![account, chat])?;
            }
            let left: i64 = tx.query_row("SELECT count(*) FROM messages WHERE account=? AND chat=?", params![account, chat], |r| r.get(0))?;
            if left == 0 {
                tx.execute("UPDATE chats SET unread=0 WHERE account=? AND jid=?", params![account, chat])?;
                if deleted {
                    // One hidden from agents stays hidden if it starts again.
                    tx.execute("DELETE FROM chats WHERE account=? AND jid=? AND hidden=0", params![account, chat])?;
                }
            }
            Ok(())
        })?;
        self.wipe(account)
    }
    /// Removes what deleted messages leave behind: their downloaded files, and
    /// their words in the search index and the write-ahead log.
    fn wipe(&self, account: &str) -> Result<()> {
        self.sweep_files(account)?;
        self.db().execute_batch("INSERT INTO words(words) VALUES('optimize'); PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }
    /// Files are named after their message's place in the database.
    fn sweep_files(&self, account: &str) -> Result<()> {
        let db = self.db();
        for file in std::fs::read_dir(self.home.join("media").join(account)).into_iter().flatten().flatten() {
            let Some(seq) = file.path().file_stem().and_then(|name| name.to_str()?.parse::<i64>().ok()) else { continue };
            let kept: bool =
                db.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE account=? AND seq=? AND deleted=0)", params![account, seq], |r| r.get(0))?;
            if !kept {
                std::fs::remove_file(file.path())?;
            }
        }
        Ok(())
    }
    pub fn react(&self, account: &str, chat: &str, sender: &str, id: &str, emoji: &str) -> Result<()> {
        self.write(|tx| {
            let (chat, sender) = (canonical(tx, account, chat)?, canonical(tx, account, sender)?);
            if emoji.is_empty() {
                tx.execute("DELETE FROM reactions WHERE account=? AND chat=? AND id=? AND sender=?", params![account, chat, id, sender])?;
            } else {
                tx.execute("INSERT OR REPLACE INTO reactions VALUES(?,?,?,?,?)", params![account, chat, id, sender, emoji])?;
            }
            Ok(())
        })
    }
    /// `(jid, name from the address book, name they gave themselves)`
    pub fn name_people(&self, account: &str, people: &[(String, Option<String>, Option<String>)]) -> Result<()> {
        if people.is_empty() {
            return Ok(());
        }
        self.write(|tx| {
            for (jid, name, push) in people {
                let jid = canonical(tx, account, jid)?;
                tx.prepare_cached(
                    "INSERT INTO people(account, jid, name, push) VALUES(?1,?2,coalesce(?3,''),coalesce(?4,''))
                     ON CONFLICT DO UPDATE SET name=coalesce(?3,name), push=coalesce(?4,push)",
                )?
                .execute(params![account, jid, name, push])?;
            }
            Ok(())
        })
    }
    pub fn name_chat(&self, account: &str, jid: &str, name: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO chats(account, jid, name) VALUES(?1,?2,?3) ON CONFLICT DO UPDATE SET name=?3",
                params![account, canonical(tx, account, jid)?, name],
            )?;
            Ok(())
        })
    }
    /// `column` is one of ours, never something from outside.
    pub fn mark(&self, account: &str, jid: &str, column: &'static str, value: i64) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                &format!("INSERT INTO chats(account, jid, {column}) VALUES(?1,?2,?3) ON CONFLICT DO UPDATE SET {column}=?3"),
                params![account, canonical(tx, account, jid)?, value],
            )?;
            Ok(())
        })
    }
    /// Deletes what is older than each account keeps. Answers with how many went.
    pub fn purge(&self) -> Result<usize> {
        let old: usize = self.write(|tx| {
            let mut gone = tx.execute("DELETE FROM messages WHERE gone_at>0 AND gone_at<=?", [now()])?;
            for keep in tx.prepare("SELECT id, keep_days FROM accounts WHERE keep_days>0")?.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (account, days) = keep?;
                gone += tx.execute("DELETE FROM messages WHERE account=? AND ts<?", params![account, now() - days * 86_400])?;
            }
            tx.execute("DELETE FROM reactions WHERE NOT EXISTS(SELECT 1 FROM messages m WHERE m.account=reactions.account AND m.chat=reactions.chat AND m.id=reactions.id)", [])?;
            tx.execute("DELETE FROM runs WHERE at<?", [now() - 30 * 86_400])?;
            // Long after WhatsApp could still deliver one of them.
            for table in ["gone", "emptied"] {
                tx.execute(&format!("DELETE FROM {table} WHERE at<?"), [now() - 90 * 86_400])?;
            }
            Ok(gone)
        })?;
        for account in self.accounts()? {
            self.sweep_files(&account.id)?;
        }
        for account in self.accounts()?.iter().filter(|a| a.keep_days > 0) {
            let limit = SystemTime::now() - std::time::Duration::from_secs(account.keep_days as u64 * 86_400);
            for file in std::fs::read_dir(self.home.join("media").join(&account.id)).into_iter().flatten().flatten() {
                if file.metadata().and_then(|m| m.modified()).is_ok_and(|time| time < limit) {
                    let _ = std::fs::remove_file(file.path());
                }
            }
        }
        Ok(old)
    }

    // ── Reading ───────────────────────────────────────────────────
    /// Chats, pinned and newest first. Hidden ones only when asked for.
    pub fn chats(&self, accounts: &[String], hidden: bool) -> Result<Vec<Chat>> {
        let db = self.db();
        let sql = format!(
            "{} WHERE c.account IN (SELECT value FROM json_each(?1)) AND (?2 OR c.hidden=0) ORDER BY c.pinned DESC, c.last_ts DESC",
            chat_query()
        );
        let mut query = db.prepare_cached(&sql)?;
        Ok(query.query_map(params![list(accounts), hidden], chat)?.collect::<rusqlite::Result<_>>()?)
    }
    pub fn chat(&self, account: &str, jid: &str) -> Result<Option<Chat>> {
        let db = self.db();
        let jid = canonical(&db, account, jid)?;
        Ok(db.query_row(&format!("{} WHERE c.account=? AND c.jid=?", chat_query()), params![account, jid], chat).optional()?)
    }
    /// People from the address book there is no chat with yet.
    pub fn strangers(&self, account: &str) -> Result<Vec<Chat>> {
        let db = self.db();
        let mut query = db.prepare_cached(
            "SELECT account, jid, name FROM people p WHERE account=? AND name<>'' AND NOT EXISTS(SELECT 1 FROM chats c WHERE c.account=p.account AND c.jid=p.jid)",
        )?;
        let people = query.query_map([account], |r| Ok(Chat { account: r.get(0)?, jid: r.get(1)?, name: r.get(2)?, ..Chat::default() }))?;
        Ok(people.collect::<rusqlite::Result<_>>()?)
    }
    pub fn person(&self, account: &str, jid: &str) -> Result<String> {
        let db = self.db();
        let jid = canonical(&db, account, jid)?;
        let name: Option<String> = db
            .query_row(&format!("SELECT {PERSON} FROM people p WHERE account=? AND jid=?"), params![account, jid], |r| r.get(0))
            .optional()?;
        Ok(name.filter(|n| !n.is_empty()).unwrap_or_else(|| plain_name(&jid)))
    }
    /// The newest messages of a chat, oldest first.
    pub fn read(&self, account: &str, chat: &str, after: Option<i64>, before: Option<i64>, limit: i64) -> Result<Vec<Message>> {
        let db = self.db();
        let chat = canonical(&db, account, chat)?;
        let mut query = db.prepare_cached(&format!(
            "SELECT {MESSAGE} FROM messages m WHERE account=? AND chat=? AND ts>=? AND ts<? ORDER BY ts DESC, seq DESC LIMIT ?"
        ))?;
        let rows = query.query_map(params![account, chat, after.unwrap_or(0), before.unwrap_or(i64::MAX), limit], message)?;
        let mut found = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        found.reverse();
        Ok(found)
    }
    pub fn find(&self, account: &str, chat: &str, id: &str) -> Result<Option<Message>> {
        let db = self.db();
        let chat = canonical(&db, account, chat)?;
        let found = db
            .query_row(&format!("SELECT {MESSAGE}, m.raw FROM messages m WHERE account=? AND chat=? AND id=?"), params![account, chat, id], |r| {
                let mut m = message(r)?;
                m.raw = r.get(19)?;
                Ok(m)
            })
            .optional()?;
        Ok(found)
    }
    pub fn reactions(&self, m: &Message) -> Result<Vec<String>> {
        let db = self.db();
        let mut query = db.prepare_cached("SELECT emoji FROM reactions WHERE account=? AND chat=? AND id=?")?;
        Ok(query.query_map(params![m.account, m.chat, m.id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }
    pub fn search(&self, s: &Search) -> Result<Vec<Message>> {
        let db = self.db();
        // Quoted, so nothing in it is taken for search language. The last word
        // may still be unfinished.
        let words: Vec<String> = s.words.split_whitespace().map(|w| format!("\"{}\"*", w.replace('"', "\"\""))).collect();
        let (from, order) = if words.is_empty() {
            ("messages m WHERE ?1=?1", "m.ts DESC, m.seq DESC")
        } else {
            ("words f JOIN messages m ON m.seq=f.rowid WHERE words MATCH ?1", "m.ts DESC, m.seq DESC")
        };
        let sql = format!(
            "SELECT {MESSAGE} FROM {from} AND m.deleted=0 AND m.account IN (SELECT value FROM json_each(?2))
             AND (?3 IS NULL OR m.chat=?3) AND (?4 IS NULL OR m.sender=?4)
             AND (?5 IS NULL OR m.kind=?5 OR (?5='media' AND m.mime<>''))
             AND m.ts>=?6 AND m.ts<?7
             AND NOT EXISTS(SELECT 1 FROM chats c WHERE c.account=m.account AND c.jid=m.chat AND c.hidden=1)
             ORDER BY {order} LIMIT ?8"
        );
        let mut query = db.prepare_cached(&sql)?;
        let rows = query.query_map(
            params![words.join(" "), list(s.accounts), s.chat, s.sender, s.kind, s.after.unwrap_or(0), s.before.unwrap_or(i64::MAX), s.limit],
            message,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What came in since this thread last asked. The first time, that is what
    /// is unread. Also says whether there is more.
    pub fn news(&self, thread: &str, account: &str, limit: i64) -> Result<(Vec<Message>, bool)> {
        self.write(|tx| {
            const OPEN: &str = "m.from_me=0 AND m.deleted=0 AND NOT EXISTS(SELECT 1 FROM chats c WHERE c.account=m.account AND c.jid=m.chat AND c.hidden=1)";
            let seen: Option<i64> = tx.query_row("SELECT seq FROM cursors WHERE thread=? AND account=?", params![thread, account], |r| r.get(0)).optional()?;
            let newest: i64 = tx.query_row("SELECT coalesce(max(seq),0) FROM messages", [], |r| r.get(0))?;
            let mut found = match seen {
                Some(seq) => tx
                    .prepare_cached(&format!("SELECT {MESSAGE} FROM messages m WHERE account=? AND seq>? AND live=1 AND {OPEN} ORDER BY seq LIMIT ?"))?
                    .query_map(params![account, seq, limit + 1], message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => tx
                    .prepare_cached(&format!(
                        "SELECT * FROM (SELECT {MESSAGE}, row_number() OVER (PARTITION BY m.chat ORDER BY m.ts DESC, m.seq DESC) AS nth, u.unread
                           FROM messages m JOIN chats u ON u.account=m.account AND u.jid=m.chat AND u.unread>0 WHERE m.account=? AND {OPEN})
                         WHERE nth<=unread ORDER BY ts DESC LIMIT ?"
                    ))?
                    .query_map(params![account, limit + 1], message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            let more = found.len() as i64 > limit;
            found.truncate(limit as usize);
            let next = if seen.is_some() && more { found.last().map_or(newest, |m| m.seq) } else { newest };
            tx.execute("INSERT OR REPLACE INTO cursors VALUES(?,?,?)", params![thread, account, next])?;
            if seen.is_none() {
                found.reverse();
            }
            Ok((found, more))
        })
    }

    // ── Drafts ────────────────────────────────────────────────────
    pub fn add_draft(&self, d: &Draft) -> Result<i64> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO drafts(account, chat, text, file, file_name, reply, made) VALUES(?,?,?,?,?,?,?)",
                params![d.account, d.chat, d.text, d.file, d.file_name, d.reply, now()],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }
    pub fn drafts(&self) -> Result<Vec<Draft>> {
        let db = self.db();
        let mut query = db.prepare_cached("SELECT id, account, chat, text, file, file_name, reply, made FROM drafts ORDER BY id")?;
        let rows = query.query_map([], |r| {
            Ok(Draft { id: r.get(0)?, account: r.get(1)?, chat: r.get(2)?, text: r.get(3)?, file: r.get(4)?, file_name: r.get(5)?, reply: r.get(6)?, made: r.get(7)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    /// Takes a draft out, so it can't be sent twice.
    pub fn take_draft(&self, id: i64) -> Result<Draft> {
        let draft = self.drafts()?.into_iter().find(|d| d.id == id).context("That draft is gone")?;
        self.write(|tx| {
            if tx.execute("DELETE FROM drafts WHERE id=?", [id])? == 0 {
                bail!("That draft is gone");
            }
            Ok(())
        })?;
        Ok(draft)
    }

    // ── Rules ─────────────────────────────────────────────────────
    pub fn automation(&self, account: &str) -> Result<Automation> {
        let found = self
            .db()
            .query_row("SELECT mode, away, accepted FROM automation WHERE account=?", [account], |r| Ok(Automation { mode: r.get(0)?, away: r.get(1)?, accepted: r.get(2)? }))
            .optional()?;
        Ok(found.unwrap_or(Automation { mode: "off".into(), away: false, accepted: 0 }))
    }
    pub fn set_automation(&self, account: &str, mode: &str, away: bool, accepted: i64) -> Result<()> {
        if !["off", "test", "on"].contains(&mode) {
            bail!("Rules can't be “{mode}”");
        }
        self.write(|tx| {
            tx.execute("INSERT OR REPLACE INTO automation(account, mode, away, accepted) VALUES(?,?,?,?)", params![account, mode, away, accepted])?;
            Ok(())
        })
    }
    pub fn rules(&self, account: &str) -> Result<Vec<Rule>> {
        let db = self.db();
        let mut query = db.prepare_cached("SELECT id, body FROM rules WHERE account=? ORDER BY id")?;
        let rows = query.query_map([account], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, body) = row?;
            Ok(Rule { id, account: account.into(), ..serde_json::from_str(&body)? })
        })
        .collect()
    }
    /// Adds a rule, or changes the one with its id.
    pub fn save_rule(&self, rule: &Rule) -> Result<i64> {
        rule.check()?;
        if rule.action == "forward" {
            self.target(rule.forward_to)?;
        }
        let body = serde_json::to_string(rule)?;
        self.write(|tx| {
            if rule.id == 0 {
                tx.execute("INSERT INTO rules(account, body) VALUES(?,?)", params![rule.account, body])?;
                return Ok(tx.last_insert_rowid());
            } else if tx.execute("UPDATE rules SET body=? WHERE id=? AND account=?", params![body, rule.id, rule.account])? == 0 {
                bail!("That rule is gone");
            }
            Ok(rule.id)
        })
    }
    pub fn targets(&self) -> Result<Vec<Target>> {
        let db = self.db();
        let mut query = db.prepare_cached("SELECT id, kind, label, address FROM targets ORDER BY id")?;
        let rows = query.query_map([], |r| Ok(Target { id: r.get(0)?, kind: r.get(1)?, label: r.get(2)?, address: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub fn target(&self, id: i64) -> Result<Target> {
        self.targets()?.into_iter().find(|t| t.id == id).context("That place to forward to is gone")
    }
    pub fn add_target(&self, kind: &str, label: &str, address: &str) -> Result<()> {
        let (label, address) = (label.trim(), address.trim());
        if label.is_empty() || label.chars().count() > 40 {
            bail!("Give the place a name of up to 40 letters");
        }
        if self.targets()?.iter().any(|t| t.label.eq_ignore_ascii_case(label)) {
            bail!("There is a place called {label} already");
        }
        let digits: String = address.chars().filter(char::is_ascii_digit).collect();
        let number = address.starts_with('+') && (7..=15).contains(&digits.len()) && address.chars().all(|c| c.is_ascii_digit() || "+ -().".contains(c));
        let email = address.split_once('@').is_some_and(|(a, b)| !a.is_empty() && b.contains('.')) && !address.starts_with('-') && !address.contains(char::is_whitespace);
        let address = match kind {
            "whatsapp" if number => format!("{digits}@s.whatsapp.net"),
            "imessage" if number => format!("+{digits}"),
            "imessage" if email => address.to_string(),
            "whatsapp" => bail!("Give the whole number, starting with + and the country code"),
            "imessage" => bail!("Give a number starting with + and the country code, or an email address"),
            _ => bail!("Messages can't be forwarded to “{kind}”"),
        };
        self.write(|tx| {
            tx.execute("INSERT INTO targets(kind, label, address) VALUES(?,?,?)", params![kind, label, address])?;
            Ok(())
        })
    }
    pub fn delete_target(&self, id: i64) -> Result<()> {
        for account in self.accounts()? {
            if let Some(rule) = self.rules(&account.id)?.into_iter().find(|r| r.action == "forward" && r.forward_to == id) {
                bail!("The rule “{}” forwards there. Change or delete it first.", rule.name);
            }
        }
        self.write(|tx| {
            tx.execute("DELETE FROM targets WHERE id=?", [id])?;
            Ok(())
        })
    }
    pub fn delete_rule(&self, account: &str, id: i64) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM rules WHERE account=? AND id=?", params![account, id])?;
            Ok(())
        })?;
        self.sweep_pictures()
    }
    /// Deletes the pictures no rule sends any more.
    pub fn sweep_pictures(&self) -> Result<()> {
        let mut kept = Vec::new();
        for account in self.accounts()? {
            kept.extend(self.rules(&account.id)?.into_iter().map(|r| r.file));
        }
        for file in std::fs::read_dir(self.home.join("pictures"))?.flatten() {
            if !kept.iter().any(|k| Path::new(k) == file.path()) {
                std::fs::remove_file(file.path())?;
            }
        }
        Ok(())
    }
    /// Notes that a rule takes on a message, before it does anything. Nothing if
    /// it did so before.
    pub fn claim(&self, rule: &Rule, m: &Message) -> Result<Option<i64>> {
        self.write(|tx| {
            let added = tx.execute(
                "INSERT INTO runs(rule, name, action, account, chat, id, at) VALUES(?,?,?,?,?,?,?) ON CONFLICT DO NOTHING",
                params![rule.id, rule.name, rule.action, m.account, m.chat, m.id, now()],
            )?;
            Ok((added > 0).then(|| tx.last_insert_rowid()))
        })
    }
    pub fn finish_run(&self, run: i64, state: &str, why: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute("UPDATE runs SET state=?, why=? WHERE run=?", params![state, why, run])?;
            Ok(())
        })
    }
    /// What was still waiting when the program ended isn't tried again.
    pub fn settle_runs(&self) -> Result<()> {
        self.write(|tx| {
            tx.execute("UPDATE runs SET state='unsure', why='KDCode closed before this was finished' WHERE state='waiting'", [])?;
            Ok(())
        })
    }
    pub fn runs(&self, account: &str, limit: i64) -> Result<Vec<Run>> {
        let db = self.db();
        let mut query = db.prepare_cached("SELECT name, action, chat, at, state, why FROM runs WHERE account=? ORDER BY run DESC LIMIT ?")?;
        let rows = query.query_map(params![account, limit], |r| Ok(Run { name: r.get(0)?, action: r.get(1)?, chat: r.get(2)?, at: r.get(3)?, state: r.get(4)?, why: r.get(5)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    /// Whether a chat got an automatic reply since then. One the user stopped
    /// counts, so the next message doesn't start it again.
    pub fn replied(&self, account: &str, chat: &str, since: i64, test: bool) -> Result<bool> {
        Ok(self.db().query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE account=? AND chat=? AND action='reply' AND at>=?
             AND (state IN ('waiting','sent','unsure','stopped') OR (? AND state='test')))",
            params![account, chat, since, test],
            |r| r.get(0),
        )?)
    }
    pub fn runs_since(&self, account: &str, action: &str, since: i64) -> Result<i64> {
        Ok(self.db().query_row(
            "SELECT count(*) FROM runs WHERE account=? AND action=? AND at>=? AND state IN ('waiting','sent','unsure')",
            params![account, action, since],
            |r| r.get(0),
        )?)
    }
    /// Whether the user wrote in a chat since then, on any device.
    pub fn wrote(&self, account: &str, chat: &str, since: i64) -> Result<bool> {
        let db = self.db();
        let chat = canonical(&db, account, chat)?;
        Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE account=? AND chat=? AND from_me=1 AND ts>=?)", params![account, chat, since], |r| r.get(0))?)
    }
    /// Someone's name in the user's address book.
    pub fn saved_name(&self, account: &str, jid: &str) -> Result<Option<String>> {
        let db = self.db();
        let jid = canonical(&db, account, jid)?;
        Ok(db.query_row("SELECT name FROM people WHERE account=? AND jid=? AND name<>''", params![account, jid], |r| r.get(0)).optional()?)
    }
}

fn list(items: &[String]) -> String {
    serde_json::to_string(items).unwrap_or_else(|_| "[]".into())
}

fn canonical(db: &Connection, account: &str, jid: &str) -> Result<String> {
    if !jid.ends_with("@lid") {
        return Ok(jid.to_string());
    }
    let known: Option<String> =
        db.prepare_cached("SELECT pn FROM aliases WHERE account=? AND lid=?")?.query_row(params![account, jid], |r| r.get(0)).optional()?;
    Ok(known.unwrap_or_else(|| jid.to_string()))
}

/// Whether the user deleted this message before it got here. WhatsApp doesn't
/// keep the two in order.
fn is_gone(tx: &Transaction, m: &Message) -> Result<bool> {
    Ok(tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM gone WHERE account=?1 AND chat=?2 AND id=?3)
                 OR EXISTS(SELECT 1 FROM emptied WHERE account=?1 AND chat=?2 AND until>=?4)",
        )?
        .query_row(params![m.account, m.chat, m.id, m.ts], |r| r.get(0))?)
}

/// Deletes the messages of a chat that the user deleted elsewhere.
fn drop_gone(tx: &Transaction, account: &str, chat: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM messages WHERE account=?1 AND chat=?2 AND (id IN (SELECT id FROM gone WHERE account=?1 AND chat=?2)
           OR ts<=(SELECT until FROM emptied WHERE account=?1 AND chat=?2))",
        params![account, chat],
    )?;
    tx.execute(
        "DELETE FROM reactions WHERE account=?1 AND chat=?2
           AND NOT EXISTS(SELECT 1 FROM messages m WHERE m.account=?1 AND m.chat=?2 AND m.id=reactions.id)",
        params![account, chat],
    )?;
    Ok(())
}

fn join(tx: &Transaction, account: &str, lid: &str, pn: &str) -> Result<()> {
    if !lid.ends_with("@lid") || !pn.ends_with("@s.whatsapp.net") {
        return Ok(());
    }
    let known = tx.prepare_cached("INSERT INTO aliases VALUES(?,?,?) ON CONFLICT DO UPDATE SET pn=excluded.pn WHERE pn<>excluded.pn")?.execute(params![account, lid, pn])?;
    if known == 0 {
        return Ok(());
    }
    for (table, column) in [("messages", "chat"), ("messages", "sender"), ("reactions", "chat"), ("reactions", "sender"), ("gone", "chat"), ("runs", "chat")] {
        tx.execute(&format!("UPDATE OR IGNORE {table} SET {column}=? WHERE account=? AND {column}=?"), params![pn, account, lid])?;
        // What is left is here twice.
        tx.execute(&format!("DELETE FROM {table} WHERE account=? AND {column}=?"), params![account, lid])?;
    }
    tx.execute(
        "INSERT INTO emptied SELECT account, ?1, until, at FROM emptied WHERE account=?2 AND chat=?3
         ON CONFLICT DO UPDATE SET until=max(until, excluded.until), at=max(at, excluded.at)",
        params![pn, account, lid],
    )?;
    tx.execute("DELETE FROM emptied WHERE account=? AND chat=?", params![account, lid])?;
    drop_gone(tx, account, pn)?;
    tx.execute("UPDATE drafts SET chat=? WHERE account=? AND chat=?", params![pn, account, lid])?;
    tx.execute(
        "INSERT INTO chats SELECT account, ?1, name, unread, archived, pinned, muted_until, hidden, last_ts, vanish FROM chats WHERE account=?2 AND jid=?3
         ON CONFLICT DO UPDATE SET unread=max(unread, excluded.unread), pinned=max(pinned, excluded.pinned), hidden=max(hidden, excluded.hidden),
           last_ts=max(last_ts, excluded.last_ts), name=CASE WHEN name='' THEN excluded.name ELSE name END",
        params![pn, account, lid],
    )?;
    tx.execute("DELETE FROM chats WHERE account=? AND jid=?", params![account, lid])?;
    tx.execute(
        "INSERT INTO people SELECT account, ?1, name, push FROM people WHERE account=?2 AND jid=?3
         ON CONFLICT DO UPDATE SET name=CASE WHEN name='' THEN excluded.name ELSE name END, push=CASE WHEN push='' THEN excluded.push ELSE push END",
        params![pn, account, lid],
    )?;
    tx.execute("DELETE FROM people WHERE account=? AND jid=?", params![account, lid])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (Store, String) {
        let store = Store::open(&std::env::temp_dir().join(format!("kd-whatsapp-{}", uuid::Uuid::new_v4()))).unwrap();
        let id = store.add_account("Me", 1).unwrap().id;
        (store, id)
    }
    fn said(a: &str, chat: &str, sender: &str, id: &str, ts: i64) -> Message {
        Message { account: a.into(), chat: chat.into(), sender: sender.into(), id: id.into(), text: format!("text {id}"), kind: "text".into(), from_me: sender == "me", ts, live: true, raw: vec![1], ..Message::default() }
    }
    fn ids(m: &[Message]) -> Vec<&str> {
        m.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn a_person_with_two_addresses_is_one_chat() {
        let (s, a) = store();
        s.add(vec![said(&a, "9@lid", "9@lid", "1", now()), said(&a, "5@s.whatsapp.net", "5@s.whatsapp.net", "2", now())]).unwrap();
        s.add(vec![said(&a, "5@s.whatsapp.net", "5@s.whatsapp.net", "1", now())]).unwrap();
        s.name_people(&a, &[("9@lid".into(), None, Some("Bo".into()))]).unwrap();
        s.same_person(&a, &[("9@lid".into(), "5@s.whatsapp.net".into())]).unwrap();
        s.add(vec![said(&a, "9@lid", "9@lid", "3", now())]).unwrap();
        let chats = s.chats(std::slice::from_ref(&a), false).unwrap();
        assert_eq!((chats.len(), chats[0].name.as_str()), (1, "~Bo"));
        assert_eq!(s.read(&a, "9@lid", None, None, 9).unwrap().len(), 3);
        assert_eq!(s.find(&a, "5@s.whatsapp.net", "3").unwrap().unwrap().sent_to, "9@lid");
    }

    #[test]
    fn the_same_message_is_stored_once_and_counted_once() {
        let (s, a) = store();
        assert_eq!(s.add(vec![said(&a, "g@g.us", "5@s.whatsapp.net", "1", now())]).unwrap().len(), 1);
        assert_eq!(s.add(vec![said(&a, "g@g.us", "5@s.whatsapp.net", "1", now())]).unwrap().len(), 0);
        assert_eq!(s.chat(&a, "g@g.us").unwrap().unwrap().unread, 1);
        s.add(vec![said(&a, "g@g.us", "me", "2", now())]).unwrap();
        assert_eq!(s.chat(&a, "g@g.us").unwrap().unwrap().unread, 0);
    }

    #[test]
    fn news_is_told_once_per_thread() {
        let (s, a) = store();
        s.add((1..=3).map(|n| said(&a, "g@g.us", "5@s.whatsapp.net", &n.to_string(), now() + n)).collect()).unwrap();
        s.mark(&a, "g@g.us", "unread", 2).unwrap();
        assert_eq!(ids(&s.news("t", &a, 10).unwrap().0), ["2", "3"]);
        assert!(s.news("t", &a, 10).unwrap().0.is_empty());
        s.add((4..=6).map(|n| said(&a, "g@g.us", "5@s.whatsapp.net", &n.to_string(), now())).collect()).unwrap();
        let (first, more) = s.news("t", &a, 2).unwrap();
        assert_eq!((ids(&first), more), (vec!["4", "5"], true));
        assert_eq!(ids(&s.news("t", &a, 2).unwrap().0), ["6"]);
        assert_eq!(s.news("other", &a, 10).unwrap().0.len(), 5);
    }

    #[test]
    fn only_the_writer_edits_and_deletes() {
        let (s, a) = store();
        s.add(vec![said(&a, "g@g.us", "5@s.whatsapp.net", "1", now())]).unwrap();
        s.edit(&a, "g@g.us", "6@s.whatsapp.net", "1", "forged").unwrap();
        s.delete(&a, "g@g.us", "6@s.whatsapp.net", "1").unwrap();
        assert_eq!(s.find(&a, "g@g.us", "1").unwrap().unwrap().text, "text 1");
        s.edit(&a, "g@g.us", "5@s.whatsapp.net", "1", "better").unwrap();
        let accounts = [a.clone()];
        let find = |words| s.search(&Search { words, accounts: &accounts, limit: 9, ..Search::default() }).unwrap().len();
        assert_eq!((find("better"), find("text")), (1, 0));
        s.delete(&a, "g@g.us", "5@s.whatsapp.net", "1").unwrap();
        let m = s.find(&a, "g@g.us", "1").unwrap().unwrap();
        assert!(m.deleted && m.text.is_empty() && m.raw.is_empty() && find("better") == 0);
    }

    #[test]
    fn deleting_on_the_phone_deletes_here() {
        let (s, a) = store();
        let (g, t) = ("g@g.us", now());
        s.add(vec![said(&a, g, "5@s.whatsapp.net", "1", t - 9), said(&a, g, "me", "2", t - 5), said(&a, g, "me", "3", t)]).unwrap();
        let media = s.home.join("media").join(&a);
        std::fs::create_dir_all(&media).unwrap();
        let file = |id: &str| media.join(format!("{}.jpg", s.find(&a, g, id).unwrap().unwrap().seq));
        let (one, two, three) = (file("1"), file("2"), file("3"));
        for path in [&one, &two, &three] {
            std::fs::write(path, "x").unwrap();
        }
        s.react(&a, g, "me", "1", "+").unwrap();

        s.forget_message(&a, g, "1").unwrap();
        assert_eq!(ids(&s.read(&a, g, None, None, 9).unwrap()).len(), 2);
        assert!(!one.exists() && two.exists());
        let accounts = [a.clone()];
        assert_eq!(s.search(&Search { words: "text", accounts: &accounts, limit: 9, ..Search::default() }).unwrap().len(), 2);

        // Clearing keeps the chat and what came later.
        s.empty_chat(&a, g, t - 5, &[], false).unwrap();
        assert_eq!(ids(&s.read(&a, g, None, None, 9).unwrap()), ["3"]);
        assert!(!two.exists() && three.exists());
        s.empty_chat(&a, g, t - 5, &["3".into()], true).unwrap();
        assert!(s.chat(&a, g).unwrap().is_none() && !three.exists());

        // Late copies of deleted messages stay out, new ones start the chat again.
        assert!(s.add(vec![said(&a, g, "me", "1", t - 9), said(&a, g, "me", "3", t)]).unwrap().is_empty());
        assert_eq!(s.add(vec![said(&a, g, "me", "4", t + 1)]).unwrap().len(), 1);
    }

    #[test]
    fn a_deletion_counts_under_both_addresses() {
        let (s, a) = store();
        let (lid, pn) = ("9@lid", "5@s.whatsapp.net");
        s.add(vec![said(&a, pn, pn, "1", now() - 5), said(&a, pn, pn, "2", now() - 5), said(&a, pn, pn, "3", now())]).unwrap();
        s.forget_message(&a, lid, "3").unwrap();
        s.empty_chat(&a, lid, now() - 5, &[], true).unwrap();
        assert_eq!(s.read(&a, pn, None, None, 9).unwrap().len(), 3);
        s.same_person(&a, &[(lid.into(), pn.into())]).unwrap();
        assert!(s.read(&a, pn, None, None, 9).unwrap().is_empty());
    }

    #[test]
    fn a_hidden_chat_stays_hidden_after_deleting_it() {
        let (s, a) = store();
        s.add(vec![said(&a, "g@g.us", "me", "1", now())]).unwrap();
        s.mark(&a, "g@g.us", "hidden", 1).unwrap();
        s.empty_chat(&a, "g@g.us", now(), &[], true).unwrap();
        s.add(vec![said(&a, "g@g.us", "5@s.whatsapp.net", "2", now() + 1)]).unwrap();
        assert!(s.chat(&a, "g@g.us").unwrap().unwrap().hidden);
    }

    #[test]
    fn deleted_messages_leave_no_text() {
        for how in 0..3 {
            let (s, a) = store();
            let mut m = said(&a, "g@g.us", "me", "1", now());
            m.text = "zanzibarsecret".into();
            s.add(vec![m]).unwrap();
            match how {
                0 => s.forget_message(&a, "g@g.us", "1").unwrap(),
                1 => s.empty_chat(&a, "g@g.us", now(), &[], false).unwrap(),
                _ => s.delete(&a, "g@g.us", "me", "1").unwrap(),
            }
            for file in std::fs::read_dir(&s.home).unwrap().flatten().filter(|f| f.path().is_file()) {
                let data = std::fs::read(file.path()).unwrap();
                assert!(!data.windows(14).any(|w| w == b"zanzibarsecret"), "{how} {:?}", file.path());
            }
        }
    }

    #[test]
    fn old_and_disappearing_messages_go() {
        let (s, a) = store();
        let mut vanishing = said(&a, "g@g.us", "me", "2", now());
        vanishing.gone_at = now() + 1;
        s.add(vec![said(&a, "g@g.us", "me", "1", now() - 40 * 86_400), vanishing, said(&a, "g@g.us", "me", "3", now())]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(s.purge().unwrap(), 2);
        assert_eq!(ids(&s.read(&a, "g@g.us", None, None, 9).unwrap()), ["3"]);
    }

    #[test]
    fn removing_an_account_leaves_no_text() {
        let (s, a) = store();
        let mut m = said(&a, "g@g.us", "me", "1", now());
        m.text = "zanzibarsecret".into();
        s.add(vec![m]).unwrap();
        s.remove_account(&a).unwrap();
        for file in std::fs::read_dir(&s.home).unwrap().flatten().filter(|f| f.path().is_file()) {
            let data = std::fs::read(file.path()).unwrap();
            assert!(!data.windows(14).any(|w| w == b"zanzibarsecret"), "{:?}", file.path());
        }
        assert!(s.accounts().unwrap().is_empty());
    }
}
