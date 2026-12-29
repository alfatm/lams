//! Who may do what. The owner has the database's address and may do everything; anybody else shows a token.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    Owner {
        name: String,
    },
    /// An agent or a program, known by its token.
    Principal {
        id: Uuid,
        name: String,
    },
    /// Another host, known by its key. With another key it is another host, even under the same name.
    Peer {
        id: Uuid,
        name: String,
        fingerprint: String,
    },
}

impl Caller {
    pub fn name(&self) -> &str {
        match self {
            Self::Owner { name } | Self::Principal { name, .. } | Self::Peer { name, .. } => name,
        }
    }

    pub(crate) fn id(&self) -> Option<Uuid> {
        match self {
            Self::Owner { .. } => None,
            Self::Principal { id, .. } | Self::Peer { id, .. } => Some(*id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Read,
    /// Includes reading.
    Write,
}

impl Level {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// A part of the memory that is granted as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum Area {
    /// The global memories and every project, also those to come.
    All,
    Global,
    Project(Uuid),
}

impl Area {
    pub(crate) const ALL: &'static str = "all";

    pub(crate) fn of_memory(project: Option<Uuid>) -> Self {
        project.map_or(Self::Global, Self::Project)
    }

    pub(crate) fn key(self) -> String {
        match self {
            Self::All => Self::ALL.into(),
            Self::Global => "global".into(),
            Self::Project(id) => id.to_string(),
        }
    }
}

impl From<Area> for String {
    fn from(area: Area) -> Self {
        area.key()
    }
}

impl TryFrom<String> for Area {
    type Error = &'static str;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        match key.as_str() {
            Self::ALL => Ok(Self::All),
            "global" => Ok(Self::Global),
            id => id.parse().map(Self::Project).map_err(|_| "it is no area"),
        }
    }
}

/// Shown once, when the principal is made. The database keeps only its hash.
pub(crate) fn new_token() -> String {
    format!("lams_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// Whether it can be one of ours: a cut or empty file must not become a weak password.
pub(crate) fn is_token(text: &str) -> bool {
    let random = text.trim().strip_prefix("lams_");
    random.is_some_and(|random| random.len() == 64 && random.chars().all(|digit| digit.is_ascii_hexdigit()))
}

/// The token is random, so a plain hash cannot be guessed back.
pub(crate) fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.trim().as_bytes()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
