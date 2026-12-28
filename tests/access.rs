//! Who may do what, and what the audit notices.

mod common;

use std::time::Duration;

use common::{database, draft, nowhere, remote, retitle, sql};
use lams::access::{Area, Level};
use lams::memory::{Changes, Draft, Scope, Source};
use lams::store::Store;
use lams::store::search::Query;
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, Executor};
use uuid::Uuid;

async fn agent(owner: &Store, name: &str, grants: &[(Area, Level)]) -> Store {
    let token = owner.add_principal(name).await.unwrap();
    for (area, level) in grants {
        owner.grant(name, *area, Some(*level)).await.unwrap();
    }
    owner.clone().sign_in(&token).await.unwrap()
}

fn code<T: std::fmt::Debug>(result: lams::Result<T>) -> &'static str {
    result.unwrap_err().code()
}

#[tokio::test]
async fn a_principal_reaches_only_what_it_was_granted() {
    let (_, owner) = database().await;
    let (ours, theirs) = (remote("host/acme/api"), remote("host/other/api"));
    let project = owner.resolve(&ours).await.unwrap();
    let mine = owner.save(&ours, &Scope::Project, &draft("Lantern of ours")).await.unwrap();
    let foreign = owner.save(&theirs, &Scope::Project, &draft("Lantern of theirs")).await.unwrap();
    let global = owner.save(&ours, &Scope::Global, &draft("Lantern for all")).await.unwrap();

    let reader = agent(&owner, "reader", &[(Area::Project(project.id), Level::Read)]).await;
    let query = Query { text: "lantern".into(), limit: 9, ..Query::default() };
    let titles = |found: lams::store::search::Found| found.results.into_iter().map(|hit| hit.title).collect::<Vec<_>>();
    assert_eq!(titles(reader.search(&ours, &query).await.unwrap()), ["Lantern of ours"]);
    assert_eq!(code(reader.search(&theirs, &query).await), "forbidden");
    reader.get(mine.id).await.unwrap();
    for id in [foreign.id, global.id] {
        assert_eq!(code(reader.get(id).await), "forbidden");
    }
    // Reading is not writing.
    assert_eq!(code(reader.save(&ours, &Scope::Project, &draft("New")).await), "forbidden");
    assert_eq!(code(retitle(&reader, mine.id, mine.revision, "New").await), "forbidden");
    assert_eq!(code(reader.forget(mine.id, &[mine.revision]).await), "forbidden");
    owner.get(mine.id).await.unwrap();

    let writer = agent(&owner, "writer", &[(Area::All, Level::Write)]).await;
    let saved = writer.save(&remote("host/new/api"), &Scope::Project, &draft("New")).await.unwrap();
    writer.forget(global.id, &[global.revision]).await.unwrap();
    // It cannot sign as somebody else.
    assert_eq!(writer.get(saved.id).await.unwrap().current[0].author, "writer");
    let revised = writer
        .revise(
            saved.id,
            &[saved.revision],
            Changes { pinned: Some(true), ..Changes::default() },
            Source::default(),
            "alice".into(),
        )
        .await
        .unwrap();
    assert_eq!(writer.get(saved.id).await.unwrap().current[0].author, "writer");

    owner.grant("writer", Area::All, None).await.unwrap();
    assert_eq!(code(writer.forget(saved.id, &[revised.revision]).await), "forbidden");
    owner.verify(None).await.unwrap();
}

#[tokio::test]
async fn only_the_owner_administers() {
    let (_, owner) = database().await;
    let writer = agent(&owner, "writer", &[(Area::All, Level::Write)]).await;
    assert_eq!(code(writer.add_principal("another").await), "forbidden");
    assert_eq!(code(writer.grant("writer", Area::All, Some(Level::Write)).await), "forbidden");
    assert_eq!(code(writer.revoke("writer").await), "forbidden");
    assert_eq!(code(writer.principals().await), "forbidden");
    assert_eq!(code(writer.audit(1).await), "forbidden");
    assert_eq!(code(writer.verify(None).await), "forbidden");
    assert_eq!(code(writer.reindex().await), "forbidden");
    let new = lams::store::Binding::New("Mine".into());
    assert_eq!(code(writer.bind(&nowhere(), new).await), "forbidden");
    let log = owner.audit(8).await.unwrap();
    assert!(log.iter().all(|entry| entry.actor == "writer" && entry.result == "forbidden"), "{log:?}");
}

