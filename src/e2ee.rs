use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    net::TcpStream,
    path::PathBuf,
    sync::mpsc::{self, TryRecvError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, Nonce, RandomizedNonceKey},
    hmac,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD as BASE64, URL_SAFE},
};
use futures::{
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    executor::block_on,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tungstenite::{Message as WsMessage, WebSocket, stream::MaybeTlsStream};
use ureq::Agent;
use wacore_binary::{
    Jid, Node, NodeContent, NodeValue, Server,
    builder::NodeBuilder,
    consts::WA_CONN_HEADER,
    marshal::unmarshal_ref,
    token::{self, TokenKind},
    util::unpack,
};
use wacore_libsignal::protocol::{
    CiphertextMessage, Direction, IdentityChange, IdentityKey, IdentityKeyPair, IdentityKeyStore,
    KeyPair, PreKeyBundle, PrivateKey, ProtocolAddress, PublicKey, SessionRecord, SessionStore,
    SignalProtocolError, UsePQRatchet, message_encrypt, process_prekey_bundle,
};
use wacore_noise::{
    NoiseCertPolicy, NoiseCipher, XxHandshakeState,
    framing::{FrameDecoder, encode_frame},
};

use crate::{
    media::{self, EncryptedMedia, MediaKind, PendingMedia},
    messenger::{self, Event},
    session::Session,
};

const REGISTER: &str = "https://reg-e2ee.facebook.com/v2/fb_register_v2";
const HOST: &str = "web-chat-e2ee.facebook.com";
const ANSWER_LIMIT: Duration = Duration::from_secs(20);
const SIGNED_KEY_ID: u32 = 1;
const KEY_TYPE: u8 = 5;

type SignalResult<T> = std::result::Result<T, SignalProtocolError>;

#[derive(Clone, Default)]
pub struct Login {
    pub user: i64,
    pub app: String,
    pub token: String,
    pub revision: u64,
    pub platform: String,
    pub platform_version: String,
    pub browser: String,
}

pub enum Payload {
    Text(String),
    Reaction { target_id: String, target_from_me: bool, emoji: String },
    Media { media: PendingMedia, caption: String },
}

pub struct Outgoing {
    pub session: Session,
    pub login: Login,
    pub peer: i64,
    pub otid: i64,
    pub payload: Payload,
}

#[derive(Debug)]
struct Removed;

impl std::fmt::Display for Removed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Facebook removed RustMess from your devices. Turn on writing again.")
    }
}

impl std::error::Error for Removed {}

#[derive(Serialize, Deserialize)]
struct State {
    user: String,
    device: u16,
    uuid: String,
    registration: u32,
    identity: [u8; 32],
    noise: [u8; 32],
    signed: [u8; 32],
    signature: Vec<u8>,
    sessions: Sessions,
}

pub struct Device {
    state: State,
    path: PathBuf,
    key: [u8; 32],
    _lock: Option<File>,
}

impl Device {
    pub fn open(key: [u8; 32], user: i64) -> Result<Self> {
        let folder = std::env::home_dir().context("No user folder")?.join(".rustmess");
        fs::create_dir_all(&folder)?;
        set_mode(&folder, 0o700)?;
        let lock = File::create(folder.join(format!("{user}.lock")))?;
        ensure!(lock.try_lock().is_ok(), "RustMess is already running in another window.");
        let path = folder.join(format!("{user}.device"));
        let state = match fs::read(&path) {
            Ok(sealed) => unseal(&key, sealed)
                .with_context(|| format!("Could not read {}", path.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => State::new(user)?,
            Err(error) => return Err(error.into()),
        };
        Ok(Self { state, path, key, _lock: Some(lock) })
    }

    pub fn registered(&self) -> bool {
        self.state.device != 0
    }

    pub fn register(&mut self, agent: &Agent, session: &Session, login: &Login) -> Result<()> {
        ensure!(!login.token.is_empty(), "Messenger did not provide a token for encrypted chats.");
        self.save()?;
        let mut response = agent
            .post(REGISTER)
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .header("Origin", "https://www.facebook.com")
            .header("Referer", "https://www.facebook.com/")
            .header("User-Agent", &session.user_agent)
            .send(self.state.registration_form(login)?)
            .context("Could not reach Facebook")?;
        let answer: Value =
            response.body_mut().read_json().context("Facebook sent an unknown answer")?;
        let device = answer["wa_device_id"].as_u64().and_then(|id| u16::try_from(id).ok());
        match device {
            Some(device) if device != 0 && answer["status"] == 200 => self.state.device = device,
            _ => bail!(
                "Facebook refused the device ({}): {}",
                answer["status"],
                answer["message"].as_str().unwrap_or("no reason given")
            ),
        }
        self.save()
    }

    fn save(&self) -> Result<()> {
        let partial = self.path.with_extension("partial");
        fs::write(&partial, seal(&self.key, &self.state)?)?;
        set_mode(&partial, 0o600)?;
        fs::rename(&partial, &self.path).context("Could not save the device keys")
    }
}

fn set_mode(_path: &std::path::Path, _mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(_path, fs::Permissions::from_mode(_mode))?;
    }
    Ok(())
}

fn seal(key: &[u8; 32], state: &State) -> Result<Vec<u8>> {
    let key = RandomizedNonceKey::new(&AES_256_GCM, key)?;
    let mut body = serde_json::to_vec(state)?;
    let nonce = key.seal_in_place_append_tag(Aad::empty(), &mut body)?;
    Ok([nonce.as_ref().as_slice(), &body].concat())
}

fn unseal(key: &[u8; 32], mut sealed: Vec<u8>) -> Result<State> {
    let (nonce, body) = sealed.split_at_mut_checked(12).context("The file is damaged")?;
    let key = RandomizedNonceKey::new(&AES_256_GCM, key)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce)?;
    Ok(serde_json::from_slice(key.open_in_place(nonce, Aad::empty(), body)?)?)
}

fn random_pair() -> KeyPair {
    KeyPair::generate(&mut rand::rng())
}

fn pair(private: &[u8; 32]) -> Result<KeyPair> {
    let private = PrivateKey::deserialize(private)?;
    Ok(KeyPair::new(private.public_key()?, private))
}

