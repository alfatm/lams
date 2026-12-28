//! What a memory is, as callers send and receive it.

use chrono::{DateTime, SubsecRound, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::project::Place;
use crate::{Error, Result};

/// The taught kinds of knowledge. The database keeps the word, so a new kind needs no migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum Kind {
    Decision,
    Bugfix,
    Discovery,
    Convention,
    Preference,
    Lesson,
    Constraint,
    Summary,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Bugfix => "bugfix",
            Self::Discovery => "discovery",
            Self::Convention => "convention",
            Self::Preference => "preference",
            Self::Lesson => "lesson",
            Self::Constraint => "constraint",
            Self::Summary => "summary",
        }
    }
}

/// Where a memory holds. Fixed for its life: knowledge that outgrows its branch is saved anew.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Global,
    Project,
    Branch(String),
    Session(String),
}

impl Scope {
    pub fn of_branch(place: &Place) -> Result<Self> {
        let branch = place.branch.clone().ok_or_else(|| Error::invalid("scope", "no branch is checked out"))?;
        Ok(Self::Branch(branch))
    }

    /// The scope that a record names, if it is one and fits the rest of the record.
    pub(crate) fn named(scope: &str, key: Option<&str>, project: Option<Uuid>) -> Option<Self> {
        match (scope, key, project) {
            ("global", None, None) => Some(Self::Global),
            ("project", None, Some(_)) => Some(Self::Project),
            ("branch", Some(branch), Some(_)) => Some(Self::Branch(branch.into())),
            ("session", Some(session), Some(_)) => Some(Self::Session(session.into())),
            _ => None,
        }
    }

    pub(crate) fn columns(&self) -> (&'static str, Option<&str>) {
        match self {
            Self::Global => ("global", None),
            Self::Project => ("project", None),
            Self::Branch(branch) => ("branch", Some(branch)),
            Self::Session(session) => ("session", Some(session)),
        }
    }
}

/// Where the knowledge came from. Only what is known: nothing here is required.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// The editable part of a memory: each revision holds all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub kind: String,
    pub title: String,
    pub content: String,
    pub topic_key: Option<String>,
    pub pinned: bool,
    pub review_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub source: Source,
    pub author: String,
}

/// What a revision changes; a field left `None` keeps its value.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    pub kind: Option<Kind>,
    pub title: Option<String>,
    pub content: Option<String>,
    pub topic_key: Option<String>,
    pub pinned: Option<bool>,
    pub review_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub clear: Vec<Clearable>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum Clearable {
    TopicKey,
    ReviewAt,
    ExpiresAt,
    File,
    Symbol,
}

impl Changes {
    /// The base with the changes on it. The author and the source are the new revision's own, except that
    /// the file and the symbol the knowledge is about stay until another is named. A symbol goes with its file.
    pub(crate) fn apply(self, base: Draft, source: Source, author: String) -> Draft {
        let keep = |field| !self.clear.contains(&field);
        let same_file = source.file.is_none() || source.file == base.source.file;
        Draft {
            topic_key: self.topic_key.or(base.topic_key.filter(|_| keep(Clearable::TopicKey))),
            review_at: self.review_at.or(base.review_at.filter(|_| keep(Clearable::ReviewAt))),
            expires_at: self.expires_at.or(base.expires_at.filter(|_| keep(Clearable::ExpiresAt))),
            kind: self.kind.map_or(base.kind, |kind| kind.as_str().to_owned()),
            title: self.title.unwrap_or(base.title),
            content: self.content.unwrap_or(base.content),
            pinned: self.pinned.unwrap_or(base.pinned),
            source: Source {
                file: source.file.or(base.source.file.filter(|_| keep(Clearable::File))),
                symbol: source.symbol.or(base.source.symbol.filter(|_| same_file && keep(Clearable::Symbol))),
                ..source
            },
            author,
        }
    }
}

impl Draft {
    /// As exact as the database keeps it, so that it equals what is read back.
    pub(crate) fn rounded(self) -> Self {
        let stored = |time: Option<DateTime<Utc>>| time.map(|time| time.trunc_subsecs(6));
        Self { review_at: stored(self.review_at), expires_at: stored(self.expires_at), ..self }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub revision: Uuid,
    pub parents: Vec<Uuid>,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub content: String,
    pub topic_key: Option<String>,
    pub pinned: bool,
    pub review_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub source: Source,
    pub author: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Memory {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub scope: String,
    pub scope_key: Option<String>,
    /// More than one current revision: they were written apart and somebody has to choose.
    pub conflict: bool,
    pub current: Vec<Revision>,
}

impl From<Revision> for Draft {
    fn from(revision: Revision) -> Self {
        Self {
            kind: revision.kind,
            title: revision.title,
            content: revision.content,
            topic_key: revision.topic_key,
            pinned: revision.pinned,
            review_at: revision.review_at,
            expires_at: revision.expires_at,
            source: revision.source,
            author: revision.author,
        }
    }
}

/// One revision in the history of a memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub revision: Uuid,
    pub parents: Vec<Uuid>,
    pub current: bool,
    pub title: String,
    pub author: String,
    pub created_at: DateTime<Utc>,
}

/// What a write answers with: the ids the next call needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Saved {
    pub id: Uuid,
    pub revision: Uuid,
}
