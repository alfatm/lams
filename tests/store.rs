//! The store against a real pgrust. Run with `just test`, which starts one.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;

use lams::memory::{Changes, Clearable, Draft, Kind, Scope, Source};
use lams::project::Place;
use lams::store::{Binding, Store};
use lams::{Error, Result};
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions, Executor, PgConnection};
use uuid::Uuid;

/// An empty database of this test's own. The server is a throwaway, so nothing drops it.
async fn empty_database() -> PgConnectOptions {
    let url = std::env::var("LAMS_TEST_DATABASE_URL").expect("run the tests with `just test`");
    let server = PgConnectOptions::from_str(&url).unwrap();
    let name = format!("t_{}", Uuid::new_v4().simple());
    let mut connection = server.connect().await.unwrap();
    connection.execute(AssertSqlSafe(format!("CREATE DATABASE {name}"))).await.unwrap();
    server.database(&name)
}

async fn database() -> (PgConnectOptions, Store) {
    let options = empty_database().await;
    Store::init(&options).await.unwrap();
    let store = Store::open(options.clone()).await.unwrap();
    (options, store)
}

async fn sql(options: &PgConnectOptions) -> PgConnection {
    options.connect().await.unwrap()
}

fn draft(title: &str) -> Draft {
    Draft {
        kind: Kind::Decision.as_str().into(),
        title: title.into(),
        content: "Keep the token in the keyring".into(),
        topic_key: Some("auth/token".into()),
        pinned: false,
        review_at: None,
        expires_at: "2030-01-01T00:00:00Z".parse().ok(),
        source: Source { file: Some("src/auth.rs".into()), ..Source::default() },
        author: "alice".into(),
    }
}

async fn retitle(store: &Store, id: Uuid, expected: Uuid, title: &str) -> Result<lams::memory::Saved> {
    let changes = Changes { title: Some(title.into()), ..Changes::default() };
    store.revise(id, expected, changes, Source::default(), "bob".into()).await
}

fn git(dir: &Path, args: &[&str]) {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"];
    let done = Command::new("git").arg("-C").arg(dir).args(identity).args(args).output().unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

fn repository(dir: &Path, remote: Option<&str>) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
    if let Some(remote) = remote {
        git(dir, &["remote", "add", "origin", remote]);
    }
}

async fn whole_life(store: &Store) {
    let place = |remote: &str| Place { remote: Some(remote.into()), path: "/x".into(), branch: None, commit: None };
    let project = store.resolve(&place("host/acme/api")).await.unwrap();
    assert_eq!(store.resolve(&place("host/acme/api")).await.unwrap(), project);

    let first = store.save(&Scope::Branch(project.id, "main".into()), &draft("One")).await.unwrap();
    let read = store.get(first.id).await.unwrap();
    assert_eq!(
        (read.project_id, read.scope.as_str(), read.scope_key.as_deref()),
        (Some(project.id), "branch", Some("main"))
    );
    assert!(!read.conflict);
    let [saved] = read.current.as_slice() else { panic!("{read:?}") };
    assert_eq!((saved.revision, saved.title.as_str(), saved.author.as_str()), (first.revision, "One", "alice"));
    assert_eq!(saved.source.file.as_deref(), Some("src/auth.rs"));
    assert!(saved.parents.is_empty());

    let changes = Changes { title: Some("Two".into()), clear: vec![Clearable::ExpiresAt], ..Changes::default() };
    let second = store.revise(first.id, first.revision, changes, Source::default(), "bob".into()).await.unwrap();
    let read = store.get(first.id).await.unwrap();
    let [revised] = read.current.as_slice() else { panic!("{read:?}") };
    assert_eq!((revised.revision, revised.title.as_str(), revised.author.as_str()), (second.revision, "Two", "bob"));
    assert_eq!(revised.parents, [first.revision]);
    assert_eq!((&revised.content, &revised.topic_key), (&saved.content, &saved.topic_key));
    assert_eq!(revised.expires_at, None);

    let stale = retitle(store, first.id, first.revision, "Three").await.unwrap_err();
    assert!(matches!(stale, Error::RevisionConflict { current, .. } if current == [second.revision]));
    let stale = store.forget(first.id, first.revision).await.unwrap_err();
    assert_eq!(stale.code(), "revision_conflict");
    store.forget(first.id, second.revision).await.unwrap();
    assert_eq!(store.get(first.id).await.unwrap_err().code(), "forgotten");
}

