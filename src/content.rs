//! Turns WhatsApp's messages into something people and agents can read.
use whatsapp_rust::prelude::*;

pub enum Content {
    Said(Said),
    Reaction { id: String, emoji: String },
    Edit { id: String, text: String },
    Delete { id: String },
    /// Keys, receipts and other traffic nobody reads
    Nothing,
}

#[derive(Default, Debug, PartialEq)]
pub struct Said {
    pub kind: &'static str,
    pub text: String,
    pub file: String,
    pub mime: String,
    pub size: i64,
    pub quote: String,
}

pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

pub fn read(message: &wa::Message) -> Content {
    use wa::message::protocol_message::Type;
    // Meant to be seen once, on the phone. It isn't kept or shown to agents.
    if message.is_view_once() {
        return Content::Said(Said { kind: "view-once", text: "[view-once message, open it on the phone]".into(), ..Said::default() });
    }
    let base = message.get_base_message();
    if let Some(p) = base.protocol_message.as_option() {
        let id = p.key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
        return match p.r#type {
            Some(Type::REVOKE) => Content::Delete { id },
            Some(Type::MESSAGE_EDIT) => match p.edited_message.as_option().map(read) {
                Some(Content::Said(said)) => Content::Edit { id, text: said.text },
                _ => Content::Nothing,
            },
            _ => Content::Nothing,
        };
    }
    if let Some(r) = base.reaction_message.as_option() {
        let id = r.key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
        return Content::Reaction { id, emoji: r.text.clone().unwrap_or_default() };
    }
    match said(base) {
        Some(mut said) => {
            said.quote = base
                .context_info()
                .and_then(|c| c.quoted_message.as_option())
                .filter(|q| !q.is_view_once())
                .and_then(|q| self::said(q.get_base_message()))
                .map(|q| cut(&q.text, 120))
                .unwrap_or_default();
            Content::Said(said)
        }
        None => Content::Nothing,
    }
}

fn said(m: &wa::Message) -> Option<Said> {
    let media = |kind, label: &str, caption: &Option<String>, mime: &Option<String>, size: Option<u64>, default: &str| Said {
        kind,
        text: caption.clone().filter(|c| !c.is_empty()).unwrap_or_else(|| format!("[{label}]")),
        mime: mime.clone().unwrap_or_else(|| default.into()),
        size: size.unwrap_or(0) as i64,
        ..Said::default()
    };
    if let Some(i) = m.image_message.as_option() {
        return Some(media("image", "picture", &i.caption, &i.mimetype, i.file_length, "image/jpeg"));
    }
    if let Some(v) = m.video_message.as_option().or(m.ptv_message.as_option()) {
        return Some(media("video", "video", &v.caption, &v.mimetype, v.file_length, "video/mp4"));
    }
    if let Some(a) = m.audio_message.as_option() {
        let kind = if a.ptt == Some(true) { "voice" } else { "audio" };
        let label = format!("{}, {} s", if kind == "voice" { "voice message" } else { "audio" }, a.seconds.unwrap_or(0));
        return Some(media(kind, &label, &None, &a.mimetype, a.file_length, "audio/ogg"));
    }
    if let Some(d) = m.document_message.as_option() {
        let name = d.file_name.clone().or(d.title.clone()).unwrap_or_else(|| "document".into());
        let mut said = media("document", &format!("file {name}"), &d.caption, &d.mimetype, d.file_length, "application/octet-stream");
        said.file = name;
        return Some(said);
    }
    if let Some(s) = m.sticker_message.as_option() {
        return Some(media("sticker", "sticker", &None, &s.mimetype, s.file_length, "image/webp"));
    }
    let plain = |kind, text: String| Some(Said { kind, text, ..Said::default() });
    if let Some(l) = m.location_message.as_option() {
        let place = [l.name.clone(), l.address.clone()].into_iter().flatten().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(", ");
        let at = format!("{:.5}, {:.5}", l.degrees_latitude.unwrap_or(0.0), l.degrees_longitude.unwrap_or(0.0));
        return plain("location", if place.is_empty() { format!("[location {at}]") } else { format!("[location {place} ({at})]") });
    }
    if m.live_location_message.as_option().is_some() {
        return plain("location", "[live location, see the phone]".into());
    }
    if let Some(c) = m.contact_message.as_option() {
        return plain("contact", format!("[contact {}]", c.display_name.as_deref().unwrap_or("card")));
    }
    if let Some(c) = m.contacts_array_message.as_option() {
        return plain("contact", format!("[contacts {}]", c.display_name.as_deref().unwrap_or("cards")));
    }
    let poll = [&m.poll_creation_message, &m.poll_creation_message_v2, &m.poll_creation_message_v3].into_iter().find_map(|p| p.as_option());
    if let Some(p) = poll {
        let options: Vec<&str> = p.options.iter().filter_map(|o| o.option_name.as_deref()).collect();
        return plain("poll", format!("[poll] {} ({})", p.name.as_deref().unwrap_or(""), options.join(" / ")));
    }
    if let Some(e) = m.event_message.as_option() {
        return plain("event", format!("[event] {}", e.name.as_deref().unwrap_or("")));
    }
    if m.album_message.as_option().is_some() {
        // Its pictures follow as messages of their own.
        return None;
    }
    if let Some(text) = m.text_content().filter(|t| !t.is_empty()) {
        return plain("text", text.to_string());
    }
    None
}
