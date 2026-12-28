//! Finds memories by their words, by misspelled words and by meaning.
//!
//! Each lane is a statement of its own, and Rust merges them: see the note on short statements in the parent.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgTransaction;
use uuid::Uuid;

use super::Store;
use super::audit::Event;
use crate::access::{Area, Level};
use crate::memory::{Kind, Scope};
use crate::project::Place;
use crate::rank::{Lanes, Term, merge};
use crate::{Error, Result, gate, model, words};

pub const LIMIT_MAX: usize = 50;
/// A longer query is a text, and its rare words are among the first ones anyway.
const QUERY_WORDS_MAX: usize = 32;
/// What one lane brings. More of a common word would change no ranking.
const LANE_MAX: i64 = 200;
const SNIPPET_MAX_CHARS: usize = 240;

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub text: String,
    pub limit: usize,
    /// Empty for every type.
    pub kinds: Vec<Kind>,
    /// Shows the memories of this session too.
    pub session: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Found {
    pub results: Vec<Hit>,
    /// The words of the query hardly occur: judge whether the results have anything to do with it.
    pub weak: bool,
    /// Why the answer may miss something that a healthy search would find.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
}

/// The types a session starts with, the most binding first. The others are found when they are asked for.
const OPENING: [Kind; 5] = [Kind::Constraint, Kind::Preference, Kind::Convention, Kind::Summary, Kind::Decision];
/// Older ones tell of work that is long done.
const SUMMARIES_MAX: i64 = 3;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Context {
    pub memories: Vec<Hit>,
    /// How many more there are, at least, that did not fit. A search finds them.
    pub omitted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub id: Uuid,
    pub revision: Uuid,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub snippet: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub author: String,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Its time to be checked has come.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub review_due: bool,
    /// Another current revision says something else.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub conflict: bool,
}

/// The current revisions that a place may see: `$1` project, `$2` branch, `$3` session, `$4` types,
/// `$5` whether the global ones too.
macro_rules! visible {
    ($select:literal, $join:literal, $rest:literal) => {
        concat!(
            "SELECT ",
            $select,
            " FROM revision r JOIN memory_head h ON h.revision_id = r.id JOIN memory m ON m.id = r.memory_id ",
            $join,
            " WHERE m.forgotten_at IS NULL AND (r.expires_at IS NULL OR r.expires_at > now()) \
             AND ((m.scope = 'global' AND $5) OR (m.project_id = $1 AND (m.scope = 'project' \
             OR (m.scope = 'branch' AND m.scope_key = $2) OR (m.scope = 'session' AND m.scope_key = $3)))) \
             AND ($4::text[] IS NULL OR r.type = ANY($4)) ",
            $rest
        )
    };
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Reindexed {
    pub indexed: u64,
    /// The model could not read them. Words still find them.
    pub failed: u64,
}

struct Viewer<'a> {
    /// None when the caller may read only the global memories.
    project: Option<Uuid>,
    branch: Option<&'a str>,
    session: Option<&'a str>,
    kinds: Option<Vec<&'static str>>,
    global: bool,
}

struct Sight<'a> {
    viewer: Viewer<'a>,
    /// For the log, when the place was seen for the first time.
    bound: Option<Event>,
    /// Why the project's own memories are missing.
    unread: Option<String>,
}

macro_rules! bind_viewer {
    ($query:expr, $viewer:expr) => {
        $query
            .bind($viewer.project)
            .bind($viewer.branch)
            .bind($viewer.session)
            .bind(&$viewer.kinds)
            .bind($viewer.global)
    };
}

impl Store {
    pub async fn search(&self, place: &Place, query: &Query) -> Result<Found> {
        let found = self.try_search(place, query).await;
        match found {
            Ok(found) => Ok(found),
            Err(error) => Err(self.refused(Event::new("search"), error).await),
        }
    }

