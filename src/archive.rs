//! The file that carries memories from one LAMS to another: a JSON object on every line.

use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::without_secrets;
use crate::memory::Revision;
use crate::{Error, Result};

const VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Archive {
    pub projects: Vec<ProjectRecord>,
    pub memories: Vec<MemoryRecord>,
}

/// Paths stay behind: they mean something on their own host only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRecord {
    pub id: Uuid,
    pub name: String,
    pub remotes: Vec<String>,
}

/// A memory with its whole history, or a tombstone without any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRecord {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub scope: String,
    pub scope_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub forgotten_at: Option<DateTime<Utc>>,
    pub revisions: Vec<Revision>,
}

/// A field that is not known here means a newer LAMS, and dropping it would lose something: so it is an error.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    LamsArchive(u32),
    Project(ProjectRecord),
    Memory(MemoryRecord),
    /// How many there were. Without it the file was cut off.
    End {
        projects: usize,
        memories: usize,
    },
}

impl Archive {
    /// Never replaces a file. Only its owner can read the new one.
    pub fn write(self, path: &Path) -> Result<()> {
        let failed = |error: std::io::Error| Error::invalid("file", format!("{}: {error}", path.display()));
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(failed)?;
        let mut out = BufWriter::new(file);
        let end = Line::End { projects: self.projects.len(), memories: self.memories.len() };
        let lines = std::iter::once(Line::LamsArchive(VERSION))
            .chain(self.projects.into_iter().map(Line::Project))
            .chain(self.memories.into_iter().map(Line::Memory))
            .chain(std::iter::once(end));
        for line in lines {
            serde_json::to_writer(&mut out, &line).map_err(|error| failed(error.into()))?;
            out.write_all(b"\n").map_err(failed)?;
        }
        let file = out.into_inner().map_err(|error| failed(error.into_error()))?;
        file.sync_all().map_err(failed)
    }

    pub fn read(text: &str) -> Result<Self> {
        let mut lines = text.lines().enumerate();
        let first = lines.next().and_then(|(_, line)| serde_json::from_str(line).ok());
        match first {
            Some(Line::LamsArchive(VERSION)) => {}
            Some(Line::LamsArchive(other)) => {
                return Err(invalid(format!("it is of version {other}, this LAMS reads version {VERSION}")));
            }
            _ => return Err(invalid("it is not an export of LAMS".into())),
        }
        let mut archive = Self::default();
        let mut ended = false;
        for (index, line) in lines {
            let number = index + 1;
            let line = serde_json::from_str(line)
                .map_err(|error| invalid(format!("line {number}: {}", without_secrets(&error.to_string()))))?;
            match line {
                _ if ended => return Err(invalid(format!("line {number} comes after the end"))),
                Line::LamsArchive(_) => return Err(invalid(format!("line {number} begins another export"))),
                Line::Project(project) => archive.projects.push(project),
                Line::Memory(memory) => archive.memories.push(memory),
                Line::End { projects, memories } => {
                    ended = (projects, memories) == (archive.projects.len(), archive.memories.len());
                }
            }
        }
        if ended { Ok(archive) } else { Err(invalid("a part of it is missing".into())) }
    }
}

fn invalid(reason: String) -> Error {
    Error::invalid("file", reason)
}
