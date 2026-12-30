//! The store against a real pgrust. Run with `just test`, which starts one.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use common::{Letters, database, draft, empty_database, nowhere, remote, retitle, sql};
use lams::Error;
use lams::access::{Area, Level};
use lams::archive::{Archive, MemoryRecord, ProjectRecord};
use lams::memory::{Changes, Clearable, Draft, Kind, Revision, Scope, Source};
use lams::model::{DIMENSIONS, Embed, Model};
use lams::project::Place;
use lams::store::search::{Found, Query, Reindexed};
use lams::store::sync::{Counts, Cursor, Page, Taken};
use lams::store::{Binding, Store};
use sqlx::Executor;
use sqlx::postgres::PgConnectOptions;
use uuid::Uuid;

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
    // Names of its own: it runs many times in one database.
    let run = Uuid::new_v4();
    let by_hand = Place { remote: None, path: format!("/{run}"), branch: None, commit: None };
    let local = store.bind(&by_hand, Binding::New("Local".into())).await.unwrap();
    assert_eq!(store.resolve(&by_hand).await.unwrap(), local);
    let moved = store.bind(&by_hand, Binding::New("Moved".into())).await.unwrap();
    assert_eq!(store.resolve(&by_hand).await.unwrap(), moved);
    let cloned = Place { remote: Some(format!("host/acme/{run}")), ..by_hand };
    assert_eq!(store.resolve(&cloned).await.unwrap_err().code(), "project_ambiguous");
    let project = store.bind(&cloned, Binding::Remote).await.unwrap();
    assert_eq!(store.resolve(&cloned).await.unwrap(), project);

    let respelled = Place { remote: Some(format!("host/acme/{run}-2")), ..cloned.clone() };
    assert_eq!(store.resolve(&cloned).await.unwrap(), project);

    let first = store.save(&cloned, &Scope::Branch("main".into()), &draft("One")).await.unwrap();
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

    assert_eq!(store.resolve(&respelled).await.unwrap_err().code(), "project_ambiguous");
    let changes = Changes { title: Some("Two".into()), clear: vec![Clearable::ExpiresAt], ..Changes::default() };
    let second = store.revise(first.id, &[first.revision], changes, Source::default(), "bob".into()).await.unwrap();
    let read = store.get(first.id).await.unwrap();
    let [revised] = read.current.as_slice() else { panic!("{read:?}") };
    assert_eq!((revised.revision, revised.title.as_str(), revised.author.as_str()), (second.revision, "Two", "bob"));
    assert_eq!(revised.parents, [first.revision]);
    assert_eq!((&revised.content, &revised.topic_key), (&saved.content, &saved.topic_key));
    assert_eq!(revised.expires_at, None);
    assert_eq!(revised.source.file.as_deref(), Some("src/auth.rs"));

    let taken = store.save(&cloned, &Scope::Branch("main".into()), &draft("One")).await.unwrap_err();
    assert!(matches!(taken, Error::TopicTaken { id, current, .. } if id == first.id && current == [second.revision]));
    let steps = store.history(first.id).await.unwrap();
    assert_eq!(steps.iter().map(|step| step.current).collect::<Vec<_>>(), [false, true]);
    assert_eq!(steps[1].parents, [first.revision]);
    let on_main = Place { branch: Some("main".into()), ..cloned.clone() };
    assert_eq!(store.context(&on_main, None, 4000).await.unwrap().memories[0].id, first.id);

    let word = format!("lantern{}", run.simple());
    let marked = store.save(&cloned, &Scope::Project, &draft(&word)).await.unwrap();
    assert_eq!(search(store, &cloned, &word).await.results[0].id, marked.id);
    let typo = word.replacen("lantern", "lantren", 1);
    assert_eq!(search(store, &cloned, &typo).await.results[0].id, marked.id);
    assert_eq!(search(store, &cloned, "!?").await.results[0].kind, "decision");
    store.reindex().await.unwrap();

    let foreign = MemoryRecord {
        id: Uuid::new_v4(),
        project_id: Some(project.id),
        scope: "project".into(),
        scope_key: None,
        created_at: read.current[0].created_at,
        forgotten_at: None,
        revisions: vec![Revision { revision: Uuid::new_v4(), parents: vec![], ..read.current[0].clone() }],
    };
    let mut suspect = MemoryRecord { id: Uuid::new_v4(), ..foreign.clone() };
    suspect.revisions[0].revision = Uuid::new_v4();
    suspect.revisions[0].title = "Гонка".into();
    let record = ProjectRecord { id: project.id, name: "Same".into(), remotes: vec![format!("host/acme/{run}")] };
    let archive = Archive { projects: vec![record], memories: vec![foreign.clone(), suspect.clone()] };
    let imported = store.import(&archive, false).await.unwrap();
    assert_eq!((imported.memories, imported.quarantined, imported.refused.len()), (1, 1, 0), "{imported:?}");
    assert_eq!(store.import(&archive, false).await.unwrap().unchanged, 1);
    assert!(store.export().await.unwrap().memories.contains(&foreign));
    let waiting = store.quarantined().await.unwrap().into_iter().find(|held| held.memory_id == suspect.id).unwrap();
    assert_eq!(store.held(waiting.id).await.unwrap().record, suspect);
    store.accept(waiting.id, None).await.unwrap();
    assert_eq!(store.get(suspect.id).await.unwrap().current[0].title, "Гонка");
    let gone = MemoryRecord { forgotten_at: Some(suspect.created_at), revisions: vec![], ..suspect };
    let gone = Archive { projects: vec![], memories: vec![gone] };
    assert_eq!(store.import(&gone, false).await.unwrap().forgotten, 1);

    let name = run.to_string();
    let agent = store.clone().sign_in(&store.add_principal(&name).await.unwrap()).await.unwrap();
    assert_eq!(agent.get(first.id).await.unwrap_err().code(), "forbidden");
    store.grant(&name, Area::Project(project.id), Some(Level::Read)).await.unwrap();
    agent.get(first.id).await.unwrap();
    assert_eq!(search(&agent, &cloned, &word).await.results[0].id, marked.id);
    store.revoke(&name).await.unwrap();
    assert!(store.principals().await.unwrap().iter().any(|principal| principal.name == name && principal.revoked));
    assert_eq!(store.audit(1).await.unwrap()[0].action, "principal_revoke");
    store.verify(None).await.unwrap();
    with_itself(store, &run.to_string(), Area::Project(project.id)).await;

    let stale = retitle(store, first.id, first.revision, "Three").await.unwrap_err();
    assert!(matches!(stale, Error::RevisionConflict { current, .. } if current == [second.revision]));
    let stale = store.forget(first.id, &[first.revision]).await.unwrap_err();
    assert_eq!(stale.code(), "revision_conflict");
    store.forget(first.id, &[second.revision]).await.unwrap();
    assert_eq!(store.get(first.id).await.unwrap_err().code(), "forgotten");
}

