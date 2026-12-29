//! What a restore takes over from the database that it replaces: a backup must bring back no text that was forgotten
//! since, and let nobody in who was shut out since.

use chrono::{DateTime, Utc};
use sqlx::postgres::PgConnectOptions;
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use super::audit::{Event, Verified};
use super::{Store, connect, transfer};
use crate::archive::{Archive, MemoryRecord, ProjectRecord};
use crate::{Error, Result};

const OF_THE_BACKUP: &str = "rights and keys of other hosts are those of the backup, except for who was revoked";

/// A refused attempt is in the log too.
const DROPPED: &str = "SELECT subject FROM audit \
     WHERE action = 'quarantine_drop' AND result = 'ok' AND subject IS NOT NULL ORDER BY seq";

/// Each part is read on its own: the database may be replaced because it is damaged. What is `None` could not be read.
#[derive(Debug, Default)]
pub(crate) struct Removals {
    projects: Option<Vec<ProjectRecord>>,
    forgotten: Option<Vec<MemoryRecord>>,
    /// Records of the quarantine that the owner has dropped.
    dropped: Option<Vec<String>>,
    /// The database that is replaced has gone on from the backup: its rights are the later ones.
    goes_on: bool,
    principals: Option<Vec<PrincipalRow>>,
    grants: Option<Vec<(String, String, String)>>,
    peers: Option<Vec<PeerRow>>,
    /// What could not be read or done, and why.
    failed: Vec<String>,
}

#[derive(Debug, FromRow)]
struct PrincipalRow {
    id: Uuid,
    name: String,
    token_hash: Option<String>,
    created_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, FromRow)]
struct PeerRow {
    name: String,
    fingerprint: Option<String>,
    url: Option<String>,
    code_hash: Option<String>,
    code_expires_at: Option<DateTime<Utc>>,
}

impl Removals {
    /// `backup` is the end of the log in the backup.
    pub(crate) async fn read(old: &PgConnectOptions, backup: &Verified) -> Self {
        let mut removals = Self::default();
        let verified = Store::verify_at(old, None).await;
        if let Err(error) = verified {
            let doubt =
                "the replaced database is damaged, something forgotten or revoked in it can have gone unnoticed";
            removals.failed.push(format!("{doubt}: {error}"));
        }
        let connection = connect(old).await;
        let mut connection = match connection {
            Ok(connection) => connection,
            Err(error) => {
                removals.failed.push(format!("everything: {error}"));
                return removals;
            }
        };
        let old = &mut connection;
        let projects = transfer::project_records(old).await;
        removals.projects = removals.told("projects", projects);
        let forgotten = forgotten(old).await;
        removals.forgotten = removals.told("forgotten memories", forgotten);
        let dropped = sqlx::query_scalar(DROPPED);
        let dropped = dropped.fetch_all(&mut *old).await.map_err(Error::from);
        removals.dropped = removals.told("records dropped from the quarantine", dropped);
        let principals =
            sqlx::query_as("SELECT id, name, token_hash, created_at, revoked_at FROM principal ORDER BY name");
        let principals = principals.fetch_all(&mut *old).await.map_err(Error::from);
        removals.principals = removals.told("principals", principals);
        let goes_on = goes_on(old, backup).await;
        let goes_on = removals.told("whether the replaced database has gone on from this backup", goes_on);
        removals.goes_on = goes_on.unwrap_or_default();
        if !removals.goes_on {
            let reason = if goes_on.is_some() { ": the replaced database has not gone on from it" } else { "" };
            removals.failed.push(format!("{OF_THE_BACKUP}{reason}"));
            return removals;
        }
        let grants = sqlx::query_as(
            "SELECT p.name, g.area, g.level FROM access_grant g JOIN principal p ON p.id = g.principal_id",
        );
        let grants = grants.fetch_all(&mut *old).await.map_err(Error::from);
        removals.grants = removals.told("rights", grants);
        let peers = sqlx::query_as(
            "SELECT p.name, e.fingerprint, e.url, e.code_hash, e.code_expires_at \
             FROM peer e JOIN principal p ON p.id = e.principal_id",
        );
        let peers = peers.fetch_all(old).await.map_err(Error::from);
        removals.peers = removals.told("other hosts", peers);
        removals
    }

    fn told<T>(&mut self, what: &str, part: Result<T>) -> Option<T> {
        part.inspect_err(|error| self.failed.push(format!("{what}: {error}"))).ok()
    }

    /// Returns how many memories were forgotten again, and what could not be repeated.
    pub(crate) async fn repeat(self, new: &PgConnectOptions) -> Result<(usize, Vec<String>)> {
        let store = Store::open(new.clone()).await?;
        let repeated = self.repeat_in(&store).await;
        store.pool.close().await;
        repeated
    }

