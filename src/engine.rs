//! The connections to WhatsApp, one per account, without any window.
use crate::content::{self, Content, cut};
use crate::store::{Account, Message, Store, now, private_dir};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use whatsapp_rust::client::Client;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::media;
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::{Downloadable, MediaType};
use whatsapp_rust::wacore::proto_helpers::build_quote_context;
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::wacore::types::presence::ReceiptType;
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::{HookResult, InboundDurabilityHook};

/// How long an account that connects when asked stays connected afterwards.
const LINGER: Duration = Duration::from_secs(90);
/// How long it stays connected after linking, while the phone sends the history.
const FIRST: Duration = Duration::from_secs(600);
const CONNECT: Duration = Duration::from_secs(30);
/// Large enough for what people send each other, small enough for memory.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;

#[derive(Clone, Default, PartialEq, Debug)]
struct State {
    connected: bool,
    /// What WhatsApp held while we were away has arrived.
    caught_up: bool,
    ended: Option<String>,
}

struct Line {
    client: Arc<Client>,
    handle: Mutex<Option<BotHandle>>,
    state: watch::Receiver<State>,
    used: Mutex<Instant>,
    linking: bool,
}

/// What the user needs to link an account.
#[derive(Clone, Default)]
pub struct Linking {
    pub qr: String,
    pub code: String,
    pub until: i64,
    pub problem: String,
}

pub struct Engine {
    pub store: Arc<Store>,
    lines: tokio::sync::Mutex<HashMap<String, Arc<Line>>>,
    linking: Mutex<HashMap<String, Linking>>,
    arrived: mpsc::UnboundedSender<Vec<Message>>,
    arrivals: Mutex<Option<mpsc::UnboundedReceiver<Vec<Message>>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What to send.
#[derive(Clone, Default)]
pub struct Letter {
    pub account: String,
    pub chat: String,
    pub text: String,
    /// A copy of ours, so it is still what it was when the user saw it
    pub file: Option<PathBuf>,
    pub file_name: String,
    /// Id of the message it answers
    pub reply: String,
}

impl Engine {
    pub fn new(store: Arc<Store>) -> Arc<Self> {
        let (arrived, arrivals) = mpsc::unbounded_channel();
        Arc::new(Self { store, lines: Default::default(), linking: Default::default(), arrived, arrivals: Mutex::new(Some(arrivals)) })
    }

    /// New messages, once they are stored. There is one listener.
    pub fn arrivals(&self) -> Option<mpsc::UnboundedReceiver<Vec<Message>>> {
        lock(&self.arrivals).take()
    }

