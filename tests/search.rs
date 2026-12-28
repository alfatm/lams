//! How well the search finds, on notes and queries written without knowledge of its code.
//! `just eval` prints the figures; with the model installed it measures the meanings too.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use lams::memory::{Draft, Scope, Source};
use lams::model::{self, Model};
use lams::project::Place;
use lams::store::Store;
use lams::store::search::Query;
use serde::Deserialize;
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions, Executor};
use uuid::Uuid;

#[derive(Deserialize)]
struct Note {
    key: String,
    r#type: String,
    title: String,
    content: String,
    topic_key: Option<String>,
    file: Option<String>,
    symbol: Option<String>,
}

#[derive(Deserialize)]
struct Asked {
    query: String,
    kind: String,
    split: String,
    relevant: BTreeMap<String, u8>,
}

fn read<T: for<'a> Deserialize<'a>>(name: &str) -> Vec<T> {
    let path = format!("{}/tests/search/{name}.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn place() -> Place {
    Place { remote: Some("host/acme/field".into()), path: "/field".into(), branch: None, commit: None }
}

async fn filled(model: Result<Model, String>) -> (Store, HashMap<Uuid, String>) {
    let url = std::env::var("LAMS_TEST_DATABASE_URL").expect("run the tests with `just test`");
    let server = PgConnectOptions::from_str(&url).unwrap();
    let name = format!("t_{}", Uuid::new_v4().simple());
    server.connect().await.unwrap().execute(AssertSqlSafe(format!("CREATE DATABASE {name}"))).await.unwrap();
    let options = server.database(&name);
    Store::init(&options).await.unwrap();
    let store = Store::open(options).await.unwrap().with_model(model);
    let mut keys = HashMap::new();
    for note in read::<Note>("memories") {
        let source = Source { file: note.file, symbol: note.symbol, ..Source::default() };
        let draft = Draft {
            kind: note.r#type,
            title: note.title,
            content: note.content,
            topic_key: note.topic_key,
            pinned: false,
            review_at: None,
            expires_at: None,
            source,
            author: "eval".into(),
        };
        let saved = store.save(&place(), &Scope::Project, &draft).await;
        keys.insert(saved.unwrap_or_else(|error| panic!("{}: {error}", note.key)).revision, note.key);
    }
    (store, keys)
}

/// The figures of one kind of queries.
#[derive(Default, Clone, Copy)]
struct Quality {
    queries: f64,
    /// The share of the answers among the first eight results.
    recall: f64,
    /// One over the place of the first answer.
    rank: f64,
    results: f64,
    weak: f64,
}

async fn measure(store: &Store, keys: &HashMap<Uuid, String>, split: &str) -> BTreeMap<String, Quality> {
    let mut table: BTreeMap<String, Quality> = BTreeMap::new();
    for asked in read::<Asked>("queries").into_iter().filter(|asked| asked.split == split) {
        let query = Query { text: asked.query.clone(), limit: 8, ..Query::default() };
        let found = store.search(&place(), &query).await.unwrap();
        let results: Vec<&str> = found.results.iter().map(|hit| keys[&hit.revision].as_str()).collect();
        let answers: Vec<&str> =
            asked.relevant.iter().filter(|(_, grade)| **grade == 2).map(|(k, _)| k.as_str()).collect();
        let hit = answers.iter().filter(|answer| results.contains(answer)).count();
        let first = results.iter().position(|result| answers.contains(result));
        if first.is_none() && !answers.is_empty() {
            println!("missed {}: {}", asked.kind, asked.query);
        }
        let group = if answers.is_empty() { "none" } else { "all" };
        let kinds = if answers.is_empty() { vec![group] } else { vec![group, asked.kind.as_str()] };
        for kind in kinds {
            let quality = table.entry(kind.to_owned()).or_default();
            quality.queries += 1.0;
            quality.recall += hit as f64 / answers.len().max(1) as f64;
            quality.rank += first.map_or(0.0, |place| 1.0 / (place + 1) as f64);
            quality.results += results.len() as f64;
            quality.weak += f64::from(u8::from(found.weak));
        }
    }
    println!("{split:12} queries  recall@8  MRR   results  weak");
    for (kind, quality) in &mut table {
        for sum in [&mut quality.recall, &mut quality.rank, &mut quality.results, &mut quality.weak] {
            *sum /= quality.queries;
        }
        let Quality { queries, recall, rank, results, weak } = quality;
        println!("{kind:12} {queries:7} {recall:9.2} {rank:5.2} {results:8.1} {weak:5.2}");
    }
    table
}

#[tokio::test]
async fn words_alone_find_names_and_typos() {
    let (store, keys) = filled(Err("not in this test".into())).await;
    let table = measure(&store, &keys, "test").await;
    for kind in ["identifier", "keywords", "typo"] {
        assert!(table[kind].rank >= 0.85, "{kind}: {}", table[kind].rank);
    }
    assert!(table["none"].weak >= 0.5);
}

#[tokio::test]
#[ignore = "needs the installed model: `just eval`"]
async fn meanings_find_paraphrases_too() {
    let model = Model::load(&model::directory().unwrap()).unwrap();
    let (store, keys) = filled(Ok(model)).await;
    measure(&store, &keys, "tune").await;
    let table = measure(&store, &keys, "test").await;
    assert!(table["all"].recall >= 0.8 && table["all"].rank >= 0.7);
    assert!(table["paraphrase"].recall >= 0.6);
}