    async fn try_search(&self, place: &Place, query: &Query) -> Result<Found> {
        if query.text.trim().is_empty() {
            return Err(Error::invalid("query", "it is empty"));
        }
        // Before the transaction: the model takes its time, and nobody should wait for it.
        let meaning = match &self.model {
            Ok(model) => model.embed_query(&query.text).await.map_err(|error| error.to_string()),
            Err(reason) => Err(reason.clone()),
        };
        let mut tx = self.pool.begin().await?;
        let Sight { viewer, bound, unread } = self.sight(&mut tx, place, query).await?;
        let total = bind_viewer!(sqlx::query_scalar::<_, i64>(visible!("count(*)", "", "")), viewer)
            .fetch_one(&mut *tx)
            .await?;
        let mut lanes = Lanes { total, ..Lanes::default() };
        let stems = query_stems(&mut tx, &query.text).await?;
        for (word, stem) in &stems {
            let term = by_word(&mut tx, &viewer, stem).await?;
            let term = if term.found == 0 { by_misspelled_word(&mut tx, &viewer, word).await? } else { term };
            lanes.terms.push(term);
        }
        let degraded = match meaning {
            Ok(meaning) => {
                lanes.meaning = by_meaning(&mut tx, &viewer, meaning).await?;
                let missing = total - with_meaning(&mut tx, &viewer).await?;
                (missing > 0)
                    .then(|| format!("{missing} memories are found by their words only; run `lams reindex` once"))
            }
            Err(reason) => Some(format!("searched by words only, not by meaning: {reason}")),
        };
        let degraded = [unread, degraded].into_iter().flatten().reduce(|all, next| format!("{all}; {next}"));
        let merged = merge(&lanes, query.limit.min(LIMIT_MAX));
        let words: Vec<&str> = stems.iter().map(|(word, _)| word.as_str()).collect();
        let results = hits(&mut tx, &viewer, &merged.best, &words).await?;
        self.leave(tx, &viewer, bound).await?;
        Ok(Found { weak: merged.weak && !results.is_empty(), results, degraded })
    }

    /// What a session should know from the start: pinned memories, unsettled conflicts, what is due for a check, and the
    /// rules, decisions and summaries of the project, the newest first, as many as fit into `max_bytes` of JSON.
    pub async fn context(&self, place: &Place, session: Option<&str>, max_bytes: usize) -> Result<Context> {
        let context = self.try_context(place, session, max_bytes).await;
        match context {
            Ok(context) => Ok(context),
            Err(error) => Err(self.refused(Event::new("context"), error).await),
        }
    }

    async fn try_context(&self, place: &Place, session: Option<&str>, max_bytes: usize) -> Result<Context> {
        let query = Query { session: session.map(str::to_owned), ..Query::default() };
        let mut tx = self.pool.begin().await?;
        let Sight { viewer, bound, unread } = self.sight(&mut tx, place, &query).await?;
        let conflicts =
            sqlx::query_scalar::<_, Uuid>("SELECT memory_id FROM memory_head GROUP BY memory_id HAVING count(*) > 1")
                .fetch_all(&mut *tx)
                .await?;
        // Every session leaves one, so that they would crowd out all the rest.
        let summaries = bind_viewer!(
            sqlx::query_scalar::<_, Uuid>(visible!(
                "m.id",
                "",
                "AND r.type = 'summary' AND NOT r.pinned ORDER BY r.created_at DESC LIMIT $6"
            )),
            viewer
        )
        .bind(SUMMARIES_MAX)
        .fetch_all(&mut *tx)
        .await?;
        let rows = bind_viewer!(
            sqlx::query_as::<_, HitRow>(visible!(
                "m.id, r.id AS revision, r.type AS kind, r.title, left(r.content, 1000) AS content, m.scope, \
                 r.topic_key, r.source ->> 'file' AS file, r.author, r.created_at, r.pinned, \
                 coalesce(r.review_at <= now(), false) AS review_due, m.id = ANY($6) AS conflict",
                "",
                "AND (r.pinned OR m.id = ANY($6) OR r.type = ANY($7) OR r.review_at <= now()) \
                 AND (r.type <> 'summary' OR r.pinned OR m.id = ANY($6) OR m.id = ANY($9)) \
                 ORDER BY (r.pinned OR m.id = ANY($6)) DESC, array_position($7, r.type), r.created_at DESC LIMIT $8"
            )),
            viewer
        )
        .bind(&conflicts)
        .bind(OPENING.map(|kind| kind.as_str()))
        .bind(LANE_MAX)
        .bind(&summaries)
        .fetch_all(&mut *tx)
        .await?;
        let mut context = Context { degraded: unread, ..Context::default() };
        let mut left = max_bytes;
        for row in rows {
            let hit = row.into_hit(&[]);
            let size = serde_json::to_string(&hit).map_or(usize::MAX, |json| json.len() + 1);
            if size > left {
                context.omitted += 1;
                continue;
            }
            left -= size;
            context.memories.push(hit);
        }
        self.leave(tx, &viewer, bound).await?;
        Ok(context)
    }