    async fn repeat_in(mut self, new: &Store) -> Result<(usize, Vec<String>)> {
        // With the projects: they may be newer than the backup too.
        let (projects, memories) = (self.projects.take(), self.forgotten.take());
        let archive = Archive { projects: projects.unwrap_or_default(), memories: memories.unwrap_or_default() };
        let imported = new.import(&archive, false).await?;
        let refused = imported.refused.iter().map(|refused| format!("{}: {}", refused.id, refused.message));
        self.failed.extend(refused);
        let mut tx = new.pool.begin().await?;
        let dropped = self.dropped.take().unwrap_or_default();
        sqlx::query("UPDATE quarantine SET record = NULL WHERE id::text = ANY($1)")
            .bind(&dropped)
            .execute(&mut *tx)
            .await?;
        // Into this log as well, for the next restore of the same backup.
        let known: Vec<String> = sqlx::query_scalar(DROPPED).fetch_all(&mut *tx).await?;
        let dropped = dropped.into_iter().filter(|id| !known.contains(id));
        let dropped = dropped.map(|id| Event { subject: Some(id), ..Event::new("quarantine_drop") });
        new.record_all(&mut tx, dropped.chain([Event::new("restore")])).await?;
        tx.commit().await?;
        let access = self.take_access(new).await;
        match access {
            Ok(()) => {}
            // Rows that contradict each other. The disk or the server would be another matter.
            Err(Error::Database(error)) if is_contradiction(&error) => {
                self.failed.push(format!("{OF_THE_BACKUP}: {error}"));
                self.revoke_only(new).await?;
            }
            Err(error) => return Err(error),
        }
        Ok((imported.forgotten, self.failed))
    }

    /// Who may do what stays as it was a moment ago, not as it was at the time of the backup.
    async fn take_access(&self, new: &Store) -> Result<()> {
        if !self.goes_on {
            return self.revoke_only(new).await;
        }
        let mut tx = new.pool.begin().await?;
        let principals = self.principals.as_deref().unwrap_or_default();
        for principal in principals {
            sqlx::query(
                "INSERT INTO principal (id, name, token_hash, created_at, revoked_at) VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (name) DO UPDATE SET token_hash = EXCLUDED.token_hash, revoked_at = EXCLUDED.revoked_at",
            )
            .bind(principal.id)
            .bind(&principal.name)
            .bind(&principal.token_hash)
            .bind(principal.created_at)
            .bind(principal.revoked_at)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(peers) = &self.peers {
            // First free every key: two hosts can have changed places.
            sqlx::query("UPDATE peer SET fingerprint = NULL, code_hash = NULL").execute(&mut *tx).await?;
            for peer in peers {
                put_peer(&mut tx, peer).await?;
            }
        }
        if let Some(grants) = &self.grants {
            sqlx::query("DELETE FROM access_grant").execute(&mut *tx).await?;
            for (name, area, level) in grants {
                sqlx::query(
                    "INSERT INTO access_grant (principal_id, area, level) \
                     SELECT id, $2, $3 FROM principal WHERE name = $1",
                )
                .bind(name)
                .bind(area)
                .bind(level)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Also those that the backup does not know: the next one may.
    async fn revoke_only(&self, new: &Store) -> Result<()> {
        let mut tx = new.pool.begin().await?;
        let principals = self.principals.iter().flatten();
        for principal in principals.filter(|principal| principal.revoked_at.is_some()) {
            sqlx::query(
                "INSERT INTO principal (id, name, created_at, revoked_at) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (name) DO UPDATE SET revoked_at = EXCLUDED.revoked_at",
            )
            .bind(principal.id)
            .bind(&principal.name)
            .bind(principal.created_at)
            .bind(principal.revoked_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

fn is_contradiction(error: &sqlx::Error) -> bool {
    error.as_database_error().and_then(|error| error.code()).is_some_and(|code| code.starts_with("23"))
}

async fn put_peer(new: &mut PgConnection, peer: &PeerRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO peer (principal_id, fingerprint, url, code_hash, code_expires_at) \
         SELECT id, $2, $3, $4, $5 FROM principal WHERE name = $1 \
         ON CONFLICT (principal_id) DO UPDATE SET fingerprint = EXCLUDED.fingerprint, url = EXCLUDED.url, \
         code_hash = EXCLUDED.code_hash, code_expires_at = EXCLUDED.code_expires_at",
    )
    .bind(&peer.name)
    .bind(&peer.fingerprint)
    .bind(&peer.url)
    .bind(&peer.code_hash)
    .bind(peer.code_expires_at)
    .execute(new)
    .await?;
    Ok(())
}

/// Whether the end of the backup's log is a place in this one. Numbers come again, hashes do not.
async fn goes_on(old: &mut PgConnection, backup: &Verified) -> Result<bool> {
    let goes_on = sqlx::query_scalar("SELECT $1 = '' OR EXISTS (SELECT 1 FROM audit WHERE hash = $1)")
        .bind(&backup.head)
        .fetch_one(old)
        .await?;
    Ok(goes_on)
}

/// Only the tombstones: a damaged text must not keep the forgotten ones from being found.
async fn forgotten(old: &mut PgConnection) -> Result<Vec<MemoryRecord>> {
    type Row = (Uuid, Option<Uuid>, String, Option<String>, DateTime<Utc>, Option<DateTime<Utc>>);
    let rows = sqlx::query_as::<_, Row>(
        "SELECT id, project_id, scope, scope_key, created_at, forgotten_at FROM memory WHERE forgotten_at IS NOT NULL",
    )
    .fetch_all(old)
    .await?;
    let memories = rows.into_iter().map(|(id, project_id, scope, scope_key, created_at, forgotten_at)| {
        let revisions = Vec::new();
        MemoryRecord { id, project_id, scope, scope_key, created_at, forgotten_at, revisions }
    });
    Ok(memories.collect())
}