/// A host that is its own peer runs every statement of the exchange.
async fn with_itself(store: &Store, run: &str, area: Area) {
    let (name, key) = (format!("peer {run}"), format!("key {run}"));
    let code = store.invite(&name, area, Level::Write).await.unwrap();
    store.join(&code, &key).await.unwrap();
    let peer = store.clone().as_peer(&key).await.unwrap();
    assert_eq!(peer.readable().await.unwrap(), [area]);
    assert!(peer.may_write(area).await.unwrap());
    let end = peer.last_change(area).await.unwrap();
    let (from, whole) = (Cursor::default(), BTreeSet::new());
    let page = peer.page(area, &from, &whole).await.unwrap().unwrap();
    assert_eq!((&page.until, page.left), (&end, 0));
    let whole = page.memories.iter().map(|memory| memory.id).collect();
    let page = peer.page(area, &from, &whole).await.unwrap().unwrap();
    assert!(matches!(peer.take(&page).await.unwrap(), Taken::Done(counts) if counts == Counts::default()));
    assert_eq!(peer.read_until(area).await.unwrap(), end);
    assert_eq!(peer.all_read_until().await.unwrap(), [(area, end.clone())]);
    let written = page.memories.iter().find(|memory| !memory.revisions.is_empty()).unwrap().clone();
    let mut refused = Page { memories: vec![written], ..page };
    refused.memories[0].id = Uuid::new_v4();
    let taken = peer.take(&refused).await.unwrap();
    assert!(matches!(taken, Taken::Done(counts) if counts.refused == 1), "{taken:?}");
    let astray = Cursor { hash: "x".into(), ..end };
    assert!(peer.page(area, &astray, &whole).await.unwrap().is_none());
    assert!(peer.last_change(Area::Global).await.unwrap().seq >= 0);
    store.add_peer(&name, "https://host.example", &key, area, Level::Write).await.unwrap();
    let called = store.peers_to_call().await.unwrap().into_iter().find(|peer| peer.name == name).unwrap();
    store.note_exchange(&called, None).await.unwrap();
    let status = store.sync_status().await.unwrap();
    let status = status.peers.iter().find(|peer| peer.name == name).unwrap();
    assert!(status.last_sync_at.is_some() && status.last_contact_at.is_some());
    store.revoke(&name).await.unwrap();
    assert_eq!(store.clone().as_peer(&key).await.unwrap_err().code(), "peer_unknown");
}

async fn search(store: &Store, place: &Place, text: &str) -> Found {
    store.search(place, &Query { text: text.into(), limit: 50, ..Query::default() }).await.unwrap()
}

async fn titles(store: &Store, place: &Place, text: &str) -> BTreeSet<String> {
    search(store, place, text).await.results.into_iter().map(|hit| hit.title).collect()
}

