//! Backup and restore, with the container that `scripts/test.sh` runs.

mod common;

use common::{database, draft, nowhere, retitle, sql, url};
use lams::Error;
use lams::access::{Area, Level};
use lams::memory::Scope;
use lams::operate::backup::{backup, restore};
use lams::operate::container::Container;
use lams::store::Store;
use serde_json::Value;
use sqlx::postgres::PgConnectOptions;

async fn databases(options: &PgConnectOptions) -> Vec<String> {
    let names = "SELECT datname FROM pg_database WHERE datname LIKE 't\\_%' ORDER BY datname";
    sqlx::query_scalar(names).fetch_all(&mut sql(options).await).await.unwrap()
}

#[tokio::test]
async fn a_restored_backup_has_everything_but_what_was_forgotten_and_revoked_since() {
    let (options, store) = database().await;
    let container = Container::find().unwrap();
    let save = async |title: &str| store.save(&nowhere(), &Scope::Global, &draft(title)).await.unwrap();
    let (kept, doomed) = (save("Kept").await, save("Doomed").await);
    for name in ["trusted", "stolen"] {
        store.enroll(name, &format!("lams_{}", name.repeat(9)), Some((Area::All, Level::Read))).await.unwrap();
    }
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("a/lams.dump");
    let made = backup(&container, &options, Some(file.clone())).await.unwrap();
    assert_eq!((made.verified.revisions, made.bytes), (2, std::fs::metadata(&file).unwrap().len()));
    assert_eq!(made.verified, store.verify(None).await.unwrap());
    // It never takes the place of another one.
    assert_eq!(backup(&container, &options, Some(file.clone())).await.unwrap_err().code(), "invalid");
    assert_eq!(std::fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);

    let revised = retitle(&store, kept.id, kept.revision, "Changed later").await.unwrap();
    store.forget(doomed.id, &[doomed.revision]).await.unwrap();
    store.revoke("stolen").await.unwrap();
    let later = save("Later").await;
    // The connections of the agents stay open meanwhile.
    let restored = restore(&container, &options, &file).await.unwrap();
    assert_eq!((restored.forgotten, restored.not_repeated), (1, vec![]));

    let now = Store::open(options.clone()).await.unwrap();
    assert_eq!(now.get(kept.id).await.unwrap().current[0].title, "Kept");
    assert_eq!(now.get(doomed.id).await.unwrap_err().code(), "forgotten");
    assert_eq!(now.get(later.id).await.unwrap_err().code(), "not_found");
    let revoked = now.principals().await.unwrap().into_iter().filter(|known| known.revoked);
    assert_eq!(revoked.map(|known| known.name).collect::<Vec<_>>(), ["stolen"]);
    now.verify(Some(&made.verified.head)).await.unwrap();
    // The former one is still there.
    let former = Store::open(options.clone().database(&restored.replaced.unwrap())).await.unwrap();
    assert_eq!(former.get(kept.id).await.unwrap().current[0].revision, revised.revision);
}

/// The health check restarts a server that has grown, unless somebody holds a lock.
#[tokio::test]
async fn a_backup_holds_a_lock_also_between_its_steps() {
    let (options, _) = database().await;
    let name = options.get_database().unwrap().to_owned();
    let mut watcher = sql(&options.clone().database("postgres")).await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("lams.dump");
    let container = Container::find().unwrap();
    let done = std::cell::Cell::new(false);
    let backing_up = async {
        backup(&container, &options, Some(file)).await.unwrap();
        done.set(true);
    };
    let watching = async {
        let mut seen = 0;
        while !done.get() {
            // Its own database is there from the second step to the last.
            let (copy, held): (bool, bool) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM pg_database WHERE starts_with(datname::text, $1 || '_check_')), \
             EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
             AND (classid::bigint << 32) | objid::bigint = hashtextextended('backup ' || $1, 0))",
            )
            .bind(&name)
            .fetch_one(&mut watcher)
            .await
            .unwrap();
            assert!(held || !copy);
            seen += usize::from(copy && held);
        }
        seen
    };
    let ((), seen) = tokio::join!(backing_up, watching);
    assert!(seen > 0);
}

#[tokio::test]
async fn a_newer_backup_over_an_older_database_keeps_its_own_rights() {
    let (options, store) = database().await;
    let container = Container::find().unwrap();
    for name in ["stolen", "gone"] {
        store.enroll(name, &format!("lams_{}", name.repeat(9)), Some((Area::All, Level::Read))).await.unwrap();
    }
    let directory = tempfile::tempdir().unwrap();
    let (older, newer) = (directory.path().join("1.dump"), directory.path().join("2.dump"));
    backup(&container, &options, Some(older.clone())).await.unwrap();
    store.revoke("stolen").await.unwrap();
    backup(&container, &options, Some(newer.clone())).await.unwrap();
    restore(&container, &options, &older).await.unwrap();
    // As if everything since the older backup had been lost: the database no longer knows of the revocation.
    let sql_all = "UPDATE principal SET revoked_at = NULL";
    sqlx::query(sql_all).execute(&mut sql(&options).await).await.unwrap();
    Store::open(options.clone()).await.unwrap().revoke("gone").await.unwrap();
    let restored = restore(&container, &options, &newer).await.unwrap();
    assert!(restored.not_repeated[0].contains("has not gone on"), "{:?}", restored.not_repeated);
    let now = Store::open(options.clone()).await.unwrap().principals().await.unwrap();
    assert!(now.iter().all(|principal| principal.revoked), "{now:?}");
}

