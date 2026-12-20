use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

const ITERATIONS: u32 = 100_000;
const SALT_LEN: usize = 16;
const HASH_LEN: usize = 32;
const DEFAULT_PASSCODE: &str = "1234";

pub struct Store {
    path: PathBuf,
    salt: [u8; SALT_LEN],
    hash: [u8; HASH_LEN],
}

impl Store {
    pub fn load_or_create(path: &Path) -> Result<Self, String> {
        match fs::read(path) {
            Ok(bytes) => {
                let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                    format!("{}: invalid passcode file: {error}", path.display())
                })?;
                if value["version"] != 1 {
                    return Err(format!(
                        "{}: unsupported passcode file version",
                        path.display()
                    ));
                }
                let salt = decode_hex::<SALT_LEN>(value["salt"].as_str())
                    .ok_or_else(|| format!("{}: invalid passcode salt", path.display()))?;
                let hash = decode_hex::<HASH_LEN>(value["hash"].as_str())
                    .ok_or_else(|| format!("{}: invalid passcode hash", path.display()))?;
                Ok(Self {
                    path: path.to_owned(),
                    salt,
                    hash,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let store = Self::new(path.to_owned(), DEFAULT_PASSCODE)?;
                store.save()?;
                Ok(store)
            }
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    pub fn verify(&self, passcode: &str) -> bool {
        if !valid_passcode(passcode) {
            return false;
        }
        pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            iterations(),
            &self.salt,
            passcode.as_bytes(),
            &self.hash,
        )
        .is_ok()
    }

    pub fn change(&mut self, passcode: &str) -> Result<(), String> {
        if !valid_passcode(passcode) {
            return Err("Passcode must contain 4 to 12 digits.".into());
        }
        let replacement = Self::new(self.path.clone(), passcode)?;
        replacement.save()?;
        *self = replacement;
        Ok(())
    }

    fn new(path: PathBuf, passcode: &str) -> Result<Self, String> {
        let mut salt = [0; SALT_LEN];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| "Could not generate a secure passcode salt")?;
        let mut hash = [0; HASH_LEN];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            iterations(),
            &salt,
            passcode.as_bytes(),
            &mut hash,
        );
        Ok(Self { path, salt, hash })
    }

    fn save(&self) -> Result<(), String> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        let temporary = self.path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(&json!({
            "version": 1,
            "salt": encode_hex(&self.salt),
            "hash": encode_hex(&self.hash),
        }))
        .map_err(|error| error.to_string())?;
        let result = (|| {
            let mut file = private_file(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(|error| format!("{}: {error}", self.path.display()))
    }
}

fn iterations() -> NonZeroU32 {
    NonZeroU32::new(ITERATIONS).expect("PBKDF2 iteration count is nonzero")
}

pub fn valid_passcode(passcode: &str) -> bool {
    (4..=12).contains(&passcode.len()) && passcode.bytes().all(|byte| byte.is_ascii_digit())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn decode_hex<const N: usize>(value: Option<&str>) -> Option<[u8; N]> {
    let bytes = value?.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut decoded = [0; N];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        decoded[index] = (hex_digit(pair[0])? << 4) | hex_digit(pair[1])?;
    }
    Some(decoded)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(unix)]
fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_uses_default_and_changed_passcode_survives_reload() {
        let path = std::env::temp_dir().join(format!("gfn-passcode-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut store = Store::load_or_create(&path).unwrap();
        assert!(store.verify("1234"));
        assert!(!store.verify("4321"));

        store.change("908172").unwrap();
        let reloaded = Store::load_or_create(&path).unwrap();
        assert!(reloaded.verify("908172"));
        assert!(!reloaded.verify("1234"));
        assert!(!fs::read_to_string(&path).unwrap().contains("908172"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn passcodes_must_be_four_to_twelve_digits() {
        assert!(!valid_passcode("123"));
        assert!(!valid_passcode("1234567890123"));
        assert!(!valid_passcode("12a4"));
        assert!(valid_passcode("1234"));
        assert!(valid_passcode("123456789012"));
    }

    #[test]
    fn corrupt_saved_passcode_fails_closed() {
        let path =
            std::env::temp_dir().join(format!("gfn-passcode-corrupt-{}", std::process::id()));
        fs::write(&path, b"{}").unwrap();
        assert!(Store::load_or_create(&path).is_err());
        fs::remove_file(path).unwrap();
    }
}
