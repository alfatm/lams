//! Whole databases, for backup and restore. Each is made, moved and dropped from another one beside it.

use std::time::Duration;

use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, Connection, PgConnection};

use super::audit::Verified;
use super::{Store, connect};
use crate::operate::backup::Again;
use crate::{Error, Result};

fn name(options: &PgConnectOptions) -> &str {
    options.get_database().unwrap_or_else(|| options.get_username())
}

/// The name of a database cannot be a parameter.
fn quoted(options: &PgConnectOptions) -> String {
    format!("\"{}\"", name(options).replace('"', "\"\""))
}

/// Not `template1`: while somebody is connected to it, nobody can make a database.
async fn beside(options: &PgConnectOptions) -> Result<PgConnection> {
    connect(&options.clone().database("postgres")).await
}

async fn exists(connection: &mut PgConnection, options: &PgConnectOptions) -> Result<bool> {
    let exists = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(name(options))
        .fetch_one(connection)
        .await?;
    Ok(exists)
}

impl Store {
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

    /// Forgets and revokes in `new` whatever `old` has forgotten and revoked.
    pub(crate) async fn repeat_removals(old: &PgConnectOptions, new: &PgConnectOptions) -> Result<Again> {
        let (old, new) = (Self::open(old.clone()).await?, Self::open(new.clone()).await?);
        let repeated = async {
            let mut archive = old.export().await?;
            archive.memories.retain(|memory| memory.forgotten_at.is_some());
            let forgotten = new.import(&archive, false).await?.forgotten;
            let kept = new.principals().await?;
            let mut revoked = Vec::new();
            for principal in old.principals().await?.into_iter().filter(|principal| principal.revoked) {
                if kept.iter().any(|kept| kept.name == principal.name && !kept.revoked) {
                    new.revoke(&principal.name).await?;
                    revoked.push(principal.name);
                }
            }
            Ok(Again { forgotten, revoked })
        };
        let repeated = repeated.await;
        old.pool.close().await;
        new.pool.close().await;
        repeated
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
