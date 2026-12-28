//! Which project a directory belongs to, told the same way on every host.

use std::net::IpAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use uuid::Uuid;

use crate::error::without_secrets;
use crate::{Error, Result, secret};

/// The namespace of project ids made from a remote. Changing it would split every project in two.
const REMOTE_NAMESPACE: Uuid = Uuid::from_u128(0x1f0e_9c52_6a7b_5d43_9e1c_7b2f_4a86_d035);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
}

/// What a directory says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// `host/owner/name` of the `origin` remote, the same for every clone.
    pub remote: Option<String>,
    /// The main checkout, one for all its worktrees; outside Git, the directory. The same before and after
    /// `git init`, so a binding by hand is not forgotten there.
    pub path: String,
    pub branch: Option<String>,
    pub commit: Option<String>,
}

impl Place {
    pub async fn of(dir: &Path) -> Result<Self> {
        let dir =
            dir.canonicalize().map_err(|error| Error::invalid("directory", format!("{}: {error}", dir.display())))?;
        let Some(git_dir) = git(&dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await? else {
            return Ok(Self { remote: None, path: dir.display().to_string(), branch: None, commit: None });
        };
        let path = match git_dir.strip_suffix("/.git") {
            Some("") => "/".to_owned(),
            Some(checkout) => checkout.to_owned(),
            None => git_dir,
        };
        let url = git(&dir, &["remote", "get-url", "origin"]).await?;
        let remote = url.as_deref().and_then(remote_key);
        if let Some(kind) = remote.as_deref().and_then(secret::find) {
            return Err(Error::SecretFound { field: "origin", kind });
        }
        Ok(Self {
            remote,
            path,
            branch: git(&dir, &["symbolic-ref", "--short", "-q", "HEAD"]).await?,
            commit: git(&dir, &["rev-parse", "-q", "--verify", "HEAD"]).await?,
        })
    }
}

/// What Git answered, or `None` when there is nothing to answer. Any other failure is an error: a repository
/// that Git refuses to read must not pass for a directory without one.
async fn git(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    let failed = |reason: String| Error::RepositoryUnreadable { path: dir.display().to_string(), reason };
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
    Err(failed(without_secrets(reason)))
}

/// Forges where `Acme/API` and `acme/api` are one repository. Elsewhere they may be two.
const CASELESS_FORGES: [&str; 4] = ["github.com", "gitlab.com", "bitbucket.org", "codeberg.org"];

/// `host/owner/name` without scheme, user and `.git`. `None` for an address that means another
/// repository on another host.
pub fn remote_key(url: &str) -> Option<String> {
    let url = url.trim();
    // Another port of a web server is another server; SSH is only another door to the same one.
    let web_port = match url.split_once("://") {
        Some(("https", _)) => Some("443"),
        Some(("http", _)) => Some("80"),
        _ => None,
    };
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
    let (host, port) = match host.strip_prefix('[') {
        Some(address) => address.split_once(']')?,
        None => host.split_at(host.find(':').unwrap_or(host.len())),
    };
    let host = host.trim_end_matches('.').to_lowercase();
    let port = port.trim_start_matches(':');
    // A query is no part of a repository's name, and it may hold a token.
    let path = if web_port.is_some() { path.split(['?', '#']).next().unwrap_or(path) } else { path };
    let is_forge = CASELESS_FORGES.contains(&host.as_str());
    let port = match web_port {
        Some(usual) if !port.is_empty() && port != usual => format!(":{port}"),
        _ => String::new(),
    };
    let path = if home { path.strip_prefix("~/").unwrap_or(path) } else { path };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    if path.is_empty() || !is_the_same_everywhere(&host) {
        return None;
    }
    // `alice@host:api` is in Alice's home, so it is not `bob@host:api`. A forge has no homes.
    let owner = match (home && !is_forge, user) {
        (false, _) | (true, "git") => String::new(),
        // Whoever is logged in here, and that differs between hosts.
        (true, "") => return None,
        (true, user) => format!("{user}@"),
    };
    let path = if is_forge { path.to_lowercase() } else { path.to_owned() };
    Some(format!("{owner}{host}{port}/{path}"))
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

/// A name without a dot is `localhost`, an alias from `~/.ssh/config` or a machine of the local network.
fn is_the_same_everywhere(host: &str) -> bool {
    if let Ok(address) = host.parse::<IpAddr>() {
        let address = address.to_canonical();
        return !address.is_loopback() && !address.is_unspecified();
    }
    // `127.1` is no address to Rust, but it is one to Git.
    let short_address = host.chars().all(|c| c.is_ascii_digit() || c == '.');
    host.contains('.') && !short_address && !host.ends_with(".localhost")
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
            "https://github.com:443/acme/api",
            "https://GitHub.com./acme/api",
            "token@github.com:acme/api",
            "https://github.com/acme/api.git?private_token=x",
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
        assert_eq!(remote_key("alice@srv.example:api.git").as_deref(), Some("alice@srv.example/api"));
        assert_eq!(remote_key("ssh://bob@srv.example/~/api.git").as_deref(), Some("bob@srv.example/api"));
        assert_eq!(remote_key("https://token@srv.example/~/api").as_deref(), Some("srv.example/~/api"));
        assert_eq!(remote_key("alice@srv.example:/git/Api").as_deref(), Some("srv.example/git/Api"));
        assert_eq!(remote_key("http://git.example:3000/a/b").as_deref(), Some("git.example:3000/a/b"));
        assert_eq!(remote_key("ssh://git@git.example:2222/a/b").as_deref(), Some("git.example/a/b"));
        assert_ne!(of_remote("github.com/acme/api").id, of_remote("github.com/other/api").id);
    }

    #[test]
    fn a_remote_that_differs_between_hosts_is_no_identity() {
        for url in [
            "/srv/git/api.git",
            "../api",
            "./a:b/api",
            "C:/repos/api",
            "srv.example:api.git",
            "git@work:acme/api",
            "http://nas/acme/api",
            "http://0.0.0.0:3000/acme/api",
            "http://127.1/acme/api",
            "http://localhost./acme/api",
            "http://git.localhost/acme/api",
            "http://[::ffff:127.0.0.1]/acme/api",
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
