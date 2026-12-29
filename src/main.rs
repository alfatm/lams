use std::env::VarError;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use lams::access::{Area, Level};
use lams::archive::Archive;
use lams::config::{self, Access, Config, LazyStore};
use lams::connect::{self, Agent, Homes};
use lams::error::without_secrets;
use lams::http::Syncing;
use lams::memory::{Changes, Clearable, Draft, Kind, Scope, Source};
use lams::model;
use lams::operate::container::Container;
use lams::operate::doctor::Verdict;
use lams::operate::{backup, doctor, up};
use lams::peer::Identity;
use lams::project::Place;
use lams::store::quarantine::Rewording;
use lams::store::search::{LIMIT_MAX, Query};
use lams::store::{Binding, Store};
use lams::tools::{Tools, envelope};
use lams::{Error, Result, engram, hook, http, mcp, sync};
use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;
use uuid::Uuid;

/// Local-first memory for coding agents. Every answer is one JSON object.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(flatten)]
    settings: Settings,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Settings {
    /// Where pgrust listens: postgres://user:password@host:port/database
    #[arg(long, env = "LAMS_DATABASE_URL", hide_env_values = true, global = true)]
    database_url: Option<String>,
    /// The directory whose project is meant
    #[arg(short = 'C', long, default_value = ".", global = true)]
    directory: PathBuf,
    /// Who writes it. A token has a name of its own
    #[arg(long, env = "LAMS_AUTHOR", default_value = "cli", global = true)]
    author: String,
    /// Act as this principal, with the token in `tokens/<name>` of the configuration directory
    #[arg(long = "as", value_name = "NAME", global = true)]
    acting_as: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the database in its container, and prepare it when it is the first time. Also after an upgrade of lams
    Up {
        /// Where a new database listens on this host; 5442 without it
        #[arg(long)]
        port: Option<u16>,
    },
    /// Look at everything LAMS needs, and tell what to do. Changes nothing
    Doctor,
    /// Write the whole database to a new file, and check it by restoring it once
    Backup { file: Option<PathBuf> },
    /// Put a backup in the place of the database. The present one is kept under another name
    Restore { file: PathBuf },
    /// Create the schema in a new, empty database
    Init,
    /// Bring the schema of an existing database to this version
    Migrate,
    /// Show or choose the project of the directory
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Save new knowledge, in English
    Save(SaveArgs),
    /// Find memories by words, also misspelled ones, and by meaning
    Search(SearchArgs),
    /// Give a meaning to memories saved while the model was missing
    Reindex,
    /// The local model of meanings
    #[command(subcommand)]
    Model(ModelCommand),
    /// Agents and programs with a token of their own
    #[command(subcommand)]
    Principal(PrincipalCommand),
    /// Who changed what
    #[command(subcommand)]
    Audit(AuditCommand),
    /// Show what a session should know at its start
    Context {
        #[arg(long, default_value_t = 4000, value_parser = clap::value_parser!(u16).range(500..=32_000))]
        max_bytes: u16,
    },
    /// Serve one agent over the standard streams (MCP)
    Mcp,
    /// Make an agent of this host use LAMS
    Connect {
        #[arg(value_enum)]
        agent: Agent,
        /// The name it signs with; its own by default
        #[arg(long)]
        principal: Option<String>,
        /// Show what would be written, and write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Called by the hooks of an agent, with their JSON on the standard input. Never fails
    #[command(subcommand)]
    Hook(HookCommand),
    /// Serve the programs of this host over HTTP: REST and MCP. Every request brings the token of a principal
    Serve {
        /// A loopback address: the tokens are sent in the clear
        #[arg(long, default_value = "127.0.0.1:5443")]
        listen: SocketAddr,
        /// Where other hosts can call, over TLS: the address of this host in your private network, port 5444
        #[arg(long)]
        peers: Option<SocketAddr>,
        /// Seconds between two exchanges with a host that this one calls
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86_400))]
        sync_every: u64,
    },
    /// Other hosts with a LAMS of their own. To shut one out, use `principal revoke`
    #[command(subcommand)]
    Peer(PeerCommand),
    /// The exchange with other hosts
    #[command(subcommand)]
    Sync(SyncCommand),
    /// Show a memory with its current revision
    Get {
        id: Uuid,
        /// List the earlier revisions too
        #[arg(long)]
        history: bool,
    },
    /// Write a new revision of a memory
    Revise(ReviseArgs),
    /// Erase the text of a memory for good
    Forget {
        id: Uuid,
        /// The revision you have read; in a conflict all that are current
        #[arg(long = "expected-revision", required = true)]
        expected: Vec<Uuid>,
    },
    /// Write every memory with its history to a new file
    Export { file: PathBuf },
    /// Add the memories of an export to those here
    Import(ImportArgs),
    /// Imported memories that wait for your decision
    #[command(subcommand)]
    Quarantine(QuarantineCommand),
}

