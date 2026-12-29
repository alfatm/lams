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
    let names = "SELECT datname FROM pg_database WHERE datname LIKE 'lams%' ORDER BY datname";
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
    let again = restored.again.unwrap();
    assert_eq!((again.forgotten, again.revoked), (1, vec!["stolen".to_owned()]));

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
