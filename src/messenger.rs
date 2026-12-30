use std::{
    collections::HashMap,
    io,
    net::TcpStream,
    sync::mpsc::{self, RecvTimeoutError, TryRecvError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use serde_json::{Value, json};
use tungstenite::{ClientRequestBuilder, Message as WsMessage, WebSocket, stream::MaybeTlsStream};
use ureq::Agent;

use crate::{
    e2ee::Login,
    lightspeed::{self, Call, Frame},
    session::Session,
};

const PAGE: &str = "https://www.facebook.com/messages/";
pub const LANGUAGE: &str = "pl-PL,pl;q=0.9";
const GATEWAY: &str = "gateway.facebook.com";
const PING_EVERY: Duration = Duration::from_secs(20);
const SILENCE_LIMIT: Duration = Duration::from_secs(60);

pub enum Command {
    Send { thread: i64, otid: i64, text: String },
    SendMedia { thread: i64, otid: i64, attachment_ids: Vec<i64>, text: String },
    React { thread: i64, message_id: String, reaction: String },
    Older { thread: i64, before_ms: i64, before_id: String },
    MarkRead { thread: i64, up_to_ms: i64 },
}

pub enum Event {
    Ready { user: i64, tokens: Tokens, login: Login },
    Calls(Vec<Call>),
    Online,
    Offline(String),
    SignedOut(String),
    Sent(i64),
    SendFailed { otid: i64, message: String },
    PeerRead { peer: i64, at_ms: i64 },
    DeviceRemoved,
}

pub struct Connection {
    pub commands: mpsc::Sender<Command>,
    pub events: Option<UnboundedReceiver<Event>>,
}

pub fn connect(agent: Agent, session: Session) -> Connection {
    let (commands, inbox) = mpsc::channel();
    let (outbox, events) = unbounded();
    std::thread::spawn(move || Worker { agent, session, inbox, outbox }.run());
    Connection { commands, events: Some(events) }
}

pub fn new_id() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    ((now.as_millis() as i64) << 22) | (now.subsec_nanos() as i64 & 0x3f_ffff)
}

#[derive(Clone, Default)]
pub struct Tokens {
    pub dtsg: String,
    pub lsd: String,
}

pub struct Boot {
    user: i64,
    pub tokens: Tokens,
    login: Login,
    app: String,
    device: String,
    version: u64,
    region: Option<String>,
    cursors: HashMap<i64, String>,
    calls: Vec<Call>,
}

struct Worker {
    agent: Agent,
    session: Session,
    inbox: mpsc::Receiver<Command>,
    outbox: UnboundedSender<Event>,
}

struct Stopped;

impl Worker {
    fn run(self) {
        let mut wait = Duration::from_secs(5);
        loop {
            match load_page(&self.agent, &self.session) {
                Ok(Ok(mut boot)) => {
                    self.emit(Event::Ready {
                        user: boot.user,
                        tokens: boot.tokens.clone(),
                        login: boot.login.clone(),
                    });
                    self.emit(Event::Calls(std::mem::take(&mut boot.calls)));
                    while let Ok(mut socket) = self.open(&boot) {
                        wait = Duration::from_secs(5);
                        self.emit(Event::Online);
                        match self.serve(&mut socket, &mut boot) {
                            Ok(Stopped) => return,
                            Err(error) => self.emit(Event::Offline(error.to_string())),
                        }
                        if self.pause(wait).is_err() {
                            return;
                        }
                    }
                }
                Ok(Err(reason)) => return self.emit(Event::SignedOut(reason)),
                Err(error) => self.emit(Event::Offline(error.to_string())),
            }
            if self.pause(wait).is_err() {
                return;
            }
            wait = (wait * 2).min(Duration::from_secs(600));
        }
    }

    fn emit(&self, event: Event) {
        self.outbox.unbounded_send(event).ok();
    }

    fn pause(&self, wait: Duration) -> Result<(), Stopped> {
        let until = Instant::now() + wait;
        loop {
            match self.inbox.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Command::Send { otid, .. }) => self.emit(Event::SendFailed {
                    otid,
                    message: "Not sent, there is no connection.".into(),
                }),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return Ok(()),
                Err(RecvTimeoutError::Disconnected) => return Err(Stopped),
            }
        }
    }

    fn open(&self, boot: &Boot) -> Result<WebSocket<MaybeTlsStream<TcpStream>>> {
        let region =
            boot.region.as_ref().map(|r| format!("&x-dgw-regionhint={r}")).unwrap_or_default();
        let url = format!(
            "wss://{GATEWAY}/ws/lightspeed?x-dgw-appid={}&x-dgw-appversion=0\
             &x-dgw-authtype=1%3A0&x-dgw-version=5&x-dgw-uuid={}&x-dgw-tier=prod\
             &x-dgw-deviceid={}{region}",
            boot.app, boot.user, boot.device
        );
        open_socket(GATEWAY, &url, &self.session)
    }

    fn serve(
        &self,
        socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
        boot: &mut Boot,
    ) -> Result<Stopped> {
        let mut requests = Requests::new(boot);
        let mut sending: HashMap<u16, i64> = HashMap::new();
        let result = self.pump(socket, boot, &mut requests, &mut sending);
        for otid in sending.into_values() {
            self.emit(Event::SendFailed {
                otid,
                message: "The connection dropped, so the message may not have arrived.".into(),
            });
        }
        result
    }

    fn pump(
        &self,
        socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
        boot: &mut Boot,
        requests: &mut Requests,
        sending: &mut HashMap<u16, i64>,
    ) -> Result<Stopped> {
        for (database, cursor) in &boot.cursors {
            let (_, wire) = requests.sync(*database, cursor);
            socket.send(WsMessage::binary(wire))?;
        }
        let mut heard = Instant::now();
        let mut pinged = Instant::now();
        loop {
            loop {
                let (otid, (stream, wire)) = match self.inbox.try_recv() {
                    Ok(Command::Send { thread, otid, text }) => {
                        (Some(otid), requests.send(thread, otid, &text))
                    }
                    Ok(Command::SendMedia { thread, otid, attachment_ids, text }) => {
                        (Some(otid), requests.send_media(thread, otid, &attachment_ids, &text))
                    }
                    Ok(Command::React { thread, message_id, reaction }) => {
                        (None, requests.react(thread, &message_id, &reaction))
                    }
                    Ok(Command::Older { thread, before_ms, before_id }) => {
                        let cursor = boot.cursors.get(&1).map(String::as_str);
                        (None, requests.older(thread, before_ms, &before_id, cursor))
                    }
                    Ok(Command::MarkRead { thread, up_to_ms }) => {
                        (None, requests.mark_read(thread, up_to_ms))
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        socket.close(None).ok();
                        return Ok(Stopped);
                    }
                };
                if let Some(otid) = otid {
                    sending.insert(stream, otid);
                }
                socket.send(WsMessage::binary(wire))?;
            }

            if pinged.elapsed() > PING_EVERY {
                pinged = Instant::now();
                let mut wire = Vec::new();
                Frame::Ping.encode(&mut wire);
                socket.send(WsMessage::binary(wire))?;
            }
            if heard.elapsed() > SILENCE_LIMIT {
                bail!("Facebook stopped answering");
            }

            let bytes = match socket.read() {
                Ok(WsMessage::Binary(bytes)) => bytes,
                Ok(WsMessage::Close(_)) => bail!("Facebook closed the connection"),
                Ok(_) => continue,
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            heard = Instant::now();

            let mut reply = Vec::new();
            for frame in Frame::decode_all(&bytes).unwrap_or_default() {
                if let Some(ack) = frame.ack() {
                    ack.encode(&mut reply);
                }
                match frame {
                    Frame::Ping => Frame::Pong.encode(&mut reply),
                    Frame::Data { stream, body, .. } => {
                        let calls = response_calls(&body);
                        remember_cursors(&calls, &mut boot.cursors);
                        if requests.finish(stream) {
                            Frame::End { stream }.encode(&mut reply);
                        }
                        if let Some(otid) = sending.remove(&stream) {
                            let refused = calls.iter().any(|call| {
                                matches!(
                                    call.name.as_str(),
                                    "markOptimisticMessageFailed" | "handleFailedTask"
                                )
                            });
                            self.emit(if refused {
                                Event::SendFailed {
                                    otid,
                                    message: "Facebook refused the message.".into(),
                                }
                            } else {
                                Event::Sent(otid)
                            });
                        }
                        if !calls.is_empty() {
                            self.emit(Event::Calls(calls));
                        }
                    }
                    _ => {}
                }
            }
            if !reply.is_empty() {
                socket.send(WsMessage::binary(reply))?;
            }
        }
    }
}

