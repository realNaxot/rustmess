use std::{collections::HashMap, sync::Mutex};

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    hkdf,
};
use base64::{Engine, prelude::BASE64_STANDARD};
use chrono::DateTime;
use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::Agent;

use crate::{
    messenger::{self, Tokens},
    session::Session,
    store::{Attachment, Kind, Message},
};

const QUERY: &str = "EBMessageRangeQueryForThreadsQuery";
const QUERY_ID: &str = "29068454356151597";
const APP_ID: &str = "2220391788200892";
const PAGE: usize = 20;
const UNREADABLE: &str = "Could not decrypt this message";
const UNSUPPORTED: &str = "Unsupported message type";

#[derive(Clone, Serialize, Deserialize)]
pub struct Keys {
    pub user: String,
    device: String,
    mailbox: String,
    ocmf: String,
    epochs: Vec<Epoch>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Epoch {
    id: String,
    name: String,
    key: String,
}

pub struct Page {
    pub messages: Vec<Message>,
    pub has_older: bool,
    pub missing_keys: bool,
}

pub struct Backup {
    agent: Agent,
    session: Session,
    keys: Keys,
    tokens: Mutex<Tokens>,
}

impl Backup {
    pub fn new(agent: Agent, session: Session, keys: Keys, tokens: Tokens) -> Self {
        Self { agent, session, keys, tokens: Mutex::new(tokens) }
    }

    pub fn fetch(&self, peer: i64, before_ms: i64) -> Result<Page> {
        let mut answer = self.query(peer, before_ms)?;
        if answer["data"].is_null() {
            let boot = messenger::load_page(&self.agent, &self.session)?.map_err(|e| anyhow!(e))?;
            *self.tokens.lock().unwrap() = boot.tokens;
            answer = self.query(peer, before_ms)?;
        }
        let thread = &answer["data"]["viewer"]["encrypted_backup"]["mailbox"]
            ["messages_from_selected_threads"][0];
        if thread["thread_not_found"] == true {
            return Ok(Page { messages: Vec::new(), has_older: false, missing_keys: false });
        }
        if thread.is_null() || !thread["exception_string"].is_null() {
            bail!("Facebook refused to open the chat backup. Enter your PIN again.");
        }
        Ok(self.read(peer, thread))
    }

    fn query(&self, peer: i64, before_ms: i64) -> Result<Value> {
        let Tokens { dtsg, lsd } = self.tokens.lock().unwrap().clone();
        let epochs: Vec<_> = self.keys.epochs.iter().map(|epoch| &epoch.id).collect();
        let request = json!({
            "restore_context": {
                "act_thread_id": peer.to_string(),
                "site": "www",
                "source": -1,
                "tam_thread_subtype": 0,
            },
            "success": {
                "device_context": {
                    "device_id": self.keys.device,
                    "locally_available_epochs": epochs,
                    "raw_tokens": {
                        "mailbox_root_key": self.keys.mailbox,
                        "ocmf_client_state_blob": self.keys.ocmf,
                    },
                },
                "direction": 1,
                "query_num_messages": PAGE,
                "reference_timestamp": before_ms.to_string(),
                "server_thread_key": peer,
                "source": -1,
            },
        });
        let variables = json!({
            "app_id": APP_ID,
            "includeAttachmentData": true,
            "restore_payload_strings": [request.to_string()],
            "restore_type": "RANGE_QUERY_RESTORE",
        });
        let body = self
            .agent
            .post("https://www.facebook.com/api/graphql/")
            .header("Cookie", &self.session.cookies)
            .header("User-Agent", &self.session.user_agent)
            .header("Accept-Language", messenger::LANGUAGE)
            .header("Origin", "https://www.facebook.com")
            .header("Referer", "https://www.facebook.com/messages/")
            .header("Sec-Fetch-Dest", "empty")
            .header("Sec-Fetch-Mode", "cors")
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-FB-LSD", &lsd)
            .header("X-FB-Friendly-Name", QUERY)
            .send_form([
                ("av", self.keys.user.as_str()),
                ("__user", &self.keys.user),
                ("__a", "1"),
                ("fb_dtsg", &dtsg),
                ("lsd", &lsd),
                ("fb_api_caller_class", "RelayModern"),
                ("fb_api_req_friendly_name", QUERY),
                ("variables", &variables.to_string()),
                ("server_timestamps", "true"),
                ("doc_id", QUERY_ID),
            ])
            .context("Could not reach Facebook")?
            .body_mut()
            .with_config()
            .limit(20 * 1024 * 1024)
            .read_to_string()?;
        let line = body.trim_start_matches("for (;;);").lines().next().unwrap_or_default();
        serde_json::from_str(line).context("Facebook sent an unknown answer")
    }