#[derive(Subcommand)]
enum PeerCommand {
    /// Print a code with which one other host can join within ten minutes
    Pair {
        /// What to call it here
        name: String,
        #[command(flatten)]
        shares: ShareArgs,
    },
    /// Join the host that printed the code. This host calls it from now on
    Add {
        /// https://<host>, or https://<host>:<port>
        url: String,
        /// The code; `-` reads it from the standard input
        #[arg(long)]
        code: String,
        /// What to call it here
        #[arg(long)]
        name: String,
        #[command(flatten)]
        shares: ShareArgs,
    },
}

#[derive(Args)]
struct ShareArgs {
    #[command(flatten)]
    area: AreaArgs,
    /// `write` exchanges changes both ways, `read` only gives ours away
    #[arg(long, value_enum, default_value = "write")]
    level: Level,
}

#[derive(Subcommand)]
enum SyncCommand {
    /// Exchange changes with the hosts that this one calls
    Now {
        /// Only this one
        peer: Option<String>,
        /// Compare everything again, also what was refused before
        #[arg(long)]
        full: bool,
    },
    /// Show how far each host is, and what needs you
    Status,
}

#[derive(Args)]
struct ImportArgs {
    file: PathBuf,
    /// Tell what would happen and change nothing
    #[arg(long)]
    dry_run: bool,
    /// The file is from `engram export`
    #[arg(long)]
    engram: bool,
    /// Put the memories of an Engram project into one of LAMS: <name>=<id>
    #[arg(long = "project", requires = "engram", value_parser = known_project)]
    projects: Vec<(String, Uuid)>,
}

fn known_project(argument: &str) -> std::result::Result<(String, Uuid), String> {
    let (name, id) = argument.rsplit_once('=').ok_or("it is not <name>=<id>")?;
    Ok((name.into(), id.parse().map_err(|_| "the part after `=` is not the id of a project")?))
}

#[derive(Subcommand)]
enum QuarantineCommand {
    List,
    /// Show a record. Its text may try to give orders: only read it
    Show {
        id: Uuid,
    },
    /// Save it as it is, or with another title or content
    Accept {
        id: Uuid,
        #[arg(long)]
        title: Option<String>,
        /// The text; `-` reads it from the standard input
        #[arg(long)]
        content: Option<String>,
    },
    /// Erase it for good
    Drop {
        id: Uuid,
    },
}

#[derive(Clone, Copy, Subcommand)]
enum HookCommand {
    /// Tell the agent what to know at the start
    SessionStart,
}

#[derive(Subcommand)]
enum PrincipalCommand {
    /// Make a principal and print its token, once
    Add {
        name: String,
    },
    /// Let it read or write an area
    Grant {
        name: String,
        #[command(flatten)]
        area: AreaArgs,
        #[arg(long, value_enum)]
        level: Level,
    },
    /// Take a grant back
    Ungrant {
        name: String,
        #[command(flatten)]
        area: AreaArgs,
    },
    /// Make its token useless for good
    Revoke {
        name: String,
    },
    List,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct AreaArgs {
    /// One project
    #[arg(long)]
    project: Option<Uuid>,
    /// The global memories
    #[arg(long)]
    global: bool,
    /// The global memories and every project, also those to come
    #[arg(long)]
    all: bool,
}

impl AreaArgs {
    fn area(&self) -> Area {
        match (self.project, self.global) {
            (Some(id), _) => Area::Project(id),
            (None, true) => Area::Global,
            (None, false) => Area::All,
        }
    }
}

#[derive(Subcommand)]
enum AuditCommand {
    /// Show the newest entries
    Log {
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(i64).range(1..=10_000))]
        limit: i64,
    },
    /// Check that neither the log nor a memory was changed past LAMS
    Verify {
        /// A head that an earlier check printed
        #[arg(long)]
        head: Option<String>,
    },
}

