use std::{
    collections::HashMap,
    fs,
    ops::Range,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::Duration,
};

use chrono::{DateTime, Local, Utc};
use futures::StreamExt;
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable, Theme, ThemeMode, TitleBar,
        avatar::Avatar,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        menu::{ContextMenuExt, PopupMenuItem},
        scroll::ScrollableElement,
        tooltip::Tooltip,
    },
    prelude::FluentBuilder,
    *,
};
use ureq::Agent;

use crate::{
    audio,
    backup::{Backup, Keys},
    e2ee::{self, Device, Login, Outgoing, Payload},
    emoji,
    images,
    media::{self, MediaKind, PendingMedia},
    messenger::{self, Command, Connection, Event, Tokens},
    session::{self, Session},
    store::{Attachment, Chat, Delivery, Kind, Message, Store},
    sync,
};

const CREDENTIALS: &str = "https://www.facebook.com";
const CHAT_KEYS: &str = "https://www.facebook.com/messages/e2ee";
const DEVICE_KEY: &str = "https://www.facebook.com/messages/device";
const CHAT_ROW: Pixels = px(64.);
const IMAGE_MAX: f32 = 320.;
const FIRST_SCREEN: usize = 20;
const OWN_BUBBLE: u32 = 0x0866ff;

struct Thread {
    messages: Vec<Message>,
    list: ListState,
    loading: bool,
    draft: SharedString,
    synced_ms: i64,
}

