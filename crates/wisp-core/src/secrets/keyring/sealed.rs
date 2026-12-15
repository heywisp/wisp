use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use serde_json::{Value, json};

use super::{BackendError, KeyringBackend};
use crate::endpoints::PathShown;
use crate::oauth::{MAX_RESPONSE, read_private, secure_folder};
use crate::secrets::{self, LockKind, Locks, StoreError};
use crate::session;

pub const MASTER: &str = "master-key";
pub const FOLDER: &str = "keychain";
const KEY_VERSION: u64 = 1;
const NONCE: usize = 24;

#[derive(Clone)]
pub struct MasterKey([u8; 32]);

pub type KeyCell = Arc<Mutex<Option<MasterKey>>>;

impl MasterKey {
    fn generate() -> Self {
        Self(XChaCha20Poly1305::generate_key(&mut OsRng).into())
    }

    fn text(&self) -> String {
        STANDARD.encode(self.0)
    }

    fn item(&self) -> String {
        json!({"v": KEY_VERSION, "key": self.text()}).to_string()
    }

    fn parse(item: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(item).ok()?;
        if value.get("v")?.as_u64()? != KEY_VERSION {
            return None;
        }
        let bytes = STANDARD.decode(value.get("key")?.as_str()?).ok()?;
        Some(Self(bytes.try_into().ok()?))
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&Key::from(self.0))
    }
}

fn seal(key: &MasterKey, account: &str, text: &str) -> Result<Vec<u8>, BackendError> {
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let body = key
        .cipher()
        .encrypt(
            &nonce,
            Payload {
                msg: text.as_bytes(),
                aad: account.as_bytes(),
            },
        )
        .map_err(|_| BackendError::PlatformFailure)?;
    Ok([nonce.as_slice(), &body].concat())
}

fn open(key: &MasterKey, account: &str, bytes: &[u8]) -> Result<String, BackendError> {
    let (nonce, body) = bytes
        .split_first_chunk::<NONCE>()
        .ok_or(BackendError::NoEntry)?;
    key.cipher()
        .decrypt(
            &XNonce::from(*nonce),
            Payload {
                msg: body,
                aad: account.as_bytes(),
            },
        )
        .ok()
        .and_then(|plain| String::from_utf8(plain).ok())
        .ok_or(BackendError::NoEntry)
}

pub struct Sealed {
    inner: Box<dyn KeyringBackend>,
    root: PathBuf,
    key: KeyCell,
    wait: Duration,
}

impl Sealed {
    pub fn new(
        inner: Box<dyn KeyringBackend>,
        root: PathBuf,
        key: KeyCell,
        wait: Duration,
    ) -> Self {
        Self {
            inner,
            root,
            key,
            wait,
        }
    }

    fn file(&self, account: &str) -> PathBuf {
        self.root.join(session::sha256_hex(account))
    }

    fn cached(&self) -> Option<MasterKey> {
        self.key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn folder(&self) -> Result<(), BackendError> {
        secure_folder(&self.root).map_err(|_| BackendError::PlatformFailure)
    }

    fn lock(&self) -> Result<Locks, BackendError> {
        secrets::lock(
            &[(&self.root, LockKind::Credentials)],
            PathShown::Default,
            self.wait,
        )
        .map_err(|error| match error {
            StoreError::Busy => BackendError::NoStorageAccess,
            _ => BackendError::PlatformFailure,
        })
    }

    fn read(&self, account: &str) -> Result<Option<Vec<u8>>, BackendError> {
        read_private(&self.file(account), MAX_RESPONSE).map_err(|_| BackendError::PlatformFailure)
    }

    fn holds_sealed(&self) -> Result<bool, BackendError> {
        let fail = |_| BackendError::PlatformFailure;
        for entry in std::fs::read_dir(&self.root).map_err(fail)? {
            if session::valid_sha256(&entry.map_err(fail)?.file_name().to_string_lossy()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn key(&mut self) -> Result<MasterKey, BackendError> {
        match self.cached() {
            Some(key) => Ok(key),
            None => {
                let locks = self.lock()?;
                self.master(&locks)
            }
        }
    }

    fn master(&mut self, _held: &Locks) -> Result<MasterKey, BackendError> {
        if let Some(key) = self.cached() {
            return Ok(key);
        }
        let key = match self.inner.get(MASTER) {
            Ok(item) => MasterKey::parse(&item).ok_or(BackendError::PlatformFailure)?,
            Err(BackendError::NoEntry) => self.created()?,
            Err(error) => return Err(error),
        };
        session::register_secrets([key.text()]);
        *self.key.lock().unwrap_or_else(PoisonError::into_inner) = Some(key.clone());
        Ok(key)
    }

    fn created(&mut self) -> Result<MasterKey, BackendError> {
        if self.holds_sealed()? {
            return Err(BackendError::PlatformFailure);
        }
        let key = MasterKey::generate();
        let item = key.item();
        self.inner.set(MASTER, &item)?;
        match self.inner.get(MASTER) {
            Ok(back) if back == item => Ok(key),
            _ => Err(BackendError::PlatformFailure),
        }
    }

    fn write(&self, key: &MasterKey, account: &str, text: &str) -> Result<(), BackendError> {
        let sealed = seal(key, account, text)?;
        if sealed.len() > MAX_RESPONSE {
            return Err(BackendError::TooLong);
        }
        secrets::replace_atomic(&self.file(account), &sealed, 0o600, || Ok(()))
            .map_err(|_| BackendError::PlatformFailure)
    }

    fn moved(&mut self, held: &Locks, account: &str) -> Result<String, BackendError> {
        let old = self.inner.get(account)?;
        let key = self.master(held)?;
        self.write(&key, account, &old)?;
        let sealed = self
            .read(account)
            .ok()
            .flatten()
            .and_then(|bytes| open(&key, account, &bytes).ok());
        if sealed.as_deref() != Some(old.as_str()) {
            let _ = std::fs::remove_file(self.file(account));
            return Err(BackendError::PlatformFailure);
        }
        let _ = self.inner.delete(account);
        Ok(old)
    }
}

impl KeyringBackend for Sealed {
    fn get(&mut self, account: &str) -> Result<String, BackendError> {
        self.folder()?;
        if let Some(bytes) = self.read(account)? {
            let key = self.key()?;
            return open(&key, account, &bytes);
        }
        let locks = self.lock()?;
        match self.read(account)? {
            Some(bytes) => {
                let key = self.master(&locks)?;
                open(&key, account, &bytes)
            }
            None => self.moved(&locks, account),
        }
    }

    fn set(&mut self, account: &str, secret: &str) -> Result<(), BackendError> {
        self.folder()?;
        if self.read(account)?.is_some() {
            let key = self.key()?;
            return self.write(&key, account, secret);
        }
        let locks = self.lock()?;
        let key = self.master(&locks)?;
        self.write(&key, account, secret)
    }

    fn delete(&mut self, account: &str) -> Result<(), BackendError> {
        self.folder()?;
        if self.read(account)?.is_none() {
            let _locks = self.lock()?;
            if self.read(account)?.is_none() {
                return self.inner.delete(account);
            }
        }
        std::fs::remove_file(self.file(account)).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => BackendError::NoEntry,
            _ => BackendError::PlatformFailure,
        })
    }
}

#[cfg(test)]
mod tests;
