//! App lock and the data key that encrypts the SQLite database.
//!
//! The database is always SQLCipher-encrypted with a random 256-bit *data key*.
//! Only that key is ever wrapped, so enabling, changing or removing the app
//! password never has to re-encrypt the database:
//!
//! * lock disabled — the data key is sealed with Windows DPAPI (current user),
//!   which lets the app open itself without prompting;
//! * lock enabled — the data key is wrapped with a key derived from the master
//!   password (Argon2id + AES-256-GCM), so the database cannot be opened
//!   without typing it.

use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::secret;

pub const KEY_FILE: &str = "terminion.key";
pub const DATA_KEY_LEN: usize = 32;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;

/// Argon2id cost. 64 MiB / 3 passes is roughly 150 ms on a modern desktop.
const M_COST: u32 = 64 * 1024;
const T_COST: u32 = 3;
const P_COST: u32 = 1;

pub const MIN_PASSWORD_LEN: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KdfParams {
    pub salt: String,
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

/// On-disk description of how the data key is protected.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyFile {
    pub version: u32,
    /// `dpapi` (no app password) or `password` (app lock enabled).
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kdf: Option<KdfParams>,
    /// base64 of nonce||ciphertext for the wrapped data key.
    pub wrapped: String,
}

impl KeyFile {
    pub fn is_password_mode(&self) -> bool {
        self.mode == "password"
    }
}

pub fn key_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(KEY_FILE)
}

fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "Could not read from the system random generator".to_string())?;
    Ok(buf)
}

pub fn new_data_key() -> Result<[u8; DATA_KEY_LEN], String> {
    let bytes = random_bytes(DATA_KEY_LEN)?;
    let mut key = [0u8; DATA_KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// SQLCipher accepts a raw key as `x'<hex>'`, which skips its own KDF because we
/// already derived a full-entropy key.
pub fn sqlcipher_key(key: &[u8]) -> String {
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    format!("x'{hex}'")
}

fn derive_kek(password: &str, params: &KdfParams) -> Result<[u8; 32], String> {
    let salt = B64
        .decode(&params.salt)
        .map_err(|_| "The key file has an invalid salt".to_string())?;
    let argon = Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(params.m_cost, params.t_cost, params.p_cost, Some(32))
            .map_err(|e| format!("Invalid key derivation parameters: {e}"))?,
    );
    let mut out = [0u8; 32];
    argon
        .hash_password_into(password.as_bytes(), &salt, &mut out)
        .map_err(|e| format!("Could not derive the key: {e}"))?;
    Ok(out)
}

fn aead_seal(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let unbound = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| "Invalid encryption key".to_string())?;
    let sealing = LessSafeKey::new(unbound);
    let nonce_bytes = random_bytes(NONCE_LEN)?;
    let nonce = Nonce::try_assume_unique_for_key(&nonce_bytes)
        .map_err(|_| "Could not build a nonce".to_string())?;
    let mut in_out = plaintext.to_vec();
    sealing
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
        .map_err(|_| "Could not encrypt".to_string())?;
    let mut blob = nonce_bytes;
    blob.extend_from_slice(&in_out);
    Ok(blob)
}

fn aead_open(key: &[u8], blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() <= NONCE_LEN {
        return Err("The key file is truncated".into());
    }
    let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
    let unbound = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| "Invalid encryption key".to_string())?;
    let opening = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(nonce_bytes)
        .map_err(|_| "Could not read the nonce".to_string())?;
    let mut in_out = ciphertext.to_vec();
    let plain = opening
        .open_in_place(nonce, Aad::empty(), &mut in_out)
        .map_err(|_| "Wrong password".to_string())?;
    Ok(plain.to_vec())
}

fn wrap_with_password(data_key: &[u8], password: &str) -> Result<KeyFile, String> {
    let salt = random_bytes(SALT_LEN)?;
    let params = KdfParams {
        salt: B64.encode(&salt),
        m_cost: M_COST,
        t_cost: T_COST,
        p_cost: P_COST,
    };
    let kek = derive_kek(password, &params)?;
    let wrapped = aead_seal(&kek, data_key)?;
    Ok(KeyFile {
        version: 1,
        mode: "password".into(),
        kdf: Some(params),
        wrapped: B64.encode(wrapped),
    })
}

