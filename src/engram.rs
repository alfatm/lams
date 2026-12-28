//! Reads what `engram export` writes, as an archive of LAMS.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::archive::{Archive, MemoryRecord, ProjectRecord};
use crate::error::without_secrets;
use crate::memory::{Kind, Revision, Source};
use crate::{Error, Result};

/// The namespace of the ids made from Engram's. The same export gives the same memories on every host and every time.
const NAMESPACE: Uuid = Uuid::from_u128(0x6c1b_7f0e_35d2_5a94_8a47_e0c9_12bd_7f63);
const AUTHOR: &str = "engram";
/// Where Engram names no project for a memory that belongs to one.
const NO_PROJECT: &str = "engram";

#[derive(Deserialize)]
struct Export {
    #[serde(default)]
    version: String,
    // Engram writes `null` for an empty list.
    sessions: Option<Vec<Session>>,
    observations: Option<Vec<Observation>>,
    prompts: Option<Vec<Value>>,
    relations: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct Session {
    id: String,
    project: String,
}

#[derive(Deserialize)]
struct Observation {
    id: i64,
    #[serde(default)]
    sync_id: String,
    #[serde(default)]
    session_id: String,
    #[serde(rename = "type")]
    kind: String,
    title: String,
    content: String,
    project: Option<String>,
    #[serde(default)]
    scope: String,
    topic_key: Option<String>,
    #[serde(default)]
    revision_count: i64,
    review_after: Option<String>,
    superseded_by_sync_id: Option<String>,
    #[serde(default)]
    pinned: bool,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
}

/// What an import does not bring.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    pub deleted: usize,
    pub prompts: usize,
    pub relations: usize,
    pub sessions: usize,
    /// Each with its number in Engram and what is wrong with it.
    pub unreadable: Vec<String>,
}

/// `known` gives the LAMS project of an Engram one. The others become projects of their own.
pub fn read(text: &str, known: &HashMap<String, Uuid>) -> Result<(Archive, LeftOut)> {
    let export: Export = serde_json::from_str(text).map_err(|error| {
        Error::invalid("file", format!("it is not an export of Engram: {}", without_secrets(&error.to_string())))
    })?;
    if !["", "0.1.0", "0.2.0"].contains(&export.version.as_str()) {
        return Err(Error::invalid("file", "it is from an unknown version of Engram"));
    }
    let sessions = export.sessions.unwrap_or_default();
    let mut left_out = LeftOut {
        prompts: export.prompts.map_or(0, |prompts| prompts.len()),
        relations: export.relations.map_or(0, |relations| relations.len()),
        sessions: sessions.len(),
        ..LeftOut::default()
    };
    let of_session: HashMap<String, String> =
        sessions.into_iter().map(|session| (session.id, session.project)).collect();
    let mut projects = BTreeMap::new();
    let mut memories = Vec::new();
    for observation in export.observations.unwrap_or_default() {
        if observation.deleted_at.is_some() {
            left_out.deleted += 1;
            continue;
        }
        let project = observation.project.as_ref().or_else(|| of_session.get(&observation.session_id));
        let project = project.map(|name| name.trim()).filter(|name| !name.is_empty()).unwrap_or(NO_PROJECT).to_owned();
        let project_id = known.get(&project).copied().unwrap_or_else(|| id_of(&["project", &project]));
        let number = observation.id;
        match memory(observation, project_id) {
            Ok(memory) => {
                if memory.project_id.is_some() {
                    projects.insert(project, project_id);
                }
                memories.push(memory);
            }
            Err(reason) => left_out.unreadable.push(format!("observation {number}: {reason}")),
        }
    }
    let unused = known.keys().find(|name| !projects.contains_key(*name));
    if let Some(unused) = unused {
        return Err(Error::invalid("project", format!("the export has no memories of a project {unused}")));
    }
    let projects = projects.into_iter().filter(|(name, _)| !known.contains_key(name));
    let projects = projects.map(|(name, id)| ProjectRecord { id, name, remotes: Vec::new() }).collect();
    Ok((Archive { projects, memories }, left_out))
}

fn memory(observation: Observation, project: Uuid) -> std::result::Result<MemoryRecord, &'static str> {
    let sync_id = observation.sync_id.as_str();
    if sync_id.is_empty() {
        return Err("it has no sync_id");
    }
    let time = |text: &str| time(text).ok_or("it has a time that cannot be read");
    let updated_at = time(&observation.updated_at)?;
    let is_global = ["global", "personal"].contains(&observation.scope.as_str());
    let given = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
    let (review_after, successor) = (given(observation.review_after), given(observation.superseded_by_sync_id));
    let id = [
        "revision",
        sync_id,
        &observation.updated_at,
        &observation.revision_count.to_string(),
        // Engram changes these without a new `updated_at`. No text goes in: the id stays after the text is forgotten.
        &observation.pinned.to_string(),
        review_after.as_deref().unwrap_or_default(),
        successor.as_deref().unwrap_or_default(),
    ];
    let revision = Revision {
        revision: id_of(&id),
        parents: Vec::new(),
        kind: kind(&observation.kind).as_str().into(),
        title: observation.title,
        content: observation.content,
        topic_key: given(observation.topic_key),
        pinned: observation.pinned,
        review_at: review_after.as_deref().map(time).transpose()?,
        // Another one took its place: it stays readable, but the search does not show it.
        expires_at: successor.map(|_| updated_at),
        source: Source { session: given(Some(observation.session_id)), ..Source::default() },
        author: AUTHOR.into(),
        created_at: updated_at,
    };
    Ok(MemoryRecord {
        id: id_of(&["memory", sync_id]),
        project_id: (!is_global).then_some(project),
        scope: if is_global { "global" } else { "project" }.into(),
        scope_key: None,
        created_at: time(&observation.created_at)?,
        forgotten_at: None,
        revisions: vec![revision],
    })
}

