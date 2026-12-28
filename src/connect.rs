//! Makes an agent of this host use LAMS: shows what it would write, and writes nothing over what is there.

use std::collections::HashMap;
use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{CWD, RenameFlags, getxattr, renameat_with};
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::access::{Area, Caller, Level, new_token};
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

/// Every file of ours says who wrote it.
const MARK: &str = "Written by `lams connect";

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
        let path = if self.path.is_symlink() { self.path.canonicalize().map_err(failed)? } else { self.path.clone() };
        let directory = path.parent().unwrap_or(Path::new("/"));
        std::fs::create_dir_all(directory).map_err(failed)?;
        let mut file = tempfile::NamedTempFile::new_in(directory).map_err(failed)?;
        file.write_all(self.after.as_bytes()).map_err(failed)?;
        let mode = match std::fs::metadata(&path) {
            Ok(metadata) => {
                require_plain(&path).map_err(failed)?;
                metadata.permissions()
            }
            Err(_) => Permissions::from_mode(if self.private { 0o600 } else { 0o644 }),
        };
        file.as_file().set_permissions(mode).map_err(failed)?;
        file.as_file().sync_all().map_err(failed)?;
        let Some(before) = &self.before else {
            // Another run may have made it a moment ago, with another token.
            return file.persist_noclobber(&path).map(drop).map_err(|error| failed(error.error));
        };
        // The two change places, so that a save by somebody else in the last moment is found in our hands, not lost.
        let swap =
            || renameat_with(CWD, file.path(), CWD, &path, RenameFlags::EXCHANGE).map_err(|error| failed(error.into()));
        swap()?;
        let replaced = std::fs::read(file.path()).map_err(failed)?;
        if replaced != before.as_bytes() {
            swap()?;
            return Err(Error::invalid("file", format!("{} was changed meanwhile; run it again", self.path.display())));
        }
        Ok(())
    }
}

/// What a new file in its place would not have. Without it others could read more, or another name keep the old text.
fn require_plain(path: &Path) -> std::io::Result<()> {
    let has_list = getxattr(path, "system.posix_acl_access", &mut [0u8; 0]).is_ok_and(|size| size > 0);
    let names = std::fs::metadata(path)?.nlink();
    if has_list || names > 1 {
        return Err(std::io::Error::other("it has an access list or a second hard link; change it by hand"));
    }
    Ok(())
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => Ok(None),
        Err(error) => Err(Error::invalid("file", format!("{}: {error}", path.display()))),
    }
}