    /// Connects the accounts that are always on, and tidies up now and then.
    pub fn start(self: &Arc<Self>) {
        let engine = self.clone();
        tokio::spawn(async move {
            let mut round = 0u32;
            loop {
                if round.is_multiple_of(240) {
                    let store = engine.store.clone();
                    let _ = tokio::task::spawn_blocking(move || store.purge()).await;
                }
                engine.tend().await;
                round = round.wrapping_add(1);
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
    }

    pub async fn tend(self: &Arc<Self>) {
        for account in self.store.accounts().unwrap_or_default() {
            let line = self.lines.lock().await.get(&account.id).cloned();
            match line {
                Some(line) if line.state.borrow().ended.is_some() => self.close(&account.id).await,
                Some(line) if account.linked => {
                    let idle = lock(&line.used).elapsed() > if line.linking { FIRST } else { LINGER };
                    if (account.background == "off" && (idle || !line.linking)) || (account.background == "asked" && idle) {
                        self.close(&account.id).await;
                    }
                }
                None if account.linked && account.background == "always" => {
                    let _ = self.open(&account, None, false).await;
                }
                _ => {}
            }
        }
    }

    pub async fn stop(&self) {
        let lines: Vec<_> = self.lines.lock().await.drain().collect();
        for (_, line) in lines {
            shut(&line).await;
        }
    }

    pub async fn close(&self, account: &str) {
        let line = self.lines.lock().await.remove(account);
        if let Some(line) = line {
            shut(&line).await;
            self.store.changed();
        }
    }

    pub async fn connected(&self, account: &str) -> bool {
        self.lines.lock().await.get(account).is_some_and(|l| l.state.borrow().connected)
    }

    /// Keeps a connection open that somebody is still waiting on.
    pub async fn touch(&self, account: &str) {
        if let Some(line) = self.lines.lock().await.get(account) {
            *lock(&line.used) = Instant::now();
        }
    }

    fn session(&self, account: &str) -> PathBuf {
        self.store.home.join("accounts").join(account)
    }

    async fn open(self: &Arc<Self>, account: &Account, phone: Option<String>, linking: bool) -> Result<Arc<Line>> {
        let mut lines = self.lines.lock().await;
        if let Some(line) = lines.get(&account.id).filter(|l| l.state.borrow().ended.is_none()) {
            return Ok(line.clone());
        }
        if let Some(old) = lines.remove(&account.id) {
            shut(&old).await;
        }
        let folder = self.session(&account.id);
        private_dir(&folder)?;
        let path = folder.join("session.db");
        let backend = SqliteStore::open(path.to_str().context("the data folder has an unusual name")?).await.map_err(|e| anyhow!("can't open the sign-in: {e}"))?;
        let (tell, state) = watch::channel(State::default());
        let inbox = Inbox { store: self.store.clone(), account: account.id.clone(), arrived: self.arrived.clone() };
        let (queue, events) = std::sync::mpsc::channel::<Arc<Event>>();
        let ears = Ears { engine: Arc::downgrade(self), account: account.id.clone(), tell, queue: Mutex::new(queue) };
        let mut bot = Bot::builder()
            .with_backend(backend)
            .with_event_handler(ears)
            .with_inbound_durability_hook(inbox.clone())
            // Never shown as online: that would also stop the phone's notifications.
            .with_presence_policy(whatsapp_rust::PresencePolicy::Manual)
            // This is what the phone shows under Linked devices.
            .with_device_props(DevicePropsOverride::new().with_os("KDCode (unofficial)"));
        if let Some(phone_number) = phone {
            bot = bot.with_pair_code(PairCodeOptions { phone_number, ..PairCodeOptions::default() });
        }
        let bot = bot.build().await.map_err(|e| anyhow!("can't start the connection: {e}"))?;
        let handle = bot.spawn();
        let client = handle.client();
        // Lists and history can be large, so they are stored away from the
        // connection, in the order they came.
        let worker = client.clone();
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            for event in events {
                if let Err(e) = keep(&inbox, &worker, &runtime, &event) {
                    eprintln!("couldn't store an update: {e}");
                }
            }
        });
        let line = Arc::new(Line { client, handle: Mutex::new(Some(handle)), state, used: Mutex::new(Instant::now()), linking });
        lines.insert(account.id.clone(), line.clone());
        Ok(line)
    }

    /// A connection that has caught up. Connects first where that is needed.
    pub async fn ready(self: &Arc<Self>, account: &Account) -> Result<Arc<Client>> {
        if !account.linked {
            bail!("{} isn't linked to WhatsApp. The user can link it in KDCode under Settings > Extensions > WhatsApp.", account.label);
        }
        if account.background == "off" {
            bail!("The background connection of {} is off, so only stored messages are here. The user can switch it on in the extension's settings.", account.label);
        }
        let line = self.open(account, None, false).await?;
        *lock(&line.used) = Instant::now();
        let mut state = line.state.clone();
        let up = match tokio::time::timeout(CONNECT, state.wait_for(|s| s.connected || s.ended.is_some())).await {
            Ok(Ok(s)) => Some(s.ended.clone()),
            _ => None,
        };
        match up {
            Some(None) => {}
            Some(Some(problem)) => bail!("{}: {problem}", account.label),
            None => bail!("{} couldn't connect to WhatsApp within {} seconds. Is this computer online?", account.label, CONNECT.as_secs()),
        }
        // Without word that all has arrived, go on with what is here.
        let _ = tokio::time::timeout(Duration::from_secs(12), state.wait_for(|s| s.caught_up || s.ended.is_some())).await;
        *lock(&line.used) = Instant::now();
        Ok(line.client.clone())
    }

    // ── Linking ───────────────────────────────────────────────────
    pub async fn link(self: &Arc<Self>, account: &str, phone: Option<String>) -> Result<()> {
        let account = self.store.account(account)?;
        if account.linked {
            bail!("{} is linked already", account.label);
        }
        self.close(&account.id).await;
        // What is left of an attempt before can't be used again.
        let _ = std::fs::remove_dir_all(self.session(&account.id));
        lock(&self.linking).insert(account.id.clone(), Linking::default());
        self.store.set_problem(&account.id, "")?;
        self.open(&account, phone, true).await?;
        Ok(())
    }
    pub fn linking(&self, account: &str) -> Option<Linking> {
        lock(&self.linking).get(account).cloned()
    }
    pub async fn cancel_link(&self, account: &str) {
        lock(&self.linking).remove(account);
        self.close(account).await;
    }

    /// Signs out at WhatsApp, if it can be reached, and deletes everything here.
    pub async fn remove(self: &Arc<Self>, account: &str) -> Result<bool> {
        let a = self.store.account(account)?;
        let mut signed_out = !a.linked;
        if a.linked
            && let Ok(client) = self.ready(&Account { background: "asked".into(), ..a.clone() }).await
        {
            signed_out = tokio::time::timeout(Duration::from_secs(10), client.logout()).await.is_ok();
        }
        self.close(account).await;
        lock(&self.linking).remove(account);
        self.store.remove_account(account)?;
        let _ = std::fs::remove_dir_all(self.session(account));
        let _ = std::fs::remove_dir_all(self.store.home.join("media").join(account));
        Ok(signed_out)
    }

    // ── Doing things ──────────────────────────────────────────────
    pub async fn deliver(self: &Arc<Self>, letter: &Letter) -> Result<Message, Failure> {
        let before = |e: anyhow::Error| Failure { maybe_sent: false, text: e.to_string() };
        let account = self.store.account(&letter.account).map_err(before)?;
        let client = self.ready(&account).await.map_err(before)?;
        let message = self.compose(&client, letter).await.map_err(before)?;
        let to: Jid = letter.chat.parse().map_err(|_| before(anyhow!("{} isn't an address", letter.chat)))?;
        let vanish = self.store.chat(&account.id, &letter.chat).ok().flatten().map_or(0, |c| c.vanish);
        let mut options = SendOptions::default();
        if vanish > 0 {
            options = options.with_ephemeral_expiration(vanish as u32);
        }
        // From here on it may have left, whatever we hear.
        let sent = client
            .send(SendRequest::new(&to, message).with_options(options))
            .await
            .map_err(|e| Failure { maybe_sent: true, text: e.to_string() })?;
        let mut row = Message {
            account: account.id.clone(),
            chat: letter.chat.clone(),
            id: sent.message_id.to_string(),
            sender: "me".into(),
            from_me: true,
            ts: now(),
            live: true,
            gone_at: if vanish > 0 { now() + vanish } else { 0 },
            raw: sent.message.encode_to_vec(),
            ..Message::default()
        };
        if let Content::Said(said) = content::read(&sent.message) {
            fill(&mut row, said);
        }
        if let Err(e) = self.store.add(vec![row.clone()]) {
            eprintln!("sent, but not stored: {e}");
        }
        Ok(row)
    }

    async fn compose(&self, client: &Arc<Client>, letter: &Letter) -> Result<wa::Message> {
        let quote = if letter.reply.is_empty() {
            None
        } else {
            let m = self.store.find(&letter.account, &letter.chat, &letter.reply)?.context("The message to answer isn't here")?;
            if m.raw.is_empty() {
                bail!("That message can't be answered with a quote, because it was deleted");
            }
            let by = if m.from_me { client.pn().context("not signed in")?.to_non_ad_string() } else { m.sent_by.clone() };
            Some(build_quote_context(m.id.clone(), by, &wa::Message::decode_from_slice(&m.raw)?))
        };
        let Some(path) = &letter.file else {
            return Ok(match quote {
                Some(quote) => wa::Message::text_with_context(&letter.text, quote),
                None => wa::Message::text(&letter.text),
            });
        };
        let data = tokio::fs::read(path).await.context("can't read the file to send")?;
        let (kind, mime) = file_kind(&letter.file_name);
        let upload = client.upload(data, kind, Default::default()).await.map_err(|e| anyhow!("the file couldn't be uploaded: {e}"))?;
        let caption = Some(letter.text.clone()).filter(|t| !t.is_empty());
        let context = quote.map(Box::new);
        Ok(match kind {
            MediaType::Image => {
                let mut o = media::ImageOptions::default();
                (o.caption, o.mimetype, o.context_info) = (caption, Some(mime.into()), context);
                media::image_message(upload, o)
            }
            MediaType::Video => {
                let mut o = media::VideoOptions::default();
                (o.caption, o.mimetype, o.context_info) = (caption, Some(mime.into()), context);
                media::video_message(upload, o)
            }
            MediaType::Audio => {
                let mut o = media::AudioOptions::default();
                (o.mimetype, o.ptt, o.context_info) = (Some(mime.into()), Some(mime.starts_with("audio/ogg")), context);
                media::audio_message(upload, o)
            }
            _ => {
                let mut o = media::DocumentOptions::default();
                (o.caption, o.mimetype, o.file_name, o.context_info) = (caption, Some(mime.into()), Some(letter.file_name.clone()), context);
                media::document_message(upload, o)
            }
        })
    }

    pub async fn react(self: &Arc<Self>, account: &Account, m: &Message, emoji: &str) -> Result<()> {
        let client = self.ready(account).await?;
        let chat: Jid = m.sent_to.parse().map_err(|_| anyhow!("that message has no address"))?;
        let sender: Jid = if m.from_me { client.pn().context("not signed in")? } else { m.sent_by.parse().map_err(|_| anyhow!("that message has no sender"))? };
        let target = MessageRef::new(&chat, MessageId::new(m.id.as_str())?, Some(&sender), m.from_me)?;
        client.send_reaction(&target, emoji).await.map_err(|e| anyhow!("the reaction wasn't sent: {e}"))?;
        self.store.react(&account.id, &m.chat, "me", &m.id, emoji)
    }

    pub async fn mark(self: &Arc<Self>, account: &Account, chat: &str, what: &str) -> Result<()> {
        let client = self.ready(account).await?;
        let jid: Jid = chat.parse().map_err(|_| anyhow!("{chat} isn't an address"))?;
        let actions = client.chat_actions();
        let (done, column, value) = match what {
            "read" => (actions.mark_chat_as_read(&jid, true, None).await, "unread", 0),
            "unread" => (actions.mark_chat_as_read(&jid, false, None).await, "unread", 1),
            "archive" => (actions.archive_chat(&jid, None).await, "archived", 1),
            "unarchive" => (actions.unarchive_chat(&jid, None).await, "archived", 0),
            "pin" => (actions.pin_chat(&jid).await, "pinned", 1),
            "unpin" => (actions.unpin_chat(&jid).await, "pinned", 0),
            "mute" => (actions.mute_chat(&jid).await, "muted_until", i64::MAX),
            "unmute" => (actions.unmute_chat(&jid).await, "muted_until", 0),
            _ => bail!("“{what}” isn't something a chat can be marked as"),
        };
        done.map_err(|e| anyhow!("WhatsApp didn't take that: {e}"))?;
        self.store.mark(&account.id, chat, column, value)
    }

    /// Downloads a picture or file, once, and says where it is.
    pub async fn media(self: &Arc<Self>, account: &Account, m: &Message) -> Result<PathBuf> {
        if m.mime.is_empty() || m.raw.is_empty() {
            bail!("That message has no file");
        }
        let folder = self.store.home.join("media").join(&account.id);
        private_dir(&folder)?;
        // Named after its place in the database, never after what a sender chose.
        let path = folder.join(format!("{}.{}", m.seq, extension(&m.mime, &m.file)));
        if path.exists() {
            return Ok(path);
        }
        if m.size as u64 > MAX_FILE {
            bail!("That file is {} MB, more than the {} MB this extension handles", m.size / 1_048_576, MAX_FILE / 1_048_576);
        }
        let client = self.ready(account).await?;
        let message = wa::Message::decode_from_slice(&m.raw)?;
        let base = message.get_base_message();
        let file: &dyn Downloadable = if let Some(x) = base.image_message.as_option() {
            x
        } else if let Some(x) = base.video_message.as_option().or(base.ptv_message.as_option()) {
            x
        } else if let Some(x) = base.audio_message.as_option() {
            x
        } else if let Some(x) = base.document_message.as_option() {
            x
        } else if let Some(x) = base.sticker_message.as_option() {
            x
        } else {
            bail!("That message has no file")
        };
        let data = client
            .download(file, DownloadLimits::new(MAX_FILE + 4096, MAX_FILE))
            .await
            .map_err(|e| anyhow!("WhatsApp didn't give the file, it may be too old: {e}"))?;
        write_private(&path, &data)?;
        Ok(path)
    }
}

pub struct Failure {
    /// Trying again could send it twice.
    pub maybe_sent: bool,
    pub text: String,
}

pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(data)?;
    Ok(())
}

async fn shut(line: &Line) {
    let handle = lock(&line.handle).take();
    if let Some(handle) = handle {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.shutdown()).await;
    }
}

