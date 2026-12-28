//! What was changed, by whom, in a chain where every entry holds the hash of the one before.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgTransaction;
use sqlx::types::Json;
use uuid::Uuid;

use super::{Home, Store};
use crate::access::{Caller, hex};
use crate::memory::{Draft, Revision, Source};
use crate::{Error, Result};

/// What happened. Never a text of a memory: the log outlives what is forgotten.
#[derive(Debug, Clone, Default)]
pub(super) struct Event {
    pub action: &'static str,
    /// `ok`, or the code of the refusal.
    pub result: Option<&'static str>,
    pub subject: Option<String>,
    pub project: Option<Uuid>,
    pub memory: Option<Uuid>,
    pub revision: Option<Uuid>,
    pub previous: Vec<Uuid>,
    pub digest: Option<String>,
}

impl Event {
    pub fn new(action: &'static str) -> Self {
        Self { action, ..Self::default() }
    }
}

/// The hash covers these fields in this order. A new field goes to the end and is left out when it is empty,
/// or older entries would stop matching.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Entry {
    pub seq: i64,
    pub at: DateTime<Utc>,
    pub actor: String,
    /// The principal; none for the owner.
    pub principal_id: Option<Uuid>,
    pub action: String,
    pub result: String,
    pub subject: Option<String>,
    pub project_id: Option<Uuid>,
    pub memory_id: Option<Uuid>,
    pub revision_id: Option<Uuid>,
    pub previous: Vec<Uuid>,
    /// Of the saved revision, see [`digest`].
    pub digest: Option<String>,
    pub hash: String,
}

impl Entry {
    fn expected_hash(&self, before: &str) -> String {
        let fields = serde_json::to_string(&(
            before,
            self.seq,
            self.at.timestamp_micros(),
            &self.actor,
            self.principal_id,
            &self.action,
            &self.result,
            &self.subject,
            (self.project_id, self.memory_id, self.revision_id, &self.previous, &self.digest),
        ));
        hex(&Sha256::digest(fields.expect("plain fields").as_bytes()))
    }
}

/// The end of the chain. Kept somewhere else, it proves later that nothing before it was changed or cut off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verified {
    pub entries: i64,
    pub head: String,
    pub revisions: usize,
}

