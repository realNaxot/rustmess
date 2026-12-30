use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use gpui_kit::SharedString;

use crate::lightspeed::Call;

const ENCRYPTED: [i64; 3] = [7, 15, 16];
const GROUPS: [i64; 3] = [2, 8, 16];

#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub id: i64,
    pub title: SharedString,
    pub image_url: Option<SharedString>,
    pub is_group: bool,
    pub encrypted: bool,
    pub unread: bool,
    pub active_ms: i64,
    pub preview: Option<SharedString>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Delivery {
    #[default]
    Confirmed,
    Sending,
    Sent,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Message {
    pub id: String,
    pub otid: Option<i64>,
    pub text: Option<SharedString>,
    pub sender_id: i64,
    pub sender: Option<SharedString>,
    pub is_sender: bool,
    pub is_event: bool,
    pub is_deleted: bool,
    pub timestamp: DateTime<Utc>,
    pub attachments: Vec<Attachment>,
    pub reactions: BTreeMap<i64, String>,
    pub quoted: Option<SharedString>,
    pub delivery: Delivery,
    pub seen_by: Vec<SharedString>,
    pub is_read: bool,
    pub is_delivered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Image,
    Video,
    Audio,
    Link,
    File,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Attachment {
    pub kind: Kind,
    pub url: Option<SharedString>,
    pub filename: Option<SharedString>,
    pub size: Option<(f32, f32)>,
}

#[derive(Default)]
struct Participant {
    nickname: Option<SharedString>,
    read_ms: i64,
    delivered_ms: i64,
}

#[derive(Default)]
struct Thread {
    name: Option<SharedString>,
    picture: Option<SharedString>,
    kind: i64,
    active_ms: i64,
    read_ms: i64,
    preview: Option<SharedString>,
    members: HashMap<i64, Participant>,
    messages: BTreeMap<(i64, String), Message>,
    has_older: bool,
}

struct Contact {
    name: SharedString,
    picture: Option<SharedString>,
}

#[derive(Default)]
pub struct Store {
    me: i64,
    contacts: HashMap<i64, Contact>,
    threads: HashMap<i64, Thread>,
}

fn text(call: &Call, ix: usize) -> Option<SharedString> {
    call.str(ix).map(|text| text.to_owned().into())
}

impl Store {
    pub fn new(me: i64) -> Self {
        Self { me, ..Default::default() }
    }

    pub fn me(&self) -> i64 {
        self.me
    }

    pub fn contact_name(&self, thread: i64, actor: i64) -> Option<SharedString> {
        if actor == self.me {
            return Some("You".into());
        }
        self.threads
            .get(&thread)
            .and_then(|t| t.members.get(&actor))
            .and_then(|p| p.nickname.clone())
            .or_else(|| self.contacts.get(&actor).map(|c| c.name.clone()))
    }

    pub fn apply(&mut self, calls: &[Call]) {
        for call in calls {
            self.apply_one(call);
        }
    }

    fn apply_one(&mut self, call: &Call) -> Option<()> {
        match call.name.as_str() {
            "deleteThenInsertThread" | "updateOrInsertThread" => {
                let thread = self.threads.entry(call.int(7)?).or_default();
                thread.active_ms = call.int(0).unwrap_or(thread.active_ms);
                thread.read_ms = call.int(1).unwrap_or(thread.read_ms);
                thread.preview = text(call, 2).or(thread.preview.take());
                thread.name = text(call, 3).or(thread.name.take());
                thread.picture = text(call, 4).or(thread.picture.take());
                thread.kind = call.int(9).unwrap_or(thread.kind);
            }
            "deleteThread" => {
                self.threads.remove(&call.int(0)?);
            }
            "markThreadRead" => {
                self.threads.get_mut(&call.int(1)?)?.read_ms = call.int(0)?;
            }
            "markThreadReadV2" => {
                self.threads.get_mut(&call.int(0)?)?.read_ms = call.int(1)?;
            }
            "verifyContactRowExists" | "deleteThenInsertContact" => {
                let name = if call.name == "verifyContactRowExists" { 3 } else { 9 };
                let contact = Contact { name: text(call, name)?, picture: text(call, 2) };
                self.contacts.insert(call.int(0)?, contact);
            }
            "addParticipantIdToGroupThread" => {
                let thread = self.threads.entry(call.int(0)?).or_default();
                let participant = thread.members.entry(call.int(1)?).or_default();
                participant.nickname = text(call, 5).or(participant.nickname.take());
                participant.read_ms = participant.read_ms.max(call.int(2).unwrap_or(0));
                participant.delivered_ms = participant.delivered_ms.max(call.int(4).unwrap_or(0));
            }
            "updateReadReceipt" => {
                let (read_ms, thread, contact) = (call.int(0)?, call.int(1)?, call.int(2)?);
                let participant = self.threads.entry(thread).or_default().members.entry(contact).or_default();
                participant.read_ms = participant.read_ms.max(read_ms);
            }
            "updateDeliveryReceipt" => {
                let (delivered_ms, thread, contact) = (call.int(0)?, call.int(1)?, call.int(2)?);
                let participant = self.threads.entry(thread).or_default().members.entry(contact).or_default();
                participant.delivered_ms = participant.delivered_ms.max(delivered_ms);
            }
            "upsertMessage" => self.upsert_message(call)?,
            "deleteMessage" => {
                let thread = self.threads.get_mut(&call.int(0)?)?;
                let id = call.str(1)?;
                thread.messages.retain(|key, _| key.1 != id);
            }
            "insertNewMessageRange" => {
                let thread = self.threads.entry(call.int(0)?).or_default();
                if !ENCRYPTED.contains(&thread.kind) {
                    thread.has_older = call.bool(7);
                }
            }
            "insertBlobAttachment" => {
                let kind = match call.int(29) {
                    Some(1..=3) => Kind::Image,
                    Some(4) => Kind::Video,
                    Some(5) => Kind::Audio,
                    _ => Kind::File,
                };
                let (full, preview) = (text(call, 3), text(call, 8));
                let attachment = Attachment {
                    kind,
                    url: if kind == Kind::Image { preview.or(full) } else { full.or(preview) },
                    filename: text(call, 0),
                    size: call.int(14).zip(call.int(15)).map(|(w, h)| (w as f32, h as f32)),
                };
                self.attach(call.int(27)?, call.str(32)?, attachment);
            }
            "insertXmaAttachment" => {
                let attachment = Attachment {
                    kind: Kind::Link,
                    url: text(call, 57),
                    filename: text(call, 58),
                    size: None,
                };
                self.attach(call.int(25)?, call.str(30)?, attachment);
            }
            "upsertReaction" => {
                let (actor, reaction) = (call.int(3)?, call.str(4)?.to_owned());
                self.message(call.int(0)?, call.str(2)?)?.reactions.insert(actor, reaction);
            }
            "deleteReaction" => {
                let actor = call.int(2)?;
                self.message(call.int(0)?, call.str(1)?)?.reactions.remove(&actor);
            }
            _ => {}
        }
        Some(())
    }

    fn upsert_message(&mut self, call: &Call) -> Option<()> {
        let (time, id, sender) = (call.int(5)?, call.str(8)?.to_owned(), call.int(10)?);
        let me = self.me;
        let thread = self.threads.entry(call.int(3)?).or_default();
        let otid = call.str(9).and_then(|otid| otid.parse().ok());
        thread.messages.retain(|_, message| {
            message.delivery == Delivery::Confirmed || message.otid.is_none() || message.otid != otid
        });
        let message = Message {
            id: id.clone(),
            otid,
            text: text(call, 0),
            sender_id: sender,
            is_sender: sender == me,
            is_event: call.bool(12),
            is_deleted: call.bool(17),
            timestamp: DateTime::from_timestamp_millis(time)?,
            quoted: text(call, 28).or_else(|| text(call, 27)),
            ..Default::default()
        };
        if time > thread.active_ms {
            thread.active_ms = time;
            thread.preview = message.text.clone().or(Some("Attachment".into()));
            if sender == me {
                thread.read_ms = time;
            }
        }
        thread.messages.insert((time, id), message);
        Some(())
    }

    fn message(&mut self, thread: i64, id: &str) -> Option<&mut Message> {
        let messages = &mut self.threads.get_mut(&thread)?.messages;
        messages.values_mut().rev().find(|message| message.id == id)
    }

    fn attach(&mut self, thread: i64, id: &str, attachment: Attachment) {
        if let Some(message) = self.message(thread, id)
            && !message.attachments.contains(&attachment)
        {
            message.attachments.push(attachment);
        }
    }

    pub fn add_backup(&mut self, thread: i64, page: Vec<Message>, has_older: bool, latest: bool) {
        let me = self.me;
        let Some(thread) = self.threads.get_mut(&thread) else { return };
        let key = |message: &Message| (message.timestamp.timestamp_millis(), message.id.clone());
        let overlaps = page.iter().any(|message| thread.messages.contains_key(&key(message)));
        if latest {
            if !overlaps {
                thread.messages.retain(|_, message| message.delivery != Delivery::Confirmed);
            }
            if let Some(message) = page.iter().max_by_key(|message| message.timestamp) {
                thread.preview = message.text.clone().or(Some("Attachment".into()));
            }
        }
        if !overlaps || !latest {
            thread.has_older =
                has_older && page.iter().any(|m| !thread.messages.contains_key(&key(m)));
        }
        for mut message in page {
            message.is_sender = message.sender_id == me;
            let local = format!("local-{}", message.id);
            thread.messages.retain(|key, _| key.1 != local);
            thread.messages.insert(key(&message), message);
        }
    }

    pub fn peer(&self, thread: i64) -> Option<i64> {
        let thread = self.threads.get(&thread).filter(|row| !GROUPS.contains(&row.kind))?;
        thread.members.keys().copied().find(|member| *member != self.me)
    }

    pub fn add_local(&mut self, thread: i64, otid: i64, text: SharedString) {
        let me = self.me;
        let Some(thread) = self.threads.get_mut(&thread) else { return };
        let now = Utc::now();
        let message = Message {
            id: format!("local-{otid}"),
            otid: Some(otid),
            text: Some(text),
            sender_id: me,
            is_sender: true,
            timestamp: now,
            delivery: Delivery::Sending,
            ..Default::default()
        };
        let last = thread.messages.keys().next_back().map_or(0, |key| key.0);
        let time = now.timestamp_millis().max(last + 1);
        thread.messages.insert((time, message.id.clone()), message);
    }

    pub fn mark_sent(&mut self, otid: i64) {
        if let Some(message) = self.local(otid) {
            message.delivery = Delivery::Sent;
        }
    }

    pub fn take_local(&mut self, otid: i64) -> Option<(i64, SharedString)> {
        let text = self.local(otid)?.text.clone()?;
        let id = format!("local-{otid}");
        let (thread, row) = self
            .threads
            .iter_mut()
            .find(|(_, thread)| thread.messages.keys().any(|key| key.1 == id))?;
        row.messages.retain(|key, _| key.1 != id);
        Some((*thread, text))
    }

    fn local(&mut self, otid: i64) -> Option<&mut Message> {
        self.threads
            .values_mut()
            .flat_map(|thread| thread.messages.values_mut())
            .find(|message| message.otid == Some(otid) && message.delivery != Delivery::Confirmed)
    }

    pub fn mark_read(&mut self, thread: i64) {
        if let Some(thread) = self.threads.get_mut(&thread) {
            thread.read_ms = thread.active_ms;
        }
    }

    pub fn mark_peer_read(&mut self, peer: i64, read_ms: i64) {
        let me = self.me;
        for thread in self.threads.values_mut() {
            if GROUPS.contains(&thread.kind) {
                continue;
            }
            let other = thread.members.keys().copied().find(|member| *member != me);
            if other == Some(peer) {
                let participant = thread.members.entry(peer).or_default();
                participant.read_ms = participant.read_ms.max(read_ms);
            }
        }
    }

    pub fn set_reaction(&mut self, thread: i64, message_id: &str, actor: i64, reaction: &str) {
        if let Some(message) = self.message(thread, message_id) {
            if reaction.is_empty() {
                message.reactions.remove(&actor);
            } else {
                message.reactions.insert(actor, reaction.to_owned());
            }
        }
    }

    pub fn chats(&self) -> Vec<Chat> {
        let mut chats: Vec<Chat> = self
            .threads
            .iter()
            .filter(|(_, thread)| thread.kind != 0 && thread.active_ms > 0)
            .map(|(id, thread)| self.chat(*id, thread))
            .collect();
        chats.sort_by_key(|chat| (std::cmp::Reverse(chat.active_ms), chat.id));
        chats
    }

    fn chat(&self, id: i64, thread: &Thread) -> Chat {
        let is_group = GROUPS.contains(&thread.kind);
        let other = thread.members.keys().copied().find(|member| *member != self.me);
        let person = (!is_group).then(|| other.unwrap_or(id));
        let contact = person.and_then(|person| self.contacts.get(&person));
        let nickname = person.and_then(|person| thread.members.get(&person)?.nickname.clone());
        let encrypted = ENCRYPTED.contains(&thread.kind);
        Chat {
            id,
            title: thread
                .name
                .clone()
                .or(nickname)
                .or_else(|| contact.map(|contact| contact.name.clone()))
                .unwrap_or_else(|| "Chat".into()),
            image_url: thread
                .picture
                .clone()
                .or_else(|| contact.and_then(|contact| contact.picture.clone())),
            is_group,
            encrypted,
            unread: thread.active_ms > thread.read_ms,
            active_ms: thread.active_ms,
            preview: thread
                .preview
                .clone()
                .or_else(|| encrypted.then(|| "Encrypted chat".into())),
        }
    }

    pub fn messages(&self, thread: i64) -> Vec<Message> {
        let Some(row) = self.threads.get(&thread) else { return Vec::new() };
        let me = self.me;
        let max_read = row
            .members
            .iter()
            .filter(|(id, _)| **id != me)
            .map(|(_, p)| p.read_ms)
            .max()
            .unwrap_or(0);
        let max_delivered = row
            .members
            .iter()
            .filter(|(id, _)| **id != me)
            .map(|(_, p)| p.delivered_ms)
            .max()
            .unwrap_or(0);
        let mut messages: Vec<Message> = row
            .messages
            .values()
            .cloned()
            .map(|mut message| {
                let nickname =
                    row.members.get(&message.sender_id).and_then(|p| p.nickname.clone());
                message.sender = nickname.or_else(|| {
                    self.contacts.get(&message.sender_id).map(|contact| contact.name.clone())
                });
                let ts = message.timestamp.timestamp_millis();
                if message.is_sender && !message.is_event {
                    message.is_read = max_read >= ts && max_read > 0;
                    message.is_delivered = max_delivered >= ts && max_delivered > 0;
                }
                message
            })
            .collect();

        for (&contact_id, participant) in &row.members {
            if contact_id == me || participant.read_ms <= 0 {
                continue;
            }
            if let Some(target) = messages.iter_mut().rev().find(|m| {
                !m.is_event && m.timestamp.timestamp_millis() <= participant.read_ms
            }) {
                let name = participant
                    .nickname
                    .clone()
                    .or_else(|| self.contacts.get(&contact_id).map(|c| c.name.clone()))
                    .unwrap_or_else(|| "Someone".into());
                target.seen_by.push(name);
            }
        }
        for message in &mut messages {
            message.seen_by.sort();
        }
        messages
    }

    pub fn oldest(&self, thread: i64) -> Option<(i64, String)> {
        let thread = self.threads.get(&thread).filter(|thread| thread.has_older)?;
        thread
            .messages
            .iter()
            .find(|(_, message)| message.delivery == Delivery::Confirmed)
            .map(|(key, _)| key.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lightspeed::calls;
    use serde_json::{Value, json};

    fn int(value: i64) -> Value {
        json!([19, value.to_string()])
    }

    fn call(name: &str, args: &[(usize, Value)]) -> Value {
        let mut out = vec![json!([9]); 90];
        for (ix, value) in args {
            out[*ix] = value.clone();
        }
        let mut step = vec![json!(5), json!(name)];
        step.extend(out);
        json!(step)
    }

    fn apply(store: &mut Store, steps: Vec<Value>) {
        store.apply(&calls(&json!({ "step": steps }).to_string()));
    }

    fn message(id: &str, time: i64, sender: i64, otid: &str) -> Value {
        call(
            "upsertMessage",
            &[
                (0, json!("hej")),
                (3, int(7)),
                (5, int(time)),
                (8, json!(id)),
                (9, json!(otid)),
                (10, int(sender)),
            ],
        )
    }

    fn store() -> Store {
        let mut store = Store::new(1);
        apply(
            &mut store,
            vec![
                call(
                    "deleteThenInsertThread",
                    &[(0, int(100)), (1, int(100)), (3, json!("Grupa")), (7, int(7)), (9, int(2))],
                ),
                call("updateOrInsertThread", &[(0, int(50)), (7, int(8)), (9, int(15))]),
                call("addParticipantIdToGroupThread", &[(0, int(8)), (1, int(1))]),
                call("addParticipantIdToGroupThread", &[(0, int(8)), (1, int(2))]),
                call("verifyContactRowExists", &[(0, int(2)), (3, json!("Ala"))]),
            ],
        );
        store
    }

    #[test]
    fn names_encrypted_chats_after_the_other_person() {
        let chats = store().chats();
        assert_eq!(chats[0].title.as_ref(), "Grupa");
        assert!(!chats[0].unread && !chats[0].encrypted);
        assert_eq!(chats[1].title.as_ref(), "Ala");
        assert!(chats[1].encrypted && chats[1].unread);
    }

    #[test]
    fn incoming_message_bumps_and_marks_unread() {
        let mut store = store();
        apply(&mut store, vec![message("m1", 200, 2, "5")]);
        assert!(store.chats()[0].unread);
        assert_eq!(store.messages(7)[0].sender.as_deref(), Some("Ala"));
        store.mark_read(7);
        assert!(!store.chats()[0].unread);
    }

    #[test]
    fn server_copy_replaces_the_local_one() {
        let mut store = store();
        store.add_local(7, 77, "hej".into());
        store.mark_sent(77);
        assert_eq!(store.messages(7)[0].delivery, Delivery::Sent);
        apply(&mut store, vec![message("m2", 300, 1, "77")]);
        let messages = store.messages(7);
        assert_eq!((messages.len(), messages[0].id.as_str()), (1, "m2"));
    }

    #[test]
    fn backup_pages_join_without_gaps() {
        let mut store = store();
        let page = |times: &[i64]| {
            let at = |time: &i64| Message {
                id: time.to_string(),
                sender_id: 1,
                timestamp: DateTime::from_timestamp_millis(*time).unwrap(),
                ..Default::default()
            };
            times.iter().map(at).collect::<Vec<_>>()
        };
        assert_eq!(store.peer(8), Some(2));
        store.add_backup(8, page(&[30, 40]), true, true);
        assert_eq!(store.oldest(8), Some((30, "30".into())));
        store.add_backup(8, page(&[10, 20, 30]), false, false);
        store.add_backup(8, page(&[40, 50]), true, true);
        assert_eq!(store.messages(8).len(), 5);
        assert!(store.messages(8)[0].is_sender && store.oldest(8).is_none());
        store.add_backup(8, page(&[90]), true, true);
        assert_eq!((store.messages(8).len(), store.oldest(8).unwrap().0), (1, 90));
    }

    #[test]
    fn failed_message_gives_its_text_back() {
        let mut store = store();
        store.add_local(7, 77, "ważne".into());
        assert_eq!(store.take_local(77), Some((7, "ważne".into())));
        assert!(store.messages(7).is_empty());
    }

    #[test]
    fn sets_and_removes_reactions() {
        let mut store = store();
        apply(&mut store, vec![message("m1", 200, 2, "5")]);
        store.set_reaction(7, "m1", 1, "👍");
        assert_eq!(store.messages(7)[0].reactions.get(&1).map(String::as_str), Some("👍"));
        store.set_reaction(7, "m1", 1, "");
        assert!(store.messages(7)[0].reactions.is_empty());
    }

    #[test]
    fn tracks_read_and_delivery_receipts() {
        let mut store = store();
        apply(
            &mut store,
            vec![
                message("m1", 100, 1, "1"),
                message("m2", 200, 1, "2"),
                call("verifyContactRowExists", &[(0, int(3)), (3, json!("Bob"))]),
                call(
                    "addParticipantIdToGroupThread",
                    &[(0, int(7)), (1, int(2)), (2, int(150)), (4, int(200))],
                ),
                call("updateReadReceipt", &[(0, int(250)), (1, int(7)), (2, int(3))]),
                call("updateDeliveryReceipt", &[(0, int(220)), (1, int(7)), (2, int(3))]),
            ],
        );
        let msgs = store.messages(7);
        assert_eq!(msgs[0].seen_by, vec![SharedString::from("Ala")]);
        assert_eq!(msgs[1].seen_by, vec![SharedString::from("Bob")]);
        assert!(msgs[0].is_read && msgs[0].is_delivered);
        assert!(msgs[1].is_read && msgs[1].is_delivered);

        // Encrypted 1-on-1 peer read receipt
        let mut msg = Message {
            id: "e1".into(),
            sender_id: 1,
            is_sender: true,
            timestamp: DateTime::from_timestamp_millis(300).unwrap(),
            ..Default::default()
        };
        msg.text = Some("secret".into());
        store.add_backup(8, vec![msg], false, true);
        store.mark_peer_read(2, 350);
        let enc_msgs = store.messages(8);
        assert_eq!(enc_msgs[0].seen_by, vec![SharedString::from("Ala")]);
        assert!(enc_msgs[0].is_read);
    }

    #[test]
    fn older_history_is_offered_only_when_it_exists() {
        let mut store = store();
        apply(&mut store, vec![message("m1", 200, 2, "5")]);
        assert_eq!(store.oldest(7), None);
        apply(&mut store, vec![call("insertNewMessageRange", &[(0, int(7)), (7, json!(true))])]);
        assert_eq!(store.oldest(7), Some((200, "m1".into())));
    }
}