fn file_kind(name: &str) -> (MediaType, &'static str) {
    let ending = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ending.as_str() {
        "jpg" | "jpeg" => (MediaType::Image, "image/jpeg"),
        "png" => (MediaType::Image, "image/png"),
        "mp4" | "m4v" => (MediaType::Video, "video/mp4"),
        "ogg" | "opus" => (MediaType::Audio, "audio/ogg; codecs=opus"),
        "mp3" => (MediaType::Audio, "audio/mpeg"),
        "m4a" => (MediaType::Audio, "audio/mp4"),
        "pdf" => (MediaType::Document, "application/pdf"),
        "txt" | "md" | "log" => (MediaType::Document, "text/plain"),
        "csv" => (MediaType::Document, "text/csv"),
        "zip" => (MediaType::Document, "application/zip"),
        "docx" => (MediaType::Document, "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xlsx" => (MediaType::Document, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        _ => (MediaType::Document, "application/octet-stream"),
    }
}

fn extension(mime: &str, name: &str) -> String {
    let known = match mime.split(';').next().unwrap_or("").trim() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "application/pdf" => "pdf",
        _ => "",
    };
    if !known.is_empty() {
        return known.into();
    }
    // Letters and digits only: the name is someone else's.
    match name.rsplit_once('.') {
        Some((_, e)) if (1..=8).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()) => e.to_ascii_lowercase(),
        _ => "bin".into(),
    }
}

