//! Starts the database, and prepares it when it is the first time.

use std::net::TcpListener;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use axum::http::Uri;
use serde::Serialize;
use sqlx::postgres::PgConnectOptions;
use uuid::Uuid;

use super::backup::{self, Backup};
use super::container::Container;
use crate::config::{Access, Config, connect_options};
use crate::store::Store;
use crate::{Error, Result};

const PORT: u16 = 5442;

#[derive(Debug, Clone, Serialize)]
pub struct Up {
    pub image: &'static str,
    /// The schema was made by this call: there were no memories here before.
    pub initialized: bool,
    pub migrated: bool,
    /// Made before the server or the schema was changed.
    pub backup: Option<Backup>,
}

/// `url` is the known address of the database, if there is one. A new one is written to the configuration.
pub async fn up(directory: &Path, url: Option<String>, port: Option<u16>, author: &str) -> Result<Up> {
    let container = Container::find()?;
    container.check_compose().await?;
    let access =
        |url: &str| Ok::<_, Error>(Access { options: connect_options(Some(url))?, token: None, author: author.into() });
    match url {
        Some(url) => {
            check_port(&url, port, "the address of the database")?;
            again(&container, &url, &access(&url)?).await
        }
        None => {
            let url = first_url(&container, directory, port).await?;
            let done = first(&container, &url, &access(&url)?).await?;
            Config::started(directory)?;
            Ok(done)
        }
    }
}

/// The address of a new database, or of one whose first start did not get through.
async fn first_url(container: &Container, directory: &Path, port: Option<u16>) -> Result<String> {
    let begun = Config::starting(directory)?.database_url;
    if let Some(url) = begun {
        check_port(
            &url,
            port,
            &format!("{}, where the first start left it", Config::starting_path(directory).display()),
        )?;
        return Ok(url);
    }
    let port = port.unwrap_or(PORT);
    let volume = container.has_volume().await?;
    if volume {
        return Err(Error::invalid(
            "database_url",
            "there is a volume of an earlier installation, but nothing says how to log in to it. Set \
             LAMS_DATABASE_URL with the password that was used then",
        ));
    }
    container.fetch().await?;
    TcpListener::bind(("127.0.0.1", port))
        .map_err(|error| Error::invalid("port", format!("{port}: {error}; choose another with --port")))?;
    let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let url = format!("postgres://lams:{password}@127.0.0.1:{port}/lams");
    // Before the volume is made: a password that nobody knows would lock its data in.
    Config { database_url: Some(url.clone()) }.start(directory)?;
    Ok(url)
}

async fn first(container: &Container, url: &str, access: &Access) -> Result<Up> {
    run(container, url).await?;
    let opened = access.open().await;
    match opened {
        // It was cut short after this.
        Ok(_) => {}
        Err(Error::NotInitialized) => Store::init(&access.options).await?,
        // Or in the middle of making the schema.
        Err(Error::SchemaOutdated) => Store::migrate(&access.options).await?,
        Err(error) => return Err(error),
    }
    Ok(Up { image: Container::pinned_image(), initialized: true, migrated: false, backup: None })
}

async fn again(container: &Container, url: &str, access: &Access) -> Result<Up> {
    let mut done = Up { image: Container::pinned_image(), initialized: false, migrated: false, backup: None };
    let present = container.image().await?;
    if present.is_some_and(|image| image != done.image) {
        // The old server writes it: the new one may not read this volume.
        container.start().await?;
        wait(&access.options).await?;
        done.backup = Some(backup::backup(container, &access.options, None).await?);
    }
    run(container, url).await?;
    let opened = access.open().await;
    match opened {
        Ok(_) => {}
        Err(Error::SchemaOutdated) => {
            if done.backup.is_none() {
                done.backup = Some(backup::backup(container, &access.options, None).await?);
            }
            Store::migrate(&access.options).await?;
            done.migrated = true;
        }
        Err(error) => return Err(error),
    }
    Ok(done)
}

async fn run(container: &Container, url: &str) -> Result<()> {
    let (password, port) = of_container(url)?;
    container.up(&password, port).await?;
    container.settle().await
}

async fn wait(options: &PgConnectOptions) -> Result<()> {
    let mut answer = Store::reach(options).await;
    for _ in 0..60 {
        if answer.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        answer = Store::reach(options).await;
    }
    answer
}

/// A port that is ignored would be looked for in vain.
fn check_port(url: &str, port: Option<u16>, place: &str) -> Result<()> {
    let (_, present) = of_container(url)?;
    match port {
        Some(port) if port != present => {
            Err(Error::invalid("port", format!("the database is on {present} already; change it in {place}")))
        }
        _ => Ok(()),
    }
}

/// The container takes its password and port from the one address that is kept.
fn of_container(url: &str) -> Result<(String, u16)> {
    let other = || {
        let reason = "`lams up` runs a database at postgres://lams:<letters and digits>@127.0.0.1:<port>/lams; a server at \
                      another address is yours to start";
        Error::invalid("database_url", reason)
    };
    let uri = Uri::from_str(url).map_err(|_| other())?;
    let authority = uri.authority().ok_or_else(other)?;
    let (login, _) = authority.as_str().rsplit_once('@').ok_or_else(other)?;
    let password = login.strip_prefix("lams:").ok_or_else(other)?;
    let plain = !password.is_empty() && password.chars().all(|letter| letter.is_ascii_alphanumeric());
    if !plain || uri.path() != "/lams" || !["127.0.0.1", "localhost"].contains(&authority.host()) {
        return Err(other());
    }
    Ok((password.into(), authority.port_u16().unwrap_or(5432)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_database_of_the_container_is_started() {
        assert_eq!(of_container("postgres://lams:Abc1@127.0.0.1:5442/lams").unwrap(), ("Abc1".into(), 5442));
        for other in [
            "postgres://lams:Abc1@db.example:5442/lams",
            "postgres://root:Abc1@127.0.0.1/lams",
            "postgres://lams:Abc1@127.0.0.1/other",
            "postgres://lams@127.0.0.1/lams",
            "postgres://lams:a%40b@127.0.0.1/lams",
        ] {
            let error = of_container(other).unwrap_err().to_string();
            assert!(!error.contains("Abc1"), "{error}");
        }
    }
}