pub fn open_socket(
    host: &str,
    url: &str,
    session: &Session,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>> {
    anyhow::ensure!(!cfg!(test), "Tests must not connect to Facebook");
    let request = ClientRequestBuilder::new(url.parse()?)
        .with_header("Origin", "https://www.facebook.com")
        .with_header("User-Agent", &session.user_agent)
        .with_header("Cookie", &session.cookies);
    let tcp = TcpStream::connect((host, 443))?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(Duration::from_secs(20)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(20)))?;
    let (socket, _) = tungstenite::client_tls(request, tcp).map_err(|error| anyhow!("{error}"))?;
    if let MaybeTlsStream::Rustls(tls) = socket.get_ref() {
        tls.sock.set_read_timeout(Some(Duration::from_millis(150)))?;
    }
    Ok(socket)
}

pub fn load_page(agent: &Agent, session: &Session) -> Result<Result<Boot, String>> {
    let mut response = agent
        .get(PAGE)
        .header("Cookie", &session.cookies)
        .header("User-Agent", &session.user_agent)
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Accept-Language", LANGUAGE)
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "none")
        .call()
        .context("Could not reach Facebook")?;
    let landed = ureq::ResponseExt::get_uri(&response).path().to_owned();
    if landed.contains("checkpoint") || landed.contains("two_step") {
        return Ok(Err("Facebook wants to verify your account. Sign in again.".into()));
    }
    if landed.contains("login") {
        return Ok(Err("The session expired. Sign in again.".into()));
    }
    if !response.status().is_success() {
        bail!("Facebook answered with error {}", response.status().as_u16());
    }
    let html = response.body_mut().with_config().limit(40 * 1024 * 1024).read_to_string()?;
    let boot = parse_page(&html)?;
    Ok(if boot.user == 0 {
        Err("The session expired. Sign in again.".into())
    } else {
        Ok(boot)
    })
}