fn fill(row: &mut Message, said: content::Said) {
    row.kind = said.kind.into();
    row.text = said.text;
    row.file = said.file;
    row.mime = said.mime;
    row.size = said.size;
    row.quote = said.quote;
    if row.kind == "view-once" {
        row.raw = Vec::new();
    }
}

// ── What comes in ─────────────────────────────────────────────────
/// Stores messages before WhatsApp hears that we have them, so none is lost.
#[derive(Clone)]
struct Inbox {
    store: Arc<Store>,
    account: String,
    arrived: mpsc::UnboundedSender<Vec<Message>>,
}

/// Statuses and channels are not messages to the user.
fn is_chat(jid: &Jid) -> bool {
    !(jid.is_newsletter() || jid.is_status_broadcast() || jid.is_broadcast_list())
}

fn pair(a: &Jid, b: &Jid) -> Option<(String, String)> {
    match (a.is_lid(), b.is_pn(), b.is_lid(), a.is_pn()) {
        (true, true, ..) => Some((a.to_non_ad_string(), b.to_non_ad_string())),
        (_, _, true, true) => Some((b.to_non_ad_string(), a.to_non_ad_string())),
        _ => None,
    }
}

impl Inbox {
    async fn take(&self, client: &Arc<Client>, batch: &[InboundMessage]) -> Result<()> {
        let mut pairs = Vec::new();
        for m in batch {
            let s = &m.info.source;
            pairs.extend(s.sender_alt.as_ref().and_then(|alt| pair(&s.sender, alt)));
            if s.is_from_me && !s.is_group {
                pairs.extend(s.recipient_alt.as_ref().and_then(|alt| pair(&s.chat, alt)));
            }
            if s.chat.is_lid()
                && let Ok(Some(entry)) = client.get_lid_pn_entry(&s.chat).await
            {
                pairs.extend(pair(&Jid::lid(&*entry.lid), &Jid::pn(&*entry.phone_number)));
            }
        }
        let (inbox, batch) = (self.clone(), batch.to_vec());
        tokio::task::spawn_blocking(move || inbox.store_batch(&pairs, &batch)).await?
    }