#[tokio::test]
async fn a_search_shows_only_what_its_place_may_see() {
    let (_, store) = database().await;
    let on = |branch: &str| Place { branch: Some(branch.into()), ..remote("host/acme/api") };
    let other = remote("host/other/api");
    let session = |name: &str| Scope::Session(name.into());
    for (place, scope, title) in [
        (&on("main"), Scope::Global, "Lantern everywhere"),
        (&on("main"), Scope::Project, "Lantern in the project"),
        (&on("main"), Scope::Branch("main".into()), "Lantern on main"),
        (&on("main"), session("s1"), "Lantern in a session"),
        (&other, Scope::Project, "Lantern of others"),
        (&other, Scope::Branch("main".into()), "Lantern on their main"),
    ] {
        store.save(place, &scope, &draft(title)).await.unwrap();
    }
    let expired = Draft { expires_at: "2020-01-01T00:00:00Z".parse().ok(), ..draft("Lantern expired") };
    store.save(&on("main"), &Scope::Project, &expired).await.unwrap();
    let forgotten = store.save(&on("main"), &Scope::Project, &draft("Lantern forgotten")).await.unwrap();
    store.forget(forgotten.id, &[forgotten.revision]).await.unwrap();

    let set = |titles: &[&str]| titles.iter().map(|title| (*title).to_owned()).collect::<BTreeSet<_>>();
    let shared = ["Lantern everywhere", "Lantern in the project"];
    assert_eq!(titles(&store, &on("side"), "lantern").await, set(&shared));
    assert_eq!(titles(&store, &on("main"), "lantern").await, set(&[shared[0], shared[1], "Lantern on main"]));
    // The misspelled word goes another way, and must respect the same limits.
    assert_eq!(titles(&store, &on("side"), "lantren").await, set(&shared));
    let with_model = store.clone().with_model(Ok(Model::new(Letters)));
    assert_eq!(with_model.reindex().await.unwrap(), Reindexed { indexed: 7, failed: 0 });
    assert_eq!(titles(&with_model, &on("side"), "zzz").await, set(&shared));
    let query = Query { text: "lantern".into(), limit: 50, session: Some("s1".into()), ..Query::default() };
    let found = store.search(&on("side"), &query).await.unwrap();
    assert_eq!(found.results.len(), 3);
    let lessons = Query { kinds: vec![Kind::Lesson], session: None, ..query };
    assert!(store.search(&on("side"), &lessons).await.unwrap().results.is_empty());
}

#[tokio::test]
async fn a_search_reads_the_current_revision_and_marks_what_needs_care() {
    let (options, store) = database().await;
    let due = Draft { review_at: "2020-01-01T00:00:00Z".parse().ok(), topic_key: None, ..draft("Use the lantern") };
    let saved = store.save(&nowhere(), &Scope::Global, &due).await.unwrap();
    let revised = retitle(&store, saved.id, saved.revision, "Use the candle").await.unwrap();
    let place = remote("host/acme/api");
    assert!(titles(&store, &place, "lantern").await.is_empty());
    let found = search(&store, &place, "candle").await;
    let [hit] = found.results.as_slice() else { panic!("{found:?}") };
    assert_eq!((hit.id, hit.revision, hit.review_due, hit.conflict), (saved.id, revised.revision, true, false));

    let mut connection = sql(&options).await;
    sqlx::query("INSERT INTO memory_head VALUES ($1, $2)")
        .bind(saved.id)
        .bind(saved.revision)
        .execute(&mut connection)
        .await
        .unwrap();
    let found = search(&store, &place, "candle").await;
    assert!(found.results.iter().any(|hit| hit.revision == revised.revision && hit.conflict));
}

#[tokio::test]
async fn a_search_without_meanings_says_so_and_a_reindex_brings_them() {
    let (_, store) = database().await;
    let saved = store.save(&nowhere(), &Scope::Global, &draft("Start")).await.unwrap();
    let place = remote("host/acme/api");
    assert!(search(&store, &place, "start").await.degraded.unwrap().contains("no model"));
    assert_eq!(store.reindex().await.unwrap_err().code(), "model_unavailable");

    let store = store.with_model(Ok(Model::new(Letters)));
    let partial = search(&store, &place, "start").await;
    assert_eq!(partial.results.len(), 1);
    assert!(partial.degraded.unwrap().contains("lams reindex"));
    assert_eq!(store.reindex().await.unwrap(), Reindexed { indexed: 1, failed: 0 });
    assert_eq!(store.reindex().await.unwrap(), Reindexed::default());
    assert_eq!(search(&store, &place, "start").await.degraded, None);

    // With the model at hand a new text gets its meaning at once.
    retitle(&store, saved.id, saved.revision, "Restart").await.unwrap();
    assert_eq!(search(&store, &place, "start").await.degraded, None);
}

/// Waits as a large text makes it wait, and fails on one word.
struct Slow;

impl Embed for Slow {
    fn embed(&self, text: &str) -> std::result::Result<Vec<f32>, String> {
        std::thread::sleep(std::time::Duration::from_millis(700));
        if text.contains("poison") { Ok(vec![f32::NAN; DIMENSIONS]) } else { Letters.embed(text) }
    }
}

#[tokio::test]
async fn a_failing_model_takes_nothing_but_the_meaning() {
    let (_, store) = database().await;
    let store = store.with_model(Ok(Model::new(Slow)));
    let place = remote("host/acme/api");
    let saved = store.save(&place, &Scope::Project, &draft("The poison")).await.unwrap();
    store.save(&place, &Scope::Project, &draft("The cure")).await.unwrap();
    let found = search(&store, &place, "poison").await;
    assert_eq!(found.results[0].id, saved.id);
    assert!(found.degraded.unwrap().contains("by words only"));
    assert_eq!(store.reindex().await.unwrap(), Reindexed { indexed: 0, failed: 1 });
}

