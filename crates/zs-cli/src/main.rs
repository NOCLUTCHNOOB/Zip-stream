//! `zipstream`: extract remote archives while they download.

mod cli;
mod progress;
mod run;

use std::process::ExitCode;

use clap::Parser;
use zs_engine::{scrub, CancellationToken, Error, AUTO_CONNECTIONS, AUTO_MAX_CONNECTIONS};

use cli::{Cli, Command};

const EXIT_ERROR: u8 = 1;
const EXIT_INTERRUPTED: u8 = 130;

fn main() -> ExitCode {
    // Usage errors exit with 2 (clap's own behaviour).
    let cli = Cli::parse();
    let level = match cli.verbose {
        0 => tracing::Level::WARN,
        1 => tracing::Level::INFO,
        _ => tracing::Level::DEBUG,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .init();

    // Must run before any thread exists.
    zs_engine::init();

    let connections = match &cli.cmd {
        Command::Extract(a) => a.connections.fixed_or(AUTO_MAX_CONNECTIONS).clamp(1, 256),
        Command::Get(a) => a.connections.fixed_or(AUTO_CONNECTIONS).clamp(1, 256),
        Command::Probe(_) => AUTO_CONNECTIONS,
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(connections * 2 + 4)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start runtime: {e}");
            return ExitCode::from(EXIT_ERROR);
        }
    };
    rt.block_on(async move {
        let cancel = CancellationToken::new();
        let on_signal = cancel.clone();
        let interrupted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = interrupted.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                on_signal.cancel();
            }
        });
        let result = match cli.cmd {
            Command::Extract(a) => run::extract(a, cancel).await,
            Command::Get(a) => run::get(a, cancel).await,
            Command::Probe(a) => run::probe(a, cancel).await,
        };
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(Error::Cancelled) => {
                eprintln!("interrupted");
                ExitCode::from(EXIT_INTERRUPTED)
            }
            Err(e) => {
                if interrupted.load(std::sync::atomic::Ordering::SeqCst) {
                    eprintln!("interrupted");
                    return ExitCode::from(EXIT_INTERRUPTED);
                }
                eprintln!("error: {}", scrub(&e.to_string()));
                ExitCode::from(EXIT_ERROR)
            }
        }
    })
}