    fn store_batch(&self, pairs: &[(String, String)], batch: &[InboundMessage]) -> Result<()> {
        let (store, account) = (&self.store, self.account.as_str());
        store.same_person(account, pairs)?;
        let mut fresh = Vec::new();
        for m in batch {
            let s = &m.info.source;
            if !is_chat(&s.chat) {
                continue;
            }
            let chat = s.chat.to_non_ad_string();
            let sender = if s.is_from_me { "me".to_string() } else { s.sender.to_non_ad_string() };
            if !s.is_from_me && !m.info.push_name.is_empty() {
                store.name_people(account, &[(sender.clone(), None, Some(cut(&m.info.push_name, 60)))])?;
            }
            if let Some(p) = m.message.get_base_message().protocol_message.as_option()
                && let Some(seconds) = p.ephemeral_expiration
            {
                store.mark(account, &chat, "vanish", seconds.into())?;
            }
            match content::read(&m.message) {
                Content::Said(said) => {
                    let vanish = i64::from(m.ephemeral_expiration.or(m.message.get_ephemeral_expiration()).unwrap_or(0));
                    let ts = m.info.timestamp.as_secs();
                    let mut row = Message {
                        account: account.into(),
                        chat: chat.clone(),
                        id: m.info.id.to_string(),
                        sender,
                        from_me: s.is_from_me,
                        ts,
                        live: true,
                        gone_at: if vanish > 0 { ts + vanish } else { 0 },
                        raw: m.message.encode_to_vec(),
                        ..Message::default()
                    };
                    fill(&mut row, said);
                    fresh.extend(store.add(vec![row])?);
                    store.mark(account, &chat, "vanish", vanish)?;
                }
                Content::Edit { id, text } => store.edit(account, &chat, &sender, &id, &text)?,
                Content::Delete { id } => store.delete(account, &chat, &sender, &id)?,
                Content::Reaction { id, emoji } => store.react(account, &chat, &sender, &id, &cut(&emoji, 16))?,
                Content::Nothing => {}
            }
        }
        self.announce(&fresh);
        let _ = self.arrived.send(fresh);
        Ok(())
    }

    fn announce(&self, fresh: &[Message]) {
        let Ok(account) = self.store.account(&self.account) else { return };
        if account.notify == "off" {
            return;
        }
        let mut who: Vec<String> = Vec::new();
        for m in fresh.iter().filter(|m| !m.from_me && now() - m.ts < 86_400) {
            let Ok(Some(chat)) = self.store.chat(&m.account, &m.chat) else { continue };
            if chat.hidden || chat.archived || chat.muted_until > now() || (account.notify == "direct" && chat.is_group()) {
                continue;
            }
            if !who.contains(&chat.name) {
                who.push(chat.name);
            }
        }
        if !who.is_empty() {
            // Who, but not what: others may see the screen.
            let more = if who.len() > 3 { format!(" and {} more", who.len() - 3) } else { String::new() };
            notify(&format!("WhatsApp, {}", account.label), &format!("New from {}{more}", who[..who.len().min(3)].join(", ")));
        }
    }
}

