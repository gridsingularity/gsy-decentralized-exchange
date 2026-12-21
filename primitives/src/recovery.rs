use anyhow::{anyhow, ensure, Context, Result};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[cfg(feature = "ethers")]
pub mod transaction;

/// The journal can contain a signed transaction before it is broadcast.
/// Only storage and the submitting service should be able to read it in transit.
#[derive(Clone, Serialize, Deserialize)]
pub struct EncryptedPacket {
    pub service: String,
    pub nonce: String,
    pub body: String,
}

pub struct ServiceKey {
    service: String,
    key: aead::LessSafeKey,
}

#[derive(Serialize, Deserialize)]
pub struct JournalRequest {
    pub issued_at: i64,
    pub scope: String,
    /// Omit the update to read the current entry.
    pub update: Option<JournalUpdate>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct JournalUpdate {
    /// Only write if the stored revision matches. Zero creates the entry.
    pub expected: i64,
    /// Clearing a completed submission keeps its revision to reject stale writes.
    pub value: Option<String>,
}

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct JournalEntry {
    pub revision: i64,
    pub value: Option<String>,
}

impl ServiceKey {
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

    pub fn encrypt_request(&self, request: &JournalRequest) -> Result<EncryptedPacket> {
        self.encrypt(request, "request")
    }

    pub fn decrypt_request(&self, packet: &EncryptedPacket) -> Result<JournalRequest> {
        self.decrypt(packet, "request")
    }

    // Bind each response to the original request, even on shared EWDS topics.
    pub fn encrypt_response(
        &self,
        request: &EncryptedPacket,
        entry: &JournalEntry,
    ) -> Result<EncryptedPacket> {
        self.encrypt(entry, &request.nonce)
    }

    pub fn decrypt_response(
        &self,
        request: &EncryptedPacket,
        response: &EncryptedPacket,
    ) -> Result<JournalEntry> {
        self.decrypt(response, &request.nonce)
    }

    fn authenticated_context(&self, context: &str) -> aead::Aad<String> {
        aead::Aad::from(format!("gsy/recovery/v1/{}/{context}", self.service))
    }

    fn encrypt<T: Serialize>(&self, data: &T, context: &str) -> Result<EncryptedPacket> {
        let mut nonce = [0; aead::NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("Cannot generate recovery nonce"))?;
        let mut body = serde_json::to_vec(data)?;
        ensure!(body.len() <= 512 * 1024, "Recovery record too large");
        self.key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                self.authenticated_context(context),
                &mut body,
            )
            .map_err(|_| anyhow!("Cannot encrypt recovery record"))?;
        Ok(EncryptedPacket {
            service: self.service.clone(),
            nonce: hex::encode(nonce),
            body: hex::encode(body),
        })
    }

    fn decrypt<T: DeserializeOwned>(&self, packet: &EncryptedPacket, context: &str) -> Result<T> {
        ensure!(
            packet.service == self.service && packet.body.len() <= 2 * (512 * 1024 + 16),
            "Invalid recovery packet"
        );
        let mut nonce = [0; aead::NONCE_LEN];
        hex::decode_to_slice(&packet.nonce, &mut nonce)?;
        let mut body = hex::decode(&packet.body)?;
        let plaintext = self
            .key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                self.authenticated_context(context),
                &mut body,
            )
            .map_err(|_| anyhow!("Invalid recovery packet"))?;
        Ok(serde_json::from_slice(plaintext)?)
    }
}

#[derive(Clone)]
pub struct Journal {
    storage_client: std::sync::Arc<crate::offchain_storage::OffchainStorageClient>,
    service_key: std::sync::Arc<ServiceKey>,
    scope: String,
}

impl Journal {
    pub fn new(
        storage_client: crate::offchain_storage::OffchainStorageClient,
        scope: String,
    ) -> Result<Self> {
        Ok(Self {
            storage_client: storage_client.into(),
            service_key: ServiceKey::from_env()?.into(),
            scope,
        })
    }

    pub fn for_event(&self, event_id: &str) -> Self {
        let hash = ring::digest::digest(&ring::digest::SHA256, event_id.as_bytes());
        Self {
            scope: format!("{}:{}", self.scope, hex::encode(hash)),
            ..self.clone()
        }
    }

    pub async fn read<T: DeserializeOwned>(&self) -> Result<(i64, Option<T>)> {
        let entry = self
            .storage_client
            .recovery_sync(&self.service_key, &self.scope, None)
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
            .storage_client
            .recovery_sync(
                &self.service_key,
                &self.scope,
                Some(JournalUpdate { expected, value }),
            )
            .await?
            .revision)
    }
}
