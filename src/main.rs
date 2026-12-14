//! `somfy`: drives Somfy RTS blinds from a Raspberry Pi through a CC1101
//! radio, with a web UI, an HTTP/SSE/WebSocket API, and native HomeKit.

mod blinds;
mod config;
mod hap;
mod model;
mod ops;
mod positions;
mod rts;
mod server;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::blinds::Blinds;
use crate::config::Config;

#[derive(Parser)]
#[command(
    name = "somfy",
    about = "Somfy RTS blinds controller",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("VERGEN_GIT_SHA"), ", ", env!("VERGEN_BUILD_DATE"), ")"),
)]
struct Cli {
    /// Configuration file
    #[arg(long, global = true, default_value = config::DEFAULT_PATH)]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web server, API and HomeKit bridge (default)
    Serve,
    /// Apply the config: write the systemd unit, set up pigpiod for RTS, (re)start
    Install {
        /// Service user (defaults to the installed unit's, then $SUDO_USER)
        #[arg(long)]
        user: Option<String>,
    },
    /// Install the latest release (checksum-verified) and restart
    Upgrade {
        /// Track the moving nightly build of `main`
        #[arg(long)]
        nightly: bool,
    },
    /// Talk to the running service
    Remote {
        #[command(subcommand)]
        command: ops::Remote,
    },
    /// Check that the config loads, then exit
    Check,
    /// Show the HomeKit setup code and QR
    Homekit {
        /// Generate a new identity, dropping all pairings
        #[arg(long)]
        reset: bool,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    use tracing_subscriber::{filter::Targets, layer::SubscriberExt, util::SubscriberInitExt};
    // `RUST_LOG` as a default level and/or `target=level` pairs.
    let filter = std::env::var("RUST_LOG").ok().and_then(|s| s.parse::<Targets>().ok()).unwrap_or_else(|| {
        Targets::new().with_target("somfy", tracing::Level::DEBUG).with_default(tracing::Level::INFO)
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();
    // reqwest needs an explicit rustls provider; `ring` cross-compiles cleanly.
    #[expect(
        deprecated,
        reason = "deprecated only for lacking post-quantum key exchange; aws-lc-rs needs a C toolchain"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve(config).await,
        Command::Install { user } => ops::install(&cli.config, &config, user),
        Command::Upgrade { nightly } => ops::upgrade(&cli.config, nightly).await,
        Command::Remote { command } => ops::remote(command).await,
        Command::Homekit { reset } => ops::homekit(&config, reset),
        Command::Check => {
            println!("somfy {}: {} is valid", env!("CARGO_PKG_VERSION"), cli.config.display());
            Ok(())
        }
    }
}

async fn serve(config: Config) -> Result<()> {
    let timings = config.positioning.blinds();
    let homekit = config.homekit;
    let radio = tokio::task::spawn_blocking(move || rts::Transmitter::open(&config)).await??;
    let blinds = Blinds::new(radio, timings, config::state_dir().join("positions.json"));
    let _mdns = homekit.then(|| hap::start(Arc::clone(&blinds))).transpose().unwrap_or_else(|e| {
        tracing::warn!("HomeKit failed to start, continuing without it: {e:#}");
        None
    });

    tokio::select! {
        result = server::serve(Arc::clone(&blinds)) => result,
        signal = shutdown_signal() => {
            // A timed move's final `stop` lives in memory; let it go out
            // (a second signal skips the wait).
            tracing::info!("{signal}: finishing timed moves");
            let done = tokio::select! {
                done = blinds.finish_moves(Duration::from_secs(60)) => done,
                _ = shutdown_signal() => false,
            };
            if !done {
                tracing::warn!("exiting with timed moves unfinished; recording them at their end stops");
                blinds.abandon_moves().await;
            }
            Ok(())
        }
    }
}

async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{signal, SignalKind};
    let Ok(mut term) = signal(SignalKind::terminate()) else {
        let _ = tokio::signal::ctrl_c().await;
        return "SIGINT";
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        _ = term.recv() => "SIGTERM",
    }
}