#[async_trait::async_trait]
impl InboundDurabilityHook for Inbox {
    async fn on_messages(&self, client: Arc<Client>, batch: &[InboundMessage]) -> HookResult<()> {
        self.take(&client, batch).await.map_err(|e| {
            eprintln!("couldn't store messages, WhatsApp will send them again: {e}");
            e.into()
        })
    }
}

pub fn notify(title: &str, text: &str) {
    // The words are arguments, not part of the script.
    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run", title, text])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(not(target_os = "macos"))]
    let child = std::process::Command::new("notify-send")
        .args(["--app-name=KDCode", "--", title, text])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || child.wait());
    }
}

/// Hears how the connection is doing. Runs on the connection itself, so
/// anything slow is handed on.
struct Ears {
    engine: std::sync::Weak<Engine>,
    account: String,
    tell: watch::Sender<State>,
    queue: Mutex<std::sync::mpsc::Sender<Arc<Event>>>,
}

impl EventHandler for Ears {
    fn handle_event(&self, event: Arc<Event>) {
        let Some(engine) = self.engine.upgrade() else { return };
        let (store, id) = (&engine.store, self.account.as_str());
        let end = |text: &str| {
            self.tell.send_modify(|s| *s = State { ended: Some(text.into()), ..State::default() });
        };
        let linking = |change: &dyn Fn(&mut Linking)| {
            if let Some(l) = lock(&engine.linking).get_mut(id) {
                change(l);
            }
            store.changed();
        };
        match &*event {
            Event::Connected(_) => {
                self.tell.send_modify(|s| (s.connected, s.ended) = (true, None));
                let _ = lock(&self.queue).send(event.clone());
                store.changed();
            }
            Event::Disconnected(_) => {
                self.tell.send_modify(|s| (s.connected, s.caught_up) = (false, false));
                store.changed();
            }
            Event::OfflineSyncCompleted(_) | Event::OfflineSyncInterrupted(_) => self.tell.send_modify(|s| s.caught_up = true),
            Event::PairingQrCode(q) => linking(&|l| (l.qr, l.until) = (q.code.clone(), now() + q.timeout.as_secs() as i64)),
            Event::PairingCode(c) => linking(&|l| (l.code, l.until) = (c.code.clone(), now() + c.timeout.as_secs() as i64)),
            Event::PairingCodeError(_) => {
                linking(&|l| l.problem = "WhatsApp didn't give a code for that number. Check it, or scan the QR code instead.".into());
            }
            Event::PairingQrCodesExhausted(_) => {
                linking(&|l| *l = Linking { problem: "The code ran out. Start again when the phone is at hand.".into(), ..Linking::default() });
                end("The code ran out");
            }
            Event::PairError(e) => {
                let text = format!("Linking failed: {}", e.error);
                linking(&|l| *l = Linking { problem: text.clone(), ..Linking::default() });
                end(&text);
            }
            Event::PairPasskeyRequest(_) | Event::PairPasskeyError(_) => {
                const TEXT: &str = "WhatsApp wants this number confirmed with a passkey. This beta can't do that yet, so the number can't be linked here.";
                linking(&|l| *l = Linking { problem: TEXT.into(), ..Linking::default() });
                end(TEXT);
            }
            Event::LoggedOut(_) => {
                const TEXT: &str = "WhatsApp signed this device out. Link it again to go on. If you didn't remove it on the phone, WhatsApp may have, so think twice before linking again.";
                lock(&engine.linking).remove(id);
                let _ = store.set_unlinked(id, TEXT);
                end(TEXT);
            }
            Event::TemporaryBan(b) => {
                let text = format!(
                    "WhatsApp has temporarily banned this number, for about {} hours. The background connection is switched off. Don't switch it on again before the ban is over.",
                    b.expire.as_secs().div_ceil(3600)
                );
                let _ = store.set(id, "background", "off");
                let _ = store.set_problem(id, &text);
                end(&text);
            }
            Event::ClientOutdated(_) => {
                const TEXT: &str = "WhatsApp no longer accepts this version of the extension. Update it.";
                let _ = store.set_problem(id, TEXT);
                end(TEXT);
            }
            Event::StreamReplaced(_) => end("Another program took over this connection"),
            Event::Messages(batch) if batch.hook_committed => {}
            Event::Messages(_)
            | Event::HistorySync(_)
            | Event::ContactUpdate(_)
            | Event::MarkChatAsReadUpdate(_)
            | Event::ArchiveUpdate(_)
            | Event::PinUpdate(_)
            | Event::MuteUpdate(_)
            | Event::DeleteMessageForMeUpdate(_)
            | Event::ClearChatUpdate(_)
            | Event::DeleteChatUpdate(_)
            | Event::GroupUpdate(_)
            | Event::Receipt(_) => {
                let _ = lock(&self.queue).send(event.clone());
            }
            _ => {}
        }
    }
}