/// A plan that pgrust refuses, or a plan that changes the answer.
#[tokio::test]
async fn every_statement_runs_under_every_plan() {
    let (options, store) = database().await;
    let place = Place { remote: None, path: "/seed".into(), branch: None, commit: None };
    let project = store.bind(&place, Binding::New("seed".into())).await.unwrap();
    for n in 0..200 {
        let saved = store.save(&Scope::Project(project.id), &draft(&format!("Seed {n}"))).await.unwrap();
        if n % 3 == 0 {
            retitle(&store, saved.id, saved.revision, "Seed again").await.unwrap();
        }
    }
    sql(&options).await.execute("ANALYZE").await.unwrap();
    for mode in ["force_custom_plan", "force_generic_plan"] {
        for off in [
            &[][..],
            &["nestloop"],
            &["hashjoin"],
            &["mergejoin"],
            &["seqscan"],
            &["indexscan"],
            &["bitmapscan"],
            &["sort"],
            &["nestloop", "hashjoin"],
            &["hashjoin", "mergejoin"],
            &["seqscan", "bitmapscan"],
            &["indexscan", "bitmapscan"],
        ] {
            println!("{mode}, off: {off:?}");
            let settings = off.iter().map(|name| (format!("enable_{name}"), "off"));
            let planned = options.clone().options([("plan_cache_mode", mode)]).options(settings);
            let applied: String =
                sqlx::query_scalar("SHOW plan_cache_mode").fetch_one(&mut sql(&planned).await).await.unwrap();
            assert_eq!(applied, mode);
            whole_life(&Store::open(planned).await.unwrap()).await;
        }
    }
}

#[tokio::test]
async fn of_concurrent_revisions_one_wins() {
    let (_, store) = database().await;
    let saved = store.save(&Scope::Global, &draft("Start")).await.unwrap();
    let writers = (0..16).map(|n| {
        let store = store.clone();
        tokio::spawn(async move { retitle(&store, saved.id, saved.revision, &format!("Writer {n}")).await })
    });
    let mut won = Vec::new();
    for writer in writers.collect::<Vec<_>>() {
        match writer.await.unwrap() {
            Ok(saved) => won.push(saved.revision),
            Err(error) => assert_eq!(error.code(), "revision_conflict"),
        }
    }
    let current: Vec<Uuid> = store.get(saved.id).await.unwrap().current.iter().map(|r| r.revision).collect();
    assert_eq!(won.len(), 1);
    assert_eq!(current, won);
}

#[tokio::test]
async fn forget_erases_the_text_of_every_revision_and_leaves_a_tombstone() {
    let (options, store) = database().await;
    let saved = store.save(&Scope::Global, &draft("Secret plan")).await.unwrap();
    let revised = retitle(&store, saved.id, saved.revision, "Better plan").await.unwrap();
    let other = store.save(&Scope::Global, &draft("Other")).await.unwrap();
    store.forget(saved.id, revised.revision).await.unwrap();

    let mut connection = sql(&options).await;
    let left: Vec<Uuid> =
        sqlx::query_scalar("SELECT memory_id FROM revision").fetch_all(&mut connection).await.unwrap();
    assert_eq!(left, [other.id]);
    let tombstones: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM memory WHERE forgotten_at IS NOT NULL")
        .fetch_all(&mut connection)
        .await
        .unwrap();
    assert_eq!(tombstones, [saved.id]);

    assert_eq!(retitle(&store, saved.id, revised.revision, "Back").await.unwrap_err().code(), "forgotten");
    store.forget(saved.id, revised.revision).await.unwrap();
    assert_eq!(store.forget(Uuid::new_v4(), revised.revision).await.unwrap_err().code(), "not_found");
}