#[tokio::test]
async fn nobody_waits_for_the_model_and_a_search_shows_no_replaced_text() {
    let (_, store) = database().await;
    let slow = store.clone().with_model(Ok(Model::new(Slow)));
    let place = remote("host/acme/api");
    let saved = store.save(&place, &Scope::Project, &draft("Old lantern")).await.unwrap();
    let pause = || tokio::time::sleep(std::time::Duration::from_millis(250));

    let (found, revised) = tokio::join!(search(&slow, &place, "lantern"), async {
        pause().await;
        retitle(&store, saved.id, saved.revision, "New candle").await.unwrap()
    });
    assert!(found.results.iter().all(|hit| hit.title != "Old lantern"), "{found:?}");

    let started = std::time::Instant::now();
    let (late, waited) = tokio::join!(retitle(&slow, saved.id, revised.revision, "Newer candle"), async {
        pause().await;
        store.forget(saved.id, &[revised.revision]).await.unwrap();
        started.elapsed()
    });
    assert!(waited.as_millis() < 650, "{waited:?}");
    assert_eq!(late.unwrap_err().code(), "forgotten");
}

#[tokio::test]
async fn any_query_gets_an_answer() {
    let (_, store) = database().await;
    let place = remote("host/acme/api");
    let long = Draft { content: "word1 word2. ".repeat(2500), ..draft("Long") };
    store.save(&place, &Scope::Project, &long).await.unwrap();
    let many: String = (0..150_000).map(|n| format!("word{n} ")).collect();
    let started = std::time::Instant::now();
    for text in ["the", "!?", "a & | ! <-> :*", "it's \"quoted", "a\0b", "🦀", "где токен", &many] {
        search(&store, &place, text).await;
    }
    assert!(started.elapsed().as_secs() < 15, "{:?}", started.elapsed());
    for query in [
        Query { text: " \n".into(), ..Query::default() },
        Query { text: "x".into(), session: Some("a\0b".into()), ..Query::default() },
    ] {
        assert_eq!(store.search(&place, &query).await.unwrap_err().code(), "invalid");
    }
}

/// A plan that pgrust refuses, or a plan that changes the answer.
#[tokio::test]
async fn every_statement_runs_under_every_plan() {
    let (options, store) = database().await;
    let place = Place { remote: None, path: "/seed".into(), branch: None, commit: None };
    store.bind(&place, Binding::New("seed".into())).await.unwrap();
    for n in 0..200 {
        let saved = store.save(&place, &Scope::Project, &draft(&format!("Seed {n}"))).await.unwrap();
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
            whole_life(&Store::open(planned).await.unwrap().with_model(Ok(Model::new(Letters)))).await;
        }
    }
}

#[tokio::test]
async fn of_concurrent_revisions_one_wins() {
    let (_, store) = database().await;
    let saved = store.save(&nowhere(), &Scope::Global, &draft("Start")).await.unwrap();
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
    let saved = store.save(&nowhere(), &Scope::Global, &draft("Secret plan")).await.unwrap();
    let revised = retitle(&store, saved.id, saved.revision, "Better plan").await.unwrap();
    let other = store.save(&nowhere(), &Scope::Global, &draft("Other")).await.unwrap();
    store.forget(saved.id, &[revised.revision]).await.unwrap();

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
    store.forget(saved.id, &[revised.revision]).await.unwrap();
    assert_eq!(store.forget(Uuid::new_v4(), &[revised.revision]).await.unwrap_err().code(), "not_found");
}

