// SPDX-License-Identifier: AGPL-3.0-only
//! M0 benchmark for T1 (docs/m0.md section 8): rebuilds frames of real clips
//! and scores them against the originals, times every stage on the GPU, and
//! measures power at a real-time rate.
//!
//! Clips come in as YUV4MPEG2, typically piped from FFmpeg:
//! `ffmpeg -i clip.mp4 -f yuv4mpegpipe -pix_fmt yuv420p - | t1bench eval -`

mod metrics;
mod power;
mod y4m;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use interp::{Frame, Gpu, Params, SynthStats, T1, UploadStats};

use metrics::{Rect, Score};
use power::Reading;

#[derive(Parser)]
#[command(
    version,
    about = "M0 benchmark for T1 frame interpolation: quality, GPU time and power"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Shows the Vulkan device, the default parameters and the power sensors.
    Info,
    /// Rebuilds frames of a clip with T1 and scores them against the real ones.
    Eval(EvalArgs),
    /// Scores a clip against a reference clip frame by frame (e.g. the
    /// output of FFmpeg's minterpolate).
    Score(ScoreArgs),
    /// Measures power while T1 runs at a real-time rate.
    Power(PowerArgs),
}

/// Overrides of T1's parameters (see interp::Params for what they do).
#[derive(Args, Debug)]
struct TuneArgs {
    #[arg(long)]
    levels: Option<u32>,
    #[arg(long)]
    me_finest: Option<u32>,
    #[arg(long)]
    search: Option<i32>,
    #[arg(long)]
    lambda: Option<f32>,
    #[arg(long)]
    temporal_lambda: Option<f32>,
    #[arg(long)]
    zero_bias: Option<f32>,
    #[arg(long)]
    steps: Option<i32>,
    #[arg(long)]
    subpel: Option<u32>,
    #[arg(long)]
    no_sparse: bool,
    #[arg(long)]
    no_temporal: bool,
    #[arg(long)]
    sigma: Option<f32>,
    #[arg(long)]
    zero_prior: Option<f32>,
    #[arg(long)]
    smooth_prior: Option<f32>,
    #[arg(long)]
    static_limit: Option<f32>,
    #[arg(long)]
    static_texture: Option<f32>,
    #[arg(long)]
    cut_mean: Option<f32>,
    #[arg(long)]
    cut_hist: Option<f32>,
    #[arg(long)]
    cut_hist_cost: Option<f32>,
    #[arg(long)]
    cut_hist_spike: Option<f32>,
    #[arg(long)]
    cut_spike: Option<f32>,
    #[arg(long)]
    cut_spike_min: Option<f32>,
    #[arg(long)]
    cut_bad_cost: Option<f32>,
    #[arg(long)]
    cut_bad_fraction: Option<f32>,
}