/// Also when the texts of the present database can no longer be read, which is a reason to restore.
#[tokio::test]
async fn rights_and_removals_stay_as_they_were_before_the_restore() {
    let (options, store) = database().await;
    let container = Container::find().unwrap();
    let token = |name: &str| format!("lams_{}", name.repeat(43)[..43].to_owned());
    store.enroll("a", &token("a"), Some((Area::All, Level::Write))).await.unwrap();
    store.add_peer("laptop", "https://192.0.2.1:5444", "stolen", Area::All, Level::Write).await.unwrap();
    let doomed = store.save(&nowhere(), &Scope::Global, &draft("Doomed")).await.unwrap();
    for title in ["Лампа", "Фонарь"] {
        let (_, there) = database().await;
        there.save(&nowhere(), &Scope::Global, &draft("Lantern")).await.unwrap();
        let mut archive = there.export().await.unwrap();
        archive.memories[0].revisions[0].title = title.repeat(3);
        assert_eq!(store.import(&archive, false).await.unwrap().quarantined, 1);
    }
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("lams.dump");
    backup(&container, &options, Some(file.clone())).await.unwrap();

    store.grant("a", Area::All, None).await.unwrap();
    store.grant("a", Area::Global, Some(Level::Read)).await.unwrap();
    store.enroll("b", &token("b"), Some((Area::Global, Level::Read))).await.unwrap();
    let code = store.invite("laptop", Area::Global, Level::Read).await.unwrap();
    store.join(&code, "its new key").await.unwrap();
    store.forget(doomed.id, &[doomed.revision]).await.unwrap();
    let waiting = store.quarantined().await.unwrap();
    // A refused attempt is in the log as well.
    let agent = Store::open(options.clone()).await.unwrap().sign_in(&token("b")).await.unwrap();
    assert_eq!(agent.drop_held(waiting[1].id).await.unwrap_err().code(), "forbidden");
    store.drop_held(waiting[0].id).await.unwrap();
    store.accept(waiting[1].id, None).await.unwrap();
    sqlx::query("UPDATE revision SET source = '[]'").execute(&mut sql(&options).await).await.unwrap();

    let restored = restore(&container, &options, &file).await.unwrap();
    assert_eq!(restored.forgotten, 1);
    // It says that it is damaged.
    assert!(matches!(&restored.not_repeated[..], [one] if one.contains("damaged")), "{:?}", restored.not_repeated);
    let now = Store::open(options.clone()).await.unwrap();
    let grants: Vec<(String, String, String)> = now
        .principals()
        .await
        .unwrap()
        .into_iter()
        .flat_map(|known| known.grants.into_iter().map(move |grant| (known.name.clone(), grant.area, grant.level)))
        .collect();
    let read = |name: &str| (name.to_owned(), "global".to_owned(), "read".to_owned());
    assert_eq!(grants, [read("a"), read("b"), read("laptop")]);
    Store::open(options.clone()).await.unwrap().sign_in(&token("b")).await.unwrap();
    Store::open(options.clone()).await.unwrap().as_peer("its new key").await.unwrap();
    let stolen = Store::open(options.clone()).await.unwrap().as_peer("stolen").await;
    assert_eq!(stolen.unwrap_err().code(), "peer_unknown");
    // The accepted one waits again: its memory is not in the backup. The dropped one is erased.
    let again = now.quarantined().await.unwrap();
    assert_eq!(again.iter().map(|held| held.id).collect::<Vec<_>>(), [waiting[1].id]);

    // Once more, over rights that contradict each other: whoever is revoked stays out all the same.
    now.revoke("a").await.unwrap();
    let twice = "ALTER TABLE access_grant DROP CONSTRAINT access_grant_pkey; \
                 INSERT INTO access_grant SELECT * FROM access_grant";
    sqlx::raw_sql(twice).execute(&mut sql(&options).await).await.unwrap();
    let restored = restore(&container, &options, &file).await.unwrap();
    assert!(restored.not_repeated.iter().any(|one| one.contains("except for who was revoked")), "{restored:?}");
    let now = Store::open(options.clone()).await.unwrap();
    let revoked = now.principals().await.unwrap().into_iter().filter(|known| known.revoked);
    assert_eq!(revoked.map(|known| known.name).collect::<Vec<_>>(), ["a"]);
    let again = now.quarantined().await.unwrap();
    assert_eq!(again.iter().map(|held| held.id).collect::<Vec<_>>(), [waiting[1].id]);
}

