use std::{fs, path::Path};

use anyhow::{Context, Result, bail};
use aws_lc_rs::{
    cipher::{AES_256, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey},
    digest, hmac,
};
use serde_json::{Value, json};
use ureq::Agent;

use crate::{
    backup::derive,
    messenger::{self, Tokens},
    session::Session,
};

const MAX_UPLOAD_BYTES: u64 = 25 * 1024 * 1024;
const MAC_LEN: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Voice,
    File,
}

impl MediaKind {
    pub fn hkdf_info(self) -> &'static [u8] {
        match self {
            Self::Image => b"WhatsApp Image Keys",
            Self::Video => b"WhatsApp Video Keys",
            Self::Voice => b"WhatsApp Audio Keys",
            Self::File => b"WhatsApp Document Keys",
        }
    }

    pub fn mms_type(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Voice => "ptt",
            Self::File => "document",
        }
    }

    pub fn media_type_attr(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Voice => "ptt",
            Self::File => "document",
        }
    }

    pub fn scheme(self) -> &'static str {
        match self {
            Self::Image => "e2ee",
            Self::Video => "e2ee-video",
            Self::Voice => "e2ee-audio",
            Self::File => "e2ee-file",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "Photo",
            Self::Video => "Video",
            Self::Voice => "Voice message",
            Self::File => "File",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PendingMedia {
    pub kind: MediaKind,
    pub data: Vec<u8>,
    pub filename: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u32,
    pub waveform: Vec<u8>,
}

impl PendingMedia {
    pub fn label_or_name(&self) -> String {
        if self.kind == MediaKind::Voice {
            "Voice message".to_owned()
        } else if !self.filename.is_empty() {
            self.filename.clone()
        } else {
            self.kind.label().to_owned()
        }
    }

    pub fn from_path(path: &Path) -> Result<Self> {
        let meta = fs::metadata(path).context("Could not inspect the selected file")?;
        if meta.len() > MAX_UPLOAD_BYTES {
            bail!("File is larger than 25 MB");
        }
        let data = fs::read(path).context("Could not read the selected file")?;
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned());
        let (kind, mime) = detect_type(&filename);
        let (width, height) = if kind == MediaKind::Image {
            image::ImageReader::new(std::io::Cursor::new(&data))
                .with_guessed_format()
                .ok()
                .and_then(|r| r.into_dimensions().ok())
                .unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        Ok(Self {
            kind,
            data,
            filename,
            mime: mime.to_owned(),
            width,
            height,
            duration_ms: 0,
            waveform: Vec::new(),
        })
    }
}

pub fn detect_type(filename: &str) -> (MediaKind, &'static str) {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "png" => (MediaKind::Image, "image/png"),
        "jpg" | "jpeg" => (MediaKind::Image, "image/jpeg"),
        "gif" => (MediaKind::Image, "image/gif"),
        "webp" => (MediaKind::Image, "image/webp"),
        "mp4" | "m4v" => (MediaKind::Video, "video/mp4"),
        "mov" => (MediaKind::Video, "video/quicktime"),
        "webm" => (MediaKind::Video, "video/webm"),
        "mkv" => (MediaKind::Video, "video/x-matroska"),
        "ogg" | "opus" => (MediaKind::Voice, "audio/ogg"),
        "mp3" => (MediaKind::Voice, "audio/mpeg"),
        "wav" => (MediaKind::Voice, "audio/wav"),
        "m4a" | "aac" => (MediaKind::Voice, "audio/mp4"),
        "pdf" => (MediaKind::File, "application/pdf"),
        "txt" => (MediaKind::File, "text/plain"),
        "zip" => (MediaKind::File, "application/zip"),
        _ => (MediaKind::File, "application/octet-stream"),
    }
}

pub struct EncryptedMedia {
    pub media_key: [u8; 32],
    pub file_sha256: [u8; 32],
    pub file_enc_sha256: [u8; 32],
    pub ciphertext: Vec<u8>,
}

pub fn encrypt_e2ee_media(plaintext: &[u8], kind: MediaKind) -> Result<EncryptedMedia> {
    let media_key: [u8; 32] = rand::random();
    let mut keys = [0u8; 80];
    derive(&media_key, &[], kind.hkdf_info(), &mut keys).context("Key derivation failed")?;
    let (iv, rest) = keys.split_first_chunk::<16>().unwrap();
    let (cipher_key, mac_key) = rest.split_at(32);

    let file_sha256: [u8; 32] = digest::digest(&digest::SHA256, plaintext)
        .as_ref()
        .try_into()
        .unwrap();

    let mut buffer = plaintext.to_vec();
    let unbound = UnboundCipherKey::new(&AES_256, cipher_key)?;
    let enc_key = PaddedBlockEncryptingKey::cbc_pkcs7(unbound)?;
    enc_key.less_safe_encrypt(&mut buffer, EncryptionContext::Iv128((*iv).into()))?;
    let mut signed = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, mac_key));
    signed.update(iv);
    signed.update(&buffer);
    let mac_sig = signed.sign();
    let mac = &mac_sig.as_ref()[..MAC_LEN];
    let mut ciphertext = Vec::with_capacity(buffer.len() + MAC_LEN);
    ciphertext.extend_from_slice(&buffer);
    ciphertext.extend_from_slice(mac);

    let file_enc_sha256: [u8; 32] = digest::digest(&digest::SHA256, &ciphertext)
        .as_ref()
        .try_into()
        .unwrap();

    Ok(EncryptedMedia { media_key, file_sha256, file_enc_sha256, ciphertext })
}

