//! The desktop supplies a private, per-user key via stdin. Keep the most
//! recently paired Gemini registration and, only on opt-in, its approval.
use super::{
    BTreeSet, Duration, GRANT_TTL, Grant, Instant, Store, Uuid, digest, equal, random,
    registration::Client,
};
use crate::config::{Config, google_callback};
use anyhow::{Result, ensure};
use axum::http::{HeaderMap, HeaderValue, header};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const LIFETIME: u64 = 30 * 24 * 3600;
const COOKIE: &str = "__Host-ForgeMCP-Gemini";
const FORMAT: &[u8] = b"ForgeMCP/Gemini/link/v1";
const MAX_FILE: u64 = 256 * 1024;
pub(super) const MAX_ROTATIONS: usize = 4096;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Browser {
    proof: String,
    redirect: String,
    until: u64,
}

impl Browser {
    pub(super) fn new(redirect: &str) -> (Self, HeaderValue) {
        let value = random();
        let cookie =
            format!("{COOKIE}={value}; Path=/; Max-Age={LIFETIME}; Secure; HttpOnly; SameSite=Lax");
        (
            Self {
                proof: digest(&value),
                redirect: redirect.to_owned(),
                until: now() + LIFETIME,
            },
            HeaderValue::from_str(&cookie).expect("fixed cookie syntax"),
        )
    }

    pub(super) fn live(&self) -> bool {
        (1..=LIFETIME).contains(&self.until.saturating_sub(now()))
    }

    pub(super) fn expires(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.until.saturating_sub(now()).min(LIFETIME))
    }

    fn matches(&self, headers: &HeaderMap, redirect: &str) -> bool {
        let mut found = false;
        for header in headers.get_all(header::COOKIE) {
            let Ok(cookies) = header.to_str() else {
                return false;
            };
            for pair in cookies.split(';') {
                if let Some((COOKIE, value)) = pair.trim().split_once('=') {
                    if found || value.len() != 64 || !equal(&digest(value), &self.proof) {
                        return false;
                    }
                    found = true;
                }
            }
        }
        found && self.redirect == redirect && self.live()
    }
}

pub(super) struct Vault {
    path: PathBuf,
    key: aead::LessSafeKey,
    pub(super) client: Option<String>,
}

// Keep registration and consent independent: revoked or expired consent must
// still allow the original Gemini entry to ask the operator to pair again.
#[derive(Serialize, Deserialize)]
struct Record {
    origin: String,
    data_root: PathBuf,
    client: String,
    registration: Client,
    approval: Option<Approval>,
}

#[derive(Serialize, Deserialize)]
struct Approval {
    limit: String,
    browser: Browser,
    access: String,
    access_until: u64,
    // Keep the latest token in the original fields for v1 readers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous_access: Vec<(String, u64)>,
    refresh: Option<String>,
    spent: BTreeSet<String>,
}

impl Vault {
    fn read(&self) -> Result<Option<Record>> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_FILE,
            "Invalid link file"
        );
        let mut bytes = Vec::new();
        File::open(&self.path)?
            .take(MAX_FILE + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            (aead::NONCE_LEN..=MAX_FILE as usize).contains(&bytes.len()),
            "Invalid link size"
        );
        let (nonce, ciphertext) = bytes.split_at_mut(aead::NONCE_LEN);
        let nonce = aead::Nonce::try_assume_unique_for_key(nonce)
            .map_err(|_| anyhow::anyhow!("Invalid nonce"))?;
        let plain = self
            .key
            .open_in_place(nonce, aead::Aad::from(FORMAT), ciphertext)
            .map_err(|_| anyhow::anyhow!("Invalid link authentication"))?;
        Ok(Some(serde_json::from_slice(plain)?))
    }

    fn write(&mut self, record: Record) -> Result<()> {
        let mut nonce = [0; aead::NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("Randomness unavailable"))?;
        let mut bytes = serde_json::to_vec(&record)?;
        self.key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(FORMAT),
                &mut bytes,
            )
            .map_err(|_| anyhow::anyhow!("Link protection failed"))?;
        ensure!(
            nonce.len() + bytes.len() <= MAX_FILE as usize,
            "Link too large"
        );
        let mut temp = tempfile::NamedTempFile::new_in(self.path.parent().expect("absolute file"))?;
        temp.write_all(&nonce)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        self.client = Some(record.client);
        Ok(())
    }
}

impl Store {
    pub(super) fn has_remembered_grant(&self) -> bool {
        self.grants.values().any(|grant| grant.browser.is_some())
    }

