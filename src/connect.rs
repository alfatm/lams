//! Makes an agent of this host use LAMS: shows what it would write, and writes nothing over what is there.

use std::collections::HashMap;
use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::access::{Area, Level};
use crate::config::{self, Access, Config};
use crate::store::Store;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Agent {
    ClaudeCode,
    Opencode,
    /// Every agent that T3 Code starts
    T3code,
}

impl Agent {
    fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Opencode => "opencode",
            Self::T3code => "t3code",
        }
    }
}

/// Where the agents of this user keep their settings.
#[derive(Debug, Clone)]
pub struct Homes {
    /// Of LAMS itself.
    pub config: PathBuf,
    pub claude_code: PathBuf,
    pub opencode: PathBuf,
    pub t3code: PathBuf,
}

impl Homes {
    pub fn of_user() -> Result<Self> {
        let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let home = set("HOME").ok_or_else(|| Error::invalid("home", "there is no HOME"))?;
        Ok(Self {
            config: config::directory()?,
            claude_code: set("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            opencode: set("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")).join("opencode"),
            t3code: set("T3CODE_HOME").unwrap_or_else(|| home.join(".t3")).join("userdata"),
        })
    }

    fn claude_plugin(&self) -> PathBuf {
        self.claude_code.join("skills/lams")
    }

    fn opencode_settings(&self) -> PathBuf {
        let commented = self.opencode.join("opencode.jsonc");
        if commented.exists() { commented } else { self.opencode.join("opencode.json") }
    }

    fn t3code_settings(&self) -> PathBuf {
        self.t3code.join("settings.json")
    }
}

/// One file as it is to be.
struct Planned {
    path: PathBuf,
    /// What is there now, to notice a change by somebody else in between.
    before: Option<String>,
    after: String,
    /// What the user is shown: the file, or the part that is added to it.
    shown: Value,
    private: bool,
}

impl Planned {
    /// A file that is ours alone.
    fn own(path: PathBuf, after: String) -> Result<Self> {
        Ok(Self { before: read(&path)?, shown: json!(after), after, path, private: false })
    }

    /// One more entry in a file of the user's. All the rest stays as it is, byte for byte.
    fn entry(path: PathBuf, keys: &[&str], entry: &Value) -> Result<Self> {
        let before = read(&path)?;
        let unreadable = |reason: String| {
            Error::invalid(
                "settings",
                format!(
                    "{}: {reason}. Nothing was changed; add it by hand under {}: {entry}",
                    path.display(),
                    keys.join(".")
                ),
            )
        };
        let after = with_entry(before.as_deref().unwrap_or("{}\n"), keys, entry).map_err(unreadable)?;
        Ok(Self { shown: json!({ keys.join("."): entry }), path, before, after, private: false })
    }

    fn action(&self) -> &'static str {
        match &self.before {
            None => "create",
            Some(before) if *before == self.after => "unchanged",
            Some(_) => "change",
        }
    }

    /// At once or not at all: T3 Code reads its file as soon as it is saved.
    fn write(&self) -> Result<()> {
        if self.action() == "unchanged" {
            return Ok(());
        }
        let failed = |error: std::io::Error| Error::invalid("file", format!("{}: {error}", self.path.display()));
        // Behind a link, as with settings kept in Git, the link stays.
        let path = self.path.canonicalize().unwrap_or_else(|_| self.path.clone());
        let directory = path.parent().unwrap_or(Path::new("/"));
        std::fs::create_dir_all(directory).map_err(failed)?;
        let mut file = tempfile::NamedTempFile::new_in(directory).map_err(failed)?;
        file.write_all(self.after.as_bytes()).map_err(failed)?;
        let mode = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.permissions(),
            Err(_) => Permissions::from_mode(if self.private { 0o600 } else { 0o644 }),
        };
        file.as_file().set_permissions(mode).map_err(failed)?;
        file.as_file().sync_all().map_err(failed)?;
        let now = read(&self.path)?;
        if now != self.before {
            return Err(Error::invalid("file", format!("{} was changed meanwhile; run it again", self.path.display())));
        }
        file.persist(&path).map_err(|error| failed(error.error))?;
        Ok(())
    }
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::invalid("file", format!("{}: {error}", path.display()))),
    }
}