#[tokio::test]
async fn two_current_revisions_are_shown_as_a_conflict_and_block_a_blind_change() {
    let (options, store) = database().await;
    let saved = store.save(&Scope::Global, &draft("Here")).await.unwrap();
    // What a synchronization will do: a revision written apart from the current one.
    let apart = Uuid::now_v7();
    let mut connection = sql(&options).await;
    sqlx::query(
        "INSERT INTO revision (id, memory_id, type, title, content, pinned, source, author) \
         VALUES ($1, $2, 'decision', 'There', 'x', false, '{}', 'peer')",
    )
    .bind(apart)
    .bind(saved.id)
    .execute(&mut connection)
    .await
    .unwrap();
    sqlx::query("INSERT INTO memory_head VALUES ($1, $2)")
        .bind(saved.id)
        .bind(apart)
        .execute(&mut connection)
        .await
        .unwrap();

    let read = store.get(saved.id).await.unwrap();
    assert!(read.conflict);
    let titles: BTreeSet<&str> = read.current.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(titles, BTreeSet::from(["Here", "There"]));
    let refused = retitle(&store, saved.id, saved.revision, "Mine").await.unwrap_err();
    assert!(matches!(refused, Error::RevisionConflict { current, .. } if current == [saved.revision, apart]));
}

#[tokio::test]
async fn a_refused_write_leaves_nothing() {
    let (options, store) = database().await;
    let saved = store.save(&Scope::Global, &draft("Start")).await.unwrap();
    assert_eq!(store.save(&Scope::Global, &draft("Гонка токена")).await.unwrap_err().code(), "not_english");
    assert_eq!(retitle(&store, saved.id, saved.revision, "Гонка").await.unwrap_err().code(), "not_english");
    assert_eq!(retitle(&store, saved.id, saved.revision, "Start").await.unwrap_err().code(), "invalid");
    let nowhere = Scope::Project(Uuid::new_v4());
    assert_eq!(store.save(&nowhere, &draft("Lost")).await.unwrap_err().code(), "project_not_found");
    let counts: (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM memory), (SELECT count(*) FROM revision)")
        .fetch_one(&mut sql(&options).await)
        .await
        .unwrap();
    assert_eq!(counts, (1, 1));
    assert_eq!(store.get(saved.id).await.unwrap().current[0].revision, saved.revision);
}

#[tokio::test]
async fn clones_and_worktrees_share_a_project_and_namesakes_do_not() {
    let (_, here) = database().await;
    let (_, there) = database().await;
    let root = tempfile::tempdir().unwrap();
    let at = |name: &str| root.path().join(name);
    repository(&at("one/api"), Some("git@github.com:acme/api.git"));
    repository(&at("two/clone"), Some("https://github.com/Acme/API"));
    repository(&at("three/api"), Some("git@github.com:other/api.git"));
    git(&at("one/api"), &["worktree", "add", "-q", "-b", "side", at("tree").to_str().unwrap()]);

    let place = Place::of(&at("one/api")).await.unwrap();
    let project = here.resolve(&place).await.unwrap();
    assert_eq!((project.name.as_str(), place.branch.as_deref()), ("api", Some("main")));
    // Another host, which never met this one.
    assert_eq!(there.resolve(&Place::of(&at("two/clone")).await.unwrap()).await.unwrap(), project);
    let tree = Place::of(&at("tree")).await.unwrap();
    assert_eq!((here.resolve(&tree).await.unwrap(), tree.branch.as_deref()), (project.clone(), Some("side")));
    let namesake = here.resolve(&Place::of(&at("three/api")).await.unwrap()).await.unwrap();
    assert_ne!(namesake.id, project.id);
}

#[tokio::test]
async fn a_repository_without_a_remote_is_bound_by_hand_and_keeps_its_project() {
    let (_, store) = database().await;
    let root = tempfile::tempdir().unwrap();
    let local = root.path().join("api");
    repository(&local, None);
    let place = Place::of(&local).await.unwrap();
    assert_eq!(store.resolve(&place).await.unwrap_err().code(), "project_unresolved");
    let project = store.bind(&place, Binding::New("Local api".into())).await.unwrap();
    assert_eq!(store.resolve(&place).await.unwrap(), project);

    git(&local, &["remote", "add", "origin", "git@github.com:acme/api.git"]);
    assert_eq!(store.resolve(&Place::of(&local).await.unwrap()).await.unwrap(), project);
    // Another clone of the new remote joins it.
    let clone = root.path().join("clone");
    repository(&clone, Some("https://github.com/acme/api.git"));
    assert_eq!(store.resolve(&Place::of(&clone).await.unwrap()).await.unwrap(), project);
}