    fn read(&self, peer: i64, thread: &Value) -> Page {
        let mut missing_keys = false;
        let mut messages = Vec::new();
        for item in thread["encrypted_messages"].as_array().into_iter().flatten() {
            let stanzas = &item["protobuf_stanzas"];
            let top = &stanzas["top_level_protobuf"];
            let Some(id) = item["otid"].as_str() else { continue };
            missing_keys |= self.epoch(top).is_none() && !top.is_null();

            let links: HashMap<&str, &str> = item["attachment_data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|file| {
                    Some((
                        file["attachment_object_id"].as_str()?,
                        file["attachment_cdn_url"].as_str()?,
                    ))
                })
                .collect();
            let mut message = self
                .decrypt(peer, top)
                .and_then(|plain| top_level(&plain, &links))
                .unwrap_or_else(|| Message {
                    text: Some(UNREADABLE.into()),
                    is_event: true,
                    ..Default::default()
                });
            let time = number_field(top, "protobuf_timestamp_ms")
                .or_else(|| Some(id.parse::<i64>().ok()? >> 22));
            message.id = id.to_owned();
            message.timestamp =
                time.and_then(DateTime::from_timestamp_millis).unwrap_or_default();

            let mut extras: Vec<_> =
                stanzas["supplemental_protobufs"].as_array().into_iter().flatten().collect();
            extras.sort_by_key(|extra| number_field(extra, "protobuf_timestamp_ms"));
            let hidden = extras
                .into_iter()
                .filter_map(|extra| self.decrypt(peer, extra))
                .any(|plain| amend(&mut message, &plain));
            if !hidden {
                messages.push(message);
            }
        }
        let has_older = thread["message_range_info"]["has_more_before"] == true;
        Page { messages, has_older, missing_keys }
    }

    fn epoch(&self, stanza: &Value) -> Option<&Epoch> {
        let id = stanza["epoch_id"].as_str()?;
        self.keys.epochs.iter().find(|epoch| epoch.id == id)
    }

    fn decrypt(&self, peer: i64, stanza: &Value) -> Option<Vec<u8>> {
        let epoch = self.epoch(stanza)?;
        let key = BASE64_STANDARD.decode(&epoch.key).ok()?;
        let sealed =
            BASE64_STANDARD.decode(stanza["encrypted_protobuf_stanza"].as_str()?).ok()?;
        open(&key, &epoch.name, &peer.to_string(), stanza["encryption_version"].as_str(), &sealed)
    }
}