/// The JSON text with one entry more, under objects that are made when they are missing.
fn with_entry(text: &str, keys: &[&str], entry: &Value) -> std::result::Result<String, String> {
    let whole: Value = serde_json::from_str(text).map_err(|_| "it is not plain JSON".to_owned())?;
    let pointer: String = keys.iter().map(|key| format!("/{key}")).collect();
    match whole.pointer(&pointer) {
        Some(there) if there == entry => return Ok(text.to_owned()),
        Some(_) => return Err(format!("it has another {} already", keys.join("."))),
        None => {}
    }
    // Down to the innermost object that exists.
    let mut object = text.trim();
    let mut missing = keys;
    while let [key, rest @ ..] = missing {
        let entries: HashMap<String, &RawValue> =
            serde_json::from_str(object).map_err(|_| "it has something else than an object there".to_owned())?;
        let Some(inner) = entries.get(*key) else { break };
        object = inner.get();
        missing = rest;
    }
    let depth = keys.len() - missing.len() + 1;
    let (key, wrapped) = missing.split_first().ok_or("it has the entry already")?;
    let value = wrapped.iter().rev().fold(entry.clone(), |value, key| json!({ *key: value }));
    let value = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    let indent = "  ".repeat(depth);
    let value = value.replace('\n', &format!("\n{indent}"));
    // `object` is a part of `text`, so its place there is known.
    let start = object.as_ptr() as usize - text.as_ptr() as usize + 1;
    let (before, after) = text.split_at(start);
    let is_empty = after.trim_start().starts_with('}');
    let end = if is_empty { format!("\n{}", "  ".repeat(depth - 1)) } else { ",".to_owned() };
    let after = if is_empty { after.trim_start() } else { after };
    let changed = format!("{before}\n{indent}{}: {value}{end}{after}", json!(key));
    let read_again: Value = serde_json::from_str(&changed).map_err(|error| error.to_string())?;
    if read_again.pointer(&pointer) != Some(entry) {
        return Err("the entry does not fit in".to_owned());
    }
    Ok(changed)
}

#[derive(Debug, Clone)]
pub struct Options {
    pub agent: Agent,
    /// The name it signs with; its own by default.
    pub principal: Option<String>,
    pub dry_run: bool,
}

/// The files that make the agent use LAMS, and what the user should know about them.
fn plan(homes: &Homes, agent: Agent, lams: &[&str]) -> Result<(Vec<Planned>, Vec<&'static str>)> {
    let command = |rest: &[&'static str]| lams.iter().copied().chain(rest.iter().copied()).collect::<Vec<_>>();
    let mcp = command(&["mcp"]);
    let hook = command(&["hook", "session-start"]);
    let stdio = json!({ "command": mcp[0], "args": mcp[1..] });
    let in_t3 = read(&homes.t3code_settings())?
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|settings| settings.pointer("/mcpServers/lams").is_some());
    let twice = "T3 Code gives its agents LAMS as well, so inside it this one sees the tools twice. Take `lams` out of \
                 Settings → Tools there, unless an agent needs it that has no connection of its own";
    let mut notes = Vec::new();
    let files = match agent {
        Agent::ClaudeCode => {
            let plugin = homes.claude_plugin();
            let manifest = plugin.join(".claude-plugin/plugin.json");
            if plugin.exists() && !manifest.exists() {
                return Err(Error::invalid("agent", format!("{} is something else", plugin.display())));
            }
            let hook = hook.iter().map(|part| quoted(part)).collect::<Vec<_>>().join(" ");
            let hook = json!({ "type": "command", "command": hook, "timeout": 10 });
            // A resumed or forked session has the notes in its context already.
            let hooks =
                json!({ "hooks": { "SessionStart": [{ "matcher": "startup|clear|compact", "hooks": [hook] }] } });
            let about = json!({
                "name": "lams",
                "version": env!("CARGO_PKG_VERSION"),
                "description": "The long-term memory of your projects, shared by all agents. Written by `lams connect claude-code`.",
            });
            notes.push("Claude Code loads it with its next session. To take it back, delete the directory skills/lams");
            vec![
                Planned::own(manifest, pretty(&about))?,
                Planned::own(plugin.join("hooks/hooks.json"), pretty(&hooks))?,
                Planned::own(plugin.join(".mcp.json"), pretty(&json!({ "mcpServers": { "lams": stdio } })))?,
            ]
        }
        Agent::Opencode => {
            let placeholder = "[/* the command of `lams hook session-start` */]";
            let script = include_str!("../assets/opencode/server.js").replace(placeholder, &json!(hook).to_string());
            notes.push(
                "OpenCode loads it after `opencode reload`. To take it back, delete plugins/lams and mcp.servers.lams",
            );
            vec![
                Planned::own(homes.opencode.join("plugins/lams/server.js"), script)?,
                Planned::entry(
                    homes.opencode_settings(),
                    &["mcp", "servers", "lams"],
                    &json!({ "type": "local", "command": mcp }),
                )?,
            ]
        }
        Agent::T3code => {
            if !homes.t3code.is_dir() {
                return Err(Error::invalid("agent", format!("there is no T3 Code at {}", homes.t3code.display())));
            }
            notes.push(
                "New sessions in T3 Code get the tools. It passes on no hooks: agents call mem_context themselves",
            );
            vec![Planned::entry(homes.t3code_settings(), &["mcpServers", "lams"], &stdio)?]
        }
    };
    let connected = [homes.claude_plugin(), homes.opencode.join("plugins/lams")].iter().any(|path| path.exists());
    if agent == Agent::T3code && connected {
        notes.push(
            "an agent of this host is connected by itself and would see the tools twice inside T3 Code. Connect T3 Code \
             only for agents that have no connection of their own",
        );
    } else if agent != Agent::T3code && in_t3 {
        notes.push(twice);
    }
    Ok((files, notes))
}