#[tokio::test]
async fn two_current_revisions_are_shown_as_a_conflict_and_block_a_blind_change() {
    let (options, store) = database().await;
    let saved = store.save(&nowhere(), &Scope::Global, &draft("Here")).await.unwrap();
    // What a synchronization will do: a revision written apart from the current one.
    let apart = Uuid::now_v7();
    let mut connection = sql(&options).await;
    sqlx::query(
        "INSERT INTO revision (id, memory_id, type, title, content, pinned, source, author, words, stems, salt, created_at) \
         VALUES ($1, $2, 'decision', 'There', 'x', false, '{}', 'peer', 'there x', '', $2, now())",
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
    let saved = store.save(&nowhere(), &Scope::Global, &draft("Start")).await.unwrap();
    assert_eq!(store.save(&nowhere(), &Scope::Global, &draft("Гонка токена")).await.unwrap_err().code(), "not_english");
    assert_eq!(retitle(&store, saved.id, saved.revision, "Гонка").await.unwrap_err().code(), "not_english");
    assert_eq!(retitle(&store, saved.id, saved.revision, "Start").await.unwrap_err().code(), "invalid");
    let lost = store.save(&nowhere(), &Scope::Project, &draft("Lost")).await.unwrap_err();
    assert_eq!(lost.code(), "project_unresolved");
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

    store.save(&place, &Scope::Project, &draft("Kept")).await.unwrap();

    // The repository got a remote, or another one took its place: LAMS does not guess.
    git(&local, &["remote", "add", "origin", "git@github.com:acme/api.git"]);
    let place = Place::of(&local).await.unwrap();
    let refused = store.save(&place, &Scope::Project, &draft("Where")).await.unwrap_err();
    assert!(matches!(&refused, Error::ProjectAmbiguous { bound, other: None, .. } if *bound == project.id));
    let advice = refused.to_string();
    for option in [format!("--project {}`", project.id), "--remote`".into()] {
        assert!(advice.contains(&format!("`lams -C '{}' project bind {option}", place.path)), "{advice}");
    }
    assert_eq!(store.bind(&place, Binding::Existing(project.id)).await.unwrap(), project);
    assert_eq!(store.resolve(&place).await.unwrap(), project);
    // Another clone of the new remote joins it.
    let clone = root.path().join("clone");
    repository(&clone, Some("https://github.com/acme/api.git"));
    assert_eq!(store.resolve(&Place::of(&clone).await.unwrap()).await.unwrap(), project);
}

#[tokio::test]
async fn a_path_bound_by_hand_does_not_slip_into_the_project_of_a_known_remote() {
    let (_, store) = database().await;
    let known = store.resolve(&remote("host/acme/api")).await.unwrap();
    let by_hand = Place { remote: None, ..remote("host/acme/api") };
    let local = store.bind(&by_hand, Binding::New("Local".into())).await.unwrap();
    store.save(&by_hand, &Scope::Project, &draft("Hidden?")).await.unwrap();
    let ambiguous = || async { store.resolve(&remote("host/acme/api")).await.unwrap_err() };
    let refused = ambiguous().await;
    assert!(matches!(&refused, Error::ProjectAmbiguous { bound, other, other_holds: false, .. }
        if *bound == local.id && *other == Some(known.id)));

    // Now a clone of the remote saves into its project, so the remote cannot be taken from it.
    let clone = Place { path: "/clone".into(), ..remote("host/acme/api") };
    store.save(&clone, &Scope::Project, &draft("Theirs")).await.unwrap();
    let advice = ambiguous().await.to_string();
    assert!(advice.contains(&format!("--project {}", known.id)), "{advice}");
    assert!(!advice.contains(&format!("--project {}", local.id)), "{advice}");
    let taken = store.bind(&remote("host/acme/api"), Binding::Existing(local.id)).await.unwrap_err();
    assert_eq!(taken.code(), "project_bound");
    store.bind(&remote("host/acme/api"), Binding::Existing(known.id)).await.unwrap();
    assert_eq!(store.resolve(&remote("host/acme/api")).await.unwrap(), known);
}

#[tokio::test]
async fn a_changed_origin_is_noticed_and_asked_about() {
    let (_, store) = database().await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("api");
    repository(&dir, Some("git@github.com:acme/old.git"));
    let old = Place::of(&dir).await.unwrap();
    let project = store.resolve(&old).await.unwrap();

    // Nothing is saved yet, so nothing can be missed.
    git(&dir, &["remote", "set-url", "origin", "git@github.com:acme/api.git"]);
    let place = Place::of(&dir).await.unwrap();
    let second = store.resolve(&place).await.unwrap();
    assert_ne!(second, project);
    store.save(&place, &Scope::Project, &draft("Kept")).await.unwrap();

    git(&dir, &["remote", "set-url", "origin", "git@github.com:acme/renamed.git"]);
    let place = Place::of(&dir).await.unwrap();
    for _ in 0..2 {
        let refused = store.save(&place, &Scope::Project, &draft("Where")).await.unwrap_err();
        assert!(matches!(&refused, Error::ProjectAmbiguous { bound, other: None, .. } if *bound == second.id));
    }
    // It was renamed: both addresses lead to the memories, and going back asks nothing.
    store.bind(&place, Binding::Existing(second.id)).await.unwrap();
    assert_eq!(store.resolve(&place).await.unwrap(), second);
    git(&dir, &["remote", "set-url", "origin", "https://github.com/acme/api"]);
    assert_eq!(store.resolve(&Place::of(&dir).await.unwrap()).await.unwrap(), second);

    // Another repository in the same directory: it gets its own project.
    git(&dir, &["remote", "set-url", "origin", "git@github.com:acme/other.git"]);
    let place = Place::of(&dir).await.unwrap();
    assert_eq!(store.resolve(&place).await.unwrap_err().code(), "project_ambiguous");
    let other = store.bind(&place, Binding::Remote).await.unwrap();
    assert_ne!(other, second);
    store.save(&place, &Scope::Project, &draft("Theirs")).await.unwrap();

    // Both have been here, as two containers do that mount at one path: neither is asked about again.
    git(&dir, &["remote", "set-url", "origin", "git@github.com:acme/api.git"]);
    assert_eq!(store.resolve(&Place::of(&dir).await.unwrap()).await.unwrap(), second);
    assert_eq!(store.resolve(&place).await.unwrap(), other);

    git(&dir, &["remote", "remove", "origin"]);
    let gone = store.resolve(&Place::of(&dir).await.unwrap()).await.unwrap_err();
    assert_eq!(gone.code(), "project_unresolved");
    assert!(gone.to_string().contains(&other.id.to_string()), "{gone}");
}

/// Both write the same rows for a repository that is new to LAMS.
#[tokio::test]
async fn a_save_and_a_bind_on_first_sight_do_not_deadlock() {
    let (_, store) = database().await;
    let target = store.resolve(&remote("host/acme/target")).await.unwrap();
    for n in 0..60 {
        let place = remote(&format!("host/new/{n}"));
        let binding = match n % 3 {
            0 => Binding::Existing(target.id),
            1 => Binding::New("New".into()),
            _ => Binding::Remote,
        };
        let here = Draft { topic_key: None, ..draft("Here") };
        let (saved, bound) = tokio::join!(store.save(&place, &Scope::Project, &here), store.bind(&place, binding));
        if let Err(error) = bound {
            assert_eq!(error.code(), "project_bound");
        }
        let memory = store.get(saved.unwrap().id).await.unwrap();
        assert_eq!(memory.project_id, Some(store.resolve(&place).await.unwrap().id));
    }
}

/// A save that found its project just before the binding moved would leave its memory out of sight.
#[tokio::test]
async fn a_memory_saved_during_a_rebinding_stays_in_sight() {
    let (_, store) = database().await;
    let (mut moved, mut refused) = (0, 0);
    for n in 0..60 {
        let place = remote(&format!("host/acme/{n}"));
        store.resolve(&place).await.unwrap();
        let here = draft("Here");
        let (saved, bound) = tokio::join!(
            store.save(&place, &Scope::Project, &here),
            store.bind(&place, Binding::New("Elsewhere".into())),
        );
        match bound {
            Ok(_) => moved += 1,
            Err(error) => {
                assert_eq!(error.code(), "project_bound");
                refused += 1;
            }
        }
        let memory = store.get(saved.unwrap().id).await.unwrap();
        assert_eq!(memory.project_id, Some(store.resolve(&place).await.unwrap().id));
    }
    println!("moved {moved}, refused {refused}");
}

#[tokio::test]
async fn a_repository_that_git_refuses_to_read_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(Place::of(root.path()).await.unwrap().remote, None);

    let broken = root.path().join("broken");
    repository(&broken, Some("git@github.com:acme/api.git"));
    std::fs::write(broken.join(".git/config"), "[core\n").unwrap();
    assert_eq!(Place::of(&broken).await.unwrap_err().code(), "repository_unreadable");

    let leaking = root.path().join("leaking");
    let token = format!("ghp_{}", "a1B2".repeat(9));
    repository(&leaking, Some(&format!("{token}@git.example:acme/api")));
    let refused = Place::of(&leaking).await.unwrap_err();
    assert_eq!(refused.code(), "secret_found");
    assert!(!refused.to_string().contains(&token));

    let orphan = root.path().join("orphan");
    std::fs::create_dir(&orphan).unwrap();
    std::fs::write(orphan.join(".git"), "gitdir: /missing/worktree\n").unwrap();
    assert_eq!(Place::of(&orphan).await.unwrap_err().code(), "repository_unreadable");
}

