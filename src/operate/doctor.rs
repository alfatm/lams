//! Looks at everything an installation needs, and says what to do about what it lacks.

use std::path::Path;
use std::time::Duration;

use serde::Serialize;

use super::backup;
use super::container::Container;
use crate::Result;
use crate::config::Access;
use crate::model::{self, Model};
use crate::store::Store;

const BACKUP_AGE_MAX: Duration = Duration::from_secs(7 * 24 * 3600);
/// Below this the database may stop in the middle of a write.
const FREE_MIN_KIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Ok,
    /// Works, but not as well or as safely as it could.
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub verdict: Verdict,
    pub detail: String,
}

fn check(name: &'static str, verdict: Verdict, detail: impl Into<String>) -> Check {
    Check { name, verdict, detail: detail.into() }
}

/// Changes nothing.
pub async fn examine(directory: &Path, access: Result<Access>) -> Vec<Check> {
    let mut checks = vec![container().await];
    checks.extend(free_space().await);
    checks.extend(memory_used().await);
    if let Ok(access) = &access {
        checks.extend(left_beside(access).await);
    }
    let store = async { access?.open().await };
    let store = store.await;
    let model = model::directory().map_err(|error| error.to_string()).and_then(|directory| Model::load(&directory));
    checks.push(match &model {
        Ok(_) => check("model", Verdict::Ok, model::ID),
        Err(reason) => check("model", Verdict::Warning, format!("{reason}. Without it the search goes by words only")),
    });
    match store {
        Ok(store) => {
            checks.push(check("database", Verdict::Ok, "it answers, with the schema of this version"));
            checks.extend(memories(&store, model.is_ok()).await);
        }
        Err(error) => checks.push(check("database", Verdict::Error, error.to_string())),
    }
    checks.push(newest_backup());
    let unfinished = backup::unfinished().unwrap_or_default();
    checks.extend(unfinished.iter().map(|file| {
        check("backup", Verdict::Warning, format!("{} was cut short; delete it, unless one is running", file.display()))
    }));
    let key = directory.join("node.pem");
    if key.exists() {
        checks.push(match crate::peer::Identity::of(directory) {
            Ok(identity) => check("key", Verdict::Ok, identity.fingerprint()),
            Err(error) => check("key", Verdict::Error, error.to_string()),
        });
    }
    checks
}

async fn container() -> Check {
    let state = async {
        let container = Container::find()?;
        Ok::<_, crate::Error>((container.image().await?, container.is_running().await?))
    };
    let state = state.await;
    match state {
        Err(error) => check("container", Verdict::Warning, error.to_string()),
        Ok((None, _)) => {
            check("container", Verdict::Warning, "there is none; run `lams up`, unless pgrust runs elsewhere")
        }
        Ok((Some(_), false)) => {
            check("container", Verdict::Error, "it is stopped; run `lams up`. If it stops again, its log says why")
        }
        Ok((Some(image), true)) if image != Container::pinned_image() => {
            let detail = format!("it runs {image}, this lams was tested with another; run `lams up`");
            check("container", Verdict::Warning, detail)
        }
        Ok((Some(image), true)) => check("container", Verdict::Ok, image),
    }
}

/// Where the database keeps its files. Nothing to tell without a container.
async fn free_space() -> Option<Check> {
    let container = Container::find().ok()?;
    let said = container.exec(&["df", "-Pk", "/var/lib/postgresql/data"], None, None).await.ok()?;
    let free: u64 = said.lines().last()?.split_whitespace().nth(3)?.parse().ok()?;
    let detail = format!("{} MiB are free for the database", free / 1024);
    Some(check("disk", if free < FREE_MIN_KIB { Verdict::Error } else { Verdict::Ok }, detail))
}