#[tokio::test]
async fn a_binding_moves_until_memories_hang_on_it() {
    let (_, store) = database().await;
    let place = |remote: &str| Place { remote: Some(remote.into()), path: "/x".into(), branch: None, commit: None };
    let (fork, upstream) = (place("host/me/api"), place("host/acme/api"));
    store.resolve(&fork).await.unwrap();
    let target = store.resolve(&upstream).await.unwrap();
    assert_eq!(store.bind(&fork, Binding::Existing(target.id)).await.unwrap(), target);
    assert_eq!(store.resolve(&fork).await.unwrap(), target);

    store.save(&Scope::Project(target.id), &draft("Kept")).await.unwrap();
    assert_eq!(store.bind(&fork, Binding::New("Elsewhere".into())).await.unwrap_err().code(), "project_bound");
    assert_eq!(store.resolve(&fork).await.unwrap(), target);
    store.bind(&fork, Binding::Existing(target.id)).await.unwrap();
    assert_eq!(store.bind(&fork, Binding::Existing(Uuid::new_v4())).await.unwrap_err().code(), "project_not_found");
}

#[tokio::test]
async fn an_empty_or_foreign_database_is_refused_untouched() {
    let options = empty_database().await;
    assert_eq!(Store::open(options.clone()).await.unwrap_err().code(), "not_initialized");
    assert_eq!(Store::migrate(&options).await.unwrap_err().code(), "not_initialized");
    let mut connection = sql(&options).await;
    let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_tables WHERE schemaname = 'public'")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert_eq!(tables, 0);

    connection.execute("CREATE TABLE theirs (id int)").await.unwrap();
    assert_eq!(Store::init(&options).await.unwrap_err().code(), "not_empty");

    let (options, _) = database().await;
    assert_eq!(Store::init(&options).await.unwrap_err().code(), "not_empty");
    Store::migrate(&options).await.unwrap();
    let mut connection = sql(&options).await;
    connection.execute("INSERT INTO _sqlx_migrations VALUES (9999, 'later', now(), true, '', 0)").await.unwrap();
    assert_eq!(Store::open(options.clone()).await.unwrap_err().code(), "schema_mismatch");
    connection.execute("DELETE FROM _sqlx_migrations").await.unwrap();
    assert_eq!(Store::open(options).await.unwrap_err().code(), "schema_outdated");
}

#[tokio::test]
async fn the_command_line_answers_in_one_envelope() {
    let options = empty_database().await;
    let url = std::env::var("LAMS_TEST_DATABASE_URL").unwrap();
    let url = format!("{}/{}", url.rsplit_once('/').unwrap().0, options.get_database().unwrap());
    let run = |url: &str, args: &[&str]| {
        let output =
            Command::new(env!("CARGO_BIN_EXE_lams")).env("LAMS_DATABASE_URL", url).args(args).output().unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.success(), answer["ok"] == true, "{answer}");
        answer
    };
    assert_eq!(run(&url, &["get", &Uuid::new_v4().to_string()])["error"]["code"], "not_initialized");
    run(&url, &["init"]);
    let saved = run(&url, &["save", "--scope", "global", "--type", "lesson", "--title", "T", "--content", "C"]);
    let id = saved["data"]["id"].as_str().unwrap();
    let revision = saved["data"]["revision"].as_str().unwrap();
    assert_eq!(run(&url, &["get", id])["data"]["current"][0]["type"], "lesson");
    let stale = run(&url, &["forget", id, "--expected-revision", id]);
    assert_eq!(stale["error"]["current_revisions"][0], revision);
    run(&url, &["forget", id, "--expected-revision", revision]);
    let closed = "postgres://nobody:hunter2@127.0.0.1:1/none";
    let refused = run(closed, &["get", id]);
    assert_eq!(refused["error"]["code"], "database_unavailable");
    assert!(!refused.to_string().contains("hunter2"));
}
