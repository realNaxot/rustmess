use anyhow::{Context, Result, bail};
use aws_lc_rs::{
    cipher::{AES_256, DecryptionContext, PaddedBlockDecryptingKey, UnboundCipherKey},
    hmac,
};
use gpui_kit::http_client::{
    AsyncBody, HttpClient, Request, Response, Uri, Url, http::HeaderValue,
};
use ureq::Agent;

use crate::backup::derive;

const MAX_IMAGE_BYTES: u64 = 30 * 1024 * 1024;
#[cfg(test)]
const ENCRYPTED: &str = "e2ee";
const HOST: &str = ".fbcdn.net";
const MAC_LEN: usize = 10;

pub fn is_encrypted_url(url: &str) -> bool {
    matches!(
        url.split_once("://").map(|(s, _)| s),
        Some("e2ee" | "e2ee-video" | "e2ee-audio" | "e2ee-file")
    )
}

fn info_for_scheme(scheme: &str) -> Option<&'static [u8]> {
    match scheme {
        "e2ee" => Some(b"WhatsApp Image Keys"),
        "e2ee-video" => Some(b"WhatsApp Video Keys"),
        "e2ee-audio" => Some(b"WhatsApp Audio Keys"),
        "e2ee-file" => Some(b"WhatsApp Document Keys"),
        _ => None,
    }
}

pub fn fetch_and_decrypt(agent: &Agent, uri: &Uri) -> Result<Vec<u8>> {
    let (url, key, info) = split_key(uri)?;
    let (parts, body) = agent.get(url).call()?.into_parts();
    let mut bytes = body.into_with_config().limit(MAX_IMAGE_BYTES).read_to_vec()?;
    if let (Some(key), Some(info)) = (key, info)
        && parts.status.is_success()
    {
        bytes = decrypt_with_info(bytes, &key, info).context("Damaged attachment")?;
    }
    Ok(bytes)
}

pub struct ImageClient(pub Agent);

impl HttpClient for ImageClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        request: Request<AsyncBody>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Response<AsyncBody>>> + Send>> {
        let agent = self.0.clone();
        Box::pin(async move {
            let (url, key, info) = split_key(request.uri())?;
            let (parts, body) = agent.get(url).call()?.into_parts();
            let mut bytes = body.into_with_config().limit(MAX_IMAGE_BYTES).read_to_vec()?;
            if let (Some(key), Some(info)) = (key, info)
                && parts.status.is_success()
            {
                bytes = decrypt_with_info(bytes, &key, info).context("Damaged picture")?;
            }
            Ok(Response::from_parts(parts, bytes.into()))
        })
    }
}

#[cfg(test)]
pub fn encrypted_url(path: &str, key: &[u8]) -> Option<String> {
    encrypted_url_with_scheme(ENCRYPTED, path, key)
}

pub fn encrypted_url_with_scheme(scheme: &str, path: &str, key: &[u8]) -> Option<String> {
    let host = path.split(['?', '&']).find_map(|part| part.strip_prefix("_nc_ht="))?;
    let host = host.strip_suffix(HOST).unwrap_or(host);
    let plain = host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    let key: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    (plain && path.starts_with('/')).then(|| format!("{scheme}://{key}@{host}{HOST}{path}"))
}

fn split_key(uri: &Uri) -> Result<(String, Option<Vec<u8>>, Option<&'static [u8]>)> {
    let Some(info) = uri.scheme_str().and_then(info_for_scheme) else {
        return Ok((uri.to_string(), None, None));
    };
    let authority = uri.authority().context("Picture without an address")?.as_str();
    let (key, host) = authority.split_once('@').context("Picture without a key")?;
    if !host.ends_with(HOST) {
        bail!("Unknown picture server");
    }
    let key = key.as_bytes().chunks(2).map(|pair| {
        Ok(u8::from_str_radix(str::from_utf8(pair)?, 16)?)
    });
    let path = uri.path_and_query().context("Picture without a path")?;
    Ok((format!("https://{host}{path}"), Some(key.collect::<Result<_>>()?), Some(info)))
}

pub fn decrypt_with_info(mut file: Vec<u8>, key: &[u8], info: &[u8]) -> Option<Vec<u8>> {
    let mut keys = [0; 80];
    derive(key, &[], info, &mut keys)?;
    let (iv, rest) = keys.split_first_chunk::<16>()?;
    let (cipher_key, mac_key) = rest.split_at(32);

    let mac = file.split_off(file.len().checked_sub(MAC_LEN)?);
    let mut signed = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, mac_key));
    signed.update(iv);
    signed.update(&file);
    if signed.sign().as_ref()[..MAC_LEN] != mac {
        return None;
    }
    let key = UnboundCipherKey::new(&AES_256, cipher_key).ok()?;
    let key = PaddedBlockDecryptingKey::cbc_pkcs7(key).ok()?;
    Some(key.decrypt(&mut file, DecryptionContext::Iv128(iv.into())).ok()?.to_vec())
}

#[cfg(test)]
fn decrypt(file: Vec<u8>, key: &[u8]) -> Option<Vec<u8>> {
    decrypt_with_info(file, key, b"WhatsApp Image Keys")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_stays_out_of_the_request() {
        let url = encrypted_url("/v/a.enc?x=1&_nc_ht=scontent.xx&oh=2", &[0xab, 1]).unwrap();
        let (url, key, info) = split_key(&url.parse().unwrap()).unwrap();
        assert_eq!(url, "https://scontent.xx.fbcdn.net/v/a.enc?x=1&_nc_ht=scontent.xx&oh=2");
        assert_eq!(key.unwrap(), [0xab, 1]);
        assert_eq!(info, Some(b"WhatsApp Image Keys".as_slice()));
        assert_eq!(encrypted_url("/v/a.enc?_nc_ht=evil.com/x", &[1]), None);
        assert!(split_key(&"e2ee://ab@evil.com/x".parse().unwrap()).is_err());
    }

    #[test]
    fn rejects_a_damaged_picture() {
        assert_eq!(decrypt(vec![0; 42], &[1; 32]), None);
        assert_eq!(decrypt(vec![0; 3], &[1; 32]), None);
    }
}
