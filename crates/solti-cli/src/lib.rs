//! Share one preparation path across validation, discovery and startup.
//! Applications own their schema, diagnostics, capabilities and transport.
//! Supply the executable version through [`Cli::parse_with_version`].

#![forbid(unsafe_code)]

use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use serde::de::DeserializeOwned;

/// Maximum JSON configuration size accepted by [`read_json`] (1 MiB).
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Reads a bounded local JSON configuration at startup.
/// Use `#[serde(deny_unknown_fields)]` on strict application schemas.
/// JSON errors include line and column only to avoid exposing field values.
/// Host operators must control the input path and any symlinks.
///
/// # Errors
/// Returns I/O, file type, size or schema errors.
pub fn read_json<T: DeserializeOwned>(path: impl AsRef<Path>) -> io::Result<T> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        File::from(open(
            path.as_ref(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?)
    };
    #[cfg(not(unix))]
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular configuration file",
        ));
    }
    if metadata.len() > MAX_CONFIG_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid configuration at line {}, column {}",
                e.line(),
                e.column()
            ),
        )
    })
}

/// Executable arguments. All configured modes share one preparation function.
#[derive(Debug, Parser)]
pub struct Cli {
    #[command(subcommand)]
    command: Mode,
}

#[derive(Debug, Subcommand)]
enum Mode {
    /// Validate local configuration and exit before starting work.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
    },
    /// Show operations available with this configuration and exit.
    Capabilities {
        #[arg(long)]
        config: PathBuf,
    },
    /// Validate configuration and start serving.
    #[command(visible_alias = "run")]
    Agent {
        #[arg(long)]
        config: PathBuf,
    },
}

impl Cli {
    /// Parses process arguments, printing help or diagnostics on request.
    pub fn parse() -> Self {
        <Self as Parser>::parse()
    }

    /// Parses process arguments with an application version. Use
    /// `Cli::parse_with_version(env!("CARGO_PKG_VERSION"))` in the executable.
    /// Help and version queries print their output and exit successfully.
    pub fn parse_with_version(version: &'static str) -> Self {
        Self::try_parse_from_with_version(std::env::args_os(), version).unwrap_or_else(|e| e.exit())
    }

    /// Parses arguments including the program name with application-owned
    /// `--version`, `-V` and `version` queries.
    ///
    /// # Errors
    /// Returns a structured clap error for help, version or invalid arguments.
    /// Version output uses [`clap::error::ErrorKind::DisplayVersion`] without reading a config.
    pub fn try_parse_from_with_version<I, T>(
        args: I,
        version: &'static str,
    ) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let name = args
            .first()
            .and_then(|arg| Path::new(arg).file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "agent".to_owned());
        let mut command = Self::command()
            .display_name(name)
            .version(version)
            .subcommand(
                clap::Command::new("version").about("Show the application version and exit"),
            );
        let mut matches = command.try_get_matches_from_mut(args)?;
        if matches.subcommand_name() == Some("version") {
            // Reuse clap's own output, stream and exit code after checking
            // that the version subcommand has no unexpected arguments.
            matches = command.try_get_matches_from(["", "--version"])?;
        }
        Self::from_arg_matches(&matches)
    }

    /// Parses arguments including the program name, without exiting.
    ///
    /// # Errors
    /// Returns a structured clap error for help, usage or invalid arguments.
    pub fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        <Self as Parser>::try_parse_from(args)
    }

    /// Calls `prepare` exactly once. Keep preparation free of agent startup
    /// and remote mutations. Only `serve` should start accepting work.
    /// Both `check-config` and `capabilities` invoke `check`. Use
    /// [`Self::run_with`] for distinct capability output.
    ///
    /// # Errors
    /// Propagates preparation, validation and serving errors unchanged.
    pub async fn run<P, E, Fut>(
        self,
        prepare: impl FnOnce(&Path) -> Result<P, E>,
        check: impl FnOnce(P) -> Result<(), E>,
        serve: impl FnOnce(P) -> Fut,
    ) -> Result<(), E>
    where
        Fut: Future<Output = Result<(), E>>,
    {
        match self.command {
            Mode::CheckConfig { config } | Mode::Capabilities { config } => {
                check(prepare(&config)?)
            }
            Mode::Agent { config } => serve(prepare(&config)?).await,
        }
    }

    /// Routes `capabilities` to a separate local callback. All configured
    /// modes call `prepare` exactly once. Only `agent` and `run` start serving.
    ///
    /// # Errors
    /// Returns preparation or callback failures without changing their type.
    pub async fn run_with<P, E, Fut>(
        self,
        prepare: impl FnOnce(&Path) -> Result<P, E>,
        check: impl FnOnce(P) -> Result<(), E>,
        capabilities: impl FnOnce(P) -> Result<(), E>,
        serve: impl FnOnce(P) -> Fut,
    ) -> Result<(), E>
    where
        Fut: Future<Output = Result<(), E>>,
    {
        if let Mode::Capabilities { config } = &self.command {
            capabilities(prepare(config)?)
        } else {
            self.run(prepare, check, serve).await
        }
    }
}

/// Installs interrupt and termination listeners before startup. Tokio keeps
/// signal handlers installed for the remainder of the process.
///
/// # Errors
/// Returns an error if the OS cannot register a listener.
#[cfg(unix)]
pub fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => (),
            _ = terminate.recv() => (),
        }
    })
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;