/// The JSON text with one entry more, under objects that are made when they are missing.
fn with_entry(text: &str, keys: &[&str], entry: &Value) -> std::result::Result<String, String> {
    let whole: Value = serde_json::from_str(text).map_err(|_| "it is not plain JSON".to_owned())?;
    let pointer: String = keys.iter().map(|key| format!("/{key}")).collect();
    let there = whole.pointer(&pointer);
    match there {
        None => {}
        // Whatever else the user or the agent has added to it stays.
        Some(there) if starts(there) == starts(entry) => return Ok(text.to_owned()),
        Some(there) if is_ours(there, entry) => {}
        Some(_) => return Err(format!("it has another {} already", keys.join("."))),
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
    let depth = keys.len() - missing.len();
    let indented =
        |value: &Value, depth: usize| format!("{value:#}").replace('\n', &format!("\n{}", "  ".repeat(depth)));
    // `object` is a part of `text`, so its place there is known.
    let start = object.as_ptr() as usize - text.as_ptr() as usize;
    let changed = match missing.split_first() {
        // An earlier entry of ours, which `object` is by now.
        None => format!("{}{}{}", &text[..start], indented(entry, depth), &text[start + object.len()..]),
        Some((key, wrapped)) => {
            let value = wrapped.iter().rev().fold(entry.clone(), |value, key| json!({ *key: value }));
            let (before, after) = text.split_at(start + 1);
            let is_empty = after.trim_start().starts_with('}');
            let end = if is_empty { format!("\n{}", "  ".repeat(depth)) } else { ",".to_owned() };
            let after = if is_empty { after.trim_start() } else { after };
            let indent = "  ".repeat(depth + 1);
            format!("{before}\n{indent}{}: {}{end}{after}", json!(key), indented(&value, depth + 1))
        }
    };
    let read_again: Value = serde_json::from_str(&changed).map_err(|error| error.to_string())?;
    if read_again.pointer(&pointer) != Some(entry) {
        return Err("the entry does not fit in".to_owned());
    }
    Ok(changed)
}

/// The program and the arguments that an entry starts, however the agent spells it.
fn starts(entry: &Value) -> Option<Vec<&str>> {
    // T3 Code rewrites its entries this way when it saves its settings.
    let entry = entry.get("transport").unwrap_or(entry);
    let command = entry.get("command")?;
    let args = entry.get("args").and_then(Value::as_array).into_iter().flatten();
    match command {
        Value::Array(command) => command.iter().map(Value::as_str).collect(),
        _ => std::iter::once(command).chain(args).map(Value::as_str).collect(),
    }
}

/// Whether we wrote the entry, for another principal or from another place, and nobody has added to it.
fn is_ours(there: &Value, entry: &Value) -> bool {
    let keys = |value: &Value| value.as_object().map(|object| object.keys().cloned().collect::<Vec<_>>());
    let program = |parts: &[&str]| parts.first().is_some_and(|program| Path::new(program).ends_with("lams"));
    let command = starts(there);
    let ours = command.is_some_and(|parts| program(&parts) && matches!(parts[1..], ["--as", _, "mcp"]));
    ours && keys(there) == keys(entry)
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
            require_ours(&plugin, &manifest)?;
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
                Planned::entry(plugin.join(".mcp.json"), &["mcpServers", "lams"], &stdio)?,
            ]
        }
        Agent::Opencode => {
            let plugin = homes.opencode.join("plugins/lams");
            let script_path = plugin.join("server.js");
            require_ours(&plugin, &script_path)?;
            let placeholder = "[/* the command of `lams hook session-start` */]";
            let script = include_str!("../assets/opencode/server.js").replace(placeholder, &json!(hook).to_string());
            notes.push(
                "OpenCode loads it after `opencode reload`. To take it back, delete plugins/lams and mcp.servers.lams",
            );
            vec![
                Planned::own(script_path, script)?,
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

/// A directory of this name that LAMS did not make belongs to somebody else.
fn require_ours(directory: &Path, marked: &Path) -> Result<()> {
    let text = read(marked)?.unwrap_or_default();
    if !text.contains(MARK) && holds_files(directory) {
        let reason = format!("{} is not from LAMS; move it away first", directory.display());
        return Err(Error::invalid("agent", reason));
    }
    Ok(())
}

/// Apart from what a run that was stopped leaves behind.
fn holds_files(directory: &Path) -> bool {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    entries.map(|entry| entry.path()).any(|path| {
        let is_left = path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".tmp"));
        if path.is_dir() { holds_files(&path) } else { !is_left }
    })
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
        None => {
            let path = homes.config.join("config.json");
            let after = pretty(&json!({ "database_url": url }));
            let shown = json!("the address of the database");
            files.insert(0, Planned { before: read(&path)?, path, after, shown, private: true });
        }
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
            // The file first: a token that only the database has is lost for good, while one that only the file has is
            // used by the next run.
            let path = config::token_path(&homes.config, principal)?;
            if !path.exists() {
                let (after, shown) = (new_token(), Value::Null);
                Planned { path, before: None, after, shown, private: true }.write()?;
            }
            let token = config::token(&homes.config, principal)?;
            store.enroll(principal, &token, Some((Area::All, Level::Write))).await?;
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
        (known, true) => {
            let token = config::token(&homes.config, principal)?;
            let signed_in = Access { token: Some(token), ..access.clone() }.open().await;
            match signed_in.as_ref().map(Store::caller) {
                Ok(Caller::Principal { name, .. }) if name == principal => Ok(false),
                Ok(_) => Err(other(&format!("the token in {} is of somebody else", path.display()))),
                // Left by a run that did not finish, or by another database.
                Err(Error::TokenRefused) if !known => Ok(true),
                Err(Error::TokenRefused) => Err(other(&format!("the token in {} was revoked", path.display()))),
                Err(_) => signed_in.map(|_| false),
            }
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
        // One of ours is brought up to date; what somebody has added to it stays.
        let of = |name: &str| json!({ "command": "/bin/lams", "args": ["--as", name, "mcp"] });
        let old = with_entry(kept, &keys, &of("old")).unwrap();
        assert_eq!(with_entry(&old, &keys, &of("new")).unwrap(), with_entry(kept, &keys, &of("new")).unwrap());
        let rewritten = json!({ "enabled": false, "transport": { "type": "stdio", "command": "/bin/lams", "args": ["--as", "a", "mcp"], "env": [] } });
        let rewritten = json!({ "mcpServers": { "lams": rewritten } }).to_string();
        assert_eq!(with_entry(&rewritten, &keys, &of("a")).unwrap(), rewritten);
        assert!(with_entry(&rewritten, &keys, &of("b")).is_err());

        for refused in ["", "// a comment\n{}", "[]", "{\"mcpServers\": 1}", "{\"mcpServers\": {\"lams\": {}}}"] {
            assert!(with_entry(refused, &keys, &entry).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_change_by_somebody_else_is_not_lost() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let plan = || Planned::entry(path.clone(), &["lams"], &json!(1)).unwrap();
        let made_meanwhile = plan();
        std::fs::write(&path, "{\"theirs\": 1}").unwrap();
        assert!(made_meanwhile.write().is_err());
        let saved_meanwhile = plan();
        std::fs::write(&path, "{\"theirs\": 2}").unwrap();
        assert!(saved_meanwhile.write().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"theirs\": 2}");
        std::fs::hard_link(&path, directory.path().join("second")).unwrap();
        assert!(plan().write().is_err());
        std::fs::remove_file(directory.path().join("second")).unwrap();
        plan().write().unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"lams\""));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_path_survives_the_shell() {
        assert_eq!(quoted("/usr/bin/lams"), "/usr/bin/lams");
        assert_eq!(quoted("/home/a b/it's"), r"'/home/a b/it'\''s'");
    }
}