#[tokio::test]
async fn a_binding_moves_until_memories_hang_on_it() {
    let (_, store) = database().await;
    let (fork, upstream) = (remote("host/me/api"), remote("host/acme/api"));
    store.resolve(&fork).await.unwrap();
    let target = store.resolve(&upstream).await.unwrap();
    assert_eq!(store.bind(&fork, Binding::Existing(target.id)).await.unwrap(), target);
    assert_eq!(store.resolve(&fork).await.unwrap(), target);

    // The fork was bound by mistake: the upstream still leads to what was saved.
    let kept = store.save(&fork, &Scope::Project, &draft("Kept")).await.unwrap();
    let own = store.bind(&fork, Binding::Remote).await.unwrap();
    assert_eq!((store.resolve(&fork).await.unwrap(), store.resolve(&upstream).await.unwrap()), (own, target.clone()));

    assert_eq!(store.bind(&upstream, Binding::New("Elsewhere".into())).await.unwrap_err().code(), "project_bound");
    assert_eq!(store.resolve(&upstream).await.unwrap(), target);
    store.bind(&upstream, Binding::Existing(target.id)).await.unwrap();
    assert_eq!(store.bind(&fork, Binding::Existing(Uuid::new_v4())).await.unwrap_err().code(), "project_not_found");
    // Nothing is left to hide.
    store.forget(kept.id, &[kept.revision]).await.unwrap();
    store.bind(&upstream, Binding::New("Elsewhere".into())).await.unwrap();
}

#[tokio::test]
async fn the_last_two_ways_to_a_project_are_not_both_taken_away() {
    let (_, store) = database().await;
    for n in 0..40 {
        let (one, two) = (remote(&format!("host/one/{n}")), remote(&format!("host/two/{n}")));
        let project = store.resolve(&one).await.unwrap();
        store.bind(&two, Binding::Existing(project.id)).await.unwrap();
        store.save(&one, &Scope::Project, &draft("Kept")).await.unwrap();
        let left = tokio::join!(
            store.bind(&one, Binding::New("Elsewhere".into())),
            store.bind(&two, Binding::New("Elsewhere".into())),
        );
        let codes = [left.0, left.1].map(|bound| bound.err().map(|error| error.code()));
        assert!(codes == [None, Some("project_bound")] || codes == [Some("project_bound"), None], "{codes:?}");
    }
}

