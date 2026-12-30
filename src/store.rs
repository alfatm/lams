//! The only code that talks to the database.
//!
//! Statements stay short: pgrust refuses plans it cannot run, and which plan a statement gets changes with
//! the data. Every statement here runs in `tests/store.rs` under each planner setting.

use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
use sha2::{Digest, Sha256};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::types::Json;
use sqlx::{Connection, PgConnection, PgTransaction};
use uuid::Uuid;

use crate::access::{Area, Caller, Level};
use crate::memory::{Changes, Draft, Memory, Revision, Saved, Scope, Source, Step};
use crate::model::Model;
use crate::project::{self, Place, Project};
use crate::{Error, Result, gate, words};

pub mod audit;
pub(crate) mod databases;
pub mod principals;
pub mod quarantine;
pub(crate) mod removals;
pub mod search;
pub mod sync;
pub mod transfer;

use audit::{Event, digest, record};

/// For a server that accepts the connection and then stays silent.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A pool waits for a server that refuses, and does not say what is wrong. After this the server is asked directly.
const POOL_PATIENCE: Duration = Duration::from_millis(500);

static MIGRATOR: Migrator = sqlx::migrate!();

#[derive(Debug, Clone)]
pub struct Store {
    pool: PgPool,
    /// Without it, why: saving and the search by words work all the same.
    model: std::result::Result<Model, String>,
    caller: Caller,
}

/// Where a memory lives. It never moves.
#[derive(Debug, Clone)]
struct Home {
    memory: Uuid,
    project: Option<Uuid>,
    scope: String,
    scope_key: Option<String>,
}

/// The project a directory is bound to by hand.
#[derive(Debug, Clone)]
pub enum Binding {
    Existing(Uuid),
    New(String),
    /// The one its remote stands for on every host.
    Remote,
}

impl Store {
    /// Opens a database that already has this version's schema. Never creates one: an empty database
    /// where memories used to be means a wrong data volume, and filling it would hide that.
    pub async fn open(options: PgConnectOptions) -> Result<Self> {
        // pgrust 0.3 keeps some memory of every connection for good: none is replaced for its age alone, and the one that
        // looks at the schema is the one that works afterwards.
        let pool = PgPoolOptions::new().max_connections(8).acquire_timeout(CONNECT_TIMEOUT).max_lifetime(None);
        let pool = pool.connect_lazy_with(options.clone());
        let checked = check(&pool, &options).await;
        if let Err(error) = checked {
            // Nobody may be left in a database that is about to be renamed or dropped.
            // A server that went silent does not take the farewell either.
            tokio::time::timeout(POOL_PATIENCE, pool.close()).await.ok();
            return Err(error);
        }
        let caller = Caller::Owner { name: "owner".into() };
        Ok(Self { pool, model: Err("no model was loaded".into()), caller })
    }

    pub fn with_model(self, model: std::result::Result<Model, String>) -> Self {
        Self { model, ..self }
    }

    /// The owner unless told otherwise: whoever has the database's address can do everything anyway.
    pub fn acting_as(self, caller: Caller) -> Self {
        Self { caller, ..self }
    }

    pub fn caller(&self) -> &Caller {
        &self.caller
    }

    /// A principal cannot write in another name.
    fn author(&self, claimed: String) -> String {
        match &self.caller {
            Caller::Owner { .. } => claimed,
            Caller::Principal { name, .. } | Caller::Peer { name, .. } => name.clone(),
        }
    }

    /// `None` when the model cannot tell: the memory is saved without it, and `reindex` catches up.
    async fn meaning(&self, draft: &Draft) -> Option<Vec<f32>> {
        let model = self.model.as_ref().ok()?;
        model.embed_memory(&draft.title, &draft.content).await.ok()
    }

    /// Creates the schema in a new, empty database.
    pub async fn init(options: &PgConnectOptions) -> Result<()> {
        let mut connection = connect(options).await?;
        let schema = schema(&mut connection).await?;
        let empty = is_empty(&mut connection).await?;
        if !matches!(schema, Schema::Absent) || !empty {
            return Err(Error::NotEmpty);
        }
        migrate(&mut connection).await
    }