fn number_field(value: &Value, name: &str) -> Option<i64> {
    let value = &value[name];
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

pub fn derive(secret: &[u8], salt: &[u8], info: &[u8], out: &mut [u8]) -> Option<()> {
    struct Length(usize);
    impl hkdf::KeyType for Length {
        fn len(&self) -> usize {
            self.0
        }
    }
    let secret = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(secret);
    secret.expand(&[info], Length(out.len())).ok()?.fill(out).ok()
}

fn open(
    root: &[u8],
    epoch: &str,
    thread: &str,
    version: Option<&str>,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    let (info, salt) = match version {
        Some("ENCRYPTION_KDF_WITH_NULL_SALT") => {
            (format!("message_key_in_epoch_{epoch}_cipher_version_3_thread_{thread}"), None)
        }
        Some("ENCRYPTION_KDF_WITH_NULL_SALT_DF_CANARY") => {
            (format!("message_key_in_epoch_{epoch}_cipher_version_4_thread_{thread}"), None)
        }
        Some("ENCRYPTION_KDF_WITH_VERSION") => {
            (format!("message_key_in_epoch_{epoch}_cipher_version_2"), Some(thread))
        }
        _ => (format!("message_key_in_epoch_{epoch}"), Some(thread)),
    };
    let mut key = [0; 32];
    derive(root, salt.unwrap_or_default().as_bytes(), info.as_bytes(), &mut key)?;

    let (extension, rest) = sealed.split_first_chunk::<16>()?;
    let (nonce, body) = rest.split_first_chunk::<12>()?;
    let key = chacha20::hchacha::<chacha20::R20>(&key.into(), &(*extension).into());
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).ok()?);
    let mut body = body.to_vec();
    let aad = Aad::from(format!("message_thread_{thread}"));
    let plain = key.open_in_place(Nonce::assume_unique_for_key(*nonce), aad, &mut body).ok()?;

    let (length, content) = plain.split_first_chunk::<4>()?;
    Some(content.get(..u32::from_be_bytes(*length) as usize)?.to_vec())
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn varint(&mut self) -> Option<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (byte, rest) = self.0.split_first()?;
            self.0 = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Field<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let tag = self.varint()?;
        let length = match tag & 7 {
            0 => return Some((tag >> 3, Field::Number(self.varint()?))),
            1 => 8,
            2 => usize::try_from(self.varint()?).ok()?,
            5 => 4,
            _ => return None,
        };
        let (bytes, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some((tag >> 3, Field::Bytes(bytes)))
    }
}

pub fn at<'a>(bytes: &'a [u8], path: &[u64]) -> Option<&'a [u8]> {
    path.iter().try_fold(bytes, |bytes, wanted| {
        Fields(bytes).find_map(|(number, field)| match field {
            Field::Bytes(bytes) if number == *wanted => Some(bytes),
            _ => None,
        })
    })
}

fn number(bytes: &[u8], wanted: u64) -> Option<u64> {
    Fields(bytes).find_map(|(number, field)| match field {
        Field::Number(value) if number == wanted => Some(value),
        _ => None,
    })
}

fn string(bytes: &[u8], path: &[u64]) -> Option<SharedString> {
    let text = String::from_utf8_lossy(at(bytes, path)?).into_owned();
    (!text.is_empty()).then(|| text.into())
}

const SENDER: [u64; 2] = [1, 1];
const PAYLOAD: [u64; 2] = [2, 1];
const CONSUMER: [u64; 4] = [4, 2, 1, 1];
const ARMADILLO: [u64; 4] = [4, 7, 1, 1];

pub(crate) fn top_level(plain: &[u8], links: &HashMap<&str, &str>) -> Option<Message> {
    let mut message = match at(plain, &PAYLOAD) {
        Some(payload) => content(payload, links),
        None => event("Zmiana w czacie"),
    };
    message.sender_id = string(plain, &SENDER)?.parse().ok()?;
    message.quoted = at(plain, &[2, 2, 10, 4]).map(|payload| {
        content(payload, &HashMap::new()).text.unwrap_or_else(|| "Attachment".into())
    });
    Some(message)
}

fn event(text: &str) -> Message {
    Message { text: Some(text.to_owned().into()), is_event: true, ..Default::default() }
}

