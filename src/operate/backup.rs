//! A backup is made by restoring it once: a file that nobody has read back is only a hope.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde::Serialize;
use sqlx::postgres::PgConnectOptions;
use uuid::Uuid;

use super::container::{Container, login};
use crate::store::Store;
use crate::store::audit::Verified;
use crate::{Error, Result};

#[derive(Debug, Clone, Serialize)]
pub struct Backup {
    pub file: PathBuf,
    pub bytes: u64,
    /// The end of the log in the backup. Kept elsewhere, it proves later that the file was not changed.
    #[serde(flatten)]
    pub verified: Verified,
}

#[derive(Debug, Clone, Serialize)]
pub struct Restored {
    #[serde(flatten)]
    pub verified: Verified,
    /// What was forgotten and revoked after the backup, and is so again. None when the replaced database could not be read.
    pub again: Option<Again>,
    /// The database that was here before. Nothing deletes it.
    pub replaced: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Again {
    pub forgotten: usize,
    pub revoked: Vec<String>,
}

/// `LAMS_BACKUP_DIR`, or a directory beside the other data of the user.
pub fn directory() -> Result<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let data = || set("XDG_DATA_HOME").or_else(|| Some(set("HOME")?.join(".local/share")));
    set("LAMS_BACKUP_DIR")
        .or_else(|| Some(data()?.join("lams/backups")))
        .ok_or_else(|| Error::invalid("file", "set LAMS_BACKUP_DIR, there is no HOME"))
}

/// Writes the whole database to a new file, and reads it back into a database of its own to see that it is good.
pub async fn backup(container: &Container, options: &PgConnectOptions, file: Option<PathBuf>) -> Result<Backup> {
    let file = match file {
        Some(file) => file,
        None => directory()?.join(format!("lams-{}.dump", Utc::now().format("%Y%m%dT%H%M%SZ"))),
    };
    let failed = |error: std::io::Error| Error::invalid("file", format!("{}: {error}", file.display()));
    // What is in the log by now must be in the file too. It also tells whether this container has this database.
    let before = Store::log_head(options).await?;
    let parent = file.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(failed)?;
    if file.exists() {
        return Err(failed(std::io::ErrorKind::AlreadyExists.into()));
    }
    let part = tempfile::Builder::new()
        .prefix(".lams-backup-")
        .make_in(parent, |path| OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path))
        .map_err(failed)?;
    let login = login(options);
    let program: Vec<&str> = ["pg_dump", "-Fc"].into_iter().chain(login.iter().map(String::as_str)).collect();
    container.exec(&program, None, Some(part.as_file().try_clone().map_err(failed)?)).await?;
    part.as_file().sync_all().map_err(failed)?;

    let copy = options.clone().database(&format!("lams_check_{}", Uuid::new_v4().simple()));
    let verified = async {
        load(container, &copy, part.path()).await?;
        // Before an upgrade this also tries the migration, on the copy.
        Store::migrate(&copy).await?;
        Store::verify_at(&copy, Some(&before)).await
    };
    let verified = verified.await;
    Store::drop_database(&copy).await?;
    let verified = verified.map_err(|error| Error::BackupUnusable(error.to_string()))?;
    let bytes = part.as_file().metadata().map_err(failed)?.len();
    part.persist_noclobber(&file).map_err(|error| failed(error.error))?;
    File::open(parent).and_then(|parent| parent.sync_all()).map_err(failed)?;
    Ok(Backup { file, bytes, verified })
}

/// Reads the file into a new database, which takes the place of the present one only when it is found good.
pub async fn restore(container: &Container, options: &PgConnectOptions, file: &Path) -> Result<Restored> {
    // Unique, because after an error the new one is dropped.
    let stamp = format!("{}_{}", Utc::now().format("%Y%m%d_%H%M%S"), &Uuid::new_v4().simple().to_string()[..8]);
    let new = options.clone().database(&format!("lams_restored_{stamp}"));
    let old = options.clone().database(&format!("lams_replaced_{stamp}"));
    let loaded = async {
        load(container, &new, file).await?;
        // A backup of an older version.
        Store::migrate(&new).await?;
        Store::verify_at(&new, None).await
    };
    let loaded = loaded.await;
    if let Err(error) = loaded {
        Store::drop_database(&new).await?;
        return Err(Error::BackupUnusable(error.to_string()));
    }
    // From here on nobody writes into the old one, so nothing forgotten in the last moment is missed.
    let had_one = Store::rename_database(options, &old).await?;
    let finished = async {
        let again = if had_one { Store::repeat_removals(&old, &new).await } else { Ok(Again::default()) };
        let verified = Store::verify_at(&new, None).await?;
        Store::rename_database(&new, options).await?;
        // A database that cannot be read is a reason to restore, and none to stop.
        Ok::<_, Error>((again.ok(), verified))
    };
    let finished = finished.await;
    let (again, verified) = match finished {
        Ok(finished) => finished,
        Err(error) => {
            if had_one {
                Store::rename_database(&old, options).await?;
            }
            return Err(error);
        }
    };
    let replaced = had_one.then(|| old.get_database().map(str::to_owned)).flatten();
    Ok(Restored { verified, again, replaced })
}

async fn load(container: &Container, into: &PgConnectOptions, file: &Path) -> Result<()> {
    let failed = |error: std::io::Error| Error::invalid("file", format!("{}: {error}", file.display()));
    let input = File::open(file).map_err(failed)?;
    Store::create_database(into).await?;
    let login = login(into);
    let program = ["pg_restore", "--exit-on-error", "--single-transaction", "--no-owner"];
    let program: Vec<&str> = program.into_iter().chain(login.iter().map(String::as_str)).collect();
    container.exec(&program, Some(input), None).await.map(drop)
}

/// The newest backup in the usual place, and its age.
pub fn newest() -> Result<Option<(PathBuf, Duration)>> {
    let directory = directory()?;
    let Ok(entries) = std::fs::read_dir(directory) else { return Ok(None) };
    let dated = entries.flatten().filter_map(|entry| {
        let is_backup = entry.path().extension().is_some_and(|extension| extension == "dump");
        let age = entry.metadata().ok()?.modified().ok()?.elapsed().unwrap_or_default();
        is_backup.then(|| (entry.path(), age))
    });
    Ok(dated.min_by_key(|(_, age)| *age))
}