fn response_calls(body: &[u8]) -> Vec<Call> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|body| Some(lightspeed::calls(body["payload"].as_str()?)))
        .unwrap_or_default()
}

fn remember_cursors(calls: &[Call], cursors: &mut HashMap<i64, String>) {
    for call in calls {
        if call.name.starts_with("executeFirstBlockForSyncTransaction")
            && let (Some(database), Some(cursor)) = (call.int(0), call.str(3))
        {
            cursors.insert(database, cursor.to_owned());
        }
    }
}

struct Requests {
    app: String,
    user: i64,
    version: u64,
    stream: u16,
    request: u64,
    task: u64,
    one_shot: Vec<u16>,
}

impl Requests {
    fn new(boot: &Boot) -> Self {
        Self {
            app: boot.app.clone(),
            user: boot.user,
            version: boot.version,
            stream: 0,
            request: 1,
            task: 1,
            one_shot: Vec::new(),
        }
    }

    fn finish(&mut self, stream: u16) -> bool {
        let before = self.one_shot.len();
        self.one_shot.retain(|open| *open != stream);
        self.one_shot.len() != before
    }

    fn wrap(&mut self, kind: u8, payload: Value) -> (u16, Vec<u8>) {
        let stream = self.stream;
        self.stream = self.stream.wrapping_add(1);
        let body = json!({
            "app_id": self.app,
            "payload": payload.to_string(),
            "request_id": self.request,
            "type": kind,
        });
        self.request += 1;
        let mut wire = Vec::new();
        Frame::Open { stream, body: b"{}".to_vec() }.encode(&mut wire);
        Frame::Data { stream, ack: 0x8000, body: body.to_string().into_bytes() }.encode(&mut wire);
        (stream, wire)
    }