    /// Who looks from where, before anything is read.
    async fn sight<'a>(&self, tx: &mut PgTransaction<'_>, place: &'a Place, query: &'a Query) -> Result<Sight<'a>> {
        if let Some(session) = &query.session {
            gate::check_scope(&Scope::Session(session.clone()))?;
        }
        let global = self.is_allowed(tx, Area::Global, Level::Read).await?;
        let kinds = (!query.kinds.is_empty()).then(|| query.kinds.iter().map(|kind| kind.as_str()).collect());
        let (branch, session) = (place.branch.as_deref(), query.session.as_deref());
        let found = self.project_of(tx, place).await;
        let (project, bound) = match found {
            Ok((project, bound)) => (project.id, bound),
            // Outside a project the preferences of the user hold too.
            Err(error @ (Error::ProjectUnresolved { .. } | Error::Forbidden { .. })) if global => {
                let viewer = Viewer { project: None, branch, session, kinds, global };
                return Ok(Sight { viewer, bound: None, unread: Some(format!("global memories only: {error}")) });
            }
            Err(error) => return Err(error),
        };
        let own = self.is_allowed(tx, Area::Project(project), Level::Read).await?;
        if !global {
            self.require(tx, Area::Project(project), Level::Read).await?;
        }
        let viewer = Viewer { project: own.then_some(project), branch, session, kinds, global };
        let unread = (!own).then(|| format!("global memories only: there is no grant to read the project {project}"));
        Ok(Sight { viewer, bound, unread })
    }

    /// The place may be a new one. Whoever may not read its project leaves no trace of it.
    async fn leave(&self, mut tx: PgTransaction<'_>, viewer: &Viewer<'_>, bound: Option<Event>) -> Result<()> {
        if viewer.project.is_some() {
            self.record_all(&mut tx, bound).await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Gives a meaning to the revisions that have none for the present model.
    pub async fn reindex(&self) -> Result<Reindexed> {
        self.require_owner("reindex").await?;
        let model = self.model.as_ref().map_err(|reason| Error::ModelUnavailable(reason.clone()))?;
        let mut done = Reindexed::default();
        let mut after = Uuid::nil();
        while let Some((id, title, content)) = self.next_without_meaning(after).await? {
            after = id;
            let Ok(meaning) = model.embed_memory(&title, &content).await else {
                done.failed += 1;
                continue;
            };
            let mut tx = self.pool.begin().await?;
            // Not if the text was forgotten meanwhile.
            let still = sqlx::query_scalar::<_, Uuid>("SELECT id FROM revision WHERE id = $1 FOR KEY SHARE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
            if still.is_some() {
                done.indexed += insert_meaning(&mut tx, id, meaning).await?;
            }
            tx.commit().await?;
        }
        Ok(done)
    }

    async fn next_without_meaning(&self, after: Uuid) -> Result<Option<(Uuid, String, String)>> {
        let next = sqlx::query_as(
            "SELECT r.id, r.title, r.content FROM revision r \
             LEFT JOIN embedding e ON e.revision_id = r.id AND e.model = $2 \
             WHERE r.id > $1 AND e.revision_id IS NULL ORDER BY r.id LIMIT 1",
        )
        .bind(after)
        .bind(model::ID)
        .fetch_optional(&self.pool)
        .await?;
        Ok(next)
    }
}

pub(super) async fn insert_meaning(tx: &mut PgTransaction<'_>, revision: Uuid, meaning: Vec<f32>) -> Result<u64> {
    let inserted = sqlx::query(
        "INSERT INTO embedding (revision_id, model, meaning) VALUES ($1, $2, $3::real[]::vector) ON CONFLICT DO NOTHING",
    )
    .bind(revision)
    .bind(model::ID)
    .bind(meaning)
    .execute(&mut **tx)
    .await?;
    Ok(inserted.rows_affected())
}

/// Looked up under the same conditions as the lanes: since then a memory may have been revised or forgotten.
async fn hits(tx: &mut PgTransaction<'_>, viewer: &Viewer<'_>, best: &[Uuid], words: &[&str]) -> Result<Vec<Hit>> {
    let conflicts = sqlx::query_scalar::<_, Uuid>(
        "SELECT h.memory_id FROM memory_head h JOIN revision r ON r.memory_id = h.memory_id \
         WHERE r.id = ANY($1) GROUP BY h.memory_id HAVING count(DISTINCT h.revision_id) > 1",
    )
    .bind(best)
    .fetch_all(&mut **tx)
    .await?;
    let rows = bind_viewer!(
        sqlx::query_as::<_, HitRow>(visible!(
            "m.id, r.id AS revision, r.type AS kind, r.title, r.content, m.scope, r.topic_key, \
             r.source ->> 'file' AS file, r.author, r.created_at, r.pinned, \
             coalesce(r.review_at <= now(), false) AS review_due, m.id = ANY($7) AS conflict",
            "",
            "AND r.id = ANY($6)"
        )),
        viewer
    )
    .bind(best)
    .bind(conflicts)
    .fetch_all(&mut **tx)
    .await?;
    let mut rows: HashMap<Uuid, HitRow> = rows.into_iter().map(|row| (row.revision, row)).collect();
    Ok(best.iter().filter_map(|id| rows.remove(id)).map(|row| row.into_hit(words)).collect())
}

/// The words of the query that mean something, each with its stem.
async fn query_stems(tx: &mut PgTransaction<'_>, text: &str) -> Result<Vec<(String, String)>> {
    let plain = words::plain(text);
    let mut words: Vec<&str> = Vec::new();
    for word in plain.split(' ') {
        if !words.contains(&word) && words.len() < QUERY_WORDS_MAX {
            words.push(word);
        }
    }
    let mut stems = sqlx::query_as::<_, (String, String)>(
        "SELECT w, plainto_tsquery('english', w)::text FROM unnest($1::text[]) WITH ORDINALITY AS u (w, n) \
         WHERE numnode(plainto_tsquery('english', w)) > 0 ORDER BY n",
    )
    .bind(&words)
    .fetch_all(&mut **tx)
    .await?;
    let mut seen = Vec::new();
    stems.retain(|(_, stem)| {
        let is_new = !seen.contains(stem);
        seen.push(stem.clone());
        is_new
    });
    Ok(stems)
}

async fn by_word(tx: &mut PgTransaction<'_>, viewer: &Viewer<'_>, stem: &str) -> Result<Term> {
    // Weights from the content up to the title.
    let rows = bind_viewer!(
        sqlx::query_as::<_, (Uuid, f32, i64)>(visible!(
            "r.id, ts_rank('{0.1, 0.4, 0.7, 1}', r.stems, $6::tsquery) AS rank, count(*) OVER ()",
            "",
            "AND r.stems @@ $6::tsquery ORDER BY rank DESC, r.id LIMIT $7"
        )),
        viewer
    )
    .bind(stem)
    .bind(LANE_MAX)
    .fetch_all(&mut **tx)
    .await?;
    Ok(Term::new(rows, false))
}

async fn by_misspelled_word(tx: &mut PgTransaction<'_>, viewer: &Viewer<'_>, word: &str) -> Result<Term> {
    // Three letters have too few trigrams to be like anything but themselves.
    if word.chars().count() < 4 {
        return Ok(Term::new(Vec::new(), true));
    }
    sqlx::query("SELECT set_config('pg_trgm.word_similarity_threshold', '0.4', true)").execute(&mut **tx).await?;
    let rows = bind_viewer!(
        sqlx::query_as::<_, (Uuid, f32, i64)>(visible!(
            "r.id, word_similarity($6, r.words) AS rank, count(*) OVER ()",
            "",
            "AND $6 <% r.words ORDER BY rank DESC, r.id LIMIT $7"
        )),
        viewer
    )
    .bind(word)
    .bind(LANE_MAX)
    .fetch_all(&mut **tx)
    .await?;
    Ok(Term::new(rows, true))
}

async fn by_meaning(tx: &mut PgTransaction<'_>, viewer: &Viewer<'_>, meaning: Vec<f32>) -> Result<Vec<(Uuid, f32)>> {
    let rows = bind_viewer!(
        sqlx::query_as::<_, (Uuid, f64)>(visible!(
            "r.id, 1 - (e.meaning <=> $6::real[]::vector) AS likeness",
            "JOIN embedding e ON e.revision_id = r.id AND e.model = $7",
            "ORDER BY likeness DESC, r.id LIMIT $8"
        )),
        viewer
    )
    .bind(meaning)
    .bind(model::ID)
    .bind(LANE_MAX)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|(id, likeness)| (id, likeness as f32)).collect())
}

