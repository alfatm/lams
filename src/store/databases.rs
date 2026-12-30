//! Whole databases, for backup and restore. Each is made, moved and dropped from another one beside it.

use std::time::Duration;

use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, Connection, PgConnection};

use super::audit::Verified;
use super::{Store, connect};
use crate::{Error, Result};

/// What the name of the database goes on with, for those that a backup and a restore make beside it.
/// Out of the way of a restore that is not through yet.
pub(crate) const ASIDE: &str = "_aside_";
pub(crate) const REPLACED: &str = "_replaced_";
pub(crate) const RESTORED: &str = "_restored_";
pub(crate) const CHECKED: &str = "_check_";

fn name(options: &PgConnectOptions) -> &str {
    options.get_database().unwrap_or_else(|| options.get_username())
}

/// The name of a database cannot be a parameter.
fn quoted(options: &PgConnectOptions) -> String {
    format!("\"{}\"", name(options).replace('"', "\"\""))
}

/// Every server has it, and nobody keeps memories there.
const MAINTENANCE: &str = "postgres";

/// Not `template1`: while somebody is connected to it, nobody can make a database.
async fn beside(options: &PgConnectOptions) -> Result<PgConnection> {
    connect(&options.clone().database(MAINTENANCE)).await
}

async fn exists(connection: &mut PgConnection, options: &PgConnectOptions) -> Result<bool> {
    let exists = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(name(options))
        .fetch_one(connection)
        .await?;
    Ok(exists)
}

/// Those of `kinds` that are there, the newest last.
async fn remains(
    connection: &mut PgConnection,
    options: &PgConnectOptions,
    kinds: &[&'static str],
) -> Result<Vec<String>> {
    let prefixes: Vec<String> = kinds.iter().map(|kind| format!("{}{kind}", name(options))).collect();
    let found = sqlx::query_scalar(
        "SELECT datname::text FROM pg_database WHERE EXISTS \
         (SELECT 1 FROM unnest($1::text[]) prefix WHERE starts_with(datname::text, prefix)) ORDER BY datname",
    )
    .bind(prefixes)
    .fetch_all(connection)
    .await?;
    Ok(found)
}

/// Why there is no database: a restore that was cut short leaves it under another name.
pub(super) async fn missing(options: &PgConnectOptions) -> Error {
    let left = if name(options) == MAINTENANCE {
        None
    } else {
        let left = async { remains(&mut beside(options).await?, options, &[ASIDE]).await };
        left.await.ok().and_then(|mut left| left.pop())
    };
    Error::DatabaseMissing { name: name(options).into(), left }
}

/// A lock that ends with its connection. While somebody holds one, the health check in `compose.yaml` restarts nothing.
#[derive(Debug)]
pub(crate) struct Held(#[allow(dead_code, reason = "the lock lives as long as the connection")] PgConnection);

impl Store {
    /// Two restores at once would each take the other's database for the one to replace.
    pub(crate) async fn restoring(options: &PgConnectOptions) -> Result<Held> {
        let mut connection = beside(options).await?;
        let alone = sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
            .bind(format!("restore {}", name(options)))
            .fetch_one(&mut connection)
            .await?;
        if alone { Ok(Held(connection)) } else { Err(Error::Busy) }
    }

    /// Between its steps a backup is not connected, and it would look as if nobody were at work.
    pub(crate) async fn backing_up(options: &PgConnectOptions) -> Result<Held> {
        let mut connection = beside(options).await?;
        sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended($1, 0))")
            .bind(format!("backup {}", name(options)))
            .execute(&mut connection)
            .await?;
        Ok(Held(connection))
    }

    /// Databases that a backup or a restore has left beside this one.
    pub async fn left_beside(options: &PgConnectOptions) -> Result<Vec<String>> {
        let mut connection = beside(options).await?;
        let left = remains(&mut connection, options, &[ASIDE, REPLACED, RESTORED, CHECKED]).await?;
        connection.close().await?;
        Ok(left)
    }

    /// Whether the server answers, whatever is in the database.
    pub async fn reach(options: &PgConnectOptions) -> Result<()> {
        connect(options).await?.close().await?;
        Ok(())
    }

    pub async fn log_head(options: &PgConnectOptions) -> Result<String> {
        let mut connection = connect(options).await?;
        let present = sqlx::query_scalar::<_, bool>("SELECT to_regclass('audit_head') IS NOT NULL")
            .fetch_one(&mut connection)
            .await?;
        if !present {
            return Err(Error::NotInitialized);
        }
        let head = sqlx::query_scalar("SELECT hash FROM audit_head").fetch_one(&mut connection).await?;
        connection.close().await?;
        Ok(head)
    }

    pub async fn verify_at(options: &PgConnectOptions, anchor: Option<&str>) -> Result<Verified> {
        let store = Self::open(options.clone()).await?;
        let verified = store.verify(anchor).await;
        store.pool.close().await;
        verified
    }

    pub(crate) async fn create_database(options: &PgConnectOptions) -> Result<()> {
        let mut connection = beside(options).await?;
        // From the template that is always empty.
        let create = format!("CREATE DATABASE {} TEMPLATE template0", quoted(options));
        sqlx::query(AssertSqlSafe(create)).execute(&mut connection).await?;
        connection.close().await?;
        Ok(())
    }

    /// Only for databases that a backup has made for itself.
    pub(crate) async fn drop_database(options: &PgConnectOptions) -> Result<()> {
        let mut connection = beside(options).await?;
        let drop = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", quoted(options));
        sqlx::query(AssertSqlSafe(drop)).execute(&mut connection).await?;
        connection.close().await?;
        Ok(())
    }

    /// Sends away whoever is connected. Whether there was one to rename.
    pub(crate) async fn rename_database(from: &PgConnectOptions, to: &PgConnectOptions) -> Result<bool> {
        let mut connection = beside(from).await?;
        let present = exists(&mut connection, from).await?;
        if !present {
            return Ok(false);
        }
        let rename = format!("ALTER DATABASE {} RENAME TO {}", quoted(from), quoted(to));
        let mut renamed = Err(Error::invalid("database", "somebody is connected to it again and again"));
        // The agents come back at once, so it can take more than one try.
        for _ in 0..50 {
            sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1")
                .bind(name(from))
                .execute(&mut connection)
                .await?;
            renamed = sqlx::query(AssertSqlSafe(rename.clone())).execute(&mut connection).await.map_err(Error::from);
            if renamed.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        renamed?;
        connection.close().await?;
        Ok(true)
    }

    /// Revisions that the search by meaning does not find yet.
    pub async fn without_meaning(&self) -> Result<i64> {
        let count = sqlx::query_scalar(
            "SELECT count(*) FROM revision r WHERE NOT EXISTS \
             (SELECT 1 FROM embedding e WHERE e.revision_id = r.id AND e.model = $1)",
        )
        .bind(crate::model::ID)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }
}
