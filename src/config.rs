//! Where the settings of this user are, and how a door opens the store with them.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sqlx::postgres::PgConnectOptions;
use tokio::sync::OnceCell;

use crate::access::{Caller, is_token};
use crate::model::{self, Model};
use crate::store::Store;
use crate::{Error, Result, gate};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub database_url: Option<String>,
}

/// The settings of a first start until it is through. The password must not get lost once the volume is made with it, and
/// what is not finished must not look like a database that was lost.
const STARTING: &str = "first-start.json";

/// `LAMS_CONFIG_DIR`, or the user's configuration directory.
pub fn directory() -> Result<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let config = || set("XDG_CONFIG_HOME").or_else(|| Some(set("HOME")?.join(".config")));
    set("LAMS_CONFIG_DIR")
        .or_else(|| Some(config()?.join("lams")))
        .ok_or_else(|| Error::invalid("config", "set LAMS_CONFIG_DIR, there is no HOME"))
}

impl Config {
    /// An absent file is an empty one.
    pub fn read(directory: &Path) -> Result<Self> {
        Self::read_from(&directory.join("config.json"))
    }

    /// Of a first start that did not get through.
    pub fn starting(directory: &Path) -> Result<Self> {
        Self::read_from(&Self::starting_path(directory))
    }

    pub fn starting_path(directory: &Path) -> PathBuf {
        directory.join(STARTING)
    }

    fn read_from(path: &Path) -> Result<Self> {
        let Some(text) = private_file(path)? else { return Ok(Self::default()) };
        // The reason stays out: it may quote the password.
        serde_json::from_str(&text).map_err(|_| invalid(path, "it is not {\"database_url\": \"postgres://…\"}"))
    }

    /// Kept until [`Config::started`]. Never in place of another one.
    pub fn start(&self, directory: &Path) -> Result<()> {
        let settled = directory.join("config.json");
        if settled.exists() {
            return Err(invalid(&settled, "it is here already, without a database_url; add it"));
        }
        let path = Self::starting_path(directory);
        let text = serde_json::to_string_pretty(self).expect("plain fields");
        let written =
            write_new(directory, &path, &format!("{text}\n")).map_err(|error| invalid(&path, &error.to_string()))?;
        if written { Ok(()) } else { Err(invalid(&path, "another `lams up` is at work")) }
    }

    /// The first start is through: from now on these are the settings.
    pub fn started(directory: &Path) -> Result<()> {
        let (from, to) = (Self::starting_path(directory), directory.join("config.json"));
        std::fs::rename(from, &to).map_err(|error| invalid(&to, &error.to_string()))
    }
}

/// Appears whole or not at all, and only its owner can read it. Whether it was written: another file stays.
pub(crate) fn write_new(directory: &Path, path: &Path, text: &str) -> std::io::Result<bool> {
    std::fs::create_dir_all(directory)?;
    let mut file = tempfile::Builder::new()
        .make_in(directory, |path| OpenOptions::new().write(true).create_new(true).mode(0o600).open(path))?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error),
    }
}

/// The token of a principal, kept apart from the settings of the agent: those are shared and committed.
pub fn token(directory: &Path, principal: &str) -> Result<String> {
    let path = token_path(directory, principal)?;
    let token = private_file(&path)?;
    if token.as_deref().is_some_and(|token| !is_token(token)) {
        return Err(invalid(&path, "it holds no token"));
    }
    token.ok_or_else(|| invalid(&path, "there is no such file; `lams connect` or `lams principal add` makes a token"))
}

pub fn token_path(directory: &Path, principal: &str) -> Result<PathBuf> {
    let plain = principal.chars().all(|letter| letter.is_ascii_alphanumeric() || "-_".contains(letter));
    if principal.is_empty() || !plain {
        return Err(Error::invalid("as", "the name of a token file has letters, digits, `-` and `_`"));
    }
    Ok(directory.join("tokens").join(principal))
}

/// Passwords and tokens are for one user. A file that others can read is refused, as SSH does with its keys.
pub(crate) fn private_file(path: &Path) -> Result<Option<String>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(invalid(path, &error.to_string())),
    };
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(invalid(path, "others can read it; run `chmod 600` on it"));
    }
    std::fs::read_to_string(path).map(Some).map_err(|error| invalid(path, &error.to_string()))
}

fn invalid(path: &Path, reason: &str) -> Error {
    Error::invalid("config", format!("{}: {reason}", path.display()))
}

/// How a door reaches the store: the address, and who asks.
#[derive(Debug, Clone)]
pub struct Access {
    pub options: PgConnectOptions,
    /// Without one it is the owner, under the name of `author`.
    pub token: Option<String>,
    pub author: String,
}

impl Access {
    pub async fn open(&self) -> Result<Store> {
        let store = Store::open(self.options.clone()).await?;
        match &self.token {
            Some(token) => store.sign_in(token).await,
            None => {
                gate::check_name(&self.author)?;
                Ok(store.acting_as(Caller::Owner { name: self.author.clone() }))
            }
        }
    }

    /// With the model, for what reads or writes meanings: loading it takes a moment.
    pub async fn open_with_model(&self) -> Result<Store> {
        Ok(with_model(self.open().await?))
    }
}

fn with_model(store: Store) -> Store {
    let directory = model::directory().map_err(|error| error.to_string());
    store.with_model(directory.and_then(|directory| Model::load(&directory)))
}

/// Opened with the first call that needs it, and tried again until it succeeds: agents start without their memory too.
#[derive(Debug)]
pub struct LazyStore {
    access: Access,
    opened: OnceCell<Store>,
}

impl LazyStore {
    pub fn new(access: Access) -> Self {
        Self { access, opened: OnceCell::new() }
    }

    pub fn opened(store: Store, access: Access) -> Self {
        Self { access, opened: OnceCell::new_with(Some(store)) }
    }

    pub fn access(&self) -> &Access {
        &self.access
    }

    pub async fn get(&self) -> Result<&Store> {
        if let Some(store) = self.opened.get() {
            return Ok(store);
        }
        // Everybody tries at once, or many callers would wait for one silent database in turn. Only the model, which is
        // large, is loaded once.
        let store = self.access.open().await?;
        Ok(self.opened.get_or_init(async || with_model(store)).await)
    }
}

pub fn connect_options(url: Option<&str>) -> Result<PgConnectOptions> {
    let missing = "run `lams up` first, or set LAMS_DATABASE_URL for a database of your own";
    let url = url.ok_or_else(|| Error::invalid("database_url", missing))?;
    // The reason stays out: it may quote the password.
    PgConnectOptions::from_str(url).map_err(|_| Error::invalid("database_url", "it is not a postgres:// URL"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_others_can_read_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(Config::read(directory.path()).unwrap(), Config::default());
        let path = directory.path().join("config.json");
        std::fs::write(&path, "{\"database_url\": \"postgres://u:hunter2@h/d\"}").unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o640)).unwrap();
        assert!(Config::read(directory.path()).unwrap_err().to_string().contains("chmod 600"));
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
        assert!(Config::read(directory.path()).unwrap().database_url.is_some());
        std::fs::write(&path, "{\"database_url\": \"postgres://u:hunter2@h/d\", \"x\": \"hunter2\"}").unwrap();
        assert!(!Config::read(directory.path()).unwrap_err().to_string().contains("hunter2"));
        for name in ["../config", "", "a b"] {
            assert_eq!(token(directory.path(), name).unwrap_err().code(), "invalid");
        }
    }
}
