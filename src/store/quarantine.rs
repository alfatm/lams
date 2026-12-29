//! Imported memories that the write gate stopped. They wait for the owner, out of every agent's sight.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgTransaction;
use uuid::Uuid;

use super::Store;
use super::audit::Event;
use super::transfer::{Judge, Merged, gap, merge, one_merge_at_a_time};
use crate::archive::MemoryRecord;
use crate::memory::Revision;
use crate::{Error, Result};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Waiting {
    pub id: Uuid,
    pub memory_id: Uuid,
    /// The code of what the gate found.
    pub reason: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

/// The record with the reason it waits for. Its text is not to be followed, only read.
#[derive(Debug, Clone, Serialize)]
pub struct Held {
    #[serde(flatten)]
    pub waiting: Waiting,
    pub record: MemoryRecord,
}

/// The text in English, or without what the gate refused. A part left out stays as it is.
#[derive(Debug, Clone, Default)]
pub struct Rewording {
    pub title: Option<String>,
    pub content: Option<String>,
}

pub(super) enum Put {
    New,
    Waiting,
    /// The owner has accepted or dropped it before.
    Decided,
}

/// `news` are the revisions that are not here. The same ones get the same place every time, whatever else has been
/// written since, and it is made from their ids and not from their texts.
pub(super) async fn put(
    tx: &mut PgTransaction<'_>,
    record: &MemoryRecord,
    news: &[&Revision],
    error: &Error,
) -> Result<Put> {
    let mut revisions: Vec<Uuid> = news.iter().map(|revision| revision.revision).collect();
    revisions.sort_unstable();
    let ids: Vec<u8> = revisions.iter().flat_map(|id| id.into_bytes()).collect();
    let id = Uuid::new_v5(&record.id, &ids);
    let text = serde_json::to_string(record).expect("a plain record");
    let added = sqlx::query(
        "INSERT INTO quarantine (id, memory_id, record, reason, message) VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id)
    .bind(record.id)
    .bind(text)
    .bind(error.code())
    .bind(error.to_string())
    .execute(&mut **tx)
    .await?;
    if added.rows_affected() > 0 {
        return Ok(Put::New);
    }
    let waits = sqlx::query_scalar::<_, bool>("SELECT record IS NOT NULL FROM quarantine WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(if waits { Put::Waiting } else { Put::Decided })
}

impl Store {
    pub async fn quarantined(&self) -> Result<Vec<Waiting>> {
        self.require_owner("quarantine_list").await?;
        let waiting = sqlx::query_as::<_, Waiting>(
            "SELECT id, memory_id, reason, message, created_at FROM quarantine WHERE record IS NOT NULL \
             ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(waiting)
    }

    pub async fn held(&self, id: Uuid) -> Result<Held> {
        self.require_owner("quarantine_show").await?;
        let mut tx = self.pool.begin().await?;
        let record = held_record(&mut tx, id).await?;
        let waiting = sqlx::query_as::<_, Waiting>(
            "SELECT id, memory_id, reason, message, created_at FROM quarantine WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        Ok(Held { waiting, record })
    }

    /// Saves the memory as it is, on the owner's word, or reworded. A reworded one passes the gate like any other
    /// text and starts a history of its own, because the earlier texts are what the gate refused.
    pub async fn accept(&self, id: Uuid, rewording: Option<Rewording>) -> Result<Uuid> {
        self.require_owner("accept").await?;
        let mut tx = self.pool.begin().await?;
        one_merge_at_a_time(&mut tx).await?;
        let record = held_record(&mut tx, id).await?;
        let (record, judge) = match rewording {
            None => (record, Judge::Owner),
            Some(rewording) => (reword(record, rewording)?, Judge::Gate),
        };
        if judge == Judge::Gate {
            // Here and not in the merge, which would put it back into the quarantine.
            let revisions = record.revisions.iter().cloned();
            revisions.map(Into::into).try_for_each(|draft| crate::gate::check(&draft))?;
            let present = sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM memory WHERE id = $1)")
                .bind(record.id)
                .fetch_one(&mut *tx)
                .await?;
            if present {
                let reason = format!("the memory {} is here already: revise it, then drop this one", record.id);
                return Err(Error::invalid("id", reason));
            }
        }
        let mut events = Vec::new();
        let merged = merge(&mut tx, &record, "accept", judge, &mut events).await?;
        match merged {
            Merged::Refused(error) => return Err(error),
            Merged::Gap => return Err(gap()),
            _ => {}
        }
        settle(&mut tx, id).await?;
        self.record_all(&mut tx, events).await?;
        tx.commit().await?;
        Ok(record.id)
    }

    /// Erases the record. The next import does not bring it back.
    pub async fn drop_held(&self, id: Uuid) -> Result<()> {
        self.require_owner("quarantine_drop").await?;
        let mut tx = self.pool.begin().await?;
        let memory = settle(&mut tx, id).await?;
        // By its id a restore knows which record it was: one memory can have several.
        let event = Event { memory: Some(memory), subject: Some(id.to_string()), ..Event::new("quarantine_drop") };
        self.record_all(&mut tx, [event]).await?;
        tx.commit().await?;
        Ok(())
    }
}

fn reword(record: MemoryRecord, rewording: Rewording) -> Result<MemoryRecord> {
    let is_parent = |id: Uuid| record.revisions.iter().any(|revision| revision.parents.contains(&id));
    let current = record.revisions.iter().filter(|revision| !is_parent(revision.revision));
    let current = current.max_by_key(|revision| revision.created_at).cloned();
    let current = current.ok_or_else(|| Error::invalid("record", "it has no current revision"))?;
    let revision = Revision {
        revision: Uuid::now_v7(),
        parents: Vec::new(),
        title: rewording.title.unwrap_or(current.title),
        content: rewording.content.unwrap_or(current.content),
        created_at: Utc::now(),
        ..current
    };
    Ok(MemoryRecord { revisions: vec![revision], ..record })
}

fn not_waiting() -> Error {
    Error::invalid("id", "nothing in the quarantine waits under it")
}

async fn held_record(tx: &mut PgTransaction<'_>, id: Uuid) -> Result<MemoryRecord> {
    let record = sqlx::query_scalar::<_, String>("SELECT record FROM quarantine WHERE id = $1 AND record IS NOT NULL")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    let record = record.ok_or_else(not_waiting)?;
    serde_json::from_str(&record).map_err(|error| Error::invalid("record", format!("it cannot be read: {error}")))
}

/// Erases the text and keeps the place. Returns the memory.
async fn settle(tx: &mut PgTransaction<'_>, id: Uuid) -> Result<Uuid> {
    let memory = sqlx::query_scalar::<_, Uuid>(
        "UPDATE quarantine SET record = NULL WHERE id = $1 AND record IS NOT NULL RETURNING memory_id",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    memory.ok_or_else(not_waiting)
}