/// Stores what isn't a new message: names, history, what was read elsewhere.
fn keep(inbox: &Inbox, client: &Arc<Client>, runtime: &tokio::runtime::Handle, event: &Event) -> Result<()> {
    let (store, account) = (&inbox.store, inbox.account.as_str());
    let text = |jid: &Jid| jid.to_non_ad_string();
    match event {
        Event::Connected(_) => {
            if let Some(me) = client.pn() {
                store.set_linked(account, &format!("+{}", me.user))?;
            }
            runtime.block_on(groups(store, account, client))
        }
        Event::GroupUpdate(_) => runtime.block_on(groups(store, account, client)),
        Event::Messages(batch) => runtime.block_on(inbox.take(client, &batch.messages)),
        Event::HistorySync(history) => {
            let mut stream = history.stream();
            while let Some(chat) = stream.next_conversation()? {
                past(store, account, chat)?;
            }
            let rest = stream.remainder()?;
            let pairs: Vec<_> = rest.phone_number_to_lid_mappings.iter().filter_map(|m| Some((m.lid_jid.clone()?, m.pn_jid.clone()?))).collect();
            store.same_person(account, &pairs)?;
            let names: Vec<_> = rest.pushnames.iter().filter_map(|p| Some((p.id.clone()?, None, Some(cut(p.pushname.as_deref()?, 60))))).collect();
            store.name_people(account, &names)
        }
        Event::ContactUpdate(c) => {
            let name = c.action.full_name.clone().or(c.action.first_name.clone()).filter(|n| !n.is_empty());
            store.name_people(account, &[(text(&c.jid), Some(name.unwrap_or_default()), None)])
        }
        Event::MarkChatAsReadUpdate(u) if u.action.read == Some(true) => store.mark(account, &text(&u.jid), "unread", 0),
        Event::ArchiveUpdate(u) => store.mark(account, &text(&u.jid), "archived", u.action.archived.unwrap_or(false).into()),
        Event::PinUpdate(u) => store.mark(account, &text(&u.jid), "pinned", u.action.pinned.unwrap_or(false).into()),
        Event::MuteUpdate(u) => {
            let until = if u.action.muted == Some(true) { seconds(u.action.mute_end_timestamp.unwrap_or(-1)) } else { 0 };
            store.mark(account, &text(&u.jid), "muted_until", until)
        }
        Event::DeleteMessageForMeUpdate(u) => store.forget_message(account, &text(&u.chat_jid), &u.message_id),
        // Which starred messages the phone keeps isn't known here, so they go too.
        Event::ClearChatUpdate(u) => match covered(u.action.message_range.as_option(), u.action_timestamp.map(|t| t.as_secs()), u.from_full_sync) {
            Some((until, ids)) => store.empty_chat(account, &text(&u.jid), until, &ids, false),
            None => Ok(()),
        },
        Event::DeleteChatUpdate(u) => match covered(u.action.message_range.as_option(), u.action_timestamp.map(|t| t.as_secs()), u.from_full_sync) {
            Some((until, ids)) => store.empty_chat(account, &text(&u.jid), until, &ids, true),
            None => Ok(()),
        },
        // Read on the phone or in another window.
        Event::Receipt(r) if r.r#type == ReceiptType::ReadSelf && is_chat(&r.source.chat) => store.mark(account, &text(&r.source.chat), "unread", 0),
        _ => Ok(()),
    }
}

/// Which messages went with a chat: all up to a time, and some by name. Without
/// a range it is when the chat was emptied; an old event that doesn't say
/// either is left out, since it could take newer messages with it.
fn covered(range: Option<&wa::sync_action_value::SyncActionMessageRange>, emptied: Option<i64>, old: bool) -> Option<(i64, Vec<String>)> {
    let ids = range.iter().flat_map(|r| &r.messages).filter_map(|m| m.key.as_option()?.id.clone()).collect();
    let last = range.and_then(|r| r.last_message_timestamp).filter(|t| *t > 0).map(seconds);
    Some((last.or(emptied).or_else(|| (!old).then(now))?, ids))
}

/// WhatsApp gives some times in milliseconds, and -1 for “always”.
fn seconds(time: i64) -> i64 {
    match time {
        t if t < 0 => i64::MAX,
        t if t > 100_000_000_000 => t / 1000,
        t => t,
    }
}

