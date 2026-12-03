// SPDX-License-Identifier: AGPL-3.0-only
//! The home gateway (M1): sits next to the console on the LAN, holds its
//! Remote Play session, and streams it to one client at a time over our own
//! protocol (`gwproto`), at home or through the tailnet.
//!
//! `ps-gateway run` is the daemon; http://<gateway>:9420/ is its read-only
//! ops page. The other subcommands talk to a running one over its control
//! port, as the client app does: they are the command line fallback for
//! pairing and the like (FR-GW-02).

mod config;
mod control;
mod directory;
mod events;
mod gateway;
mod http;
mod media;
mod ops;
mod profile;
mod session;
mod source;
mod sysinfo;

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
#[command(
    version,
    about = "Home gateway for PS5 Remote Play over unsteady networks"
)]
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
        /// What to call the console; without it, the name it gives.
        #[arg(long)]
        name: Option<String>,
    },
    /// Hand this computer's pairings (the client's and probe's, under
    /// ~/.config/ps-streaming/hosts) to the gateway, so it needn't pair
    /// again: the same keys then work from both.
    Import {
        #[command(flatten)]
        remote: Remote,
        /// Only this console; otherwise every pairing here.
        #[arg(long)]
        mac: Option<String>,
        /// Overwrite a pairing the gateway has already.
        #[arg(long)]
        replace: bool,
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
    /// Change a paired console's name or note (备注); an empty note
    /// removes it.
    Edit {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        mac: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        note: Option<String>,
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
    events::init_logging();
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
                        Some(s) if s.attached =>
                            format!(", streaming to {} for {} s", s.device_name, s.seconds),
                        Some(s) =>
                            format!(", session kept for {} s more", s.kept_left.unwrap_or(0)),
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
            name,
        } => {
            let answer = call(
                &remote,
                Request::Register {
                    addr: host,
                    account_id,
                    pin,
                    name,
                },
                20,
            )?;
            if let Response::Registered { mac, name } = answer {
                println!("paired with {name} ({mac})");
            }
            Ok(())
        }
        Command::Import {
            remote,
            mac,
            replace,
        } => import(&remote, mac.as_deref(), replace),
        Command::Wake { remote, mac } => {
            if let Response::Woke { ms } = call(&remote, Request::Wake { mac }, 40)? {
                println!("ready after {ms} ms");
            }
            Ok(())
        }
        Command::Forget { remote, mac } => call(&remote, Request::Forget { mac }, 5).map(|_| ()),
        Command::Edit {
            remote,
            mac,
            name,
            note,
        } => call(&remote, Request::Edit { mac, name, note }, 5).map(|_| ()),
        Command::End { remote, mac } => call(&remote, Request::End { mac }, 5).map(|_| ()),
        Command::LoginPin { remote, mac, pin } => {
            call(&remote, Request::LoginPin { mac, pin }, 5).map(|_| ())
        }
    }
}

fn call(remote: &Remote, req: Request, timeout_secs: u64) -> Result<Response> {
    let addr =
        api::resolve(&remote.gateway).with_context(|| format!("resolving {}", remote.gateway))?;
    let answer = api::call(addr, &req, Duration::from_secs(timeout_secs))
        .with_context(|| format!("asking the gateway at {addr}"))?;
    if let Response::Error { message, .. } = &answer {
        bail!("{message}");
    }
    Ok(answer)
}

fn import(remote: &Remote, mac: Option<&str>, replace: bool) -> Result<()> {
    let saved = match mac {
        Some(mac) => vec![consoles::store::load(mac)?],
        None => consoles::store::list()?,
    };
    if saved.is_empty() {
        bail!("no pairings in {}", consoles::store::dir()?.display());
    }
    let mut failed = 0;
    for s in &saved {
        let (name, mac) = (&s.host.server_nickname, s.host.mac_hex());
        let req = Request::Import {
            pairing: s.to_wire(),
            replace,
        };
        match call(remote, req, 5) {
            Ok(_) => println!("{name} ({mac}): the gateway has it now"),
            Err(e) => {
                failed += 1;
                let hint = if e.to_string().contains("already paired") {
                    " (--replace overwrites it)"
                } else {
                    ""
                };
                eprintln!("{name} ({mac}): {e:#}{hint}");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {} not handed over", saved.len());
    }
    Ok(())
}

fn run(args: RunArgs) -> Result<()> {
    let default_config = Path::new(config::DEFAULT_PATH);
    let config_path = match &args.config {
        Some(path) => Some(path.clone()),
        None if default_config.exists() => Some(default_config.to_owned()),
        None => None,
    };
    let mut settings = match &config_path {
        Some(path) => Settings::load(path)?,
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
    let udp = media::bind_udp(settings.port)
        .with_context(|| format!("binding UDP port {}", settings.port))?;
    let tcp = control::bind(settings.port)
        .with_context(|| format!("binding TCP port {}", settings.port))?;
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
        ops::Ops::new(settings.data.clone(), config_path, settings.port),
    ));
    log::info!(
        "gateway {:?} on port {} (data in {}, sessions kept {} min{})",
        settings.name,
        settings.port,
        settings.data.display(),
        settings.keep_minutes,
        if settings.fake_console {
            ", with FAKE-PS5"
        } else {
            ""
        }
    );
    let paired = gateway.directory.store.list().map_or(0, |l| l.len());
    events::info(
        None,
        format!(
            "网关 {} 启动，{paired} 台已配对，数据目录 {}",
            env!("CARGO_PKG_VERSION"),
            settings.data.display()
        ),
    );
    std::thread::Builder::new()
        .name("media".into())
        .spawn(move || media.receive())?;
    ops::start(&gateway)?;
    control::serve(tcp, gateway);
    Ok(())
}