#[tokio::test]
async fn a_directory_bound_by_hand_is_remembered_when_it_becomes_a_repository() {
    let (_, store) = database().await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("it's here");
    std::fs::create_dir(&dir).unwrap();
    let project = store.bind(&Place::of(&dir).await.unwrap(), Binding::New("Notes".into())).await.unwrap();
    repository(&dir, None);
    assert_eq!(store.resolve(&Place::of(&dir).await.unwrap()).await.unwrap(), project);
    git(&dir, &["remote", "add", "origin", "git@github.com:acme/api.git"]);
    let refused = store.resolve(&Place::of(&dir).await.unwrap()).await.unwrap_err();
    assert_eq!(refused.code(), "project_ambiguous");
    assert!(refused.to_string().contains(r"it'\''s here' project bind"), "{refused}");
}

#[tokio::test]
async fn a_revision_keeps_what_the_knowledge_is_about_until_told_otherwise() {
    let (_, store) = database().await;
    let saved = store.save(&nowhere(), &Scope::Global, &draft("Start")).await.unwrap();
    let source = |file: &str| Source { file: Some(file.into()), ..Source::default() };
    let same = store.revise(saved.id, &[saved.revision], Changes::default(), source("src/auth.rs"), "bob".into()).await;
    assert_eq!(same.unwrap_err().code(), "invalid");
    let moved =
        store.revise(saved.id, &[saved.revision], Changes::default(), source("src/token.rs"), "bob".into()).await;
    let moved = moved.unwrap();
    assert_eq!(store.get(saved.id).await.unwrap().current[0].source, source("src/token.rs"));

    // The symbol was in the old file.
    let named = Source { symbol: Some("refresh".into()), ..source("src/token.rs") };
    let named = store.revise(saved.id, &[moved.revision], Changes::default(), named, "bob".into()).await.unwrap();
    let moved = store.revise(saved.id, &[named.revision], Changes::default(), source("src/new.rs"), "bob".into()).await;
    let moved = moved.unwrap();
    assert_eq!(store.get(saved.id).await.unwrap().current[0].source, source("src/new.rs"));
    let changes = Changes { clear: vec![Clearable::File], ..Changes::default() };
    store.revise(saved.id, &[moved.revision], changes, Source::default(), "bob".into()).await.unwrap();
    assert_eq!(store.get(saved.id).await.unwrap().current[0].source, Source::default());
}

#[tokio::test]
async fn a_tombstone_hides_a_text_that_is_still_there() {
    let (options, store) = database().await;
    let saved = store.save(&nowhere(), &Scope::Global, &draft("Start")).await.unwrap();
    sql(&options).await.execute("UPDATE memory SET forgotten_at = now()").await.unwrap();
    assert_eq!(store.get(saved.id).await.unwrap_err().code(), "forgotten");
}

#[tokio::test]
async fn a_silent_server_is_unavailable_and_not_waited_for() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let options = PgConnectOptions::new().host("127.0.0.1").port(silent.local_addr().unwrap().port());
    let opened = tokio::time::timeout(std::time::Duration::from_secs(20), Store::open(options)).await;
    assert_eq!(opened.expect("it gives up by itself").unwrap_err().code(), "database_unavailable");
}

#[tokio::test]
async fn a_server_that_goes_silent_after_the_login_is_not_waited_for() {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut connections = Vec::new();
        for connection in server.incoming() {
            let mut connection = connection.unwrap();
            let greeting = connection.read(&mut [0; 1024]).unwrap();
            assert!(greeting > 0);
            // The login is accepted, and it is ready for a query.
            connection.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I").unwrap();
            connections.push(connection);
        }
    });
    let options = PgConnectOptions::new().host("127.0.0.1").port(port).ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let opened = tokio::time::timeout(std::time::Duration::from_secs(20), Store::open(options)).await;
    assert_eq!(opened.expect("it gives up by itself").unwrap_err().code(), "database_unavailable");
}

#[tokio::test]
async fn a_server_that_is_down_is_reported_at_once() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let options = PgConnectOptions::new().host("127.0.0.1").port(taken.local_addr().unwrap().port());
    drop(taken);
    let opened = tokio::time::timeout(std::time::Duration::from_secs(3), Store::open(options)).await;
    let error = opened.expect("it does not wait as long as the pool").unwrap_err();
    assert_eq!(error.code(), "database_unavailable");
    assert!(error.to_string().contains("refused"), "{error}");
}