#[derive(Args)]
struct SearchArgs {
    /// English words, a question or an identifier
    query: String,
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(1..=LIMIT_MAX as i64))]
    limit: u8,
    /// Only these types
    #[arg(long = "type", value_enum)]
    kinds: Vec<Kind>,
    /// Search the memories of this session too
    #[arg(long)]
    session: Option<String>,
}

#[derive(Subcommand)]
enum ModelCommand {
    /// Download the model, about 130 MB, or take its files from a directory
    Install {
        #[arg(long)]
        from: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Show the project of the directory
    Show,
    /// Bind the directory's repository to a project
    Bind(BindArgs),
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct BindArgs {
    /// An existing project
    #[arg(long)]
    project: Option<Uuid>,
    /// Create a project with this name
    #[arg(long)]
    new: Option<String>,
    /// The project of the repository's own remote
    #[arg(long)]
    remote: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum ScopeName {
    Global,
    Project,
    Branch,
    Session,
}

#[derive(Args)]
struct SourceArgs {
    /// The file the knowledge is about, from the project's root
    #[arg(long)]
    file: Option<String>,
    #[arg(long)]
    symbol: Option<String>,
    /// The agent session it comes from
    #[arg(long)]
    session: Option<String>,
}

#[derive(Args)]
struct SaveArgs {
    #[arg(long = "type", value_enum)]
    kind: Kind,
    #[arg(long)]
    title: String,
    /// The text; `-` reads it from the standard input
    #[arg(long)]
    content: String,
    #[arg(long, value_enum, default_value = "project")]
    scope: ScopeName,
    #[arg(long)]
    topic_key: Option<String>,
    #[arg(long)]
    pinned: bool,
    /// When to check that it still holds, as 2027-01-31T00:00:00Z
    #[arg(long)]
    review_at: Option<DateTime<Utc>>,
    /// When it stops being true
    #[arg(long)]
    expires_at: Option<DateTime<Utc>>,
    #[command(flatten)]
    source: SourceArgs,
}

#[derive(Args)]
struct ReviseArgs {
    id: Uuid,
    /// The revision you have read. In a conflict name all that are current; the first one is the base
    #[arg(long = "expected-revision", required = true)]
    expected: Vec<Uuid>,
    #[arg(long = "type", value_enum)]
    kind: Option<Kind>,
    #[arg(long)]
    title: Option<String>,
    /// The text; `-` reads it from the standard input
    #[arg(long)]
    content: Option<String>,
    #[arg(long)]
    topic_key: Option<String>,
    #[arg(long)]
    pinned: Option<bool>,
    #[arg(long)]
    review_at: Option<DateTime<Utc>>,
    #[arg(long)]
    expires_at: Option<DateTime<Utc>>,
    /// Remove a value
    #[arg(long, value_enum)]
    clear: Vec<Clearable>,
    #[command(flatten)]
    source: SourceArgs,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        // Help and the version are texts for a person.
        Err(asked) if !asked.use_stderr() => asked.exit(),
        parsed => parsed.map_err(|error| Error::invalid("arguments", without_secrets(&error.to_string()))),
    };
    // What this door says on the standard output must be MCP and nothing else.
    let serves_mcp = cli.as_ref().is_ok_and(|cli| matches!(cli.command, Command::Mcp));
    // The agent expects its own format here.
    let is_hook = cli.as_ref().is_ok_and(|cli| matches!(cli.command, Command::Hook(_)));
    if is_hook {
        hook::watch();
    }
    let result = match cli {
        Ok(cli) => run(cli).await,
        Err(error) => Err(error),
    };
    if let (true, Ok(said)) = (is_hook, &result) {
        hook::answer(said);
    }
    let answer = envelope(&result);
    if serves_mcp {
        eprintln!("{answer}");
    } else {
        println!("{answer}");
    }
    if result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// As the principal of `--as` or `LAMS_TOKEN`, otherwise as the owner. The token itself is no argument: other users see
/// those of a process.
fn access(settings: &Settings) -> Result<Access> {
    let token = match (&settings.acting_as, std::env::var("LAMS_TOKEN")) {
        (Some(principal), _) => Some(config::token(&config::directory()?, principal)?),
        (None, Ok(token)) => Some(token),
        (None, Err(VarError::NotPresent)) => None,
        (None, Err(VarError::NotUnicode(_))) => return Err(Error::TokenRefused),
    };
    Ok(Access { options: options(settings)?, token, author: settings.author.clone() })
}

/// For what works on whole databases, past the rights of principals.
fn owner_only(settings: &Settings) -> Result<()> {
    match access(settings)?.token {
        None => Ok(()),
        Some(_) => Err(Error::Forbidden { name: "a principal".into(), needs: "the owner".into() }),
    }
}

fn database_url(settings: &Settings) -> Result<Option<String>> {
    match &settings.database_url {
        Some(url) => Ok(Some(url.clone())),
        None => Ok(Config::read(&config::directory()?)?.database_url),
    }
}

fn options(settings: &Settings) -> Result<PgConnectOptions> {
    config::connect_options(database_url(settings)?.as_deref())
}

async fn run(cli: Cli) -> Result<Value> {
    let Cli { settings, command } = cli;
    let options = || options(&settings);
    let author = settings.author.as_str();
    let open = async || access(&settings)?.open().await;
    let open_with_model = async || access(&settings)?.open_with_model().await;
    let directory = settings.directory.as_path();
    match command {
        Command::Up { port } => {
            let url = database_url(&settings)?;
            Ok(json!(up::up(&config::directory()?, url, port, author).await?))
        }
        Command::Doctor => {
            let checks = doctor::examine(&config::directory()?, access(&settings)).await;
            let failed = checks.iter().filter(|check| check.verdict == Verdict::Error);
            let failed: Vec<String> = failed.map(|check| format!("{}: {}", check.name, check.detail)).collect();
            let checks = json!(checks);
            if failed.is_empty() { Ok(json!({ "checks": checks })) } else { Err(Error::Unhealthy { failed, checks }) }
        }
        Command::Backup { file } => {
            owner_only(&settings)?;
            Ok(json!(backup::backup(&Container::find()?, &options()?, file).await?))
        }
        Command::Restore { file } => {
            owner_only(&settings)?;
            Ok(json!(backup::restore(&Container::find()?, &options()?, &file).await?))
        }
        Command::Init => {
            Store::init(&options()?).await?;
            Ok(json!({ "initialized": true }))
        }
        Command::Migrate => {
            Store::migrate(&options()?).await?;
            Ok(json!({ "migrated": true }))
        }
        Command::Project(command) => {
            let store = open().await?;
            let place = Place::of(directory).await?;
            let project = match command {
                ProjectCommand::Show => store.resolve(&place).await?,
                ProjectCommand::Bind(args) => {
                    let binding = match (args.project, args.new) {
                        (Some(id), _) => Binding::Existing(id),
                        (None, Some(name)) => Binding::New(name),
                        (None, None) => Binding::Remote,
                    };
                    store.bind(&place, binding).await?
                }
            };
            Ok(json!({ "project": project, "remote": place.remote, "path": place.path }))
        }
        Command::Save(args) => save(&open_with_model().await?, directory, author, args).await,
        Command::Get { id, history } => {
            let store = open().await?;
            let mut memory = json!(store.get(id).await?);
            if history {
                memory["history"] = json!(store.history(id).await?);
            }
            Ok(memory)
        }
        Command::Context { max_bytes } => {
            let place = Place::of(directory).await?;
            Ok(json!(open().await?.context(&place, None, max_bytes.into()).await?))
        }
        Command::Mcp => {
            let session = std::env::var("LAMS_SESSION").unwrap_or_else(|_| Uuid::now_v7().to_string());
            let tools = Tools::new(LazyStore::new(access(&settings)?), Some(directory.to_owned()), Some(session));
            mcp::Server::new(Some(Arc::new(tools))).serve_stdio().await?;
            Ok(json!({ "served": true }))
        }
        Command::Connect { agent, principal, dry_run } => {
            let missing = || Error::invalid("database_url", "say which database the agent is to use");
            let url = database_url(&settings)?.ok_or_else(missing)?;
            let program = std::env::current_exe().map_err(|error| Error::invalid("program", error.to_string()))?;
            let options = connect::Options { agent, principal, dry_run };
            let program = program.to_string_lossy();
            connect::connect(&Homes::of_user()?, &options, access(&settings)?, &url, &program).await
        }
        Command::Hook(HookCommand::SessionStart) => Ok(hook::session_start(access(&settings)).await),
        Command::Serve { listen, peers, sync_every } => {
            // A token here would seem to stand in for those of the clients.
            if settings.acting_as.is_some() || std::env::var_os("LAMS_TOKEN").is_some() {
                return Err(Error::invalid("token", "the server needs none, its clients bring theirs"));
            }
            let every = Duration::from_secs(sync_every);
            let syncing = Syncing { listen: peers, every, directory: config::directory()? };
            http::serve(listen, access(&settings)?, syncing).await?;
            Ok(json!({ "served": true }))
        }
        Command::Peer(command) => {
            let store = open().await?;
            let identity = Identity::of(&config::directory()?)?;
            match command {
                PeerCommand::Pair { name, shares } => {
                    let code = sync::pair(&store, &identity, &name, shares.area.area(), shares.level).await?;
                    Ok(json!({ "name": name, "code": code, "valid_minutes": 10 }))
                }
                PeerCommand::Add { url, code, name, shares } => {
                    let (code, area) = (text(code)?, shares.area.area());
                    sync::add(&store, &identity, (&name, &url), &code, (area, shares.level)).await?;
                    Ok(json!({ "name": name, "url": url, "paired": true }))
                }
            }
        }
        Command::Sync(SyncCommand::Status) => Ok(json!(open().await?.sync_status().await?)),
        Command::Sync(SyncCommand::Now { peer, full }) => sync_now(&open().await?, peer, full).await,
        Command::Search(args) => {
            let store = open_with_model().await?;
            let query = Query { text: args.query, limit: args.limit.into(), kinds: args.kinds, session: args.session };
            Ok(json!(store.search(&Place::of(directory).await?, &query).await?))
        }
        Command::Reindex => Ok(json!(open_with_model().await?.reindex().await?)),
        Command::Model(ModelCommand::Install { from }) => {
            let directory = model::directory()?;
            model::install(&directory, from.as_deref())?;
            Ok(json!({ "model": model::ID, "directory": directory }))
        }
        Command::Revise(args) => {
            let store = open_with_model().await?;
            let place = Place::of(directory).await?;
            let changes = Changes {
                kind: args.kind,
                title: args.title,
                content: args.content.map(text).transpose()?,
                topic_key: args.topic_key,
                pinned: args.pinned,
                review_at: args.review_at,
                expires_at: args.expires_at,
                clear: args.clear,
            };
            let source = source(args.source, &place);
            Ok(json!(store.revise(args.id, &args.expected, changes, source, author.into()).await?))
        }
        Command::Principal(command) => {
            let store = open().await?;
            match command {
                PrincipalCommand::Add { name } => {
                    let token = store.add_principal(&name).await?;
                    return Ok(json!({ "name": name, "token": token }));
                }
                PrincipalCommand::Grant { name, area, level } => store.grant(&name, area.area(), Some(level)).await?,
                PrincipalCommand::Ungrant { name, area } => store.grant(&name, area.area(), None).await?,
                PrincipalCommand::Revoke { name } => store.revoke(&name).await?,
                PrincipalCommand::List => {}
            }
            Ok(json!({ "principals": store.principals().await? }))
        }
        Command::Audit(AuditCommand::Log { limit }) => Ok(json!({ "entries": open().await?.audit(limit).await? })),
        Command::Audit(AuditCommand::Verify { head }) => Ok(json!(open().await?.verify(head.as_deref()).await?)),
        Command::Export { file } => {
            let store = open().await?;
            let (archive, waiting) = (store.export().await?, store.quarantined().await?);
            let (projects, memories) = (archive.projects.len(), archive.memories.len());
            archive.write(&file)?;
            // The quarantine is not in the file.
            Ok(json!({ "projects": projects, "memories": memories, "quarantined_left_out": waiting.len() }))
        }
        Command::Import(args) => {
            let store = open().await?;
            let text = std::fs::read_to_string(&args.file)
                .map_err(|error| Error::invalid("file", format!("{}: {error}", args.file.display())))?;
            if args.engram {
                let (archive, left_out) = engram::read(&text, &args.projects.into_iter().collect())?;
                return Ok(json!({ "imported": store.import(&archive, args.dry_run).await?, "left_out": left_out }));
            }
            Ok(json!({ "imported": store.import(&Archive::read(&text)?, args.dry_run).await? }))
        }
        Command::Quarantine(command) => {
            let store = open().await?;
            match command {
                QuarantineCommand::List => Ok(json!({ "waiting": store.quarantined().await? })),
                QuarantineCommand::Show { id } => Ok(json!(store.held(id).await?)),
                QuarantineCommand::Accept { id, title, content } => {
                    let content = content.map(text).transpose()?;
                    let reworded = title.is_some() || content.is_some();
                    let memory = store.accept(id, reworded.then_some(Rewording { title, content })).await?;
                    Ok(json!({ "id": memory }))
                }
                QuarantineCommand::Drop { id } => {
                    store.drop_held(id).await?;
                    Ok(json!({ "id": id, "dropped": true }))
                }
            }
        }
        Command::Forget { id, expected } => {
            open().await?.forget(id, &expected).await?;
            Ok(json!({ "id": id, "forgotten": true }))
        }
    }
}

/// With all of them at the same time, so that none waits for a silent one.
async fn sync_now(store: &Store, only: Option<String>, full: bool) -> Result<Value> {
    let mut peers = store.peers_to_call().await?;
    peers.retain(|peer| only.as_ref().is_none_or(|only| peer.name == *only));
    if peers.is_empty() {
        return Err(Error::invalid(
            "peer",
            "this host calls no such host; one that joined with a code calls by itself",
        ));
    }
    let directory = config::directory()?;
    let calls = peers.iter().map(|peer| sync::exchange(store, &directory, peer, full));
    let mut exchanged = serde_json::Map::new();
    let mut failed = Vec::new();
    for (peer, result) in peers.iter().zip(futures_util::future::join_all(calls).await) {
        failed.extend(result.failed.iter().map(|reason| format!("{}: {reason}", peer.name)));
        exchanged.insert(peer.name.clone(), json!(result));
    }
    if failed.is_empty() {
        Ok(json!({ "exchanged": exchanged }))
    } else {
        Err(Error::SyncIncomplete { failed, exchanged: exchanged.into() })
    }
}

async fn save(store: &Store, directory: &Path, author: &str, args: SaveArgs) -> Result<Value> {
    let place = Place::of(directory).await?;
    let scope = match args.scope {
        ScopeName::Global => Scope::Global,
        ScopeName::Project => Scope::Project,
        ScopeName::Branch => Scope::of_branch(&place)?,
        ScopeName::Session => {
            let session = args.source.session.clone();
            Scope::Session(session.ok_or_else(|| Error::invalid("session", "the session scope needs --session"))?)
        }
    };
    let source = source(args.source, &place);
    let draft = Draft {
        kind: args.kind.as_str().to_owned(),
        title: args.title,
        content: text(args.content)?,
        topic_key: args.topic_key,
        pinned: args.pinned,
        review_at: args.review_at,
        expires_at: args.expires_at,
        source,
        author: author.into(),
    };
    Ok(json!(store.save(&place, &scope, &draft).await?))
}

fn source(args: SourceArgs, place: &Place) -> Source {
    let SourceArgs { file, symbol, session } = args;
    Source { branch: place.branch.clone(), commit: place.commit.clone(), file, symbol, session }
}

fn text(argument: String) -> Result<String> {
    if argument != "-" {
        return Ok(argument);
    }
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|error| Error::invalid("content", format!("the standard input: {error}")))?;
    Ok(text)
}
