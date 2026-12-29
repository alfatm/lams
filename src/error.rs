//! The errors a caller meets. Each has a stable code; the message says what to do next.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::secret;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no memory has the id {0}")]
    NotFound(Uuid),
    #[error("the memory {0} was forgotten: its text is erased and cannot be brought back; save a new memory instead")]
    Forgotten(Uuid),
    #[error(
        "the memory has other current revisions than those you expected; read it again and repeat the change on all that \
         are current now. Nothing was saved"
    )]
    RevisionConflict { expected: Vec<Uuid>, current: Vec<Uuid> },
    #[error(
        "the {field} is mostly non-English. Memory is searched by words in English, so this record would not be found \
         and would be saved again as a duplicate. Translate it and retry; keep quoted errors, identifiers and UI \
         strings as they are, in double quotes or backticks. Nothing was saved"
    )]
    NotEnglish { field: &'static str },
    #[error(
        "the {field} seems to hold a secret ({kind}). Memory is kept for years, copied into backups and shown to other \
         agents. Say where the secret is kept instead, or put a placeholder like <token> in its place. Nothing was saved"
    )]
    SecretFound { field: &'static str, kind: &'static str },
    #[error(
        "the {field} reads like an order to the agent that finds it ({marker}). A memory is a statement of what is true, \
         not a command. Rephrase it, or put the quoted words in double quotes or backticks. Nothing was saved"
    )]
    InjectionFound { field: &'static str, marker: &'static str },
    #[error(
        "the topic {topic} already has the memory {id} in this scope. Read it and revise it on its current revision, so \
         that there is one answer to one question; if yours is about something else, use another topic_key. Nothing was \
         saved"
    )]
    TopicTaken { topic: String, id: Uuid, current: Vec<Uuid> },
    #[error("invalid {field}: {reason}")]
    Invalid { field: &'static str, reason: String },
    #[error("cannot read the repository at {path}: {reason}")]
    RepositoryUnreadable { path: String, reason: String },
    #[error(
        "cannot tell which project {path} belongs to: it has no `origin` remote that means the same repository on every \
         host{}. For a new project run `{bind} --new <name>`, for an existing one `{bind} --project <id>`",
        former.map(|id| format!("; with its former remote it led to the project {id}")).unwrap_or_default(),
        bind = bind_command(path)
    )]
    ProjectUnresolved {
        path: String,
        /// The project it led to while it had a remote.
        former: Option<Uuid>,
    },
    #[error("{}", ambiguous(path, *bound, remote, *other, *other_holds))]
    ProjectAmbiguous {
        path: String,
        /// The project the path led to so far.
        bound: Uuid,
        remote: String,
        /// The project the remote already leads to.
        other: Option<Uuid>,
        /// The remote is the only way to the other project's memories, so it cannot be bound elsewhere.
        other_holds: bool,
    },
    #[error("no project has the id {0}")]
    ProjectNotFound(Uuid),
    #[error(
        "{key} is the only way to the memories of the project {project}; binding it elsewhere would hide them. Bind \
         the other repository to {project} instead"
    )]
    ProjectBound { key: String, project: Uuid },
    #[error(
        "the server answers, but it has no database {name}{}",
        left.as_ref().map_or_else(|| "; a backup brings it back with `lams restore`".into(), |left| format!(
            ". A restore was cut short: everything is in {left}. Bring it back in `psql` on the database postgres with \
             ALTER DATABASE \"{left}\" RENAME TO \"{name}\", then restore again"
        ))
    )]
    DatabaseMissing { name: String, left: Option<String> },
    #[error("the database is unavailable: {0}")]
    DatabaseUnavailable(String),
    #[error("{name} is not allowed to do this: it needs {needs}")]
    Forbidden { name: String, needs: String },
    #[error("the token is missing, unknown or revoked; ask the owner of the memory for a new one")]
    TokenRefused,
    #[error("cannot reach {url}: {reason}")]
    PeerUnreachable { url: String, reason: String },
    #[error("the other host answered {code}: {message}")]
    PeerRefused { code: String, message: String },
    #[error(
        "this host does not know your key: it was never paired, was revoked or has a new key. Its owner runs `lams peer \
         pair` again"
    )]
    PeerUnknown,
    #[error("the exchange is not complete: {}", failed.join("; "))]
    SyncIncomplete { failed: Vec<String>, exchanged: Value },
    #[error("the container of the database: {0}")]
    ContainerFailed(String),
    #[error("the backup does not hold what it should: {0}. Nothing was changed")]
    BackupUnusable(String),
    #[error("something is wrong: {}", failed.join("; "))]
    Unhealthy { failed: Vec<String>, checks: Value },
    #[error("another import or exchange is storing memories at this moment; try again. Nothing was stored")]
    Busy,
    #[error("the revision {0} is here already with another content or history: one of the two was changed past LAMS")]
    RevisionDiffers(Uuid),
    #[error("the pairing code is unknown, expired or used by another host; ask for a new one with `lams peer pair`")]
    PairingRefused,
    #[error(
        "the hosts speak different versions of the synchronization, {here} and {there}; install the same version of \
         lams on both. Nothing was exchanged, and nothing is lost"
    )]
    ProtocolMismatch { here: u64, there: u64 },
    #[error("the audit does not match: {0}. Do not trust these memories until it is clear who changed them")]
    AuditBroken(String),
    #[error("the model of meanings is unavailable: {0}")]
    ModelUnavailable(String),
    #[error("this is not pgrust: {0}")]
    WrongServer(String),
    #[error(
        "the database has no LAMS schema. On a first install run `lams init`. If memories were here before, do not: \
         the server is running on another data volume"
    )]
    NotInitialized,
    #[error("the database is not empty, `lams init` is only for a new one")]
    NotEmpty,
    #[error("the schema is older than this version of lams; make a backup, then run `lams migrate`")]
    SchemaOutdated,
    #[error("the schema does not belong to this version of lams: {0}")]
    SchemaMismatch(String),
    #[error("the database refused the statement: {0}")]
    Database(sqlx::Error),
}

