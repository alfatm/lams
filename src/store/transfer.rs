//! Takes the memories out as an archive, and merges an archive into those that are here.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use chrono::{DateTime, Datelike, SubsecRound, Utc};
use clap::ValueEnum;
use futures_util::TryStreamExt;
use serde::Serialize;
use sqlx::{PgConnection, PgTransaction};
use uuid::Uuid;

use super::audit::{Event, Stored, digest, select_stored};
use super::{
    Home, New, Store, bound_event, erase, insert_alias, insert_memory, insert_project, insert_revision, project_by_id,
};
use crate::archive::{Archive, MemoryRecord, ProjectRecord};
use crate::memory::{Draft, Kind, Revision, Scope};
use crate::project::Project;
use crate::{Error, Result, gate};

/// What an import did. Whatever is not counted as unchanged and not listed as refused is here now.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Imported {
    pub projects: usize,
    pub memories: usize,
    pub revisions: usize,
    /// Forgotten elsewhere, so forgotten here too.
    pub forgotten: usize,
    pub unchanged: usize,
    /// Wait for the owner's decision.
    pub quarantined: usize,
    /// Kept nowhere.
    pub refused: Vec<Refusal>,
    /// Remotes that lead to another project here than there.
    pub elsewhere: Vec<Elsewhere>,
    /// No directory leads to them until one is bound.
    pub unbound: Vec<Project>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Refusal {
    /// The memory or the project.
    pub id: Uuid,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Elsewhere {
    pub remote: String,
    pub there: Uuid,
    pub here: Uuid,
}

pub(super) enum Merged {
    Added {
        is_new: bool,
        revisions: usize,
    },
    Forgotten,
    Unchanged,
    Quarantined,
    /// It builds on revisions that are neither here nor in the record.
    Gap,
    Refused(Error),
}

/// Who vouches for the wording of a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Judge {
    Gate,
    Owner,
}

impl Store {
    pub async fn export(&self) -> Result<Archive> {
        self.require_owner("export").await?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await?;
        let projects = project_records(&mut tx).await?;
        type Row = (Uuid, Option<Uuid>, String, Option<String>, DateTime<Utc>, Option<DateTime<Utc>>);
        let rows =
            sqlx::query_as::<_, Row>("SELECT id, project_id, scope, scope_key, created_at, forgotten_at FROM memory")
                .fetch_all(&mut *tx)
                .await?;
        let mut memories = BTreeMap::new();
        for (id, project_id, scope, scope_key, created_at, forgotten_at) in rows {
            let revisions = Vec::new();
            memories.insert(id, MemoryRecord { id, project_id, scope, scope_key, created_at, forgotten_at, revisions });
        }
        let mut parents: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        let mut rows =
            sqlx::query_as::<_, (Uuid, Uuid)>("SELECT revision_id, parent_id FROM revision_parent").fetch(&mut *tx);
        while let Some((revision, parent)) = rows.try_next().await? {
            parents.entry(revision).or_default().push(parent);
        }
        drop(rows);
        let mut rows = sqlx::query_as::<_, Stored>(select_stored!("")).fetch(&mut *tx);
        while let Some(stored) = rows.try_next().await? {
            let (memory, parents) = (stored.memory_id, parents.remove(&stored.id).unwrap_or_default());
            if let Some(memory) = memories.get_mut(&memory) {
                memory.revisions.push(stored.into_revision(parents));
            }
        }
        drop(rows);
        memories.values_mut().for_each(|memory| memory.revisions.sort_by_key(|revision| revision.revision));
        Ok(Archive { projects, memories: memories.into_values().collect() })
    }