    /// Brings an existing schema to this version.
    pub async fn migrate(options: &PgConnectOptions) -> Result<()> {
        let mut connection = connect(options).await?;
        match schema(&mut connection).await? {
            Schema::Absent => Err(Error::NotInitialized),
            Schema::Current => Ok(()),
            Schema::Behind => migrate(&mut connection).await,
        }
    }

    /// The project of a place; one with a remote is created on first sight.
    pub async fn resolve(&self, place: &Place) -> Result<Project> {
        let project = self.try_resolve(place).await;
        match project {
            Ok(project) => Ok(project),
            Err(error) => Err(self.refused(Event::new("resolve"), error).await),
        }
    }

    async fn try_resolve(&self, place: &Place) -> Result<Project> {
        let mut tx = self.pool.begin().await?;
        let (project, bound) = self.project_of(&mut tx, place).await?;
        self.require(&mut tx, Area::Project(project.id), Level::Read).await?;
        self.record_all(&mut tx, bound).await?;
        tx.commit().await?;
        Ok(project)
    }

    async fn record_all(&self, tx: &mut PgTransaction<'_>, events: impl IntoIterator<Item = Event>) -> Result<()> {
        for event in events {
            record(tx, &self.caller, event).await?;
        }
        Ok(())
    }

    /// Like [`resolve`], but its errors tell only about projects that the caller may read.
    async fn project_of(&self, tx: &mut PgTransaction<'_>, place: &Place) -> Result<(Project, Option<Event>)> {
        let project = resolve(tx, place).await;
        let told = match &project {
            Err(Error::ProjectAmbiguous { bound, other, .. }) => [Some(*bound), *other],
            Err(Error::ProjectUnresolved { former, .. }) => [*former, None],
            _ => [None, None],
        };
        for id in told.into_iter().flatten() {
            self.require(tx, Area::Project(id), Level::Read).await?;
        }
        project
    }

    pub async fn bind(&self, place: &Place, binding: Binding) -> Result<Project> {
        self.require_owner("bind").await?;
        let (kind, key) = match &place.remote {
            Some(remote) => ("remote", remote),
            None => ("path", &place.path),
        };
        let mut tx = self.pool.begin().await?;
        let target = match binding {
            Binding::Existing(id) => project_by_id(&mut tx, id).await?.ok_or(Error::ProjectNotFound(id))?,
            Binding::New(name) => {
                gate::check_name(&name)?;
                let project = Project { id: Uuid::new_v4(), name };
                insert_project(&mut tx, &project).await?;
                project
            }
            Binding::Remote => {
                let remote = place.remote.as_deref();
                let remote = remote.ok_or_else(|| {
                    Error::invalid("remote", "there is no `origin` that means the same repository on every host")
                })?;
                let project = project::of_remote(remote);
                insert_project(&mut tx, &project).await?;
                project
            }
        };
        insert_alias(&mut tx, kind, key, target.id).await?;
        // Waits for the saves that are using the binding, then sees what they saved.
        let bound = sqlx::query_scalar::<_, Uuid>(
            "SELECT project_id FROM project_alias WHERE kind = $1 AND key = $2 FOR UPDATE",
        )
        .bind(kind)
        .bind(key)
        .fetch_one(&mut *tx)
        .await?;
        if place.remote.is_some() {
            // The remote decides from now on. The project the path led to keeps its memories and its id.
            sqlx::query("DELETE FROM project_alias WHERE kind = 'path' AND key = $1")
                .bind(&place.path)
                .execute(&mut *tx)
                .await?;
            remember_checkout(&mut tx, &place.path, key).await?;
        }
        if bound != target.id {
            // One at a time: two rebindings must not each count on the other's binding.
            sqlx::query("SELECT 1 FROM project WHERE id = $1 FOR NO KEY UPDATE").bind(bound).execute(&mut *tx).await?;
            let only_way = is_only_way(&mut tx, kind, key, bound).await?;
            if only_way {
                return Err(Error::ProjectBound { key: key.clone(), project: bound });
            }
            sqlx::query("UPDATE project_alias SET project_id = $3 WHERE kind = $1 AND key = $2")
                .bind(kind)
                .bind(key)
                .bind(target.id)
                .execute(&mut *tx)
                .await?;
        }
        record(&mut tx, &self.caller, bound_event(kind, key, target.id)).await?;
        tx.commit().await?;
        Ok(target)
    }