    pub(crate) fn link_status(&self) -> &'static str {
        if self.has_remembered_grant() {
            "remembered"
        } else if self.vault.as_ref().is_some_and(|v| v.client.is_some()) {
            "registered"
        } else {
            "none"
        }
    }

    pub(crate) fn load_link(&mut self, config: &Config, key: &[u8; 32]) -> Result<()> {
        let vault = Vault {
            path: config.gemini_state.clone().expect("local storage enabled"),
            key: aead::LessSafeKey::new(
                aead::UnboundKey::new(&aead::AES_256_GCM, key)
                    .map_err(|_| anyhow::anyhow!("Invalid link key"))?,
            ),
            client: None,
        };
        let record = vault.read()?;
        self.vault = Some(vault);
        let Some(mut record) = record else {
            return Ok(());
        };
        if record.origin != config.origin || Some(&record.data_root) != config.data_root.as_ref() {
            return Ok(());
        }
        ensure!(
            config.dynamic()
                && record
                    .registration
                    .redirects
                    .iter()
                    .all(|r| google_callback(r)),
            "Invalid profile"
        );
        let client = record.client.clone();
        record.registration.expires = Instant::now() + GRANT_TTL;
        self.clients.insert(client.clone(), record.registration);
        self.vault.as_mut().unwrap().client = Some(client.clone());
        if let Some(approval) = record.approval {
            if approval.limit != config.max_access || !approval.browser.live() {
                self.save_link(config, &client, None)?;
                return Ok(());
            }
            let clock = Instant::now();
            let wall = now();
            let deadline = |until: u64| {
                clock + Duration::from_secs(until.saturating_sub(wall).min(super::ACCESS_TTL))
            };
            self.grants.insert(
                Uuid::new_v4(),
                Grant {
                    client,
                    access: approval.access,
                    refresh: approval.refresh,
                    expires: approval.browser.expires(),
                    access_expires: deadline(approval.access_until),
                    previous_access: approval
                        .previous_access
                        .into_iter()
                        .filter(|(_, until)| *until > wall)
                        .take(super::MAX_ACCESS_TOKENS - 1)
                        .map(|(token, until)| (token, deadline(until)))
                        .collect(),
                    browser: Some(approval.browser),
                    spent: approval.spent,
                },
            );
        }
        Ok(())
    }

    pub(super) fn is_saved(&self, client: &str) -> bool {
        self.vault.as_ref().and_then(|v| v.client.as_deref()) == Some(client)
    }

    pub(super) fn trusted_browser(
        &self,
        client: &str,
        redirect: &str,
        headers: &HeaderMap,
    ) -> Option<&Browser> {
        self.grants
            .values()
            .filter(|g| g.client == client)
            .filter_map(|g| g.browser.as_ref())
            .find(|b| b.matches(headers, redirect))
    }

    pub(super) fn save_link(
        &mut self,
        config: &Config,
        client: &str,
        grant: Option<&Grant>,
    ) -> Result<()> {
        // A temporary pairing persists the registration alone. Reopening it
        // creates no grant, browser trust or session until the user pairs again.
        let approval = grant.and_then(|g| {
            let clock = Instant::now();
            let wall = now();
            let until = |t: Instant| wall + t.saturating_duration_since(clock).as_secs();
            Some(Approval {
                limit: config.max_access.clone(),
                browser: g.browser.clone()?,
                access: g.access.clone(),
                access_until: until(g.access_expires),
                previous_access: g
                    .previous_access
                    .iter()
                    .map(|(token, deadline)| (token.clone(), until(*deadline)))
                    .collect(),
                refresh: g.refresh.clone(),
                spent: g.spent.clone(),
            })
        });
        let vault = self.vault.as_mut().expect("local storage enabled");
        vault.write(Record {
            origin: config.origin.clone(),
            data_root: config
                .data_root
                .clone()
                .expect("explicit project data root"),
            client: client.to_owned(),
            registration: self.clients[client].clone(),
            approval,
        })
    }

    #[cfg(test)]
    pub(crate) fn expire_saved(&mut self, whole_link: bool) {
        let vault = self.vault.as_mut().unwrap();
        let mut record = vault.read().unwrap().unwrap();
        let approval = record.approval.as_mut().unwrap();
        if whole_link {
            approval.browser.until = now().saturating_sub(1);
        } else {
            approval.access_until = now().saturating_sub(1);
        }
        vault.write(record).unwrap();
    }

    pub(super) fn revoke_link(&mut self, config: &Config, client: &str) -> Result<()> {
        let result = self.save_link(config, client, None);
        self.drop_link();
        if result.is_err() {
            // If replacement failed, discard the old sealed record rather
            // than resurrecting a revoked grant on the next launch.
            let vault = self.vault.as_mut().expect("saved link");
            fs::remove_file(&vault.path)?;
            vault.client = None;
        }
        Ok(())
    }

    // Invalidate pending confirmations and codes as well as active sessions.
    pub(super) fn drop_link(&mut self) {
        self.forms.retain(|_, p| p.browser.is_none());
        self.codes.retain(|_, p| p.browser.is_none());
        self.grants.retain(|_, g| g.browser.is_none());
        self.sweep();
    }
}
