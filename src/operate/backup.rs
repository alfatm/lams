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
use crate::store::databases::{ASIDE, CHECKED, REPLACED, RESTORED};
use crate::store::removals::Removals;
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
    /// Memories that were forgotten after the backup, and are so again.
    pub forgotten: usize,
    /// What the replaced database could not tell, and why. As much as the backup knew of it is back.
    pub not_repeated: Vec<String>,
    /// The database that was here before. Nothing deletes it.
    pub replaced: Option<String>,
}

/// What a file is called until it is checked.
const PART: &str = ".lams-backup-";

/// `LAMS_BACKUP_DIR`, or a directory beside the other data of the user.
pub fn directory() -> Result<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let data = || set("XDG_DATA_HOME").or_else(|| Some(set("HOME")?.join(".local/share")));
    set("LAMS_BACKUP_DIR")
        .or_else(|| Some(data()?.join("lams/backups")))
        .ok_or_else(|| Error::invalid("file", "set LAMS_BACKUP_DIR, there is no HOME"))
}

/// A database beside this one. With a stamp, for people, and never the same twice, because after an error it is dropped.
fn beside(options: &PgConnectOptions, kind: &str) -> PgConnectOptions {
    let name = options.get_database().unwrap_or_else(|| options.get_username());
    let random = Uuid::new_v4().simple().to_string();
    let name = format!("{name}{kind}{}_{}", Utc::now().format("%y%m%d%H%M%S"), &random[..4]);
    options.clone().database(&name)
}

/// Writes the whole database to a new file, and reads it back into a database of its own to see that it is good.
pub async fn backup(container: &Container, options: &PgConnectOptions, file: Option<PathBuf>) -> Result<Backup> {
    let file = match file {
        Some(file) => file,
        None => directory()?.join(format!("lams-{}.dump", Utc::now().format("%Y%m%dT%H%M%SZ"))),
    };
    let failed = |error: std::io::Error| Error::invalid("file", format!("{}: {error}", file.display()));
    let _held = Store::backing_up(options).await?;
    // What is in the log by now must be in the file too. It also tells whether this container has this database.
    let before = Store::log_head(options).await?;
    let parent = file.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(failed)?;
    if file.exists() {
        return Err(failed(std::io::ErrorKind::AlreadyExists.into()));
    }
    let part = tempfile::Builder::new()
        .prefix(PART)
        .make_in(parent, |path| OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path))
        .map_err(failed)?;
    let login = login(options);
    let program: Vec<&str> = ["pg_dump", "-Fc"].into_iter().chain(login.iter().map(String::as_str)).collect();
    container.exec(&program, None, Some(part.as_file().try_clone().map_err(failed)?)).await?;
    part.as_file().sync_all().map_err(failed)?;

    let copy = beside(options, CHECKED);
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
    let _alone = Store::restoring(options).await?;
    let present = Store::reach(options).await;
    // A restore was cut short, and what this one has to learn from is under another name. Any other trouble with the
    // present database is a reason to restore.
    if let Err(error @ Error::DatabaseMissing { left: Some(_), .. }) = present {
        return Err(error);
    }
    let new = beside(options, RESTORED);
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
    let replaced = replace(options, &new).await;
    if replaced.is_err() {
        Store::drop_database(&new).await?;
    }
    replaced
}

async fn replace(options: &PgConnectOptions, new: &PgConnectOptions) -> Result<Restored> {
    let old = beside(options, ASIDE);
    let backup = Store::verify_at(new, None).await?;
    // From here on nobody writes into it, so nothing forgotten in the last moment is missed.
    let had_one = Store::rename_database(options, &old).await?;
    let finished = async {
        let (forgotten, not_repeated) = if had_one {
            let removals = Removals::read(&old, &backup).await;
            removals.repeat(new).await?
        } else {
            (0, vec!["everything: there was no database to read it from".into()])
        };
        let verified = Store::verify_at(new, None).await?;
        Store::rename_database(new, options).await?;
        Ok(Restored { verified, forgotten, not_repeated, replaced: None })
    };
    let finished = finished.await;
    if !had_one {
        return finished;
    }
    match finished {
        Ok(mut restored) => {
            // Its name says that it is not needed any more. Under the other one it is as good.
            let kept = beside(options, REPLACED);
            let renamed = Store::rename_database(&old, &kept).await;
            restored.replaced = if renamed.is_ok() { &kept } else { &old }.get_database().map(str::to_owned);
            Ok(restored)
        }
        Err(error) => {
            let back = Store::rename_database(&old, options).await;
            if back.is_err() {
                // Tells under which name it is.
                Store::reach(options).await?;
            }
            Err(error)
        }
    }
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

/// Files of backups that were cut short.
pub fn unfinished() -> Result<Vec<PathBuf>> {
    let Ok(entries) = std::fs::read_dir(directory()?) else { return Ok(Vec::new()) };
    let parts = entries.flatten().filter(|entry| entry.file_name().to_string_lossy().starts_with(PART));
    Ok(parts.map(|entry| entry.path()).collect())
}
