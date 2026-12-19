//! Compact JWS envelopes and the version-one JSON payloads.

use std::{
    net::{IpAddr, SocketAddr},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::signature::{
    KeyPair, ML_DSA_44, ML_DSA_44_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const VERSION: u8 = 1;
pub const OFFER_TTL: i64 = 3600;
pub const CALLBACK_TTL: i64 = 60;
pub const PAGE_SIZE: usize = 50;
pub const MAX_RECORD: usize = 20 * 1024;
pub const DEFAULT_FORMATS: &[&str] = &["pdf", "djvu", "epub", "mobi"];

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("system RNG: {error}"))?;
    Ok(bytes)
}

pub fn nonce() -> Result<String> {
    Ok(BASE64.encode(random::<24>()?))
}

pub fn valid_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn valid_format(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 16
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

pub fn valid_window(issued: i64, expires: i64, ttl: i64, clock: i64) -> bool {
    issued >= 0
        && issued <= clock + 30
        && expires > clock
        && expires > issued
        && expires <= issued.saturating_add(ttl)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Metadata {
    pub title: String,
    pub authors: Vec<String>,
    pub year: Option<u16>,
    pub doi: Option<String>,
    pub isbn: Option<String>,
    pub arxiv: Option<String>,
    pub edition: Option<String>,
    pub language: Option<String>,
    pub rights: Option<String>,
}
impl Metadata {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.title.trim().is_empty() && self.title.len() <= 512,
            "invalid title"
        );
        ensure!(
            self.authors.len() <= 32 && self.authors.iter().all(|s| s.len() <= 256),
            "invalid authors"
        );
        for value in [
            &self.doi,
            &self.isbn,
            &self.arxiv,
            &self.edition,
            &self.language,
            &self.rights,
        ]
        .into_iter()
        .flatten()
        {
            ensure!(value.len() <= 512, "metadata field is too long");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    pub address: SocketAddr,
    pub pin: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Offer,
    Withdraw,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub version: u8,
    pub action: Action,
    pub file_id: String,
    pub revision: i64,
    pub issued_at: i64,
    pub expires_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<Document>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub size: u64,
    pub format: String,
    pub metadata: Metadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listener: Option<Listener>,
}

impl Offer {
    pub fn validate(&self, clock: i64) -> Result<()> {
        ensure!(
            self.version == VERSION && valid_id(&self.file_id) && self.revision > 0,
            "invalid offer identity"
        );
        ensure!(
            valid_window(self.issued_at, self.expires_at, OFFER_TTL, clock),
            "offer expired or has an invalid time window"
        );
        match (self.action, &self.file) {
            (Action::Offer, Some(file)) => {
                ensure!(
                    file.size > 0 && file.size <= i64::MAX as u64 && valid_format(&file.format),
                    "invalid file size or format"
                );
                if let Some(listener) = &file.listener {
                    ensure!(
                        listener.address.port() > 0 && valid_id(&listener.pin),
                        "invalid transfer listener"
                    );
                }
                file.metadata.validate()
            }
            (Action::Withdraw, None) => Ok(()),
            _ => anyhow::bail!("incorrect file fields for action"),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Query {
    pub q: String,
    pub year: Option<u16>,
    pub format: Option<String>,
    pub doi: Option<String>,
    pub isbn: Option<String>,
    pub arxiv: Option<String>,
    pub file_id: Option<String>,
    pub cursor: Option<String>,
}

impl Query {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.q.len() <= 512 && words(&self.q).len() <= 24,
            "query too long"
        );
        for value in [&self.doi, &self.isbn, &self.arxiv].into_iter().flatten() {
            ensure!(value.len() <= 512, "identifier too long");
        }
        ensure!(
            self.file_id.as_deref().is_none_or(valid_id)
                && self.format.as_deref().is_none_or(valid_format),
            "invalid file ID or format"
        );
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub offers: Vec<String>,
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Callback {
    pub version: u8,
    pub audience: String,
    pub publisher: String,
    pub file_id: String,
    pub offset: u64,
    pub port: u16,
    pub pin: String,
    pub ticket: String,
    pub issued_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Poll {
    pub version: u8,
    pub audience: String,
    pub nonce: String,
    pub issued_at: i64,
    pub expires_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub address: IpAddr,
    pub request: String,
}

pub fn valid_nonce(value: &str) -> bool {
    value.len() == 32 && BASE64.decode(value).is_ok_and(|bytes| bytes.len() == 24)
}

pub fn valid_public_key(value: &str) -> bool {
    value.len() == 1750 && BASE64.decode(value).is_ok_and(|bytes| bytes.len() == 1312)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    alg: String,
    jwk: Jwk,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Jwk {
    kty: String,
    alg: String,
    r#pub: String,
}

pub struct Identity(PqdsaKeyPair);

impl Identity {
    pub fn from_seed(seed: [u8; 32]) -> Result<Self> {
        Ok(Self(
            PqdsaKeyPair::from_seed(&ML_DSA_44_SIGNING, &seed)
                .map_err(|_| anyhow::anyhow!("initializing ML-DSA key failed"))?,
        ))
    }

    pub fn public_key(&self) -> String {
        BASE64.encode(self.0.public_key().as_ref())
    }

    /// Sign the standard compact JWS signing input using the RFC 9964 key type.
    pub fn sign(&self, payload: &impl Serialize) -> Result<String> {
        let header = Header {
            alg: "ML-DSA-44".into(),
            jwk: Jwk {
                kty: "AKP".into(),
                alg: "ML-DSA-44".into(),
                r#pub: self.public_key(),
            },
        };
        let input = format!(
            "{}.{}",
            BASE64.encode(serde_json::to_vec(&header)?),
            BASE64.encode(serde_json::to_vec(payload)?)
        );
        let mut signature = [0; 2420];
        self.0
            .sign(input.as_bytes(), &mut signature)
            .map_err(|_| anyhow::anyhow!("signing failed"))?;
        let record = format!("{input}.{}", BASE64.encode(signature));
        ensure!(record.len() <= MAX_RECORD, "record is too large");
        Ok(record)
    }
}

/// Verify before decoding the application payload. The identity is the canonical public key.
pub fn verify<T: DeserializeOwned>(record: &str) -> Result<(String, T)> {
    ensure!(record.len() <= MAX_RECORD, "record is too large");
    let (input, sig) = record.rsplit_once('.').context("missing signature")?;
    let (header, payload) = input.split_once('.').context("missing payload")?;
    let header: Header = serde_json::from_slice(&BASE64.decode(header)?)?;
    ensure!(
        header.alg == "ML-DSA-44" && header.jwk.alg == header.alg && header.jwk.kty == "AKP",
        "invalid JWS algorithm or key type"
    );
    let key = BASE64.decode(&header.jwk.r#pub)?;
    let signature = BASE64.decode(sig)?;
    ensure!(
        key.len() == 1312 && signature.len() == 2420,
        "invalid signing key or signature size"
    );
    UnparsedPublicKey::new(&ML_DSA_44, &key)
        .verify(input.as_bytes(), &signature)
        .map_err(|_| anyhow::anyhow!("signature verification failed"))?;
    Ok((
        BASE64.encode(key),
        serde_json::from_slice(&BASE64.decode(payload)?)?,
    ))
}

/// Restrict public callbacks and offers to Internet destinations. A private instance can opt in to LAN addresses.
pub fn permitted_address(ip: IpAddr, allow_private: bool) -> bool {
    match ip {
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some() => {
            permitted_address(v6.to_ipv4_mapped().unwrap().into(), allow_private)
        }
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            if v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local() {
                return false;
            }
            allow_private
                || (!v4.is_private()
                    && !v4.is_loopback()
                    && !v4.is_documentation()
                    && a != 0
                    && a < 224
                    && !(a == 100 && (64..=127).contains(&b)))
        }
        IpAddr::V6(v6) => {
            !v6.is_unspecified()
                && !v6.is_multicast()
                && !v6.is_unicast_link_local()
                && (allow_private
                    || (!v6.is_loopback()
                        && !v6.is_unique_local()
                        && (v6.segments()[0] & 0xe000) == 0x2000))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jws_verifies_and_detects_a_changed_payload() {
        let signer = Identity::from_seed([42; 32]).unwrap();
        let record = signer.sign(&"example").unwrap();
        assert_eq!(
            verify::<String>(&record).unwrap(),
            (signer.public_key(), "example".into())
        );
        let mut parts = record.split('.').map(str::to_owned).collect::<Vec<_>>();
        parts[1] = BASE64.encode(b"\"different\"");
        assert!(verify::<String>(&parts.join(".")).is_err());
    }
}
