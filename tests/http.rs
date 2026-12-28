//! The programs of a host talking to `lams serve`.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

use common::{database, repository, url};
use lams::access::{Area, Level};
use serde_json::{Value, json};

struct Server {
    child: Child,
    address: String,
}

impl Server {
    /// As systemd does.
    fn terminate(&mut self) {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
        for _ in 0..80 {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("the server does not end");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        _ = self.child.kill();
        self.child.wait().unwrap();
    }
}

impl Server {
    fn start(url: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lams"))
            .args(["serve", "--listen", "127.0.0.1:0", "--database-url", url])
            .env("LAMS_MODEL_DIR", "/nowhere")
            .env("LAMS_CONFIG_DIR", "/nowhere")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stderr.take().unwrap()).read_line(&mut line).unwrap();
        let said: Value = serde_json::from_str(&line).unwrap();
        Self { child, address: format!("http://{}", said["listening"].as_str().unwrap()) }
    }

    fn post(&self, path: &str, token: Option<&str>, headers: &[(&str, &str)], body: &Value) -> (u16, Value) {
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        let mut request = agent
            .post(format!("{}{path}", self.address))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send(body.to_string()).unwrap();
        let text = response.body_mut().read_to_string().unwrap();
        (response.status().as_u16(), serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
}

#[tokio::test]
async fn every_request_is_signed_in_by_itself() {
    let (options, owner) = database().await;
    let directory = repository("git@github.com:acme/api.git");
    let directory = directory.path().to_str().unwrap();
    let token = owner.add_principal("bot").await.unwrap();
    owner.grant("bot", Area::Global, Some(Level::Read)).await.unwrap();
    let server = Server::start(&url(&options));
    let global = json!({
        "type": "lesson", "title": "Retry twice", "content": "x", "scope": "global", "directory": directory,
    });
    let save = |token| server.post("/v1/mem_save", token, &[], &global);
    let code = |(status, answer): (u16, Value)| (status, answer["error"]["code"].as_str().unwrap().to_owned());
    assert_eq!(code(save(None)), (401, "token_refused".into()));
    assert_eq!(code(save(Some("lams_wrong"))), (401, "token_refused".into()));
    assert_eq!(code(server.post("/mcp", None, &[], &json!({}))), (401, "token_refused".into()));
    assert_eq!(code(save(Some(&token))), (403, "forbidden".into()));
    owner.grant("bot", Area::Global, Some(Level::Write)).await.unwrap();
    let (status, saved) = save(Some(&token));
    assert_eq!((status, &saved["ok"]), (200, &json!(true)), "{saved}");
    let (_, read) = server.post("/v1/mem_get", Some(&token), &[], &json!({ "id": saved["data"]["id"] }));
    assert_eq!(read["data"]["current"][0]["author"], "bot");

    let here = |directory: &str| {
        let query = json!({ "query": "retry", "directory": directory });
        server.post("/v1/mem_search", Some(&token), &[], &query)
    };
    assert_eq!(here(directory).1["data"]["results"][0]["title"], "Retry twice");
    assert_eq!(code(here("relative")), (400, "invalid".into()));

    let summary = json!({ "title": "Done", "content": "x", "directory": directory });
    assert_eq!(code(server.post("/v1/mem_summary", Some(&token), &[], &summary)), (400, "invalid".into()));
    let session = [("Lams-Session", "s1")];
    assert_eq!(server.post("/v1/mem_summary", Some(&token), &session, &summary).0, 403);

    // MCP takes the same way in, and a revocation counts for the next request.
    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "mem_search", "arguments": { "query": "retry", "directory": directory } },
    });
    let version = ("MCP-Protocol-Version", "2025-06-18");
    let (status, answer) = server.post("/mcp", Some(&token), &[version], &call);
    assert_eq!(status, 200, "{answer}");
    assert!(answer["result"]["content"][0]["text"].as_str().unwrap().contains("Retry twice"), "{answer}");
    assert_eq!(server.post("/mcp", Some(&token), &[version, ("Origin", "https://evil.example")], &call).0, 403);
    owner.revoke("bot").await.unwrap();
    assert_eq!(server.post("/mcp", Some(&token), &[version], &call).0, 401);
    assert_eq!(save(Some(&token)).0, 401);
}

#[test]
fn the_server_starts_without_the_database_and_only_on_loopback() {
    let mut server = Server::start("postgres://nobody:hunter2@127.0.0.1:1/none");
    let (status, answer) = server.post("/v1/mem_get", Some("lams_x"), &[], &json!({}));
    assert_eq!((status, &answer["error"]["code"]), (503, &json!("database_unavailable")));
    assert!(!answer.to_string().contains("hunter2"));
    let mut unfinished = TcpStream::connect(server.address.trim_start_matches("http://")).unwrap();
    unfinished.write_all(b"POST /v1/mem_get HT").unwrap();
    server.terminate();

    let open = ["serve", "--listen", "0.0.0.0:0", "--database-url", "postgres://x@127.0.0.1:1/x"];
    let refused = Command::new(env!("CARGO_BIN_EXE_lams")).args(open).output().unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stdout).contains("loopback"));
}