    /// Adds what is not here yet; all of it or, after an error, nothing. Doing it again changes nothing.
    /// A trial tells what would happen and leaves everything as it was.
    pub async fn import(&self, archive: &Archive, trial: bool) -> Result<Imported> {
        self.require_owner("import").await?;
        let mut tx = self.pool.begin().await?;
        one_merge_at_a_time(&mut tx).await?;
        let mut done = Imported::default();
        // Written at the end: the log must be locked last.
        let mut events = Vec::new();
        for project in &archive.projects {
            merge_project(&mut tx, project, &mut done, &mut events).await?;
        }
        // Two imports lock the memories in the same order.
        let mut memories: Vec<&MemoryRecord> = archive.memories.iter().collect();
        memories.sort_by_key(|memory| memory.id);
        for memory in memories {
            let merged = merge(&mut tx, memory, "import", Judge::Gate, &mut events).await?;
            match merged {
                Merged::Added { is_new, revisions } => {
                    done.memories += usize::from(is_new);
                    done.revisions += revisions;
                }
                Merged::Forgotten => done.forgotten += 1,
                Merged::Unchanged => done.unchanged += 1,
                Merged::Quarantined => done.quarantined += 1,
                Merged::Gap => done.refuse(memory.id, &gap()),
                Merged::Refused(error) => done.refuse(memory.id, &error),
            }
        }
        if trial {
            tx.rollback().await?;
            return Ok(done);
        }
        self.record_all(&mut tx, events).await?;
        tx.commit().await?;
        Ok(done)
    }
}

impl Imported {
    fn refuse(&mut self, id: Uuid, error: &Error) {
        self.refused.push(Refusal { id, code: error.code(), message: error.to_string() });
    }
}

/// With the remotes that lead to them.
pub(super) async fn project_records(connection: &mut PgConnection) -> Result<Vec<ProjectRecord>> {
    let rows = sqlx::query_as::<_, (Uuid, String, Option<String>)>(
        "SELECT p.id, p.name, a.key FROM project p \
         LEFT JOIN project_alias a ON a.project_id = p.id AND a.kind = 'remote'",
    )
    .fetch_all(connection)
    .await?;
    let mut projects = BTreeMap::new();
    for (id, name, remote) in rows {
        let project = projects.entry(id).or_insert(ProjectRecord { id, name, remotes: Vec::new() });
        project.remotes.extend(remote);
    }
    projects.values_mut().for_each(|project| project.remotes.sort_unstable());
    Ok(projects.into_values().collect())
}

async fn merge_project(
    tx: &mut PgTransaction<'_>,
    record: &ProjectRecord,
    done: &mut Imported,
    events: &mut Vec<Event>,
) -> Result<()> {
    let sound = std::iter::once(&record.name).chain(&record.remotes).try_for_each(|text| gate::check_name(text));
    if let Err(error) = sound {
        done.refuse(record.id, &error);
        return Ok(());
    }
    let project = Project { id: record.id, name: record.name.clone() };
    let is_new = add_project(tx, &project, events).await?;
    done.projects += usize::from(is_new);
    for remote in &record.remotes {
        let is_new = insert_alias(tx, "remote", remote, project.id).await?;
        if is_new {
            events.push(bound_event("remote", remote, project.id));
        }
        let here = sqlx::query_scalar::<_, Uuid>("SELECT project_id FROM project_alias WHERE kind = $1 AND key = $2")
            .bind("remote")
            .bind(remote)
            .fetch_one(&mut **tx)
            .await?;
        if here != project.id {
            done.elsewhere.push(Elsewhere { remote: remote.clone(), there: project.id, here });
        }
    }
    let bound = sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM project_alias WHERE project_id = $1)")
        .bind(project.id)
        .fetch_one(&mut **tx)
        .await?;
    if !bound {
        done.unbound.push(project);
    }
    Ok(())
}

/// Until the transaction ends. A memory that is not here yet has no row to lock, and of two merges one may bring its
/// text and the other its tombstone.
pub(super) async fn one_merge_at_a_time(tx: &mut PgTransaction<'_>) -> Result<()> {
    const KEY: i64 = 0x6c61_6d73_6d65_7267;
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(KEY).execute(&mut **tx).await?;
    Ok(())
}