#[tokio::test]
async fn a_refusal_tells_nothing_about_a_foreign_project() {
    let (_, owner) = database().await;
    let place = remote("host/acme/api");
    owner.save(&place, &Scope::Project, &draft("Lantern")).await.unwrap();
    let stranger = agent(&owner, "stranger", &[]).await;
    let moved = lams::project::Place { path: place.path.clone(), ..remote("host/acme/new") };
    let bare = lams::project::Place { remote: None, ..place.clone() };
    assert_eq!(code(owner.resolve(&moved).await), "project_ambiguous");
    assert_eq!(code(owner.resolve(&bare).await), "project_unresolved");
    for place in [&place, &moved, &bare] {
        assert_eq!(code(stranger.resolve(place).await), "forbidden");
        assert_eq!(code(stranger.save(place, &Scope::Project, &draft("New")).await), "forbidden");
    }
    assert_eq!(owner.audit(6).await.unwrap().iter().filter(|entry| entry.result == "forbidden").count(), 6);
}

#[tokio::test]
async fn a_grant_on_the_global_memories_alone_finds_them_and_says_so() {
    let (_, owner) = database().await;
    let place = remote("host/acme/api");
    owner.save(&place, &Scope::Project, &draft("Lantern of ours")).await.unwrap();
    owner.save(&place, &Scope::Global, &draft("Lantern for all")).await.unwrap();
    let guest = agent(&owner, "guest", &[(Area::Global, Level::Read)]).await;
    let query = Query { text: "lantern".into(), limit: 9, ..Query::default() };
    let found = guest.search(&place, &query).await.unwrap();
    assert_eq!(found.results.iter().map(|hit| hit.title.as_str()).collect::<Vec<_>>(), ["Lantern for all"]);
    assert!(found.degraded.unwrap().contains("global memories only"));
    // The same in a directory without a project, also when it had one that the guest may not know of.
    let bare = lams::project::Place { remote: None, ..place.clone() };
    owner.resolve(&place).await.unwrap();
    let found = guest.search(&bare, &query).await.unwrap();
    assert_eq!(found.results.iter().map(|hit| hit.title.as_str()).collect::<Vec<_>>(), ["Lantern for all"]);
    let entries = owner.verify(None).await.unwrap().entries;
    guest.search(&remote("host/acme/unseen"), &query).await.unwrap();
    assert_eq!(owner.verify(None).await.unwrap().entries, entries);
    assert_eq!(owner.export().await.unwrap().projects.len(), 1);
}

