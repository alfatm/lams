//! What two hosts exchange, and how far each has read the other's log.
//!
//! The log is the audit: an entry is written with the change it tells about, in the order of the commits. A page
//! holds what the memories of the next entries look like now, and taking it moves the cursor in the same transaction,
//! so a page is taken whole or not at all, and taking it twice changes nothing.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgTransaction;
use uuid::Uuid;

use super::audit::{Event, Stored, record, select_stored};
use super::transfer::{Judge, Merged, add_project, gap, merge, one_merge_at_a_time};
use super::{Store, project_by_id};
use crate::access::{Area, Caller, Level, new_token, token_hash};
use crate::archive::MemoryRecord;
use crate::project::Project;
use crate::{Error, Result, gate};

/// Entries of the log in one page. With the largest texts that is some megabytes.
const PAGE: i64 = 100;

/// What the whole histories of one page may weigh, so that it is merged long before the other side stops waiting. Every
/// revision counts a little extra, because writing it takes time however short it is.
const HISTORIES_MAX: i64 = 8 * 1024 * 1024;
const REVISION_EXTRA: i64 = 8 * 1024;

const CODE_VALID: TimeDelta = TimeDelta::minutes(10);

/// A place in the log of a host. The hash tells whether the log still is the one that was read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Cursor {
    pub seq: i64,
    pub hash: String,
}

/// A field that is not known here means a newer LAMS, and dropping it would lose something: so it is an error.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub area: Area,
    /// None for the global memories.
    pub project: Option<Project>,
    pub after: Cursor,
    pub until: Cursor,
    /// Changes that come after this page.
    pub left: i64,
    /// Memories that come with their whole history, as far as it can be sent at once, and not only with what is new.
    pub whole: BTreeSet<Uuid>,
    pub memories: Vec<MemoryRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Taken {
    Done(Counts),
    /// Nothing was taken: these need their whole history, because something before was refused here.
    Wanted(BTreeSet<Uuid>),
    /// Nothing was taken: the page does not begin where this host has got to.
    Elsewhere(Cursor),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub revisions: usize,
    pub forgotten: usize,
    pub quarantined: usize,
    pub refused: usize,
}

impl std::ops::AddAssign for Counts {
    fn add_assign(&mut self, other: Self) {
        self.revisions += other.revisions;
        self.forgotten += other.forgotten;
        self.quarantined += other.quarantined;
        self.refused += other.refused;
    }
}

/// Another host that this one calls.
#[derive(Debug, Clone)]
pub struct Peer {
    pub id: Uuid,
    pub name: String,
    pub url: String,
    pub fingerprint: String,
}

