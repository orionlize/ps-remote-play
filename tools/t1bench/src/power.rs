// SPDX-License-Identifier: AGPL-3.0-only
//! Power readings from sysfs: hwmon power sensors (the Apple SMC on Asahi
//! Linux, amdgpu, ...), battery discharge, and RAPL energy counters where they
//! are readable (usually root only).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub struct Channel {
    pub name: String,
    kind: Kind,
}

enum Kind {
    /// Instantaneous power in microwatts.
    Power(PathBuf),
    /// Battery `power_now`, microwatts, negative or positive while
    /// discharging depending on the driver.
    Battery(PathBuf),
    /// Cumulative energy in microjoules, wrapping at `range`.
    Energy { path: PathBuf, range: u64 },
}

fn read_text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

fn read_number(path: &Path) -> Option<f64> {
    read_text(path)?.parse().ok()
}

/// Every power sensor this machine exposes to the current user.
fn dirs(root: &str) -> Vec<PathBuf> {
    let mut v: Vec<_> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

pub fn channels() -> Vec<Channel> {
    let mut found = Vec::new();
    for hwmon in dirs("/sys/class/hwmon") {
        let chip = read_text(&hwmon.join("name")).unwrap_or_else(|| "hwmon".into());
        let mut inputs: Vec<_> = fs::read_dir(&hwmon)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let stem = name
                    .strip_suffix("_input")
                    .or_else(|| name.strip_suffix("_average"))?;
                stem.strip_prefix("power")
                    .filter(|n| n.parse::<u32>().is_ok())?;
                Some((stem.to_owned(), e.path()))
            })
            .collect();
        inputs.sort();
        inputs.dedup_by(|a, b| a.0 == b.0);
        for (stem, path) in inputs {
            if read_number(&path).is_none() {
                continue;
            }
            let label = read_text(&hwmon.join(format!("{stem}_label"))).unwrap_or(stem);
            found.push(Channel {
                name: format!("{chip}: {label}"),
                kind: Kind::Power(path),
            });
        }
    }
    for supply in dirs("/sys/class/power_supply") {
        if read_text(&supply.join("type")).as_deref() != Some("Battery") {
            continue;
        }
        let path = supply.join("power_now");
        if read_number(&path).is_some() {
            let name = supply
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            found.push(Channel {
                name: format!("{name}: discharge"),
                kind: Kind::Battery(path),
            });
        }
    }
    for zone in dirs("/sys/class/powercap") {
        let path = zone.join("energy_uj");
        let (Some(_), Some(range)) = (
            read_number(&path),
            read_number(&zone.join("max_energy_range_uj")),
        ) else {
            continue;
        };
        let name = read_text(&zone.join("name")).unwrap_or_else(|| "rapl".into());
        found.push(Channel {
            name: format!("rapl: {name}"),
            kind: Kind::Energy {
                path,
                range: range as u64,
            },
        });
    }
    found
}

/// Whether the battery is discharging, i.e. readings include everything the
/// machine draws. `None` if there is no battery.
pub fn on_battery() -> Option<bool> {
    let mut any = None;
    for e in fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
    {
        let p = e.path();
        if read_text(&p.join("type")).as_deref() == Some("Battery") {
            let discharging = read_text(&p.join("status")).as_deref() == Some("Discharging");
            any = Some(any.unwrap_or(false) || discharging);
        }
    }
    any
}

impl Channel {
    /// Watts now (for energy counters: microjoules so far).
    fn sample(&self) -> Option<f64> {
        match &self.kind {
            Kind::Power(p) => Some(read_number(p)? / 1e6),
            Kind::Battery(p) => Some(read_number(p)?.abs() / 1e6),
            Kind::Energy { path, .. } => read_number(path),
        }
    }

    pub fn now(&self) -> Option<f64> {
        match self.kind {
            Kind::Energy { .. } => None,
            _ => self.sample(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Reading {
    pub name: String,
    /// Mean watts over the run; `None` if the channel could not be read.
    pub mean: Option<f64>,
}

/// Samples every channel on its own thread until finished.
pub struct Sampler {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<Vec<Reading>>,
}

impl Sampler {
    pub fn start(channels: Arc<Vec<Channel>>, interval: Duration) -> Sampler {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = thread::spawn(move || {
            let start = Instant::now();
            let first: Vec<_> = channels.iter().map(Channel::sample).collect();
            let mut sums = vec![0.0; channels.len()];
            let mut counts = vec![0usize; channels.len()];
            let mut last = first.clone();
            let mut next = start;
            while !flag.load(Ordering::Relaxed) {
                next += interval;
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    thread::sleep(wait);
                }
                for (i, c) in channels.iter().enumerate() {
                    if let Some(v) = c.sample() {
                        last[i] = Some(v);
                        sums[i] += v;
                        counts[i] += 1;
                    }
                }
            }
            let seconds = start.elapsed().as_secs_f64();
            channels
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let mean = match c.kind {
                        Kind::Energy { range, .. } => match (first[i], last[i]) {
                            (Some(a), Some(b)) if seconds > 0.0 => {
                                let used = if b >= a { b - a } else { b + range as f64 - a };
                                Some(used / 1e6 / seconds)
                            }
                            _ => None,
                        },
                        _ => (counts[i] > 0).then(|| sums[i] / counts[i] as f64),
                    };
                    Reading {
                        name: c.name.clone(),
                        mean,
                    }
                })
                .collect()
        });
        Sampler { stop, handle }
    }

    pub fn finish(self) -> Vec<Reading> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().expect("power sampler panicked")
    }
}

/// Samples for `duration` while doing nothing.
pub fn measure_idle(
    channels: &Arc<Vec<Channel>>,
    duration: Duration,
    interval: Duration,
) -> Vec<Reading> {
    let sampler = Sampler::start(channels.clone(), interval);
    thread::sleep(duration);
    sampler.finish()
}
