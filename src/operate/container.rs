//! The container that pgrust runs in. Its image also has the programs that write and read a backup.

use std::fs::File;
use std::path::PathBuf;
use std::process::Stdio;

use sqlx::postgres::PgConnectOptions;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::error::without_secrets;
use crate::{Error, Result};

/// The one description of the container, for `lams up` and for whoever runs Compose by hand.
const COMPOSE: &str = include_str!("../../compose.yaml");

/// Docker, or Podman where there is no Docker.
const TOOLS: [&str; 2] = ["docker", "podman"];

/// Compose reads it.
const MEMORY_MAX: &str = "LAMS_DB_MEMORY_MAX";

#[derive(Debug, Clone)]
pub struct Container {
    tool: PathBuf,
    /// The name of the Compose project. A second installation on one host needs another one.
    instance: String,
}

impl Container {
    pub fn find() -> Result<Self> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = TOOLS.iter().find_map(|tool| {
            std::env::split_paths(&path).map(|directory| directory.join(tool)).find(|program| program.is_file())
        });
        let tool = found.ok_or_else(|| failed("neither docker nor podman is installed"))?;
        let instance = std::env::var("LAMS_INSTANCE").unwrap_or_else(|_| "lams".into());
        Ok(Self { tool, instance })
    }

    /// The image that this version of LAMS was tested with.
    pub fn pinned_image() -> &'static str {
        let line = COMPOSE.lines().find_map(|line| line.trim().strip_prefix("image: "));
        line.expect("compose.yaml names the image")
    }

    fn name(&self) -> String {
        format!("{}-pgrust-1", self.instance)
    }

    /// The image of the container; `None` when there is no container.
    pub async fn image(&self) -> Result<Option<String>> {
        let image = self.run(&["container", "inspect", "-f", "{{.Config.Image}}", &self.name()]).await;
        absent_is_none(image)
    }

    pub async fn is_running(&self) -> Result<bool> {
        let running = self.run(&["container", "inspect", "-f", "{{.State.Running}}", &self.name()]).await;
        Ok(absent_is_none(running)?.as_deref() == Some("true"))
    }

    /// Whether memories may be here from an earlier installation.
    pub async fn has_volume(&self) -> Result<bool> {
        let volume = self.run(&["volume", "inspect", "-f", "{{.Name}}", &format!("{}_data", self.instance)]).await;
        Ok(absent_is_none(volume)?.is_some())
    }

    /// Whether `up` can work here at all.
    pub async fn check_compose(&self) -> Result<()> {
        let version = self.run(&["compose", "version"]).await;
        version.map(drop).map_err(|error| failed(&format!("Compose is needed, a plugin of docker: {error}")))
    }

    /// Gets the image of this version, unless it is here: a host without network has it from a file.
    pub async fn fetch(&self) -> Result<()> {
        let image = Self::pinned_image();
        let present = absent_is_none(self.run(&["image", "inspect", "-f", "{{.Id}}", image]).await)?;
        if present.is_none() {
            self.run(&["pull", "-q", image]).await?;
        }
        Ok(())
    }

    pub async fn start(&self) -> Result<()> {
        self.run(&["container", "start", &self.name()]).await.map(drop)
    }

    /// Makes the container of this version, on the volume that is there. Returns when the database answers.
    pub async fn up(&self, password: &str, port: u16) -> Result<()> {
        // The health check could not compare with anything else, and would never restart the server.
        let limit = std::env::var(MEMORY_MAX).unwrap_or_default();
        if !limit.is_empty() && limit.parse::<u64>().is_err() {
            return Err(Error::invalid("memory_max", format!("{MEMORY_MAX} is a number of bytes, such as 4294967296")));
        }
        let mut command = Command::new(&self.tool);
        command
            .args(["compose", "-p", &self.instance, "-f", "-", "up", "-d", "--wait"])
            .env("LAMS_DB_PASSWORD", password)
            .env("LAMS_DB_PORT", port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| failed(&error.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(COMPOSE.as_bytes()).await.map_err(|error| failed(&error.to_string()))?;
        }
        finish(child).await.map(drop)
    }

    /// The first start of the image writes who may log in, and leaves that to the cache of the host. A power cut soon
    /// after would lock everybody out of the memories for good.
    pub async fn settle(&self) -> Result<()> {
        let settings = "/var/lib/postgresql/data";
        let files = ["pg_hba.conf", "postgresql.conf", "postgresql.auto.conf"].map(|file| format!("{settings}/{file}"));
        let program: Vec<&str> = ["sync"].into_iter().chain(files.iter().map(String::as_str)).collect();
        self.exec(&program, None, None).await.map(drop)
    }

    /// A program of the image, with files for its input and output.
    pub async fn exec(&self, program: &[&str], input: Option<File>, output: Option<File>) -> Result<String> {
        let mut command = Command::new(&self.tool);
        command
            .args(["exec", "-i", &self.name()])
            .args(program)
            .stdin(input.map_or_else(Stdio::null, Stdio::from))
            .stdout(output.map_or_else(Stdio::piped, Stdio::from))
            .stderr(Stdio::piped());
        finish(command.spawn().map_err(|error| failed(&error.to_string()))?).await
    }

    async fn run(&self, arguments: &[&str]) -> Result<String> {
        let mut command = Command::new(&self.tool);
        command.args(arguments).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        finish(command.spawn().map_err(|error| failed(&error.to_string()))?).await
    }
}

/// `-U <user> -d <database>`, for the programs of PostgreSQL. Inside of the container they need no password.
pub fn login(options: &PgConnectOptions) -> [String; 4] {
    let user = options.get_username().to_owned();
    let database = options.get_database().unwrap_or(&user).to_owned();
    ["-U".into(), user, "-d".into(), database]
}

async fn finish(child: tokio::process::Child) -> Result<String> {
    let output = child.wait_with_output().await.map_err(|error| failed(&error.to_string()))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    // The last lines say what went wrong; before them comes the progress.
    let lines: Vec<&str> = said.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let last = lines[lines.len().saturating_sub(5)..].join("; ");
    Err(failed(&without_secrets(&last)))
}

fn absent_is_none(answer: Result<String>) -> Result<Option<String>> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        // The second one is what podman says of an image.
        Err(Error::ContainerFailed(reason))
            if ["no such", "not known"].iter().any(|absent| reason.to_lowercase().contains(absent)) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn failed(reason: &str) -> Error {
    Error::ContainerFailed(reason.into())
}