fn wrap_with_dpapi(data_key: &[u8]) -> Result<KeyFile, String> {
    Ok(KeyFile {
        version: 1,
        mode: "dpapi".into(),
        kdf: None,
        wrapped: secret::seal(data_key)?,
    })
}

/// Recover the data key. `password` is required for password mode.
pub fn unwrap_data_key(file: &KeyFile, password: Option<&str>) -> Result<Vec<u8>, String> {
    if file.is_password_mode() {
        let password = password.ok_or_else(|| "This workspace is locked".to_string())?;
        let params = file
            .kdf
            .as_ref()
            .ok_or_else(|| "The key file is missing its KDF parameters".to_string())?;
        let kek = derive_kek(password, params)?;
        let raw = B64
            .decode(&file.wrapped)
            .map_err(|_| "The key file is corrupt".to_string())?;
        let key = aead_open(&kek, &raw)?;
        if key.len() != DATA_KEY_LEN {
            return Err("The key file is corrupt".into());
        }
        Ok(key)
    } else {
        let key = secret::unseal(&file.wrapped).map_err(|e| {
            format!(
                "Could not unlock the workspace key. It is sealed to this Windows user \
                 account, so a copied data folder cannot be opened elsewhere. ({e})"
            )
        })?;
        if key.len() != DATA_KEY_LEN {
            return Err("The key file is corrupt".into());
        }
        Ok(key)
    }
}

pub fn wrap_data_key(
    data_key: &[u8],
    password: Option<&str>,
) -> Result<KeyFile, String> {
    match password {
        Some(password) => wrap_with_password(data_key, password),
        None => wrap_with_dpapi(data_key),
    }
}

pub fn read_key_file(data_dir: &Path) -> Result<Option<KeyFile>, String> {
    let path = key_file_path(data_dir);
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let file: KeyFile = serde_json::from_str(&raw)
        .map_err(|e| format!("{} is not a valid key file: {e}", path.display()))?;
    Ok(Some(file))
}

pub fn write_key_file(data_dir: &Path, file: &KeyFile) -> Result<(), String> {
    let path = key_file_path(data_dir);
    let json = serde_json::to_string_pretty(file).map_err(|e| e.to_string())?;
    // Write beside the target and rename, so an interrupted write cannot leave
    // a half-written key file behind (which would make the database unreadable).
    let temp = path.with_extension("key.tmp");
    std::fs::write(&temp, json).map_err(|e| format!("Could not write {}: {e}", temp.display()))?;
    std::fs::rename(&temp, &path)
        .map_err(|e| format!("Could not replace {}: {e}", path.display()))?;
    Ok(())
}

pub fn validate_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "Use at least {MIN_PASSWORD_LEN} characters for the app password"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_wrap_round_trips_and_rejects_wrong_password() {
        let data_key = new_data_key().unwrap();
        let file = wrap_with_password(&data_key, "correct horse battery").unwrap();
        assert!(file.is_password_mode());
        let recovered = unwrap_data_key(&file, Some("correct horse battery")).unwrap();
        assert_eq!(recovered, data_key);
        assert_eq!(
            unwrap_data_key(&file, Some("wrong password")).unwrap_err(),
            "Wrong password"
        );
        assert!(unwrap_data_key(&file, None).is_err());
    }

    #[test]
    fn sqlcipher_key_is_a_raw_hex_literal() {
        let key = [0x01u8; 32];
        let literal = sqlcipher_key(&key);
        assert!(literal.starts_with("x'"));
        assert!(literal.ends_with('\''));
        assert_eq!(literal.len(), 32 * 2 + 3);
    }

    #[test]
    fn short_passwords_are_rejected() {
        assert!(validate_password("short").is_err());
        assert!(validate_password("long enough").is_ok());
    }
}
