// SPDX-License-Identifier: AGPL-3.0-only
//! Picking a registered console, checking its state, waking it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chiaki::Log;
use chiaki::discovery::HostState;
use chiaki::sys;
use consoles::store::{self as hosts, Saved};
use consoles::{WakeEvent, discover_one, ipv4_of};

use crate::sigint;

#[derive(clap::Args)]
pub struct ConsoleArgs {
    /// Console address. Default: the address it was registered at.
    #[arg(long)]
    pub host: Option<String>,
    /// Registration to use, by console MAC (see `probe hosts`). Needed only
    /// when several consoles are registered and --host is not given.
    #[arg(long)]
    pub id: Option<String>,
}

pub struct Target {
    pub saved: Saved,
    pub addr: String,
}

/// Registration: by --id; else the only one; else whichever matches the
/// host ID that --host reports in discovery.
pub fn resolve(args: &ConsoleArgs, log: &Arc<Log>) -> Result<Target> {
    let saved = match &args.id {
        Some(id) => hosts::load(id)?,
        None => {
            let mut all = hosts::list()?;
            match all.len() {
                0 => bail!("no consoles registered yet; run `probe regist` first"),
                1 => all.pop().expect("one entry"),
                n => {
                    let host = args.host.as_deref().with_context(|| {
                        format!("{n} consoles are registered; pass --id or --host")
                    })?;
                    let found = discover_one(ipv4_of(host)?, Duration::from_secs(3), log)?
                        .with_context(|| format!("{host} did not answer discovery; pass --id"))?;
                    let id = found
                        .id
                        .context("discovery reply has no host-id; pass --id")?;
                    hosts::load(&id)?
                }
            }
        }
    };
    let addr = match &args.host {
        Some(host) => host.clone(),
        None => saved
            .addr
            .clone()
            .context("no address stored for this console; pass --host")?,
    };
    Ok(Target { saved, addr })
}

/// Wakes the console and waits for it to report ready, printing each step.
/// Returns how long that took; zero if it already was.
pub fn wake(target: &Target, log: &Arc<Log>, wait: Duration) -> Result<Duration> {
    consoles::wake(&target.saved.host, &target.addr, log, wait, |at, event| {
        match event {
            Some(WakeEvent::Sending) => println!(
                "[{:>6} ms] sending wakeup packets to {}",
                at.as_millis(),
                target.addr
            ),
            Some(WakeEvent::State(state)) => {
                println!("[{:>6} ms] console {}", at.as_millis(), state_name(state))
            }
            None => {}
        }
        !sigint::interrupted()
    })
    .map_err(|e| {
        if e.is::<consoles::Canceled>() {
            anyhow::anyhow!("interrupted")
        } else {
            e
        }
    })
}

pub fn state_name(state: HostState) -> &'static str {
    match state {
        HostState::Ready => "ready",
        HostState::Standby => "standby",
        HostState::Unknown => "unknown",
    }
}

pub fn target_name(target: sys::ChiakiTarget) -> &'static str {
    if target >= sys::CHIAKI_TARGET_PS5_UNKNOWN {
        "PS5"
    } else {
        "PS4"
    }
}