pub fn upload_mercury(
    agent: &Agent,
    session: &Session,
    tokens: &Tokens,
    user: i64,
    thread: i64,
    media: &PendingMedia,
) -> Result<i64> {
    let boundary = format!("----RustMessBoundary{:016x}", rand::random::<u64>());
    let body = build_mercury_multipart(&boundary, media);
    let url = format!(
        "https://www.facebook.com/ajax/mercury/upload.php?__user={user}&__a=1&fb_dtsg={}&lsd={}",
        percent(&tokens.dtsg),
        percent(&tokens.lsd)
    );
    let text = agent
        .post(&url)
        .header("Cookie", &session.cookies)
        .header("User-Agent", &session.user_agent)
        .header("Accept-Language", messenger::LANGUAGE)
        .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .header("Origin", "https://www.facebook.com")
        .header("Referer", &format!("https://www.facebook.com/messages/t/{thread}/"))
        .header("Sec-Fetch-Dest", "empty")
        .header("Sec-Fetch-Mode", "cors")
        .header("Sec-Fetch-Site", "same-origin")
        .send(&body)
        .context("Could not upload file to Facebook")?
        .body_mut()
        .with_config()
        .limit(10 * 1024 * 1024)
        .read_to_string()?;
    parse_mercury_response(&text)
}

fn build_mercury_multipart(boundary: &str, media: &PendingMedia) -> Vec<u8> {
    let mut out = Vec::new();
    if media.kind == MediaKind::Voice {
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"voice_clip\"\r\n\r\ntrue\r\n"
            )
            .as_bytes(),
        );
        if !media.waveform.is_empty() {
            let amps: Vec<f64> = media.waveform.iter().map(|&b| b as f64 / 255.0).collect();
            let freq = if media.duration_ms > 0 {
                ((media.waveform.len() as f64 * 1000.0) / media.duration_ms as f64)
                    .round()
                    .max(1.0) as u32
            } else {
                9
            };
            let wf = json!({ "amplitudes": amps, "sampling_freq": freq });
            out.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"voice_clip_waveform_data\"\r\n\r\n{wf}\r\n"
                )
                .as_bytes(),
            );
        }
    }
    let safe_name = media.filename.replace(['"', '\r', '\n'], "_");
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"farr\"; filename=\"{safe_name}\"\r\nContent-Type: {}\r\n\r\n",
            media.mime
        )
        .as_bytes(),
    );
    out.extend_from_slice(&media.data);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

fn parse_mercury_response(raw: &str) -> Result<i64> {
    let line = raw.trim_start_matches("for (;;);").lines().next().unwrap_or_default();
    let json: Value = serde_json::from_str(line).context("Facebook sent an unknown upload answer")?;
    if let Some(code) = json["error"].as_i64()
        && code != 0
    {
        let summary = json["errorDescription"].as_str().unwrap_or("upload refused");
        bail!("Facebook refused the upload ({code}): {summary}");
    }
    let meta = &json["payload"]["metadata"];
    let entry = if let Some(arr) = meta.as_array() {
        arr.first().context("Upload returned no metadata")?
    } else if let Some(obj) = meta.as_object() {
        obj.get("0").or_else(|| obj.values().next()).context("Upload returned no metadata")?
    } else {
        bail!("Upload returned no metadata");
    };
    for key in ["video_id", "audio_id", "image_id", "gif_id", "file_id", "fbid"] {
        let val = &entry[key];
        if let Some(id) = val.as_i64().or_else(|| val.as_str()?.parse().ok())
            && id != 0
        {
            return Ok(id);
        }
    }
    bail!("Upload response did not include an attachment ID")
}

fn percent(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_round_trips_through_images_decrypt() {
        let original = b"hello encrypted photo bytes!";
        for kind in [MediaKind::Image, MediaKind::Video, MediaKind::Voice, MediaKind::File] {
            let enc = encrypt_e2ee_media(original, kind).unwrap();
            let dec = crate::images::decrypt_with_info(
                enc.ciphertext,
                &enc.media_key,
                kind.hkdf_info(),
            )
            .unwrap();
            assert_eq!(dec, original);
        }
    }

    #[test]
    fn parses_mercury_array_and_object_responses() {
        let img = r#"for (;;);{"payload":{"metadata":[{"image_id":123456,"filename":"a.png"}]}}"#;
        assert_eq!(parse_mercury_response(img).unwrap(), 123456);

        let vid = r#"for (;;);{"payload":{"metadata":{"0":{"video_id":"987654321"}}}}"#;
        assert_eq!(parse_mercury_response(vid).unwrap(), 987654321);

        let err = r#"for (;;);{"error":1357001,"errorDescription":"login required"}"#;
        assert!(parse_mercury_response(err).is_err());
    }

    #[test]
    fn builds_voice_multipart_payload() {
        let media = PendingMedia {
            kind: MediaKind::Voice,
            data: b"OGG!".to_vec(),
            filename: "voice.ogg".into(),
            mime: "audio/ogg".into(),
            width: 0,
            height: 0,
            duration_ms: 2000,
            waveform: vec![0, 128, 255],
        };
        let body = String::from_utf8_lossy(&build_mercury_multipart("BOUND", &media)).into_owned();
        assert!(body.contains("name=\"voice_clip\"\r\n\r\ntrue"));
        assert!(body.contains("name=\"voice_clip_waveform_data\""));
        assert!(body.contains("filename=\"voice.ogg\""));
        assert!(body.contains("OGG!"));
    }
}
