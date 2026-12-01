// SPDX-License-Identifier: AGPL-3.0-only
//! The home gateway (M1): sits next to the console on the LAN, holds its
//! Remote Play session, and streams it to one client at a time over our own
//! protocol (`gwproto`), at home or through the tailnet.
//!
//! `ps-gateway run` is the daemon. The other subcommands talk to a running
//! one over its control port, as the client app does: they are the command
//! line fallback for pairing and the like (FR-GW-02).

mod config;
mod control;
mod directory;
mod gateway;
mod media;
mod profile;
mod session;
mod source;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use consoles::store::Store;
use gwproto::api::{self, Request, Response};

use crate::config::Settings;
use crate::directory::Directory;
use crate::gateway::{Config, Gateway};

#[derive(Parser)]
#[command(version, about = "Home gateway for PS5 Remote Play over unsteady networks")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the gateway.
    Run(RunArgs),
    /// List the consoles the gateway knows, and their sessions.
    Consoles(Remote),
    /// Pair the gateway with a console (Link Device).
    Register {
        #[command(flatten)]
        remote: Remote,
        /// Console address.
        #[arg(long)]
        host: String,
        /// PSN account ID: base64, or the numeric user ID.
        #[arg(long)]
        account_id: String,
        /// The 8 digits under Settings > System > Remote Play > Link Device.
        #[arg(long)]
        pin: String,
    },
    /// Wake a paired console.
    Wake {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        mac: String,
    },
    /// Forget a pairing.
    Forget {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        mac: String,
    },
    /// End a console's session, kept or streaming.
    End {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        mac: String,
    },
    /// Save the console user's login passcode with the pairing (given when
    /// the console asks); without --pin, forget it.
    LoginPin {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        mac: String,
        /// 4 digits.
        #[arg(long)]
        pin: Option<String>,
    },
}

#[derive(clap::Args)]
struct RunArgs {
    /// Configuration file (key = value lines). Default: /etc/ps-gateway.conf
    /// if there is one.
    #[arg(long, short)]
    config: Option<PathBuf>,
    /// Port for control (TCP) and media (UDP).
    #[arg(long)]
    port: Option<u16>,
    /// Where pairings and the gateway's ID live.
    #[arg(long)]
    data: Option<PathBuf>,
    /// The name clients show.
    #[arg(long)]
    name: Option<String>,
    /// How long a console session is kept after its client goes away.
    #[arg(long)]
    keep_minutes: Option<u64>,
    /// Offer a made-up console (FAKE-PS5) that streams synthetic frames, for
    /// testing without a console.
    #[arg(long)]
    fake_console: bool,
}

#[derive(clap::Args)]
struct Remote {
    /// The gateway's address (host or host:port).
    #[arg(long, default_value = "127.0.0.1")]
    gateway: String,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,chiaki=warn")).init();
    match Cli::parse().command {
        Command::Run(args) => run(args),
        Command::Consoles(remote) => {
            let Response::Consoles { consoles } = call(&remote, Request::Consoles, 5)? else {
                bail!("unexpected answer");
            };
            if consoles.is_empty() {
                println!("no consoles");
            }
            for c in consoles {
                println!(
                    "{}  {:<14} {:<8} {:<16} {}{}",
                    c.mac,
                    c.name,
                    format!("{:?}", c.state).to_lowercase(),
                    c.addr.unwrap_or_else(|| "?".into()),
                    if c.paired { "paired" } else { "not paired" },
                    match c.session {
                        Some(s) if s.attached => format!(", streaming to {} for {} s", s.device_name, s.seconds),
                        Some(s) => format!(", session kept for {} s more", s.kept_left.unwrap_or(0)),
                        None => String::new(),
                    }
                );
            }
            Ok(())
        }
        Command::Register {
            remote,
            host,
            account_id,
            pin,
        } => {
            let answer = call(&remote, Request::Register { addr: host, account_id, pin }, 20)?;
            if let Response::Registered { mac, name } = answer {
                println!("paired with {name} ({mac})");
            }
            Ok(())
        }
        Command::Wake { remote, mac } => {
            if let Response::Woke { ms } = call(&remote, Request::Wake { mac }, 40)? {
                println!("ready after {ms} ms");
            }
            Ok(())
        }
        Command::Forget { remote, mac } => call(&remote, Request::Forget { mac }, 5).map(|_| ()),
        Command::End { remote, mac } => call(&remote, Request::End { mac }, 5).map(|_| ()),
        Command::LoginPin { remote, mac, pin } => call(&remote, Request::LoginPin { mac, pin }, 5).map(|_| ()),
    }
}

fn call(remote: &Remote, req: Request, timeout_secs: u64) -> Result<Response> {
    let addr = api::resolve(&remote.gateway).with_context(|| format!("resolving {}", remote.gateway))?;
    let answer = api::call(addr, &req, Duration::from_secs(timeout_secs))
        .with_context(|| format!("asking the gateway at {addr}"))?;
    if let Response::Error { message, .. } = &answer {
        bail!("{message}");
    }
    Ok(answer)
}

fn run(args: RunArgs) -> Result<()> {
    let default_config = Path::new(config::DEFAULT_PATH);
    let mut settings = match &args.config {
        Some(path) => Settings::load(path)?,
        None if default_config.exists() => Settings::load(default_config)?,
        None => Settings::default(),
    };
    if let Some(p) = args.port {
        settings.port = p;
    }
    if let Some(d) = args.data {
        settings.data = d;
    }
    if let Some(n) = args.name {
        settings.name = n;
    }
    if let Some(k) = args.keep_minutes {
        settings.keep_minutes = k;
    }
    settings.fake_console |= args.fake_console;

    let id = config::gateway_id(&settings.data)?;
    let log = Arc::new(chiaki::Log::new());
    let store = Store::at(settings.data.join("hosts"));
    let directory = Directory::start(store, &log)?;
    let udp = media::bind_udp(settings.port).with_context(|| format!("binding UDP port {}", settings.port))?;
    let tcp = control::bind(settings.port).with_context(|| format!("binding TCP port {}", settings.port))?;
    let media = media::Media::new(udp);
    let gateway = Arc::new(Gateway::new(
        Config {
            name: settings.name.clone(),
            id,
            keep: Duration::from_secs(settings.keep_minutes * 60),
            fake_console: settings.fake_console,
        },
        log,
        directory,
        media.clone(),
    ));
    log::info!(
        "gateway {:?} on port {} (data in {}, sessions kept {} min{})",
        settings.name,
        settings.port,
        settings.data.display(),
        settings.keep_minutes,
        if settings.fake_console { ", with FAKE-PS5" } else { "" }
    );
    std::thread::Builder::new()
        .name("media".into())
        .spawn(move || media.receive())?;
    control::serve(tcp, gateway);
    Ok(())
}