/// Whether it is new.
pub(super) async fn add_project(
    tx: &mut PgTransaction<'_>,
    project: &Project,
    events: &mut Vec<Event>,
) -> Result<bool> {
    let is_new = insert_project(tx, project).await?;
    if is_new {
        events.push(Event { project: Some(project.id), ..Event::new("project_add") });
    }
    Ok(is_new)
}

/// Adds the revisions that are not here yet. Those written apart stay side by side as a conflict; a forgotten
/// memory stays forgotten, whichever side forgot it.
pub(super) async fn merge(
    tx: &mut PgTransaction<'_>,
    record: &MemoryRecord,
    action: &'static str,
    judge: Judge,
    events: &mut Vec<Event>,
) -> Result<Merged> {
    let about = Event { project: record.project_id, memory: Some(record.id), ..Event::new(action) };
    let news = match news(tx, record).await? {
        Ok(news) => news,
        Err(error) => return Ok(refuse(error, about, events)),
    };
    let (is_new, revisions) = match news {
        News::None => return Ok(Merged::Unchanged),
        News::Gap => return Ok(Merged::Gap),
        News::Forgotten { is_new } => {
            if is_new {
                insert_memory(tx, &home(record), record.created_at).await?;
            }
            // The log keeps the ids of the edits that are lost with it.
            let previous = sqlx::query_scalar("SELECT revision_id FROM memory_head WHERE memory_id = $1")
                .bind(record.id)
                .fetch_all(&mut **tx)
                .await?;
            erase(tx, record.id, record.forgotten_at.filter(is_storable).unwrap_or_else(Utc::now)).await?;
            events.push(Event { action: "forget", previous, ..about });
            return Ok(Merged::Forgotten);
        }
        News::Revisions { is_new, revisions } => (is_new, revisions),
    };
    let drafts: Vec<Draft> = revisions.iter().map(|revision| Draft::from((*revision).clone())).collect();
    // All of them first: what goes to the quarantine must hold no secret anywhere.
    let clean = drafts.iter().try_for_each(gate::check_secrets);
    if let Err(error) = clean {
        return Ok(refuse(error, about, events));
    }
    let passed = drafts.iter().try_for_each(|draft| match judge {
        Judge::Gate => gate::check_limits(draft).and_then(|()| gate::check_wording(draft)),
        Judge::Owner => gate::check_limits(draft),
    });
    match (passed, judge) {
        (Ok(()), _) => {}
        (Err(error), Judge::Owner) => return Ok(refuse(error, about, events)),
        (Err(error), Judge::Gate) => {
            let waits = super::quarantine::put(tx, record, &revisions, &error).await?;
            return Ok(match waits {
                super::quarantine::Put::Decided => Merged::Unchanged,
                super::quarantine::Put::Waiting => Merged::Quarantined,
                super::quarantine::Put::New => {
                    events.push(Event { result: Some(error.code()), ..about });
                    Merged::Quarantined
                }
            });
        }
    }
    let home = home(record);
    if is_new {
        insert_memory(tx, &home, record.created_at).await?;
    }
    for (revision, draft) in revisions.iter().zip(&drafts) {
        let (id, parents) = (revision.revision, revision.parents.as_slice());
        let new = New { id, parents, created_at: revision.created_at, meaning: None };
        let digest = insert_revision(tx, new, &home, draft).await?;
        events.push(Event { digest: Some(digest), previous: parents.to_vec(), ..home.event(action, id) });
    }
    Ok(Merged::Added { is_new, revisions: revisions.len() })
}

pub(super) fn gap() -> Error {
    Error::invalid(
        "record",
        "it builds on a revision that is not here, because that one was refused or its history is too long to bring",
    )
}

fn refuse(error: Error, about: Event, events: &mut Vec<Event>) -> Merged {
    if matches!(error, Error::SecretFound { .. }) {
        events.push(Event { result: Some(error.code()), ..about });
    }
    Merged::Refused(error)
}

fn home(record: &MemoryRecord) -> Home {
    Home {
        memory: record.id,
        project: record.project_id,
        scope: record.scope.clone(),
        scope_key: record.scope_key.clone(),
    }
}