    fn sync(&mut self, database: i64, cursor: &str) -> (u16, Vec<u8>) {
        let payload = json!({
            "database": database,
            "epoch_id": new_id(),
            "failure_count": null,
            "last_applied_cursor": cursor,
            "sync_params": null,
            "version": self.version,
        });
        self.wrap(2, payload)
    }

    fn task(&mut self, label: &str, queue: String, payload: Value) -> (u16, Vec<u8>) {
        let task = json!({
            "failure_count": null,
            "label": label,
            "payload": payload.to_string(),
            "queue_name": queue,
            "task_id": self.task,
        });
        self.task += 1;
        let payload = json!({
            "epoch_id": new_id(),
            "tasks": [task],
            "version_id": self.version.to_string(),
        });
        let (stream, wire) = self.wrap(3, payload);
        self.one_shot.push(stream);
        (stream, wire)
    }

    fn send(&mut self, thread: i64, otid: i64, text: &str) -> (u16, Vec<u8>) {
        let payload = json!({
            "thread_id": thread,
            "otid": otid.to_string(),
            "source": 65537,
            "send_type": 1,
            "sync_group": 1,
            "mark_thread_read": 1,
            "text": text,
            "initiating_source": 1,
            "skip_url_preview_gen": 0,
            "text_has_links": 0,
            "multitab_env": 0,
        });
        self.task("46", thread.to_string(), payload)
    }

    fn send_media(
        &mut self,
        thread: i64,
        otid: i64,
        attachment_ids: &[i64],
        text: &str,
    ) -> (u16, Vec<u8>) {
        let mut payload = json!({
            "thread_id": thread,
            "otid": otid.to_string(),
            "source": 65537,
            "send_type": 3,
            "sync_group": 1,
            "mark_thread_read": 1,
            "attachment_fbids": attachment_ids,
            "initiating_source": 1,
            "skip_url_preview_gen": 0,
            "text_has_links": 0,
            "multitab_env": 0,
        });
        if !text.trim().is_empty() {
            payload["text"] = json!(text);
        }
        self.task("46", thread.to_string(), payload)
    }

    fn react(&mut self, thread: i64, message_id: &str, reaction: &str) -> (u16, Vec<u8>) {
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        let payload = json!({
            "thread_key": thread,
            "timestamp_ms": now_ms,
            "message_id": message_id,
            "actor_id": self.user,
            "reaction": reaction,
            "reaction_style": null,
            "sync_group": 1,
            "send_attribution": 65537,
        });
        let queue = serde_json::to_string(&["reaction", message_id]).unwrap_or_default();
        self.task("29", queue, payload)
    }

    fn older(
        &mut self,
        thread: i64,
        before_ms: i64,
        before_id: &str,
        cursor: Option<&str>,
    ) -> (u16, Vec<u8>) {
        let payload = json!({
            "thread_key": thread,
            "direction": 0,
            "reference_timestamp_ms": before_ms,
            "reference_message_id": before_id,
            "sync_group": 1,
            "cursor": cursor,
        });
        self.task("228", format!("mrq.{thread}"), payload)
    }

    fn mark_read(&mut self, thread: i64, up_to_ms: i64) -> (u16, Vec<u8>) {
        let payload = json!({
            "thread_id": thread,
            "last_read_watermark_ts": up_to_ms,
            "sync_group": 1,
        });
        self.task("21", thread.to_string(), payload)
    }
}

