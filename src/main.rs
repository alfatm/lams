use std::env::VarError;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use lams::access::{Area, Caller, Level};
use lams::archive::Archive;
use lams::error::without_secrets;
use lams::memory::{Changes, Clearable, Draft, Kind, Scope, Source};
use lams::model::{self, Model};
use lams::project::Place;
use lams::store::quarantine::Rewording;
use lams::store::search::{LIMIT_MAX, Query};
use lams::store::{Binding, Store};
use lams::{Error, Result, engram, gate};
use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;
use uuid::Uuid;

/// Local-first memory for coding agents. Every answer is one JSON object.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Where pgrust listens: postgres://user:password@host:port/database
    #[arg(long, env = "LAMS_DATABASE_URL", hide_env_values = true, global = true)]
    database_url: Option<String>,
    /// The directory whose project is meant
    #[arg(short = 'C', long, default_value = ".", global = true)]
    directory: PathBuf,
    /// Who writes it. A token has a name of its own
    #[arg(long, env = "LAMS_AUTHOR", default_value = "cli", global = true)]
    author: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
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
    /// Show a memory with its current revision
    Get { id: Uuid },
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
    let result = match cli {
        Ok(cli) => run(cli).await,
        Err(error) => Err(error),
    };
    let (answer, code) = match result {
        Ok(data) => (json!({ "ok": true, "data": data }), ExitCode::SUCCESS),
        Err(error) => (error.to_json(), ExitCode::FAILURE),
    };
    println!("{answer}");
    code
}

/// With the model, for the commands that read or write meanings: loading it takes a moment.
async fn with_model(store: Store) -> Store {
    let directory = model::directory().map_err(|error| error.to_string());
    let model = directory.and_then(|directory| Model::load(&directory));
    store.with_model(model)
}

/// As the principal of `LAMS_TOKEN` when it is set. It is no flag: other users see the arguments of a process.
async fn open(options: PgConnectOptions, author: &str) -> Result<Store> {
    let store = Store::open(options).await?;
    match std::env::var("LAMS_TOKEN") {
        Ok(token) => store.sign_in(&token).await,
        Err(VarError::NotPresent) => {
            gate::check_name(author)?;
            Ok(store.acting_as(Caller::Owner { name: author.into() }))
        }
        Err(VarError::NotUnicode(_)) => Err(Error::TokenRefused),
    }
}

async fn run(cli: Cli) -> Result<Value> {
    let options = || connect_options(cli.database_url.as_deref());
    let author = cli.author.as_str();
    let open = async || open(options()?, author).await;
    let directory = cli.directory.as_path();
    match cli.command {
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
        Command::Save(args) => save(&with_model(open().await?).await, directory, author, args).await,
        Command::Get { id } => Ok(json!(open().await?.get(id).await?)),
        Command::Search(args) => {
            let store = with_model(open().await?).await;
            let query = Query { text: args.query, limit: args.limit.into(), kinds: args.kinds, session: args.session };
            Ok(json!(store.search(&Place::of(directory).await?, &query).await?))
        }
        Command::Reindex => Ok(json!(with_model(open().await?).await.reindex().await?)),
        Command::Model(ModelCommand::Install { from }) => {
            let directory = model::directory()?;
            model::install(&directory, from.as_deref())?;
            Ok(json!({ "model": model::ID, "directory": directory }))
        }
        Command::Revise(args) => {
            let store = with_model(open().await?).await;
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

async fn save(store: &Store, directory: &Path, author: &str, args: SaveArgs) -> Result<Value> {
    let place = Place::of(directory).await?;
    let scope = match args.scope {
        ScopeName::Global => Scope::Global,
        ScopeName::Project => Scope::Project,
        ScopeName::Branch => {
            let branch = place.branch.clone();
            Scope::Branch(branch.ok_or_else(|| Error::invalid("scope", "no branch is checked out"))?)
        }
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

fn connect_options(url: Option<&str>) -> Result<PgConnectOptions> {
    let url = url.ok_or_else(|| Error::invalid("database_url", "set LAMS_DATABASE_URL or pass --database-url"))?;
    // The reason stays out: it may quote the password.
    PgConnectOptions::from_str(url).map_err(|_| Error::invalid("database_url", "it is not a postgres:// URL"))
}