fn is_storable(time: &DateTime<Utc>) -> bool {
    (0..=9999).contains(&time.year())
}

/// What a record brings that is not here yet.
enum News<'a> {
    None,
    Gap,
    Forgotten {
        is_new: bool,
    },
    /// Each after its parents.
    Revisions {
        is_new: bool,
        revisions: Vec<&'a Revision>,
    },
}

/// Locks the memory. The inner error is about the record: it cannot be merged.
async fn news<'a>(tx: &mut PgTransaction<'_>, record: &'a MemoryRecord) -> Result<Result<News<'a>>> {
    let refused = |reason: &str| Ok(Err(Error::invalid("record", reason)));
    let here = sqlx::query_as::<_, (Option<Uuid>, String, Option<String>, bool)>(
        "SELECT project_id, scope, scope_key, forgotten_at IS NOT NULL FROM memory WHERE id = $1 FOR UPDATE",
    )
    .bind(record.id)
    .fetch_optional(&mut **tx)
    .await?;
    let is_new = here.is_none();
    if let Some((project, scope, scope_key, forgotten)) = here {
        if (project, &scope, &scope_key) != (record.project_id, &record.scope, &record.scope_key) {
            return refused("the memory is here already, in another project or scope");
        }
        if forgotten {
            return Ok(Ok(News::None));
        }
        // Whatever the filters say of its place by now, the text has to go.
        if record.forgotten_at.is_some() && record.revisions.is_empty() {
            return Ok(Ok(News::Forgotten { is_new }));
        }
    }
    let Some(scope) = Scope::named(&record.scope, record.scope_key.as_deref(), record.project_id) else {
        return refused("its scope, scope_key and project do not fit together");
    };
    if let Err(error) = gate::check_scope(&scope) {
        return Ok(Err(error));
    }
    let times = record.revisions.iter().flat_map(|revision| {
        [Some(revision.created_at), revision.review_at, revision.expires_at].into_iter().flatten()
    });
    let mut times = times.chain([record.created_at]).chain(record.forgotten_at);
    let storable = times.all(|time| is_storable(&time));
    if !storable {
        return refused("it has a time out of range");
    }
    if let Some(project) = record.project_id {
        let present = project_by_id(tx, project).await?;
        if present.is_none() {
            return Ok(Err(Error::ProjectNotFound(project)));
        }
    }
    match (record.forgotten_at, record.revisions.is_empty()) {
        (Some(_), true) => return Ok(Ok(News::Forgotten { is_new })),
        (Some(_), false) => return refused("it is forgotten, but has a text"),
        (None, true) => return refused("it has no revisions"),
        (None, false) => {}
    }
    if record.revisions.iter().any(|revision| Kind::from_str(&revision.kind, false).is_err()) {
        return refused("this LAMS does not know its type");
    }
    let ids: Vec<Uuid> = record.revisions.iter().map(|revision| revision.revision).collect();
    let known =
        sqlx::query_as::<_, Stored>(select_stored!("WHERE r.id = ANY($1)")).bind(&ids).fetch_all(&mut **tx).await?;
    let home = home(record);
    let known: HashMap<Uuid, (Uuid, String)> =
        known.into_iter().map(|stored| (stored.id, (stored.salt, stored.digest()))).collect();
    let links = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT revision_id, parent_id FROM revision_parent WHERE revision_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    for revision in &record.revisions {
        let Some((salt, here)) = known.get(&revision.revision) else { continue };
        let draft = Draft::from(revision.clone()).rounded();
        let there = digest(*salt, revision.revision, &home, &draft, revision.created_at.trunc_subsecs(6));
        let parents: HashSet<Uuid> =
            links.iter().filter(|link| link.0 == revision.revision).map(|link| link.1).collect();
        if there != *here || parents != revision.parents.iter().copied().collect() {
            return Ok(Err(Error::RevisionDiffers(revision.revision)));
        }
    }
    let all_here: HashSet<Uuid> = sqlx::query_scalar("SELECT id FROM revision WHERE memory_id = $1")
        .bind(record.id)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .collect();
    let named = record.revisions.iter().flat_map(|revision| &revision.parents);
    if named.into_iter().any(|parent| !all_here.contains(parent) && !ids.contains(parent)) {
        return Ok(Ok(News::Gap));
    }
    let Some(revisions) = after_parents(&record.revisions, &all_here) else {
        return refused("its history has a loop or a repetition");
    };
    Ok(Ok(if revisions.is_empty() { News::None } else { News::Revisions { is_new, revisions } }))
}