fn content(payload: &[u8], links: &HashMap<&str, &str>) -> Message {
    let consumer = at(payload, &CONSUMER);
    let armadillo = at(payload, &ARMADILLO);
    if consumer.and_then(|app| at(app, &[2, 1])).is_some() {
        return Message { is_deleted: true, ..Default::default() };
    }
    let with = |text, attachments| Message { text, attachments, ..Default::default() };
    if let Some((kind, body)) = consumer.and_then(|app| Fields(at(app, &[1])?).next()) {
        let Field::Bytes(body) = body else { return event(UNSUPPORTED) };
        return match kind {
            1 => with(string(body, &[1]), Vec::new()),
            5 => with(string(body, &[1, 1]), Vec::new()),
            2 => with(string(body, &[2, 1]), vec![media(Kind::Image, body, (2, 1), links)]),
            12 => with(None, vec![media(Kind::Image, body, (3, 2), links)]),
            9 => with(string(body, &[2, 1]), vec![media(Kind::Video, body, (5, 4), links)]),
            8 => with(None, vec![media(Kind::Audio, body, (0, 0), links)]),
            7 => {
                let mut att = media(Kind::File, body, (0, 0), links);
                att.filename = string(body, &[2]);
                with(None, vec![att])
            }
            4 | 11 => with(Some("Lokalizacja".into()), Vec::new()),
            _ => event(UNSUPPORTED),
        };
    }
    if let Some((kind, body)) = armadillo.and_then(|app| Fields(at(app, &[1])?).next()) {
        let Field::Bytes(body) = body else { return event(UNSUPPORTED) };
        return match kind {
            1 => with(Some("👍".into()), Vec::new()),
            4 => shared(body),
            5 | 14 => event("View-once photo or video"),
            8 => with(
                None,
                Fields(body)
                    .filter_map(|(number, field)| match field {
                        Field::Bytes(picture) if number == 1 => {
                            Some(transport(Kind::Image, picture, (2, 1), links))
                        }
                        _ => None,
                    })
                    .collect(),
            ),
            13 => with(string(body, &[4, 1]), Vec::new()),
            _ => event(UNSUPPORTED),
        };
    }
    event(UNSUPPORTED)
}

fn shared(body: &[u8]) -> Message {
    match number(body, 2) {
        Some(3000 | 3004 | 3008) => return event("Voice call"),
        Some(3001 | 3005 | 3009) => return event("Video call"),
        Some(3002 | 3006) => return event("Missed voice call"),
        Some(3003 | 3007) => return event("Missed video call"),
        _ => {}
    }
    let title = string(body, &[9]).or_else(|| string(body, &[15]));
    let url = string(body, &[7, 4]).or_else(|| string(body, &[7, 3]));
    Message {
        text: string(body, &[20]),
        attachments: vec![Attachment { url, ..file(Kind::Link, title) }],
        ..Default::default()
    }
}

fn file(kind: Kind, filename: Option<SharedString>) -> Attachment {
    Attachment { kind, url: None, filename, size: None }
}

fn media(
    kind: Kind,
    body: &[u8],
    size: (u64, u64),
    links: &HashMap<&str, &str>,
) -> Attachment {
    transport(kind, at(body, &[1]).unwrap_or_default(), size, links)
}

fn transport(
    kind: Kind,
    picture: &[u8],
    size: (u64, u64),
    links: &HashMap<&str, &str>,
) -> Attachment {
    let info = at(picture, &[1]).unwrap_or_default();
    let scheme = match kind {
        Kind::Image => "e2ee",
        Kind::Video => "e2ee-video",
        Kind::Audio => "e2ee-audio",
        _ => "e2ee-file",
    };
    let url = || {
        let key = at(info, &[1, 1, 1, 2])?;
        let id = str::from_utf8(at(info, &[1, 1, 2, 4])?).ok()?;
        crate::images::encrypted_url_with_scheme(scheme, links.get(id)?, key)
    };
    let size = (size.0 != 0 && size.1 != 0)
        .then(|| at(info, &[2]))
        .flatten()
        .and_then(|extra| Some((number(extra, size.0)? as f32, number(extra, size.1)? as f32)));
    Attachment { url: url().map(Into::into), size, ..file(kind, None) }
}