/// Call it last in a transaction: until the commit nobody else can write to the log.
pub(super) async fn record(tx: &mut PgTransaction<'_>, caller: &Caller, event: Event) -> Result<()> {
    let (seq, before) =
        sqlx::query_as::<_, (i64, String)>("SELECT seq, hash FROM audit_head FOR UPDATE").fetch_one(&mut **tx).await?;
    let mut entry = Entry {
        seq: seq + 1,
        at: Utc::now(),
        actor: caller.name().into(),
        principal_id: caller.id(),
        action: event.action.into(),
        result: event.result.unwrap_or("ok").into(),
        subject: event.subject,
        project_id: event.project,
        memory_id: event.memory,
        revision_id: event.revision,
        previous: event.previous,
        digest: event.digest,
        hash: String::new(),
    };
    entry.hash = entry.expected_hash(&before);
    sqlx::query(
        "INSERT INTO audit (seq, at, actor, principal_id, action, result, subject, project_id, memory_id, \
         revision_id, previous, digest, hash) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(entry.seq)
    .bind(entry.at)
    .bind(&entry.actor)
    .bind(entry.principal_id)
    .bind(&entry.action)
    .bind(&entry.result)
    .bind(&entry.subject)
    .bind(entry.project_id)
    .bind(entry.memory_id)
    .bind(entry.revision_id)
    .bind(&entry.previous)
    .bind(&entry.digest)
    .bind(&entry.hash)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE audit_head SET seq = $1, hash = $2")
        .bind(entry.seq)
        .bind(&entry.hash)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Ties a revision to its entry in the log. The salt is erased together with the text: without it nobody can
/// find out a short forgotten text by trying.
pub(super) fn digest(salt: Uuid, revision: Uuid, home: &Home, draft: &Draft, created_at: DateTime<Utc>) -> String {
    let micros = |time: Option<DateTime<Utc>>| time.map(|time| time.timestamp_micros());
    let fields = serde_json::to_string(&(
        (salt, revision, home.memory, home.project, &home.scope, &home.scope_key),
        (&draft.kind, &draft.title, &draft.content, &draft.topic_key, draft.pinned),
        (micros(draft.review_at), micros(draft.expires_at), &draft.source, &draft.author),
        created_at.timestamp_micros(),
    ));
    hex(&Sha256::digest(fields.expect("plain fields").as_bytes()))
}

/// The revisions as [`Stored`], with a condition of the caller's.
macro_rules! select_stored {
    ($rest:literal) => {
        concat!(
            "SELECT r.id, r.memory_id, m.project_id, m.scope, m.scope_key, r.type AS kind, r.title, r.content, \
             r.topic_key, r.pinned, r.review_at, r.expires_at, r.source, r.author, r.created_at, r.salt \
             FROM revision r JOIN memory m ON m.id = r.memory_id ",
            $rest
        )
    };
}
pub(super) use select_stored;

#[derive(sqlx::FromRow)]
pub(super) struct Stored {
    pub id: Uuid,
    pub memory_id: Uuid,
    project_id: Option<Uuid>,
    scope: String,
    scope_key: Option<String>,
    kind: String,
    title: String,
    content: String,
    topic_key: Option<String>,
    pinned: bool,
    review_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    source: Json<Source>,
    author: String,
    created_at: DateTime<Utc>,
    pub salt: Uuid,
}

impl Stored {
    pub fn into_revision(self, parents: Vec<Uuid>) -> Revision {
        Revision {
            revision: self.id,
            parents,
            kind: self.kind,
            title: self.title,
            content: self.content,
            topic_key: self.topic_key,
            pinned: self.pinned,
            review_at: self.review_at,
            expires_at: self.expires_at,
            source: self.source.0,
            author: self.author,
            created_at: self.created_at,
        }
    }

    pub fn digest(self) -> String {
        let home = Home {
            memory: self.memory_id,
            project: self.project_id,
            scope: self.scope.clone(),
            scope_key: self.scope_key.clone(),
        };
        let (salt, id, created_at) = (self.salt, self.id, self.created_at);
        digest(salt, id, &home, &Draft::from(self.into_revision(Vec::new())), created_at)
    }
}

struct Logged {
    memory: Uuid,
    digest: String,
    parents: Vec<Uuid>,
}

/// What the log says should be there.
#[derive(Default)]
struct Expected {
    revisions: HashMap<Uuid, Logged>,
    /// Revisions somebody has built on.
    replaced: HashSet<Uuid>,
    forgotten: HashSet<Uuid>,
}

impl Expected {
    fn learn(&mut self, entry: Entry) {
        let (Some(memory), "ok") = (entry.memory_id, entry.result.as_str()) else { return };
        if entry.action == "forget" {
            self.forgotten.insert(memory);
        }
        if let (Some(revision), Some(digest)) = (entry.revision_id, entry.digest) {
            self.replaced.extend(&entry.previous);
            self.revisions.insert(revision, Logged { memory, digest, parents: entry.previous });
        }
    }
}

impl Store {
    /// The newest entries first.
    pub async fn audit(&self, limit: i64) -> Result<Vec<Entry>> {
        self.require_owner("audit_log").await?;
        let entries = sqlx::query_as::<_, Entry>("SELECT * FROM audit ORDER BY seq DESC LIMIT $1")
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        Ok(entries)
    }

    /// Checks the chain, and the memories against it. `anchor` is a head noted down earlier.
    pub async fn verify(&self, anchor: Option<&str>) -> Result<Verified> {
        self.require_owner("audit_verify").await?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await?;
        let mut expected = Expected::default();
        let mut head = String::new();
        let mut seq = 0;
        // An empty log has an empty head.
        let mut anchored = anchor.is_none_or(str::is_empty);
        let mut entries = sqlx::query_as::<_, Entry>("SELECT * FROM audit ORDER BY seq").fetch(&mut *tx);
        while let Some(entry) = entries.try_next().await? {
            seq += 1;
            if entry.seq < seq {
                return Err(broken(format!("entry {} was added", entry.seq)));
            }
            if entry.seq > seq {
                return Err(broken(format!("entry {seq} is missing")));
            }
            let hash = entry.expected_hash(&head);
            if entry.hash != hash {
                return Err(broken(format!("entry {seq} was changed, or one before it")));
            }
            head = hash;
            anchored |= anchor == Some(head.as_str());
            expected.learn(entry);
        }
        drop(entries);
        let recorded =
            sqlx::query_as::<_, (i64, String)>("SELECT seq, hash FROM audit_head").fetch_one(&mut *tx).await?;
        if recorded != (seq, head.clone()) {
            return Err(broken(format!("it ends at entry {seq}, but {} were written", recorded.0)));
        }
        if !anchored {
            return Err(broken("the given head is not in it: entries were cut off or rewritten".into()));
        }
        let revisions = verify_memories(&mut tx, &expected).await?;
        Ok(Verified { entries: seq, head, revisions })
    }

    /// Writes down a refusal that the owner should know of, and gives the error back.
    pub(super) async fn refused(&self, event: Event, error: Error) -> Error {
        if !matches!(error, Error::SecretFound { .. } | Error::InjectionFound { .. } | Error::Forbidden { .. }) {
            return error;
        }
        let written = async {
            let mut tx = self.pool.begin().await?;
            record(&mut tx, &self.caller, Event { result: Some(error.code()), ..event }).await?;
            tx.commit().await?;
            Ok::<_, Error>(())
        };
        // Nothing was changed, so a log out of reach is no reason to hide the refusal itself.
        let _ = written.await;
        error
    }
}

fn broken(reason: String) -> Error {
    Error::AuditBroken(reason)
}

/// Returns how many revisions there are.
async fn verify_memories(tx: &mut PgTransaction<'_>, expected: &Expected) -> Result<usize> {
    let mut parents: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    let mut rows =
        sqlx::query_as::<_, (Uuid, Uuid)>("SELECT revision_id, parent_id FROM revision_parent").fetch(&mut **tx);
    while let Some((revision, parent)) = rows.try_next().await? {
        parents.entry(revision).or_default().push(parent);
    }
    drop(rows);
    let heads: HashSet<Uuid> =
        sqlx::query_scalar("SELECT revision_id FROM memory_head").fetch_all(&mut **tx).await?.into_iter().collect();
    let mut found = HashSet::new();
    let mut revisions = sqlx::query_as::<_, Stored>(select_stored!("")).fetch(&mut **tx);
    while let Some(revision) = revisions.try_next().await? {
        let (id, memory) = (revision.id, revision.memory_id);
        if expected.forgotten.contains(&memory) {
            return Err(broken(format!("the memory {memory} was forgotten, but its text is back")));
        }
        let Some(logged) = expected.revisions.get(&id) else {
            return Err(broken(format!("the revision {id} of the memory {memory} was written past LAMS")));
        };
        let digest = revision.digest();
        let own = parents.remove(&id).unwrap_or_default();
        let same_parents = own.len() == logged.parents.len() && own.iter().all(|id| logged.parents.contains(id));
        if logged.digest != digest || !same_parents {
            return Err(broken(format!("the revision {id} of the memory {memory} was changed past LAMS")));
        }
        found.insert(id);
    }
    drop(revisions);
    let mut living = HashSet::new();
    for (id, Logged { memory, .. }) in &expected.revisions {
        if expected.forgotten.contains(memory) {
            continue;
        }
        living.insert(*memory);
        if !found.contains(id) {
            return Err(broken(format!("the revision {id} of the memory {memory} has vanished")));
        }
        if heads.contains(id) == expected.replaced.contains(id) {
            return Err(broken(format!("the memory {memory} does not show its current revision")));
        }
    }
    let memories = sqlx::query_as::<_, (Uuid, bool)>("SELECT id, forgotten_at IS NOT NULL FROM memory")
        .fetch_all(&mut **tx)
        .await?;
    let ids = |forgotten: bool| memories.iter().filter(move |memory| memory.1 == forgotten).map(|memory| memory.0);
    let (kept, tombstones): (HashSet<Uuid>, HashSet<Uuid>) = (ids(false).collect(), ids(true).collect());
    let mut differing = tombstones.symmetric_difference(&expected.forgotten).chain(kept.symmetric_difference(&living));
    match differing.next() {
        Some(memory) => Err(broken(format!("the memory {memory} is not as the log left it, kept or forgotten"))),
        None => Ok(found.len()),
    }
}