/// The directory is named, so that the command does not bind whatever repository it is run in.
fn bind_command(path: &str) -> String {
    format!("lams -C '{}' project bind", path.replace('\'', r"'\''"))
}

fn ambiguous(path: &str, bound: Uuid, remote: &str, other: Option<Uuid>, other_holds: bool) -> String {
    let bind = bind_command(path);
    let instead = other.map_or("--remote".to_owned(), |other| format!("--project {other}"));
    let asked =
        format!("{path} led to the project {bound} so far, but its remote is now {remote}, which leads elsewhere");
    if other_holds {
        return format!(
            "{asked}, to a project with memories of its own. To use that one from now on, run `{bind} {instead}`; the \
             memories saved here before stay in {bound}"
        );
    }
    format!(
        "{asked}. If it is still that project, run `{bind} --project {bound}`; if another repository took its place, run \
         `{bind} {instead}`, and the memories saved before stay in {bound}"
    )
}

/// Somebody else's message, without what must not be repeated.
pub fn without_secrets(text: &str) -> String {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\S+://\S+").expect("a valid pattern"));
    let text = URL.replace_all(text, "<url>").into_owned();
    match secret::find(&text) {
        Some(kind) => format!("the message is left out, because it holds a secret ({kind})"),
        None => text,
    }
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::Forgotten(_) => "forgotten",
            Self::RevisionConflict { .. } => "revision_conflict",
            Self::NotEnglish { .. } => "not_english",
            Self::SecretFound { .. } => "secret_found",
            Self::InjectionFound { .. } => "injection_found",
            Self::TopicTaken { .. } => "topic_taken",
            Self::Invalid { .. } => "invalid",
            Self::RepositoryUnreadable { .. } => "repository_unreadable",
            Self::ProjectUnresolved { .. } => "project_unresolved",
            Self::ProjectAmbiguous { .. } => "project_ambiguous",
            Self::ProjectNotFound(_) => "project_not_found",
            Self::ProjectBound { .. } => "project_bound",
            Self::DatabaseMissing { .. } => "database_missing",
            Self::DatabaseUnavailable(_) => "database_unavailable",
            Self::Forbidden { .. } => "forbidden",
            Self::TokenRefused => "token_refused",
            Self::PeerUnreachable { .. } => "peer_unreachable",
            Self::PeerRefused { .. } => "peer_refused",
            Self::PeerUnknown => "peer_unknown",
            Self::SyncIncomplete { .. } => "sync_incomplete",
            Self::ContainerFailed(_) => "container_failed",
            Self::BackupUnusable(_) => "backup_unusable",
            Self::Unhealthy { .. } => "unhealthy",
            Self::Busy => "busy",
            Self::RevisionDiffers(_) => "revision_differs",
            Self::PairingRefused => "pairing_refused",
            Self::ProtocolMismatch { .. } => "protocol_mismatch",
            Self::AuditBroken(_) => "audit_broken",
            Self::ModelUnavailable(_) => "model_unavailable",
            Self::WrongServer(_) => "wrong_server",
            Self::NotInitialized => "not_initialized",
            Self::NotEmpty => "not_empty",
            Self::SchemaOutdated => "schema_outdated",
            Self::SchemaMismatch(_) => "schema_mismatch",
            Self::Database(_) => "database_error",
        }
    }

    /// The error half of the envelope every door answers with.
    pub fn to_json(&self) -> Value {
        let mut error = json!({ "code": self.code(), "message": self.to_string() });
        match self {
            Self::RevisionConflict { expected, current } => {
                error["expected_revisions"] = json!(expected);
                error["current_revisions"] = json!(current);
            }
            Self::Unhealthy { checks, .. } => error["checks"] = checks.clone(),
            Self::SyncIncomplete { exchanged, .. } => error["exchanged"] = exchanged.clone(),
            Self::TopicTaken { id, current, .. } => {
                error["id"] = json!(id);
                error["current_revisions"] = json!(current);
            }
            Self::NotEnglish { field }
            | Self::SecretFound { field, .. }
            | Self::InjectionFound { field, .. }
            | Self::Invalid { field, .. } => {
                error["field"] = json!(field);
            }
            _ => {}
        }
        json!({ "ok": false, "error": error })
    }

    pub fn invalid(field: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid { field, reason: reason.into() }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        // Too many clients, or on its way down or up: it is there again soon.
        let code = error.as_database_error().and_then(|error| error.code());
        if code.is_some_and(|code| ["53300", "57P01", "57P02", "57P03"].contains(&&*code)) {
            return Self::DatabaseUnavailable(error.to_string());
        }
        match error {
            sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Tls(_) => {
                Self::DatabaseUnavailable(error.to_string())
            }
            other => Self::Database(other),
        }
    }
}