/// pgrust 0.3 never gives back all the memory of a connection, and every command opens a store.
#[tokio::test]
async fn one_connection_looks_at_the_schema_and_does_the_work() {
    let (options, store) = database().await;
    let mut watcher = sql(&options).await;
    let mut connected = async || {
        let others = "SELECT pid FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()";
        sqlx::query_scalar::<_, i32>(others).fetch_all(&mut watcher).await.unwrap()
    };
    let opened = connected().await;
    assert_eq!(opened.len(), 1);
    store.save(&nowhere(), &Scope::Global, &draft("Start")).await.unwrap();
    assert_eq!(connected().await, opened);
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

    connection.execute("CREATE VIEW theirs AS SELECT 1 AS id").await.unwrap();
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
        let output = Command::new(env!("CARGO_BIN_EXE_lams"))
            .env("LAMS_DATABASE_URL", url)
            .env("LAMS_MODEL_DIR", "/nowhere")
            .args(args)
            .output()
            .unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.success(), answer["ok"] == true, "{answer}");
        answer
    };
    assert_eq!(run(&url, &["get", &Uuid::new_v4().to_string()])["error"]["code"], "not_initialized");
    assert_eq!(run(&url, &["get", "not-an-id"])["error"]["code"], "invalid");
    let mistyped = run(&url, &["postgres://nobody:hunter2@host/none"]);
    assert_eq!(mistyped["error"]["code"], "invalid");
    assert!(!mistyped.to_string().contains("hunter2"));
    let token = format!("ghp_{}", "a1B2".repeat(9));
    assert!(!run(&url, &["save", &token]).to_string().contains(&token));
    run(&url, &["init"]);
    let saved = run(&url, &["save", "--scope", "global", "--type", "lesson", "--title", "Lantern", "--content", "C"]);
    let id = saved["data"]["id"].as_str().unwrap();
    let head = run(&url, &["audit", "verify"])["data"]["head"].as_str().unwrap().to_owned();
    let revision = saved["data"]["revision"].as_str().unwrap();
    assert_eq!(run(&url, &["get", id])["data"]["current"][0]["type"], "lesson");
    let elsewhere = tempfile::tempdir().unwrap();
    repository(elsewhere.path(), Some("git@github.com:acme/api.git"));
    let found = run(&url, &["-C", elsewhere.path().to_str().unwrap(), "search", "lantern"]);
    assert_eq!(found["data"]["results"][0]["id"], id);
    assert!(found["data"]["degraded"].as_str().unwrap().contains("lams model install"));
    let stale = run(&url, &["forget", id, "--expected-revision", id]);
    assert_eq!(stale["error"]["current_revisions"][0], revision);
    run(&url, &["forget", id, "--expected-revision", revision]);
    // The search has bound a repository that it saw for the first time.
    assert_eq!(run(&url, &["audit", "verify", "--head", &head])["data"]["entries"], 3);
    assert_eq!(run(&url, &["audit", "log"])["data"]["entries"][0]["action"], "forget");
    let token = run(&url, &["principal", "add", "bot"])["data"]["token"].as_str().unwrap().to_owned();
    run(&url, &["principal", "grant", "bot", "--global", "--level", "read"]);
    let as_bot = |token: &str, args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_lams"))
            .envs([("LAMS_DATABASE_URL", url.as_str()), ("LAMS_TOKEN", token)])
            .args(args)
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["error"]["code"].clone()
    };
    assert_eq!(as_bot(&token, &["get", id]), "forgotten");
    assert_eq!(as_bot(&token, &["principal", "list"]), "forbidden");
    // An empty token is a mistake in the settings, not the owner.
    assert_eq!(as_bot("", &["get", id]), "token_refused");
    let closed = "postgres://nobody:hunter2@127.0.0.1:1/none";
    let refused = run(closed, &["get", id]);
    assert_eq!(refused["error"]["code"], "database_unavailable");
    assert!(!refused.to_string().contains("hunter2"));
}

#[tokio::test]
async fn a_topic_keeps_one_memory() {
    let (_, store) = database().await;
    let on_topic = |title: &str| Draft { topic_key: Some("auth/token".into()), ..draft(title) };
    let past = Draft { expires_at: "2020-01-01T00:00:00Z".parse().ok(), ..on_topic("Past") };
    let past = store.save(&nowhere(), &Scope::Global, &past).await.unwrap();
    // Of saves at the same moment one gets it. In the first rounds the connections are still being made.
    let here = nowhere();
    for topic in ["a", "b", "c", "d", "auth/token"] {
        let on_topic = |n| Draft { topic_key: Some(topic.into()), ..draft(&format!("Writer {n}")) };
        let drafts: Vec<Draft> = (0..8).map(on_topic).collect();
        let saves = drafts.iter().map(|draft| store.save(&here, &Scope::Global, draft));
        let saved = futures_util::future::join_all(saves).await;
        let codes: BTreeSet<_> = saved.iter().filter_map(|saved| saved.as_ref().err().map(Error::code)).collect();
        assert_eq!((saved.iter().flatten().count(), codes), (1, BTreeSet::from(["topic_taken"])));
    }
    // The expired one cannot come back to it.
    let revive = Changes { clear: vec![Clearable::ExpiresAt], ..Changes::default() };
    let revived = store.revise(past.id, &[past.revision], revive, Source::default(), "bob".into()).await;
    assert_eq!(revived.unwrap_err().code(), "topic_taken");
    // Elsewhere the same question may have another answer.
    store.save(&remote("host/acme/api"), &Scope::Project, &on_topic("Here")).await.unwrap();
}
