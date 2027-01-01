#[cfg(target_os = "linux")]
mod mpris;
mod platform;
mod private;
#[cfg(test)]
mod prop;
mod soloist;
mod spotify;
mod uri;

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

const ONE_YEAR_SECS: i64 = 31_536_000;

#[derive(Debug, Parser)]
#[command(version, about, arg_required_else_help = true)]
struct Cli {
    /// Print notices for locally maintained third-party code.
    #[arg(long)]
    licenses: bool,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Print the version.
    Version,
    /// Install, verify and renew the official Spotify Soloist player.
    #[command(subcommand)]
    Soloist(SoloistAction),
    /// Serve login, search, library and remote control as JSON lines on stdin and stdout.
    Session(SessionArgs),
    /// Publish a running Soloist as an MPRIS2 player on the session D-Bus.
    #[cfg(target_os = "linux")]
    Mpris(MprisArgs),
}

#[derive(Debug, Subcommand)]
enum SoloistAction {
    /// Make sure a verified, unexpired Soloist build is installed.
    Ensure {
        /// Private directory that holds the builds [default: the user's data directory]
        #[arg(long, value_name = "DIR")]
        data_dir: Option<PathBuf>,
        /// Only report; download and change nothing.
        #[arg(long, conflicts_with = "launch")]
        check_only: bool,
        /// Record that the host starts the build now, so `soloist exited` can spot an early crash.
        #[arg(long)]
        launch: bool,
        /// Print the report as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Read a Soloist API key from stdin and store it with `soloist setup-api-key`.
    SetupKey {
        #[arg(long, value_name = "DIR")]
        data_dir: Option<PathBuf>,
        /// Soloist's own data directory [default: Soloist's default]
        #[arg(long, value_name = "DIR")]
        soloist_data_dir: Option<PathBuf>,
    },
    /// Report how the Soloist started after `ensure --launch` ended.
    Exited {
        #[arg(long, value_name = "DIR")]
        data_dir: Option<PathBuf>,
        /// The exit code, or the signal name systemd gives in `$EXIT_STATUS`.
        #[arg(long, value_name = "STATUS", allow_hyphen_values = true)]
        code: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct SessionArgs {
    /// Exit after this many seconds without a request; 0 waits for stdin to close.
    #[arg(long, value_name = "SECS", default_value_t = 300, value_parser = clap::value_parser!(u64).range(0..=ONE_YEAR_SECS as u64))]
    idle_timeout: u64,
    /// JSON file with newer `searchDesktop` hashes, tried before the built-in ones.
    #[arg(long, value_name = "PATH")]
    hashes_file: Option<PathBuf>,
    /// Name this session shows to Spotify.
    #[arg(long, value_name = "NAME", env = "SPOTIFY_ENGINE_DEVICE_NAME", default_value = spotify::DEFAULT_DEVICE_NAME)]
    device_name: String,
    /// Private directory that keeps this device's login [default: the user's state directory]
    #[arg(long, value_name = "DIR", env = "SPOTIFY_ENGINE_STATE_DIR")]
    state_dir: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Args)]
struct MprisArgs {
    /// Soloist's WebSocket; only `ws://127.0.0.1:<port>` is accepted.
    #[arg(long, value_name = "URL", conflicts_with = "soloist_data_dir")]
    ws_url: Option<String>,
    /// Soloist's data directory, which holds `ws.addr` and `ws.port` [default: Soloist's default]
    #[arg(long, value_name = "DIR")]
    soloist_data_dir: Option<PathBuf>,
    /// Stop when stdin closes, so the bridge never outlives the process that started it.
    #[arg(long)]
    exit_with_host: bool,
}

fn main() {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("could not start the Tokio runtime: {error}");
            std::process::exit(1)
        });
    let code = runtime.block_on(launch(cli)).unwrap_or_else(|error| {
        eprintln!("{error:#}");
        1
    });
    // Not a return: dropping the runtime would wait for Tokio's stdin thread,
    // which sits in read() for as long as the host keeps the pipe open.
    std::process::exit(code);
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_secs())
}

fn default_state_dir() -> Result<PathBuf> {
    Ok(platform::xdg_dir("XDG_STATE_HOME", ".local/state")
        .context("HOME is not set; pass --state-dir")?
        .join("spotify-engine"))
}