const CONFIGS: [&str; 8] = [
    "CurrentUserInitialData",
    "DGWWebConfig",
    "DTSGInitialData",
    "LSD",
    "MessengerWebInitData",
    "MqttWebDeviceID",
    "SiteData",
    "UserAgentData",
];

fn parse_page(html: &str) -> Result<Boot> {
    let mut configs = HashMap::new();
    let mut calls = Vec::new();
    let mut version = None;
    for block in html.split("<script type=\"application/json\"").skip(1) {
        let Some((_, rest)) = block.split_once('>') else { continue };
        let Some((body, _)) = rest.split_once("</script>") else { continue };
        if CONFIGS.iter().chain(&["step", "database"]).any(|name| body.contains(name))
            && let Ok(value) = serde_json::from_str::<Value>(body)
        {
            walk(&value, &mut configs, &mut calls, &mut version);
        }
    }
    let user = configs
        .get("CurrentUserInitialData")
        .and_then(|config| config["USER_ID"].as_str()?.parse().ok())
        .context("Facebook sent an unknown page")?;
    let mut cursors = HashMap::new();
    remember_cursors(&calls, &mut cursors);
    let text = |config: &str, field: &str| Some(configs.get(config)?[field].as_str()?.to_owned());
    if user != 0 && (version.is_none() || cursors.is_empty()) {
        bail!("The Messenger page has changed its format");
    }
    Ok(Boot {
        user,
        tokens: Tokens {
            dtsg: text("DTSGInitialData", "token").unwrap_or_default(),
            lsd: text("LSD", "token").unwrap_or_default(),
        },
        login: Login {
            user,
            app: text("CurrentUserInitialData", "APP_ID").unwrap_or_default(),
            token: configs
                .get("MessengerWebInitData")
                .and_then(|config| config["cryptoAuthToken"]["encrypted_serialized_cat"].as_str())
                .unwrap_or_default()
                .to_owned(),
            revision: configs
                .get("SiteData")
                .and_then(|config| config["client_revision"].as_u64())
                .unwrap_or_default(),
            platform: text("UserAgentData", "platformName").unwrap_or_default(),
            platform_version: text("UserAgentData", "platformVersion").unwrap_or_default(),
            browser: text("UserAgentData", "browserName").unwrap_or_default(),
        },
        app: text("DGWWebConfig", "appId").unwrap_or_else(|| "2220391788200892".into()),
        device: text("MqttWebDeviceID", "clientID").unwrap_or_default(),
        version: version.unwrap_or_default(),
        region: calls
            .iter()
            .find(|call| call.name == "setRegionHint")
            .and_then(|call| Some(call.str(1)?.to_owned())),
        cursors,
        calls,
    })
}

