//! What a restore takes over from the database that it replaces: a backup must bring back no text that was forgotten
//! since, and let nobody in who was shut out since.

use chrono::{DateTime, Utc};
use sqlx::postgres::PgConnectOptions;
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use super::audit::Event;
use super::{Store, connect, transfer};
use crate::Result;
use crate::archive::{Archive, MemoryRecord};

/// Each part is read on its own: the database may be replaced because it is damaged.
#[derive(Debug, Default)]
pub(crate) struct Removals {
    forgotten: Archive,
    /// Records of the quarantine that the owner has dropped.
    dropped: Vec<Uuid>,
    access: Access,
    /// The parts that could not be read, and why.
    pub unread: Vec<String>,
}

#[derive(Debug, Default)]
struct Access {
    principals: Vec<PrincipalRow>,
    grants: Vec<(String, String, String)>,
    peers: Vec<PeerRow>,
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
    pub(crate) async fn read(old: &PgConnectOptions) -> Self {
        let mut removals = Self::default();
        let connection = connect(old).await;
        let mut connection = match connection {
            Ok(connection) => connection,
            Err(error) => {
                removals.unread.push(format!("everything: {error}"));
                return removals;
            }
        };
        let forgotten = forgotten(&mut connection).await;
        removals.forgotten = removals.told("forgotten memories", forgotten);
        let dropped = dropped(&mut connection).await;
        removals.dropped = removals.told("records dropped from the quarantine", dropped);
        let access = access(&mut connection).await;
        removals.access = removals.told("principals, other hosts and their rights", access);
        removals
    }

    fn told<T: Default>(&mut self, what: &str, part: Result<T>) -> T {
        part.unwrap_or_else(|error| {
            self.unread.push(format!("{what}: {error}"));
            T::default()
        })
    }

    /// Returns how many memories were forgotten again.
    pub(crate) async fn repeat(&self, new: &PgConnectOptions) -> Result<usize> {
        let store = Store::open(new.clone()).await?;
        let repeated = self.repeat_in(&store).await;
        store.pool.close().await;
        repeated
    }

    async fn repeat_in(&self, new: &Store) -> Result<usize> {
        let forgotten = new.import(&self.forgotten, false).await?.forgotten;
        let mut tx = new.pool.begin().await?;
        sqlx::query("UPDATE quarantine SET record = NULL WHERE id = ANY($1)")
            .bind(&self.dropped)
            .execute(&mut *tx)
            .await?;
        take_over(&mut tx, &self.access).await?;
        new.record_all(&mut tx, [Event::new("restore")]).await?;
        tx.commit().await?;
        Ok(forgotten)
    }
}

/// Only the tombstones: a damaged text must not keep the forgotten ones from being found.
async fn forgotten(old: &mut PgConnection) -> Result<Archive> {
    type Row = (Uuid, Option<Uuid>, String, Option<String>, DateTime<Utc>, Option<DateTime<Utc>>);
    let rows = sqlx::query_as::<_, Row>(
        "SELECT id, project_id, scope, scope_key, created_at, forgotten_at FROM memory WHERE forgotten_at IS NOT NULL",
    )
    .fetch_all(&mut *old)
    .await?;
    let memories = rows.into_iter().map(|(id, project_id, scope, scope_key, created_at, forgotten_at)| {
        let revisions = Vec::new();
        MemoryRecord { id, project_id, scope, scope_key, created_at, forgotten_at, revisions }
    });
    // With the projects: they may be newer than the backup too.
    Ok(Archive { memories: memories.collect(), projects: transfer::project_records(old).await? })
}

/// An accepted record is settled as well, but its memory is there. It waits again after a restore, or it would be lost.
async fn dropped(old: &mut PgConnection) -> Result<Vec<Uuid>> {
    let dropped = sqlx::query_scalar(
        "SELECT id FROM quarantine q WHERE record IS NULL \
         AND NOT EXISTS (SELECT 1 FROM memory m WHERE m.id = q.memory_id)",
    )
    .fetch_all(old)
    .await?;
    Ok(dropped)
}

async fn access(old: &mut PgConnection) -> Result<Access> {
    let principals = sqlx::query_as("SELECT id, name, token_hash, created_at, revoked_at FROM principal ORDER BY name")
        .fetch_all(&mut *old)
        .await?;
    let grants =
        sqlx::query_as("SELECT p.name, g.area, g.level FROM access_grant g JOIN principal p ON p.id = g.principal_id")
            .fetch_all(&mut *old)
            .await?;
    let peers = sqlx::query_as(
        "SELECT p.name, e.fingerprint, e.url, e.code_hash, e.code_expires_at \
         FROM peer e JOIN principal p ON p.id = e.principal_id",
    )
    .fetch_all(old)
    .await?;
    Ok(Access { principals, grants, peers })
}

/// Who may do what stays as it was a moment ago, not as it was at the time of the backup. A principal that only the
/// backup knows keeps its rights: principals are never deleted, so this is another database, which says nothing of it.
async fn take_over(new: &mut PgConnection, access: &Access) -> Result<()> {
    let names: Vec<String> = access.principals.iter().map(|principal| principal.name.clone()).collect();
    let tokens: Vec<&String> = access.principals.iter().filter_map(|known| known.token_hash.as_ref()).collect();
    let keys: Vec<&String> = access.peers.iter().filter_map(|peer| peer.fingerprint.as_ref()).collect();
    // First free every key: one host can have had another name.
    sqlx::query(
        "UPDATE peer SET fingerprint = NULL, url = NULL, code_hash = NULL WHERE fingerprint = ANY($2) \
         OR principal_id IN (SELECT id FROM principal WHERE name = ANY($1))",
    )
    .bind(&names)
    .bind(keys)
    .execute(&mut *new)
    .await?;
    sqlx::query("UPDATE principal SET token_hash = NULL WHERE name = ANY($1) OR token_hash = ANY($2)")
        .bind(&names)
        .bind(tokens)
        .execute(&mut *new)
        .await?;
    sqlx::query("DELETE FROM access_grant WHERE principal_id IN (SELECT id FROM principal WHERE name = ANY($1))")
        .bind(&names)
        .execute(&mut *new)
        .await?;
    for principal in &access.principals {
        sqlx::query(
            "INSERT INTO principal (id, name, token_hash, created_at, revoked_at) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (name) DO UPDATE SET token_hash = EXCLUDED.token_hash, revoked_at = EXCLUDED.revoked_at",
        )
        .bind(principal.id)
        .bind(&principal.name)
        .bind(&principal.token_hash)
        .bind(principal.created_at)
        .bind(principal.revoked_at)
        .execute(&mut *new)
        .await?;
    }
    for (name, area, level) in &access.grants {
        sqlx::query(
            "INSERT INTO access_grant (principal_id, area, level) SELECT id, $2, $3 FROM principal WHERE name = $1",
        )
        .bind(name)
        .bind(area)
        .bind(level)
        .execute(&mut *new)
        .await?;
    }
    for peer in &access.peers {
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
        .execute(&mut *new)
        .await?;
    }
    Ok(())
}