impl TuneArgs {
    fn params(&self) -> Params {
        let d = Params::default();
        Params {
            levels: self.levels.unwrap_or(d.levels),
            me_finest: self.me_finest.unwrap_or(d.me_finest),
            search: self.search.unwrap_or(d.search),
            lambda: self.lambda.unwrap_or(d.lambda),
            temporal_lambda: self.temporal_lambda.unwrap_or(d.temporal_lambda),
            zero_bias: self.zero_bias.unwrap_or(d.zero_bias),
            steps: self.steps.unwrap_or(d.steps),
            subpel: self.subpel.unwrap_or(d.subpel),
            sparse: d.sparse && !self.no_sparse,
            temporal: d.temporal && !self.no_temporal,
            sigma: self.sigma.unwrap_or(d.sigma),
            zero_prior: self.zero_prior.unwrap_or(d.zero_prior),
            smooth_prior: self.smooth_prior.unwrap_or(d.smooth_prior),
            static_limit: self.static_limit.unwrap_or(d.static_limit),
            static_texture: self.static_texture.unwrap_or(d.static_texture),
            cut_mean: self.cut_mean.unwrap_or(d.cut_mean),
            cut_hist: self.cut_hist.unwrap_or(d.cut_hist),
            cut_hist_cost: self.cut_hist_cost.unwrap_or(d.cut_hist_cost),
            cut_hist_spike: self.cut_hist_spike.unwrap_or(d.cut_hist_spike),
            cut_spike: self.cut_spike.unwrap_or(d.cut_spike),
            cut_spike_min: self.cut_spike_min.unwrap_or(d.cut_spike_min),
            cut_bad_cost: self.cut_bad_cost.unwrap_or(d.cut_bad_cost),
            cut_bad_fraction: self.cut_bad_fraction.unwrap_or(d.cut_bad_fraction),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// Frame-rate doubling: drop every odd frame, rebuild it from its two
    /// neighbours (t = 0.5).
    Interp,
    /// Loss concealment: predict the frame(s) after the last one received
    /// from the two before (t = 2, or 3 with --ahead 2).
    Extrap,
    /// Low-latency doubling: drop every odd frame, predict it from the two
    /// received frames before it (t = 1.5), so no received frame waits.
    Lowlat,
}

#[derive(Args)]
struct EvalArgs {
    /// YUV4MPEG2 clip, 8-bit 4:2:0; "-" reads standard input.
    input: PathBuf,
    #[arg(long, value_enum, default_value_t = Mode::Interp)]
    mode: Mode,
    /// Extrapolation: how many frames past the last received one to predict.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=2))]
    ahead: u32,
    /// Lowlat: how far past the last received frame to predict, in received
    /// frame intervals (1.5 is the true time; less damps wrong motion).
    #[arg(long, default_value_t = 1.5)]
    lowlat_t: f32,
    /// Read at most this many input frames.
    #[arg(long)]
    frames: Option<usize>,
    /// Writes what the viewer would see (YUV4MPEG2): originals with rebuilt
    /// frames in between, or only the predicted frames for extrap.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Per-frame results as CSV.
    #[arg(long)]
    csv: Option<PathBuf>,
    /// Also report luma PSNR inside this rectangle, X:Y:W:H (e.g. a HUD).
    #[arg(long)]
    roi: Option<Rect>,
    /// Print the motion field used for this rebuilt frame (input index),
    /// limited to --roi if given.
    #[arg(long)]
    dump_field: Option<usize>,
    #[command(flatten)]
    tune: TuneArgs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Which {
    All,
    Odd,
    Even,
}

#[derive(Args)]
struct ScoreArgs {
    /// Ground truth (YUV4MPEG2).
    reference: PathBuf,
    /// Clip to score (YUV4MPEG2, same size).
    test: PathBuf,
    /// Which reference frames to score, by index.
    #[arg(long, value_enum, default_value_t = Which::All)]
    frames: Which,
    /// Test frame i is compared with reference frame i + offset.
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    offset: i64,
    /// Score at most this many frames.
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    csv: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Work {
    /// Nothing: measures whatever else is running (or idle).
    None,
    /// Copy each frame to the GPU, as any client must to show it.
    Upload,
    /// Copy and build the pyramid: what being ready to extrapolate costs.
    Pyramid,
    /// Copy, pyramid and one interpolated frame per source frame (doubling).
    Interp,
}

#[derive(Args)]
struct PowerArgs {
    /// YUV4MPEG2 clip to take frames from; "-" reads standard input.
    /// Not needed with --work none.
    #[arg(long)]
    input: Option<PathBuf>,
    /// Frames held in memory and cycled through.
    #[arg(long, default_value_t = 32)]
    frames: usize,
    #[arg(long, value_enum, default_value_t = Work::Interp)]
    work: Work,
    /// Source frames per second: 30 doubles to 60 Hz, 60 to 120 Hz.
    #[arg(long, default_value_t = 30.0)]
    rate: f64,
    /// Length of each work period (with --work none, of the measurement),
    /// seconds.
    #[arg(long, default_value_t = 60)]
    seconds: u64,
    /// Length of each idle period, seconds.
    #[arg(long, default_value_t = 20)]
    idle: u64,
    /// Work periods, each between two idle ones. Each is compared with the
    /// mean of its neighbours, so slow drift in what the rest of the machine
    /// draws cancels out; with more than one the spread is shown too.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=100))]
    cycles: u32,
    #[command(flatten)]
    tune: TuneArgs,
}

/// GPU timings of the first calls include pipeline warm-up; left out.
const WARMUP: usize = 3;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
/// Power takes a moment to settle after work starts or stops: the first this
/// much of every period is not sampled.
const SETTLE: Duration = Duration::from_secs(2);

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    match Cli::parse().command {
        Command::Info => info(),
        Command::Eval(args) => eval(&args),
        Command::Score(args) => score(&args),
        Command::Power(args) => power(&args),
    }
}

fn info() -> Result<()> {
    match Gpu::new() {
        Ok(gpu) => {
            println!("device:     {} ({:?})", gpu.name, gpu.device_type);
            println!("driver:     {}", gpu.driver);
            println!("subgroup:   {}", gpu.subgroup_size);
            println!(
                "timestamps: {}",
                if gpu.has_timestamps() {
                    "yes"
                } else {
                    "no (stage times read 0)"
                }
            );
        }
        Err(e) => println!("device:     none ({e:#})"),
    }
    println!("defaults:   {:?}", Params::default());
    let channels = power::channels();
    if channels.is_empty() {
        println!("power:      no readable sensors");
    }
    for c in &channels {
        match c.now() {
            Some(w) => println!("power:      {} = {w:.2} W", c.name),
            None => println!("power:      {} (energy counter)", c.name),
        }
    }
    match power::on_battery() {
        Some(true) => println!("supply:     battery (readings cover the whole machine)"),
        Some(false) => println!("supply:     AC (battery readings are not system power)"),
        None => println!("supply:     no battery"),
    }
    Ok(())
}

/// Reads input frames up to a limit.
struct Source {
    reader: y4m::Reader,
    limit: usize,
    read: usize,
}

impl Source {
    fn next(&mut self) -> Result<Option<Frame>> {
        if self.read >= self.limit {
            return Ok(None);
        }
        let frame = self.reader.read()?;
        self.read += usize::from(frame.is_some());
        Ok(frame)
    }
}

struct Row {
    /// Input index of the rebuilt frame.
    frame: usize,
    t1: Score,
    /// Showing the last frame received again.
    repeat: Score,
    /// Averaging the two neighbours (interpolation only).
    blend: Option<Score>,
    upload: UploadStats,
    synth: SynthStats,
    /// Luma PSNR inside --roi: T1, repeat, blend.
    roi: Option<[f64; 3]>,
}

fn blend(a: &Frame, b: &Frame) -> Frame {
    let mut out = Frame::new(a.width, a.height);
    for ((o, &x), &y) in out.data.iter_mut().zip(&a.data).zip(&b.data) {
        *o = ((u16::from(x) + u16::from(y)).div_ceil(2)) as u8;
    }
    out
}

fn eval(args: &EvalArgs) -> Result<()> {
    let reader = y4m::Reader::open(&args.input)?;
    let (width, height, rate, fps) = (reader.width, reader.height, reader.rate, reader.fps());
    if let Some(r) = args.roi {
        ensure!(
            r.x + r.w <= width && r.y + r.h <= height,
            "--roi {r:?} is outside the {width}x{height} picture"
        );
    }
    let roi = |out: &Frame, repeat: &Frame, blend: Option<&Frame>, truth: &Frame| {
        args.roi.map(|r| {
            [
                metrics::psnr_rect(out, truth, r),
                metrics::psnr_rect(repeat, truth, r),
                blend.map_or(f64::NAN, |b| metrics::psnr_rect(b, truth, r)),
            ]
        })
    };
    let mut src = Source {
        reader,
        limit: args.frames.unwrap_or(usize::MAX),
        read: 0,
    };
    let gpu = Gpu::new()?;
    let params = args.tune.params();
    let mut t1 = T1::new(gpu.clone(), width, height, 2, params)?;
    let mut writer = args
        .out
        .as_deref()
        .map(|p| y4m::Writer::create(p, width, height, rate))
        .transpose()?;
    let mut out = Frame::new(width, height);
    let mut rows = Vec::new();
    let started = Instant::now();
    let progress = |rows: &Vec<Row>| {
        if rows.len() % 60 == 0 {
            eprintln!("{} frames rebuilt", rows.len());
        }
    };

    match args.mode {
        Mode::Interp => {
            let first = src.next()?.context("the clip has no frames")?;
            t1.upload(0, &first)?;
            if let Some(w) = &mut writer {
                w.write(&first)?;
            }
            let (mut a, mut a_slot) = (first, 0);
            loop {
                let Some(truth) = src.next()? else { break };
                let Some(b) = src.next()? else { break };
                let b_slot = 1 - a_slot;
                let upload = t1.upload(b_slot, &b)?;
                let synth = t1.synthesize(a_slot, b_slot, 0.5, Some(&mut out))?;
                if args.dump_field == Some(src.read - 2) {
                    dump_field(&mut t1, args.roi, width, height)?;
                }
                let mixed = blend(&a, &b);
                rows.push(Row {
                    frame: src.read - 2,
                    t1: metrics::score(&out, &truth),
                    repeat: metrics::score(&a, &truth),
                    blend: Some(metrics::score(&mixed, &truth)),
                    upload,
                    synth,
                    roi: roi(&out, &a, Some(&mixed), &truth),
                });
                if let Some(w) = &mut writer {
                    w.write(&out)?;
                    w.write(&b)?;
                }
                progress(&rows);
                (a, a_slot) = (b, b_slot);
            }
        }
        Mode::Lowlat => {
            // Received: even frames. Odd frame 2k+1 is predicted from 2k-2, 2k.
            let f0 = src.next()?.context("the clip has no frames")?;
            t1.upload(0, &f0)?;
            // Frame 1: nothing to predict from yet, so frame 0 is shown again.
            src.next()?;
            if let Some(w) = &mut writer {
                w.write(&f0)?;
                w.write(&f0)?;
            }
            let f2 = src.next()?.context("the clip is too short")?;
            let mut upload = t1.upload(1, &f2)?;
            if let Some(w) = &mut writer {
                w.write(&f2)?;
            }
            let (mut sa, mut sb) = (0, 1);
            let mut last = f2;
            loop {
                let Some(truth) = src.next()? else { break };
                let synth = t1.synthesize(sa, sb, args.lowlat_t, Some(&mut out))?;
                rows.push(Row {
                    frame: src.read - 1,
                    t1: metrics::score(&out, &truth),
                    repeat: metrics::score(&last, &truth),
                    blend: None,
                    upload,
                    synth,
                    roi: roi(&out, &last, None, &truth),
                });
                if let Some(w) = &mut writer {
                    w.write(&out)?;
                }
                progress(&rows);
                let Some(next) = src.next()? else { break };
                upload = t1.upload(sa, &next)?;
                std::mem::swap(&mut sa, &mut sb);
                if let Some(w) = &mut writer {
                    w.write(&next)?;
                }
                last = next;
            }
        }
        Mode::Extrap => {
            let ahead = args.ahead as usize;
            let t = 1.0 + ahead as f32;
            // Frames k-1, k, ..., k+ahead; k-1 and k are in slots sa and sb.
            let mut queue = VecDeque::new();
            for _ in 0..2 {
                queue.push_back(src.next()?.context("the clip needs at least two frames")?);
            }
            t1.upload(0, &queue[0])?;
            let mut upload = t1.upload(1, &queue[1])?;
            let (mut sa, mut sb) = (0, 1);
            let mut base = 0;
            'frames: loop {
                while queue.len() < 2 + ahead {
                    match src.next()? {
                        Some(f) => queue.push_back(f),
                        None => break 'frames,
                    }
                }
                let truth = &queue[1 + ahead];
                let synth = t1.synthesize(sa, sb, t, Some(&mut out))?;
                if args.dump_field == Some(base + 1 + ahead) {
                    dump_field(&mut t1, args.roi, width, height)?;
                }
                rows.push(Row {
                    frame: base + 1 + ahead,
                    t1: metrics::score(&out, truth),
                    repeat: metrics::score(&queue[1], truth),
                    blend: None,
                    upload,
                    synth,
                    roi: roi(&out, &queue[1], None, truth),
                });
                if let Some(w) = &mut writer {
                    w.write(&out)?;
                }
                progress(&rows);
                queue.pop_front();
                base += 1;
                upload = t1.upload(sa, &queue[1])?;
                std::mem::swap(&mut sa, &mut sb);
            }
        }
    }
    if let Some(w) = writer {
        w.finish()?;
    }
    ensure!(
        !rows.is_empty(),
        "the clip is too short to rebuild any frame"
    );

    let what = match args.mode {
        Mode::Interp => "interp, t = 0.5: odd frames rebuilt from their neighbours".to_owned(),
        Mode::Lowlat => {
            "lowlat, t = 1.5: odd frames predicted from the two even frames before".to_owned()
        }
        Mode::Extrap => format!(
            "extrap, t = {}: frame k+{} predicted from k-1 and k",
            1 + args.ahead,
            args.ahead
        ),
    };
    println!(
        "clip:     {width}x{height} @ {fps:.2} fps, {} input frames, {} rebuilt ({what})",
        src.read,
        rows.len()
    );
    println!("device:   {} ({})", gpu.name, gpu.driver);
    println!("params:   {params:?}");
    println!("time:     {:.1} s", started.elapsed().as_secs_f64());
    print_quality(&rows);
    if let Some(r) = args.roi {
        let mean = |i: usize| {
            let v: Vec<f64> = rows
                .iter()
                .filter_map(|row| row.roi.map(|x| x[i]))
                .filter(|x| x.is_finite())
                .collect();
            metrics::summarize(&v)
        };
        let (t, rp, b) = (mean(0), mean(1), mean(2));
        println!(
            "ROI {}:{}:{}:{} PSNR-Y mean/min: T1 {:.2}/{:.2}, repeat {:.2}/{:.2}{}",
            r.x,
            r.y,
            r.w,
            r.h,
            t.mean,
            t.min,
            rp.mean,
            rp.min,
            if rows[0].blend.is_some() {
                format!(", blend {:.2}/{:.2}", b.mean, b.min)
            } else {
                String::new()
            }
        );
    }
    print_timing(&rows, gpu.has_timestamps());
    let cuts: Vec<usize> = rows
        .iter()
        .filter(|r| r.synth.scene_cut)
        .map(|r| r.frame)
        .collect();
    let listed = if cuts.len() <= 20 {
        format!(" at frames {cuts:?}")
    } else {
        String::new()
    };
    println!(
        "cuts:     {} of {} pairs taken as scene changes{listed}",
        cuts.len(),
        rows.len()
    );
    if let Some(path) = &args.csv {
        write_csv(path, &rows)?;
    }
    Ok(())
}

/// Prints vectors as "vx,vy" per block (and "cost/texture" below), for
/// blocks that overlap `roi`.
fn dump_field(t1: &mut T1, roi: Option<Rect>, width: u32, height: u32) -> Result<()> {
    let (field, grid) = t1.last_field()?;
    let block = (width.div_ceil(grid[0]), height.div_ceil(grid[1]));
    let r = roi.unwrap_or(Rect {
        x: 0,
        y: 0,
        w: width,
        h: height,
    });
    let (bx0, by0) = (r.x / block.0, r.y / block.1);
    let (bx1, by1) = (
        (r.x + r.w).div_ceil(block.0).min(grid[0]),
        (r.y + r.h).div_ceil(block.1).min(grid[1]),
    );
    println!(
        "field {}x{} blocks of about {}x{} px; blocks x {bx0}..{bx1}, y {by0}..{by1}:",
        grid[0], grid[1], block.0, block.1
    );
    for by in by0..by1 {
        let row = (bx0..bx1).map(|bx| {
            let e = field[(by * grid[0] + bx) as usize];
            format!("{:>6.1},{:<6.1}", e[0], e[1])
        });
        println!("  {}", row.collect::<Vec<_>>().join(" "));
        let costs = (bx0..bx1).map(|bx| {
            let e = field[(by * grid[0] + bx) as usize];
            format!("{:>6.1}/{:<6.1}", e[2], e[3])
        });
        println!("  {}", costs.collect::<Vec<_>>().join(" "));
    }
    Ok(())
}

fn print_quality(rows: &[Row]) {
    println!();
    println!(
        "{:<8} {:>28} {:>10} {:>28}",
        "", "PSNR-Y dB mean/p5/min", "PSNR-YUV", "SSIM-Y mean/p5/min"
    );
    let line = |name: &str, scores: Vec<Score>| {
        let psnr = metrics::summarize(&scores.iter().map(|s| s.psnr_y).collect::<Vec<_>>());
        let yuv = metrics::summarize(&scores.iter().map(|s| s.psnr_yuv).collect::<Vec<_>>());
        let ssim = metrics::summarize(&scores.iter().map(|s| s.ssim_y).collect::<Vec<_>>());
        println!(
            "{name:<8} {:>28} {:>10.2} {:>28}",
            format!("{:.2} / {:.2} / {:.2}", psnr.mean, psnr.p5, psnr.min),
            yuv.mean,
            format!("{:.4} / {:.4} / {:.4}", ssim.mean, ssim.p5, ssim.min)
        );
    };
    line("T1", rows.iter().map(|r| r.t1).collect());
    line("repeat", rows.iter().map(|r| r.repeat).collect());
    if rows[0].blend.is_some() {
        line("blend", rows.iter().filter_map(|r| r.blend).collect());
    }
}

fn print_timing(rows: &[Row], timestamps: bool) {
    println!();
    if !timestamps {
        println!("GPU times: the device has no timestamps");
        return;
    }
    let rows = if rows.len() > WARMUP * 2 {
        &rows[WARMUP..]
    } else {
        rows
    };
    println!("GPU ms per source frame (mean / p95 / max, first {WARMUP} left out):");
    let line = |name: &str, f: &dyn Fn(&Row) -> f64| {
        let t = metrics::timing(&rows.iter().map(f).collect::<Vec<_>>());
        println!(
            "  {name:<20} {:>6.3} / {:>6.3} / {:>6.3}",
            t.mean, t.p95, t.max
        );
    };
    line("copy (upload)", &|r| r.upload.copy_ms);
    line("pyramid", &|r| r.upload.pyramid_ms);
    line("motion search", &|r| r.synth.me_ms);
    line("carry forward", &|r| r.synth.splat_ms);
    line("scene-change test", &|r| r.synth.cut_ms);
    line("synthesis", &|r| r.synth.synth_ms);
    line("T1 total", &|r| r.upload.pyramid_ms + r.synth.gpu_ms());
    line("readback (eval only)", &|r| r.synth.readback_ms);
    line("synth submit->done", &|r| r.synth.wall_ms);
}

fn write_csv(path: &Path, rows: &[Row]) -> Result<()> {
    let mut f =
        BufWriter::new(File::create(path).with_context(|| format!("creating {}", path.display()))?);
    writeln!(
        f,
        "frame,scene_cut,mean_cost,bad_fraction,hist_change,t1_psnr_y,t1_psnr_yuv,t1_ssim_y,repeat_psnr_y,repeat_ssim_y,\
         blend_psnr_y,blend_ssim_y,copy_ms,pyramid_ms,me_ms,splat_ms,cut_ms,synth_ms,synth_wall_ms"
    )?;
    for r in rows {
        let (bp, bs) = r.blend.map_or((String::new(), String::new()), |b| {
            (format!("{:.3}", b.psnr_y), format!("{:.5}", b.ssim_y))
        });
        writeln!(
            f,
            "{},{},{:.3},{:.4},{:.4},{:.3},{:.3},{:.5},{:.3},{:.5},{bp},{bs},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}",
            r.frame,
            u8::from(r.synth.scene_cut),
            r.synth.mean_cost,
            r.synth.bad_fraction,
            r.synth.hist_change,
            r.t1.psnr_y,
            r.t1.psnr_yuv,
            r.t1.ssim_y,
            r.repeat.psnr_y,
            r.repeat.ssim_y,
            r.upload.copy_ms,
            r.upload.pyramid_ms,
            r.synth.me_ms,
            r.synth.splat_ms,
            r.synth.cut_ms,
            r.synth.synth_ms,
            r.synth.wall_ms,
        )?;
    }
    f.flush()?;
    Ok(())
}

fn score(args: &ScoreArgs) -> Result<()> {
    let mut reference = y4m::Reader::open(&args.reference)?;
    let mut test = y4m::Reader::open(&args.test)?;
    ensure!(
        (reference.width, reference.height) == (test.width, test.height),
        "sizes differ: {}x{} and {}x{}",
        reference.width,
        reference.height,
        test.width,
        test.height
    );
    let mut index = 0usize;
    for _ in 0..args.offset.max(0) {
        reference
            .read()?
            .context("offset is past the end of the reference")?;
        index += 1;
    }
    for _ in 0..(-args.offset).max(0) {
        test.read()?
            .context("offset is past the end of the test clip")?;
    }
    let limit = args.limit.unwrap_or(usize::MAX);
    let mut scores = Vec::new();
    let mut csv = match &args.csv {
        Some(p) => {
            let mut f = BufWriter::new(
                File::create(p).with_context(|| format!("creating {}", p.display()))?,
            );
            writeln!(f, "frame,psnr_y,psnr_yuv,ssim_y")?;
            Some(f)
        }
        None => None,
    };
    while scores.len() < limit {
        let (Some(r), Some(t)) = (reference.read()?, test.read()?) else {
            break;
        };
        let wanted = match args.frames {
            Which::All => true,
            Which::Odd => index % 2 == 1,
            Which::Even => index % 2 == 0,
        };
        if wanted {
            let s = metrics::score(&t, &r);
            if let Some(f) = &mut csv {
                writeln!(
                    f,
                    "{index},{:.3},{:.3},{:.5}",
                    s.psnr_y, s.psnr_yuv, s.ssim_y
                )?;
            }
            scores.push(s);
            if scores.len() % 60 == 0 {
                eprintln!("{} frames scored", scores.len());
            }
        }
        index += 1;
    }
    if let Some(mut f) = csv {
        f.flush()?;
    }
    ensure!(!scores.is_empty(), "no frames to score");
    let psnr = metrics::summarize(&scores.iter().map(|s| s.psnr_y).collect::<Vec<_>>());
    let yuv = metrics::summarize(&scores.iter().map(|s| s.psnr_yuv).collect::<Vec<_>>());
    let ssim = metrics::summarize(&scores.iter().map(|s| s.ssim_y).collect::<Vec<_>>());
    println!("frames:   {} scored", scores.len());
    println!(
        "PSNR-Y:   {:.2} / {:.2} / {:.2} dB (mean / p5 / min)",
        psnr.mean, psnr.p5, psnr.min
    );
    println!("PSNR-YUV: {:.2} dB mean", yuv.mean);
    println!(
        "SSIM-Y:   {:.4} / {:.4} / {:.4}",
        ssim.mean, ssim.p5, ssim.min
    );
    Ok(())
}

fn power(args: &PowerArgs) -> Result<()> {
    ensure!(
        args.rate > 0.0 && args.rate <= 240.0,
        "rate must be in (0, 240]"
    );
    let channels = Arc::new(power::channels());
    ensure!(!channels.is_empty(), "no readable power sensors");
    match power::on_battery() {
        Some(false) => {
            eprintln!("warning: on AC power; battery readings are not what the machine draws")
        }
        None => eprintln!("note: no battery; using the other sensors"),
        Some(true) => {}
    }
    let seconds = Duration::from_secs(args.seconds);
    if args.work == Work::None {
        eprintln!("sampling for {} s", args.seconds);
        let load = power::measure_idle(&channels, seconds, SAMPLE_INTERVAL);
        print_watts(&load);
        return Ok(());
    }

    let path = args
        .input
        .as_deref()
        .context("--input is needed to have frames to work on")?;
    let mut reader = y4m::Reader::open(path)?;
    let mut frames = Vec::with_capacity(args.frames);
    while frames.len() < args.frames.max(2) {
        match reader.read()? {
            Some(f) => frames.push(f),
            None => break,
        }
    }
    ensure!(frames.len() >= 2, "need at least two frames");
    drop(reader);
    let (width, height) = (frames[0].width, frames[0].height);
    let gpu = Gpu::new()?;
    let mut t1 = T1::new(gpu.clone(), width, height, 2, args.tune.params())?;
    t1.upload(0, &frames[0])?;
    println!("device:   {} ({})", gpu.name, gpu.driver);
    println!(
        "work:     {:?} at {} source frames/s, {width}x{height}; {} x {} s, idle {} s before, between and after",
        args.work, args.rate, args.cycles, args.seconds, args.idle
    );

    let idle = Duration::from_secs(args.idle);
    let mut runner = Runner {
        t1,
        frames,
        work: args.work,
        period: Duration::from_secs_f64(1.0 / args.rate),
        slot: 1,
        next_frame: 1,
        iterations: 0,
        late: 0,
        gpu_ms: Vec::new(),
        wall_ms: Vec::new(),
        busy: Duration::ZERO,
    };
    eprintln!("idle for {} s", args.idle);
    let mut idles = vec![settled_idle(&channels, idle)];
    let mut loads = Vec::new();
    for c in 1..=args.cycles {
        eprintln!("working for {} s ({c} of {})", args.seconds, args.cycles);
        loads.push(runner.run(&channels, seconds)?);
        eprintln!("idle for {} s", args.idle);
        idles.push(settled_idle(&channels, idle));
    }

    let skip = WARMUP.min(runner.gpu_ms.len().saturating_sub(1));
    let g = metrics::timing(&runner.gpu_ms[skip..]);
    let w = metrics::timing(&runner.wall_ms[skip..]);
    println!(
        "ran:      {} iterations ({:.1}/s while working), {} late",
        runner.iterations,
        runner.iterations as f64 / runner.busy.as_secs_f64().max(1e-9),
        runner.late
    );
    if gpu.has_timestamps() {
        println!(
            "GPU ms:   {:.3} / {:.3} / {:.3} (mean / p95 / max, T1 stages)",
            g.mean, g.p95, g.max
        );
    }
    println!(
        "host ms:  {:.3} / {:.3} / {:.3} (submit to done, per iteration)",
        w.mean, w.p95, w.max
    );
    print_cycles(&idles, &loads);
    Ok(())
}

/// T1 work at a steady rate, for `power`.
struct Runner {
    t1: T1,
    frames: Vec<Frame>,
    work: Work,
    period: Duration,
    /// Slot the next frame goes to.
    slot: usize,
    next_frame: usize,
    iterations: usize,
    late: usize,
    gpu_ms: Vec<f64>,
    wall_ms: Vec<f64>,
    /// Time spent working.
    busy: Duration,
}

impl Runner {
    /// Works for `duration`; returns what the machine drew after SETTLE.
    fn run(
        &mut self,
        channels: &Arc<Vec<power::Channel>>,
        duration: Duration,
    ) -> Result<Vec<Reading>> {
        let settle = SETTLE.min(duration / 2);
        let start = Instant::now();
        let mut next = start;
        let mut sampler = None;
        while start.elapsed() < duration {
            if sampler.is_none() && start.elapsed() >= settle {
                sampler = Some(power::Sampler::start(channels.clone(), SAMPLE_INTERVAL));
            }
            self.step()?;
            next += self.period;
            match next.checked_duration_since(Instant::now()) {
                Some(wait) => thread::sleep(wait),
                None => {
                    self.late += 1;
                    next = Instant::now();
                }
            }
        }
        self.busy += start.elapsed();
        let sampler =
            sampler.unwrap_or_else(|| power::Sampler::start(channels.clone(), SAMPLE_INTERVAL));
        Ok(sampler.finish())
    }

    fn step(&mut self) -> Result<()> {
        let frame = &self.frames[self.next_frame % self.frames.len()];
        let slot = self.slot;
        match self.work {
            Work::None => unreachable!("--work none has no work"),
            Work::Upload => {
                let u = self.t1.load(slot, frame)?;
                self.gpu_ms.push(u.copy_ms);
                self.wall_ms.push(u.wall_ms);
            }
            Work::Pyramid => {
                let u = self.t1.upload(slot, frame)?;
                self.gpu_ms.push(u.pyramid_ms);
                self.wall_ms.push(u.wall_ms);
            }
            Work::Interp => {
                let u = self.t1.upload(slot, frame)?;
                let s = self.t1.synthesize(1 - slot, slot, 0.5, None)?;
                self.gpu_ms.push(u.pyramid_ms + s.gpu_ms());
                self.wall_ms.push(u.wall_ms + s.wall_ms);
            }
        }
        self.slot = 1 - slot;
        self.next_frame += 1;
        self.iterations += 1;
        Ok(())
    }
}

/// An idle period, sampled after SETTLE.
fn settled_idle(channels: &Arc<Vec<power::Channel>>, duration: Duration) -> Vec<Reading> {
    let settle = SETTLE.min(duration / 2);
    thread::sleep(settle);
    power::measure_idle(channels, duration - settle, SAMPLE_INTERVAL)
}

fn name_width(readings: &[Reading]) -> usize {
    readings
        .iter()
        .map(|r| r.name.len())
        .max()
        .unwrap_or(8)
        .max(8)
}

fn print_watts(readings: &[Reading]) {
    println!();
    let width = name_width(readings);
    println!("{:<width$} {:>8}", "W", "mean");
    for r in readings {
        let v = r.mean.map_or_else(|| "-".to_owned(), |v| format!("{v:.3}"));
        println!("{:<width$} {v:>8}", r.name);
    }
}

/// Each work period against the mean of the idle periods on either side of
/// it; the table gives the means over all periods.
fn print_cycles(idles: &[Vec<Reading>], loads: &[Vec<Reading>]) {
    println!();
    let width = name_width(&idles[0]);
    println!(
        "{:<width$} {:>8} {:>8} {:>12} {:>8} {:>8}",
        "W", "idle", "load", "load - idle", "+/-", "%"
    );
    for (c, reading) in idles[0].iter().enumerate() {
        let at = |runs: &[Vec<Reading>], k: usize| runs[k].get(c).and_then(|r| r.mean);
        let idle: Option<Vec<f64>> = (0..idles.len()).map(|k| at(idles, k)).collect();
        let load: Option<Vec<f64>> = (0..loads.len()).map(|k| at(loads, k)).collect();
        let mut line = format!("{:<width$}", reading.name);
        if let (Some(idle), Some(load)) = (idle, load) {
            let diff: Vec<f64> = load
                .iter()
                .enumerate()
                .map(|(k, l)| l - (idle[k] + idle[k + 1]) / 2.0)
                .collect();
            let (i, l, d) = (mean(&idle), mean(&load), mean(&diff));
            line += &format!(" {i:>8.3} {l:>8.3} {d:>+12.3}");
            line += &match standard_error(&diff) {
                Some(e) => format!(" {e:>8.3}"),
                None => format!(" {:>8}", "-"),
            };
            if i.abs() > 1e-3 {
                line += &format!(" {:>+7.1}%", 100.0 * d / i);
            }
        } else {
            line += " -";
        }
        println!("{line}");
    }
    if loads.len() > 1 {
        println!("(+/-: standard error of the per-period differences)");
    }
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len().max(1) as f64
}

/// Standard error of the mean; `None` for fewer than two values.
fn standard_error(v: &[f64]) -> Option<f64> {
    (v.len() >= 2).then(|| {
        let m = mean(v);
        let var = v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (v.len() - 1) as f64;
        (var / v.len() as f64).sqrt()
    })
}