impl Thread {
    fn set_messages(&mut self, new: Vec<Message>) {
        let (range, count) = sync::splice_range(&self.messages, &new);
        self.list.splice(range.clone(), count);
        let next = range.start + count;
        if next < new.len() {
            self.list.remeasure_items(next..next + 1);
        }
        self.messages = new;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThemePreference {
    System,
    Light,
    Dark,
}

impl ThemePreference {
    fn path() -> Option<PathBuf> {
        Some(std::env::home_dir()?.join(".rustmess").join("theme"))
    }

    fn load() -> Self {
        let Some(path) = Self::path() else { return Self::System };
        match fs::read_to_string(path).ok().as_deref().map(str::trim) {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::System,
        }
    }

    fn save(self) {
        let Some(path) = Self::path() else { return };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).ok();
        }
        let value = match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        };
        fs::write(path, value).ok();
    }

    fn apply(self, window: &mut Window, cx: &mut App) {
        match self {
            Self::System => Theme::sync_system_appearance(Some(window), cx),
            Self::Light => Theme::change(ThemeMode::Light, Some(window), cx),
            Self::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EmojiTarget {
    Reaction { thread: i64, message_id: String, own: bool },
    Composer,
}

const EMOJI_COLS: usize = 8;

pub struct RustMess {
    agent: Agent,
    store: Store,
    connection: Option<Connection>,
    session: Option<Session>,
    tokens: Option<Tokens>,
    login: Option<Login>,
    outbox: Option<mpsc::Sender<Outgoing>>,
    keys: Option<Keys>,
    backup: Option<Arc<Backup>>,
    stale_keys: bool,
    busy: bool,
    error: Option<SharedString>,
    offline: Option<SharedString>,
    theme_pref: ThemePreference,
    reacting_to: Option<(i64, String)>,
    emoji_picker: Option<EmojiTarget>,
    emoji_category: emoji::Category,
    emoji_search: Entity<InputState>,
    emoji_scroll: UniformListScrollHandle,
    attachments: Vec<PendingMedia>,
    recorder: Option<audio::Recorder>,
    recording_task: Task<()>,
    uploading: bool,

    chats: Vec<Chat>,
    visible: Vec<usize>,
    chat_scroll: UniformListScrollHandle,
    threads: HashMap<i64, Thread>,
    selected: Option<i64>,

    search: Entity<InputState>,
    composer: Entity<TextareaState>,
    events: Task<()>,
    outbox_events: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl RustMess {
    pub fn new(agent: Agent, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme_pref = ThemePreference::load();
        theme_pref.apply(window, cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search chats"));
        let emoji_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search emojis…"));
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("Write a message")
        });
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refilter(cx);
                    cx.notify();
                }
            }),
            cx.subscribe_in(&emoji_search, window, |_, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                    this.send(window, cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| this.mark_read(window, cx)),
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.theme_pref == ThemePreference::System {
                    Theme::sync_system_appearance(Some(window), cx);
                    cx.notify();
                }
            }),
        ];

        let saved = cx.read_credentials(CREDENTIALS);
        let saved_keys = cx.read_credentials(CHAT_KEYS);
        cx.spawn_in(window, async move |this, cx| {
            let session = saved
                .await
                .ok()
                .flatten()
                .and_then(|(_, json)| serde_json::from_slice::<Session>(&json).ok());
            let keys = saved_keys
                .await
                .ok()
                .flatten()
                .and_then(|(_, json)| serde_json::from_slice::<Keys>(&json).ok());
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.keys = keys;
                if let Some(session) = session {
                    this.start(session, window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();

        Self {
            agent,
            store: Store::default(),
            connection: None,
            session: None,
            tokens: None,
            login: None,
            outbox: None,
            keys: None,
            backup: None,
            stale_keys: false,
            busy: true,
            error: None,
            offline: None,
            theme_pref,
            reacting_to: None,
            emoji_picker: None,
            emoji_category: emoji::Category::Smileys,
            emoji_search,
            emoji_scroll: UniformListScrollHandle::new(),
            attachments: Vec::new(),
            recorder: None,
            recording_task: Task::ready(()),
            uploading: false,
            chats: Vec::new(),
            visible: Vec::new(),
            chat_scroll: UniformListScrollHandle::new(),
            threads: HashMap::new(),
            selected: None,
            search,
            composer,
            events: Task::ready(()),
            outbox_events: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    fn sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        self.error = None;
        cx.notify();
        let login = cx.background_spawn(async { session::login() });
        cx.spawn_in(window, async move |this, cx| {
            let result = login.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(Some(session)) => {
                        this.save(CREDENTIALS, &session, cx);
                        this.start(session, window, cx);
                    }
                    Ok(None) => {}
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn unlock(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else { return };
        self.busy = true;
        self.error = None;
        cx.notify();
        let unlock = cx.background_spawn(async move { session::unlock(&session) });
        cx.spawn(async move |this, cx| {
            let result = unlock.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(Some(keys)) => {
                        this.save(CHAT_KEYS, &keys, cx);
                        this.keys = Some(keys);
                        this.stale_keys = false;
                        this.threads.values_mut().for_each(|thread| thread.synced_ms = 0);
                        this.open_backup();
                        this.refresh(cx);
                    }
                    Ok(None) => {}
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_backup(&mut self) {
        self.backup = None;
        if let (Some(session), Some(tokens), Some(keys)) = (&self.session, &self.tokens, &self.keys)
            && keys.user == self.store.me().to_string()
        {
            let agent = self.agent.clone();
            let backup = Backup::new(agent, session.clone(), keys.clone(), tokens.clone());
            self.backup = Some(Arc::new(backup));
        }
    }

    fn open_outbox(&mut self, register: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(session), Some(login)) = (self.session.clone(), self.login.clone()) else {
            return;
        };
        if self.outbox.is_some() || self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let agent = self.agent.clone();
        let saved = cx.read_credentials(DEVICE_KEY);
        self.outbox_events = cx.spawn_in(window, async move |this, cx| {
            let opened: anyhow::Result<Option<Device>> = async {
                let key: [u8; 32] = match saved.await? {
                    Some((_, key)) => key.as_slice().try_into()?,
                    None if register => {
                        let key: [u8; 32] = rand::random();
                        cx.update(|_, cx| cx.write_credentials(DEVICE_KEY, "RustMess", &key))?
                            .await?;
                        key
                    }
                    None => return Ok(None),
                };
                let open = cx.background_spawn(async move {
                    let mut device = Device::open(key, login.user)?;
                    if register && !device.registered() {
                        device.register(&agent, &session, &login)?;
                    }
                    Ok(Some(device).filter(Device::registered))
                });
                open.await
            }
            .await;
            let agent = this.read_with(cx, |this, _| this.agent.clone());
            let events = this.update(cx, |this, cx| {
                this.busy = false;
                cx.notify();
                match opened {
                    Ok(device) => device.map(|device| {
                        let (outbox, events) = e2ee::start(device, agent.expect("app alive"));
                        this.outbox = Some(outbox);
                        events
                    }),
                    Err(error) => {
                        this.error = Some(format!("{error:#}").into());
                        None
                    }
                }
            });
            let Ok(Some(mut events)) = events else { return };
            while let Some(event) = events.next().await {
                if this.update_in(cx, |this, window, cx| this.on_event(event, window, cx)).is_err()
                {
                    break;
                }
            }
        });
    }

    fn save(&mut self, place: &str, secret: &impl serde::Serialize, cx: &mut Context<Self>) {
        let Ok(json) = serde_json::to_vec(secret) else { return };
        let saved = cx.write_credentials(place, "RustMess", &json);
        cx.spawn(async move |this, cx| {
            if let Err(error) = saved.await {
                this.update(cx, |this, cx| {
                    this.error = Some(format!("Could not save credentials: {error}").into());
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn start(&mut self, session: Session, window: &mut Window, cx: &mut Context<Self>) {
        self.session = Some(session.clone());
        let mut connection = messenger::connect(self.agent.clone(), session);
        let events = connection.events.take();
        self.connection = Some(connection);
        self.events = cx.spawn_in(window, async move |this, cx| {
            let Some(mut events) = events else { return };
            while let Some(event) = events.next().await {
                if this.update_in(cx, |this, window, cx| this.on_event(event, window, cx)).is_err()
                {
                    break;
                }
            }
        });
    }

    fn sign_out(&mut self, reason: Option<String>, cx: &mut Context<Self>) {
        self.connection = None;
        self.session = None;
        self.tokens = None;
        self.login = None;
        self.outbox = None;
        self.outbox_events = Task::ready(());
        self.backup = None;
        if reason.is_none() {
            self.keys = None;
            cx.delete_credentials(CHAT_KEYS).detach_and_log_err(cx);
        }
        self.store = Store::default();
        self.chats.clear();
        self.visible.clear();
        self.threads.clear();
        self.selected = None;
        self.offline = None;
        self.error = reason.map(Into::into);
        cx.delete_credentials(CREDENTIALS).detach_and_log_err(cx);
        cx.notify();
    }

    fn on_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Ready { user, tokens, login } => {
                if self.store.me() != user {
                    self.store = Store::new(user);
                }
                self.tokens = Some(tokens);
                self.login = Some(login);
                self.open_backup();
                self.open_outbox(false, window, cx);
            }
            Event::Calls(calls) => {
                self.store.apply(&calls);
                for call in calls.iter().filter(|call| call.name == "insertNewMessageRange") {
                    if let Some(thread) = call.int(0).and_then(|id| self.threads.get_mut(&id)) {
                        thread.loading = false;
                    }
                }
                self.refresh(cx);
                self.mark_read(window, cx);
            }
            Event::Online => self.offline = None,
            Event::Offline(reason) => {
                self.offline = Some(reason.into());
                self.threads.values_mut().for_each(|thread| thread.loading = false);
            }
            Event::SignedOut(reason) => self.sign_out(Some(reason), cx),
            Event::Sent(otid) => {
                self.store.mark_sent(otid);
                self.error = None;
                self.refresh(cx);
            }
            Event::SendFailed { otid, message } => {
                eprintln!("send failed (otid={otid}): {message}");
                if let Some((thread, text)) = self.store.take_local(otid) {
                    self.restore_draft(thread, &text, window, cx);
                }
                self.error = Some(message.into());
                self.refresh(cx);
            }
            Event::PeerRead { peer, at_ms } => {
                self.store.mark_peer_read(peer, at_ms);
                self.refresh(cx);
            }
            Event::DeviceRemoved => self.outbox = None,
        }
        cx.notify();
    }

    fn command(&self, command: Command) {
        if let Some(connection) = &self.connection {
            connection.commands.send(command).ok();
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let chats = self.store.chats();
        if self.chats != chats {
            self.chats = chats;
            self.refilter(cx);
        }
        if let Some(id) = self.selected
            && let Some(thread) = self.threads.get_mut(&id)
        {
            thread.set_messages(self.store.messages(id));
        }
        self.sync_encrypted(cx);
        cx.notify();
    }

    fn refilter(&mut self, cx: &App) {
        let query = self.search.read(cx).value().trim().to_lowercase();
        self.visible = (0..self.chats.len())
            .filter(|&ix| self.chats[ix].title.to_lowercase().contains(&query))
            .collect();
    }

    fn selected_chat(&self) -> Option<&Chat> {
        let id = self.selected?;
        self.chats.iter().find(|chat| chat.id == id)
    }

    fn select(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected == Some(id) {
            return;
        }
        let draft = self.composer.read(cx).value();
        if let Some(thread) = self.selected.and_then(|id| self.threads.get_mut(&id)) {
            thread.draft = draft;
        }
        let thread = self.threads.entry(id).or_insert_with(|| {
            let list = ListState::new(0, ListAlignment::Bottom, px(600.));
            let this = cx.weak_entity();
            list.set_scroll_handler(move |event, _, cx| {
                if event.visible_range.start < 8 {
                    this.update(cx, |this, cx| this.load_older(id, cx)).ok();
                }
            });
            Thread {
                messages: Vec::new(),
                list,
                loading: false,
                draft: SharedString::default(),
                synced_ms: 0,
            }
        });
        let draft = thread.draft.clone();
        self.composer.update(cx, |composer, cx| {
            composer.set_value(draft, window, cx);
            composer.focus(window, cx);
        });
        self.selected = Some(id);
        self.error = None;
        self.refresh(cx);
        if self.threads[&id].messages.len() < FIRST_SCREEN {
            self.load_older(id, cx);
        }
        self.mark_read(window, cx);
    }

    fn mark_read(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(chat) = self.selected_chat() else { return };
        if !chat.unread || !window.is_window_active() {
            return;
        }
        let (thread, up_to_ms) = (chat.id, chat.active_ms);
        if chat.encrypted {
            if self.threads[&thread].messages.is_empty() {
                return;
            }
        } else {
            self.command(Command::MarkRead { thread, up_to_ms });
        }
        self.store.mark_read(thread);
        self.refresh(cx);
    }

    fn sync_encrypted(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.selected_chat().filter(|chat| chat.encrypted) else { return };
        let (id, active_ms) = (chat.id, chat.active_ms);
        let Some(peer) = self.store.peer(id).filter(|_| self.backup.is_some()) else { return };
        let Some(thread) = self.threads.get_mut(&id) else { return };
        if thread.loading || thread.synced_ms >= active_ms {
            return;
        }
        let delays: &'static [u64] = if thread.synced_ms == 0 { &[0] } else { &[2, 8] };
        thread.synced_ms = active_ms;
        thread.loading = true;
        cx.spawn(async move |this, cx| {
            for seconds in delays {
                cx.background_executor().timer(Duration::from_secs(*seconds)).await;
                let Ok(newest) = Self::load_backup(&this, id, peer, None, cx).await else { break };
                if newest >= active_ms {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                if let Some(thread) = this.threads.get_mut(&id) {
                    thread.loading = false;
                }
                this.refresh(cx);
            })
            .ok();
        })
        .detach();
    }

    async fn load_backup(
        this: &WeakEntity<Self>,
        id: i64,
        peer: i64,
        before_ms: Option<i64>,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<i64> {
        let backup = this.read_with(cx, |this, _| this.backup.clone())?;
        let Some(backup) = backup else { anyhow::bail!("No keys") };
        let latest = before_ms.is_none();
        let before_ms = before_ms.unwrap_or_else(|| Utc::now().timestamp_millis());
        let result = cx.background_spawn(async move { backup.fetch(peer, before_ms) }).await;
        this.update(cx, |this, cx| match result {
            Ok(page) => {
                let times = page.messages.iter().map(|m| m.timestamp.timestamp_millis());
                let newest = times.max().unwrap_or(0);
                this.stale_keys |= page.missing_keys;
                this.store.add_backup(id, page.messages, page.has_older, latest);
                this.refresh(cx);
                Ok(newest)
            }
            Err(error) => {
                this.stale_keys = true;
                this.error = Some(error.to_string().into());
                cx.notify();
                Err(error)
            }
        })?
    }

    fn load_older(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some((before_ms, before_id)) = self.store.oldest(id) else { return };
        let Some(thread) = self.threads.get_mut(&id).filter(|thread| !thread.loading) else {
            return;
        };
        if self.offline.is_some() {
            return;
        }
        thread.loading = true;
        if self.selected_chat().is_some_and(|chat| chat.id == id && chat.encrypted) {
            let peer = self.store.peer(id);
            cx.spawn(async move |this, cx| {
                if let Some(peer) = peer {
                    Self::load_backup(&this, id, peer, Some(before_ms), cx).await.ok();
                }
                this.update(cx, |this, cx| {
                    if let Some(thread) = this.threads.get_mut(&id) {
                        thread.loading = false;
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
            return;
        }
        self.command(Command::Older { thread: id, before_ms, before_id });
        cx.notify();
    }

    fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Select photos, videos, or files".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let loaded = cx
                .background_spawn(async move {
                    paths.into_iter().map(|p| PendingMedia::from_path(&p)).collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                for item in loaded {
                    match item {
                        Ok(media) => this.attachments.push(media),
                        Err(err) => this.error = Some(err.to_string().into()),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_recording(&mut self, cx: &mut Context<Self>) {
        if self.recorder.is_some() {
            return;
        }
        match audio::Recorder::start() {
            Ok(recorder) => {
                self.error = None;
                self.recorder = Some(recorder);
                self.recording_task = cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_millis(150)).await;
                        let keep_going = this
                            .update(cx, |this, cx| {
                                if this.recorder.is_some() {
                                    cx.notify();
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if !keep_going {
                            break;
                        }
                    }
                });
                cx.notify();
            }
            Err(err) => {
                self.error = Some(format!("Microphone error: {err:#}").into());
                cx.notify();
            }
        }
    }

    fn cancel_recording(&mut self, cx: &mut Context<Self>) {
        self.recorder = None;
        self.recording_task = Task::ready(());
        cx.notify();
    }

    fn send_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(recorder) = self.recorder.take() else { return };
        self.recording_task = Task::ready(());
        if self.selected_chat().filter(|chat| self.can_write(chat)).is_none() {
            return;
        }
        let (samples, sample_rate) = match recorder.take_samples() {
            Ok(data) => data,
            Err(err) => {
                self.error = Some(format!("Voice message failed: {err:#}").into());
                cx.notify();
                return;
            }
        };
        let encoded = cx.background_spawn(async move { audio::encode_voice(samples, sample_rate) });
        cx.spawn_in(window, async move |this, cx| {
            let voice = encoded.await;
            this.update_in(cx, |this, window, cx| {
                this.attachments.push(voice);
                this.send(window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn open_encrypted_attachment(
        &mut self,
        url: &str,
        label: &str,
        kind: Kind,
        cx: &mut Context<Self>,
    ) {
        let Ok(uri) = url.parse::<http_client::Uri>() else {
            self.error = Some("Invalid attachment URL".into());
            cx.notify();
            return;
        };
        let agent = self.agent.clone();
        let fallback_ext = match kind {
            Kind::Image => "jpg",
            Kind::Video => "mp4",
            Kind::Audio => "ogg",
            _ => "bin",
        };
        let safe_name: String = label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let filename = if safe_name.contains('.') && !safe_name.ends_with('.') {
            safe_name
        } else {
            format!("{safe_name}.{fallback_ext}")
        };
        let task = cx.background_spawn(async move {
            let bytes = images::fetch_and_decrypt(&agent, &uri)?;
            let dir = std::env::temp_dir().join("rustmess-media");
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!("{:08x}-{filename}", rand::random::<u32>()));
            fs::write(&path, bytes)?;
            open::that_detached(&path)?;
            anyhow::Ok(())
        });
        cx.spawn(async move |this, cx| {
            if let Err(err) = task.await {
                this.update(cx, |this, cx| {
                    this.error = Some(format!("Could not open attachment: {err:#}").into());
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value();
        let Some(chat) = self.selected_chat().filter(|chat| self.can_write(chat)) else { return };
        let (thread, encrypted) = (chat.id, chat.encrypted);
        let pending = std::mem::take(&mut self.attachments);
        if text.trim().is_empty() && pending.is_empty() {
            return;
        }
        if !pending.is_empty() {
            let label = if pending.len() == 1 {
                format!("Sending {}…", pending[0].label_or_name())
            } else {
                format!("Sending {} attachments…", pending.len())
            };
            let caption = text.to_string();
            let preview_text: SharedString = if caption.trim().is_empty() {
                label.into()
            } else {
                caption.clone().into()
            };
            self.composer.update(cx, |composer, cx| composer.set_value("", window, cx));
            self.error = None;
            if encrypted {
                if let (Some(outbox), Some(session), Some(login), Some(peer)) =
                    (&self.outbox, &self.session, &self.login, self.store.peer(thread))
                {
                    for (ix, item) in pending.into_iter().enumerate() {
                        let otid = messenger::new_id();
                        let cap = if ix == 0 { caption.clone() } else { String::new() };
                        let local_text: SharedString = if !cap.trim().is_empty() {
                            cap.clone().into()
                        } else {
                            item.label_or_name().into()
                        };
                        self.store.add_local(thread, otid, local_text);
                        outbox
                            .send(Outgoing {
                                session: session.clone(),
                                login: login.clone(),
                                peer,
                                otid,
                                payload: Payload::Media { media: item, caption: cap },
                            })
                            .ok();
                    }
                }
                self.refresh(cx);
                self.threads[&thread].list.scroll_to_end();
                return;
            }
            let (Some(session), Some(tokens)) = (self.session.clone(), self.tokens.clone()) else {
                self.attachments = pending;
                return;
            };
            let otid = messenger::new_id();
            let user = self.store.me();
            let agent = self.agent.clone();
            self.store.add_local(thread, otid, preview_text);
            self.uploading = true;
            self.refresh(cx);
            self.threads[&thread].list.scroll_to_end();
            let upload = cx.background_spawn(async move {
                let mut ids = Vec::with_capacity(pending.len());
                for item in &pending {
                    let fbid = media::upload_mercury(&agent, &session, &tokens, user, thread, item)?;
                    ids.push(fbid);
                }
                anyhow::Ok(ids)
            });
            cx.spawn(async move |this, cx| {
                let result = upload.await;
                this.update(cx, |this, cx| {
                    this.uploading = false;
                    match result {
                        Ok(attachment_ids) => {
                            this.command(Command::SendMedia {
                                thread,
                                otid,
                                attachment_ids,
                                text: caption,
                            });
                        }
                        Err(err) => {
                            eprintln!("media upload failed: {err:#}");
                            this.store.take_local(otid);
                            this.error = Some(format!("{err:#}").into());
                        }
                    }
                    this.refresh(cx);
                })
                .ok();
            })
            .detach();
            return;
        }
        let otid = messenger::new_id();
        self.store.add_local(thread, otid, text.clone());
        let text = text.to_string();
        if !encrypted {
            self.command(Command::Send { thread, otid, text });
        } else if let (Some(outbox), Some(session), Some(login), Some(peer)) =
            (&self.outbox, &self.session, &self.login, self.store.peer(thread))
        {
            let (session, login) = (session.clone(), login.clone());
            outbox.send(Outgoing { session, login, peer, otid, payload: Payload::Text(text) }).ok();
        }
        self.composer.update(cx, |composer, cx| composer.set_value("", window, cx));
        self.refresh(cx);
        self.threads[&thread].list.scroll_to_end();
    }

    fn open_full_emoji_picker(
        &mut self,
        target: EmojiTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.emoji_picker.as_ref() == Some(&target) {
            self.emoji_picker = None;
            cx.notify();
            return;
        }
        let prev = self.reacting_to.take();
        if let Some((thread_id, msg_id)) = prev
            && let Some(t) = self.threads.get_mut(&thread_id)
            && let Some(ix) = t.messages.iter().position(|m| m.id == msg_id)
        {
            t.list.remeasure_items(ix..ix + 1);
        }
        self.emoji_picker = Some(target);
        self.emoji_search.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn pick_emoji(&mut self, glyph: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.emoji_picker.take() else { return };
        match target {
            EmojiTarget::Reaction { thread, message_id, own } => {
                self.react(thread, message_id, own, glyph, cx);
            }
            EmojiTarget::Composer => {
                let current = self.composer.read(cx).value();
                let updated = format!("{current}{glyph}");
                self.composer.update(cx, |composer, cx| {
                    composer.set_value(updated, window, cx);
                    composer.focus(window, cx);
                });
                cx.notify();
            }
        }
    }

    fn render_full_emoji_picker(&self, target: &EmojiTarget, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let query = self.emoji_search.read(cx).value();
        let filtering = !query.trim().is_empty();
        let results = emoji::search(&query, (!filtering).then_some(self.emoji_category));
        let row_count = results.len().div_ceil(EMOJI_COLS);
        let items: Arc<Vec<(String, String)>> = Arc::new(
            results.into_iter().map(|e| (e.glyph.clone(), e.path.clone())).collect(),
        );
        let active_cat = self.emoji_category;
        let title = match target {
            EmojiTarget::Reaction { .. } => "React with an emoji",
            EmojiTarget::Composer => "Insert emoji",
        };

        let grid = uniform_list(
            "emoji-grid",
            row_count,
            cx.processor(move |_this, range: Range<usize>, _, cx| {
                let theme = cx.theme();
                let hover_bg = theme.secondary;
                range
                    .map(|row_ix| {
                        let start = row_ix * EMOJI_COLS;
                        let end = (start + EMOJI_COLS).min(items.len());
                        div()
                            .h(px(34.))
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(items[start..end].iter().enumerate().map(|(col, (glyph, path))| {
                                let glyph_owned = glyph.clone();
                                div()
                                    .id(("ep", row_ix * EMOJI_COLS + col))
                                    .size(px(32.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(move |el| el.bg(hover_bg))
                                    .child(img(SharedString::from(path.clone())).size(px(22.)).object_fit(ObjectFit::Contain))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.pick_emoji(&glyph_owned, window, cx);
                                    }))
                            }))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.emoji_scroll)
        .size_full();

        div()
            .w(px(312.))
            .h(px(340.))
            .flex()
            .flex_col()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .child(
                div()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(
                        Button::new("close-emoji-picker")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::X).xsmall())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emoji_picker = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .pb_2()
                    .child(Input::new(&self.emoji_search).prefix(Icon::new(IconName::Search).small())),
            )
            .child(
                div()
                    .px_2()
                    .pb_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme.border)
                    .children(emoji::Category::ALL.iter().enumerate().map(|(ci, &cat)| {
                        let selected = !filtering && active_cat == cat;
                        let bg: Hsla = if selected { theme.secondary } else { gpui_kit::transparent_black() };
                        div()
                            .id(("ecat", ci))
                            .size(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(bg)
                            .cursor_pointer()
                            .tooltip(move |w, cx| Tooltip::new(cat.label()).build(w, cx))
                            .child(render_emoji(cat.icon_emoji(), 18.))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.emoji_category = cat;
                                this.emoji_search.update(cx, |s, cx| s.set_value("", window, cx));
                                this.emoji_scroll.scroll_to_item(0, ScrollStrategy::Top);
                                cx.notify();
                            }))
                    })),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .py_1()
                    .child(grid)
                    .vertical_scrollbar(&self.emoji_scroll),
            )
    }

    fn toggle_reaction_picker(&mut self, thread_id: i64, message_id: String, cx: &mut Context<Self>) {
        let prev = self.reacting_to.take();
        let next = if prev.as_ref() == Some(&(thread_id, message_id.clone())) {
            None
        } else {
            Some((thread_id, message_id))
        };
        self.reacting_to = next.clone();
        for target in [prev, next].into_iter().flatten() {
            if let Some(thread) = self.threads.get_mut(&target.0)
                && let Some(ix) = thread.messages.iter().position(|m| m.id == target.1)
            {
                thread.list.remeasure_items(ix..ix + 1);
            }
        }
        cx.notify();
    }

    fn react(
        &mut self,
        thread: i64,
        message_id: String,
        target_from_me: bool,
        emoji: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chats.iter().find(|c| c.id == thread).cloned() else { return };
        if !self.can_write(&chat) {
            return;
        }
        let me = self.store.me();
        let existing = self
            .threads
            .get(&thread)
            .and_then(|t| t.messages.iter().find(|m| m.id == message_id))
            .and_then(|m| m.reactions.get(&me))
            .map(|r| emoji::normalize(r));
        let chosen = if existing.as_deref() == Some(emoji::normalize(emoji).as_str()) {
            ""
        } else {
            emoji
        };
        self.store.set_reaction(thread, &message_id, me, chosen);
        if !chat.encrypted {
            self.command(Command::React {
                thread,
                message_id: message_id.clone(),
                reaction: chosen.to_owned(),
            });
        } else if let (Some(outbox), Some(session), Some(login), Some(peer)) =
            (&self.outbox, &self.session, &self.login, self.store.peer(thread))
        {
            let otid = messenger::new_id();
            let (session, login) = (session.clone(), login.clone());
            let payload = Payload::Reaction {
                target_id: message_id.clone(),
                target_from_me,
                emoji: chosen.to_owned(),
            };
            outbox.send(Outgoing { session, login, peer, otid, payload }).ok();
        }
        let prev = self.reacting_to.take();
        if let Some(t) = self.threads.get_mut(&thread) {
            if let Some(ix) = t.messages.iter().position(|m| m.id == message_id) {
                t.list.remeasure_items(ix..ix + 1);
            }
            if let Some((_, prev_id)) = prev
                && prev_id != message_id
                && let Some(ix) = t.messages.iter().position(|m| m.id == prev_id)
            {
                t.list.remeasure_items(ix..ix + 1);
            }
        }
        self.refresh(cx);
    }

    fn can_write(&self, chat: &Chat) -> bool {
        !chat.encrypted || self.outbox.is_some() && self.store.peer(chat.id).is_some()
    }

    fn restore_draft(&mut self, id: i64, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let join = |typed: &str| match typed {
            "" => text.to_owned(),
            typed => format!("{text}\n{typed}"),
        };
        if self.selected == Some(id) {
            let restored = join(&self.composer.read(cx).value());
            self.composer.update(cx, |composer, cx| composer.set_value(restored, window, cx));
        } else if let Some(thread) = self.threads.get_mut(&id) {
            thread.draft = join(&thread.draft).into();
        }
    }

    fn render_sign_in(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("RustMess"))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("You sign in on Facebook's own page. The session stays on this computer."),
            )
            .children(self.error.clone().map(|e| error_text(e, cx)))
            .child(
                Button::new("sign-in")
                    .primary()
                    .label(if self.busy { "Waiting for sign-in…" } else { "Sign in with Facebook" })
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.sign_in(window, cx))),
            )
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.theme_pref = if cx.theme().is_dark() {
            ThemePreference::Light
        } else {
            ThemePreference::Dark
        };
        self.theme_pref.save();
        self.theme_pref.apply(window, cx);
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> Div {
        let dark = cx.theme().is_dark();
        let rows = uniform_list(
            "chats",
            self.visible.len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                range.map(|ix| this.render_chat(this.visible[ix], cx)).collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.chat_scroll)
        .size_full();

        div()
            .w(px(300.))
            .flex_none()
            .flex()
            .flex_col()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .child(
                div()
                    .p_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div().flex_1().child(
                            Input::new(&self.search)
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small()),
                        ),
                    )
                    .child(
                        Button::new("theme-toggle")
                            .ghost()
                            .icon(Icon::new(if dark { IconName::Sun } else { IconName::Moon }))
                            .tooltip(if dark { "Switch to light mode" } else { "Switch to dark mode" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx)
                            })),
                    )
                    .child(
                        Button::new("sign-out")
                            .ghost()
                            .icon(Icon::new(IconName::LogOut))
                            .tooltip("Remove the session from this computer")
                            .on_click(cx.listener(|this, _, _, cx| this.sign_out(None, cx))),
                    ),
            )
            .children(self.offline.clone().map(|e| div().px_3().pb_2().child(error_text(e, cx))))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(rows)
                    .vertical_scrollbar(&self.chat_scroll),
            )
    }

    fn render_chat(&self, ix: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let chat = &self.chats[ix];
        let theme = cx.theme();
        let unread = chat.unread;
        let selected = self.selected == Some(chat.id);
        let preview = chat.preview.as_ref().map(|text| text.replace('\n', " "));
        let id = chat.id;

        div()
            .id(("chat", id as u64))
            .h(CHAT_ROW)
            .w_full()
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent))
            .when(!selected, |row| row.hover(|row| row.bg(theme.list_hover)))
            .on_click(cx.listener(move |this, _, window, cx| this.select(id, window, cx)))
            .child(avatar(chat).with_size(px(44.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(unread, |text| text.font_weight(FontWeight::BOLD))
                    .child(div().truncate().child(chat.title.clone()))
                    .children(preview.map(|preview| {
                        div()
                            .text_sm()
                            .truncate()
                            .when(!unread, |text| text.text_color(theme.muted_foreground))
                            .child(preview)
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .children(short_time(chat.active_ms))
                    .when(unread, |side| {
                        side.child(div().size(px(10.)).rounded_full().bg(rgb(OWN_BUBBLE)))
                    }),
            )
    }

    fn render_thread(&self, cx: &mut Context<Self>) -> Div {
        let pane = div().flex_1().min_w_0().flex().flex_col();
        let Some((chat, thread)) = self
            .selected_chat()
            .and_then(|chat| Some((chat, self.threads.get(&chat.id)?)))
        else {
            return pane
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child("Pick a chat");
        };
        let emoji_overlay = self.emoji_picker.clone().map(|target| self.render_full_emoji_picker(&target, cx));
        let theme = cx.theme();
        let id = chat.id;
        let is_group = chat.is_group;
        let empty = self.composer.read(cx).value().trim().is_empty();
        let can_write = self.can_write(chat);
        let me = self.store.me();
        let reacting_id = self
            .reacting_to
            .as_ref()
            .filter(|(thread_id, _)| *thread_id == id)
            .map(|(_, msg_id)| msg_id.clone());

        let messages = list(
            thread.list.clone(),
            cx.processor(move |this, ix: usize, _, cx| {
                let Some(thread) = this.threads.get(&id).filter(|t| ix < t.messages.len()) else {
                    return Empty.into_any_element();
                };
                let picker_open = reacting_id.as_deref() == Some(thread.messages[ix].id.as_str());
                render_message(
                    id,
                    &this.store,
                    &thread.messages,
                    ix,
                    is_group,
                    me,
                    can_write,
                    picker_open,
                    cx,
                )
            }),
        )
        .size_full();

        pane.child(
            div()
                .flex_none()
                .h(px(56.))
                .px_4()
                .flex()
                .items_center()
                .gap_3()
                .border_b_1()
                .border_color(theme.border)
                .child(avatar(chat).with_size(px(34.)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(chat.title.clone()),
                )
                .when(thread.loading, |header| {
                    header.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Loading…"),
                    )
                }),
        )
        .when(chat.encrypted && (!can_write || self.backup.is_none() || self.stale_keys), |pane| {
            let locked = self.backup.is_none() || self.stale_keys;
            let supported = self.store.peer(id).is_some();
            pane.child(
                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(match (supported, locked) {
                        (false, _) => "RustMess cannot read this encrypted chat yet.",
                        (_, true) => "This chat is end-to-end encrypted. Unlock it with your Messenger PIN.",
                        _ => {
                            "To write in encrypted chats, RustMess has to join your account as a new \
                             device. The people you write to may see a notice about it."
                        }
                    })
                    .when(supported && locked, |notice| {
                        notice.child(
                            Button::new("unlock")
                                .primary()
                                .label(if self.busy { "Waiting for the PIN…" } else { "Enter PIN" })
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, _, cx| this.unlock(cx))),
                        )
                    })
                    .when(supported && !locked, |notice| {
                        notice.child(
                            Button::new("enable-writing")
                                .primary()
                                .label(if self.busy { "Adding the device…" } else { "Turn on writing" })
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_outbox(true, window, cx)
                                })),
                        )
                    }),
            )
        })
        .child(
            div()
                .image_cache(retain_all(SharedString::from(format!("images-{}", chat.id))))
                .relative()
                .flex_1()
                .min_h_0()
                .pb_3()
                .child(messages)
                .vertical_scrollbar(&thread.list)
                .children(emoji_overlay.map(|overlay| {
                    div().absolute().right_3().bottom_2().child(overlay)
                })),
        )
        .child(
            div()
                .flex_none()
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .border_t_1()
                .border_color(theme.border)
                .children(self.error.clone().map(|e| error_text(e, cx)))
                .when(!self.attachments.is_empty(), |composer_box| {
                    composer_box.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .children(self.attachments.iter().enumerate().map(|(ix, item)| {
                                let icon = match item.kind {
                                    MediaKind::Image => IconName::Image,
                                    MediaKind::Video => IconName::Video,
                                    MediaKind::Voice => IconName::Volume,
                                    MediaKind::File => IconName::File,
                                };
                                let size_kb = (item.data.len() as f64 / 1024.0).max(1.0);
                                let meta = if size_kb >= 1024.0 {
                                    format!("{} ({:.1} MB)", item.filename, size_kb / 1024.0)
                                } else {
                                    format!("{} ({:.0} KB)", item.filename, size_kb)
                                };
                                div()
                                    .px_2()
                                    .py_1()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded_lg()
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .child(Icon::new(icon).xsmall())
                                    .child(div().max_w(px(180.)).truncate().child(meta))
                                    .child(
                                        Button::new(("rm-att", ix))
                                            .ghost()
                                            .xsmall()
                                            .icon(Icon::new(IconName::X).xsmall())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if ix < this.attachments.len() {
                                                    this.attachments.remove(ix);
                                                    cx.notify();
                                                }
                                            })),
                                    )
                            })),
                    )
                })
                .child(if let Some(recorder) = &self.recorder {
                    let (elapsed, bars) = recorder.live_levels();
                    let secs = elapsed.as_secs();
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1p5()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme.danger)
                        .bg(theme.secondary)
                        .child(
                            Button::new("rec-cancel")
                                .ghost()
                                .icon(Icon::new(IconName::Trash))
                                .tooltip("Cancel recording")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_recording(cx))),
                        )
                        .child(div().size(px(8.)).rounded_full().bg(theme.danger))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("{}:{:02}", secs / 60, secs % 60)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .h(px(22.))
                                .flex()
                                .items_center()
                                .gap_0p5()
                                .children(bars.into_iter().map(|level| {
                                    let h = 4.0 + (level as f32 / 255.0) * 18.0;
                                    div().w(px(3.)).h(px(h)).rounded_full().bg(rgb(OWN_BUBBLE))
                                })),
                        )
                        .child(
                            Button::new("rec-send")
                                .primary()
                                .icon(Icon::new(IconName::SendHorizontal))
                                .tooltip("Send voice message")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.send_recording(window, cx)
                                })),
                        )
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .items_end()
                        .gap_2()
                        .child(
                            Button::new("attach")
                                .ghost()
                                .icon(Icon::new(IconName::Paperclip))
                                .tooltip("Attach photo, video, or file")
                                .disabled(!can_write || self.uploading)
                                .on_click(cx.listener(|this, _, _, cx| this.pick_attachments(cx))),
                        )
                        .child(
                            Button::new("voice-rec")
                                .ghost()
                                .icon(Icon::new(IconName::Mic))
                                .tooltip("Record voice message")
                                .disabled(!can_write || self.uploading)
                                .on_click(cx.listener(|this, _, _, cx| this.start_recording(cx))),
                        )
                        .child(
                            Button::new("composer-emoji")
                                .ghost()
                                .icon(Icon::new(IconName::FaceSlightlySmilingPlus))
                                .tooltip("Emoji")
                                .disabled(!can_write)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_full_emoji_picker(EmojiTarget::Composer, window, cx);
                                })),
                        )
                        .child(
                            div().flex_1().min_w_0().child(
                                Textarea::new(&self.composer).disabled(!can_write),
                            ),
                        )
                        .child(
                            Button::new("send")
                                .primary()
                                .icon(Icon::new(IconName::SendHorizontal))
                                .tooltip("Send (Enter)")
                                .disabled((empty && self.attachments.is_empty()) || !can_write || self.uploading)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.send(window, cx)),
                                ),
                        )
                        .into_any_element()
                }),
        )
    }
}

impl Render for RustMess {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if self.connection.is_some() {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(self.render_sidebar(cx))
                .child(self.render_thread(cx))
        } else {
            self.render_sign_in(cx)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(TitleBar::new().child(div().text_sm().child("RustMess")))
            .child(body)
    }
}

fn avatar(chat: &Chat) -> Avatar {
    let avatar = Avatar::new().name(chat.title.clone());
    match &chat.image_url {
        Some(url) => avatar.src(url.clone()),
        None => avatar,
    }
}

fn error_text(message: SharedString, cx: &App) -> Div {
    div().text_sm().text_color(cx.theme().danger).child(message)
}

fn short_time(time_ms: i64) -> Option<String> {
    let time = DateTime::from_timestamp_millis(time_ms)?.with_timezone(&Local);
    let format = if time.date_naive() == Local::now().date_naive() { "%H:%M" } else { "%-d %b" };
    Some(time.format(format).to_string())
}

fn open_link(url: &str, cx: &App) {
    if url.starts_with("https://") || url.starts_with("http://") {
        cx.open_url(url);
    }
}

fn render_emoji(glyph: &str, size_px: f32) -> AnyElement {
    match emoji::asset_path(glyph) {
        Some(path) => img(SharedString::from(path))
            .size(px(size_px))
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        None => div().text_size(px(size_px - 2.)).line_height(px(size_px)).child(glyph.to_owned()).into_any_element(),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_message(
    thread_id: i64,
    store: &Store,
    messages: &[Message],
    ix: usize,
    is_group: bool,
    me: i64,
    can_write: bool,
    picker_open: bool,
    cx: &mut Context<RustMess>,
) -> AnyElement {
    let message = &messages[ix];
    let theme = cx.theme().clone();
    let previous = ix.checked_sub(1).map(|ix| &messages[ix]);
    let time = message.timestamp.with_timezone(&Local);
    let new_day = previous
        .is_none_or(|p| p.timestamp.with_timezone(&Local).date_naive() != time.date_naive());
    let new_sender = new_day || previous.is_none_or(|p| p.sender_id != message.sender_id);

    let row = div()
        .w_full()
        .px_4()
        .pt(if new_sender { px(10.) } else { px(2.) })
        .flex()
        .flex_col()
        .when(new_day, |row| {
            row.child(
                div()
                    .py_2()
                    .text_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(time.format("%-d %B %Y").to_string()),
            )
        });

    if message.is_event {
        return row
            .child(
                div()
                    .text_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .children(message.text.clone()),
            )
            .into_any_element();
    }

    let own = message.is_sender;
    let sender = message
        .sender
        .clone()
        .filter(|_| is_group && !own && new_sender);
    let text = message.text.clone().filter(|text| !text.is_empty() && !message.is_deleted);
    let muted: Hsla = if own { rgb(0xffffff).into() } else { theme.muted_foreground };
    let msg_id = message.id.clone();

    // Group reactions by normalized emoji, keeping actor names for hover tooltips.
    let mut grouped: Vec<(String, String, Vec<SharedString>, bool)> = Vec::new();
    for (&actor, raw) in &message.reactions {
        let norm = emoji::normalize(raw);
        if norm.is_empty() {
            continue;
        }
        let who: SharedString = store
            .contact_name(thread_id, actor)
            .unwrap_or_else(|| "Someone".into());
        if let Some(entry) = grouped.iter_mut().find(|(k, _, _, _)| *k == norm) {
            entry.2.push(who);
            entry.3 |= actor == me;
        } else {
            grouped.push((norm, raw.clone(), vec![who], actor == me));
        }
    }
    let my_reaction = message.reactions.get(&me).map(|r| emoji::normalize(r));

    let bubble = div()
        .id(SharedString::from(message.id.clone()))
        .max_w(relative(0.72))
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .rounded(px(16.))
        .when(own, |bubble| bubble.bg(rgb(OWN_BUBBLE)).text_color(rgb(0xffffff)))
        .when(!own, |bubble| bubble.bg(theme.secondary).text_color(theme.secondary_foreground))
        .when(message.delivery == Delivery::Sending, |bubble| bubble.opacity(0.6))
        .children(message.quoted.as_ref().map(|quoted| {
            div()
                .pl_2()
                .border_l_2()
                .border_color(muted)
                .text_sm()
                .text_color(muted)
                .line_clamp(2)
                .child(quoted.clone())
        }))
        .when(message.is_deleted, |bubble| {
            bubble.child(div().italic().text_color(muted).child("Message unsent"))
        })
        .children(text.clone().map(|text| render_text(&message.id, text)))
        .children(
            message
                .attachments
                .iter()
                .enumerate()
                .map(|(ix, file)| render_attachment(ix, file, cx))
                .collect::<Vec<_>>(),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_xs()
                .text_color(muted)
                .child(time.format("%H:%M").to_string())
                .when(own, |footer| {
                    if message.delivery == Delivery::Sending {
                        footer.child("· Sending…")
                    } else if message.is_read {
                        footer
                            .child(Icon::new(IconName::CheckCheck).xsmall().text_color(muted))
                            .child("Seen")
                    } else if message.is_delivered {
                        footer
                            .child(Icon::new(IconName::CheckCheck).xsmall().text_color(muted))
                            .child("Delivered")
                    } else if message.delivery == Delivery::Sent {
                        footer
                            .child(Icon::new(IconName::Check).xsmall().text_color(muted))
                            .child("Sent")
                    } else {
                        footer
                    }
                }),
        );

    let copy_text = text.clone();
    let react_id_ctx = msg_id.clone();
    let is_deleted = message.is_deleted;
    let this_weak = cx.weak_entity();
    let bubble_elem = if copy_text.is_some() || (!is_deleted && can_write) {
        bubble
            .context_menu(move |mut menu, _, _| {
                if !is_deleted && can_write {
                    let msg_id = react_id_ctx.clone();
                    let this = this_weak.clone();
                    menu = menu.item(PopupMenuItem::new("React").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.toggle_reaction_picker(thread_id, msg_id.clone(), cx);
                        })
                        .ok();
                    }));
                }
                if let Some(text) = &copy_text {
                    let text = text.to_string();
                    menu = menu.item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    }));
                }
                menu
            })
            .into_any_element()
    } else {
        bubble.into_any_element()
    };

    let react_btn = (!message.is_deleted && can_write).then(|| {
        let id_for_btn = msg_id.clone();
        Button::new(SharedString::from(format!("react-btn-{msg_id}")))
            .ghost()
            .xsmall()
            .icon(Icon::new(IconName::FaceSlightlySmilingPlus).small())
            .tooltip("React")
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_reaction_picker(thread_id, id_for_btn.clone(), cx);
            }))
    });

    let line = div().w_full().flex().items_center().gap_1();
    let line = if own {
        line.justify_end().children(react_btn).child(bubble_elem)
    } else {
        line.child(bubble_elem).children(react_btn)
    };

    let pills = (!grouped.is_empty()).then(|| {
        div()
            .w_full()
            .pt_1()
            .flex()
            .flex_wrap()
            .gap_1()
            .when(own, |row| row.justify_end())
            .children(grouped.into_iter().enumerate().map(|(pi, (_, glyph, names, mine))| {
                let id_for_pill = msg_id.clone();
                let glyph_for_click = glyph.clone();
                let count = names.len();
                let tooltip_text = names
                    .iter()
                    .map(SharedString::as_ref)
                    .collect::<Vec<_>>()
                    .join(", ");
                let bg: Hsla = if mine {
                    rgba(0x0866ff2e).into()
                } else {
                    theme.secondary
                };
                let border: Hsla = if mine { rgb(OWN_BUBBLE).into() } else { theme.border };
                div()
                    .id(SharedString::from(format!("rx-{msg_id}-{pi}")))
                    .px_2()
                    .py_0p5()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_full()
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .text_xs()
                    .text_color(theme.foreground)
                    .tooltip(move |w, cx| Tooltip::new(tooltip_text.clone()).build(w, cx))
                    .when(can_write, |pill| pill.cursor_pointer())
                    .child(render_emoji(&glyph, 16.))
                    .when(count > 1, |pill| pill.child(count.to_string()))
                    .when(can_write, |pill| {
                        pill.on_click(cx.listener(move |this, _, _, cx| {
                            this.react(thread_id, id_for_pill.clone(), own, &glyph_for_click, cx);
                        }))
                    })
            }))
    });

    let picker = picker_open.then(|| {
        let id_for_more = msg_id.clone();
        div()
            .w_full()
            .pt_1()
            .flex()
            .when(own, |row| row.justify_end())
            .child(
                div()
                    .px_1p5()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_md()
                    .children(emoji::QUICK_REACTIONS.iter().enumerate().map(|(ei, &glyph)| {
                        let id_for_pick = msg_id.clone();
                        let active = my_reaction.as_deref() == Some(emoji::normalize(glyph).as_str());
                        let bg: Hsla = if active { rgba(0x0866ff2e).into() } else { gpui_kit::transparent_black() };
                        div()
                            .id(SharedString::from(format!("pick-{msg_id}-{ei}")))
                            .size(px(32.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(bg)
                            .cursor_pointer()
                            .hover(|el| el.bg(theme.secondary))
                            .child(render_emoji(glyph, 22.))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.react(thread_id, id_for_pick.clone(), own, glyph, cx);
                            }))
                    }))
                    .child(
                        div()
                            .id(SharedString::from(format!("pick-more-{msg_id}")))
                            .size(px(30.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(theme.secondary)
                            .cursor_pointer()
                            .tooltip(|w, cx| Tooltip::new("More emojis").build(w, cx))
                            .hover(|el| el.bg(theme.border))
                            .child(Icon::new(IconName::Plus).small())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_full_emoji_picker(
                                    EmojiTarget::Reaction {
                                        thread: thread_id,
                                        message_id: id_for_more.clone(),
                                        own,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
    });

    let seen_caption = (!message.seen_by.is_empty()).then(|| {
        let label = if !is_group {
            "Seen".to_owned()
        } else if message.seen_by.len() <= 3 {
            let names: Vec<&str> = message.seen_by.iter().map(SharedString::as_ref).collect();
            format!("Seen by {}", names.join(", "))
        } else {
            let first: Vec<&str> =
                message.seen_by.iter().take(3).map(SharedString::as_ref).collect();
            format!("Seen by {} +{}", first.join(", "), message.seen_by.len() - 3)
        };
        div()
            .w_full()
            .pt_0p5()
            .flex()
            .justify_end()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(label)
    });

    row.children(sender.map(|name| {
        div().px_3().pb_1().text_xs().text_color(theme.muted_foreground).child(name)
    }))
    .child(line)
    .children(pills)
    .children(picker)
    .children(seen_caption)
    .into_any_element()
}

fn render_text(id: &str, text: SharedString) -> AnyElement {
    let ranges = sync::links(&text);
    if ranges.is_empty() {
        return div().child(text).into_any_element();
    }
    let underline = HighlightStyle {
        underline: Some(UnderlineStyle { thickness: px(1.), ..Default::default() }),
        ..Default::default()
    };
    let urls: Vec<String> = ranges.iter().map(|range| text[range.clone()].to_owned()).collect();
    let styled =
        StyledText::new(text).with_highlights(ranges.iter().map(|r| (r.clone(), underline)));
    InteractiveText::new(SharedString::from(format!("text-{id}")), styled)
        .on_click(ranges, move |ix, _, cx| open_link(&urls[ix], cx))
        .into_any_element()
}

fn render_attachment(ix: usize, file: &Attachment, cx: &mut Context<RustMess>) -> AnyElement {
    let label = file.filename.clone().unwrap_or_else(|| {
        match file.kind {
            Kind::Image => "Photo",
            Kind::Video => "Video",
            Kind::Audio => "Voice message",
            Kind::Link => "Shared content",
            Kind::File => "File",
        }
        .into()
    });
    let Some(url) = file.url.clone() else {
        let text = format!("{label} (open in Messenger)");
        return div().text_sm().italic().child(text).into_any_element();
    };
    let open = {
        let url = url.clone();
        let label = label.clone();
        let kind = file.kind;
        cx.listener(move |this, _: &ClickEvent, _, cx| {
            if images::is_encrypted_url(&url) {
                this.open_encrypted_attachment(&url, &label, kind, cx);
            } else {
                open_link(&url, cx);
            }
        })
    };

    if file.kind == Kind::Image {
        let (width, height) = file
            .size
            .filter(|(width, height)| *width > 0. && *height > 0.)
            .unwrap_or((IMAGE_MAX, IMAGE_MAX));
        let scale = (IMAGE_MAX / width.max(height)).min(1.);
        return img(url)
            .id(("image", ix))
            .w(px(width * scale))
            .h(px(height * scale))
            .max_w_full()
            .rounded(px(10.))
            .object_fit(ObjectFit::Contain)
            .cursor_pointer()
            .with_fallback(|| div().text_sm().child("Could not load the photo").into_any_element())
            .on_click(open)
            .into_any_element();
    }

    let icon = match file.kind {
        Kind::Video => IconName::Video,
        Kind::Audio => IconName::Volume,
        Kind::File => IconName::File,
        _ => IconName::Paperclip,
    };

    div()
        .id(("file", ix))
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .child(Icon::new(icon).small())
        .child(div().underline().child(label))
        .on_click(open)
        .into_any_element()
}