/// `url` is the address of the database that the caller uses; `lams` is the program to start.
pub async fn connect(homes: &Homes, options: &Options, access: Access, url: &str, lams: &str) -> Result<Value> {
    let agent = options.agent;
    let principal = options.principal.as_deref().unwrap_or(agent.name());
    let (mut files, notes) = plan(homes, agent, &[lams, "--as", principal])?;
    let configured = Config::read(&homes.config)?.database_url;
    match configured {
        Some(configured) if configured != url => {
            let reason = "it names another database than the one you use now, and the agent would go there";
            return Err(Error::invalid("config", format!("{}: {reason}", homes.config.join("config.json").display())));
        }
        Some(_) => {}
        None => files.push(Planned {
            path: homes.config.join("config.json"),
            before: None,
            after: pretty(&json!({ "database_url": url })),
            shown: json!("the address of the database"),
            private: true,
        }),
    }
    let store = access.open().await?;
    let is_new = is_new(homes, &store, &access, principal).await?;
    let mut grants = vec![json!({ "area": Area::All.key(), "level": Level::Write.as_str() })];
    if !is_new {
        let known = store.principals().await?.into_iter().find(|known| known.name == principal);
        grants = known.iter().flat_map(|known| &known.grants).map(|grant| json!(grant)).collect();
    }
    if !options.dry_run {
        if is_new {
            let token = store.add_principal(principal).await?;
            Planned {
                path: config::token_path(&homes.config, principal)?,
                before: None,
                after: token,
                shown: Value::Null,
                private: true,
            }
            .write()?;
            store.grant(principal, Area::All, Some(Level::Write)).await?;
        }
        files.iter().try_for_each(Planned::write)?;
    }
    let shown = |file: &Planned| json!({ "path": file.path, "action": file.action(), "content": file.shown });
    Ok(json!({
        "agent": agent.name(),
        "written": !options.dry_run,
        "principal": { "name": principal, "action": if is_new { "create" } else { "unchanged" }, "grants": grants },
        "files": files.iter().map(shown).collect::<Vec<_>>(),
        "notes": notes,
    }))
}

/// Whether the principal is to be made. One that is there must work.
async fn is_new(homes: &Homes, store: &Store, access: &Access, principal: &str) -> Result<bool> {
    let known = store.principals().await?.into_iter().any(|known| known.name == principal);
    let path = config::token_path(&homes.config, principal)?;
    let other = |reason: &str| Error::invalid("principal", format!("{reason}; choose another name with --principal"));
    match (known, path.exists()) {
        (false, false) => Ok(true),
        (true, false) => Err(other(&format!("{principal} exists, but its token is not in {}", path.display()))),
        (_, true) => {
            let token = config::token(&homes.config, principal)?;
            let own = Access { token: Some(token), ..access.clone() };
            own.open().await.map_err(|error| match error {
                Error::TokenRefused => other(&format!("the token in {} is unknown or revoked", path.display())),
                error => error,
            })?;
            Ok(false)
        }
    }
}

fn pretty(value: &Value) -> String {
    format!("{value:#}\n")
}

/// For the shell that runs a hook.
fn quoted(part: &str) -> String {
    let plain = |letter: char| letter.is_ascii_alphanumeric() || "/._-+".contains(letter);
    if part.chars().all(plain) { part.to_owned() } else { format!("'{}'", part.replace('\'', r"'\''")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_leaves_the_rest_as_it_was() {
        let entry = json!({ "command": "lams" });
        let keys = ["mcpServers", "lams"];
        let kept = "{ \"z\": 1.50,\n\t\"mcpServers\" : {\"a\":{}},  \"b\": 12345678901234567890123 }\n";
        let changed = with_entry(kept, &keys, &entry).unwrap();
        let added = "\n    \"lams\": {\n      \"command\": \"lams\"\n    },";
        assert_eq!(changed.replace(added, ""), kept);
        assert_eq!(with_entry(&changed, &keys, &entry).unwrap(), changed);

        for (text, wanted) in [
            ("{}", "{\n  \"mcpServers\": {\n    \"lams\": {\n      \"command\": \"lams\"\n    }\n  }\n}"),
            (
                "{\n  \"mcpServers\": {\n  }\n}\n",
                "{\n  \"mcpServers\": {\n    \"lams\": {\n      \"command\": \"lams\"\n    }\n  }\n}\n",
            ),
        ] {
            assert_eq!(with_entry(text, &keys, &entry).unwrap(), wanted);
        }
        for refused in ["", "// a comment\n{}", "[]", "{\"mcpServers\": 1}", "{\"mcpServers\": {\"lams\": {}}}"] {
            assert!(with_entry(refused, &keys, &entry).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_path_survives_the_shell() {
        assert_eq!(quoted("/usr/bin/lams"), "/usr/bin/lams");
        assert_eq!(quoted("/home/a b/it's"), r"'/home/a b/it'\''s'");
    }
}
