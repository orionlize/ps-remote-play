// SPDX-License-Identifier: AGPL-3.0-only
//! How busy the machine is, for the HUD: CPU over the whole machine and
//! this app's share of it, memory in use and this app's. From /proc.

/// What [`Usage::sample`] found; None where /proc didn't say.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Of all the machine's CPU time since the last sample, percent busy.
    pub cpu: Option<f32>,
    /// Of the same, percent spent by this app.
    pub app_cpu: Option<f32>,
    /// Memory in use (total less available), and installed, in MB.
    pub mem_used_mb: Option<f32>,
    pub mem_total_mb: Option<f32>,
    /// This app's resident memory, in MB.
    pub app_mem_mb: Option<f32>,
}

#[derive(Default)]
pub struct Usage {
    /// Jiffies at the last sample: all, idle, this app's.
    last: Option<(u64, u64, u64)>,
}

impl Usage {
    /// Since the last call; the first has no CPU figures.
    pub fn sample(&mut self) -> Sample {
        let mut s = Sample::default();
        let cpu = std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|t| machine_jiffies(&t));
        let app = std::fs::read_to_string("/proc/self/stat")
            .ok()
            .and_then(|t| app_jiffies(&t));
        if let (Some((all, idle)), Some(app)) = (cpu, app) {
            if let Some((all0, idle0, app0)) = self.last {
                let d = all.saturating_sub(all0);
                if d > 0 {
                    let busy = d.saturating_sub(idle.saturating_sub(idle0));
                    s.cpu = Some(busy as f32 * 100.0 / d as f32);
                    s.app_cpu =
                        Some((app.saturating_sub(app0) as f32 * 100.0 / d as f32).min(100.0));
                }
            }
            self.last = Some((all, idle, app));
        }
        if let Some((total, avail)) = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|t| meminfo(&t))
        {
            s.mem_total_mb = Some(total as f32 / 1024.0);
            s.mem_used_mb = Some(total.saturating_sub(avail) as f32 / 1024.0);
        }
        if let Some(pages) = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|t| t.split_whitespace().nth(1)?.parse::<u64>().ok())
        {
            // SAFETY: sysconf has no preconditions.
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
            s.app_mem_mb = Some((pages * page) as f32 / (1024.0 * 1024.0));
        }
        s
    }
}

/// /proc/stat's "cpu" line: all jiffies, and the idle ones (idle, iowait).
fn machine_jiffies(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|n| n.parse().ok())
        .collect();
    if v.len() < 5 {
        return None;
    }
    // guest and guest_nice (9, 10) are counted in user and nice already.
    let all = v.iter().take(8).sum();
    Some((all, v[3] + v[4]))
}

/// /proc/self/stat: utime + stime, fields 14 and 15, after the name in
/// parentheses (which may hold spaces).
fn app_jiffies(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // rest starts at field 3 (state).
    Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
}

/// MemTotal and MemAvailable, in kB.
fn meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        text.lines()
            .find(|l| l.starts_with(name))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_proc() {
        let stat = "cpu  100 5 50 800 20 3 2 0 0 0\ncpu0 1 2 3 4 5 6 7 8 9 10\n";
        assert_eq!(machine_jiffies(stat), Some((980, 820)));
        let me = "4242 (ps stream (x)) S 1 2 3 4 5 6 7 8 9 10 31 17 0 0 20 0";
        assert_eq!(app_jiffies(me), Some(48));
        let mem = "MemTotal:       16000000 kB\nMemFree:  1 kB\nMemAvailable:   10000000 kB\n";
        assert_eq!(meminfo(mem), Some((16_000_000, 10_000_000)));
    }

    #[test]
    fn the_second_sample_has_cpu() {
        let mut u = Usage::default();
        let first = u.sample();
        assert_eq!(first.cpu, None);
        assert!(first.mem_total_mb.unwrap() > 100.0);
        assert!(first.app_mem_mb.unwrap() > 0.5);
        // Some work, so time passes in jiffies.
        let mut x = 0u64;
        for i in 0..200_000_000u64 {
            x = x.wrapping_mul(31).wrapping_add(i);
        }
        std::hint::black_box(x);
        let second = u.sample();
        let cpu = second.cpu.expect("cpu");
        assert!((0.0..=100.0).contains(&cpu), "{cpu}");
        assert!(second.app_cpu.is_some());
    }
}
