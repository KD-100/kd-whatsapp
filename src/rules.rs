//! Rules: when a message like this comes in, answer it, forward it or tell me.
//! The user makes them on the extension's page, agents with their tools. Only
//! the user switches rules on for an account and says where forwards may go.
use crate::content::cut;
use crate::engine::{Letter, notify, write_private};
use crate::store::{Account, Message, Target, now};
use crate::tools::{App, By, inline, quoted, text};
use anyhow::{Context, Result, anyhow, bail};
use jiff::civil::Time;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// The version of the warning about automatic replies on the page.
pub const TERMS: i64 = 1;
/// Time for the user to answer first, or to stop a reply.
const WAIT: Duration = if cfg!(test) { Duration::from_millis(400) } else { Duration::from_secs(30) };
/// Older messages, such as those from while the computer slept, get no reply.
const FRESH: i64 = 300;
/// Forwards and notifications are still of use later.
const USEFUL: i64 = 12 * 3600;
/// Whoever the user wrote with this recently gets no reply.
const TALKING: i64 = 600;
const PER_DAY: i64 = 30;
const FORWARDS_PER_DAY: i64 = 200;
const MAX_REPLY: usize = 1000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rule {
    pub id: i64,
    pub account: String,
    pub on: bool,
    pub name: String,
    /// contacts (direct chats with people in the address book) or chosen
    pub who: String,
    pub chats: Vec<String>,
    /// any, text, voice or media
    pub kind: String,
    /// any, words or regex
    pub find: String,
    pub pattern: String,
    /// away, hours, or always, which replies can't have
    pub when: String,
    pub from: String,
    pub to: String,
    /// reply, forward or notify
    pub action: String,
    pub text: String,
    /// Hours before the same chat gets another reply
    pub pause: i64,
    /// Id of the target a forward goes to
    pub forward_to: i64,
    pub by_agent: bool,
    /// Our copy of a picture or file that goes with a reply, or empty
    pub file: String,
    pub file_name: String,
}

/// A message on its way to another place.
pub struct Forward {
    rule: Rule,
    message: Message,
    target: Target,
    run: i64,
}

impl Rule {
    pub fn check(&self) -> Result<()> {
        let one_of = |what: &str, value: &str, all: &[&str]| if all.contains(&value) { Ok(()) } else { bail!("{what} can't be “{value}”") };
        one_of("Who", &self.who, &["contacts", "chosen"])?;
        one_of("The kind of message", &self.kind, &["any", "text", "voice", "media"])?;
        one_of("What to look for", &self.find, &["any", "words", "regex"])?;
        one_of("When", &self.when, &["away", "hours", "always"])?;
        one_of("What to do", &self.action, &["reply", "forward", "notify"])?;
        if self.name.trim().is_empty() || self.name.chars().count() > 60 {
            bail!("Give the rule a name of up to 60 letters");
        }
        if self.who == "chosen" && self.chats.is_empty() {
            bail!("Choose at least one chat");
        }
        self.finder()?;
        if self.when == "hours" && clock(&self.from)? == clock(&self.to)? {
            bail!("The hours need a different start and end");
        }
        if self.action == "forward" && self.forward_to == 0 {
            bail!("Say where to forward to");
        }
        if self.action == "reply" {
            if self.when == "always" {
                bail!("Replies need hours, or away");
            }
            if (self.text.trim().is_empty() && self.file.is_empty()) || self.text.chars().count() > MAX_REPLY {
                bail!("A reply needs a text of up to {MAX_REPLY} characters, or a picture");
            }
            if !(1..=168).contains(&self.pause) {
                bail!("The pause between replies is 1 hour to 7 days");
            }
        }
        Ok(())
    }

    fn finder(&self) -> Result<Option<regex::Regex>> {
        let pattern = match self.find.as_str() {
            "words" => {
                let words: Vec<_> = self.pattern.split(',').map(str::trim).filter(|w| !w.is_empty()).map(regex::escape).collect();
                if words.is_empty() {
                    bail!("Give at least one word to look for");
                }
                // Whole words, so “hi” isn't found in “this”.
                format!(r"(?i)(?:^|\W)(?:{})(?:\W|$)", words.join("|"))
            }
            "regex" if self.pattern.is_empty() => bail!("Give a pattern to look for"),
            "regex" => self.pattern.clone(),
            _ => return Ok(None),
        };
        Ok(Some(regex::Regex::new(&pattern).context("That pattern doesn't work")?))
    }

    fn active(&self, away: bool, at: Time) -> Result<bool> {
        Ok(match self.when.as_str() {
            "away" => away,
            "hours" => {
                let (from, to) = (clock(&self.from)?, clock(&self.to)?);
                if from < to { from <= at && at < to } else { at >= from || at < to }
            }
            _ => true,
        })
    }

