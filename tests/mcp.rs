//! An agent's conversation with `lams mcp`.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::{database, draft, remote, repository, url};
use lams::access::{Area, Level};
use lams::memory::{Draft, Kind, Scope};
use lams::project::Place;
use serde_json::{Value, json};

struct Agent {
    child: Child,
    to: Option<ChildStdin>,
    from: BufReader<ChildStdout>,
    asked: u64,
}

impl Agent {
    fn start(url: &str, directory: &Path, token: Option<&str>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lams"));
        command.args(["mcp", "--database-url", url]).current_dir(directory).env("LAMS_MODEL_DIR", "/nowhere");
        if let Some(token) = token {
            command.env("LAMS_TOKEN", token);
        }
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let (to, from) = (child.stdin.take(), BufReader::new(child.stdout.take().unwrap()));
        let mut agent = Self { child, to, from, asked: 0 };
        let hello = json!({
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" },
        });
        let answer = agent.ask("initialize", &hello);
        assert!(answer["instructions"].as_str().unwrap().contains("two records that never meet"), "{answer}");
        agent.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        agent
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.to.as_mut().unwrap(), "{message}").unwrap();
    }

    fn ask(&mut self, method: &str, params: &Value) -> Value {
        self.asked += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": self.asked, "method": method, "params": params }));
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], self.asked, "{answer}");
        answer["result"].clone()
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Value {
        let answer = self.ask("tools/call", &json!({ "name": tool, "arguments": arguments }));
        let envelope: Value = serde_json::from_str(answer["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(answer["isError"] == true, envelope["ok"] == false, "{answer}");
        envelope
    }

    /// Nothing but answers may have come out.
    fn stop(mut self) {
        drop(self.to.take());
        let mut rest = String::new();
        self.from.read_line(&mut rest).unwrap();
        assert_eq!(rest, "");
        assert!(self.child.wait().unwrap().success());
    }
}

#[tokio::test]
async fn an_agent_saves_finds_revises_and_hands_over() {
    let (options, _) = database().await;
    let directory = repository("git@github.com:acme/api.git");
    let mut agent = Agent::start(&url(&options), directory.path(), None);
    let fact = json!({
        "type": "decision", "title": "Tokens live in the keyring", "content": "Files leaked twice through backups",
        "topic_key": "auth/token-storage", "file": "src/auth.rs",
    });
    let saved = agent.call("mem_save", &fact);
    let (id, revision) = (&saved["data"]["id"], &saved["data"]["revision"]);
    let again = agent.call("mem_save", &fact);
    assert_eq!((&again["error"]["code"], &again["error"]["id"]), (&json!("topic_taken"), id));
    assert_eq!(again["error"]["current_revisions"], json!([revision]));

    let found = agent.call("mem_search", &json!({ "query": "where do we keep tokens" }));
    assert_eq!(&found["data"]["results"][0]["id"], id);
    let changes = json!({ "id": id, "expected_revisions": [revision], "title": "Tokens live in the system keyring" });
    assert_eq!(agent.call("mem_revise", &changes)["ok"], true);
    assert_eq!(agent.call("mem_revise", &changes)["error"]["code"], "revision_conflict");
    let read = agent.call("mem_get", &json!({ "id": id, "history": true }));
    assert_eq!(read["data"]["current"][0]["source"]["file"], "src/auth.rs");
    assert_eq!(read["data"]["current"][0]["source"]["branch"], "main");
    assert_eq!(read["data"]["history"].as_array().unwrap().len(), 2);

    // The second summary takes the place of the first.
    let first = agent.call("mem_summary", &json!({ "title": "Token storage", "content": "Half done" }));
    let second = agent.call("mem_summary", &json!({ "title": "Token storage", "content": "All done" }));
    assert_eq!(first["data"]["id"], second["data"]["id"]);
    let repeated = agent.call("mem_summary", &json!({ "title": "Token storage", "content": "All done" }));
    assert_eq!(repeated["data"], second["data"]);
    let named = json!({ "title": "Another session", "content": "x", "session": "s-2" });
    let another = agent.call("mem_summary", &named);
    assert_ne!(another["data"]["id"], second["data"]["id"]);
    let another = agent.call("mem_get", &json!({ "id": another["data"]["id"] }));
    assert_eq!(another["data"]["current"][0]["source"]["session"], "s-2");
    agent.stop();

    let mut next = Agent::start(&url(&options), directory.path(), None);
    let context = next.call("mem_context", &json!({}));
    let known: Vec<_> = context["data"]["memories"].as_array().unwrap().iter().map(|hit| &hit["snippet"]).collect();
    assert_eq!(known, ["x", "All done", "Files leaked twice through backups"]);
    let forget = json!({ "id": id, "expected_revisions": [read["data"]["current"][0]["revision"]] });
    assert_eq!(next.call("mem_forget", &forget)["ok"], true);
    assert_eq!(next.call("mem_get", &json!({ "id": id }))["error"]["code"], "forgotten");
    next.stop();
}

#[tokio::test]
async fn a_mistake_is_explained_to_the_agent() {
    let (options, owner) = database().await;
    let directory = repository("git@github.com:acme/api.git");
    let token = owner.add_principal("bot").await.unwrap();
    owner.grant("bot", Area::Global, Some(Level::Read)).await.unwrap();
    let mut agent = Agent::start(&url(&options), directory.path(), Some(&token));
    let note = |title: &str| json!({ "type": "lesson", "title": title, "content": "x" });
    let russian = agent.call("mem_save", &note("Гонка"));
    assert_eq!(russian["error"]["code"], "not_english");
    assert!(russian["error"]["message"].as_str().unwrap().contains("duplicate"));
    assert_eq!(agent.call("mem_save", &note("Race"))["error"]["code"], "forbidden");
    assert_eq!(agent.call("mem_search", &json!({ "query": "x", "limit": 51 }))["error"]["code"], "invalid");
    let mistyped = agent.call("mem_search", &json!({ "query": "x", "scoep": "all" }));
    assert!(mistyped["error"]["message"].as_str().unwrap().contains("scoep"), "{mistyped}");
    assert_eq!(agent.call("mem_drop_everything", &json!({}))["error"]["code"], "invalid");
    agent.stop();
}

/// The work goes on without the memory, and the memory comes back without a restart of the agent.
#[tokio::test]
async fn an_agent_starts_without_the_database() {
    let directory = repository("git@github.com:acme/api.git");
    let mut agent = Agent::start("postgres://nobody:hunter2@127.0.0.1:1/none", directory.path(), None);
    let listed = agent.ask("tools/list", &json!({}));
    assert_eq!(listed["tools"].as_array().unwrap().len(), 7);
    for _ in 0..2 {
        let refused = agent.call("mem_context", &json!({}));
        assert_eq!(refused["error"]["code"], "database_unavailable");
        assert!(!refused.to_string().contains("hunter2"));
    }
    agent.stop();
}

/// The names, the arguments and the texts are a contract with every agent. After a change on purpose:
/// `LAMS_BLESS=1 cargo nextest run --test mcp`.
#[test]
fn the_tools_are_the_agreed_ones() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mcp/tools.json");
    let tools = serde_json::to_string_pretty(&lams::tools::list()).unwrap() + "\n";
    if std::env::var_os("LAMS_BLESS").is_some() {
        std::fs::write(path, &tools).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), tools);
}

