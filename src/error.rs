//! The errors a caller meets. Each has a stable code; the message says what to do next.

use serde_json::{Value, json};
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no memory has the id {0}")]
    NotFound(Uuid),
    #[error("the memory {0} was forgotten: its text is erased and cannot be brought back; save a new memory instead")]
    Forgotten(Uuid),
    #[error(
        "the memory has changed since the revision you expected; read it again and repeat the change on its current revision. Nothing was saved"
    )]
    RevisionConflict { expected: Uuid, current: Vec<Uuid> },
    #[error(
        "the {field} is mostly non-English. Memory is searched by words in English, so this record would not be found \
         and would be saved again as a duplicate. Translate it and retry; keep quoted errors, identifiers and UI \
         strings as they are, in double quotes or backticks. Nothing was saved"
    )]
    NotEnglish { field: &'static str },
    #[error("invalid {field}: {reason}")]
    Invalid { field: &'static str, reason: String },
    #[error("cannot tell which project {path} belongs to: {reason}. Bind it with `lams project bind`")]
    ProjectUnresolved { path: String, reason: String },
    #[error(
        "{path} was bound by hand to the project {bound}, but its remote {remote} leads elsewhere. If it is still that \
         project, run `lams project bind --project {bound}`; if another repository took its place, run `lams project \
         bind {instead}`. The memories of the project left behind stay in it"
    )]
    ProjectAmbiguous { path: String, bound: Uuid, remote: String, instead: String },
    #[error("no project has the id {0}")]
    ProjectNotFound(Uuid),
    #[error("{key} already leads to the project {project}, which holds memories; binding it elsewhere would hide them")]
    ProjectBound { key: String, project: Uuid },
    #[error("the database is unavailable: {0}")]
    DatabaseUnavailable(String),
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

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::Forgotten(_) => "forgotten",
            Self::RevisionConflict { .. } => "revision_conflict",
            Self::NotEnglish { .. } => "not_english",
            Self::Invalid { .. } => "invalid",
            Self::ProjectUnresolved { .. } => "project_unresolved",
            Self::ProjectAmbiguous { .. } => "project_ambiguous",
            Self::ProjectNotFound(_) => "project_not_found",
            Self::ProjectBound { .. } => "project_bound",
            Self::DatabaseUnavailable(_) => "database_unavailable",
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
                error["expected_revision"] = json!(expected);
                error["current_revisions"] = json!(current);
            }
            Self::NotEnglish { field } | Self::Invalid { field, .. } => error["field"] = json!(field),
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
        match error {
            sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Tls(_) => {
                Self::DatabaseUnavailable(error.to_string())
            }
            other => Self::Database(other),
        }
    }
}