impl Peer {
    pub fn caller(&self) -> Caller {
        Caller::Peer { id: self.id, name: self.name.clone(), fingerprint: self.fingerprint.clone() }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub peers: Vec<PeerStatus>,
    /// Memories with more than one current revision.
    pub conflicts: Vec<Uuid>,
    /// Written apart on two hosts about one question: revise one, forget the others.
    pub topics_with_several_memories: Vec<SharedTopic>,
    pub quarantined: i64,
    /// Hold memories, but no directory here has led to them yet.
    pub projects_without_directory: Vec<Project>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerStatus {
    pub name: String,
    /// None when the other host calls this one.
    pub url: Option<String>,
    /// `waiting` until it has used its code, `expired` when the code is too old for that.
    pub state: &'static str,
    /// When it last called here.
    pub last_contact_at: Option<DateTime<Utc>>,
    /// When this host last finished an exchange that it began.
    pub last_sync_at: Option<DateTime<Utc>>,
    /// What stopped the latest exchange, if anything did.
    pub last_error: Option<String>,
    pub areas: Vec<AreaStatus>,
    pub refused: Vec<Refused>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AreaStatus {
    pub area: Area,
    pub project: Option<String>,
    /// Whether it still is, on this side.
    pub shared: bool,
    /// How far its log was read, and how many of its changes were left then.
    pub read_seq: i64,
    pub to_get: i64,
    /// How far it has read our log, and how many changes it does not have yet.
    pub given_seq: i64,
    pub to_give: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Refused {
    #[serde(skip)]
    principal_id: Uuid,
    pub memory_id: Uuid,
    pub code: String,
    pub message: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SharedTopic {
    pub topic_key: String,
    pub memories: Vec<Uuid>,
}

/// The entries that other hosts have to hear of. Each variant can use an index.
macro_rules! select_changes {
    ($columns:literal, $area:literal, $rest:literal) => {
        concat!(
            "SELECT ",
            $columns,
            " FROM audit WHERE ",
            $area,
            " AND seq > $2 AND result = 'ok' AND memory_id IS NOT NULL \
             AND (revision_id IS NOT NULL OR action = 'forget') ",
            $rest
        )
    };
    ($area:expr, $columns:literal, $rest:literal) => {
        match $area {
            Area::Project(_) => select_changes!($columns, "project_id = $1", $rest),
            Area::All | Area::Global => select_changes!($columns, "project_id IS NULL AND $1::uuid IS NULL", $rest),
        }
    };
}

fn project_id(area: Area) -> Option<Uuid> {
    match area {
        Area::Project(id) => Some(id),
        Area::All | Area::Global => None,
    }
}

impl Store {
    /// Makes the code with which one host can join under this name. For a peer that is known already it takes the
    /// old key and the old rights away, so this is also how a key is changed or a revoked host let in again.
    pub async fn invite(&self, name: &str, area: Area, level: Level) -> Result<String> {
        self.require_owner("peer_pair").await?;
        let code = new_token();
        let mut tx = self.pool.begin().await?;
        let id = enroll(&mut tx, name).await?;
        sqlx::query(
            "UPDATE peer SET fingerprint = NULL, url = NULL, code_hash = $2, code_expires_at = $3 WHERE principal_id = $1",
        )
        .bind(id)
        .bind(token_hash(&code))
        .bind(Utc::now() + CODE_VALID)
        .execute(&mut *tx)
        .await?;
        record(&mut tx, &self.caller, Event { subject: Some(name.into()), ..Event::new("peer_pair") }).await?;
        self.set_grant(&mut tx, name, area, Some(level)).await?;
        tx.commit().await?;
        Ok(code)
    }

    /// Lets in whoever has the code. The same host may show it again, because the answer can get lost.
    pub async fn join(&self, code: &str, fingerprint: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let waiting = sqlx::query_as::<_, (Uuid, String, Option<String>, Option<DateTime<Utc>>)>(
            "SELECT p.principal_id, a.name, p.fingerprint, p.code_expires_at FROM peer p \
             JOIN principal a ON a.id = p.principal_id WHERE p.code_hash = $1 AND a.revoked_at IS NULL FOR UPDATE OF p",
        )
        .bind(token_hash(code))
        .fetch_optional(&mut *tx)
        .await?;
        let (id, name, joined, expires_at) = waiting.ok_or(Error::PairingRefused)?;
        let in_time = expires_at.is_some_and(|expires_at| expires_at > Utc::now());
        if !in_time || joined.as_deref().is_some_and(|joined| joined != fingerprint) {
            return Err(Error::PairingRefused);
        }
        if joined.is_some() {
            return Ok(());
        }
        set_key(&mut tx, id, fingerprint).await?;
        let caller = Caller::Peer { id, name, fingerprint: fingerprint.into() };
        record(&mut tx, &caller, Event { subject: Some(fingerprint.into()), ..Event::new("peer_join") }).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Remembers a host that has accepted this one.
    pub async fn add_peer(&self, name: &str, url: &str, fingerprint: &str, area: Area, level: Level) -> Result<()> {
        self.require_owner("peer_add").await?;
        let mut tx = self.pool.begin().await?;
        let id = enroll(&mut tx, name).await?;
        sqlx::query("UPDATE peer SET url = $2, code_hash = NULL, last_error = NULL WHERE principal_id = $1")
            .bind(id)
            .bind(url)
            .execute(&mut *tx)
            .await?;
        set_key(&mut tx, id, fingerprint).await?;
        let subject = Some(format!("{name} {url} {fingerprint}"));
        record(&mut tx, &self.caller, Event { subject, ..Event::new("peer_add") }).await?;
        self.set_grant(&mut tx, name, area, Some(level)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Whether a peer can have this name, asked before a code is spent on it.
    pub async fn check_peer_name(&self, name: &str) -> Result<()> {
        self.require_owner("peer_add").await?;
        let mut tx = self.pool.begin().await?;
        enroll(&mut tx, name).await?;
        tx.rollback().await?;
        Ok(())
    }

    /// Acts as the peer with this key, from now until it is revoked.
    pub async fn as_peer(self, fingerprint: &str) -> Result<Self> {
        let known = sqlx::query_as::<_, (Uuid, String)>(
            "UPDATE peer p SET last_contact_at = now() FROM principal a \
             WHERE a.id = p.principal_id AND p.fingerprint = $1 AND a.revoked_at IS NULL RETURNING a.id, a.name",
        )
        .bind(fingerprint)
        .fetch_optional(&self.pool)
        .await?;
        let (id, name) = known.ok_or(Error::PeerUnknown)?;
        Ok(self.acting_as(Caller::Peer { id, name, fingerprint: fingerprint.into() }))
    }

    /// The hosts that this one calls.
    pub async fn peers_to_call(&self) -> Result<Vec<Peer>> {
        self.require_owner("sync").await?;
        let peers = sqlx::query_as::<_, (Uuid, String, String, String)>(
            "SELECT a.id, a.name, p.url, p.fingerprint FROM peer p JOIN principal a ON a.id = p.principal_id \
             WHERE p.url IS NOT NULL AND p.fingerprint IS NOT NULL AND a.revoked_at IS NULL ORDER BY a.name",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(peers.into_iter().map(|(id, name, url, fingerprint)| Peer { id, name, url, fingerprint }).collect())
    }

    /// Notes how an exchange with the peer ended.
    pub async fn note_exchange(&self, peer: &Peer, error: Option<String>) -> Result<()> {
        sqlx::query(
            "UPDATE peer SET last_error = $2, last_sync_at = CASE WHEN $2::text IS NULL THEN now() ELSE last_sync_at END \
             WHERE principal_id = $1 AND fingerprint = $3",
        )
        .bind(peer.id)
        .bind(error)
        .bind(&peer.fingerprint)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The parts of the memory that the caller may read, one by one.
    pub async fn readable(&self) -> Result<Vec<Area>> {
        let mut tx = self.pool.begin().await?;
        let projects = sqlx::query_scalar::<_, Uuid>("SELECT id FROM project ORDER BY id").fetch_all(&mut *tx).await?;
        let mut readable = Vec::new();
        for area in std::iter::once(Area::Global).chain(projects.into_iter().map(Area::Project)) {
            let allowed = self.is_allowed(&mut tx, area, Level::Read).await?;
            readable.extend(allowed.then_some(area));
        }
        Ok(readable)
    }

    pub async fn may_write(&self, area: Area) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        self.is_allowed(&mut tx, area, Level::Write).await
    }

    /// The newest change of the area here.
    pub async fn last_change(&self, area: Area) -> Result<Cursor> {
        let last = sqlx::query_as(select_changes!(area, "seq, hash", "ORDER BY seq DESC LIMIT 1"))
            .bind(project_id(area))
            .bind(0_i64)
            .fetch_optional(&self.pool)
            .await?;
        Ok(last.unwrap_or_default())
    }

    /// How far the log of the calling peer was read.
    pub async fn read_until(&self, area: Area) -> Result<Cursor> {
        let read = sqlx::query_as(
            "SELECT read_seq AS seq, read_hash AS hash FROM peer_cursor WHERE principal_id = $1 AND area = $2",
        )
        .bind(self.caller.id())
        .bind(area.key())
        .fetch_optional(&self.pool)
        .await?;
        Ok(read.unwrap_or_default())
    }

    /// The same for every area.
    pub async fn all_read_until(&self) -> Result<Vec<(Area, Cursor)>> {
        let rows = sqlx::query_as::<_, (String, i64, String)>(
            "SELECT area, read_seq, read_hash FROM peer_cursor WHERE principal_id = $1 ORDER BY area",
        )
        .bind(self.caller.id())
        .fetch_all(&self.pool)
        .await?;
        let known = |(area, seq, hash)| Some((Area::try_from(area).ok()?, Cursor { seq, hash }));
        Ok(rows.into_iter().filter_map(known).collect())
    }

    /// The changes after the cursor. `None` when the cursor is not of this log: a backup was restored on either side,
    /// and the reader has to begin anew.
    pub async fn page(&self, area: Area, after: &Cursor, whole: &BTreeSet<Uuid>) -> Result<Option<Page>> {
        let mut tx = self.pool.begin().await?;
        self.require(&mut tx, area, Level::Read).await?;
        tx.commit().await?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await?;
        let hash = sqlx::query_scalar::<_, String>("SELECT hash FROM audit WHERE seq = $1")
            .bind(after.seq)
            .fetch_optional(&mut *tx)
            .await?;
        if *after != Cursor::default() && hash.as_ref() != Some(&after.hash) {
            return Ok(None);
        }
        let mut changes = sqlx::query_as::<_, (i64, String, Uuid, Option<Uuid>)>(select_changes!(
            area,
            "seq, hash, memory_id, revision_id",
            "ORDER BY seq LIMIT $3"
        ))
        .bind(project_id(area))
        .bind(after.seq)
        .bind(PAGE)
        .fetch_all(&mut *tx)
        .await?;
        let changed: BTreeSet<Uuid> = changes.iter().map(|change| change.2).collect();
        // Those of other pages are not sent, so their texts are not read either.
        let mut whole: BTreeSet<Uuid> = whole.intersection(&changed).copied().collect();
        let (sent_whole, fitting) = fit(&changes, &weights(&mut tx, &whole).await?);
        changes.truncate(fitting);
        let changed: BTreeSet<Uuid> = changes.iter().map(|change| change.2).collect();
        whole.retain(|memory| changed.contains(memory));
        let until = changes.last().map_or_else(|| after.clone(), |last| Cursor { seq: last.0, hash: last.1.clone() });
        let left = count_changes(&mut tx, area, until.seq).await?;
        let project = match area {
            Area::Project(id) => project_by_id(&mut tx, id).await?,
            Area::All | Area::Global => None,
        };
        let revisions = changes.iter().filter(|change| !sent_whole.contains(&change.2)).filter_map(|change| change.3);
        let memories = records(&mut tx, &changed, &revisions.collect::<Vec<_>>(), &sent_whole).await?;
        tx.commit().await?;
        // It asks for what comes after the cursor, so it has everything before.
        self.note_given(area, after.seq).await?;
        Ok(Some(Page { area, project, after: after.clone(), until, left, whole, memories }))
    }

    /// Notes how far the calling peer has read the log here.
    pub async fn note_given(&self, area: Area, seq: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO peer_cursor (principal_id, area, given_seq) VALUES ($1, $2, $3) \
             ON CONFLICT (principal_id, area) DO UPDATE SET given_seq = $3 WHERE peer_cursor.given_seq <> $3",
        )
        .bind(self.caller.id())
        .bind(area.key())
        .bind(seq)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Merges a page of the calling peer: all of it or nothing.
    pub async fn take(&self, page: &Page) -> Result<Taken> {
        let taken = self.try_take(page).await;
        match taken {
            Ok(taken) => Ok(taken),
            Err(error) => {
                Err(self.refused(Event { project: project_id(page.area), ..Event::new("sync") }, error).await)
            }
        }
    }

    async fn try_take(&self, page: &Page) -> Result<Taken> {
        let area = page.area;
        let foreign = page.memories.iter().any(|memory| Area::of_memory(memory.project_id) != area);
        let named = page.project.as_ref().map(|project| project.id) == project_id(area);
        if foreign || !named || area == Area::All {
            return Err(Error::invalid("page", "it holds something of another area"));
        }
        let mut tx = self.pool.begin().await?;
        // An import may take long. Waiting for it here would hold the connections that the agents need.
        sqlx::query("SET LOCAL lock_timeout = '5s'").execute(&mut *tx).await?;
        let turn = one_merge_at_a_time(&mut tx).await;
        match turn {
            Err(Error::Database(error)) if is_lock_timeout(&error) => return Err(Error::Busy),
            turn => turn?,
        }
        sqlx::query("SET LOCAL lock_timeout = 0").execute(&mut *tx).await?;
        self.require(&mut tx, area, Level::Write).await?;
        let read = lock_cursor(&mut tx, self.caller.id(), area).await?;
        // The beginning is always welcome: whoever starts there has found that our cursor means nothing to it.
        if page.after != read && page.after != Cursor::default() {
            return Ok(Taken::Elsewhere(read));
        }
        let mut events = Vec::new();
        if let Some(project) = &page.project {
            // A name is no reason to go without the memories.
            let name =
                gate::check_name(&project.name).map_or_else(|_| project.id.to_string(), |()| project.name.clone());
            add_project(&mut tx, &Project { id: project.id, name }, &mut events).await?;
        }
        let mut counts = Counts::default();
        let mut wanted = BTreeSet::new();
        for memory in &page.memories {
            let merged = merge(&mut tx, memory, "sync", Judge::Gate, &mut events).await?;
            let refused = match merged {
                Merged::Added { revisions, .. } => {
                    counts.revisions += revisions;
                    None
                }
                Merged::Forgotten => {
                    counts.forgotten += 1;
                    None
                }
                Merged::Quarantined => {
                    counts.quarantined += 1;
                    None
                }
                Merged::Unchanged => None,
                Merged::Gap if !page.whole.contains(&memory.id) => {
                    wanted.insert(memory.id);
                    None
                }
                Merged::Gap => Some(gap()),
                Merged::Refused(error) => Some(error),
            };
            counts.refused += usize::from(refused.is_some());
            note_refusal(&mut tx, self.caller.id(), memory, refused.as_ref()).await?;
        }
        if !wanted.is_empty() {
            tx.rollback().await?;
            return Ok(Taken::Wanted(wanted));
        }
        sqlx::query(
            "UPDATE peer_cursor SET read_seq = $3, read_hash = $4, read_left = $5 WHERE principal_id = $1 AND area = $2",
        )
        .bind(self.caller.id())
        .bind(area.key())
        .bind(page.until.seq)
        .bind(&page.until.hash)
        .bind(page.left)
        .execute(&mut *tx)
        .await?;
        self.record_all(&mut tx, events).await?;
        tx.commit().await?;
        Ok(Taken::Done(counts))
    }

    pub async fn sync_status(&self) -> Result<Status> {
        self.require_owner("sync_status").await?;
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query_as::<_, PeerRow>(
            "SELECT a.id, a.name, a.revoked_at IS NOT NULL AS revoked, p.url, p.fingerprint, \
             p.code_expires_at > now() AS invited, \
             p.last_contact_at, p.last_sync_at, p.last_error \
             FROM peer p JOIN principal a ON a.id = p.principal_id ORDER BY a.name",
        )
        .fetch_all(&mut *tx)
        .await?;
        let refused = sqlx::query_as::<_, Refused>(
            "SELECT f.principal_id, f.memory_id, f.code, f.message, f.at FROM peer_refusal f \
             WHERE f.differs OR EXISTS (SELECT 1 FROM unnest(f.revisions) AS i (id) \
             WHERE NOT EXISTS (SELECT 1 FROM revision r WHERE r.id = i.id)) ORDER BY f.at, f.memory_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut peers = Vec::new();
        for peer in rows {
            peers.push(PeerStatus {
                areas: self.area_statuses(&mut tx, &peer).await?,
                name: peer.name,
                url: peer.url,
                state: match (peer.revoked, peer.fingerprint.is_some(), peer.invited) {
                    (true, _, _) => "revoked",
                    (false, true, _) => "paired",
                    (false, false, Some(true)) => "waiting",
                    (false, false, _) => "expired",
                },
                last_contact_at: peer.last_contact_at,
                last_sync_at: peer.last_sync_at,
                last_error: peer.last_error,
                refused: refused.iter().filter(|refusal| refusal.principal_id == peer.id).cloned().collect(),
            });
        }
        let conflicts = sqlx::query_scalar(
            "SELECT memory_id FROM memory_head GROUP BY memory_id HAVING count(*) > 1 ORDER BY memory_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let topics_with_several_memories = sqlx::query_as(
            "SELECT r.topic_key, array_agg(DISTINCT m.id) AS memories FROM memory m \
             JOIN memory_head h ON h.memory_id = m.id JOIN revision r ON r.id = h.revision_id \
             WHERE r.topic_key IS NOT NULL AND (r.expires_at IS NULL OR r.expires_at > now()) \
             GROUP BY m.project_id, m.scope, m.scope_key, r.topic_key HAVING count(DISTINCT m.id) > 1 ORDER BY r.topic_key",
        )
        .fetch_all(&mut *tx)
        .await?;
        let quarantined =
            sqlx::query_scalar("SELECT count(*) FROM quarantine WHERE record IS NOT NULL").fetch_one(&mut *tx).await?;
        let projects = sqlx::query_as::<_, (Uuid, String)>(
            "SELECT p.id, p.name FROM project p WHERE NOT EXISTS (SELECT 1 FROM project_alias a WHERE a.project_id = p.id) \
             AND EXISTS (SELECT 1 FROM memory m WHERE m.project_id = p.id AND m.forgotten_at IS NULL) ORDER BY p.name, p.id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let projects_without_directory = projects.into_iter().map(|(id, name)| Project { id, name }).collect();
        Ok(Status { peers, conflicts, topics_with_several_memories, quarantined, projects_without_directory })
    }

    async fn area_statuses(&self, tx: &mut PgTransaction<'_>, peer: &PeerRow) -> Result<Vec<AreaStatus>> {
        let as_peer = self.clone().acting_as(Caller::Peer {
            id: peer.id,
            name: peer.name.clone(),
            fingerprint: peer.fingerprint.clone().unwrap_or_default(),
        });
        let rows = sqlx::query_as::<_, (String, i64, i64, i64)>(
            "SELECT area, read_seq, read_left, given_seq FROM peer_cursor WHERE principal_id = $1 ORDER BY area",
        )
        .bind(peer.id)
        .fetch_all(&mut **tx)
        .await?;
        let mut areas = Vec::new();
        for (key, read_seq, to_get, given_seq) in rows {
            let area = Area::try_from(key).map_err(|reason| Error::invalid("area", reason))?;
            let project = match area {
                Area::Project(id) => project_by_id(tx, id).await?.map(|project| project.name),
                Area::All | Area::Global => None,
            };
            let shared = as_peer.is_allowed(tx, area, Level::Read).await?;
            let to_give = count_changes(tx, area, given_seq).await?;
            areas.push(AreaStatus { area, project, shared, read_seq, to_get, given_seq, to_give });
        }
        Ok(areas)
    }
}

/// What the whole history of each memory weighs.
async fn weights(tx: &mut PgTransaction<'_>, memories: &BTreeSet<Uuid>) -> Result<HashMap<Uuid, i64>> {
    let weights = sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT memory_id, sum(octet_length(content) + $2)::int8 FROM revision WHERE memory_id = ANY($1) GROUP BY memory_id",
    )
    .bind(memories.iter().copied().collect::<Vec<_>>())
    .bind(REVISION_EXTRA)
    .fetch_all(&mut **tx)
    .await?;
    Ok(weights.into_iter().collect())
}

/// Which histories go into the page, and how many of the changes. One that is too long for any page is left out, and the
/// other side then refuses the memory by name; otherwise it would hold up everything after it for good.
fn fit(changes: &[(i64, String, Uuid, Option<Uuid>)], weights: &HashMap<Uuid, i64>) -> (BTreeSet<Uuid>, usize) {
    let mut left = HISTORIES_MAX;
    let mut fitting = BTreeSet::new();
    for (index, (_, _, memory, _)) in changes.iter().enumerate() {
        let weight = weights.get(memory).copied().filter(|weight| *weight <= HISTORIES_MAX);
        let Some(weight) = weight.filter(|_| !fitting.contains(memory)) else { continue };
        if weight > left {
            return (fitting, index);
        }
        left -= weight;
        fitting.insert(*memory);
    }
    (fitting, changes.len())
}

#[derive(sqlx::FromRow)]
struct PeerRow {
    id: Uuid,
    name: String,
    revoked: bool,
    url: Option<String>,
    fingerprint: Option<String>,
    invited: Option<bool>,
    last_contact_at: Option<DateTime<Utc>>,
    last_sync_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

async fn count_changes(tx: &mut PgTransaction<'_>, area: Area, after: i64) -> Result<i64> {
    let count = sqlx::query_scalar(select_changes!(area, "count(*)", ""))
        .bind(project_id(area))
        .bind(after)
        .fetch_one(&mut **tx)
        .await?;
    Ok(count)
}

/// The principal of a peer, made or found, without any rights. Revoked before, it counts again: the owner has just said so.
async fn enroll(tx: &mut PgTransaction<'_>, name: &str) -> Result<Uuid> {
    gate::check_name(name)?;
    let added = sqlx::query("INSERT INTO principal (id, name) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING")
        .bind(Uuid::new_v4())
        .bind(name)
        .execute(&mut **tx)
        .await?;
    let id = sqlx::query_scalar::<_, Uuid>("SELECT id FROM principal WHERE name = $1 FOR UPDATE")
        .bind(name)
        .fetch_one(&mut **tx)
        .await?;
    if added.rows_affected() > 0 {
        sqlx::query("INSERT INTO peer (principal_id) VALUES ($1)").bind(id).execute(&mut **tx).await?;
        return Ok(id);
    }
    let known = sqlx::query("SELECT 1 FROM peer WHERE principal_id = $1").bind(id).fetch_optional(&mut **tx).await?;
    if known.is_none() {
        return Err(Error::invalid("name", "a principal with this name exists, and it is not another host"));
    }
    // What the owner names now is all the peer gets.
    sqlx::query("DELETE FROM access_grant WHERE principal_id = $1").bind(id).execute(&mut **tx).await?;
    sqlx::query("UPDATE principal SET revoked_at = NULL WHERE id = $1").bind(id).execute(&mut **tx).await?;
    Ok(id)
}

async fn set_key(tx: &mut PgTransaction<'_>, peer: Uuid, fingerprint: &str) -> Result<()> {
    let other = sqlx::query_scalar::<_, String>(
        "SELECT a.name FROM peer p JOIN principal a ON a.id = p.principal_id WHERE p.fingerprint = $1 AND a.id <> $2",
    )
    .bind(fingerprint)
    .bind(peer)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(other) = other {
        let reason = format!("this host is known here as {other} already; pair it again under that name");
        return Err(Error::invalid("name", reason));
    }
    sqlx::query("UPDATE peer SET fingerprint = $2 WHERE principal_id = $1")
        .bind(peer)
        .bind(fingerprint)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn lock_cursor(tx: &mut PgTransaction<'_>, peer: Option<Uuid>, area: Area) -> Result<Cursor> {
    sqlx::query("INSERT INTO peer_cursor (principal_id, area) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(peer)
        .bind(area.key())
        .execute(&mut **tx)
        .await?;
    let cursor = sqlx::query_as(
        "SELECT read_seq AS seq, read_hash AS hash FROM peer_cursor WHERE principal_id = $1 AND area = $2 FOR UPDATE",
    )
    .bind(peer)
    .bind(area.key())
    .fetch_one(&mut **tx)
    .await?;
    Ok(cursor)
}

fn is_lock_timeout(error: &sqlx::Error) -> bool {
    error.as_database_error().and_then(|error| error.code()).is_some_and(|code| code == "55P03")
}

/// Puts what was refused on the list. It counts until the revisions are here, whichever way they come; where a revision
/// is here and differs, until the peer shows it again and it is the same.
async fn note_refusal(
    tx: &mut PgTransaction<'_>,
    peer: Option<Uuid>,
    memory: &MemoryRecord,
    refused: Option<&Error>,
) -> Result<()> {
    let revisions: Vec<Uuid> = memory.revisions.iter().map(|revision| revision.revision).collect();
    let Some(error) = refused else {
        sqlx::query(
            "DELETE FROM peer_refusal WHERE principal_id = $1 AND memory_id = $2 AND differs \
             AND cardinality(revisions) > 0 AND revisions <@ $3",
        )
        .bind(peer)
        .bind(memory.id)
        .bind(&revisions)
        .execute(&mut **tx)
        .await?;
        return Ok(());
    };
    let before = sqlx::query_as::<_, (Vec<Uuid>, bool)>(
        "SELECT revisions, differs FROM peer_refusal WHERE principal_id = $1 AND memory_id = $2",
    )
    .bind(peer)
    .bind(memory.id)
    .fetch_optional(&mut **tx)
    .await?;
    let (before, differed) = before.unwrap_or_default();
    let all: BTreeSet<Uuid> = before.into_iter().chain(revisions.iter().copied()).collect();
    let here = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM revision WHERE id = ANY($1)")
        .bind(&revisions)
        .fetch_one(&mut **tx)
        .await?;
    // With everything here, or without any revisions, nothing that arrives could settle it.
    let all_here = usize::try_from(here).is_ok_and(|here| here == revisions.len());
    let differs = differed || all_here || matches!(error, Error::RevisionDiffers(_));
    sqlx::query(
        "INSERT INTO peer_refusal (principal_id, memory_id, revisions, differs, code, message) \
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (principal_id, memory_id) \
         DO UPDATE SET revisions = $3, differs = $4, code = $5, message = $6, at = now()",
    )
    .bind(peer)
    .bind(memory.id)
    .bind(all.into_iter().collect::<Vec<_>>())
    .bind(differs)
    .bind(error.code())
    .bind(error.to_string())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The memories as they are now, with these revisions, or with all of them. What belongs to one session stays at home.
async fn records(
    tx: &mut PgTransaction<'_>,
    memories: &BTreeSet<Uuid>,
    revisions: &[Uuid],
    whole: &BTreeSet<Uuid>,
) -> Result<Vec<MemoryRecord>> {
    let ids = |set: &BTreeSet<Uuid>| set.iter().copied().collect::<Vec<_>>();
    type Row = (Uuid, Option<Uuid>, String, Option<String>, DateTime<Utc>, Option<DateTime<Utc>>);
    let rows = sqlx::query_as::<_, Row>(
        "SELECT id, project_id, scope, scope_key, created_at, forgotten_at FROM memory \
         WHERE id = ANY($1) AND scope <> 'session' ORDER BY id",
    )
    .bind(ids(memories))
    .fetch_all(&mut **tx)
    .await?;
    let mut stored = sqlx::query_as::<_, Stored>(select_stored!("WHERE r.id = ANY($1)"))
        .bind(revisions)
        .fetch_all(&mut **tx)
        .await?;
    let entire = sqlx::query_as::<_, Stored>(select_stored!("WHERE r.memory_id = ANY($1)"))
        .bind(ids(whole))
        .fetch_all(&mut **tx)
        .await?;
    stored.extend(entire);
    let sent: Vec<Uuid> = stored.iter().map(|revision| revision.id).collect();
    let links = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT revision_id, parent_id FROM revision_parent WHERE revision_id = ANY($1)",
    )
    .bind(&sent)
    .fetch_all(&mut **tx)
    .await?;
    let mut parents: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (revision, parent) in links {
        parents.entry(revision).or_default().push(parent);
    }
    let mut by_memory: HashMap<Uuid, Vec<_>> = HashMap::new();
    for revision in stored {
        let own = parents.remove(&revision.id).unwrap_or_default();
        by_memory.entry(revision.memory_id).or_default().push(revision.into_revision(own));
    }
    let record = |(id, project_id, scope, scope_key, created_at, forgotten_at)| {
        let revisions = by_memory.remove(&id).unwrap_or_default();
        MemoryRecord { id, project_id, scope, scope_key, created_at, forgotten_at, revisions }
    };
    Ok(rows.into_iter().map(record).collect())
}