async fn groups(store: &Store, account: &str, client: &Arc<Client>) -> Result<()> {
    match client.groups().list_participating().await {
        Ok(groups) => {
            for group in groups {
                if let Some(name) = group.subject.as_deref().filter(|n| !n.is_empty()) {
                    store.name_chat(account, &group.id.to_non_ad_string(), &cut(name, 100))?;
                }
            }
        }
        Err(e) => eprintln!("couldn't get the groups' names: {e}"),
    }
    Ok(())
}

/// A chat from the history the phone sends after linking.
fn past(store: &Store, account: &str, chat: wa::Conversation) -> Result<()> {
    let Ok(jid) = chat.id.parse::<Jid>() else { return Ok(()) };
    if !is_chat(&jid) {
        return Ok(());
    }
    let id = jid.to_non_ad_string();
    let mut pairs = Vec::new();
    pairs.extend(chat.pn_jid.as_ref().filter(|_| jid.is_lid()).map(|pn| (id.clone(), pn.clone())));
    pairs.extend(chat.lid_jid.as_ref().filter(|_| jid.is_pn()).map(|lid| (lid.clone(), id.clone())));
    store.same_person(account, &pairs)?;
    let mut rows = Vec::new();
    let mut names = Vec::new();
    for past in &chat.messages {
        let Some(m) = past.message.as_option() else { continue };
        let (Some(key), Some(message)) = (m.key.as_option(), m.message.as_option()) else { continue };
        let from_me = key.from_me.unwrap_or(false);
        let sender = if from_me {
            "me".to_string()
        } else {
            let by = m.participant.as_ref().or(key.participant.as_ref()).unwrap_or(&chat.id);
            by.parse::<Jid>().map(|j| j.to_non_ad_string()).unwrap_or_else(|_| by.clone())
        };
        if let Some(name) = m.push_name.as_deref().filter(|n| !from_me && !n.is_empty()) {
            names.push((sender.clone(), None, Some(cut(name, 60))));
        }
        let (Content::Said(said), Some(message_id)) = (content::read(message), key.id.clone()) else { continue };
        let ts = m.message_timestamp.unwrap_or(0) as i64;
        let vanish = i64::from(m.ephemeral_duration.unwrap_or(0));
        let mut row = Message {
            account: account.into(),
            chat: id.clone(),
            id: message_id,
            sender,
            from_me,
            ts,
            gone_at: if vanish > 0 { m.ephemeral_start_timestamp.map_or(ts, |t| t as i64) + vanish } else { 0 },
            raw: message.encode_to_vec(),
            ..Message::default()
        };
        fill(&mut row, said);
        rows.push(row);
    }
    // Newest first in what the phone sends, oldest first here.
    rows.sort_by_key(|m| m.ts);
    let keep = store.account(account)?.keep_days;
    if keep > 0 {
        rows.retain(|m| m.ts >= now() - keep * 86_400);
    }
    store.add(rows)?;
    store.name_people(account, &names)?;
    if jid.is_group()
        && let Some(name) = chat.name.as_deref().filter(|n| !n.is_empty())
    {
        store.name_chat(account, &id, &cut(name, 100))?;
    }
    let last = chat.conversation_timestamp.or(chat.last_msg_timestamp).unwrap_or(0) as i64;
    for (column, value) in [
        ("unread", i64::from(chat.unread_count.unwrap_or(0))),
        ("archived", chat.archived.unwrap_or(false).into()),
        ("pinned", i64::from(chat.pinned.unwrap_or(0) > 0)),
        ("muted_until", seconds(chat.mute_end_time.unwrap_or(0) as i64)),
        ("vanish", i64::from(chat.ephemeral_expiration.unwrap_or(0))),
    ] {
        store.mark(account, &id, column, value)?;
    }
    if last > 0 && store.chat(account, &id)?.is_some_and(|c| c.last_ts < last) {
        store.mark(account, &id, "last_ts", last)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wa::sync_action_value::{SyncActionMessage, SyncActionMessageRange};

    #[test]
    fn an_emptied_chat_says_what_went() {
        let (mut key, mut named, mut range) = (wa::MessageKey::default(), SyncActionMessage::default(), SyncActionMessageRange::default());
        key.id = Some("A".into());
        named.key = key.into();
        range.last_message_timestamp = Some(1_700_000_000);
        range.messages.push(named);
        assert_eq!(covered(Some(&range), Some(5), true), Some((1_700_000_000, vec!["A".to_string()])));
        assert_eq!(covered(None, Some(5), true), Some((5, vec![])));
        assert_eq!(covered(None, None, true), None);
        assert!(covered(None, None, false).is_some_and(|(until, _)| until >= now() - 1));
    }
}
