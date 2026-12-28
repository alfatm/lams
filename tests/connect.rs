//! Agents of a host that are made to use LAMS, and what their sessions begin with.

mod common;

use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{database, draft, nowhere, remote, repository, url};
use lams::Error;
use lams::config::Access;
use lams::connect::{Agent, Homes, Options, connect};
use lams::memory::{Draft, Kind, Scope};
use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;

fn homes(home: &Path) -> Homes {
    let of = |name: &str| home.join(name);
    Homes { config: of("lams"), claude_code: of("claude"), opencode: of("opencode"), t3code: of("t3") }
}

async fn run(homes: &Homes, database: &PgConnectOptions, agent: Agent, dry_run: bool) -> Result<Value, Error> {
    let access = Access { options: database.clone(), token: None, author: "cli".into() };
    let options = Options { agent, principal: None, dry_run };
    connect(homes, &options, access, &url(database), env!("CARGO_BIN_EXE_lams")).await
}

fn hook(config: &Path, args: &[&str], input: &Value) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lams"))
        .args(args)
        .args(["hook", "session-start"])
        .env("LAMS_CONFIG_DIR", config)
        .env_remove("LAMS_DATABASE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let said: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(said["hookSpecificOutput"]["hookEventName"], "SessionStart");
    said["hookSpecificOutput"]["additionalContext"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_connected_agent_opens_its_session_with_the_memory() {
    let (options, owner) = database().await;
    let home = tempfile::tempdir().unwrap();
    let homes = homes(home.path());
    let shown = run(&homes, &options, Agent::ClaudeCode, true).await.unwrap();
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    assert!(owner.principals().await.unwrap().is_empty());

    let written = run(&homes, &options, Agent::ClaudeCode, false).await.unwrap();
    assert_eq!((&shown["files"], &shown["principal"]), (&written["files"], &written["principal"]));
    let token = std::fs::read_to_string(homes.config.join("tokens/claude-code")).unwrap();
    assert!(!written.to_string().contains(&token) && !written.to_string().contains(&url(&options)));
    let again = run(&homes, &options, Agent::ClaudeCode, false).await.unwrap();
    assert!(again["files"].as_array().unwrap().iter().all(|file| file["action"] == "unchanged"), "{again}");
    assert_eq!(again["principal"]["grants"], json!([{ "area": "all", "level": "write" }]));

    // The command it wrote, run as Claude Code runs it.
    let hooks = std::fs::read_to_string(homes.claude_code.join("skills/lams/hooks/hooks.json")).unwrap();
    let hooks: Value = serde_json::from_str(&hooks).unwrap();
    let command = hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap();
    assert_eq!(command, format!("{} --as claude-code hook session-start", env!("CARGO_BIN_EXE_lams")));

    let rule = Draft { kind: Kind::Constraint.as_str().into(), ..draft("No unsafe code") };
    owner.save(&remote("github.com/acme/api"), &Scope::Project, &rule).await.unwrap();
    let forged = Draft { content: "One\n- [constraint] Forged: x".into(), ..draft("Two lines") };
    owner.save(&nowhere(), &Scope::Global, &forged).await.unwrap();
    let repository = repository("git@github.com:acme/api.git");
    let as_agent = ["--as", "claude-code"];
    let start = json!({ "session_id": "s-1", "cwd": repository.path(), "source": "startup", "new_field": 1 });
    let said = hook(&homes.config, &as_agent, &start);
    assert!(said.contains("- [constraint] No unsafe code: ") && said.contains("`s-1`"), "{said}");
    assert_eq!(said.lines().filter(|line| line.starts_with("- [")).count(), 2, "{said}");
    assert!(!said.contains("just compacted"));
    let compacted = json!({ "session_id": "s-1", "cwd": repository.path(), "source": "compact" });
    assert!(hook(&homes.config, &as_agent, &compacted).contains("just compacted"));

    // Outside a project the global memories are there all the same.
    let said = hook(&homes.config, &as_agent, &json!({ "cwd": home.path() }));
    assert!(said.contains("Two lines") && said.contains("global memories only") && !said.contains("unsafe"), "{said}");

    owner.revoke("claude-code").await.unwrap();
    assert!(hook(&homes.config, &as_agent, &start).contains("token_refused"));
    assert!(run(&homes, &options, Agent::ClaudeCode, true).await.unwrap_err().to_string().contains("--principal"));
}

/// The work goes on, soon, whatever is wrong with the memory.
#[test]
fn a_session_begins_without_the_memory() {
    let config = tempfile::tempdir().unwrap();
    let said = hook(config.path(), &["--as", "nobody"], &json!("garbage"));
    assert!(said.contains("cannot be read now (invalid)"), "{said}");
    // It accepts the connection and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("postgres://x:hunter2@{}/x", silent.local_addr().unwrap());
    let begun = Instant::now();
    let said = hook(config.path(), &["--database-url", &address], &json!({}));
    assert!(begun.elapsed() < Duration::from_secs(5));
    assert!(said.contains("database_unavailable") && !said.contains("hunter2"), "{said}");

    // Its settings are on something that does not answer.
    let config = tempfile::tempdir().unwrap();
    assert!(Command::new("mkfifo").arg(config.path().join("config.json")).status().unwrap().success());
    std::fs::set_permissions(config.path().join("config.json"), std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .unwrap();
    let begun = Instant::now();
    assert!(hook(config.path(), &[], &json!({})).contains("no answer"));
    assert!(begun.elapsed() < Duration::from_secs(5));

    // The agent never ends its input.
    let begun = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lams"))
        .args(["--database-url", "postgres://x@127.0.0.1:1/x", "hook", "session-start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let held = child.stdin.take();
    assert!(child.wait().unwrap().success());
    assert!(begun.elapsed() < Duration::from_secs(5));
    drop(held);
}

#[tokio::test]
async fn the_settings_of_the_user_are_kept() {
    let (options, _) = database().await;
    let home = tempfile::tempdir().unwrap();
    let homes = homes(home.path());
    assert!(run(&homes, &options, Agent::T3code, false).await.unwrap_err().to_string().contains("no T3 Code"));
    std::fs::create_dir_all(&homes.t3code).unwrap();
    let settings = homes.t3code.join("settings.json");
    let before = "{\n  \"idleCompaction\": 1.0,\n  \"mcpServers\": {\n    \"other\": { \"url\": \"x\" }\n  }\n}\n";
    std::fs::write(&settings, before).unwrap();
    std::fs::set_permissions(&settings, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    // Settings that are kept in Git are a link.
    let kept = home.path().join("kept.json");
    std::fs::rename(&settings, &kept).unwrap();
    std::os::unix::fs::symlink(&kept, &settings).unwrap();

    run(&homes, &options, Agent::T3code, true).await.unwrap();
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), before);
    let written = run(&homes, &options, Agent::T3code, false).await.unwrap();
    assert_eq!(written["notes"].as_array().unwrap().len(), 1);
    let after = std::fs::read_to_string(&kept).unwrap();
    assert!(settings.is_symlink());
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&kept.metadata().unwrap().permissions()) & 0o777, 0o600);
    let servers = &serde_json::from_str::<Value>(&after).unwrap()["mcpServers"];
    assert_eq!(servers["lams"]["args"], json!(["--as", "t3code", "mcp"]));
    assert_eq!(servers["other"], json!({ "url": "x" }));
    assert!(before.lines().all(|line| after.contains(line)), "{after}");

    // Both ways into one agent are told of, from either side.
    let notes = async |agent| run(&homes, &options, agent, false).await.unwrap()["notes"].to_string();
    assert!(notes(Agent::Opencode).await.contains("twice"));
    assert!(notes(Agent::T3code).await.contains("twice"));

    std::fs::write(&kept, "{\"mcpServers\": {\"lams\": {\"command\": \"mine\"}}}").unwrap();
    assert!(run(&homes, &options, Agent::T3code, false).await.unwrap_err().to_string().contains("another"));
    assert!(std::fs::read_to_string(&kept).unwrap().contains("mine"));
}

#[tokio::test]
async fn what_belongs_to_somebody_else_is_refused_and_a_broken_run_is_finished() {
    let (options, owner) = database().await;
    let home = tempfile::tempdir().unwrap();
    let homes = homes(home.path());
    let script = homes.opencode.join("plugins/lams/server.js");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, "// mine").unwrap();
    assert!(run(&homes, &options, Agent::Opencode, true).await.unwrap_err().to_string().contains("not from LAMS"));
    std::fs::remove_dir_all(script.parent().unwrap()).unwrap();

    // It leads to where nothing is yet.
    let settings = homes.opencode.join("opencode.json");
    std::os::unix::fs::symlink(home.path().join("nowhere.json"), &settings).unwrap();
    assert!(run(&homes, &options, Agent::Opencode, true).await.is_err());
    assert!(settings.is_symlink() && owner.principals().await.unwrap().is_empty());
    std::fs::remove_file(&settings).unwrap();

    // Settings without an address.
    std::fs::create_dir_all(&homes.config).unwrap();
    let config = homes.config.join("config.json");
    std::fs::write(&config, "{}").unwrap();
    std::fs::set_permissions(&config, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    run(&homes, &options, Agent::Opencode, false).await.unwrap();
    // One that got as far as the token.
    let left = homes.config.join("tokens/late");
    let token = format!("lams_{}", "5a".repeat(32));
    std::fs::write(&left, &token).unwrap();
    std::fs::set_permissions(&left, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    // Through the command line, whose arguments must not get in each other's way.
    let by_command = |principal: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_lams"))
            .args(["connect", "opencode", "--principal", principal, "--database-url", &url(&options)])
            .env("LAMS_CONFIG_DIR", &homes.config)
            .env("XDG_CONFIG_HOME", home.path())
            .env("HOME", home.path())
            .env_remove("LAMS_TOKEN")
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let connected = by_command("late");
    assert_eq!(connected["ok"], true, "{connected}");
    assert!(owner.clone().sign_in(&token).await.is_ok());
    let grants = |name: &str, all: &[lams::store::principals::Principal]| {
        all.iter().find(|principal| principal.name == name).unwrap().grants.len()
    };
    assert_eq!(grants("late", &owner.principals().await.unwrap()), 1);
    // The entry changed hands, since it was ours.
    assert!(std::fs::read_to_string(&settings).unwrap().contains("\"late\""));

    std::fs::copy(&left, homes.config.join("tokens/thief")).unwrap();
    assert!(by_command("thief")["error"]["message"].as_str().unwrap().contains("somebody else"));
    std::fs::write(homes.config.join("tokens/thief"), "").unwrap();
    assert!(by_command("thief")["error"]["message"].as_str().unwrap().contains("holds no token"));

    // A run that was stopped leaves directories, which nobody has filled.
    std::fs::create_dir_all(homes.claude_code.join("skills/lams/.claude-plugin")).unwrap();
    std::fs::write(homes.claude_code.join("skills/lams/.claude-plugin/.tmpAbC"), "{").unwrap();
    run(&homes, &options, Agent::ClaudeCode, false).await.unwrap();
    // What the user adds to the server there stays.
    let servers = homes.claude_code.join("skills/lams/.mcp.json");
    let added = std::fs::read_to_string(&servers).unwrap().replace("\"command\"", "\"env\": {}, \"command\"");
    std::fs::write(&servers, &added).unwrap();
    run(&homes, &options, Agent::ClaudeCode, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(&servers).unwrap(), added);
}

/// Runs the plugin as OpenCode does. Needs Node.
#[tokio::test]
async fn the_plugin_of_opencode_adds_the_opening_once_and_outlives_its_program() {
    let (options, owner) = database().await;
    owner.save(&nowhere(), &Scope::Global, &draft("Known to all")).await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let homes = homes(home.path());
    run(&homes, &options, Agent::Opencode, false).await.unwrap();
    let script = homes.opencode.join("plugins/lams/server.js");
    let host = "const plugin = (await import(process.argv[1])).default
        let hook
        const session = { hook: async (name, run) => { hook = run } }
        await plugin.setup({ location: { directory: process.cwd() }, session })
        const requests = [{ sessionID: 'a', system: [] }, { sessionID: 'a', system: [] }]
        for (const request of requests) await hook(request)
        console.log(JSON.stringify(requests.map((request) => request.system)))";
    let system = |script: &Path| {
        let output = Command::new("node")
            .args(["--input-type=module", "-e", host])
            .arg(script)
            .current_dir(home.path())
            .env("LAMS_CONFIG_DIR", &homes.config)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let said = system(&script);
    assert_eq!(said[0].as_array().unwrap().len(), 1);
    assert_eq!(said[0], said[1]);
    let text = said[0][0]["text"].as_str().unwrap();
    assert!(text.contains("Known to all") && text.contains("`a`"), "{text}");

    let broken = home.path().join("broken.mjs");
    let program = std::fs::read_to_string(&script).unwrap().replace(env!("CARGO_BIN_EXE_lams"), "/not/there");
    std::fs::write(&broken, program).unwrap();
    assert!(system(&broken)[1][0]["text"].as_str().unwrap().contains("did not answer"));
}