    /// Saves for the project of the place; a global memory belongs to none.
    pub async fn save(&self, place: &Place, scope: &Scope, draft: &Draft) -> Result<Saved> {
        let saved = self.try_save(place, scope, draft).await;
        match saved {
            Ok(saved) => Ok(saved),
            Err(error) => Err(self.refused(Event::new("save"), error).await),
        }
    }

    async fn try_save(&self, place: &Place, scope: &Scope, draft: &Draft) -> Result<Saved> {
        let draft = Draft { author: self.author(draft.author.clone()), ..draft.clone() };
        gate::check_scope(scope)?;
        gate::check(&draft)?;
        let meaning = self.meaning(&draft).await;
        let saved = Saved { id: Uuid::now_v7(), revision: Uuid::now_v7() };
        let mut tx = self.pool.begin().await?;
        // In this transaction, so that the project cannot be bound elsewhere before the memory is in it.
        let (project, bound) = match scope {
            Scope::Global => (None, None),
            Scope::Project | Scope::Branch(_) | Scope::Session(_) => {
                let (project, bound) = self.project_of(&mut tx, place).await?;
                (Some(project.id), bound)
            }
        };
        self.require(&mut tx, Area::of_memory(project), Level::Write).await?;
        let (scope, scope_key) = scope.columns();
        let home = Home { memory: saved.id, project, scope: scope.into(), scope_key: scope_key.map(str::to_owned) };
        require_free_topic(&mut tx, &home, draft.topic_key.as_deref()).await?;
        insert_memory(&mut tx, &home, Utc::now()).await?;
        let new = New { id: saved.revision, parents: &[], created_at: Utc::now(), meaning };
        let digest = insert_revision(&mut tx, new, &home, &draft).await?;
        let saving = Event { digest: Some(digest), ..home.event("save", saved.revision) };
        self.record_all(&mut tx, bound.into_iter().chain([saving])).await?;
        tx.commit().await?;
        Ok(saved)
    }

    pub async fn get(&self, id: Uuid) -> Result<Memory> {
        let memory = self.try_get(id).await;
        match memory {
            Ok(memory) => Ok(memory),
            Err(error) => Err(self.refused(Event { memory: Some(id), ..Event::new("get") }, error).await),
        }
    }

