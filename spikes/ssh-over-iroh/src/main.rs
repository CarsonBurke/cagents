use iroh::EndpointId;
use ssh_over_iroh::{ALPN, Dial, Error, Network, Result};
use std::{
    collections::HashSet, net::SocketAddr, path::PathBuf, process::ExitCode, time::Duration,
};

const USAGE: &str = "\
ssh-over-iroh key FILE
ssh-over-iroh serve --key FILE --sshd ADDR --allow ID... [NETWORK]
ssh-over-iroh dial  --key FILE --peer ID [--address ADDR]... [-v] [NETWORK]
ssh-over-iroh relay --listen ADDR --allow ID...
NETWORK: [--relay URL]... [--bind ADDR]... [--relay-only]";

#[derive(Default)]
struct Options {
    key: Option<PathBuf>,
    sshd: Option<SocketAddr>,
    #[cfg_attr(not(feature = "relay"), allow(dead_code))]
    listen: Option<SocketAddr>,
    allow: HashSet<EndpointId>,
    peer: Option<EndpointId>,
    addresses: Vec<SocketAddr>,
    verbose: bool,
    network: Network,
}

fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Options> {
    fn value<T: std::str::FromStr>(option: &str, value: Option<String>) -> Result<T> {
        value
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| Error::new(format!("{option} needs a valid value\n{USAGE}")))
    }
    let mut options = Options::default();
    while let Some(option) = arguments.next() {
        match option.as_str() {
            "--relay-only" => options.network.relay_only = true,
            "-v" => options.verbose = true,
            "--key" => options.key = Some(value(&option, arguments.next())?),
            "--sshd" => options.sshd = Some(value(&option, arguments.next())?),
            "--listen" => options.listen = Some(value(&option, arguments.next())?),
            "--allow" => {
                options.allow.insert(value(&option, arguments.next())?);
            }
            "--peer" => options.peer = Some(value(&option, arguments.next())?),
            "--address" => options.addresses.push(value(&option, arguments.next())?),
            "--relay" => options
                .network
                .relays
                .push(value(&option, arguments.next())?),
            "--bind" => options.network.bind.push(value(&option, arguments.next())?),
            _ => return Err(Error::new(format!("unknown option {option}\n{USAGE}"))),
        }
    }
    Ok(options)
}

fn required<T>(value: Option<T>) -> Result<T> {
    value.ok_or_else(|| Error::new(USAGE))
}

async fn run() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let command = arguments.next().unwrap_or_default();
    if command == "key" {
        let path: PathBuf = required(arguments.next())?.into();
        println!("{}", ssh_over_iroh::create_key(&path)?);
        return Ok(());
    }
    let options = parse(arguments)?;
    match command.as_str() {
        "serve" => {
            let key = ssh_over_iroh::read_key(&required(options.key)?)?;
            let sshd = required(options.sshd)?;
            let endpoint = ssh_over_iroh::bind(key, &options.network, vec![ALPN.to_vec()]).await?;
            for address in endpoint.bound_sockets() {
                eprintln!("listening on {address}");
            }
            tokio::select! {
                () = ssh_over_iroh::serve(endpoint.clone(), options.allow, sshd) => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            endpoint.close().await;
            Ok(())
        }
        "dial" => {
            let key = ssh_over_iroh::read_key(&required(options.key)?)?;
            let endpoint = ssh_over_iroh::bind(key, &options.network, Vec::new()).await?;
            let dial = Dial {
                peer: required(options.peer)?,
                addresses: options.addresses,
                verbose: options.verbose,
            };
            let result = ssh_over_iroh::dial(
                &endpoint,
                &options.network,
                dial,
                tokio::io::stdin(),
                tokio::io::stdout(),
            )
            .await;
            // Tells the peer the connection is over, if it can still hear.
            let _ = tokio::time::timeout(Duration::from_millis(500), endpoint.close()).await;
            result
        }
        #[cfg(feature = "relay")]
        "relay" => {
            let _relay = ssh_over_iroh::relay(required(options.listen)?, options.allow).await?;
            let _ = tokio::signal::ctrl_c().await;
            Ok(())
        }
        _ => Err(Error::new(USAGE)),
    }
}

fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime starts");
    let result = runtime.block_on(run());
    // tokio reads stdin on a thread nothing can interrupt, and ssh may hold
    // it open after the tunnel ends.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cagents link: {error}");
            ExitCode::from(255)
        }
    }
}
