//! Which project a directory belongs to, told the same way on every host.

use std::path::Path;

use serde::Serialize;
use tokio::process::Command;
use uuid::Uuid;

use crate::{Error, Result};

/// The namespace of project ids made from a remote. Changing it would split every project in two.
const REMOTE_NAMESPACE: Uuid = Uuid::from_u128(0x1f0e_9c52_6a7b_5d43_9e1c_7b2f_4a86_d035);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
}

/// What a directory says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// `host/owner/name` of the `origin` remote, the same for every clone.
    pub remote: Option<String>,
    /// The repository's common Git directory, one for all its worktrees; outside Git, the directory.
    pub path: String,
    pub branch: Option<String>,
    pub commit: Option<String>,
}

impl Place {
    pub async fn of(dir: &Path) -> Result<Self> {
        let unresolved = |reason: String| Error::ProjectUnresolved { path: dir.display().to_string(), reason };
        let dir = dir.canonicalize().map_err(|error| unresolved(error.to_string()))?;
        let Some(git_dir) = git(&dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await? else {
            return Ok(Self { remote: None, path: dir.display().to_string(), branch: None, commit: None });
        };
        let url = git(&dir, &["remote", "get-url", "origin"]).await?;
        Ok(Self {
            remote: url.as_deref().and_then(remote_key),
            path: git_dir,
            branch: git(&dir, &["symbolic-ref", "--short", "-q", "HEAD"]).await?,
            commit: git(&dir, &["rev-parse", "-q", "--verify", "HEAD"]).await?,
        })
    }
}

/// What Git answered, or `None` when it answered with a failure.
async fn git(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
    // Inside a Git hook these name the hook's repository, not the one of `dir`.
    for inherited in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        command.env_remove(inherited);
    }
    let output = command.output().await.map_err(|error| Error::ProjectUnresolved {
        path: dir.display().to_string(),
        reason: format!("git did not run: {error}"),
    })?;
    if !output.status.success() {
        return Ok(None);
    }
    let answer = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(Some(answer).filter(|answer| !answer.is_empty()))
}

/// `host/owner/name`, lowercased, without scheme, user, port and `.git`. `None` for a remote that
/// names a place on this host: such a path means another repository elsewhere.
pub fn remote_key(url: &str) -> Option<String> {
    let url = url.trim();
    let (authority, path) = match url.split_once("://") {
        Some(("file", _)) => return None,
        Some((_, rest)) => rest.split_once('/')?,
        // The scp form, `user@host:path`. A slash before the colon makes it a local path.
        None => url.split_once(':').filter(|(host, _)| !host.contains('/'))?,
    };
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?;
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("{host}/{path}").to_lowercase())
}

/// The project a remote stands for. Computed, not drawn, so hosts that never met agree on it.
pub fn of_remote(key: &str) -> Project {
    let name = key.rsplit('/').next().unwrap_or(key).to_owned();
    Project { id: Uuid::new_v5(&REMOTE_NAMESPACE, key.as_bytes()), name }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_remote_give_one_key() {
        for url in [
            "git@github.com:Acme/Api.git",
            "github.com:acme/api",
            "ssh://git@github.com/acme/api.git",
            "ssh://git@github.com:2222/acme/api",
            "https://github.com/acme/api",
            "https://user:token@github.com/acme/api.git/",
            "https://github.com/acme/api/",
        ] {
            assert_eq!(remote_key(url).as_deref(), Some("github.com/acme/api"), "{url}");
        }
    }

    #[test]
    fn different_repositories_keep_different_keys() {
        assert_eq!(remote_key("git@gitlab.com:acme/api.git").as_deref(), Some("gitlab.com/acme/api"));
        assert_eq!(remote_key("git@github.com:other/api.git").as_deref(), Some("github.com/other/api"));
        assert_eq!(remote_key("https://gitlab.com/group/sub/api").as_deref(), Some("gitlab.com/group/sub/api"));
        assert_ne!(of_remote("github.com/acme/api").id, of_remote("github.com/other/api").id);
    }

    #[test]
    fn a_remote_on_this_host_is_no_identity() {
        for url in ["/srv/git/api.git", "../api", "./a:b/api", "file:///srv/git/api.git", "https://github.com/", ""] {
            assert_eq!(remote_key(url), None, "{url}");
        }
    }

    /// The id is a contract between hosts: a change here splits the memories of every project.
    #[test]
    fn the_id_of_a_remote_is_frozen() {
        assert_eq!(of_remote("github.com/acme/api").id.to_string(), "d6768a74-0387-586a-bc72-95009c96f904");
        assert_eq!(of_remote("github.com/acme/api").name, "api");
    }
}