    async fn try_get(&self, id: Uuid) -> Result<Memory> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query_as::<_, (Option<Uuid>, String, Option<String>, bool)>(
            "SELECT project_id, scope, scope_key, forgotten_at IS NOT NULL FROM memory WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let (project_id, scope, scope_key, forgotten) = row.ok_or(Error::NotFound(id))?;
        self.require(&mut tx, Area::of_memory(project_id), Level::Read).await?;
        if forgotten {
            return Err(Error::Forgotten(id));
        }
        let rows = sqlx::query_as::<_, RevisionRow>(
            "SELECT r.id, ARRAY(SELECT p.parent_id FROM revision_parent p WHERE p.revision_id = r.id \
             ORDER BY p.parent_id) AS parents, r.type AS kind, r.title, r.content, r.topic_key, r.pinned, \
             r.review_at, r.expires_at, r.source, r.author, r.created_at \
             FROM memory_head h JOIN revision r ON r.id = h.revision_id WHERE h.memory_id = $1 ORDER BY r.id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        // A memory is stored together with its first revision, so it was forgotten since the statement above.
        if rows.is_empty() {
            return Err(Error::Forgotten(id));
        }
        let current: Vec<Revision> = rows.into_iter().map(Revision::from).collect();
        Ok(Memory { id, project_id, scope, scope_key, conflict: current.len() > 1, current })
    }

    /// Whether the database answers.
    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// Every revision without its text, the oldest first.
    pub async fn history(&self, id: Uuid) -> Result<Vec<Step>> {
        let current: Vec<Uuid> = self.get(id).await?.current.iter().map(|revision| revision.revision).collect();
        let rows = sqlx::query_as::<_, (Uuid, String, String, DateTime<Utc>)>(
            "SELECT id, title, author, created_at FROM revision WHERE memory_id = $1 ORDER BY created_at, id",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        let links = sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT p.revision_id, p.parent_id FROM revision_parent p JOIN revision r ON r.id = p.revision_id \
             WHERE r.memory_id = $1",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        let parents = |id: Uuid| links.iter().filter(move |link| link.0 == id).map(|link| link.1).collect();
        let step = |(revision, title, author, created_at)| Step {
            revision,
            parents: parents(revision),
            current: current.contains(&revision),
            title,
            author,
            created_at,
        };
        Ok(rows.into_iter().map(step).collect())
    }

    /// Writes a new revision on top of the current ones, all of which the caller has read. The first one named
    /// gives the values that stay; the others are thereby settled.
    pub async fn revise(
        &self,
        id: Uuid,
        expected: &[Uuid],
        changes: Changes,
        source: Source,
        author: String,
    ) -> Result<Saved> {
        let revised = self.try_revise(id, expected, changes, source, self.author(author)).await;
        match revised {
            Ok(saved) => Ok(saved),
            Err(error) => Err(self.refused(Event { memory: Some(id), ..Event::new("revise") }, error).await),
        }
    }

    async fn try_revise(
        &self,
        id: Uuid,
        expected: &[Uuid],
        changes: Changes,
        source: Source,
        author: String,
    ) -> Result<Saved> {
        let mut tx = self.pool.begin().await?;
        self.lock_current(&mut tx, id, expected).await?;
        let base = sqlx::query_as::<_, RevisionRow>(
            "SELECT id, '{}'::uuid[] AS parents, type AS kind, title, content, topic_key, pinned, review_at, \
             expires_at, source, author, created_at FROM revision WHERE id = $1",
        )
        .bind(expected[0])
        .fetch_one(&mut *tx)
        .await?;
        // The model takes its time, and nobody should wait for it. The revision itself never changes.
        tx.commit().await?;
        let base = Draft::from(Revision::from(base));
        let draft = changes.apply(base.clone(), source, author);
        let written_by = |draft: &Draft| Draft { source: Source::default(), author: String::new(), ..draft.clone() };
        let about = |draft: &Draft| (draft.source.file.clone(), draft.source.symbol.clone());
        if expected.len() == 1 && written_by(&draft) == written_by(&base) && about(&draft) == about(&base) {
            return Err(Error::invalid("changes", "they leave the memory as it is"));
        }
        gate::check(&draft)?;
        let meaning = self.meaning(&draft).await;
        let saved = Saved { id, revision: Uuid::now_v7() };
        let mut tx = self.pool.begin().await?;
        let home = self.lock_current(&mut tx, id, expected).await?;
        // Another memory may have taken the topic while this one had expired.
        let had_expired = base.expires_at.is_some_and(|expires_at| expires_at <= Utc::now());
        if draft.topic_key != base.topic_key || had_expired {
            require_free_topic(&mut tx, &home, draft.topic_key.as_deref()).await?;
        }
        let new = New { id: saved.revision, parents: expected, created_at: Utc::now(), meaning };
        let digest = insert_revision(&mut tx, new, &home, &draft).await?;
        let previous = expected.to_vec();
        let event = Event { digest: Some(digest), previous, ..home.event("revise", saved.revision) };
        record(&mut tx, &self.caller, event).await?;
        tx.commit().await?;
        Ok(saved)
    }

    /// Erases every revision and leaves the tombstone. Forgetting twice is no error.
    pub async fn forget(&self, id: Uuid, expected: &[Uuid]) -> Result<()> {
        let forgotten = self.try_forget(id, expected).await;
        match forgotten {
            Ok(()) | Err(Error::Forgotten(_)) => Ok(()),
            Err(error) => Err(self.refused(Event { memory: Some(id), ..Event::new("forget") }, error).await),
        }
    }

    async fn try_forget(&self, id: Uuid, expected: &[Uuid]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let home = self.lock_current(&mut tx, id, expected).await?;
        erase(&mut tx, id, Utc::now()).await?;
        let previous = expected.to_vec();
        let event = Event { memory: Some(id), project: home.project, previous, ..Event::new("forget") };
        record(&mut tx, &self.caller, event).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Locks the memory until the transaction ends and checks that the caller may change it and has read
    /// every current revision.
    async fn lock_current(&self, tx: &mut PgTransaction<'_>, id: Uuid, expected: &[Uuid]) -> Result<Home> {
        let row = sqlx::query_as::<_, (Option<Uuid>, String, Option<String>, bool)>(
            "SELECT project_id, scope, scope_key, forgotten_at IS NOT NULL FROM memory WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        let (project, scope, scope_key, forgotten) = row.ok_or(Error::NotFound(id))?;
        self.require(tx, Area::of_memory(project), Level::Write).await?;
        if forgotten {
            return Err(Error::Forgotten(id));
        }
        let current = sqlx::query_scalar::<_, Uuid>(
            "SELECT revision_id FROM memory_head WHERE memory_id = $1 ORDER BY revision_id",
        )
        .bind(id)
        .fetch_all(&mut **tx)
        .await?;
        let read_all = expected.len() == current.len() && current.iter().all(|id| expected.contains(id));
        if !read_all {
            return Err(Error::RevisionConflict { expected: expected.to_vec(), current });
        }
        Ok(Home { memory: id, project, scope, scope_key })
    }
}

fn bound_event(kind: &str, key: &str, project: Uuid) -> Event {
    Event { subject: Some(format!("{kind} {key}")), project: Some(project), ..Event::new("bind") }
}

impl Home {
    fn event(&self, action: &'static str, revision: Uuid) -> Event {
        Event { project: self.project, memory: Some(self.memory), revision: Some(revision), ..Event::new(action) }
    }
}

struct New<'a> {
    id: Uuid,
    parents: &'a [Uuid],
    created_at: DateTime<Utc>,
    meaning: Option<Vec<f32>>,
}

/// The new revision becomes current in place of its parents. Returns the digest for the audit.
async fn insert_revision(tx: &mut PgTransaction<'_>, new: New<'_>, home: &Home, draft: &Draft) -> Result<String> {
    let New { id, parents, created_at, meaning } = new;
    let (salt, created_at) = (Uuid::new_v4(), created_at.trunc_subsecs(6));
    let draft = &draft.clone().rounded();
    let title = words::plain(&draft.title);
    let about = [&draft.topic_key, &draft.source.file, &draft.source.symbol];
    let about = words::plain(&about.into_iter().flatten().map(String::as_str).collect::<Vec<_>>().join(" "));
    let content = words::plain(&draft.content);
    sqlx::query(
        "INSERT INTO revision (id, memory_id, type, title, content, topic_key, pinned, review_at, expires_at, \
         source, author, words, stems, salt, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, \
         concat_ws(' ', $12::text, $13::text, $14::text), setweight(to_tsvector('english', $12), 'A') \
         || setweight(to_tsvector('english', $13), 'B') || setweight(to_tsvector('english', $14), 'C'), $15, $16)",
    )
    .bind(id)
    .bind(home.memory)
    .bind(&draft.kind)
    .bind(&draft.title)
    .bind(&draft.content)
    .bind(&draft.topic_key)
    .bind(draft.pinned)
    .bind(draft.review_at)
    .bind(draft.expires_at)
    .bind(Json(&draft.source))
    .bind(&draft.author)
    .bind(title)
    .bind(about)
    .bind(content)
    .bind(salt)
    .bind(created_at)
    .execute(&mut **tx)
    .await?;
    if let Some(meaning) = meaning {
        search::insert_meaning(tx, id, meaning).await?;
    }
    sqlx::query("INSERT INTO revision_parent (revision_id, parent_id) SELECT $1, unnest($2::uuid[])")
        .bind(id)
        .bind(parents)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM memory_head WHERE memory_id = $1 AND revision_id = ANY($2)")
        .bind(home.memory)
        .bind(parents)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO memory_head (memory_id, revision_id) VALUES ($1, $2)")
        .bind(home.memory)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(digest(salt, id, home, draft, created_at))
}

async fn insert_memory(tx: &mut PgTransaction<'_>, home: &Home, created_at: DateTime<Utc>) -> Result<()> {
    sqlx::query("INSERT INTO memory (id, project_id, scope, scope_key, created_at) VALUES ($1, $2, $3, $4, $5)")
        .bind(home.memory)
        .bind(home.project)
        .bind(&home.scope)
        .bind(&home.scope_key)
        .bind(created_at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// One topic, one memory: an agent that has forgotten its note would write it again. The lock is for two saves at the
/// same moment; two hosts can still give a topic two memories.
async fn require_free_topic(tx: &mut PgTransaction<'_>, home: &Home, topic: Option<&str>) -> Result<()> {
    let Some(topic) = topic else { return Ok(()) };
    let key = format!("{:?}", (home.project, &home.scope, &home.scope_key, topic));
    let key = Sha256::digest(key).first_chunk().copied().map(i64::from_be_bytes);
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(key).execute(&mut **tx).await?;
    let holders = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT m.id, r.id FROM memory m JOIN memory_head h ON h.memory_id = m.id JOIN revision r ON r.id = h.revision_id \
         WHERE m.project_id IS NOT DISTINCT FROM $1 AND m.scope = $2 AND m.scope_key IS NOT DISTINCT FROM $3 \
         AND m.id <> $4 AND r.topic_key = $5 AND (r.expires_at IS NULL OR r.expires_at > now()) ORDER BY m.id, r.id",
    )
    .bind(home.project)
    .bind(&home.scope)
    .bind(&home.scope_key)
    .bind(home.memory)
    .bind(topic)
    .fetch_all(&mut **tx)
    .await?;
    let Some((id, _)) = holders.first().copied() else { return Ok(()) };
    let current = holders.into_iter().filter(|holder| holder.0 == id).map(|holder| holder.1).collect();
    Err(Error::TopicTaken { topic: topic.into(), id, current })
}

/// Leaves the tombstone. What waits in the quarantine about this memory goes too, and what was refused is settled.
async fn erase(tx: &mut PgTransaction<'_>, memory: Uuid, at: DateTime<Utc>) -> Result<()> {
    sqlx::query("DELETE FROM revision WHERE memory_id = $1").bind(memory).execute(&mut **tx).await?;
    sqlx::query("UPDATE quarantine SET record = NULL WHERE memory_id = $1").bind(memory).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM peer_refusal WHERE memory_id = $1").bind(memory).execute(&mut **tx).await?;
    sqlx::query("UPDATE memory SET forgotten_at = $2 WHERE id = $1").bind(memory).bind(at).execute(&mut **tx).await?;
    Ok(())
}

/// The binding stays as it is until the transaction ends. A project seen for the first time comes with the event for
/// the log, which must be locked last.
async fn resolve(tx: &mut PgTransaction<'_>, place: &Place) -> Result<(Project, Option<Event>)> {
    let by_remote = match &place.remote {
        Some(remote) => by_alias(tx, "remote", remote).await?,
        None => None,
    };
    let known = match &place.remote {
        Some(remote) => is_known_checkout(tx, &place.path, remote).await?,
        None => false,
    };
    let by_path = match by_alias(tx, "path", &place.path).await? {
        None if place.remote.is_some() && !known => by_former_remote(tx, place).await?,
        bound => bound,
    };
    match (&place.remote, by_remote, by_path) {
        // The same repository under a new address, or another one in its place: only the user knows.
        (Some(remote), by_remote, Some(bound)) if by_remote.as_ref() != Some(&bound) => {
            let other = by_remote.map(|project| project.id);
            let other_holds = match other {
                Some(other) => is_only_way(tx, "remote", remote, other).await?,
                None => false,
            };
            let (path, remote) = (place.path.clone(), remote.clone());
            Err(Error::ProjectAmbiguous { path, bound: bound.id, remote, other, other_holds })
        }
        (Some(remote), Some(project), _) => {
            if !known {
                remember_checkout(tx, &place.path, remote).await?;
            }
            Ok((project, None))
        }
        (_, _, Some(project)) | (None, Some(project), _) => Ok((project, None)),
        (Some(remote), None, None) => {
            let project = project::of_remote(remote);
            insert_project(tx, &project).await?;
            let is_new = insert_alias(tx, "remote", remote, project.id).await?;
            // Another process may have bound the remote first: its answer stands.
            let project = by_alias(tx, "remote", remote).await?.unwrap_or(project);
            remember_checkout(tx, &place.path, remote).await?;
            let bound = is_new.then(|| bound_event("remote", remote, project.id));
            Ok((project, bound))
        }
        (None, None, None) => {
            let former = by_former_remote(tx, place).await?.map(|project| project.id);
            Err(Error::ProjectUnresolved { path: place.path.clone(), former })
        }
    }
}

/// The project this path led to under its former remote, if that one holds memories to miss.
async fn by_former_remote(tx: &mut PgTransaction<'_>, place: &Place) -> Result<Option<Project>> {
    let former = sqlx::query_scalar::<_, Uuid>(
        "SELECT a.project_id FROM checkout c JOIN project_alias a ON a.kind = 'remote' AND a.key = c.remote \
         WHERE c.path = $1 AND c.remote IS DISTINCT FROM $2 ORDER BY c.first_seen DESC, c.remote LIMIT 1",
    )
    .bind(&place.path)
    // A concurrent `bind` may have just recorded the present one.
    .bind(&place.remote)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(former) = former else { return Ok(None) };
    let holds = holds_memories(tx, former).await?;
    if holds { project_by_id(tx, former).await } else { Ok(None) }
}

async fn is_known_checkout(tx: &mut PgTransaction<'_>, path: &str, remote: &str) -> Result<bool> {
    let known = sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM checkout WHERE path = $1 AND remote = $2)")
        .bind(path)
        .bind(remote)
        .fetch_one(&mut **tx)
        .await?;
    Ok(known)
}

/// Call it after the aliases are locked: another order deadlocks with a concurrent `bind`.
async fn remember_checkout(tx: &mut PgTransaction<'_>, path: &str, remote: &str) -> Result<()> {
    sqlx::query("INSERT INTO checkout (path, remote) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(path)
        .bind(remote)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn holds_memories(tx: &mut PgTransaction<'_>, project: Uuid) -> Result<bool> {
    let holds = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM memory WHERE project_id = $1 AND forgotten_at IS NULL)",
    )
    .bind(project)
    .fetch_one(&mut **tx)
    .await?;
    Ok(holds)
}

/// Whether the project's memories would be out of sight without this binding.
async fn is_only_way(tx: &mut PgTransaction<'_>, kind: &str, key: &str, project: Uuid) -> Result<bool> {
    let used = holds_memories(tx, project).await?;
    let others = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM project_alias WHERE project_id = $1 AND NOT (kind = $2 AND key = $3))",
    )
    .bind(project)
    .bind(kind)
    .bind(key)
    .fetch_one(&mut **tx)
    .await?;
    Ok(used && !others)
}

async fn by_alias(tx: &mut PgTransaction<'_>, kind: &str, key: &str) -> Result<Option<Project>> {
    let id =
        sqlx::query_scalar::<_, Uuid>("SELECT project_id FROM project_alias WHERE kind = $1 AND key = $2 FOR SHARE")
            .bind(kind)
            .bind(key)
            .fetch_optional(&mut **tx)
            .await?;
    match id {
        Some(id) => project_by_id(tx, id).await,
        None => Ok(None),
    }
}

async fn project_by_id(tx: &mut PgTransaction<'_>, id: Uuid) -> Result<Option<Project>> {
    let name = sqlx::query_scalar::<_, String>("SELECT name FROM project WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(name.map(|name| Project { id, name }))
}

/// Whether it is new.
async fn insert_project(tx: &mut PgTransaction<'_>, project: &Project) -> Result<bool> {
    let inserted = sqlx::query("INSERT INTO project (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING")
        .bind(project.id)
        .bind(&project.name)
        .execute(&mut **tx)
        .await?;
    Ok(inserted.rows_affected() > 0)
}

/// Whether it was not bound yet.
async fn insert_alias(tx: &mut PgTransaction<'_>, kind: &str, key: &str, project: Uuid) -> Result<bool> {
    let inserted =
        sqlx::query("INSERT INTO project_alias (kind, key, project_id) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(kind)
            .bind(key)
            .bind(project)
            .execute(&mut **tx)
            .await?;
    Ok(inserted.rows_affected() > 0)
}

/// Whether the database has this version's schema. Leaves its connection in the pool.
async fn check(pool: &PgPool, options: &PgConnectOptions) -> Result<()> {
    let greeted = tokio::time::timeout(POOL_PATIENCE, async {
        let mut connection = pool.acquire().await?;
        let version = version(&mut connection).await?;
        Ok::<_, sqlx::Error>((connection, version))
    })
    .await;
    let mut connection = match greeted {
        Ok(Ok((connection, version))) => {
            only_pgrust(version)?;
            connection
        }
        Ok(Err(_)) | Err(_) => {
            connect(options).await?.close().await?;
            pool.acquire().await?
        }
    };
    let schema = schema(&mut connection).await;
    // Dropped, it would come back a moment later, and the first statement would open another one.
    connection.return_to_pool().await;
    match schema? {
        Schema::Current => Ok(()),
        Schema::Absent => Err(Error::NotInitialized),
        Schema::Behind => Err(Error::SchemaOutdated),
    }
}

async fn version(connection: &mut PgConnection) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT version()").fetch_one(connection).await
}

fn only_pgrust(version: String) -> Result<()> {
    if version.contains("pgrust") { Ok(()) } else { Err(Error::WrongServer(version)) }
}

async fn connect(options: &PgConnectOptions) -> Result<PgConnection> {
    let answer = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut connection = PgConnection::connect_with(options).await?;
        let version = version(&mut connection).await?;
        Ok::<_, sqlx::Error>((connection, version))
    })
    .await
    .map_err(|_| Error::DatabaseUnavailable(format!("no answer in {} seconds", CONNECT_TIMEOUT.as_secs())))?;
    let (connection, version) = match answer {
        Ok(answer) => answer,
        Err(error) if error.as_database_error().and_then(|error| error.code()).is_some_and(|code| code == "3D000") => {
            return Err(Box::pin(databases::missing(options)).await);
        }
        Err(error) => return Err(Error::DatabaseUnavailable(error.to_string())),
    };
    only_pgrust(version)?;
    Ok(connection)
}

