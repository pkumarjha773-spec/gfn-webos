use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use xcloud_api::auth::StreamTokens;
use xcloud_api::token_store::TokenStore;
use xcloud_api::{Error, Result};

#[derive(Default)]
struct State {
    msa_token: String,
    refresh_token: String,
    lpt_token: String,
    lpt_expires_at: Option<i64>,
    stream_tokens: Value,
    catalog: Value,
}

impl State {
    fn from_json(value: &Value) -> Self {
        Self {
            msa_token: value["msaToken"].as_str().unwrap_or_default().to_owned(),
            refresh_token: value["refreshToken"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            lpt_token: value["lptToken"].as_str().unwrap_or_default().to_owned(),
            lpt_expires_at: value["lptExpiresAt"].as_i64(),
            stream_tokens: value.get("streamTokens").cloned().unwrap_or(Value::Null),
            catalog: value.get("catalog").cloned().unwrap_or(Value::Null),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "msaToken": self.msa_token,
            "refreshToken": self.refresh_token,
            "lptToken": self.lpt_token,
            "lptExpiresAt": self.lpt_expires_at,
            "streamTokens": self.stream_tokens,
            "catalog": self.catalog,
        })
    }
}

/// Persists the OAuth refresh token and derived Xbox session cache in the app's writable data dir.
pub struct PersistentTokenStore {
    path: PathBuf,
    state: Mutex<State>,
}

impl PersistentTokenStore {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let state = match fs::read(&path) {
            Ok(bytes) => {
                let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                    Error::TokenStore(format!("{}: invalid session JSON: {error}", path.display()))
                })?;
                State::from_json(&value)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(error) => {
                return Err(Error::TokenStore(format!("{}: {error}", path.display())));
            }
        };
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn persist(&self, state: &State) -> Result<()> {
        let parent = self.path.parent().ok_or_else(|| {
            Error::TokenStore(format!("{} has no parent directory", self.path.display()))
        })?;
        fs::create_dir_all(parent)
            .map_err(|error| Error::TokenStore(format!("{}: {error}", parent.display())))?;

        let temporary = self.path.with_extension("tmp");
        let bytes = serde_json::to_vec(&state.to_json())?;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| Error::TokenStore(format!("{}: {error}", temporary.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|error| Error::TokenStore(format!("{}: {error}", temporary.display())))?;
        }
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| Error::TokenStore(format!("{}: {error}", temporary.display())))?;
        fs::rename(&temporary, &self.path)
            .map_err(|error| Error::TokenStore(format!("{}: {error}", self.path.display())))
    }

    fn update(&self, change: impl FnOnce(&mut State)) -> Result<()> {
        let mut state = self.lock();
        change(&mut state);
        self.persist(&state)
    }

    pub fn load_catalog(&self) -> Value {
        self.lock().catalog.clone()
    }

    pub fn save_catalog(&self, catalog: Value) -> Result<()> {
        self.update(|state| state.catalog = catalog)
    }
}

impl TokenStore for PersistentTokenStore {
    fn save_msa_token(&self, token: &str) -> Result<()> {
        self.update(|state| state.msa_token = token.to_owned())
    }

    fn load_msa_token(&self) -> Result<String> {
        Ok(self.lock().msa_token.clone())
    }

    fn save_refresh_token(&self, token: &str) -> Result<()> {
        self.update(|state| state.refresh_token = token.to_owned())
    }

    fn load_refresh_token(&self) -> Result<String> {
        Ok(self.lock().refresh_token.clone())
    }

    fn save_lpt_token(&self, token: &str, expires_at: Option<DateTime<Utc>>) -> Result<()> {
        self.update(|state| {
            state.lpt_token = token.to_owned();
            state.lpt_expires_at = expires_at.map(|expiry| expiry.timestamp());
        })
    }

    fn load_lpt_token(&self) -> Result<String> {
        Ok(self.lock().lpt_token.clone())
    }

    fn lpt_token_is_fresh(&self) -> Result<bool> {
        let state = self.lock();
        Ok(!state.lpt_token.is_empty()
            && state
                .lpt_expires_at
                .is_some_and(|expiry| expiry > Utc::now().timestamp()))
    }

    fn save_stream_tokens(&self, tokens: &StreamTokens) -> Result<()> {
        self.update(|state| state.stream_tokens = tokens.to_json())
    }

    fn load_stream_tokens(&self) -> Result<StreamTokens> {
        Ok(StreamTokens::from_json(&self.lock().stream_tokens))
    }

    fn clear_all(&self) -> Result<()> {
        self.update(|state| *state = State::default())
    }
}

pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xbox-session.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcloud_api::token_store::TokenStore;

    #[test]
    fn refresh_and_stream_tokens_survive_reopening_the_json_store() {
        let dir = std::env::temp_dir().join(format!("gfn-xbox-session-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = session_path(&dir);
        let store = PersistentTokenStore::open(&path).unwrap();
        store.save_msa_token("msa").unwrap();
        store.save_refresh_token("refresh").unwrap();
        store.save_catalog(serde_json::json!([{"id":"cloud-title","claimed":true}])).unwrap();
        store
            .save_stream_tokens(&StreamTokens {
                xcloud_token: "cloud-token".into(),
                xcloud_host: "cloud.example".into(),
                ..Default::default()
            })
            .unwrap();

        let reopened = PersistentTokenStore::open(&path).unwrap();
        assert_eq!(reopened.load_msa_token().unwrap(), "msa");
        assert_eq!(reopened.load_refresh_token().unwrap(), "refresh");
        assert_eq!(reopened.load_catalog()[0]["claimed"], true);
        assert_eq!(
            reopened.load_stream_tokens().unwrap().xcloud_token,
            "cloud-token"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        fs::remove_dir_all(dir).unwrap();
    }
}
