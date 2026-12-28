//! The only code that talks to the database.
//!
//! Statements stay short: pgrust refuses plans it cannot run, and which plan a statement gets changes with
//! the data. Every statement here runs in `tests/store.rs` under each planner setting.

use chrono::{DateTime, Utc};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::types::Json;
use sqlx::{Connection, PgConnection, PgTransaction};
use uuid::Uuid;

use crate::memory::{Changes, Draft, Memory, Revision, Saved, Scope, Source};
use crate::project::{self, Place, Project};
use crate::{Error, Result, gate};

static MIGRATOR: Migrator = sqlx::migrate!();

#[derive(Debug, Clone)]
pub struct Store {
    pool: PgPool,
}

/// The project a directory is bound to by hand.
#[derive(Debug, Clone)]
pub enum Binding {
    Existing(Uuid),
    New(String),
}

impl Store {
    /// Opens a database that already has this version's schema. Never creates one: an empty database
    /// where memories used to be means a wrong data volume, and filling it would hide that.
    pub async fn open(options: PgConnectOptions) -> Result<Self> {
        let mut connection = connect(&options).await?;
        match schema(&mut connection).await? {
            Schema::Current => {}
            Schema::Absent => return Err(Error::NotInitialized),
            Schema::Behind => return Err(Error::SchemaOutdated),
        }
        connection.close().await?;
        Ok(Self { pool: PgPoolOptions::new().max_connections(8).connect_lazy_with(options) })
    }