impl State {
    fn new(user: i64) -> Result<Self> {
        let (identity, signed) = (random_pair(), random_pair());
        let signature = identity
            .private_key
            .calculate_signature(&signed.public_key.serialize(), &mut rand::rng())?;
        let mut uuid = u128::from_be_bytes(rand::random());
        uuid = uuid & !(0xf << 76) & !(0x3 << 62) | 0x4 << 76 | 0x2 << 62;
        let hex = format!("{uuid:032x}");
        Ok(Self {
            user: user.to_string(),
            device: 0,
            uuid: [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-"),
            registration: rand::random_range(1..0x4000),
            identity: *identity.private_key.serialize(),
            noise: *random_pair().private_key.serialize(),
            signed: *signed.private_key.serialize(),
            signature: signature.to_vec(),
            sessions: Sessions::default(),
        })
    }

    fn registration_form(&self, login: &Login) -> Result<String> {
        let encode = |bytes: &[u8]| BASE64.encode(bytes);
        let fields = [
            ("fbid", self.user.clone()),
            ("fb_cat", login.token.clone()),
            ("app_id", login.app.clone()),
            ("device_id", self.uuid.clone()),
            ("e_regid", encode(&self.registration.to_be_bytes())),
            ("e_keytype", encode(&[KEY_TYPE])),
            ("e_ident", encode(pair(&self.identity)?.public_key.public_key_bytes())),
            ("e_skey_id", encode(&SIGNED_KEY_ID.to_be_bytes()[1..])),
            ("e_skey_val", encode(pair(&self.signed)?.public_key.public_key_bytes())),
            ("e_skey_sig", encode(&self.signature)),
            ("debug_info", format!("appVersion:302.0.{}", login.revision)),
        ];
        Ok(fields.map(|(name, value)| format!("{name}={}", percent(&value))).join("&"))
    }

    fn client_payload(&self, session: &Session, login: &Login) -> Result<Vec<u8>> {
        let mut version = Vec::new();
        varint_field(&mut version, 1, 302);
        varint_field(&mut version, 2, 0);
        varint_field(&mut version, 3, login.revision);
        let mut agent = Vec::new();
        varint_field(&mut agent, 1, 32);
        bytes_field(&mut agent, 2, &version);
        bytes_field(&mut agent, 3, b"000");
        bytes_field(&mut agent, 4, b"000");
        bytes_field(&mut agent, 5, login.platform_version.as_bytes());
        bytes_field(&mut agent, 6, login.platform.as_bytes());
        bytes_field(&mut agent, 7, login.browser.as_bytes());
        bytes_field(&mut agent, 8, login.platform_version.as_bytes());
        varint_field(&mut agent, 10, 0);
        bytes_field(&mut agent, 11, b"en");
        bytes_field(&mut agent, 12, b"en");
        let mut out = Vec::new();
        varint_field(&mut out, 1, self.user.parse()?);
        varint_field(&mut out, 3, 0);
        bytes_field(&mut out, 5, &agent);
        varint_field(&mut out, 12, 1);
        varint_field(&mut out, 13, 1);
        varint_field(&mut out, 18, self.device.into());
        varint_field(&mut out, 20, 1);
        bytes_field(&mut out, 21, login.token.as_bytes());
        bytes_field(&mut out, 22, session.user_agent.as_bytes());
        varint_field(&mut out, 33, 1);
        Ok(out)
    }
}

fn percent(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => char::from(byte).to_string(),
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[derive(Default, Serialize, Deserialize)]
struct Sessions(HashMap<String, Vec<u8>>);

impl Sessions {
    fn fits(&self, address: &ProtocolAddress, identity: &IdentityKey) -> bool {
        self.0
            .get(address.as_str())
            .and_then(|record| SessionRecord::deserialize(record).ok())
            .and_then(|record| record.session_state()?.remote_identity_key().ok()?)
            .is_some_and(|known| known == *identity)
    }
}

#[async_trait::async_trait]
impl SessionStore for Sessions {
    async fn load_session(&self, address: &ProtocolAddress) -> SignalResult<Option<SessionRecord>> {
        self.0.get(address.as_str()).map(|record| SessionRecord::deserialize(record)).transpose()
    }

    async fn store_session(
        &mut self,
        address: &ProtocolAddress,
        record: SessionRecord,
    ) -> SignalResult<()> {
        self.0.insert(address.as_str().to_owned(), record.serialize()?);
        Ok(())
    }
}

struct Identity(IdentityKeyPair, u32);

#[async_trait::async_trait]
impl IdentityKeyStore for Identity {
    async fn get_identity_key_pair(&self) -> SignalResult<IdentityKeyPair> {
        Ok(self.0.clone())
    }

    async fn get_local_registration_id(&self) -> SignalResult<u32> {
        Ok(self.1)
    }

    async fn save_identity(
        &mut self,
        _: &ProtocolAddress,
        _: &IdentityKey,
    ) -> SignalResult<IdentityChange> {
        Ok(IdentityChange::NewOrUnchanged)
    }

    async fn is_trusted_identity(
        &self,
        _: &ProtocolAddress,
        _: &IdentityKey,
        _: Direction,
    ) -> SignalResult<bool> {
        Ok(true)
    }

    async fn get_identity(&self, _: &ProtocolAddress) -> SignalResult<Option<IdentityKey>> {
        Ok(None)
    }
}

fn address(jid: &Jid) -> ProtocolAddress {
    ProtocolAddress::new(&jid.user, u32::from(jid.device).into())
}

fn public_key(node: &Node, tag: &str) -> Result<PublicKey> {
    Ok(PublicKey::from_djb_public_key_bytes(child_bytes(node, tag)?)?)
}

fn bundle(user: &Node, device: u16) -> Result<PreKeyBundle> {
    let id = |node: &Node| -> Result<u32> {
        Ok(child_bytes(node, "id")?.iter().fold(0, |id, byte| id << 8 | u32::from(*byte)))
    };
    let registration = child_bytes(user, "registration")?.try_into()?;
    let one_time = user
        .get_optional_child("key")
        .map(|key| anyhow::Ok((id(key)?.into(), public_key(key, "value")?)))
        .transpose()?;
    let signed = user.get_optional_child("skey").context("No signed key")?;
    Ok(PreKeyBundle::new(
        u32::from_be_bytes(registration),
        u32::from(device).into(),
        one_time,
        id(signed)?.into(),
        public_key(signed, "value")?,
        child_bytes(signed, "signature")?,
        IdentityKey::new(public_key(user, "identity")?),
    )?)
}

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value > 0x7f {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn varint_field(out: &mut Vec<u8>, number: u64, value: u64) {
    varint(out, number << 3);
    varint(out, value);
}

fn bytes_field(out: &mut Vec<u8>, number: u64, body: &[u8]) {
    varint(out, number << 3 | 2);
    varint(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn nest(path: &[u64], body: &[u8]) -> Vec<u8> {
    path.iter().rev().fold(body.to_vec(), |body, number| {
        let mut out = Vec::new();
        bytes_field(&mut out, *number, &body);
        out
    })
}

fn application(text: &str, franking_key: &[u8; 32]) -> Vec<u8> {
    let mut consumer = nest(&[1, 1, 1, 1, 1], text.as_bytes());
    varint_field(&mut consumer, 2, 1);
    let mut metadata = Vec::new();
    varint_field(&mut metadata, 5, 0);
    varint_field(&mut metadata, 6, 0);
    bytes_field(&mut metadata, 8, franking_key);
    varint_field(&mut metadata, 9, 0);
    let mut out = nest(&[1, 4, 2], &consumer);
    bytes_field(&mut out, 2, &metadata);
    out
}

fn reaction_application(
    peer: &Jid,
    target_id: &str,
    target_from_me: bool,
    emoji: &str,
    timestamp_ms: i64,
    franking_key: &[u8; 32],
) -> Vec<u8> {
    let mut key = Vec::new();
    bytes_field(&mut key, 1, peer.to_string().as_bytes());
    varint_field(&mut key, 2, u64::from(target_from_me));
    bytes_field(&mut key, 3, target_id.as_bytes());
    let mut reaction = Vec::new();
    bytes_field(&mut reaction, 1, &key);
    bytes_field(&mut reaction, 2, emoji.as_bytes());
    varint_field(&mut reaction, 4, timestamp_ms as u64);
    let mut consumer = nest(&[1, 1, 1, 16], &reaction);
    varint_field(&mut consumer, 2, 1);
    let mut metadata = Vec::new();
    varint_field(&mut metadata, 5, 0);
    varint_field(&mut metadata, 6, 0);
    bytes_field(&mut metadata, 8, franking_key);
    varint_field(&mut metadata, 9, 0);
    let mut out = nest(&[1, 4, 2], &consumer);
    bytes_field(&mut out, 2, &metadata);
    out
}

fn media_application(
    media: &PendingMedia,
    caption: &str,
    enc: &EncryptedMedia,
    direct_path: &str,
    object_id: &str,
    thumb_upload: Option<(&EncryptedMedia, &str, &str, u32, u32)>,
    now_secs: i64,
    franking_key: &[u8; 32],
) -> Vec<u8> {
    let mut integral = Vec::new();
    bytes_field(&mut integral, 1, &enc.file_sha256);
    bytes_field(&mut integral, 2, &enc.media_key);
    bytes_field(&mut integral, 3, &enc.file_enc_sha256);
    bytes_field(&mut integral, 4, direct_path.as_bytes());
    varint_field(&mut integral, 5, now_secs as u64);

    let mut thumb = Vec::new();
    if let Some((t_enc, t_path, t_obj, tw, th)) = thumb_upload {
        let mut dl = Vec::new();
        bytes_field(&mut dl, 1, &t_enc.file_sha256);
        bytes_field(&mut dl, 2, &t_enc.file_enc_sha256);
        bytes_field(&mut dl, 3, t_path.as_bytes());
        bytes_field(&mut dl, 4, &t_enc.media_key);
        varint_field(&mut dl, 5, now_secs as u64);
        if !t_obj.is_empty() {
            bytes_field(&mut dl, 6, t_obj.as_bytes());
        }
        bytes_field(&mut thumb, 2, &dl);
        varint_field(&mut thumb, 3, tw.into());
        varint_field(&mut thumb, 4, th.into());
    } else {
        let (tw, th) = if media.width > 0 && media.height > 0 {
            let scale = (400.0 / media.width.max(media.height) as f32).min(1.0);
            (((media.width as f32 * scale).round() as u32).max(1), ((media.height as f32 * scale).round() as u32).max(1))
        } else {
            (400, 400)
        };
        varint_field(&mut thumb, 3, tw.into());
        varint_field(&mut thumb, 4, th.into());
    }

    let mut ancillary = Vec::new();
    if media.kind != MediaKind::Video {
        varint_field(&mut ancillary, 1, media.data.len() as u64);
    }
    bytes_field(&mut ancillary, 2, media.mime.as_bytes());
    bytes_field(&mut ancillary, 3, &thumb);
    if !object_id.is_empty() {
        bytes_field(&mut ancillary, 4, object_id.as_bytes());
    }

    let mut wa_media = Vec::new();
    bytes_field(&mut wa_media, 1, &integral);
    bytes_field(&mut wa_media, 2, &ancillary);

    let (field_num, msg_body) = match media.kind {
        MediaKind::Image => {
            let mut img_anc = Vec::new();
            if media.height > 0 {
                varint_field(&mut img_anc, 1, media.height.into());
            }
            if media.width > 0 {
                varint_field(&mut img_anc, 2, media.width.into());
            }
            let mut transport = nest(&[1, 1], &wa_media);
            bytes_field(&mut transport, 2, &img_anc);
            let mut sub = Vec::new();
            bytes_field(&mut sub, 1, &transport);
            varint_field(&mut sub, 2, 1);
            let mut msg = Vec::new();
            bytes_field(&mut msg, 1, &sub);
            if !caption.trim().is_empty() {
                bytes_field(&mut msg, 2, &nest(&[1], caption.as_bytes()));
            }
            (2u64, msg)
        }
        MediaKind::Video => {
            let mut vid_anc = Vec::new();
            if media.duration_ms > 0 {
                varint_field(&mut vid_anc, 1, media.duration_ms.div_ceil(1000).into());
            }
            if !caption.trim().is_empty() {
                bytes_field(&mut vid_anc, 2, &nest(&[1], caption.as_bytes()));
            }
            varint_field(&mut vid_anc, 3, 0); // gifPlayback = false
            if media.height > 0 {
                varint_field(&mut vid_anc, 4, media.height.into());
            }
            if media.width > 0 {
                varint_field(&mut vid_anc, 5, media.width.into());
            }
            if !enc.streaming_sidecar.is_empty() {
                bytes_field(&mut vid_anc, 6, &enc.streaming_sidecar);
            }
            varint_field(&mut vid_anc, 9, 0); // isHd = false
            let mut transport = nest(&[1, 1], &wa_media);
            bytes_field(&mut transport, 2, &vid_anc);
            let mut sub = Vec::new();
            bytes_field(&mut sub, 1, &transport);
            varint_field(&mut sub, 2, 1);
            let mut msg = Vec::new();
            bytes_field(&mut msg, 1, &sub);
            if !caption.trim().is_empty() {
                bytes_field(&mut msg, 2, &nest(&[1], caption.as_bytes()));
            }
            (9u64, msg)
        }
        MediaKind::Voice => {
            let mut aud_anc = Vec::new();
            if media.duration_ms > 0 {
                varint_field(&mut aud_anc, 1, (media.duration_ms / 1000).max(1).into());
            }
            if !media.waveform.is_empty() {
                bytes_field(&mut aud_anc, 4, &media.waveform);
            }
            let mut transport = nest(&[1, 1], &wa_media);
            bytes_field(&mut transport, 2, &aud_anc);
            let mut sub = Vec::new();
            bytes_field(&mut sub, 1, &transport);
            varint_field(&mut sub, 2, 1);
            let mut msg = Vec::new();
            bytes_field(&mut msg, 1, &sub);
            varint_field(&mut msg, 2, 1); // PTT = true
            (8u64, msg)
        }
        MediaKind::File => {
            let mut transport = nest(&[1, 1], &wa_media);
            bytes_field(&mut transport, 2, &[]);
            let mut sub = Vec::new();
            bytes_field(&mut sub, 1, &transport);
            varint_field(&mut sub, 2, 1);
            let mut msg = Vec::new();
            bytes_field(&mut msg, 1, &sub);
            bytes_field(&mut msg, 2, media.filename.as_bytes());
            (7u64, msg)
        }
    };

    let mut consumer = nest(&[1, 1, 1, field_num], &msg_body);
    varint_field(&mut consumer, 2, 1);
    let mut metadata = Vec::new();
    varint_field(&mut metadata, 5, 0);
    varint_field(&mut metadata, 6, 0);
    bytes_field(&mut metadata, 8, franking_key);
    varint_field(&mut metadata, 9, 0);
    let mut out = nest(&[1, 4, 2], &consumer);
    bytes_field(&mut out, 2, &metadata);
    out
}

fn transport(application: &[u8], padding: &[u8], chat: Option<&Jid>) -> Vec<u8> {
    let mut payload = nest(&[1], application);
    varint_field(&mut payload, 2, 2);
    let mut integral = nest(&[1], padding);
    if let Some(chat) = chat {
        bytes_field(&mut integral, 2, &nest(&[1], chat.to_string().as_bytes()));
    }
    let mut protocol = nest(&[1], &integral);
    bytes_field(&mut protocol, 2, &[]);
    let mut out = nest(&[1, 1], &payload);
    bytes_field(&mut out, 2, &protocol);
    out
}

fn encode_node(node: &Node, out: &mut Vec<u8>) {
    encode_list(1 + 2 * node.attrs.len() + usize::from(node.content.is_some()), out);
    encode_text(&node.tag, out);
    for (name, value) in node.attrs.iter() {
        encode_text(name, out);
        match value {
            NodeValue::String(text) => encode_text(text, out),
            NodeValue::Jid(jid) if jid.server == Server::Messenger => {
                out.push(token::FB_JID);
                encode_text(&jid.user, out);
                out.extend(jid.device.to_be_bytes());
                encode_text(jid.server.as_str(), out);
            }
            NodeValue::Jid(jid) => {
                out.push(token::JID_PAIR);
                match jid.user.as_str() {
                    "" => out.push(token::LIST_EMPTY),
                    user => encode_text(user, out),
                }
                encode_text(jid.server.as_str(), out);
            }
        }
    }
    match &node.content {
        Some(NodeContent::Nodes(nodes)) => {
            encode_list(nodes.len(), out);
            nodes.iter().for_each(|node| encode_node(node, out));
        }
        Some(NodeContent::Bytes(bytes)) => encode_bytes(bytes, out),
        Some(NodeContent::String(text)) => encode_text(text, out),
        None => {}
    }
}

fn encode_list(length: usize, out: &mut Vec<u8>) {
    match length {
        0 => out.push(token::LIST_EMPTY),
        1..=0xff => out.extend([token::LIST_8, length as u8]),
        _ => {
            out.push(token::LIST_16);
            out.extend((length as u16).to_be_bytes());
        }
    }
}

fn encode_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    let length = (bytes.len() as u32).to_be_bytes();
    match bytes.len() {
        0..=0xff => out.extend([token::BINARY_8, length[3]]),
        0x100..=0xf_ffff => {
            out.push(token::BINARY_20);
            out.extend(&length[1..]);
        }
        _ => {
            out.push(token::BINARY_32);
            out.extend(length);
        }
    }
    out.extend_from_slice(bytes);
}

fn encode_text(text: &str, out: &mut Vec<u8>) {
    match token::index_of_token(text) {
        Some(TokenKind::Single(token)) => return out.push(token),
        Some(TokenKind::Double(dictionary, token)) => {
            return out.extend([token::DICTIONARY_0 + dictionary, token]);
        }
        None => {}
    }
    for (kind, alphabet) in [(token::NIBBLE_8, "0123456789-."), (token::HEX_8, "0123456789ABCDEF")]
    {
        let digits: Option<Vec<u8>> =
            text.chars().map(|c| alphabet.find(c).map(|digit| digit as u8)).collect();
        if let Some(digits) = digits.filter(|digits| (1..0x80).contains(&digits.len())) {
            let odd = (digits.len() % 2) as u8;
            out.extend([kind, digits.len().div_ceil(2) as u8 | odd << 7]);
            out.extend(digits.chunks(2).map(|two| two[0] << 4 | two.get(1).unwrap_or(&15)));
            return;
        }
    }
    encode_bytes(text.as_bytes(), out);
}

fn attr(node: &Node, name: &str) -> Option<String> {
    node.attrs.get(name).map(|value| value.as_str().into_owned())
}

fn child_bytes<'a>(node: &'a Node, tag: &str) -> Result<&'a [u8]> {
    match node.get_optional_child(tag).and_then(|child| child.content.as_ref()) {
        Some(NodeContent::Bytes(bytes)) => Ok(bytes),
        _ => bail!("Field {tag} is missing from the answer"),
    }
}

fn server() -> Jid {
    Jid::new("", Server::Pn)
}

fn person(user: &str) -> Jid {
    Jid::new(user, Server::Messenger)
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

struct Chat {
    socket: Socket,
    frames: FrameDecoder,
    write: NoiseCipher,
    read: NoiseCipher,
    written: u32,
    received: u32,
    id_prefix: String,
    next_id: u32,
    broken: Vec<ProtocolAddress>,
    read_receipts: Vec<(i64, i64)>,
}

impl Chat {
    fn open(state: &State, session: &Session, login: &Login) -> Result<Self> {
        ensure!(!login.token.is_empty(), "Messenger did not provide a token for encrypted chats.");
        let socket = messenger::open_socket(HOST, &format!("wss://{HOST}/ws/chat"), session)?;
        Self::log_in(socket, state, session, login, NoiseCertPolicy::Strict)
    }

    fn log_in(
        mut socket: Socket,
        state: &State,
        session: &Session,
        login: &Login,
        certificates: NoiseCertPolicy,
    ) -> Result<Self> {
        let mut frames = FrameDecoder::new();
        let handshake = XxHandshakeState::new_with_cert_policy(
            pair(&state.noise)?,
            state.client_payload(session, login)?,
            &WA_CONN_HEADER,
            certificates,
        )?;
        let hello = encode_frame(&handshake.build_client_hello()?, Some(&WA_CONN_HEADER))?;
        socket.send(WsMessage::binary(hello))?;
        let until = Instant::now() + ANSWER_LIMIT;
        let hello = loop {
            ensure!(Instant::now() < until, "The encrypted chat server is not answering");
            if let Some(frame) = read_frame(&mut socket, &mut frames)? {
                break frame;
            }
        };
        let finish = handshake.into_client_finish(&hello)?;
        socket.send(WsMessage::binary(encode_frame(finish.message(), None)?))?;
        let keys = finish.finish()?;
        let mut chat = Self {
            socket,
            frames,
            write: keys.write_cipher,
            read: keys.read_cipher,
            written: 0,
            received: 0,
            id_prefix: format!("{}.{}-", rand::random::<u16>(), rand::random::<u16>()),
            next_id: 0,
            broken: Vec::new(),
            read_receipts: Vec::new(),
        };
        chat.wait(|node| node.tag == "success")?;
        Ok(chat)
    }

    fn send(&mut self, node: &Node) -> Result<()> {
        let mut plain = vec![0];
        encode_node(node, &mut plain);
        let sealed = self.write.encrypt_with_counter(self.written, &plain)?;
        self.written += 1;
        Ok(self.socket.send(WsMessage::binary(encode_frame(&sealed, None)?))?)
    }

    fn read(&mut self) -> Result<Option<Node>> {
        let Some(mut frame) = read_frame(&mut self.socket, &mut self.frames)? else {
            return Ok(None);
        };
        self.read.decrypt_in_place_with_counter(self.received, &mut frame)?;
        self.received += 1;
        Ok(Some(unmarshal_ref(&unpack(&frame)?)?.to_owned()))
    }

    fn wait(&mut self, wanted: impl Fn(&Node) -> bool) -> Result<Node> {
        let until = Instant::now() + ANSWER_LIMIT;
        while Instant::now() < until {
            if let Some(node) = self.read()? {
                if wanted(&node) {
                    return Ok(node);
                }
                self.answer(&node)?;
            }
        }
        bail!("The encrypted chat server is not answering")
    }

    fn fresh_id(&mut self) -> String {
        self.next_id += 1;
        format!("{}{}", self.id_prefix, self.next_id - 1)
    }

    fn request(&mut self, namespace: &str, child: Node) -> Result<Node> {
        let id = self.fresh_id();
        let node = NodeBuilder::new("iq")
            .attr("id", id.as_str())
            .attr("type", "get")
            .attr("to", server())
            .attr("xmlns", namespace)
            .children([child])
            .build();
        self.send(&node)?;
        let answer = self.wait(|node| node.tag == "iq" && attr(node, "id").as_ref() == Some(&id))?;
        if attr(&answer, "type").as_deref() != Some("result") {
            let error = answer.get_optional_child("error").and_then(|error| attr(error, "code"));
            bail!("Facebook refused the request ({})", error.as_deref().unwrap_or("?"));
        }
        Ok(answer)
    }

    fn answer(&mut self, node: &Node) -> Result<()> {
        let kind = attr(node, "type");
        match &*node.tag {
            "message" | "receipt" | "notification" => {
                if node.tag == "receipt"
                    && let Some(from) = node.attrs.get("from").and_then(NodeValue::to_jid)
                {
                    match kind.as_deref() {
                        Some("retry") => self.broken.push(address(&from)),
                        Some("read") => {
                            if let Ok(peer) = from.user.parse::<i64>() {
                                let at_ms = attr(node, "t")
                                    .and_then(|t| t.parse::<i64>().ok())
                                    .map(|secs| secs.saturating_mul(1000))
                                    .unwrap_or_else(|| {
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .unwrap_or_default()
                                            .as_millis() as i64
                                    });
                                self.read_receipts.push((peer, at_ms));
                            }
                        }
                        _ => {}
                    }
                }
                let mut ack = NodeBuilder::new("ack").attr("class", node.tag.as_ref());
                for (name, source) in [
                    ("id", "id"),
                    ("to", "from"),
                    ("type", "type"),
                    ("participant", "participant"),
                    ("recipient", "recipient"),
                ] {
                    if let Some(value) = node.attrs.get(source) {
                        ack = ack.attr(name, value.clone());
                    }
                }
                self.send(&ack.build())
            }
            "iq" if kind.as_deref() == Some("get") => {
                let id = self.fresh_id();
                let pong = NodeBuilder::new("iq").attr("to", server()).attr("type", "result");
                self.send(&pong.attr("id", id.as_str()).build())
            }
            "failure" => match attr(node, "reason").as_deref() {
                Some("401" | "415") => Err(Removed.into()),
                Some("413" | "414" | "418") => {
                    bail!("The encrypted chat token expired. Restart RustMess.")
                }
                reason => bail!("Facebook refused the connection ({})", reason.unwrap_or("?")),
            },
            "stream:error" => bail!("Facebook closed the encrypted connection"),
            _ => Ok(()),
        }
    }

    fn media_conn(&mut self) -> Result<(String, String)> {
        let id = self.fresh_id();
        let node = NodeBuilder::new("iq")
            .attr("id", id.as_str())
            .attr("type", "set")
            .attr("to", server())
            .attr("xmlns", "w:m")
            .children([NodeBuilder::new("media_conn").build()])
            .build();
        self.send(&node)?;
        let answer = self.wait(|node| node.tag == "iq" && attr(node, "id").as_ref() == Some(&id))?;
        if attr(&answer, "type").as_deref() != Some("result") {
            bail!("Facebook refused the media connection request");
        }
        let conn = answer.get_optional_child("media_conn").context("No media_conn in answer")?;
        let auth = attr(conn, "auth").context("No media auth token")?;
        let host = conn
            .get_children_by_tag("host")
            .filter_map(|h| attr(h, "hostname"))
            .last()
            .context("No media upload host")?;
        Ok((host, auth))
    }

    fn devices(&mut self, people: &[Jid]) -> Result<Vec<(Jid, IdentityKey)>> {
        let users = people.iter().map(|jid| NodeBuilder::new("user").attr("jid", jid.clone()));
        let users = NodeBuilder::new("users").children(users.map(NodeBuilder::build)).build();
        let answer = self.request("fbid:devices", users)?;
        let users = answer.get_optional_child("users").context("No device list")?;
        let mut found = Vec::new();
        for user in users.get_children_by_tag("user") {
            let jid = user.attrs.get("jid").and_then(NodeValue::to_jid);
            let (Some(jid), Some(devices)) = (jid, user.get_optional_child("devices")) else {
                continue;
            };
            for device in devices.get_children_by_tag("device") {
                let id = attr(device, "id").context("Device without a number")?.parse()?;
                let identity = IdentityKey::new(public_key(device, "identity")?);
                found.push((Jid { device: id, ..person(&jid.user) }, identity));
            }
        }
        Ok(found)
    }
}

fn read_frame(socket: &mut Socket, frames: &mut FrameDecoder) -> Result<Option<Vec<u8>>> {
    loop {
        if let Some(frame) = frames.decode_frame() {
            return Ok(Some(frame.to_vec()));
        }
        match socket.read() {
            Ok(WsMessage::Binary(bytes)) => frames.feed(&bytes),
            Ok(WsMessage::Close(_)) => bail!("Facebook closed the encrypted connection"),
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub fn start(device: Device, agent: Agent) -> (mpsc::Sender<Outgoing>, UnboundedReceiver<Event>) {
    let (outgoing, inbox) = mpsc::channel();
    let (outbox, events) = unbounded();
    std::thread::spawn(move || run(device, agent, inbox, outbox));
    (outgoing, events)
}

fn run(
    mut device: Device,
    agent: Agent,
    inbox: mpsc::Receiver<Outgoing>,
    outbox: UnboundedSender<Event>,
) {
    let mut chat = None;
    loop {
        let next = match &mut chat {
            None => inbox.recv().map_err(|_| TryRecvError::Disconnected),
            Some(_) => inbox.try_recv(),
        };
        let error = match next {
            Ok(message) => {
                let result = deliver(&mut device, &agent, &mut chat, &message);
                let otid = message.otid;
                outbox
                    .unbounded_send(match &result {
                        Ok(()) => Event::Sent(otid),
                        Err(error) => {
                            let msg = format!("{error:#}");
                            eprintln!("e2ee send error (otid={otid}): {msg}");
                            Event::SendFailed { otid, message: msg }
                        }
                    })
                    .ok();
                result.err()
            }
            Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => chat.as_mut().and_then(|chat: &mut Chat| {
                chat.read().and_then(|node| node.map_or(Ok(()), |node| chat.answer(&node))).err()
            }),
        };
        if let Some(chat) = &mut chat {
            for (peer, at_ms) in chat.read_receipts.drain(..) {
                outbox.unbounded_send(Event::PeerRead { peer, at_ms }).ok();
            }
        }
        if let Some(error) = error {
            chat = None;
            if error.is::<Removed>() {
                fs::remove_file(&device.path).ok();
                outbox.unbounded_send(Event::DeviceRemoved).ok();
                return;
            }
        }
    }
}

fn deliver(
    device: &mut Device,
    agent: &Agent,
    slot: &mut Option<Chat>,
    message: &Outgoing,
) -> Result<()> {
    ensure!(device.state.user == message.login.user.to_string(), "This device belongs to another account.");
    let people = [person(&message.peer.to_string()), person(&device.state.user)];
    let known = slot.as_mut().and_then(|chat| chat.devices(&people).ok());
    let devices = match known {
        Some(devices) => devices,
        None => {
            *slot = None;
            let chat = slot.insert(Chat::open(&device.state, &message.session, &message.login)?);
            chat.devices(&people)?
        }
    };
    let chat = slot.as_mut().context("Not connected")?;
    send_payload(device, agent, chat, devices, &people[0], message)
}

fn upload_e2ee_blob(
    agent: &Agent,
    chat: &mut Chat,
    session: &Session,
    plaintext: &[u8],
    kind: MediaKind,
) -> Result<(EncryptedMedia, String, String)> {
    let enc = media::encrypt_e2ee_media(plaintext, kind)?;
    let (host, auth) = chat.media_conn()?;
    let token = URL_SAFE.encode(enc.file_enc_sha256);
    let url = format!(
        "https://{host}/wa-msgr/mms/{}/{token}?auth={}&token={}",
        kind.mms_type(),
        percent(&auth),
        percent(&token)
    );
    let mut response = agent
        .post(&url)
        .header("Origin", "https://www.facebook.com")
        .header("Referer", "https://www.facebook.com/")
        .header("User-Agent", &session.user_agent)
        .send(&enc.ciphertext)
        .context("Could not upload encrypted attachment")?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()?;
    if !(200..300).contains(&status) {
        let snippet: String = text.chars().take(200).collect();
        bail!("Encrypted media upload failed (HTTP {status}): {snippet}");
    }
    let answer: Value =
        serde_json::from_str(&text).context("Unknown answer from encrypted media server")?;
    let direct_path = answer["direct_path"]
        .as_str()
        .context("Encrypted media upload returned no path")?
        .to_owned();
    let object_id = answer["object_id"]
        .as_str()
        .or_else(|| answer["handle"].as_str())
        .unwrap_or_default()
        .to_owned();
    Ok((enc, direct_path, object_id))
}

fn send_payload(
    device: &mut Device,
    agent: &Agent,
    chat: &mut Chat,
    mut devices: Vec<(Jid, IdentityKey)>,
    peer: &Jid,
    message: &Outgoing,
) -> Result<()> {
    let state = &mut device.state;
    for address in chat.broken.drain(..) {
        state.sessions.0.remove(address.as_str());
    }
    devices.retain(|(jid, _)| !(jid.user == state.user && jid.device == state.device));
    ensure!(
        devices.iter().any(|(jid, _)| jid.user == peer.user),
        "This person has no device with encrypted chats."
    );

    let pair = pair(&state.identity)?;
    let identity = IdentityKeyPair::new(IdentityKey::new(pair.public_key), pair.private_key);
    let mut identity = Identity(identity, state.registration);
    let missing: Vec<Node> = devices
        .iter()
        .filter(|(jid, key)| !state.sessions.fits(&address(jid), key))
        .map(|(jid, _)| NodeBuilder::new("user").attr("jid", jid.clone()).build())
        .collect();
    if !missing.is_empty() {
        let answer = chat.request("encrypt", NodeBuilder::new("key").children(missing).build())?;
        let list = answer.get_optional_child("list").context("No device keys")?;
        for user in list.get_children_by_tag("user") {
            let Some(jid) = user.attrs.get("jid").and_then(NodeValue::to_jid) else { continue };
            let Ok(bundle) = bundle(user, jid.device) else { continue };
            let address = address(&jid);
            state.sessions.0.remove(address.as_str());
            block_on(process_prekey_bundle(
                &address,
                &mut state.sessions,
                &mut identity,
                &bundle,
                &mut rand::rng(),
                UsePQRatchet::No,
            ))
            .map_err(|error| anyhow!("The device keys do not match: {error}"))?;
        }
    }
    devices.retain(|(jid, key)| state.sessions.fits(&address(jid), key));
    ensure!(
        devices.iter().any(|(jid, _)| jid.user == peer.user),
        "Facebook did not provide this person's keys. Try again later."
    );

    let franking_key: [u8; 32] = rand::random();
    let (application, msg_type, mediatype, hide_fail) = match &message.payload {
        Payload::Text(text) => (application(text, &franking_key), "text", None, false),
        Payload::Reaction { target_id, target_from_me, emoji } => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            (
                reaction_application(peer, target_id, *target_from_me, emoji, now_ms, &franking_key),
                "reaction",
                None,
                true,
            )
        }
        Payload::Media { media, caption } => {
            let (enc, direct_path, object_id) =
                upload_e2ee_blob(agent, chat, &message.session, &media.data, media.kind)?;
            let thumb_uploaded = if media.kind == MediaKind::Video
                && let Some((thumb_bytes, tw, th)) = &media.thumbnail
            {
                upload_e2ee_blob(agent, chat, &message.session, thumb_bytes, MediaKind::Image)
                    .ok()
                    .map(|(t_enc, t_path, t_obj)| (t_enc, t_path, t_obj, *tw, *th))
            } else {
                None
            };
            let thumb_ref = thumb_uploaded
                .as_ref()
                .map(|(e, p, o, w, h)| (e, p.as_str(), o.as_str(), *w, *h));
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            (
                media_application(
                    media,
                    caption,
                    &enc,
                    &direct_path,
                    &object_id,
                    thumb_ref,
                    now_secs,
                    &franking_key,
                ),
                "media",
                Some(media.kind.media_type_attr()),
                false,
            )
        }
    };
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &franking_key), &application);
    let padding = rand::random_range(1..=16u8);
    let padding = vec![padding; padding.into()];
    let theirs = transport(&application, &padding, None);
    let ours = transport(&application, &padding, Some(peer));
    let mut copies = Vec::new();
    for (jid, _) in &devices {
        let plain = if jid.user == state.user { &ours } else { &theirs };
        let sealed =
            block_on(message_encrypt(plain, &address(jid), &mut state.sessions, &mut identity))?;
        let kind = match &sealed {
            CiphertextMessage::PreKeySignalMessage(_) => "pkmsg",
            _ => "msg",
        };
        let mut enc = NodeBuilder::new("enc").attr("v", "3").attr("type", kind);
        if let Some(mt) = mediatype {
            enc = enc.attr("mediatype", mt);
        }
        if hide_fail {
            enc = enc.attr("decrypt-fail", "hide");
        }
        let enc = enc.bytes(sealed.serialize()).build();
        copies.push(NodeBuilder::new("to").attr("jid", jid.clone()).children([enc]).build());
    }
    device.save()?;

    let id = message.otid.to_string();
    let tag = NodeBuilder::new("franking_tag").bytes(tag.as_ref()).build();
    let mut children = vec![
        NodeBuilder::new("franking").children([tag]).build(),
        NodeBuilder::new("participants").children(copies).build(),
    ];
    if hide_fail {
        children.push(NodeBuilder::new("meta").attr("decrypt-fail", "hide").build());
    }
    let stanza = NodeBuilder::new("message")
        .attr("id", id.as_str())
        .attr("to", peer.clone())
        .attr("type", msg_type)
        .children(children)
        .build();
    let answer = chat
        .send(&stanza)
        .and_then(|()| chat.wait(|node| node.tag == "ack" && attr(node, "id").as_ref() == Some(&id)))
        .context("The connection dropped, so the message may not have arrived.")?;
    match attr(&answer, "error").or_else(|| attr(&answer, "application_error")).as_deref() {
        None => Ok(()),
        Some("10009") => bail!("You cannot write to this person."),
        Some(code) => bail!("Facebook refused the message ({code})."),
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use wacore_libsignal::protocol::{
        PreKeyId, PreKeyRecord, PreKeySignalMessage, PreKeyStore, SignalMessage, SignedPreKeyId,
        SignedPreKeyRecord, SignedPreKeyStore, message_decrypt,
    };
    use wacore_noise::{NoiseHandshake, test_util::build_cert_chain_bytes};

    use super::*;
    use crate::backup::at;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn session() -> Session {
        Session { cookies: String::new(), user_agent: "ua".into() }
    }

    fn login(user: i64) -> Login {
        Login {
            user,
            app: "9".into(),
            token: "cat".into(),
            revision: 77,
            platform: "Windows".into(),
            platform_version: "10".into(),
            browser: "Edge".into(),
        }
    }

    #[test]
    fn encodes_like_the_web_client() {
        let user = "100001234567890";
        let users = NodeBuilder::new("user").attr("jid", person(user)).build();
        let query = NodeBuilder::new("iq")
            .attr("id", "123.456-0")
            .attr("type", "get")
            .attr("to", server())
            .attr("xmlns", "fbid:devices")
            .children([NodeBuilder::new("users").children([users]).build()])
            .build();
        let mut out = vec![0];
        encode_node(&query, &mut out);
        assert_eq!(
            hex(&out),
            "00f80a1908ff85123b456a0f042911fa000316edaff801f802fc057573657273f801f8030e0cf6ff8810\
             0001234567890f0000cc"
        );

        let enc = NodeBuilder::new("enc").attr("v", "3").attr("type", "pkmsg").bytes([7; 300]);
        let device = Jid { device: 12, ..person(user) };
        let to = NodeBuilder::new("to").attr("jid", device).children([enc.build()]).build();
        let tag = NodeBuilder::new("franking_tag").bytes([1, 2, 3]).build();
        let message = NodeBuilder::new("message")
            .attr("id", "7411929323512345678")
            .attr("to", person(user))
            .attr("type", "text")
            .children([
                NodeBuilder::new("franking").children([tag]).build(),
                NodeBuilder::new("participants").children([to]).build(),
            ])
            .build();
        let mut out = vec![0];
        encode_node(&message, &mut out);
        assert_eq!(
            hex(&out),
            "00f8081308ff8a7411929323512345678f11f6ff88100001234567890f0000cc0438f802f802fc086672\
             616e6b696e67f801f802fc0c6672616e6b696e675f746167fc03010203f8026bf801f804110cf6ff8810\
             0001234567890f000cccf801f8061d51a20453fd00012c"
                .to_owned()
                + &"07".repeat(300)
        );

        assert_eq!(
            hex(&application("Cześć", &[9; 32])),
            "0a17221512130a0f0a0d0a0b0a090a07437a65c59bc4871001122828003000422009090909090909090909\
             090909090909090909090909090909090909090909094800"
        );
        assert_eq!(
            hex(&transport(&[1, 2, 3], &[2, 2], Some(&person("55")))),
            "0a090a070a03010203100212130a0f0a02020212090a073535406d7367721200"
        );
        assert_eq!(
            hex(&transport(&[1, 2, 3], &[2, 2], None)),
            "0a090a070a03010203100212080a040a0202021200"
        );
        let mut state = State::new(100001234567890).unwrap();
        state.device = 12;
        assert_eq!(
            hex(&state.client_payload(&session(), &login(100001234567890)).unwrap()),
            "08d285c1d0b5de1618002a360820120708ae021000184d1a0330303022033030302a023130320757696e\
             646f77733a04456467654202313050005a02656e6202656e6001680190010ca00101aa0103636174b201027561880201"
        );
    }

    #[test]
    fn keeps_the_device_sealed_on_disk() {
        let state = State::new(5).unwrap();
        let sealed = seal(&[1; 32], &state).unwrap();
        assert_eq!(unseal(&[1; 32], sealed.clone()).unwrap().identity, state.identity);
        assert!(unseal(&[2; 32], sealed).is_err());
        assert!(unseal(&[1; 32], vec![0; 5]).is_err());

        let form = state.registration_form(&Login { token: "a+/=".into(), ..login(5) }).unwrap();
        assert!(form.starts_with("fbid=5&fb_cat=a%2B%2F%3D&app_id=9&device_id="));
        assert!(form.contains("&e_keytype=BQ%3D%3D&") && form.contains("&e_skey_id=AAAB&"));
        assert!(form.ends_with("&debug_info=appVersion%3A302.0.77"));
        let version = &state.uuid.as_bytes()[14..20];
        assert!(version[0] == b'4' && b"89ab".contains(&version[5]), "{}", state.uuid);
    }

    struct Receiver {
        jid: Jid,
        identity: Identity,
        signed: KeyPair,
        one_time: KeyPair,
        sessions: Sessions,
    }

    #[async_trait::async_trait]
    impl PreKeyStore for Receiver {
        async fn get_pre_key(&self, id: PreKeyId) -> SignalResult<PreKeyRecord> {
            assert_eq!(id, 2.into());
            Ok(PreKeyRecord::new(id, &self.one_time))
        }
        async fn save_pre_key(&mut self, _: PreKeyId, _: &PreKeyRecord) -> SignalResult<()> {
            unreachable!()
        }
        async fn remove_pre_key(&mut self, _: PreKeyId) -> SignalResult<()> {
            Ok(())
        }
    }

    struct Signed(SignedPreKeyRecord);

    #[async_trait::async_trait]
    impl SignedPreKeyStore for Signed {
        async fn get_signed_pre_key(&self, id: SignedPreKeyId) -> SignalResult<SignedPreKeyRecord> {
            assert_eq!(id, SIGNED_KEY_ID.into());
            Ok(self.0.clone())
        }
        async fn save_signed_pre_key(
            &mut self,
            _: SignedPreKeyId,
            _: &SignedPreKeyRecord,
        ) -> SignalResult<()> {
            unreachable!()
        }
    }

    impl Receiver {
        fn new(user: &str, device: u16) -> Self {
            let identity = random_pair();
            let identity =
                IdentityKeyPair::new(IdentityKey::new(identity.public_key), identity.private_key);
            Self {
                jid: Jid { device, ..person(user) },
                identity: Identity(identity, 99),
                signed: random_pair(),
                one_time: random_pair(),
                sessions: Sessions::default(),
            }
        }

        fn signature(&self) -> Vec<u8> {
            let key = self.identity.0.private_key();
            let signed = self.signed.public_key.serialize();
            key.calculate_signature(&signed, &mut rand::rng()).unwrap().to_vec()
        }

        fn key(key: &PublicKey) -> Vec<u8> {
            key.public_key_bytes().to_vec()
        }

        fn listed(&self) -> Node {
            let identity = Self::key(self.identity.0.public_key());
            NodeBuilder::new("device")
                .attr("id", self.jid.device.to_string())
                .children([NodeBuilder::new("identity").bytes(identity).build()])
                .build()
        }

        fn bundle(&self) -> Node {
            let field = |tag, bytes: Vec<u8>| NodeBuilder::new(tag).bytes(bytes).build();
            NodeBuilder::new("user")
                .attr("jid", self.jid.clone())
                .children([
                    field("registration", 99u32.to_be_bytes().to_vec()),
                    field("type", vec![KEY_TYPE]),
                    field("identity", Self::key(self.identity.0.public_key())),
                    NodeBuilder::new("key")
                        .children([
                            field("id", vec![0, 0, 2]),
                            field("value", Self::key(&self.one_time.public_key)),
                        ])
                        .build(),
                    NodeBuilder::new("skey")
                        .children([
                            field("id", vec![0, 0, 1]),
                            field("value", Self::key(&self.signed.public_key)),
                            field("signature", self.signature()),
                        ])
                        .build(),
                ])
                .build()
        }

        fn decrypt(&mut self, from: &Jid, enc: &Node) -> Vec<u8> {
            let Some(NodeContent::Bytes(bytes)) = &enc.content else { panic!() };
            let message = match attr(enc, "type").as_deref() {
                Some("pkmsg") => CiphertextMessage::PreKeySignalMessage(
                    PreKeySignalMessage::try_from(bytes.as_slice()).unwrap(),
                ),
                _ => CiphertextMessage::SignalMessage(
                    SignalMessage::try_from(bytes.as_slice()).unwrap(),
                ),
            };
            let signed = SignedPreKeyRecord::new(
                SIGNED_KEY_ID.into(),
                0u64,
                &self.signed,
                &self.signature(),
            );
            let mut sessions = std::mem::take(&mut self.sessions);
            let mut identity = Identity(self.identity.0.clone(), self.identity.1);
            let result = block_on(message_decrypt(
                &message,
                &address(from),
                &mut sessions,
                &mut identity,
                self,
                &Signed(signed.unwrap()),
                &mut rand::rng(),
                UsePQRatchet::No,
            ));
            self.sessions = sessions;
            result.unwrap().plaintext
        }
    }

    struct FakeServer {
        socket: WebSocket<TcpStream>,
        frames: FrameDecoder,
        write: NoiseCipher,
        read: NoiseCipher,
        counters: [u32; 2],
    }

    impl FakeServer {
        fn accept(listener: &TcpListener) -> Self {
            let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            let mut frames = FrameDecoder::new();
            let hello = socket.read().unwrap().into_data();
            assert_eq!(hello[..4], WA_CONN_HEADER);
            frames.feed(&hello[4..]);
            let hello = frames.decode_frame().unwrap();
            let theirs = at(&hello, &[2, 1]).unwrap();

            let (ephemeral, fixed) = (random_pair(), random_pair());
            let public = |pair: &KeyPair| *pair.public_key.public_key_bytes();
            let pattern = wacore_binary::consts::NOISE_PATTERN_XX;
            let mut noise = NoiseHandshake::new(pattern, &WA_CONN_HEADER).unwrap();
            noise.authenticate(theirs);
            noise.authenticate(&public(&ephemeral));
            noise.mix_shared_secret(ephemeral.private_key.serialize(), theirs).unwrap();
            let sealed_static = noise.encrypt(&public(&fixed)).unwrap();
            noise.mix_shared_secret(fixed.private_key.serialize(), theirs).unwrap();
            let certificate = noise.encrypt(&build_cert_chain_bytes(&public(&fixed))).unwrap();
            let mut answer = Vec::new();
            bytes_field(&mut answer, 1, &public(&ephemeral));
            bytes_field(&mut answer, 2, &sealed_static);
            bytes_field(&mut answer, 3, &certificate);
            let answer = encode_frame(&nest(&[3], &answer), None).unwrap();
            socket.send(WsMessage::binary(answer)).unwrap();

            frames.feed(&socket.read().unwrap().into_data());
            let finish = frames.decode_frame().unwrap();
            let client = noise.decrypt(at(&finish, &[4, 1]).unwrap()).unwrap();
            noise.mix_shared_secret(ephemeral.private_key.serialize(), &client).unwrap();
            let payload = noise.decrypt(at(&finish, &[4, 2]).unwrap()).unwrap();
            assert_eq!(at(&payload, &[21]).unwrap(), b"cat");
            let (read, write) = noise.finish().unwrap();
            let mut server = Self { socket, frames, write, read, counters: [0; 2] };
            server.send(NodeBuilder::new("success"));
            server
        }

        fn send(&mut self, node: NodeBuilder) {
            let mut plain = vec![0];
            encode_node(&node.build(), &mut plain);
            let sealed = self.write.encrypt_with_counter(self.counters[0], &plain).unwrap();
            self.counters[0] += 1;
            let frame = encode_frame(&sealed, None).unwrap();
            self.socket.send(WsMessage::binary(frame)).unwrap();
        }

        fn read(&mut self) -> Node {
            loop {
                if let Some(mut frame) = self.frames.decode_frame() {
                    self.read.decrypt_in_place_with_counter(self.counters[1], &mut frame).unwrap();
                    self.counters[1] += 1;
                    return unmarshal_ref(&unpack(&frame).unwrap()).unwrap().to_owned();
                }
                self.frames.feed(&self.socket.read().unwrap().into_data());
            }
        }

        fn result(&mut self, query: &Node, child: Node) {
            let id = attr(query, "id").unwrap();
            let answer = NodeBuilder::new("iq").attr("id", id).attr("type", "result");
            self.send(answer.attr("from", server()).children([child]));
        }

        fn list_devices(&mut self, devices: &[&Receiver]) {
            let query = self.read();
            assert_eq!(attr(&query, "xmlns").as_deref(), Some("fbid:devices"));
            let users = ["7", "5"].map(|user| {
                let own = devices.iter().filter(|device| device.jid.user == user);
                let list = NodeBuilder::new("devices").children(own.map(|device| device.listed()));
                NodeBuilder::new("user").attr("jid", person(user)).children([list.build()]).build()
            });
            self.result(&query, NodeBuilder::new("users").children(users).build());
        }

        fn give_keys(&mut self, devices: &[&Receiver]) {
            let query = self.read();
            assert_eq!(attr(&query, "xmlns").as_deref(), Some("encrypt"));
            let asked = query.get_optional_child("key").unwrap().children().unwrap().len();
            assert_eq!(asked, devices.len());
            let list = NodeBuilder::new("list").children(devices.iter().map(|d| d.bundle()));
            self.result(&query, list.build());
        }

        fn receive(&mut self, receivers: &mut [&mut Receiver], kind: &str) -> Vec<Vec<u8>> {
            let message = self.read();
            assert_eq!(message.tag, "message");
            let copies = message.get_optional_child("participants").unwrap().children().unwrap();
            assert_eq!(copies.len(), receivers.len());
            let plain = copies
                .iter()
                .map(|copy| {
                    let jid = copy.attrs.get("jid").unwrap().to_jid().unwrap();
                    let receiver =
                        receivers.iter_mut().find(|receiver| receiver.jid.device_eq(&jid)).unwrap();
                    let enc = copy.get_optional_child("enc").unwrap();
                    assert_eq!(attr(enc, "type").as_deref(), Some(kind));
                    receiver.decrypt(&Jid { device: 12, ..person("5") }, enc)
                })
                .collect();
            let ack = NodeBuilder::new("ack").attr("class", "message").attr("from", person("7"));
            self.send(ack.attr("id", attr(&message, "id").unwrap()));
            plain
        }
    }

    #[test]
    fn sends_through_a_fake_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut theirs = Receiver::new("7", 3);
            let mut ours = Receiver::new("5", 8);
            let itself = Receiver::new("5", 12);
            let mut server = FakeServer::accept(&listener);

            let push = NodeBuilder::new("message").attr("id", "p1").attr("type", "text");
            server.send(push.attr("from", theirs.jid.clone()));
            server.list_devices(&[&theirs, &ours, &itself]);
            let ack = server.read();
            assert_eq!((&*ack.tag, attr(&ack, "id").as_deref()), ("ack", Some("p1")));
            assert_eq!(ack.attrs.get("to").unwrap().to_jid().unwrap().device, 3);
            server.give_keys(&[&theirs, &ours]);
            let plain = server.receive(&mut [&mut theirs, &mut ours], "pkmsg");
            for (plain, chat) in plain.iter().zip([None, Some(b"7@msgr".as_slice())]) {
                let application = at(plain, &[1, 1, 1]).unwrap();
                let text = at(application, &[1, 4, 2, 1, 1, 1, 1, 1]).unwrap();
                assert_eq!(text, "Cześć".as_bytes());
                assert_eq!(at(plain, &[2, 1, 2, 1]), chat);
            }

            server.list_devices(&[&theirs, &ours, &itself]);
            server.receive(&mut [&mut theirs, &mut ours], "pkmsg");

            let listed = Receiver::new("7", 3);
            server.list_devices(&[&listed, &ours]);
            server.give_keys(&[&theirs]);
        });

        let mut state = State::new(5).unwrap();
        state.device = 12;
        let path = std::env::temp_dir().join(format!("rustmess-test-{port}.device"));
        let mut device = Device { state, path: path.clone(), key: [3; 32], _lock: None };
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let url = format!("ws://127.0.0.1:{port}/");
        let (socket, _) = tungstenite::client(url, MaybeTlsStream::Plain(tcp)).unwrap();
        let policy = NoiseCertPolicy::DangerSkipCertChainVerify;
        let mut chat =
            Chat::log_in(socket, &device.state, &session(), &login(5), policy).unwrap();
        let agent = Agent::config_builder().build().into();
        let mut send = |otid| {
            let message = Outgoing {
                session: session(),
                login: login(5),
                peer: 7,
                otid,
                payload: Payload::Text("Cześć".into()),
            };
            let people = [person("7"), person("5")];
            let devices = chat.devices(&people)?;
            send_payload(&mut device, &agent, &mut chat, devices, &people[0], &message)
        };
        send(1).unwrap();
        let saved = unseal(&[3; 32], fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.sessions.0.len(), 2);
        send(2).unwrap();
        let refused = send(3).unwrap_err().to_string();
        assert!(refused.contains("did not provide"), "{refused}");
        fs::remove_file(path).ok();
        server.join().unwrap();
    }

    #[test]
    fn encodes_reaction_readable_by_backup_amend() {
        let app = reaction_application(&person("7"), "m1", false, "👍", 1_700_000_000_000, &[4; 32]);
        let backup = [nest(&[1, 1], b"42"), nest(&[2], &app)].concat();
        let mut msg = crate::store::Message::default();
        assert!(!crate::backup::amend(&mut msg, &backup));
        assert_eq!(msg.reactions.get(&42).map(String::as_str), Some("👍"));

        let remove = reaction_application(&person("7"), "m1", false, "", 1_700_000_000_001, &[4; 32]);
        let backup = [nest(&[1, 1], b"42"), nest(&[2], &remove)].concat();
        assert!(!crate::backup::amend(&mut msg, &backup));
        assert!(msg.reactions.is_empty());
    }

    #[test]
    fn encodes_media_readable_by_backup_top_level() {
        let mut links = HashMap::new();
        links.insert("obj1", "/v/t62.1234?_nc_ht=scontent.xx");
        for (kind, expected_kind, mime, fname) in [
            (MediaKind::Image, crate::store::Kind::Image, "image/png", "p.png"),
            (MediaKind::Video, crate::store::Kind::Video, "video/mp4", "v.mp4"),
            (MediaKind::Voice, crate::store::Kind::Audio, "audio/ogg", "voice.ogg"),
            (MediaKind::File, crate::store::Kind::File, "application/pdf", "doc.pdf"),
        ] {
            let m = PendingMedia {
                kind,
                data: b"data".to_vec(),
                filename: fname.into(),
                mime: mime.into(),
                width: 100,
                height: 200,
                duration_ms: 3000,
                waveform: vec![10, 20, 30],
                thumbnail: (kind == MediaKind::Video).then(media::fallback_video_thumbnail),
            };
            let enc = media::encrypt_e2ee_media(&m.data, kind).unwrap();
            let thumb_enc = m
                .thumbnail
                .as_ref()
                .map(|(bytes, tw, th)| {
                    (media::encrypt_e2ee_media(bytes, MediaKind::Image).unwrap(), *tw, *th)
                });
            let thumb_ref = thumb_enc
                .as_ref()
                .map(|(e, tw, th)| (e, "/v/t62.thumb", "thumb1", *tw, *th));
            let app = media_application(
                &m,
                "cap",
                &enc,
                "/v/t62.1234",
                "obj1",
                thumb_ref,
                1_700_000_000,
                &[1; 32],
            );
            let backup = [nest(&[1, 1], b"42"), nest(&[2], &app)].concat();
            let parsed = crate::backup::top_level(&backup, &links).unwrap();
            assert_eq!(parsed.sender_id, 42);
            assert_eq!(parsed.attachments.len(), 1);
            assert_eq!(parsed.attachments[0].kind, expected_kind);
            assert!(parsed.attachments[0].url.is_some());
            if kind == MediaKind::Video {
                assert!(at(&app, &[1, 4, 2, 1, 1, 1, 9, 1, 1, 2, 6]).is_some());
                assert!(at(&app, &[1, 4, 2, 1, 1, 1, 9, 1, 1, 1, 1, 2, 3, 2]).is_some());
            }
            if kind == MediaKind::File {
                assert_eq!(parsed.attachments[0].filename.as_deref(), Some("doc.pdf"));
            }
        }
    }
}