fn walk(
    value: &Value,
    configs: &mut HashMap<String, Value>,
    calls: &mut Vec<Call>,
    version: &mut Option<u64>,
) {
    match value {
        Value::Array(items) => {
            if let [Value::String(name), _, config @ Value::Object(_), ..] = items.as_slice()
                && CONFIGS.contains(&name.as_str())
            {
                configs.insert(name.clone(), config.clone());
            }
            items.iter().for_each(|item| walk(item, configs, calls, version));
        }
        Value::Object(fields) => {
            fields.values().for_each(|item| walk(item, configs, calls, version));
        }
        Value::String(text) if text.starts_with('{') => {
            if text.contains("\"step\"") {
                calls.extend(lightspeed::calls(text));
            } else if text.contains("\"database\"")
                && let Ok(request) = serde_json::from_str::<Value>(text)
            {
                *version = request["version"].as_u64().or(*version);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><script type="application/json" data-x="1">{"require":[
        ["CurrentUserInitialData",[],{"USER_ID":"42","APP_ID":"9"},1],
        ["MqttWebDeviceID",[],{"clientID":"dev"},2],
        ["DTSGInitialData",[],{"token":"form"},3],
        ["MessengerWebInitData",[],{"cryptoAuthToken":{"encrypted_serialized_cat":"cat"}},4],
        ["SiteData",[],{"client_revision":77},5],
        {"vars":"{\"database\":1,\"version\":41346595201620795}"},
        {"payload":"{\"name\":null,\"step\":[1,[5,\"executeFirstBlockForSyncTransactionV4\",[19,\"1\"],[19,\"0\"],[9],\"cur\"]]}"}
        ]}</script></html>"#;

    #[test]
    fn reads_the_page() {
        let boot = parse_page(PAGE).unwrap();
        assert_eq!((boot.user, boot.version), (42, 41346595201620795));
        assert_eq!((boot.device.as_str(), boot.tokens.dtsg.as_str()), ("dev", "form"));
        assert_eq!(boot.cursors[&1], "cur");
        let login = &boot.login;
        assert_eq!((login.app.as_str(), login.token.as_str(), login.revision), ("9", "cat", 77));
        assert!(parse_page("<html></html>").is_err());
        assert_eq!(parse_page(&PAGE.replace("\"42\"", "\"0\"")).unwrap().user, 0);
    }

    #[test]
    fn builds_a_send_request() {
        let mut requests = Requests::new(&parse_page(PAGE).unwrap());
        let (stream, wire) = requests.send(7, 99, "zażółć \"x\"");
        let frames = Frame::decode_all(&wire).unwrap();
        let Frame::Data { body, .. } = &frames[1] else { panic!() };
        let outer: Value = serde_json::from_slice(body).unwrap();
        let inner: Value = serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
        assert_eq!(inner["version_id"], "41346595201620795");
        let task = &inner["tasks"][0];
        let payload: Value = serde_json::from_str(task["payload"].as_str().unwrap()).unwrap();
        assert_eq!((task["label"].as_str(), payload["otid"].as_str()), (Some("46"), Some("99")));
        assert_eq!(payload["text"], "zażółć \"x\"");
        assert!(requests.finish(stream) && !requests.finish(stream));
    }

    #[test]
    fn builds_a_reaction_request() {
        let mut requests = Requests::new(&parse_page(PAGE).unwrap());
        let (_, wire) = requests.react(7, "mid.123", "❤️");
        let frames = Frame::decode_all(&wire).unwrap();
        let Frame::Data { body, .. } = &frames[1] else { panic!() };
        let outer: Value = serde_json::from_slice(body).unwrap();
        let inner: Value = serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
        let task = &inner["tasks"][0];
        assert_eq!(task["label"], "29");
        assert_eq!(task["queue_name"], "[\"reaction\",\"mid.123\"]");
        let payload: Value = serde_json::from_str(task["payload"].as_str().unwrap()).unwrap();
        assert_eq!(payload["thread_key"], 7);
        assert_eq!(payload["actor_id"], 42);
        assert_eq!(payload["message_id"], "mid.123");
        assert_eq!(payload["reaction"], "❤️");
        assert_eq!(payload["sync_group"], 1);
    }

    #[test]
    fn builds_a_media_send_request() {
        let mut requests = Requests::new(&parse_page(PAGE).unwrap());
        let (_, wire) = requests.send_media(7, 101, &[555, 666], "look");
        let frames = Frame::decode_all(&wire).unwrap();
        let Frame::Data { body, .. } = &frames[1] else { panic!() };
        let outer: Value = serde_json::from_slice(body).unwrap();
        let inner: Value = serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
        let task = &inner["tasks"][0];
        assert_eq!(task["label"], "46");
        let payload: Value = serde_json::from_str(task["payload"].as_str().unwrap()).unwrap();
        assert_eq!(payload["send_type"], 3);
        assert_eq!(payload["attachment_fbids"], json!([555, 666]));
        assert_eq!(payload["text"], "look");
    }
}
