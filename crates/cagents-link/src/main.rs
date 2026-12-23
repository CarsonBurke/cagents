//! `cagents-link`: the tunnel between two computers that SSH goes through.

use cagents_link::{
    engine::{
        connect, pair, serve,
        tunnel::{self, Options},
    },
    failure::MARK,
};
use clap::{Args, Parser, Subcommand};
use std::{
    io,
    os::{fd::AsFd, unix::net::UnixListener},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

/// Reaches another computer's SSH server through an encrypted tunnel.
/// `cagents` and SSH start this themselves.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Let the computers this one lists reach its SSH server.
    Serve {
        #[arg(long)]
        access: PathBuf,
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        settings: PathBuf,
    },
    /// Pass SSH a connection to another computer, as its ProxyCommand.
    Connect(Tunnel),
    /// Carry the connections made at the socket given as standard input.
    Tunnel(Tunnel),
    /// Pair with the computer whose invitation standard input brings.
    Pair {
        #[arg(long)]
        link: PathBuf,
        #[arg(long)]
        settings: PathBuf,
    },
}

#[derive(Args)]
struct Tunnel {
    #[arg(long)]
    link: PathBuf,
    #[arg(long)]
    socket: PathBuf,
    #[arg(long)]
    settings: PathBuf,
    /// Seconds the tunnel stays after its last connection.
    #[arg(long)]
    linger: u64,
}

impl From<Tunnel> for Options {
    fn from(tunnel: Tunnel) -> Self {
        Self {
            link: tunnel.link,
            socket: tunnel.socket,
            settings: tunnel.settings,
            linger: Duration::from_secs(tunnel.linger),
        }
    }
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        // Small and quick, as it runs for every SSH connection.
        Command::Connect(options) => {
            return match connect::run(&options.into(), io::stdout()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(failure) => {
                    eprintln!("{MARK}{failure}");
                    ExitCode::FAILURE
                }
            };
        }
        Command::Tunnel(options) => block_on(async {
            let listener = UnixListener::from(io::stdin().as_fd().try_clone_to_owned()?);
            tunnel::run(&options.into(), listener).await
        }),
        Command::Serve {
            access,
            socket,
            settings,
        } => block_on(serve::run(
            serve::Options {
                access,
                socket,
                settings,
            },
            stopped(),
        )),
        Command::Pair { link, settings } => block_on(async {
            let mut input = tokio::io::BufReader::new(tokio::io::stdin());
            pair::run(&link, &settings, &mut input, &mut tokio::io::stdout()).await
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{MARK}{error}");
            ExitCode::FAILURE
        }
    }
}

/// Two threads: what is carried is encrypted on one while the other reads.
fn block_on<T>(future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(future);
    // A read of standard input still under way would otherwise be waited for.
    runtime.shutdown_background();
    result
}

async fn stopped() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut terminate), Ok(mut interrupt)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}
