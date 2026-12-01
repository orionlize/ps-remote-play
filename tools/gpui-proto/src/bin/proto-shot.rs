// SPDX-License-Identifier: AGPL-3.0-only
//! Saves the first output to a PNG through wlr-screencopy, without touching
//! the clipboard.
//!
//! proto-shot OUT.png [X Y W H]   (region in output logical coordinates)

use std::fs::File;
use std::io::BufWriter;
use std::os::fd::{AsFd, FromRawFd};

use anyhow::{Context as _, Result, bail};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_output::WlOutput, wl_registry::WlRegistry, wl_shm, wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

#[derive(Default)]
struct State {
    shm: Option<WlShm>,
    format: Option<(wl_shm::Format, u32, u32, u32)>,
    pending: Option<(File, memmap2::MmapMut, WlBuffer)>,
    y_invert: bool,
    done: bool,
    failed: bool,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlOutput);
delegate_noop!(State: ZwlrScreencopyManagerV1);

impl State {
    fn copy(&mut self, frame: &ZwlrScreencopyFrameV1, qh: &QueueHandle<Self>) {
        if self.pending.is_some() {
            return;
        }
        let Some((format, width, height, stride)) = self.format else {
            self.failed = true;
            return;
        };
        let len = (stride * height) as usize;
        let fd = unsafe { libc::memfd_create(c"capture".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "memfd_create failed");
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(len as u64).unwrap();
        let map = unsafe { memmap2::MmapMut::map_mut(&file).unwrap() };
        let shm = self.shm.as_ref().unwrap();
        let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        pool.destroy();
        frame.copy(&buffer);
        self.pending = Some((file, map, buffer));
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        match event {
            Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                if state.format.is_none() {
                    state.format = Some((format, width, height, stride));
                }
                if frame.version() < 3 {
                    state.copy(frame, qh);
                }
            }
            Event::BufferDone => state.copy(frame, qh),
            Event::Flags {
                flags: WEnum::Value(flags),
            } => {
                state.y_invert = flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            Event::Ready { .. } => state.done = true,
            Event::Failed => state.failed = true,
            _ => {}
        }
    }
}

use wayland_client::Proxy as _;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let out = args.get(1).context("usage: proto-shot OUT.png [X Y W H]")?;
    let region: Option<Vec<i32>> = if args.len() == 6 {
        Some(
            args[2..6]
                .iter()
                .map(|a| a.parse())
                .collect::<Result<_, _>>()?,
        )
    } else {
        None
    };
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State {
        shm: Some(globals.bind(&qh, 1..=1, ())?),
        ..State::default()
    };
    let output: WlOutput = globals.bind(&qh, 1..=4, ())?;
    let manager: ZwlrScreencopyManagerV1 = globals.bind(&qh, 1..=3, ())?;
    let frame = match &region {
        Some(r) => manager.capture_output_region(0, &output, r[0], r[1], r[2], r[3], &qh, ()),
        None => manager.capture_output(0, &output, &qh, ()),
    };
    while !state.done && !state.failed {
        queue.blocking_dispatch(&mut state)?;
    }
    if state.failed {
        bail!("screencopy failed");
    }
    let (format, width, height, stride) = state.format.unwrap();
    let (_file, map, buffer) = state.pending.take().unwrap();
    // Little-endian DRM formats: XRGB8888 is B, G, R, X in memory.
    let (r, g, b) = match format {
        wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => (2, 1, 0),
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => (0, 1, 2),
        other => bail!("unhandled format {other:?}"),
    };
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        let row = if state.y_invert { height - 1 - y } else { y };
        let line = &map[(row * stride) as usize..][..(width * 4) as usize];
        for px in line.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[px[r], px[g], px[b]]);
        }
    }
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(out)?), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgb)?;
    buffer.destroy();
    frame.destroy();
    println!("{out}: {width}x{height} {format:?}");
    Ok(())
}