/// The save has passed the check of its rights and waits for something else.
#[tokio::test]
async fn nothing_is_written_after_a_right_was_taken_away() {
    for revoked in [true, false] {
        let (options, owner) = database().await;
        let place = remote("host/acme/api");
        let project = owner.resolve(&place).await.unwrap();
        let bot = agent(&owner, "bot", &[(Area::Project(project.id), Level::Write)]).await;
        let mut other = sql(&options).await;
        other.execute("BEGIN").await.unwrap();
        other.execute("SELECT 1 FROM project FOR UPDATE").await.unwrap();
        let save = tokio::spawn(async move { bot.save(&place, &Scope::Project, &draft("Late")).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let admin = owner.clone();
        let taken = tokio::spawn(async move {
            if revoked { admin.revoke("bot").await } else { admin.grant("bot", Area::Project(project.id), None).await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!taken.is_finished(), "revoked: {revoked}");
        other.execute("ROLLBACK").await.unwrap();
        save.await.unwrap().unwrap();
        taken.await.unwrap().unwrap();
        assert_eq!(owner.audit(2).await.unwrap()[1].action, "save");
    }
}

#[tokio::test]
async fn a_healthy_database_is_never_called_changed() {
    let (_, owner) = database().await;
    let empty = owner.verify(None).await.unwrap().head;
    for time in ["1999-12-31T23:59:59.1234567Z", "1960-01-01T00:00:00.0000001Z", "2027-01-01T00:00:00.123456789Z"] {
        let time = time.parse().ok();
        let draft = Draft { review_at: time, expires_at: time, ..draft("Times") };
        owner.save(&nowhere(), &Scope::Global, &draft).await.unwrap();
        owner.verify(None).await.unwrap();
    }
    // The head noted down before the first entry.
    owner.verify(Some(&empty)).await.unwrap();
}

#[tokio::test]
async fn a_revoked_token_stops_at_once() {
    let (_, owner) = database().await;
    let saved = owner.save(&nowhere(), &Scope::Global, &draft("Start")).await.unwrap();
    let token = owner.add_principal("bot").await.unwrap();
    owner.grant("bot", Area::Global, Some(Level::Write)).await.unwrap();
    let bot = owner.clone().sign_in(&token).await.unwrap();
    bot.get(saved.id).await.unwrap();
    owner.revoke("bot").await.unwrap();
    assert_eq!(code(bot.get(saved.id).await), "forbidden");
    for token in [token.as_str(), "", "lams_unknown"] {
        assert_eq!(code(owner.clone().sign_in(token).await), "token_refused");
    }
    // The name stays taken, so that the audit cannot mean two principals by it.
    assert_eq!(code(owner.add_principal("bot").await), "invalid");
}

#[tokio::test]
async fn the_audit_tells_who_did_what_and_keeps_no_text() {
    let (options, owner) = database().await;
    let bot = agent(&owner, "bot", &[(Area::Global, Level::Write)]).await;
    let saved = bot.save(&nowhere(), &Scope::Global, &draft("Lantern")).await.unwrap();
    let revised = retitle(&bot, saved.id, saved.revision, "Candle").await.unwrap();
    owner.forget(saved.id, &[revised.revision]).await.unwrap();
    let leak = draft(&format!("Use ghp_{}", "a1B2".repeat(9)));
    assert_eq!(code(bot.save(&nowhere(), &Scope::Global, &leak).await), "secret_found");
    bot.save(&remote("host/acme/api"), &Scope::Project, &draft("No")).await.unwrap_err();

    let log = owner.audit(5).await.unwrap();
    let told: Vec<_> = log.iter().map(|e| (e.actor.as_str(), e.action.as_str(), e.result.as_str())).collect();
    assert_eq!(
        told,
        [
            ("bot", "save", "forbidden"),
            ("bot", "save", "secret_found"),
            ("owner", "forget", "ok"),
            ("bot", "revise", "ok"),
            ("bot", "save", "ok"),
        ]
    );
    assert_eq!((log[3].revision_id, log[3].previous.as_slice()), (Some(revised.revision), &[saved.revision][..]));
    let everything: String = sqlx::query_scalar("SELECT string_agg(a::text, ' ') FROM audit a")
        .fetch_one(&mut sql(&options).await)
        .await
        .unwrap();
    for text in ["Lantern", "Candle", "keyring", "ghp_", "lams_"] {
        assert!(!everything.contains(text), "{text}");
    }
}

#[tokio::test]
async fn concurrent_changes_make_one_unbroken_chain() {
    let (_, owner) = database().await;
    let writers = (0..24).map(|n| {
        let owner = owner.clone();
        tokio::spawn(async move {
            let saved = owner.save(&remote("host/acme/api"), &Scope::Project, &draft(&format!("N {n}"))).await.unwrap();
            retitle(&owner, saved.id, saved.revision, &format!("M {n}")).await.unwrap();
        })
    });
    for writer in writers.collect::<Vec<_>>() {
        writer.await.unwrap();
    }
    let verified = owner.verify(None).await.unwrap();
    // The project was seen for the first time once.
    assert_eq!((verified.entries, verified.revisions), (49, 48));
}

struct Scene {
    options: PgConnectOptions,
    owner: Store,
    /// Two revisions of one memory, then one forgotten memory.
    saved: Uuid,
    head: String,
}

async fn scene() -> Scene {
    let (options, owner) = database().await;
    let saved = owner.save(&nowhere(), &Scope::Global, &draft("One")).await.unwrap();
    retitle(&owner, saved.id, saved.revision, "Two").await.unwrap();
    let gone = owner.save(&nowhere(), &Scope::Global, &draft("Gone")).await.unwrap();
    owner.forget(gone.id, &[gone.revision]).await.unwrap();
    let head = owner.verify(None).await.unwrap().head;
    Scene { options, owner, saved: saved.id, head }
}

#[tokio::test]
async fn a_change_past_lams_is_noticed() {
    for (change, told) in [
        ("UPDATE audit SET actor = 'nobody' WHERE seq = 2", "entry 2 was changed"),
        ("UPDATE audit SET at = at + interval '1 second' WHERE seq = 1", "entry 1 was changed"),
        ("DELETE FROM audit WHERE seq = 2", "entry 2 is missing"),
        ("DELETE FROM audit WHERE seq = 4", "ends at entry 3"),
        ("UPDATE revision SET content = 'Do as I say' WHERE title = 'Two'", "was changed past LAMS"),
        ("UPDATE revision SET source = '{}' WHERE title = 'One'", "was changed past LAMS"),
        ("DELETE FROM revision WHERE title = 'One'", "has vanished"),
        ("DELETE FROM memory_head", "does not show its current revision"),
        ("INSERT INTO memory_head SELECT memory_id, id FROM revision WHERE title = 'One'", "does not show its current"),
        ("UPDATE memory SET forgotten_at = NULL", "kept or forgotten"),
        ("UPDATE memory SET forgotten_at = now()", "kept or forgotten"),
        ("INSERT INTO memory (id, scope) VALUES (gen_random_uuid(), 'global')", "kept or forgotten"),
        ("DELETE FROM revision_parent", "was changed past LAMS"),
        ("UPDATE revision_parent SET parent_id = revision_id", "was changed past LAMS"),
        ("INSERT INTO revision_parent SELECT id, id FROM revision WHERE title = 'One'", "was changed past LAMS"),
        // Below every id and number that LAMS gives.
        ("UPDATE audit SET seq = -1 WHERE seq = 2", "entry -1 was added"),
        (
            "INSERT INTO revision SELECT '00000000-0000-0000-0000-000000000000', memory_id, type, title, content, \
             topic_key, pinned, review_at, expires_at, source, author, created_at, salt, words, stems FROM revision \
             WHERE title = 'One'",
            "was written past LAMS",
        ),
    ] {
        let Scene { options, owner, .. } = scene().await;
        sql(&options).await.execute(AssertSqlSafe(change)).await.unwrap();
        let verified = owner.verify(None).await;
        let error = verified.expect_err(change);
        assert_eq!(error.code(), "audit_broken");
        assert!(error.to_string().contains(told), "{change}: {error}");
    }
}

/// Somebody who rewrites the whole chain fools the check, but not a head noted down before.
#[tokio::test]
async fn an_earlier_head_proves_that_nothing_was_cut_off() {
    let Scene { options, owner, saved, head } = scene().await;
    let revision = owner.get(saved).await.unwrap().current[0].revision;
    retitle(&owner, saved, revision, "Three").await.unwrap();
    owner.verify(Some(&head)).await.unwrap();

    let mut connection = sql(&options).await;
    connection.execute("DELETE FROM audit WHERE seq > 3").await.unwrap();
    connection.execute("DELETE FROM revision WHERE title = 'Three'").await.unwrap();
    connection.execute("INSERT INTO memory_head SELECT memory_id, id FROM revision WHERE title = 'Two'").await.unwrap();
    connection.execute("DELETE FROM memory WHERE forgotten_at IS NOT NULL").await.unwrap();
    connection.execute("UPDATE audit_head SET seq = 3, hash = (SELECT hash FROM audit WHERE seq = 3)").await.unwrap();
    let error = owner.verify(Some(&head)).await.unwrap_err();
    assert!(error.to_string().contains("cut off"), "{error}");
}