enum Schema {
    Absent,
    Behind,
    Current,
}

async fn schema(connection: &mut PgConnection) -> Result<Schema> {
    let present = sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut *connection)
        .await?;
    if !present {
        return Ok(Schema::Absent);
    }
    let applied = sqlx::query_as::<_, (i64, Vec<u8>, bool)>(
        "SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut *connection)
    .await?;
    for (version, checksum, success) in &applied {
        let known = MIGRATOR.iter().find(|migration| migration.version == *version);
        match known {
            None => return Err(Error::SchemaMismatch(format!("migration {version} is from a newer version"))),
            Some(_) if !success => return Err(Error::SchemaMismatch(format!("migration {version} did not finish"))),
            Some(known) if known.checksum.as_ref() != checksum.as_slice() => {
                return Err(Error::SchemaMismatch(format!("migration {version} differs from this version's")));
            }
            Some(_) => {}
        }
    }
    Ok(if applied.len() == MIGRATOR.iter().count() { Schema::Current } else { Schema::Behind })
}

async fn is_empty(connection: &mut PgConnection) -> Result<bool> {
    let occupied = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname NOT IN ('pg_catalog', 'pg_toast', 'information_schema'))",
    )
    .fetch_one(connection)
    .await?;
    Ok(!occupied)
}

async fn migrate(connection: &mut PgConnection) -> Result<()> {
    MIGRATOR.run(connection).await.map_err(|error| Error::SchemaMismatch(error.to_string()))
}

#[derive(sqlx::FromRow)]
struct RevisionRow {
    id: Uuid,
    parents: Vec<Uuid>,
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
}

impl From<RevisionRow> for Revision {
    fn from(row: RevisionRow) -> Self {
        Self {
            revision: row.id,
            parents: row.parents,
            kind: row.kind,
            title: row.title,
            content: row.content,
            topic_key: row.topic_key,
            pinned: row.pinned,
            review_at: row.review_at,
            expires_at: row.expires_at,
            source: row.source.0,
            author: row.author,
            created_at: row.created_at,
        }
    }
}
