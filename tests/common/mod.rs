//! What the tests against a real pgrust share.
#![allow(dead_code, reason = "each test file uses its own part")]

use std::process::Command;
use std::str::FromStr;

use lams::Result;
use lams::memory::{Changes, Draft, Kind, Source};
use lams::model::{DIMENSIONS, Embed};
use lams::project::Place;
use lams::store::Store;
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions, Executor, PgConnection};
use uuid::Uuid;

/// An empty database of this test's own. The server is a throwaway, so nothing drops it.
pub async fn empty_database() -> PgConnectOptions {
    let url = std::env::var("LAMS_TEST_DATABASE_URL").expect("run the tests with `just test`");
    let server = PgConnectOptions::from_str(&url).unwrap();
    let name = format!("t_{}", Uuid::new_v4().simple());
    let mut connection = server.connect().await.unwrap();
    connection.execute(AssertSqlSafe(format!("CREATE DATABASE {name}"))).await.unwrap();
    server.database(&name)
}

pub async fn database() -> (PgConnectOptions, Store) {
    let options = empty_database().await;
    Store::init(&options).await.unwrap();
    let store = Store::open(options.clone()).await.unwrap();
    (options, store)
}

pub async fn sql(options: &PgConnectOptions) -> PgConnection {
    options.connect().await.unwrap()
}

pub fn draft(title: &str) -> Draft {
    Draft {
        kind: Kind::Decision.as_str().into(),
        title: title.into(),
        content: "Keep the token in the keyring".into(),
        topic_key: Some(format!("auth/{title}")),
        pinned: false,
        review_at: None,
        expires_at: "2030-01-01T00:00:00Z".parse().ok(),
        source: Source { file: Some("src/auth.rs".into()), ..Source::default() },
        author: "alice".into(),
    }
}

pub fn remote(key: &str) -> Place {
    Place { remote: Some(key.into()), path: format!("/{key}"), branch: None, commit: None }
}

pub fn nowhere() -> Place {
    Place { remote: None, path: "/nowhere".into(), branch: None, commit: None }
}

pub async fn retitle(store: &Store, id: Uuid, expected: Uuid, title: &str) -> Result<lams::memory::Saved> {
    let changes = Changes { title: Some(title.into()), ..Changes::default() };
    store.revise(id, &[expected], changes, Source::default(), "bob".into()).await
}

/// Texts with the same letters mean the same to it.
pub struct Letters;

impl Embed for Letters {
    fn embed(&self, text: &str) -> std::result::Result<Vec<f32>, String> {
        let mut meaning = vec![0.0; DIMENSIONS];
        meaning[0] = 1.0;
        for letter in text.bytes() {
            meaning[usize::from(letter)] += 1.0;
        }
        Ok(meaning)
    }
}

pub fn url(options: &PgConnectOptions) -> String {
    let database = options.get_database().unwrap();
    format!("postgres://postgres@{}:{}/{database}", options.get_host(), options.get_port())
}

pub fn repository(origin: &str) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    for args in [&["init", "-q", "-b", "main"][..], &["remote", "add", "origin", origin]] {
        assert!(Command::new("git").arg("-C").arg(directory.path()).args(args).status().unwrap().success());
    }
    directory
}