#[tokio::test]
async fn a_context_is_bounded_and_begins_with_what_binds() {
    let (_, store) = database().await;
    let place = remote("host/acme/api");
    let of = |kind: Kind, title: &str| Draft { kind: kind.as_str().into(), ..draft(title) };
    let save = async |scope: Scope, draft: Draft| store.save(&place, &scope, &draft).await.unwrap();
    save(Scope::Project, of(Kind::Decision, "Decision")).await;
    save(Scope::Project, of(Kind::Bugfix, "Bugfix")).await;
    save(Scope::Project, Draft { pinned: true, ..of(Kind::Discovery, "Pinned") }).await;
    save(Scope::Project, Draft { review_at: "2020-01-01T00:00:00Z".parse().ok(), ..of(Kind::Lesson, "Due") }).await;
    save(Scope::Global, of(Kind::Preference, "Preference")).await;
    save(Scope::Project, of(Kind::Constraint, "Constraint")).await;
    save(Scope::Branch("other".into()), of(Kind::Constraint, "Elsewhere")).await;
    for n in 1..=5 {
        save(Scope::Project, of(Kind::Summary, &format!("Summary {n}"))).await;
    }
    let titles = |context: &lams::store::search::Context| -> Vec<String> {
        context.memories.iter().map(|hit| hit.title.clone()).collect()
    };
    let context = store.context(&place, None, 32_000).await.unwrap();
    let expected = ["Pinned", "Constraint", "Preference", "Summary 5", "Summary 4", "Summary 3", "Decision", "Due"];
    assert_eq!((titles(&context), context.omitted), (expected.map(String::from).to_vec(), 0));

    let small = store.context(&place, None, 900).await.unwrap();
    assert!(serde_json::to_string(&small.memories).unwrap().len() <= 900);
    assert_eq!(titles(&small)[0], "Pinned");
    assert_eq!(small.memories.len() + small.omitted, 8);

    // However many summaries there are, they hide neither the decisions nor each other.
    for n in 0..201 {
        save(Scope::Project, Draft { pinned: n < 3, ..of(Kind::Summary, &format!("Session {n}")) }).await;
    }
    let crowded = titles(&store.context(&place, None, 32_000).await.unwrap());
    for title in ["Session 0", "Session 200", "Session 198", "Decision", "Due"] {
        assert!(crowded.contains(&title.to_owned()), "{title}: {crowded:?}");
    }
    assert!(!crowded.contains(&"Session 197".to_owned()));

    // However many newer memories there are, what binds is not crowded out.
    for n in 0..201 {
        save(Scope::Project, of(Kind::Decision, &format!("Later {n}"))).await;
    }
    let binding = titles(&store.context(&place, None, 32_000).await.unwrap());
    assert!(binding.contains(&"Pinned".to_owned()) && binding.contains(&"Constraint".to_owned()), "{binding:?}");
    let elsewhere = Place { branch: Some("other".into()), ..place.clone() };
    assert!(titles(&store.context(&elsewhere, None, 32_000).await.unwrap()).contains(&"Elsewhere".to_owned()));
}