fn id_of(parts: &[&str]) -> Uuid {
    Uuid::new_v5(&NAMESPACE, parts.join("\0").as_bytes())
}

/// Engram has more types, and agents invent their own.
fn kind(engram: &str) -> Kind {
    match engram {
        "decision" | "architecture" => Kind::Decision,
        "bugfix" => Kind::Bugfix,
        "pattern" | "convention" => Kind::Convention,
        "preference" => Kind::Preference,
        "learning" | "lesson" => Kind::Lesson,
        "constraint" => Kind::Constraint,
        "session_summary" | "summary" => Kind::Summary,
        _ => Kind::Discovery,
    }
}

/// SQLite's form, in UTC, or the usual one.
fn time(text: &str) -> Option<DateTime<Utc>> {
    let sqlite = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").ok().map(|time| time.and_utc());
    sqlite.or_else(|| Some(DateTime::parse_from_rfc3339(text).ok()?.to_utc()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn observation(id: i64, more: Value) -> Value {
        let mut observation = json!({
            "id": id, "sync_id": format!("obs-{id}"), "session_id": "s1", "type": "architecture", "title": "T",
            "content": "C", "project": "api", "scope": "project", "revision_count": 1, "duplicate_count": 1,
            "created_at": "2026-01-02 03:04:05", "updated_at": "2026-02-02T03:04:05Z",
        });
        observation.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        observation
    }

    fn export(observations: &[Value]) -> String {
        json!({
            "version": "0.2.0", "exported_at": "2026-03-01", "prompts": [{}, {}], "relations": null,
            "sessions": [{ "id": "s1", "project": "web", "directory": "/w", "started_at": "" }],
            "observations": observations,
        })
        .to_string()
    }

    #[test]
    fn an_observation_becomes_the_same_memory_every_time() {
        let text = export(&[
            observation(1, json!({ "pinned": true, "topic_key": "a/b" })),
            observation(2, json!({ "scope": "personal", "superseded_by_sync_id": "obs-1" })),
            observation(3, json!({ "project": null })),
            observation(7, json!({ "scope": "global" })),
            observation(4, json!({ "deleted_at": "2026-02-02 00:00:00" })),
            observation(5, json!({ "sync_id": "" })),
            observation(6, json!({ "updated_at": "yesterday" })),
        ]);
        let (archive, left_out) = read(&text, &HashMap::new()).unwrap();
        assert_eq!(read(&text, &HashMap::new()).unwrap().0, archive);
        let names: Vec<_> = archive.projects.iter().map(|project| project.name.as_str()).collect();
        assert_eq!(names, ["api", "web"]);
        let [first, personal, by_session, global] = archive.memories.as_slice() else { panic!("{archive:?}") };
        assert_eq!((first.project_id, first.scope.as_str()), (Some(archive.projects[0].id), "project"));
        assert_eq!(first.created_at.to_rfc3339(), "2026-01-02T03:04:05+00:00");
        let revision = &first.revisions[0];
        assert_eq!((revision.kind.as_str(), revision.topic_key.as_deref()), ("decision", Some("a/b")));
        assert!(revision.pinned);
        for everywhere in [personal, global] {
            assert_eq!((everywhere.project_id, everywhere.scope.as_str()), (None, "global"));
        }
        assert_eq!(personal.revisions[0].expires_at, Some(personal.revisions[0].created_at));
        assert_eq!(by_session.project_id, Some(archive.projects[1].id));
        assert_eq!((left_out.deleted, left_out.prompts, left_out.sessions), (1, 2, 1));
        assert_eq!(left_out.unreadable.len(), 2, "{left_out:?}");

        // An edit in Engram is a new revision of the same memory.
        let edited = export(&[observation(1, json!({ "updated_at": "2026-02-03 00:00:00" }))]);
        let edited = read(&edited, &HashMap::new()).unwrap().0;
        assert_eq!(edited.memories[0].id, first.id);
        assert_ne!(edited.memories[0].revisions[0].revision, revision.revision);
        let unpinned = read(&export(&[observation(1, json!({ "topic_key": "a/b" }))]), &HashMap::new()).unwrap().0;
        assert_ne!(unpinned.memories[0].revisions[0].revision, revision.revision);
    }

    #[test]
    fn a_known_project_takes_the_memories_and_a_mistyped_one_is_an_error() {
        let text = export(&[observation(1, json!({}))]);
        let project = Uuid::from_u128(7);
        let (archive, _) = read(&text, &HashMap::from([("api".into(), project)])).unwrap();
        assert_eq!((archive.projects.len(), archive.memories[0].project_id), (0, Some(project)));
        assert_eq!(read(&text, &HashMap::from([("apy".into(), project)])).unwrap_err().code(), "invalid");
        assert_eq!(read("{\"version\":\"9\"}", &HashMap::new()).unwrap_err().code(), "invalid");
    }
}
