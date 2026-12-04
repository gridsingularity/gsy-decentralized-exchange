use anyhow::{anyhow, ensure, Context, Result};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[cfg(feature = "ethers")]
pub mod transaction;

/// EWDS topics can have other readers. Authenticate and encrypt both directions;
/// a reply is bound to the nonce of the request that elicited it.
#[derive(Clone, Serialize, Deserialize)]
pub struct Packet {
    pub service: String,
    pub nonce: String,
    pub body: String,
}

pub struct Credential {
    service: String,
    key: aead::LessSafeKey,
}

#[derive(Serialize, Deserialize)]
pub struct Command {
    pub issued_at: i64,
    pub scope: String,
    pub update: Option<Update>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Update {
    pub expected: i64,
    pub value: Option<String>,
}

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub revision: i64,
    pub value: Option<String>,
}

impl Credential {
    pub fn new(service: &str, secret: &str) -> Result<Self> {
        ensure!(
            !service.is_empty()
                && service.len() <= 64
                && service
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "Invalid recovery service ID"
        );
        let mut bytes = [0; 32];
        hex::decode_to_slice(secret, &mut bytes)
            .context("Recovery key must be 32 hex-encoded bytes")?;
        let key = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &bytes)
            .map_err(|_| anyhow!("Invalid recovery key"))?;
        Ok(Self {
            service: service.to_owned(),
            key: aead::LessSafeKey::new(key),
        })
    }

    pub fn from_env() -> Result<Self> {
        Self::new(
            &std::env::var("RECOVERY_SERVICE_ID")?,
            &std::env::var("RECOVERY_SERVICE_KEY")?,
        )
    }

    fn aad(&self, request: Option<&str>) -> aead::Aad<String> {
        aead::Aad::from(format!(
            "gsy/recovery/v1/{}/{}",
            self.service,
            request.unwrap_or("request")
        ))
    }

    pub fn seal<T: Serialize>(&self, data: &T, request: Option<&str>) -> Result<Packet> {
        let mut nonce = [0; aead::NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("Cannot generate recovery nonce"))?;
        let mut body = serde_json::to_vec(data)?;
        ensure!(body.len() <= 512 * 1024, "Recovery record too large");
        self.key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                self.aad(request),
                &mut body,
            )
            .map_err(|_| anyhow!("Cannot seal recovery record"))?;
        Ok(Packet {
            service: self.service.clone(),
            nonce: hex::encode(nonce),
            body: hex::encode(body),
        })
    }

    pub fn open<T: DeserializeOwned>(&self, packet: &Packet, request: Option<&str>) -> Result<T> {
        ensure!(
            packet.service == self.service && packet.body.len() <= 2 * (512 * 1024 + 16),
            "Invalid recovery packet"
        );
        let mut nonce = [0; aead::NONCE_LEN];
        hex::decode_to_slice(&packet.nonce, &mut nonce)?;
        let mut body = hex::decode(&packet.body)?;
        let plain = self
            .key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                self.aad(request),
                &mut body,
            )
            .map_err(|_| anyhow!("Invalid recovery packet"))?;
        Ok(serde_json::from_slice(plain)?)
    }
}

#[derive(Clone)]
pub struct Journal {
    storage: std::sync::Arc<crate::offchain_storage::OffchainStorageClient>,
    credential: std::sync::Arc<Credential>,
    scope: String,
}

impl Journal {
    pub fn new(
        storage: crate::offchain_storage::OffchainStorageClient,
        scope: String,
    ) -> Result<Self> {
        Ok(Self {
            storage: storage.into(),
            credential: Credential::from_env()?.into(),
            scope,
        })
    }

    pub fn child(&self, id: &str) -> Self {
        let hash = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
        Self {
            scope: format!("{}:{}", self.scope, hex::encode(hash)),
            ..self.clone()
        }
    }

    pub async fn read<T: DeserializeOwned>(&self) -> Result<(i64, Option<T>)> {
        let entry = self
            .storage
            .recovery_sync(&self.credential, &self.scope, None)
            .await?;
        Ok((
            entry.revision,
            entry
                .value
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
        ))
    }

    pub async fn write<T: Serialize>(&self, expected: i64, data: Option<&T>) -> Result<i64> {
        let value = data.map(serde_json::to_string).transpose()?;
        Ok(self
            .storage
            .recovery_sync(
                &self.credential,
                &self.scope,
                Some(Update { expected, value }),
            )
            .await?
            .revision)
    }
}