#[tokio::test]
async fn a_restore_that_was_cut_short_is_not_taken_for_an_empty_start() {
    let (options, store) = database().await;
    let container = Container::find().unwrap();
    let doomed = store.save(&nowhere(), &Scope::Global, &draft("Doomed")).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("lams.dump");
    backup(&container, &options, Some(file.clone())).await.unwrap();
    store.forget(doomed.id, &[doomed.revision]).await.unwrap();
    drop(store);
    let name = options.get_database().unwrap().to_owned();
    let left = format!("{name}_aside_270101000000_abcd");
    let mut beside = sql(&options.clone().database("postgres")).await;
    let end = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1";
    sqlx::query(end).bind(&name).execute(&mut beside).await.unwrap();
    let rename = |from: &str, to: &str| sqlx::AssertSqlSafe(format!("ALTER DATABASE {from} RENAME TO {to}"));
    sqlx::query(rename(&name, &left)).execute(&mut beside).await.unwrap();

    let refused = restore(&container, &options, &file).await.unwrap_err();
    assert!(refused.code() == "database_missing" && refused.to_string().contains(&left), "{refused}");
    assert_eq!(Store::open(options.clone()).await.unwrap_err().code(), "database_missing");
    sqlx::query(rename(&left, &name)).execute(&mut beside).await.unwrap();

    let (one, other) = tokio::join!(restore(&container, &options, &file), restore(&container, &options, &file));
    let (done, refused) = if one.is_ok() { (one, other) } else { (other, one) };
    assert_eq!((done.unwrap().forgotten, refused.unwrap_err().code()), (1, "busy"));
    let left = databases(&options).await.into_iter().filter(|other| other.starts_with(&format!("{name}_")));
    assert_eq!(left.count(), 1);
}

#[tokio::test]
async fn a_damaged_backup_changes_nothing() {
    let (options, store) = database().await;
    let container = Container::find().unwrap();
    let saved = store.save(&nowhere(), &Scope::Global, &draft("One")).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("lams.dump");
    backup(&container, &options, Some(file.clone())).await.unwrap();
    let whole = std::fs::read(&file).unwrap();
    let cut = directory.path().join("cut.dump");
    std::fs::write(&cut, &whole[..whole.len() / 2]).unwrap();
    assert_eq!(restore(&container, &options, &cut).await.unwrap_err().code(), "backup_unusable");
    // A sound file of a database that somebody changed past LAMS.
    sqlx::query("UPDATE revision SET title = 'Forged'").execute(&mut sql(&options).await).await.unwrap();
    let forged = directory.path().join("forged.dump");
    let refused = backup(&container, &options, Some(forged.clone())).await.unwrap_err();
    assert!(matches!(refused, Error::BackupUnusable(_)) && !forged.exists(), "{refused}");
    store.get(saved.id).await.unwrap();
    // The way back after such damage.
    let restored = restore(&container, &options, &file).await.unwrap();
    let now = Store::open(options.clone()).await.unwrap();
    assert_eq!(now.get(saved.id).await.unwrap().current[0].title, "One");
    assert!(databases(&options).await.contains(&restored.replaced.unwrap()));
}

#[tokio::test]
async fn the_doctor_names_what_is_missing() {
    let (options, store) = database().await;
    store.save(&nowhere(), &Scope::Global, &draft("One")).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let doctor = |url: &str| -> Value {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_lams"))
            .args(["doctor", "--database-url", url])
            .env("LAMS_CONFIG_DIR", directory.path())
            .env("LAMS_BACKUP_DIR", directory.path())
            .env("LAMS_MODEL_DIR", "/nowhere")
            .env_remove("LAMS_TOKEN")
            .output()
            .unwrap();
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let verdict = |checks: &Value, name: &str| {
        let found = checks.as_array().unwrap().iter().find(|check| check["name"] == name);
        found.unwrap_or_else(|| panic!("no {name} in {checks}"))["verdict"].as_str().unwrap().to_owned()
    };
    let healthy = doctor(&url(&options));
    let checks = &healthy["data"]["checks"];
    for (name, expected) in [
        ("database", "ok"),
        ("audit", "ok"),
        ("disk", "ok"),
        ("memory", "ok"),
        ("model", "warning"),
        ("meanings", "warning"),
        ("backup", "warning"),
    ] {
        assert_eq!(verdict(checks, name), expected, "{name}: {checks}");
    }
    let sick = doctor("postgres://lams:hunter2@127.0.0.1:1/lams");
    assert_eq!(sick["error"]["code"], "unhealthy");
    assert_eq!(verdict(&sick["error"]["checks"], "database"), "error");
    assert!(!sick.to_string().contains("hunter2"));
}