pub(crate) fn amend(message: &mut Message, plain: &[u8]) -> bool {
    let Some(payload) = at(plain, &PAYLOAD) else { return false };
    if at(payload, &ARMADILLO).and_then(|app| at(app, &[2, 1, 2, 102, 101])).is_some() {
        return true;
    }
    let Some(app) = at(payload, &CONSUMER) else { return false };
    if at(app, &[2, 1]).is_some() {
        message.is_deleted = true;
    } else if let Some(edit) = at(app, &[1, 19]) {
        message.text = string(edit, &[2, 1]);
    } else if let Some(reaction) = at(app, &[1, 16])
        && let Some(actor) = string(plain, &SENDER).and_then(|id| id.parse().ok())
    {
        match string(reaction, &[2]) {
            Some(emoji) => message.reactions.insert(actor, emoji.to_string()),
            None => message.reactions.remove(&actor),
        };
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEALED: &str = "ZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXp7fH1+fxS0fPWDu6UFNHXoAJvEAkchXxSfvYPSWE3f2v/Y+DqX";

    #[test]
    fn opens_a_message_sealed_elsewhere() {
        let root: Vec<u8> = (0..32).collect();
        let mut sealed = BASE64_STANDARD.decode(SEALED).unwrap();
        let plain = open(&root, "3", "1234", Some("UNKNOWN"), &sealed).unwrap();
        assert_eq!(String::from_utf8(plain).unwrap(), "zażółć");
        assert!(open(&root, "3", "1235", None, &sealed).is_none());
        sealed[40] ^= 1;
        assert!(open(&root, "3", "1234", None, &sealed).is_none());
        assert!(open(&root, "3", "1234", None, &sealed[..10]).is_none());
    }

    fn nest(path: &[u64], body: &[u8]) -> Vec<u8> {
        path.iter().rev().fold(body.to_vec(), |body, number| {
            let mut out = Vec::new();
            for mut value in [number << 3 | 2, body.len() as u64] {
                while value > 0x7f {
                    out.push(value as u8 | 0x80);
                    value >>= 7;
                }
                out.push(value as u8);
            }
            out.extend(body);
            out
        })
    }

    fn backup(path: &[u64], body: &[u8]) -> Vec<u8> {
        [nest(&SENDER, b"42"), nest(&PAYLOAD, &nest(path, body))].concat()
    }

    #[test]
    fn reads_text_and_applies_changes() {
        let links = HashMap::new();
        let text = backup(&[4, 2, 1, 1, 1, 1, 1], "cześć".as_bytes());
        let mut message = top_level(&text, &links).unwrap();
        assert_eq!((message.sender_id, message.text.as_deref()), (42, Some("cześć")));

        assert!(!amend(&mut message, &backup(&[4, 2, 1, 1, 1, 16, 2], "❤".as_bytes())));
        assert_eq!(message.reactions[&42], "❤");
        amend(&mut message, &backup(&[4, 2, 1, 1, 1, 16, 2], b""));
        assert!(message.reactions.is_empty());
        amend(&mut message, &backup(&[4, 2, 1, 1, 1, 19, 2, 1], b"po zmianie"));
        assert_eq!(message.text.as_deref(), Some("po zmianie"));
        amend(&mut message, &backup(&[4, 2, 1, 1, 2, 1], b""));
        assert!(message.is_deleted);
        assert!(amend(&mut message, &backup(&[4, 7, 1, 1, 2, 1, 2, 102, 101], b"")));
    }

    #[test]
    fn survives_unknown_and_broken_content() {
        let links = HashMap::new();
        let unknown = top_level(&backup(&[4, 2, 1, 1, 1, 17], b"x"), &links).unwrap();
        assert_eq!(unknown.text.as_deref(), Some(UNSUPPORTED));
        assert!(top_level(&[0xff; 12], &links).is_none());
        assert!(at(&[0x0a, 0x7f, 1], &[1]).is_none());
    }
}