    /// `chats` are the chosen ones under the addresses used now.
    fn fits(&self, m: &Message, contact: bool, chats: &[String]) -> Result<bool> {
        let who = if self.who == "contacts" { contact && !m.chat.ends_with("@g.us") } else { chats.contains(&m.chat) };
        let kind = match self.kind.as_str() {
            "text" => m.kind == "text",
            "voice" => m.kind == "voice",
            "media" => m.kind != "voice" && !m.mime.is_empty(),
            _ => true,
        };
        if !who || !kind {
            return Ok(false);
        }
        let Some(finder) = self.finder()? else { return Ok(true) };
        // “[picture]” is our word, not the sender's.
        let ours = m.kind != "text" && m.text.starts_with('[');
        Ok(!ours && finder.is_match(&m.text))
    }

    fn words(&self, name: Option<&str>) -> String {
        match name.and_then(|n| n.split_whitespace().next()) {
            Some(first) => self.text.replace("{name}", first),
            None => self.text.replace(" {name}", "").replace("{name}", ""),
        }
    }
}

fn clock(text: &str) -> Result<Time> {
    text.parse().map_err(|_| anyhow::anyhow!("Times should look like 22:00"))
}

fn time() -> Time {
    jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system()).time()
}

impl App {
    pub fn run_rules(self: &Arc<Self>) {
        let Some(mut arrived) = self.engine.arrivals() else { return };
        if let Err(e) = self.engine.store.settle_runs() {
            eprintln!("couldn't tidy up the rules' history: {e}");
        }
        if let Some(mut waiting) = self.forwarding.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let app = self.clone();
            // One at a time, so they arrive in order.
            tokio::spawn(async move {
                while let Some(f) = waiting.recv().await {
                    app.forward(f).await;
                }
            });
        }
        let app = self.clone();
        tokio::spawn(async move {
            while let Some(messages) = arrived.recv().await {
                for m in messages {
                    if let Err(e) = app.consider(&m) {
                        eprintln!("a rule didn't work: {e}");
                    }
                }
            }
        });
    }

    /// Called for one message after the other, so two in a row can't both get a
    /// reply.
    fn consider(self: &Arc<Self>, m: &Message) -> Result<()> {
        let store = &self.engine.store;
        let age = now() - m.ts;
        if m.from_me || !m.live || age > USEFUL {
            return Ok(());
        }
        // Between the user's own numbers, rules could go on forever.
        if store.accounts()?.iter().any(|a| m.sender.strip_suffix("@s.whatsapp.net").is_some_and(|n| n == a.phone.trim_start_matches('+'))) {
            return Ok(());
        }
        let auto = store.automation(&m.account)?;
        if auto.mode == "off" || store.account(&m.account)?.background != "always" {
            return Ok(());
        }
        let test = auto.mode == "test";
        let name = store.saved_name(&m.account, &m.sender)?;
        let mut answered = false;
        let mut places = Vec::new();
        for rule in store.rules(&m.account)?.into_iter().filter(|r| r.on) {
            let chats = rule.chats.iter().map(|c| store.canonical(&m.account, c)).collect::<Result<Vec<_>>>()?;
            if (rule.action == "reply" && (answered || age > FRESH)) || places.contains(&(rule.action == "forward", rule.forward_to)) || !rule.active(auto.away, time())? || !rule.fits(m, name.is_some(), &chats)? {
                continue;
            }
            if rule.action == "notify" {
                let Some(run) = store.claim(&rule, m)? else { continue };
                if !test {
                    let from = store.chat(&m.account, &m.chat)?.map(|c| c.name).unwrap_or_default();
                    notify(&format!("WhatsApp: {}", rule.name), &format!("New from {from}"));
                }
                store.finish_run(run, if test { "test" } else { "done" }, "")?;
                continue;
            }
            if rule.action == "forward" {
                places.push((true, rule.forward_to));
                let target = store.target(rule.forward_to)?;
                if target.kind == "whatsapp" && store.canonical(&m.account, &target.address)? == m.chat {
                    continue;
                }
                let full = store.runs_since(&m.account, "forward", now() - 86_400)? >= FORWARDS_PER_DAY;
                let Some(run) = store.claim(&rule, m)? else { continue };
                if full {
                    store.finish_run(run, "skipped", "The most forwards for one day were sent")?;
                } else if test {
                    store.finish_run(run, "test", "")?;
                } else {
                    let _ = self.forwards.send(Forward { rule, message: m.clone(), target, run });
                }
                continue;
            }
            answered = true;
            let held = if store.replied(&m.account, &m.chat, now() - rule.pause * 3600, test)? {
                Some("This chat had a reply not long ago")
            } else if store.runs_since(&m.account, "reply", now() - 86_400)? >= PER_DAY {
                Some("The most replies for one day were sent")
            } else if store.wrote(&m.account, &m.chat, m.ts - TALKING)? {
                Some("You wrote in this chat yourself")
            } else {
                None
            };
            let Some(run) = store.claim(&rule, m)? else { continue };
            if let Some(why) = held {
                store.finish_run(run, "skipped", why)?;
            } else if test {
                store.finish_run(run, "test", "")?;
            } else {
                let text = rule.words(name.as_deref());
                tokio::spawn(self.clone().answer(rule, m.clone(), text, run));
            }
        }
        Ok(())
    }

    async fn answer(self: Arc<Self>, rule: Rule, m: Message, text: String, run: i64) {
        let store = &self.engine.store;
        let to = store.chat(&m.account, &m.chat).ok().flatten().map(|c| c.name).unwrap_or_default();
        let mut letter = Letter { account: m.account.clone(), chat: m.chat.clone(), text, ..Letter::default() };
        let id = self.ticket();
        let ready = self.pace(&m.account).and_then(|()| {
            if !rule.file.is_empty() {
                // Sending uses up its file, and the rule needs it again.
                let copy = store.home.join("outbox").join(uuid::Uuid::new_v4().to_string());
                write_private(&copy, &std::fs::read(&rule.file).context("The rule's picture is gone")?)?;
                (letter.file, letter.file_name) = (Some(copy), rule.file_name.clone());
            }
            Ok(())
        });
        let result = match ready {
            Ok(()) => self.post_as(id, letter, &to, WAIT, By::Rule(&rule, &m)).await,
            Err(e) => Err(e),
        };
        let (state, why) = match result {
            Ok(_) => ("sent", String::new()),
            Err(e) => match self.outcome(id) {
                Some("unsure") => ("unsure", "Look on your phone whether it was sent".into()),
                Some("stopped") => match self.called_off(&rule, &m) {
                    Ok(Some(why)) => ("skipped", why.into()),
                    _ => ("stopped", String::new()),
                },
                _ => ("failed", e.to_string()),
            },
        };
        if let Err(e) = store.finish_run(run, state, &why) {
            eprintln!("couldn't note what a rule did: {e}");
        }
    }

    async fn forward(self: &Arc<Self>, f: Forward) {
        let (state, why) = match self.pass_on(&f).await {
            Ok(()) => ("sent", String::new()),
            Err((state, why)) => (state, why),
        };
        if let Err(e) = self.engine.store.finish_run(f.run, state, &why) {
            eprintln!("couldn't note what a rule did: {e}");
        }
    }

    async fn pass_on(self: &Arc<Self>, f: &Forward) -> Result<(), (&'static str, String)> {
        let (store, m) = (&self.engine.store, &f.message);
        let failed = |e: anyhow::Error| ("failed", e.to_string());
        if store.automation(&m.account).map_err(failed)?.mode != "on" || !store.rules(&m.account).map_err(failed)?.contains(&f.rule) {
            return Err(("skipped", "The rule was changed or switched off".into()));
        }
        let mut head = format!("From {}", inline(&store.person(&m.account, &m.sender).map_err(failed)?));
        if m.chat.ends_with("@g.us") {
            let group = store.chat(&m.account, &m.chat).ok().flatten().map(|c| c.name).unwrap_or_default();
            head += &format!(" in {}", inline(&group));
        }
        let words = cut(&format!("{head}: {}", m.text), 3900);
        if f.target.kind == "imessage" {
            return imessage(&f.target.address, &words).await;
        }
        let letter = Letter { account: m.account.clone(), chat: f.target.address.clone(), text: words, ..Letter::default() };
        let mut letters = Vec::new();
        match self.copy_of_file(m).await {
            // Sound can't have a text with it.
            Ok(Some((file, file_name))) if m.kind == "voice" || m.kind == "audio" => {
                letters.push(letter.clone());
                letters.push(Letter { text: String::new(), file: Some(file), file_name, ..letter });
            }
            Ok(Some((file, file_name))) => letters.push(Letter { file: Some(file), file_name, ..letter }),
            Ok(None) => letters.push(letter),
            Err(e) => letters.push(Letter { text: format!("{}\n(The file couldn't be forwarded: {e})", letter.text), ..letter }),
        }
        for letter in letters {
            let mut tries = 0;
            while let Err(e) = self.pace(&m.account) {
                tries += 1;
                if tries > 60 {
                    return Err(failed(e));
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            let id = self.ticket();
            if let Err(e) = self.post_as(id, letter, &f.target.label, Duration::ZERO, By::Rule(&f.rule, m)).await {
                return Err(if self.outcome(id) == Some("unsure") { ("unsure", "Look on your phone whether it was sent".into()) } else { failed(e) });
            }
        }
        Ok(())
    }

    async fn copy_of_file(self: &Arc<Self>, m: &Message) -> Result<Option<(std::path::PathBuf, String)>> {
        if m.mime.is_empty() || m.raw.is_empty() {
            return Ok(None);
        }
        let path = self.engine.media(&self.engine.store.account(&m.account)?, m).await?;
        let name = if m.file.is_empty() { path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() } else { m.file.clone() };
        let copy = self.engine.store.home.join("outbox").join(uuid::Uuid::new_v4().to_string());
        write_private(&copy, &tokio::fs::read(&path).await?)?;
        Ok(Some((copy, name)))
    }

    /// Sends a word to a target, so the user sees whether it works.
    pub(crate) async fn try_target(&self, id: i64) -> Result<()> {
        let target = self.engine.store.target(id)?;
        if target.kind != "imessage" {
            bail!("Only iMessage can be tried from here");
        }
        imessage(&target.address, "Test from KDCode: WhatsApp messages can be forwarded here.").await.map_err(|(_, why)| anyhow!(why))
    }

    // ── For agents ────────────────────────────────────────────────
    fn one_account(&self, args: &Value) -> Result<Account> {
        <[Account; 1]>::try_from(self.readable(args)?).map(|[a]| a).map_err(|_| anyhow!("Say which account, there are several"))
    }

    /// What keeps an account's rules from working, for an agent to pass on.
    fn obstacles(&self, a: &Account) -> Result<String> {
        let auto = self.engine.store.automation(&a.id)?;
        let mut found = Vec::new();
        match auto.mode.as_str() {
            "off" => found.push("Rules are switched off for this account, so nothing happens yet. Only the user can switch them on, in the WhatsApp tab under Rules."),
            "test" => found.push("Rules are in test mode: they only note what they would do. Only the user can switch them on, in the WhatsApp tab under Rules."),
            _ => {}
        }
        if a.background != "always" {
            found.push("Rules need the background connection on always, which the user can set in the WhatsApp tab under Rules.");
        }
        found.push(if auto.away { "The user is marked as away." } else { "The user isn't marked as away, so rules for that don't work now. They set it in the WhatsApp tab." });
        Ok(found.join("\n"))
    }

    pub(crate) fn rules_for_agent(&self, args: &Value) -> Result<String> {
        let store = &self.engine.store;
        let targets = store.targets()?;
        let mut parts = Vec::new();
        for a in self.readable(args)? {
            let shown = |jid: &str| match store.chat(&a.id, jid).ok().flatten() {
                Some(c) if c.hidden => None,
                Some(c) => Some(c.name),
                None => store.person(&a.id, jid).ok(),
            };
            let mut lines = Vec::new();
            for r in store.rules(&a.id)? {
                let mut v = json!({ "id": r.id, "name": r.name, "on": r.on, "do": r.action, "kind": r.kind, "when": r.when });
                v["from"] = if r.who == "contacts" { "contacts".into() } else { r.chats.iter().map(|c| shown(c).unwrap_or_else(|| "a hidden chat".into())).collect::<Vec<_>>().into() };
                if r.find != "any" {
                    v[if r.find == "words" { "words" } else { "regex" }] = r.pattern.into();
                }
                if r.when == "hours" {
                    v["hours"] = format!("{}-{}", r.from, r.to).into();
                }
                match r.action.as_str() {
                    "reply" => (v["text"], v["pause_hours"], v["file"]) = (r.text.into(), r.pause.into(), r.file_name.into()),
                    "forward" => v["forward_to"] = targets.iter().find(|t| t.id == r.forward_to).map(|t| t.label.clone()).into(),
                    _ => {}
                }
                lines.push(v.to_string());
            }
            if lines.is_empty() {
                lines.push("No rules yet.".into());
            }
            let runs: Vec<_> = store.runs(&a.id, 10)?.into_iter().filter_map(|r| Some(format!("{}: {} for {}: {} {}", crate::tools::clock(r.at), inline(&r.name), inline(&shown(&r.chat)?), r.state, r.why))).collect();
            if !runs.is_empty() {
                lines.push(format!("Latest results:\n{}", runs.join("\n")));
            }
            parts.push(format!("# {} ({})\n{}\n{}", a.label, a.id, self.obstacles(&a)?, quoted(&lines.join("\n"))));
        }
        let places: Vec<_> = targets.iter().map(|t| format!("“{}” ({})", t.label, t.kind)).collect();
        parts.push(if places.is_empty() { "No places to forward to. The user adds them in the WhatsApp tab.".into() } else { format!("Places to forward to: {}", places.join(", ")) });
        Ok(parts.join("\n\n"))
    }

    pub(crate) fn save_rule_for_agent(&self, args: &Value, cwd: Option<&str>) -> Result<String> {
        let store = &self.engine.store;
        let a = self.one_account(args)?;
        if !a.may_draft() {
            bail!("The user lets you read {}, not make rules there. They can change that in the extension's settings.", a.label);
        }
        let old = match args["id"].as_i64() {
            Some(id) => Some(store.rules(&a.id)?.into_iter().find(|r| r.id == id).context("There is no rule with that id")?),
            None => None,
        };
        let mut r = old.clone().unwrap_or(Rule { on: true, who: "contacts".into(), kind: "any".into(), find: "any".into(), when: "always".into(), pause: 12, ..Rule::default() });
        (r.account, r.by_agent) = (a.id.clone(), true);
        for (key, field) in [("name", &mut r.name), ("do", &mut r.action), ("kind", &mut r.kind), ("when", &mut r.when), ("text", &mut r.text)] {
            if let Some(value) = text(args, key) {
                *field = value;
            }
        }
        if let Some(on) = args["on"].as_bool() {
            r.on = on;
        }
        if let Some(hours) = args["pause_hours"].as_i64() {
            r.pause = hours;
        }
        if let Some(hours) = text(args, "hours") {
            let (from, to) = hours.split_once('-').context("Hours should look like 22:00-08:00")?;
            (r.from, r.to) = (from.trim().into(), to.trim().into());
        }
        if args["from"] == "contacts" {
            (r.who, r.chats) = ("contacts".into(), Vec::new());
        } else if !args["from"].is_null() {
            let names = args["from"].as_array().context("`from` is “contacts” or a list of chats")?;
            let find = |name: &Value| self.chat(&json!({ "chat": name, "account": a.id }), true).map(|(_, chat)| chat.jid);
            (r.who, r.chats) = ("chosen".into(), names.iter().map(find).collect::<Result<_>>()?);
        }
        if let Some(words) = args["words"].as_array() {
            let words: Vec<_> = words.iter().filter_map(Value::as_str).collect();
            (r.find, r.pattern) = if words.is_empty() { ("any".into(), String::new()) } else { ("words".into(), words.join(", ")) };
        } else if let Some(pattern) = text(args, "regex") {
            (r.find, r.pattern) = ("regex".into(), pattern);
        }
        if let Some(label) = text(args, "forward_to") {
            let targets = store.targets()?;
            r.forward_to = targets.iter().find(|t| t.label.eq_ignore_ascii_case(&label)).map(|t| t.id).with_context(|| {
                let known: Vec<_> = targets.iter().map(|t| t.label.as_str()).collect();
                format!("“{label}” isn't a place the user added for forwarding. There is: {}. Only the user can add one, in the WhatsApp tab.", if known.is_empty() { "none".into() } else { known.join(", ") })
            })?;
        }
        if let Some(given) = args["file"].as_str() {
            (r.file, r.file_name) = if given.trim().is_empty() {
                Default::default()
            } else {
                let (copy, name) = self.attach(given, cwd)?;
                let kept = store.home.join("pictures").join(copy.file_name().context("no name")?);
                std::fs::rename(&copy, &kept)?;
                (kept.to_string_lossy().into_owned(), name)
            };
        }
        // Replies speak for the user, so they need the same right as sending.
        let live_reply = |r: &Rule| r.on && r.action == "reply";
        let mut waits = false;
        if !a.may_send() && live_reply(&r) {
            if old.as_ref().is_some_and(live_reply) {
                bail!("The user lets you draft for this account, not send, so you can switch this reply off but not change it while it is on.");
            }
            (r.on, waits) = (false, true);
        }
        let id = store.save_rule(&r)?;
        let state = if waits {
            "It is off, because the user lets you draft for this account, not send. They can switch it on in the WhatsApp tab."
        } else if r.on {
            "It is on."
        } else {
            "It is off."
        };
        Ok(format!("Saved as rule {id}. {state}\n{}\nRules work while KDCode is open and the computer is awake.", self.obstacles(&a)?))
    }

    pub(crate) fn delete_rule_for_agent(&self, args: &Value) -> Result<String> {
        let a = self.one_account(args)?;
        if !a.may_draft() {
            bail!("The user lets you read {}, not change rules there.", a.label);
        }
        let id = args["id"].as_i64().context("Say which rule, by its id from `rules`")?;
        if !self.engine.store.rules(&a.id)?.iter().any(|r| r.id == id) {
            bail!("There is no rule with that id");
        }
        self.engine.store.delete_rule(&a.id, id)?;
        Ok("Deleted.".into())
    }

    /// Why a reply that was waiting shouldn't go out after all.
    pub(crate) fn called_off(&self, rule: &Rule, m: &Message) -> Result<Option<&'static str>> {
        let store = &self.engine.store;
        let auto = store.automation(&m.account)?;
        Ok(if auto.mode != "on" || store.account(&m.account)?.background != "always" {
            Some("Rules were switched off")
        } else if !store.rules(&m.account)?.contains(rule) {
            Some("The rule was changed")
        } else if !rule.active(auto.away, time())? {
            Some("You came back, or the hours were over")
        } else if store.wrote(&m.account, &m.chat, m.ts - TALKING)? {
            Some("You answered first")
        } else {
            None
        })
    }
}

