// SPDX-License-Identifier: AGPL-3.0-only
//! M0 research probes against a real console (see docs/m0.md).

mod netif;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chiaki::discovery::{DiscoveryOptions, DiscoveryService, Host, HostState};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "M0 research probes against a PlayStation console")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Find consoles on the local network.
    Discover(DiscoverArgs),
}

#[derive(clap::Args)]
struct DiscoverArgs {
    /// How long to listen, in seconds.
    #[arg(long, default_value_t = 3.0)]
    timeout: f64,
    /// Ping this address instead of broadcasting.
    #[arg(long, conflicts_with = "broadcast")]
    host: Option<Ipv4Addr>,
    /// Directed broadcast address to ping (repeatable). Defaults to the
    /// broadcast address of every LAN interface.
    #[arg(long)]
    broadcast: Vec<Ipv4Addr>,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    match Cli::parse().command {
        Command::Discover(args) => discover(args),
    }
}

fn discover(args: DiscoverArgs) -> Result<()> {
    let timeout = Duration::try_from_secs_f64(args.timeout).context("invalid --timeout")?;
    let mut options = DiscoveryOptions {
        target: args.host,
        ..Default::default()
    };
    if args.host.is_none() {
        options.broadcast_addrs = if args.broadcast.is_empty() {
            let interfaces = netif::broadcast_interfaces().context("listing network interfaces")?;
            for i in &interfaces {
                log::info!(
                    "interface {}: {} → broadcast {}",
                    i.name,
                    i.addr,
                    i.broadcast
                );
            }
            interfaces.into_iter().map(|i| i.broadcast).collect()
        } else {
            args.broadcast
        };
        options.broadcast_addrs.sort();
        options.broadcast_addrs.dedup();
    }
    match options.target {
        Some(host) => log::info!("pinging {host} for {timeout:?}"),
        None => log::info!(
            "broadcasting to 255.255.255.255 and {:?} for {timeout:?}",
            options.broadcast_addrs
        ),
    }

    let (tx, rx) = mpsc::channel::<Vec<Host>>();
    let log = Arc::new(chiaki::Log::new());
    let service = DiscoveryService::start(&options, log, move |hosts| {
        let _ = tx.send(hosts.to_vec());
    })
    .context("starting discovery")?;

    let start = Instant::now();
    let mut hosts: Vec<Host> = Vec::new();
    loop {
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(update) => {
                for host in &update {
                    let previous = hosts.iter().find(|h| h.id == host.id);
                    if previous.is_none_or(|p| p.state != host.state) {
                        println!("[{:>5} ms] {}", start.elapsed().as_millis(), one_line(host));
                    }
                }
                hosts = update;
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(service);

    if hosts.is_empty() {
        bail!("no console answered within {timeout:?}");
    }
    for host in &hosts {
        println!();
        print_details(host);
    }
    Ok(())
}

fn one_line(host: &Host) -> String {
    format!(
        "{} {:?} {} at {}",
        host.host_type.as_deref().unwrap_or("?"),
        host.name.as_deref().unwrap_or("?"),
        state_name(host.state),
        host.addr.as_deref().unwrap_or("?"),
    )
}

fn print_details(host: &Host) {
    let field = |name: &str, value: &Option<String>| {
        println!("  {name:<18} {}", value.as_deref().unwrap_or("-"));
    };
    println!("{}", one_line(host));
    println!("  {:<18} {}", "ps5", host.ps5);
    println!("  {:<18} {}", "request port", host.request_port);
    field("host id", &host.id);
    field("system version", &host.system_version);
    field("discovery proto", &host.discovery_protocol_version);
    field("running app", &host.running_app_name);
    field("running title id", &host.running_app_title_id);
}

fn state_name(state: HostState) -> &'static str {
    match state {
        HostState::Ready => "ready",
        HostState::Standby => "standby",
        HostState::Unknown => "unknown",
    }
}