    /// Creates the schema in a new, empty database.
    pub async fn init(options: &PgConnectOptions) -> Result<()> {
        let mut connection = connect(options).await?;
        if !matches!(schema(&mut connection).await?, Schema::Absent) || !is_empty(&mut connection).await? {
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
        let mut tx = self.pool.begin().await?;
        let project = if let Some(remote) = &place.remote {
            let known = by_alias(&mut tx, "remote", remote).await?;
            match known {
                Some(project) => project,
                None => adopt_remote(&mut tx, remote, &place.path).await?,
            }
        } else {
            by_alias(&mut tx, "path", &place.path).await?.ok_or_else(|| Error::ProjectUnresolved {
                path: place.path.clone(),
                reason: "it has no `origin` remote that other hosts could reach".into(),
            })?
        };
        tx.commit().await?;
        Ok(project)
    }

    pub async fn bind(&self, place: &Place, binding: Binding) -> Result<Project> {
        let (kind, key) = match &place.remote {
            Some(remote) => ("remote", remote),
            None => ("path", &place.path),
        };
        let mut tx = self.pool.begin().await?;
        let target = match binding {
            Binding::Existing(id) => {
                let found = sqlx::query_as::<_, (Uuid, String)>("SELECT id, name FROM project WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let (id, name) = found.ok_or(Error::ProjectNotFound(id))?;
                Project { id, name }
            }
            Binding::New(name) => {
                gate::check_name(&name)?;
                let project = Project { id: Uuid::new_v4(), name };
                insert_project(&mut tx, &project).await?;
                project
            }
        };
        let bound = by_alias(&mut tx, kind, key).await?.filter(|bound| bound.id != target.id);
        if let Some(bound) = bound {
            let used = sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM memory WHERE project_id = $1)")
                .bind(bound.id)
                .fetch_one(&mut *tx)
                .await?;
            if used {
                return Err(Error::ProjectBound { key: key.clone(), project: bound.id });
            }
        }
        sqlx::query(
            "INSERT INTO project_alias (kind, key, project_id) VALUES ($1, $2, $3) \
             ON CONFLICT (kind, key) DO UPDATE SET project_id = excluded.project_id",
        )
        .bind(kind)
        .bind(key)
        .bind(target.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(target)
    }

    pub async fn save(&self, scope: &Scope, draft: &Draft) -> Result<Saved> {
        gate::check_scope(scope)?;
        gate::check(draft)?;
        let saved = Saved { id: Uuid::now_v7(), revision: Uuid::now_v7() };
        let (scope, project, scope_key) = scope.columns();
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO memory (id, project_id, scope, scope_key) VALUES ($1, $2, $3, $4)")
            .bind(saved.id)
            .bind(project)
            .bind(scope)
            .bind(scope_key)
            .execute(&mut *tx)
            .await
            .map_err(|error| match (project, &error) {
                (Some(id), sqlx::Error::Database(cause)) if cause.is_foreign_key_violation() => {
                    Error::ProjectNotFound(id)
                }
                _ => error.into(),
            })?;
        insert_revision(&mut tx, saved, draft).await?;
        tx.commit().await?;
        Ok(saved)
    }

    pub async fn get(&self, id: Uuid) -> Result<Memory> {
        let row = sqlx::query_as::<_, (Option<Uuid>, String, Option<String>)>(
            "SELECT project_id, scope, scope_key FROM memory WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let (project_id, scope, scope_key) = row.ok_or(Error::NotFound(id))?;
        let rows = sqlx::query_as::<_, RevisionRow>(
            "SELECT r.id, ARRAY(SELECT p.parent_id FROM revision_parent p WHERE p.revision_id = r.id \
             ORDER BY p.parent_id) AS parents, r.type AS kind, r.title, r.content, r.topic_key, r.pinned, \
             r.review_at, r.expires_at, r.source, r.author, r.created_at \
             FROM memory_head h JOIN revision r ON r.id = h.revision_id WHERE h.memory_id = $1 ORDER BY r.id",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        // A living memory always has a current revision.
        if rows.is_empty() {
            return Err(Error::Forgotten(id));
        }
        let current: Vec<Revision> = rows.into_iter().map(Revision::from).collect();
        Ok(Memory { id, project_id, scope, scope_key, conflict: current.len() > 1, current })
    }

    /// Writes a new revision on top of the one the caller has read.
    pub async fn revise(
        &self,
        id: Uuid,
        expected: Uuid,
        changes: Changes,
        source: Source,
        author: String,
    ) -> Result<Saved> {
        let mut tx = self.pool.begin().await?;
        expect_current(&mut tx, id, expected).await?;
        let base = sqlx::query_as::<_, RevisionRow>(
            "SELECT id, '{}'::uuid[] AS parents, type AS kind, title, content, topic_key, pinned, review_at, \
             expires_at, source, author, created_at FROM revision WHERE id = $1",
        )
        .bind(expected)
        .fetch_one(&mut *tx)
        .await?;
        let base = Draft::from(base);
        let draft = changes.apply(base.clone(), source, author);
        let same = Draft { source: base.source.clone(), author: base.author.clone(), ..draft.clone() };
        if same == base {
            return Err(Error::invalid("changes", "they leave the memory as it is"));
        }
        gate::check(&draft)?;
        let saved = Saved { id, revision: Uuid::now_v7() };
        sqlx::query("DELETE FROM memory_head WHERE memory_id = $1 AND revision_id = $2")
            .bind(id)
            .bind(expected)
            .execute(&mut *tx)
            .await?;
        insert_revision(&mut tx, saved, &draft).await?;
        sqlx::query("INSERT INTO revision_parent (revision_id, parent_id) VALUES ($1, $2)")
            .bind(saved.revision)
            .bind(expected)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(saved)
    }

    /// Erases every revision and leaves the tombstone. Forgetting twice is no error.
    pub async fn forget(&self, id: Uuid, expected: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        match expect_current(&mut tx, id, expected).await {
            Err(Error::Forgotten(_)) => return Ok(()),
            other => other?,
        }
        sqlx::query("DELETE FROM revision WHERE memory_id = $1").bind(id).execute(&mut *tx).await?;
        sqlx::query("UPDATE memory SET forgotten_at = now() WHERE id = $1").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Locks the memory until the transaction ends and checks that the caller has read its only current revision.
async fn expect_current(tx: &mut PgTransaction<'_>, id: Uuid, expected: Uuid) -> Result<()> {
    let forgotten =
        sqlx::query_scalar::<_, bool>("SELECT forgotten_at IS NOT NULL FROM memory WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::NotFound(id))?;
    if forgotten {
        return Err(Error::Forgotten(id));
    }
    let current =
        sqlx::query_scalar::<_, Uuid>("SELECT revision_id FROM memory_head WHERE memory_id = $1 ORDER BY revision_id")
            .bind(id)
            .fetch_all(&mut **tx)
            .await?;
    if current != [expected] {
        return Err(Error::RevisionConflict { expected, current });
    }
    Ok(())
}

async fn insert_revision(tx: &mut PgTransaction<'_>, saved: Saved, draft: &Draft) -> Result<()> {
    sqlx::query(
        "INSERT INTO revision (id, memory_id, type, title, content, topic_key, pinned, review_at, expires_at, \
         source, author) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(saved.revision)
    .bind(saved.id)
    .bind(&draft.kind)
    .bind(&draft.title)
    .bind(&draft.content)
    .bind(&draft.topic_key)
    .bind(draft.pinned)
    .bind(draft.review_at)
    .bind(draft.expires_at)
    .bind(Json(&draft.source))
    .bind(&draft.author)
    .execute(&mut **tx)
    .await?;
    sqlx::query("INSERT INTO memory_head (memory_id, revision_id) VALUES ($1, $2)")
        .bind(saved.id)
        .bind(saved.revision)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn by_alias(tx: &mut PgTransaction<'_>, kind: &str, key: &str) -> Result<Option<Project>> {
    let row = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT p.id, p.name FROM project_alias a JOIN project p ON p.id = a.project_id \
         WHERE a.kind = $1 AND a.key = $2",
    )
    .bind(kind)
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|(id, name)| Project { id, name }))
}

async fn insert_project(tx: &mut PgTransaction<'_>, project: &Project) -> Result<()> {
    sqlx::query("INSERT INTO project (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING")
        .bind(project.id)
        .bind(&project.name)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A remote seen for the first time. A repository bound by its path before it had a remote keeps its project.
async fn adopt_remote(tx: &mut PgTransaction<'_>, remote: &str, path: &str) -> Result<Project> {
    let bound = by_alias(tx, "path", path).await?;
    let project = match bound {
        Some(project) => project,
        None => {
            let project = project::of_remote(remote);
            insert_project(tx, &project).await?;
            project
        }
    };
    sqlx::query("INSERT INTO project_alias (kind, key, project_id) VALUES ('remote', $1, $2) ON CONFLICT DO NOTHING")
        .bind(remote)
        .bind(project.id)
        .execute(&mut **tx)
        .await?;
    // Another process may have recorded the remote first: its answer stands.
    Ok(by_alias(tx, "remote", remote).await?.unwrap_or(project))
}

async fn connect(options: &PgConnectOptions) -> Result<PgConnection> {
    let mut connection =
        PgConnection::connect_with(options).await.map_err(|error| Error::DatabaseUnavailable(error.to_string()))?;
    let version = sqlx::query_scalar::<_, String>("SELECT version()").fetch_one(&mut connection).await?;
    if !version.contains("pgrust") {
        return Err(Error::WrongServer(version));
    }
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
        "SELECT EXISTS (SELECT 1 FROM pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema'))",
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

impl From<RevisionRow> for Draft {
    fn from(row: RevisionRow) -> Self {
        Self {
            kind: row.kind,
            title: row.title,
            content: row.content,
            topic_key: row.topic_key,
            pinned: row.pinned,
            review_at: row.review_at,
            expires_at: row.expires_at,
            source: row.source.0,
            author: row.author,
        }
    }
}