/// The revisions that are not here, each after its parents. `None` when they do not make a history.
fn after_parents<'a>(revisions: &'a [Revision], here: &HashSet<Uuid>) -> Option<Vec<&'a Revision>> {
    let is_set = |ids: &[Uuid]| ids.iter().collect::<HashSet<_>>().len() == ids.len();
    let ids: Vec<Uuid> = revisions.iter().map(|revision| revision.revision).collect();
    if !is_set(&ids) || !revisions.iter().all(|revision| is_set(&revision.parents)) {
        return None;
    }
    let new: Vec<&Revision> = revisions.iter().filter(|revision| !here.contains(&revision.revision)).collect();
    // How many parents each still waits for, and who waits for whom.
    let mut missing: HashMap<Uuid, usize> = HashMap::new();
    let mut children: HashMap<Uuid, Vec<&Revision>> = HashMap::new();
    let mut ready = VecDeque::new();
    for revision in &new {
        let absent: Vec<Uuid> = revision.parents.iter().copied().filter(|parent| !here.contains(parent)).collect();
        if absent.is_empty() {
            ready.push_back(*revision);
        }
        missing.insert(revision.revision, absent.len());
        for parent in absent {
            children.entry(parent).or_default().push(revision);
        }
    }
    let mut ordered = Vec::new();
    while let Some(next) = ready.pop_front() {
        ordered.push(next);
        for child in children.remove(&next.revision).unwrap_or_default() {
            let left = missing.entry(child.revision).or_default();
            *left -= 1;
            if *left == 0 {
                ready.push_back(child);
            }
        }
    }
    (ordered.len() == new.len()).then_some(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(id: u128, parents: &[u128]) -> Revision {
        Revision {
            revision: Uuid::from_u128(id),
            parents: parents.iter().copied().map(Uuid::from_u128).collect(),
            kind: "lesson".into(),
            title: "T".into(),
            content: "C".into(),
            topic_key: None,
            pinned: false,
            review_at: None,
            expires_at: None,
            source: crate::memory::Source::default(),
            author: "a".into(),
            created_at: DateTime::UNIX_EPOCH,
        }
    }

    fn order(revisions: &[Revision], here: &[u128]) -> Option<Vec<u128>> {
        let here = here.iter().copied().map(Uuid::from_u128).collect();
        Some(after_parents(revisions, &here)?.iter().map(|revision| revision.revision.as_u128()).collect())
    }

    #[test]
    fn a_history_comes_parents_first_or_not_at_all() {
        let history = [revision(4, &[2, 3]), revision(3, &[1]), revision(2, &[1]), revision(1, &[])];
        assert_eq!(order(&history, &[]), Some(vec![1, 3, 2, 4]));
        assert_eq!(order(&history, &[1, 2]), Some(vec![3, 4]));
        assert_eq!(order(&history, &[1, 2, 3, 4]), Some(vec![]));
        assert_eq!(order(&[revision(2, &[1])], &[1]), Some(vec![2]));
        for broken in [
            vec![revision(2, &[1])],
            vec![revision(1, &[2]), revision(2, &[1])],
            vec![revision(1, &[]), revision(1, &[])],
            vec![revision(1, &[]), revision(2, &[1, 1])],
        ] {
            assert_eq!(order(&broken, &[]), None, "{broken:?}");
        }
    }
}