async fn launch(cli: Cli) -> Result<i32> {
    if cli.licenses {
        println!("{}", spotify::LICENSE_NOTICE.trim_end());
        return Ok(0);
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    match cli.action {
        None => Ok(2),
        Some(Action::Version) => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some(Action::Soloist(action)) => soloist_action(action).await,
        Some(Action::Session(args)) => {
            let search_hashes = match &args.hashes_file {
                Some(path) => spotify::read_hashes_file(path)?,
                None => Vec::new(),
            };
            spotify::serve(spotify::Options {
                session: spotify::SessionConfig {
                    state_dir: match args.state_dir {
                        Some(dir) => dir,
                        None => default_state_dir()?,
                    },
                    device_name: spotify::valid_device_name(&args.device_name)?,
                },
                search_hashes,
                idle_timeout: Duration::from_secs(args.idle_timeout),
            })
            .await?;
            Ok(0)
        }
        #[cfg(target_os = "linux")]
        Some(Action::Mpris(args)) => {
            let endpoint = match (args.ws_url, args.soloist_data_dir) {
                (Some(url), _) => mpris::Endpoint::Fixed(mpris::parse_ws_url(&url)?),
                (None, Some(dir)) => mpris::Endpoint::Discover(dir),
                (None, None) => mpris::Endpoint::Discover(mpris::default_soloist_data_dir()?),
            };
            mpris::serve(endpoint, args.exit_with_host).await?;
            Ok(0)
        }
    }
}

async fn soloist_action(action: SoloistAction) -> Result<i32> {
    let store = |data_dir: Option<PathBuf>| -> Result<soloist::Store> {
        Ok(soloist::Store::at(match data_dir {
            Some(dir) => dir,
            None => soloist::default_data_dir()?,
        }))
    };
    match action {
        SoloistAction::Ensure {
            data_dir,
            check_only,
            launch,
            json,
        } => {
            let store = store(data_dir)?;
            let installer = installer(&store);
            let report = if check_only {
                installer.check()
            } else {
                let source = soloist::ReleaseSource::for_platform(
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                )
                .context("Spotify publishes no Soloist build for this system")?;
                installer.ensure(&source, launch).await?
            };
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                println!("{}", report.summary());
            }
            Ok(if report.usable { 0 } else { 1 })
        }
        SoloistAction::SetupKey {
            data_dir,
            soloist_data_dir,
        } => {
            let status = installer(&store(data_dir)?)
                .setup_key(soloist_data_dir.as_deref(), std::process::Stdio::inherit())?;
            Ok(status.code().unwrap_or(1))
        }
        SoloistAction::Exited {
            data_dir,
            code,
            json,
        } => {
            let store = store(data_dir)?;
            let report = installer(&store).exited(&code)?;
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else if report.rolled_back {
                println!("Soloist build marked bad; rolled back to the previous build");
            } else {
                println!("Soloist exit recorded: {}", report.verdict.name());
            }
            Ok(0)
        }
    }
}

fn installer(store: &soloist::Store) -> soloist::Installer<'_> {
    soloist::Installer {
        store,
        verify: soloist::platform_verify(),
        now: now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once(&"omarchy-spotify-backend").chain(args))
    }

    #[test]
    fn the_idle_timeout_is_whole_seconds_up_to_a_year() {
        for accepted in ["0", "300", "31536000"] {
            assert!(
                parse(&["session", "--idle-timeout", accepted]).is_ok(),
                "{accepted}"
            );
        }
        for refused in ["31536001", "18446744073709551616", "-1", "1.5", "5s", ""] {
            assert!(
                parse(&["session", "--idle-timeout", refused]).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn options_that_contradict_each_other_are_refused() {
        assert!(parse(&["soloist", "ensure", "--check-only"]).is_ok());
        assert!(parse(&["soloist", "ensure", "--check-only", "--launch"]).is_err());
        #[cfg(target_os = "linux")]
        assert!(
            parse(&[
                "mpris",
                "--ws-url",
                "ws://127.0.0.1:9090",
                "--soloist-data-dir",
                "/nowhere",
            ])
            .is_err()
        );
    }
}