async fn with_meaning(tx: &mut PgTransaction<'_>, viewer: &Viewer<'_>) -> Result<i64> {
    let count = bind_viewer!(
        sqlx::query_scalar::<_, i64>(visible!(
            "count(*)",
            "JOIN embedding e ON e.revision_id = r.id AND e.model = $6",
            ""
        )),
        viewer
    )
    .bind(model::ID)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

#[derive(sqlx::FromRow)]
struct HitRow {
    id: Uuid,
    revision: Uuid,
    kind: String,
    title: String,
    content: String,
    scope: String,
    topic_key: Option<String>,
    file: Option<String>,
    author: String,
    created_at: DateTime<Utc>,
    pinned: bool,
    review_due: bool,
    conflict: bool,
}

impl HitRow {
    fn into_hit(self, words: &[&str]) -> Hit {
        Hit {
            id: self.id,
            revision: self.revision,
            kind: self.kind,
            title: self.title,
            snippet: snippet(&self.content, words),
            scope: self.scope,
            topic_key: self.topic_key,
            file: self.file,
            author: self.author,
            created_at: self.created_at,
            pinned: self.pinned,
            review_due: self.review_due,
            conflict: self.conflict,
        }
    }
}

/// The part of the content that starts with the sentence sharing most words with the query.
fn snippet(content: &str, wanted: &[&str]) -> String {
    let mut best = (0, 0);
    let mut start = 0;
    for sentence in content.split_inclusive(['.', '\n', '!', '?']) {
        let words = words::plain(sentence);
        let shared = wanted.iter().filter(|wanted| words.split(' ').any(|word| word == **wanted)).count();
        if shared > best.0 {
            best = (shared, start);
        }
        start += sentence.len();
    }
    let from = content[best.1..].split_whitespace().collect::<Vec<_>>().join(" ");
    let mut snippet: String = from.chars().take(SNIPPET_MAX_CHARS).collect();
    if snippet.len() < from.len() {
        snippet.push('…');
    }
    if best.1 > 0 {
        snippet.insert(0, '…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snippet_shows_the_sentence_asked_about_and_stays_short() {
        let content = "The pool is small. Retries use jitter in\nbackoff_delay. Nothing else.";
        assert_eq!(snippet(content, &["backoffdelay"]), "…backoff_delay. Nothing else.");
        assert_eq!(
            snippet(content, &["unrelated"]),
            "The pool is small. Retries use jitter in backoff_delay. Nothing else."
        );
        let long = snippet(&"é".repeat(1000), &["x"]);
        assert_eq!(long.chars().count(), SNIPPET_MAX_CHARS + 1);
    }
}
