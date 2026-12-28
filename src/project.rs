//! Which project a directory belongs to, told the same way on every host.

use std::net::IpAddr;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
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

/// What Git answered, or `None` when there is nothing to answer. Any other failure is an error: a repository
/// that Git refuses to read must not pass for a directory without one.
async fn git(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\S+://\S+").expect("a valid pattern"));
    let failed = |reason: String| Error::ProjectUnresolved { path: dir.display().to_string(), reason };
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args).env("LC_ALL", "C");
    // Inside a Git hook these name the hook's repository, not the one of `dir`.
    for inherited in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        command.env_remove(inherited);
    }
    let output = command.output().await.map_err(|error| failed(format!("git did not run: {error}")))?;
    if output.status.success() {
        let answer = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        return Ok(Some(answer).filter(|answer| !answer.is_empty()));
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    let reason = reason.trim();
    // A broken worktree also says "not a git repository", followed by the path it misses.
    if reason.is_empty() || reason.contains("not a git repository (or any") || reason.contains("No such remote") {
        return Ok(None);
    }
    // A remote's URL may hold a token.
    Err(failed(format!("git refused it: {}", URL.replace_all(reason, "<url>"))))
}

/// `host/owner/name`, lowercased, without scheme, port and `.git`. `None` for an address that means another
/// repository on another host.
pub fn remote_key(url: &str) -> Option<String> {
    let url = url.trim();
    let (authority, path, home) = match url.split_once("://") {
        Some(("file", _)) => return None,
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_once('/')?;
            // Only SSH logs in to a home; in another URL the user part may be a token.
            (authority, path, scheme.ends_with("ssh") && path.starts_with("~/"))
        }
        None => scp_form(url)?,
    };
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (user.split(':').next().unwrap_or(user), host),
        None => ("", authority),
    };
    let host = match host.strip_prefix('[') {
        Some(address) => address.split(']').next()?,
        None => host.split(':').next()?,
    };
    let path = if home { path.strip_prefix("~/").unwrap_or(path) } else { path };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    if host.is_empty() || path.is_empty() || is_loopback(host) {
        return None;
    }
    // `alice@host:api` is in Alice's home, so it is not `bob@host:api`. On a forge everybody is `git`.
    let owner = match (home, user) {
        (false, _) | (true, "git") => String::new(),
        // Whoever is logged in here, and that differs between hosts.
        (true, "") => return None,
        (true, user) => format!("{user}@"),
    };
    Some(format!("{owner}{host}/{path}").to_lowercase())
}

/// `[user@]host:path`, and whether the path starts in the user's home.
fn scp_form(url: &str) -> Option<(&str, &str, bool)> {
    // The colons of an address in brackets do not end it.
    let after_address = url.find(']').unwrap_or(0);
    let colon = after_address + url[after_address..].find(':')?;
    let (authority, path) = (&url[..colon], &url[colon + 1..]);
    // `./a:b` is a local path, `C:/api` a Windows one.
    let local = authority.contains('/') || authority.len() < 2;
    (!local).then_some((authority, path, !path.starts_with('/')))
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback())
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
            "git@github.com:/acme/api",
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
        assert_eq!(remote_key("ssh://git@[2001:db8::1]:22/acme/api").as_deref(), Some("2001:db8::1/acme/api"));
        assert_eq!(remote_key("git@[2001:db8::1]:acme/api").as_deref(), Some("2001:db8::1/acme/api"));
        assert_eq!(remote_key("alice@srv:api.git").as_deref(), Some("alice@srv/api"));
        assert_eq!(remote_key("ssh://bob@srv/~/api.git").as_deref(), Some("bob@srv/api"));
        assert_eq!(remote_key("https://token@srv/~/api").as_deref(), Some("srv/~/api"));
        assert_eq!(remote_key("alice@srv:/git/api").as_deref(), Some("srv/git/api"));
        assert_ne!(of_remote("github.com/acme/api").id, of_remote("github.com/other/api").id);
    }

    #[test]
    fn a_remote_that_differs_between_hosts_is_no_identity() {
        for url in [
            "/srv/git/api.git",
            "../api",
            "./a:b/api",
            "C:/repos/api",
            "srv:api.git",
            "file:///srv/git/api.git",
            "ssh://git@localhost:2222/acme/api.git",
            "http://127.0.0.1:3000/acme/api",
            "git@[::1]:acme/api",
            "https://github.com/",
            "",
        ] {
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
