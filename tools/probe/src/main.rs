// SPDX-License-Identifier: AGPL-3.0-only
//! M0 research probes against a real console (see docs/m0.md).

mod console;
mod gwstream;
mod m0;
mod sigint;
mod stream;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chiaki::discovery::{DiscoveryOptions, DiscoveryService, Host};
use chiaki::regist::{self, RegistRequest};
use clap::{Parser, Subcommand};
use consoles::{netif, parse_account_id, parse_pin, store as hosts};

use crate::console::{ConsoleArgs, state_name, target_name};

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
    /// Sign in to PSN in a browser and print the account ID `regist` needs.
    PsnLogin,
    /// Register ("Link Device") with a console and store its keys.
    Regist(RegistArgs),
    /// List registered consoles.
    Hosts,
    /// Wake a registered console from rest mode.
    Wakeup(WakeupArgs),
    /// Stream for a while and report frame timing and loss.
    Stream(stream::StreamArgs),
    /// Stream through the gateway, as a client would, and report what the
    /// protocol had to repair.
    GwStream(gwstream::GwStreamArgs),
    /// The M0 experiments that need a real console (docs/m0.md, items 2–6).
    #[command(subcommand)]
    M0(m0::M0),
}

#[derive(clap::Args)]
struct RegistArgs {
    /// Console address.
    #[arg(long)]
    host: String,
    /// PSN account ID: base64 as chiaki-ng shows it (12 characters ending
    /// in '='), or the numeric user ID it encodes.
    #[arg(long)]
    account_id: String,
    /// The 8-digit PIN shown under Settings > System > Remote Play > Link
    /// Device.
    #[arg(long)]
    pin: String,
    /// Seconds to wait for the console.
    #[arg(long, default_value_t = 10.0)]
    timeout: f64,
}

#[derive(clap::Args)]
struct WakeupArgs {
    #[command(flatten)]
    console: ConsoleArgs,
    /// Seconds to wait for the console to report ready.
    #[arg(long, default_value_t = 30.0)]
    wait: f64,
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
    let logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).build();
    log::set_max_level(logger.filter());
    log::set_boxed_logger(Box::new(m0::capture::Logger(logger))).expect("the only logger");
    match Cli::parse().command {
        Command::Discover(args) => discover(args),
        Command::PsnLogin => psn_login(),
        Command::Regist(args) => register(args),
        Command::Hosts => list_hosts(),
        Command::Wakeup(args) => wakeup(args),
        Command::Stream(args) => stream::run(args),
        Command::GwStream(args) => gwstream::run(args),
        Command::M0(m0) => m0::run(m0),
    }
}

fn psn_login() -> Result<()> {
    println!(
        "Open this in a browser and sign in:\n\n{}\n",
        psn::login_url()
    );
    println!(
        "When the page says \"redirect\", copy the whole address from the address bar\n\
         ({}?code=...) and paste it here:",
        psn::REDIRECT
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let code = psn::code_from_redirect(&line)?;
    let account = psn::account(&code)?;
    if let Some(name) = &account.online_id {
        println!("\nPSN name:   {name}");
    }
    println!("user ID:    {}", account.user_id);
    println!(
        "account ID: {}  (pass it as --account-id)",
        account.id_base64()
    );
    Ok(())
}

fn register(args: RegistArgs) -> Result<()> {
    let pin = parse_pin(&args.pin).context("--pin must be the 8 digits the console shows")?;
    let psn_account_id = parse_account_id(&args.account_id)
        .context("--account-id must be the base64 PSN account ID or the numeric user ID")?;
    let timeout = Duration::try_from_secs_f64(args.timeout).context("invalid --timeout")?;
    let request = RegistRequest {
        host: args.host.clone(),
        ps5: true,
        psn_account_id,
        pin,
    };
    println!("registering with {} ...", args.host);
    let host = regist::register(&request, Arc::new(chiaki::Log::new()), timeout)?;
    let path = hosts::save(&host, &args.host)?;
    println!(
        "registered {} {:?} ({}); keys saved to {}",
        target_name(host.target),
        host.server_nickname,
        host.mac_hex(),
        path.display()
    );
    Ok(())
}

fn list_hosts() -> Result<()> {
    let saved = hosts::list()?;
    if saved.is_empty() {
        println!("no consoles registered in {}", hosts::dir()?.display());
        return Ok(());
    }
    for s in &saved {
        println!(
            "{}  {} {:?}  at {}  ({})",
            s.host.mac_hex(),
            target_name(s.host.target),
            s.host.server_nickname,
            s.addr.as_deref().unwrap_or("?"),
            s.path.display()
        );
    }
    Ok(())
}

fn wakeup(args: WakeupArgs) -> Result<()> {
    let wait = Duration::try_from_secs_f64(args.wait).context("invalid --wait")?;
    let log = Arc::new(chiaki::Log::new());
    let target = console::resolve(&args.console, &log)?;
    sigint::install();
    let took = console::wake(&target, &log, wait)?;
    if took.is_zero() {
        println!("already awake");
    } else {
        println!("ready after {} ms", took.as_millis());
    }
    Ok(())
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