/// pgrust 0.3 grows with every connection it has had. The health check in `compose.yaml` restarts it above a limit.
async fn memory_used() -> Option<Check> {
    let container = Container::find().ok()?;
    let said = container.exec(&["cat", "/sys/fs/cgroup/memory.stat"], None, None).await.ok()?;
    let used: u64 = said.lines().find_map(|line| line.strip_prefix("anon "))?.trim().parse().ok()?;
    let limit = container.exec(&["printenv", "LAMS_MEMORY_MAX"], None, None).await;
    let limit = limit.ok().and_then(|limit| limit.parse::<u64>().ok());
    let holds = format!("the database holds {} MiB", used / 1024 / 1024);
    Some(match limit {
        None => {
            check("memory", Verdict::Warning, format!("{holds}, and nothing restarts it when it grows; run `lams up`"))
        }
        Some(limit) => {
            let verdict = if used > limit { Verdict::Warning } else { Verdict::Ok };
            check(
                "memory",
                verdict,
                format!("{holds}; above {} it restarts when nobody is at work", limit / 1024 / 1024),
            )
        }
    })
}

/// They hold every text in full, also those that were forgotten since.
async fn left_beside(access: &Access) -> Option<Check> {
    // Without an answer the check of the database tells why.
    let left = Store::left_beside(&access.options).await.ok()?;
    let detail = format!(
        "a restore or a backup has left {}. When you need nothing from there, drop them with `dropdb` in the container",
        left.join(", ")
    );
    (!left.is_empty()).then(|| check("left_beside", Verdict::Warning, detail))
}

async fn memories(store: &Store, has_model: bool) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(match store.verify(None).await {
        Ok(verified) => {
            let detail = format!("{} entries and {} revisions fit together", verified.entries, verified.revisions);
            check("audit", Verdict::Ok, detail)
        }
        Err(error) => check("audit", Verdict::Error, error.to_string()),
    });
    checks.push(match store.without_meaning().await {
        Ok(0) => check("meanings", Verdict::Ok, "every revision has one"),
        Ok(missing) if has_model => {
            check("meanings", Verdict::Warning, format!("{missing} revisions have none; run `lams reindex`"))
        }
        Ok(missing) => check("meanings", Verdict::Warning, format!("{missing} revisions wait for the model")),
        Err(error) => check("meanings", Verdict::Error, error.to_string()),
    });
    match store.sync_status().await {
        Ok(status) => {
            for peer in status.peers.iter().filter(|peer| peer.state == "paired") {
                let refused = peer.refused.len();
                let detail = match &peer.last_error {
                    Some(error) => format!("{}: {error}", peer.name),
                    None if refused > 0 => {
                        format!("{}: {refused} memories were refused; see `lams sync status`", peer.name)
                    }
                    None => peer.name.clone(),
                };
                let is_fine = peer.last_error.is_none() && refused == 0;
                checks.push(check("peer", if is_fine { Verdict::Ok } else { Verdict::Warning }, detail));
            }
            let waiting = [
                (status.conflicts.len(), "memories with several current revisions; see `lams sync status`"),
                (status.topics_with_several_memories.len(), "topics with several memories; see `lams sync status`"),
                (
                    usize::try_from(status.quarantined).unwrap_or_default(),
                    "records in quarantine; see `lams quarantine list`",
                ),
            ];
            let waiting = waiting.into_iter().filter(|(count, _)| *count > 0);
            checks.extend(waiting.map(|(count, what)| check("decisions", Verdict::Warning, format!("{count} {what}"))));
        }
        Err(error) => checks.push(check("peers", Verdict::Error, error.to_string())),
    }
    checks
}

fn newest_backup() -> Check {
    match backup::newest() {
        Err(error) => check("backup", Verdict::Warning, error.to_string()),
        Ok(None) => check("backup", Verdict::Warning, "there is none in the usual place; run `lams backup`"),
        Ok(Some((file, age))) => {
            let days = age.as_secs() / 86_400;
            let detail = format!("{} is {days} days old", file.display());
            check("backup", if age > BACKUP_AGE_MAX { Verdict::Warning } else { Verdict::Ok }, detail)
        }
    }
}