/// Sends through the Mac's own Messages app. It takes the message; whether it
/// was delivered shows there.
async fn imessage(to: &str, words: &str) -> Result<(), (&'static str, String)> {
    if cfg!(any(test, not(target_os = "macos"))) {
        return Err(("failed", "iMessage only works on a Mac".into()));
    }
    // The words are arguments, not part of the script.
    let lines = [
        "on run argv",
        "tell application \"Messages\"",
        "set via to 1st account whose service type = iMessage",
        "send (item 2 of argv) to participant (item 1 of argv) of via",
        "end tell",
        "end run",
    ];
    let mut command = tokio::process::Command::new("/usr/bin/osascript");
    command.args(lines.iter().flat_map(|l| ["-e", l])).args([to, words]).stdin(std::process::Stdio::null()).kill_on_drop(true);
    // Long enough to answer when macOS asks for permission.
    match tokio::time::timeout(Duration::from_secs(120), command.output()).await {
        Err(_) => Err(("unsure", "Messages didn't answer. Look there whether it was sent.".into())),
        Ok(Err(e)) => Err(("failed", e.to_string())),
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => {
            let said = String::from_utf8_lossy(&out.stderr);
            Err(("failed", if said.contains("-1743") {
                "macOS doesn't let KDCode use Messages. Allow it in System Settings, Privacy & Security, Automation.".into()
            } else {
                format!("Messages said: {}", cut(said.trim(), 200))
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::store::Store;

    const ANN: &str = "15550001@s.whatsapp.net";
    const ZED: &str = "15550009@s.whatsapp.net";

    fn rule() -> Rule {
        Rule {
            on: true,
            name: "Away".into(),
            who: "contacts".into(),
            kind: "any".into(),
            find: "any".into(),
            when: "away".into(),
            action: "reply".into(),
            text: "Hi {name}, later".into(),
            pause: 12,
            ..Rule::default()
        }
    }
    fn from(account: &str, chat: &str, id: &str) -> Message {
        Message { account: account.into(), chat: chat.into(), sender: chat.into(), id: id.into(), text: "Are you there?".into(), kind: "text".into(), ts: now(), live: true, ..Message::default() }
    }
    fn app(mode: &str) -> (Arc<App>, String) {
        let store = Arc::new(Store::open(&std::env::temp_dir().join(format!("kd-whatsapp-{}", uuid::Uuid::new_v4()))).unwrap());
        let id = store.add_account("Me", 1).unwrap().id;
        store.set(&id, "background", "always").unwrap();
        store.name_people(&id, &[(ANN.into(), Some("Ann Lee".into()), None), (ZED.into(), None, Some("Zed".into()))]).unwrap();
        store.set_automation(&id, mode, true, TERMS).unwrap();
        store.save_rule(&Rule { account: id.clone(), ..rule() }).unwrap();
        (App::new(Engine::new(store)), id)
    }
    /// Stores a message as if it came in, and lets the rules see it.
    fn hear(app: &Arc<App>, m: Message) {
        for m in app.engine.store.add(vec![m]).unwrap() {
            app.consider(&m).unwrap();
        }
    }
    fn states(app: &App, account: &str) -> Vec<(String, String)> {
        app.engine.store.runs(account, 20).unwrap().into_iter().rev().map(|r| (r.state, r.why)).collect()
    }

    #[test]
    fn hours_go_past_midnight() {
        let night = Rule { when: "hours".into(), from: "22:00".into(), to: "08:00".into(), ..rule() };
        let at = |r: &Rule, t: &str| r.active(false, clock(t).unwrap()).unwrap();
        assert!(at(&night, "23:30") && at(&night, "07:59") && at(&night, "22:00") && !at(&night, "08:00") && !at(&night, "12:00"));
        let day = Rule { from: "09:00".into(), to: "17:00".into(), ..night };
        assert!(at(&day, "09:00") && !at(&day, "17:00") && !at(&day, "23:00"));
    }

    #[test]
    fn finds_words_and_patterns() {
        let said = |text: &str| Message { text: text.into(), ..from("a", ANN, "1") };
        let words = Rule { find: "words".into(), pattern: "hi, price".into(), ..rule() };
        assert!(words.fits(&said("HI!"), true, &[]).unwrap() && words.fits(&said("the price?"), true, &[]).unwrap());
        assert!(!words.fits(&said("this"), true, &[]).unwrap());
        let picture = Message { kind: "image".into(), mime: "image/png".into(), ..said("[picture]") };
        assert!(!Rule { pattern: "picture".into(), ..words.clone() }.fits(&picture, true, &[]).unwrap());
        assert!(Rule { kind: "media".into(), ..rule() }.fits(&picture, true, &[]).unwrap());
        assert!(Rule { find: "regex".into(), pattern: r"order \d+".into(), ..rule() }.fits(&said("order 12"), true, &[]).unwrap());
        assert!(Rule { find: "regex".into(), pattern: "(".into(), ..rule() }.check().is_err());
        assert!(!rule().fits(&said("x"), false, &[]).unwrap());
        assert!(!rule().fits(&Message { chat: "g@g.us".into(), ..said("x") }, true, &[]).unwrap());
        let chosen = Rule { who: "chosen".into(), ..rule() };
        assert!(chosen.fits(&said("x"), false, &[ANN.into()]).unwrap() && !chosen.fits(&said("x"), true, &[ZED.into()]).unwrap());
    }

    #[test]
    fn refuses_rules_that_make_no_sense() {
        assert!(rule().check().is_ok());
        for bad in [
            Rule { text: " ".into(), ..rule() },
            Rule { when: "always".into(), ..rule() },
            Rule { pause: 0, ..rule() },
            Rule { who: "chosen".into(), ..rule() },
            Rule { who: "everyone".into(), ..rule() },
            Rule { when: "hours".into(), from: "8".into(), to: "9".into(), ..rule() },
            Rule { find: "words".into(), pattern: " , ".into(), ..rule() },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        assert!(Rule { when: "always".into(), action: "notify".into(), ..rule() }.check().is_ok());
    }

    #[test]
    fn a_missing_name_leaves_no_gap() {
        assert_eq!((rule().words(Some("Ann Lee")), rule().words(None)), ("Hi Ann, later".into(), "Hi, later".into()));
    }

    #[tokio::test]
    async fn a_test_sends_nothing_and_keeps_to_the_pause() {
        let (app, id) = app("test");
        hear(&app, from(&id, ANN, "1"));
        hear(&app, from(&id, ANN, "1"));
        hear(&app, from(&id, ANN, "2"));
        hear(&app, from(&id, ZED, "3"));
        hear(&app, Message { ts: now() - FRESH - 5, ..from(&id, ANN, "4") });
        let found = states(&app, &id);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!((found[0].0.as_str(), found[1].0.as_str()), ("test", "skipped"));
        assert!(app.engine.store.set_automation(&id, "off", true, TERMS).is_ok());
        hear(&app, from(&id, ANN, "5"));
        assert_eq!(states(&app, &id).len(), 2);
    }

    #[tokio::test]
    async fn only_an_open_connection_runs_rules() {
        let (app, id) = app("test");
        app.engine.store.set(&id, "background", "asked").unwrap();
        hear(&app, from(&id, ANN, "1"));
        assert!(states(&app, &id).is_empty());
    }

    #[tokio::test]
    async fn an_answer_of_the_user_calls_it_off() {
        let (app, id) = app("on");
        hear(&app, from(&id, ANN, "1"));
        assert_eq!(states(&app, &id)[0].0, "waiting");
        app.engine.store.add(vec![Message { sender: "me".into(), from_me: true, ..from(&id, ANN, "2") }]).unwrap();
        tokio::time::sleep(WAIT * 3).await;
        assert_eq!(states(&app, &id), [("skipped".to_string(), "You answered first".to_string())]);
        hear(&app, from(&id, ANN, "3"));
        assert_eq!(states(&app, &id)[1].0, "skipped");
    }

    #[tokio::test]
    async fn switching_off_calls_it_off() {
        let (app, id) = app("on");
        hear(&app, from(&id, ANN, "1"));
        app.engine.store.set_automation(&id, "on", false, TERMS).unwrap();
        tokio::time::sleep(WAIT * 3).await;
        assert_eq!(states(&app, &id)[0].1, "You came back, or the hours were over");
    }

    #[tokio::test]
    async fn a_reply_that_cannot_leave_is_told() {
        let (app, id) = app("on");
        hear(&app, from(&id, ANN, "1"));
        tokio::time::sleep(WAIT * 3).await;
        let found = states(&app, &id);
        assert!(found[0].0 == "failed" && found[0].1.contains("isn't linked"), "{found:?}");
    }

    fn target(app: &App, kind: &str, label: &str, address: &str) -> i64 {
        app.engine.store.add_target(kind, label, address).unwrap();
        app.engine.store.targets().unwrap().last().unwrap().id
    }

    #[tokio::test]
    async fn forwards_once_to_a_place_and_never_back() {
        let (app, id) = app("on");
        let store = &app.engine.store;
        store.delete_rule(&id, 1).unwrap();
        let place = target(&app, "whatsapp", "Second phone", "+1 555 0009");
        for name in ["All", "Again"] {
            store.save_rule(&Rule { account: id.clone(), name: name.into(), action: "forward".into(), when: "always".into(), forward_to: place, ..rule() }).unwrap();
        }
        store.name_people(&id, &[(ZED.into(), Some("Zed".into()), None)]).unwrap();
        // From the place itself, from another number of the user, then late.
        hear(&app, from(&id, ZED, "1"));
        assert!(states(&app, &id).is_empty());
        hear(&app, Message { ts: now() - 3600, ..from(&id, ANN, "2") });
        assert_eq!(states(&app, &id).len(), 1);
        let f = app.forwarding.lock().unwrap().as_mut().unwrap().try_recv().unwrap();
        app.forward(f).await;
        let found = states(&app, &id);
        assert!(found[0].0 == "failed" && found[0].1.contains("isn't linked"), "{found:?}");
        assert!(store.delete_target(place).is_err(), "rules still use it");
        store.set_linked(&id, "+15550001").unwrap();
        hear(&app, from(&id, ANN, "3"));
        assert_eq!(states(&app, &id).len(), 1);
    }

    #[test]
    fn agents_make_rules_within_their_rights() {
        let (app, id) = app("off");
        let store = &app.engine.store;
        let save = |args: Value| app.save_rule_for_agent(&args, None);
        store.add(vec![from(&id, ANN, "1")]).unwrap();

        let said = save(json!({ "name": "Ann", "do": "notify", "from": ["Ann Lee"], "words": ["urgent"] })).unwrap();
        assert!(said.contains("It is on.") && said.contains("switched off for this account"), "{said}");
        let made = store.rules(&id).unwrap().pop().unwrap();
        assert!(made.by_agent && made.chats == [ANN] && made.when == "always");

        // Only to places the user added.
        let ask = json!({ "name": "F", "do": "forward", "forward_to": "+15557777" });
        assert!(save(ask.clone()).unwrap_err().to_string().contains("Only the user can add one"));
        target(&app, "imessage", "My iMessage", "me@example.com");
        assert!(save(json!({ "name": "F", "do": "forward", "forward_to": "my imessage" })).unwrap().contains("It is on."));

        // Replies wait for the user unless agents may send.
        let reply = json!({ "name": "R", "do": "reply", "when": "away", "text": "Later" });
        assert!(save(reply.clone()).unwrap().contains("It is off, because"));
        assert!(save(json!({ "id": 1, "text": "Something else" })).is_err(), "a live reply of the user's");
        assert!(save(json!({ "id": 1, "on": false })).is_ok());
        store.set(&id, "access", "send").unwrap();
        assert!(save(reply.clone()).unwrap().contains("It is on."));
        store.set(&id, "access", "read").unwrap();
        assert!(save(reply).is_err() && app.delete_rule_for_agent(&json!({ "id": 1 })).is_err());

        store.mark(&id, ANN, "hidden", 1).unwrap();
        let list = app.rules_for_agent(&json!({})).unwrap();
        assert!(list.contains("a hidden chat") && !list.contains("Ann Lee") && list.contains("My iMessage") && !list.contains("me@example.com"), "{list}");
    }

    #[tokio::test]
    async fn a_picture_stays_with_its_rule() {
        let (app, id) = app("on");
        let store = &app.engine.store;
        store.set(&id, "access", "send").unwrap();
        store.delete_rule(&id, 1).unwrap();
        let project = std::env::temp_dir().join(format!("kd-project-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("meme.png"), "x").unwrap();
        let ask = json!({ "name": "Meme", "do": "reply", "when": "away", "file": "meme.png" });
        app.save_rule_for_agent(&ask, project.to_str()).unwrap();
        let rule = store.rules(&id).unwrap().remove(0);
        assert_eq!((rule.file_name.as_str(), rule.on), ("meme.png", true));
        hear(&app, from(&id, ANN, "1"));
        tokio::time::sleep(WAIT * 3).await;
        let found = states(&app, &id);
        assert!(found[0].1.contains("isn't linked"), "{found:?}");
        store.sweep_pictures().unwrap();
        assert!(std::path::Path::new(&rule.file).exists());
        assert_eq!(std::fs::read_dir(store.home.join("outbox")).unwrap().count(), 0);
        store.delete_rule(&id, rule.id).unwrap();
        assert!(!std::path::Path::new(&rule.file).exists());
    }

    #[test]
    fn a_reply_cut_short_is_not_repeated() {
        let (app, id) = app("on");
        let store = &app.engine.store;
        let rule = store.rules(&id).unwrap().remove(0);
        let m = from(&id, ANN, "1");
        assert!(store.claim(&rule, &m).unwrap().is_some());
        store.settle_runs().unwrap();
        assert_eq!(states(&app, &id)[0].0, "unsure");
        assert!(store.claim(&rule, &m).unwrap().is_none());
        assert!(store.replied(&id, ANN, now() - 60, false).unwrap());
        store.remove_account(&id).unwrap();
        assert!(store.rules(&id).unwrap().is_empty() && states(&app, &id).is_empty());
    }
}
