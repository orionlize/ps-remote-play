// SPDX-License-Identifier: AGPL-3.0-only
//! The video plane: a Wayland subsurface of GPUI's window surface, presented
//! by our own Vulkan swapchain on its own thread, on our own event queue of
//! GPUI's connection. While playing it sits above GPUI and covers the whole
//! window; for GPUI's menu and panels the app moves it below, where GPUI's
//! opaque page hides it. (Below a transparent GPUI, as tools/gpui-proto had
//! it, does not survive compositors that blur behind translucent windows:
//! niri with a blur window rule draws the blur over it.)
//!
//! The decoder hands its pictures over through [`Plane`], whose jitter buffer
//! (`jitter.rs`) holds each until its turn: pictures that came in bunches go
//! out one frame period apart, and a backlog is dropped down to the newest,
//! so the picture never falls behind.

use std::ffi::{CStr, c_void};
use std::io::Cursor;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use ash::vk;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_region::WlRegion,
    wl_registry::WlRegistry,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use super::hud::{self, Bitmap, Hud};
use super::jitter::JitterBuffer;
use super::native::{Matrix, Picture};
use super::stalls;
use super::synth::{Clock, GpuPicture, Maker, Out, Synth, Synthesis, T1Maker};

const VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/video.vert.spv"));
const FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/video.frag.spv"));
const NV12_FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/video_nv12.frag.spv"));
const HUD_FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hud.frag.spv"));

/// Raw pointers from GPUI's window. libwayland proxies may be used from any
/// thread; the app stops this thread before the window goes away.
#[derive(Clone, Copy)]
pub struct Surface {
    pub display: *mut c_void,
    pub surface: *mut c_void,
}

// SAFETY: see above.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

/// One picture, planes packed without padding: decoded, or made (synth).
pub struct Frame {
    /// The console's frame number.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub full_range: bool,
    pub matrix: Matrix,
}

impl Frame {
    pub fn empty() -> Frame {
        Frame {
            seq: 0,
            width: 0,
            height: 0,
            y: Vec::new(),
            u: Vec::new(),
            v: Vec::new(),
            full_range: false,
            matrix: Matrix::Bt709,
        }
    }

    fn chroma(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }
}

struct Slot {
    jitter: JitterBuffer<Frame>,
    /// Shown frames, kept for their buffers.
    spare: Vec<Frame>,
}

/// The longest the presenter sleeps, to notice a resize or a stop.
const IDLE_WAIT: Duration = Duration::from_millis(50);

/// Frames kept for reuse; a 1080p one is 3 MB.
const SPARE_FRAMES: usize = 4;

impl Slot {
    fn recycle(&mut self, frame: Frame) {
        if self.spare.len() < SPARE_FRAMES {
            self.spare.push(frame);
        }
    }
}

/// The subsurface, for the app to restack from its own thread.
struct Layer {
    conn: Connection,
    sub: WlSubsurface,
    parent: WlSurface,
    above: bool,
}

/// Between the decoder, the presenter and the app.
pub struct Plane {
    slot: Mutex<Slot>,
    layer: Mutex<Option<Layer>>,
    /// Where the app wants the picture; applied when the subsurface exists.
    want_above: AtomicBool,
    /// The HUD's text if it changed since the presenter looked; Some(None)
    /// takes the HUD down.
    hud: Mutex<Option<Option<Hud>>>,
    /// What frame synthesis costs (synth::Synth::cost), in µs: the delay,
    /// and the time to make a picture (u64::MAX: none made yet).
    synth_delay_us: AtomicU64,
    synth_make_us: AtomicU64,
    ready: Condvar,
    pub stop: AtomicBool,
    /// Logical size and scale of GPUI's window content.
    pub size: Mutex<Option<(u32, u32, f32)>>,
    /// Pictures shown, made ones included.
    pub presented: AtomicU64,
    /// Made pictures shown (synth).
    pub made: AtomicU64,
    /// Pictures dropped before they were shown: overtaken, or caught up on.
    pub skipped: AtomicU64,
    /// When pictures went up, and what held them up, for the report.
    pub stalls: Mutex<stalls::Watch>,
    pub error: Mutex<Option<String>>,
    /// Display refresh rate in Hz (updated from `wl_output` on Wayland).
    display_hz: AtomicU32,
    /// What to make (synth), updated dynamically in `Auto` mode; and the
    /// pictures' size if known ahead, to set up for it before the first.
    synthesis: AtomicU8,
    expect: Option<(u32, u32)>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Plane {
    /// For a stream of `fps` frames a second, holding pictures back at most
    /// `jitter_cap`, with `synthesis` on pictures of size `expect`.
    pub fn new(
        fps: u32,
        jitter_cap: Duration,
        synthesis: Synthesis,
        expect: Option<(u32, u32)>,
    ) -> Plane {
        Plane {
            slot: Mutex::new(Slot {
                jitter: JitterBuffer::new(fps, jitter_cap, Instant::now()),
                spare: Vec::new(),
            }),
            layer: Mutex::default(),
            want_above: AtomicBool::default(),
            hud: Mutex::default(),
            synth_delay_us: AtomicU64::new(0),
            synth_make_us: AtomicU64::new(u64::MAX),
            ready: Condvar::new(),
            stop: AtomicBool::default(),
            size: Mutex::default(),
            presented: AtomicU64::default(),
            made: AtomicU64::default(),
            skipped: AtomicU64::default(),
            stalls: Mutex::default(),
            error: Mutex::default(),
            display_hz: AtomicU32::new(60),
            synthesis: AtomicU8::new(synthesis.to_u8()),
            expect,
        }
    }

    pub fn synthesis(&self) -> Synthesis {
        Synthesis::from_u8(self.synthesis.load(Ordering::Acquire))
    }

    pub fn set_synthesis(&self, synthesis: Synthesis) {
        let prev = self.synthesis.swap(synthesis.to_u8(), Ordering::AcqRel);
        if prev != synthesis.to_u8() {
            self.ready.notify_all();
        }
    }

    pub fn display_hz(&self) -> u32 {
        self.display_hz.load(Ordering::Relaxed)
    }

    pub fn set_display_hz(&self, hz: u32) {
        self.display_hz.store(hz.max(30), Ordering::Relaxed);
    }

    /// A picture went up now (or, with nothing to show it on, was decoded).
    pub fn note_shown(&self) {
        let period = lock(&self.slot).jitter.period();
        lock(&self.stalls).shown(Instant::now(), period);
    }

    /// Something that may hold the picture up happened now.
    pub fn note(&self, mark: stalls::Mark) {
        lock(&self.stalls).mark(Instant::now(), mark);
    }

    /// How long pictures are held back now.
    pub fn hold_back(&self) -> Duration {
        lock(&self.slot).jitter.depth()
    }

    /// Copies the decoder's picture `seq` (the console's frame number) into
    /// the jitter buffer.
    pub fn publish(&self, pic: &Picture<'_>, seq: u64) {
        let mut frame = lock(&self.slot).spare.pop().unwrap_or_else(Frame::empty);
        frame.seq = seq;
        frame.width = pic.width;
        frame.height = pic.height;
        frame.full_range = pic.full_range;
        frame.matrix = pic.matrix;
        let (cw, ch) = frame.chroma();
        let dims = [(pic.width, pic.height), (cw, ch), (cw, ch)];
        for (i, dst) in [&mut frame.y, &mut frame.u, &mut frame.v]
            .into_iter()
            .enumerate()
        {
            let (w, h) = (dims[i].0 as usize, dims[i].1 as usize);
            let (src, stride) = pic.planes[i];
            dst.clear();
            dst.reserve(w * h);
            if stride == w {
                dst.extend_from_slice(&src[..w * h]);
            } else {
                for row in 0..h {
                    dst.extend_from_slice(&src[row * stride..row * stride + w]);
                }
            }
        }
        let mut slot = lock(&self.slot);
        if let Some(stale) = slot.jitter.push(Instant::now(), seq, frame) {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            slot.recycle(stale);
        }
        drop(slot);
        self.ready.notify_one();
    }

    /// The picture due now, waiting up to `wait` for one to come due. None
    /// early too, when the HUD changes or a picture comes in that isn't due
    /// yet, so the presenter can look at what else changed.
    fn take(&self, wait: Duration) -> Option<Frame> {
        let mut slot = lock(&self.slot);
        if let Some(f) = self.pop_due(&mut slot) {
            return Some(f);
        }
        let now = Instant::now();
        let wait = slot
            .jitter
            .next_due()
            .map_or(wait, |due| due.saturating_duration_since(now).min(wait));
        slot = self
            .ready
            .wait_timeout(slot, wait)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        self.pop_due(&mut slot)
    }

    fn pop_due(&self, slot: &mut Slot) -> Option<Frame> {
        let popped = slot.jitter.pop(Instant::now());
        for old in popped.dropped {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            slot.recycle(old);
        }
        popped.frame
    }

    fn give_back(&self, frame: Frame) {
        lock(&self.slot).recycle(frame);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.ready.notify_all();
    }

    /// The numbers over the picture's top-left corner, or none.
    pub fn set_hud(&self, hud: Option<Hud>) {
        *lock(&self.hud) = Some(hud);
        self.ready.notify_all();
    }

    fn take_hud(&self) -> Option<Option<Hud>> {
        lock(&self.hud).take()
    }

    /// What frame synthesis costs: how much later the console's pictures go
    /// out, and the time to make one, once one was made.
    pub fn synth_cost(&self) -> (Duration, Option<Duration>) {
        let delay = Duration::from_micros(self.synth_delay_us.load(Ordering::Relaxed));
        let make = self.synth_make_us.load(Ordering::Relaxed);
        (
            delay,
            (make != u64::MAX).then(|| Duration::from_micros(make)),
        )
    }

    fn set_synth_cost(&self, (delay, make): (Duration, Option<Duration>)) {
        self.synth_delay_us
            .store(delay.as_micros() as u64, Ordering::Relaxed);
        let make = make.map_or(u64::MAX, |m| m.as_micros() as u64);
        self.synth_make_us.store(make, Ordering::Relaxed);
    }

    /// Over GPUI (playing) or under it (GPUI's menu shows). Called while
    /// GPUI renders, so the request goes out before GPUI commits that frame,
    /// which is what applies it.
    pub fn set_above(&self, above: bool) {
        self.want_above.store(above, Ordering::Release);
        if let Some(layer) = lock(&self.layer).as_mut() {
            layer.restack(above);
        }
    }
}

impl Clock for Plane {
    fn due(&self, pos: f64) -> Option<Instant> {
        lock(&self.slot).jitter.due_at(pos)
    }

    fn period(&self) -> Duration {
        lock(&self.slot).jitter.period()
    }

    fn waiting(&self) -> Option<u64> {
        lock(&self.slot).jitter.next_waiting()
    }

    fn peek(&self, seq: u64, f: &mut dyn FnMut(&Frame)) {
        if let Some((s, frame)) = lock(&self.slot).jitter.front()
            && s == seq
        {
            f(frame);
        }
    }
}

impl Layer {
    fn restack(&mut self, above: bool) {
        if self.above == above {
            return;
        }
        self.above = above;
        if above {
            self.sub.place_above(&self.parent);
        } else {
            self.sub.place_below(&self.parent);
        }
        let _ = self.conn.flush();
    }
}

/// Waits for what to show next: the console's picture that came due, or
/// one synth made, or nothing (a while passed, or something else woke the
/// presenter). Without `showing`, pictures that come due are dropped.
fn next_picture<M: Maker>(plane: &Plane, synth: &mut Synth<M>, showing: bool) -> Out {
    let wait = synth.deadline(plane).map_or(IDLE_WAIT, |at| {
        at.saturating_duration_since(Instant::now()).min(IDLE_WAIT)
    });
    let real = plane.take(wait);
    if !showing {
        if let Some(f) = real {
            plane.give_back(f);
        }
        return Out::Nothing;
    }
    let now = Instant::now();
    let out = match real {
        Some(f) => synth.arrived(f, now, plane),
        None => synth.tick(now, plane),
    };
    for f in synth.spare() {
        plane.give_back(f);
    }
    out
}

pub fn spawn(surface: Surface, plane: Arc<Plane>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("video".into())
        .spawn(move || {
            if let Err(e) = run(surface, &plane) {
                log::error!("video: {e:#}");
                *lock(&plane.error) = Some(format!("{e:#}"));
            }
        })
        .expect("spawning the video thread")
}

#[derive(Default)]
struct State {
    refresh_mhz: u32,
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
impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            flags: WEnum::Value(flags),
            refresh,
            ..
        } = event
            && flags.contains(wl_output::Mode::Current)
            && refresh > 0
        {
            state.refresh_mhz = state.refresh_mhz.max(refresh as u32);
        }
    }
}
delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: ZwpIdleInhibitManagerV1);
delegate_noop!(State: ZwpIdleInhibitorV1);
delegate_noop!(State: ignore WlSurface);

fn apply_output_refresh(state: &mut State, plane: &Plane) {
    let mhz = std::mem::take(&mut state.refresh_mhz);
    if mhz > 0 {
        let hz = ((mhz as f64) / 1000.0).round() as u32;
        if hz >= 30 {
            plane.set_display_hz(hz);
        }
    }
}

fn run(handles: Surface, plane: &Arc<Plane>) -> Result<()> {
    // Our own queue on GPUI's connection.
    // SAFETY: GPUI's wl_display outlives this thread (see Surface).
    let backend = unsafe { Backend::from_foreign_display(handles.display.cast()) };
    let conn = Connection::from_backend(backend);
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let subcompositor: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ())?;
    let idle: Option<ZwpIdleInhibitManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let outputs: Vec<WlOutput> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == WlOutput::interface().name)
            .map(|g| {
                globals
                    .registry()
                    .bind::<WlOutput, _, _>(g.name, g.version.min(4), &qh, ())
            })
            .collect()
    });

    // SAFETY: the pointer is GPUI's live wl_surface.
    let parent_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), handles.surface.cast()) }
        .map_err(|_| anyhow!("GPUI's window handle is not a wl_surface"))?;
    let parent = WlSurface::from_id(&conn, parent_id)?;

    let child = compositor.create_surface(&qh, ());
    let subsurface = subcompositor.get_subsurface(&child, &parent, &qh, ());
    subsurface.set_position(0, 0);
    // Under GPUI's opaque connecting page until the app says otherwise.
    subsurface.place_below(&parent);
    subsurface.set_desync();
    // Clicks and the pointer go to GPUI.
    let empty = compositor.create_region(&qh, ());
    child.set_input_region(Some(&empty));
    empty.destroy();
    let viewport = viewporter.get_viewport(&child, &qh, ());
    // Playing with a gamepad touches neither keyboard nor mouse; keep the
    // screen on while the video shows.
    let inhibitor = idle.as_ref().map(|m| m.create_inhibitor(&child, &qh, ()));
    conn.flush()?;
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    apply_output_refresh(&mut state, plane);
    {
        let mut layer = Layer {
            conn: conn.clone(),
            sub: subsurface.clone(),
            parent: parent.clone(),
            above: false,
        };
        layer.restack(plane.want_above.load(Ordering::Acquire));
        *lock(&plane.layer) = Some(layer);
    }

    let result = Gpu::new(handles.display, child.id().as_ptr().cast()).and_then(|mut gpu| {
        let r = gpu.run(plane, &mut queue, &mut state, &conn, &viewport);
        gpu.destroy();
        r
    });

    // No restacking from the app once the subsurface is going.
    lock(&plane.layer).take();
    for o in outputs {
        if o.version() >= 3 {
            o.release();
        }
    }
    if let Some(i) = inhibitor {
        i.destroy();
    }
    viewport.destroy();
    subsurface.destroy();
    child.destroy();
    let _ = conn.flush();
    result
}

/// Reads whatever is waiting on the socket without blocking, then dispatches
/// our queue. GPUI's thread reads the same socket; libwayland sorts events
/// into the right queue whichever thread reads them.
fn pump(queue: &mut wayland_client::EventQueue<State>, state: &mut State, fd: i32) -> Result<()> {
    queue.dispatch_pending(state)?;
    if let Some(guard) = queue.prepare_read() {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, no wait.
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ready > 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    queue.dispatch_pending(state)?;
    Ok(())
}

struct Chain {
    handle: vk::SwapchainKHR,
    extent: vk::Extent2D,
    views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
    rendered: Vec<vk::Semaphore>,
}

/// An image to sample, with its memory and view.
struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

/// Host memory that textures are copied from, mapped for its whole life.
struct Staging {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
}

/// The three plane textures and the staging buffer they are filled from,
/// sized to the stream.
struct Planes {
    width: u32,
    height: u32,
    /// Y, U, V.
    tex: Vec<Texture>,
    staging: Staging,
    /// The textures hold a picture (in SHADER_READ_ONLY layout).
    filled: bool,
    full_range: bool,
    matrix: Matrix,
}

/// The HUD's texture. It only grows; the bitmap sits in its top-left part.
struct HudTex {
    tex: Texture,
    staging: Staging,
    cap: (u32, u32),
    /// The bitmap: where it goes and its size. None hides it.
    shown: Option<(i32, i32, u32, u32)>,
    /// The staging memory holds a bitmap the texture doesn't have yet.
    dirty: bool,
    /// The texture holds a bitmap (in SHADER_READ_ONLY layout).
    filled: bool,
}

/// What `Gpu::draw` should render as the video picture.
enum DrawSource<'a> {
    /// Redraw the last picture (e.g. after resize or HUD change).
    Keep,
    /// Upload planar I420 frame from host memory and draw it.
    Cpu(&'a Frame),
    /// Sample NV12 images already sitting on our shared Vulkan device (zero
    /// readback / zero re-upload).
    Gpu(GpuPicture),
}

struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_fn: ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    pdev: vk::PhysicalDevice,
    queue_family: u32,
    t1_capable: bool,
    shader_float16: bool,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    device: ash::Device,
    queue: vk::Queue,
    swap_fn: ash::khr::swapchain::Device,
    format: vk::SurfaceFormatKHR,
    present_mode: vk::PresentModeKHR,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    nv12_set_layout: vk::DescriptorSetLayout,
    nv12_layout: vk::PipelineLayout,
    nv12_pipeline: vk::Pipeline,
    hud_set_layout: vk::DescriptorSetLayout,
    hud_layout: vk::PipelineLayout,
    hud_pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    nv12_set: vk::DescriptorSet,
    hud_set: vk::DescriptorSet,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    acquired: vk::Semaphore,
    chain: Option<Chain>,
    planes: Option<Planes>,
    /// The NV12 GPU picture currently bound to `nv12_set` (if any), and
    /// whether the last picture shown came from `Gpu` rather than `Cpu`.
    nv12_bound: Option<(vk::ImageView, vk::ImageView)>,
    last_gpu: Option<GpuPicture>,
    last_draw_used_t1: bool,
    hud: Option<HudTex>,
    /// A new HUD bitmap (Some(None): none) for the next draw to take.
    hud_pending: Option<Option<Bitmap>>,
}

impl Gpu {
    fn new(display: *mut c_void, child: *mut c_void) -> Result<Gpu> {
        // SAFETY: loading the system Vulkan loader.
        let entry = unsafe { ash::Entry::load()? };
        let exts = [
            ash::khr::surface::NAME.as_ptr(),
            ash::khr::wayland_surface::NAME.as_ptr(),
        ];
        // Request Vulkan 1.2 so T1 can share this device (zero-readback),
        // falling back to 1.1 on older loaders.
        let instance = unsafe {
            let app12 = vk::ApplicationInfo::default()
                .application_name(c"ps-streaming")
                .api_version(vk::API_VERSION_1_2);
            entry
                .create_instance(
                    &vk::InstanceCreateInfo::default()
                        .application_info(&app12)
                        .enabled_extension_names(&exts),
                    None,
                )
                .or_else(|_| {
                    let app11 = vk::ApplicationInfo::default()
                        .application_name(c"ps-streaming")
                        .api_version(vk::API_VERSION_1_1);
                    entry.create_instance(
                        &vk::InstanceCreateInfo::default()
                            .application_info(&app11)
                            .enabled_extension_names(&exts),
                        None,
                    )
                })?
        };
        let surface_fn = ash::khr::surface::Instance::new(&entry, &instance);
        let wayland_fn = ash::khr::wayland_surface::Instance::new(&entry, &instance);
        // SAFETY: display and child are live Wayland objects.
        let surface = unsafe {
            wayland_fn.create_wayland_surface(
                &vk::WaylandSurfaceCreateInfoKHR::default()
                    .display(display.cast())
                    .surface(child.cast()),
                None,
            )?
        };

        let mut chosen = None;
        // SAFETY: plain queries on a live instance.
        for pdev in unsafe { instance.enumerate_physical_devices()? } {
            let props = unsafe { instance.get_physical_device_properties(pdev) };
            if props.device_type == vk::PhysicalDeviceType::CPU {
                continue;
            }
            let families = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            for (i, f) in families.iter().enumerate() {
                let present = unsafe {
                    surface_fn.get_physical_device_surface_support(pdev, i as u32, surface)?
                };
                if present && f.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                    let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) };
                    log::info!("video on {}", name.to_string_lossy());
                    chosen = Some((pdev, i as u32, f.queue_flags, props.api_version));
                    break;
                }
            }
            if chosen.is_some() {
                break;
            }
        }
        let (pdev, family, queue_flags, api_version) =
            chosen.context("no GPU can show video in this window")?;
        let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };

        // Check if this device + queue can also run T1 compute shaders directly.
        let is_vk12 = vk::api_version_major(api_version) > 1
            || (vk::api_version_major(api_version) == 1 && vk::api_version_minor(api_version) >= 2);
        let has_push = is_vk12
            && queue_flags.contains(vk::QueueFlags::COMPUTE)
            && unsafe { instance.enumerate_device_extension_properties(pdev) }
                .map(|list| {
                    list.iter()
                        .any(|e| e.extension_name_as_c_str() == Ok(ash::khr::push_descriptor::NAME))
                })
                .unwrap_or(false);
        let mut vk12_feats = vk::PhysicalDeviceVulkan12Features::default();
        let mut feats2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut vk12_feats);
        let (t1_capable, shader_float16) = if has_push {
            // SAFETY: Vulkan 1.2 device supports get_physical_device_features2.
            unsafe { instance.get_physical_device_features2(pdev, &mut feats2) };
            let ext_fmt = feats2.features.shader_storage_image_extended_formats != 0;
            (ext_fmt, ext_fmt && vk12_feats.shader_float16 != 0)
        } else {
            (false, false)
        };

        let priorities = [1.0];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)];
        let mut dev_exts = vec![ash::khr::swapchain::NAME.as_ptr()];
        if t1_capable {
            dev_exts.push(ash::khr::push_descriptor::NAME.as_ptr());
        }
        let enabled_features =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(t1_capable);
        let mut enabled_vk12 =
            vk::PhysicalDeviceVulkan12Features::default().shader_float16(shader_float16);
        let mut dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&dev_exts)
            .enabled_features(&enabled_features);
        if t1_capable {
            dev_info = dev_info.push_next(&mut enabled_vk12);
        }
        // SAFETY: valid create info with features checked above.
        let device = unsafe { instance.create_device(pdev, &dev_info, None)? };
        let queue = unsafe { device.get_device_queue(family, 0) };
        let swap_fn = ash::khr::swapchain::Device::new(&instance, &device);

        // SAFETY: plain queries.
        let formats = unsafe { surface_fn.get_physical_device_surface_formats(pdev, surface)? };
        // Not an sRGB format: the shader's output is already gamma-encoded.
        let format = formats
            .iter()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
            .or_else(|| {
                formats
                    .iter()
                    .find(|f| f.format == vk::Format::R8G8B8A8_UNORM)
            })
            .or_else(|| formats.first())
            .copied()
            .context("the window offers no formats")?;
        let modes = unsafe { surface_fn.get_physical_device_surface_present_modes(pdev, surface)? };
        // Mailbox never blocks on a hidden window, and shows the newest
        // picture at the next refresh.
        let present_mode = [vk::PresentModeKHR::MAILBOX, vk::PresentModeKHR::IMMEDIATE]
            .into_iter()
            .find(|m| modes.contains(m))
            .unwrap_or(vk::PresentModeKHR::FIFO);

        let mut gpu = Gpu {
            _entry: entry,
            instance,
            surface_fn,
            surface,
            pdev,
            queue_family: family,
            t1_capable,
            shader_float16,
            mem_props,
            device,
            queue,
            swap_fn,
            format,
            present_mode,
            render_pass: vk::RenderPass::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            nv12_set_layout: vk::DescriptorSetLayout::null(),
            nv12_layout: vk::PipelineLayout::null(),
            nv12_pipeline: vk::Pipeline::null(),
            hud_set_layout: vk::DescriptorSetLayout::null(),
            hud_layout: vk::PipelineLayout::null(),
            hud_pipeline: vk::Pipeline::null(),
            sampler: vk::Sampler::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            nv12_set: vk::DescriptorSet::null(),
            hud_set: vk::DescriptorSet::null(),
            cmd_pool: vk::CommandPool::null(),
            cmd: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            acquired: vk::Semaphore::null(),
            chain: None,
            planes: None,
            nv12_bound: None,
            last_gpu: None,
            last_draw_used_t1: false,
            hud: None,
            hud_pending: None,
        };
        // On failure, destroy what was made.
        if let Err(e) = gpu.make_pipeline(family) {
            gpu.destroy();
            return Err(e);
        }
        Ok(gpu)
    }

    fn make_pipeline(&mut self, family: u32) -> Result<()> {
        let d = &self.device;
        // SAFETY: all create infos below are valid and reference live objects.
        unsafe {
            let attachment = [vk::AttachmentDescription::default()
                .format(self.format.format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
            let color_ref = [vk::AttachmentReference::default()
                .attachment(0)
                .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
            let subpass = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&color_ref)];
            // The acquire semaphore is waited at COLOR_ATTACHMENT_OUTPUT; the
            // layout change must wait for it too.
            let dep = [vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
            self.render_pass = d.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachment)
                    .subpasses(&subpass)
                    .dependencies(&dep),
                None,
            )?;

            self.sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let bindings: Vec<_> = (0..3)
                .map(|i| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(i)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                })
                .collect();
            self.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                .size(64)];
            let set_layouts = [self.set_layout];
            self.layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push),
                None,
            )?;
            let nv12_bindings: Vec<_> = (0..2)
                .map(|i| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(i)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                })
                .collect();
            self.nv12_set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&nv12_bindings),
                None,
            )?;
            let nv12_set_layouts = [self.nv12_set_layout];
            self.nv12_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&nv12_set_layouts)
                    .push_constant_ranges(&push),
                None,
            )?;
            // The HUD: one texture, and how much of it the bitmap uses.
            let hud_binding = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            self.hud_set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&hud_binding),
                None,
            )?;
            let hud_push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                .size(8)];
            let hud_set_layouts = [self.hud_set_layout];
            self.hud_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&hud_set_layouts)
                    .push_constant_ranges(&hud_push),
                None,
            )?;
            let sizes = [vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(6)];
            self.pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(3)
                    .pool_sizes(&sizes),
                None,
            )?;
            let sets = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.pool)
                    .set_layouts(&[self.set_layout, self.nv12_set_layout, self.hud_set_layout]),
            )?;
            (self.set, self.nv12_set, self.hud_set) = (sets[0], sets[1], sets[2]);

            let module = |spv: &[u8]| -> Result<vk::ShaderModule> {
                let code = ash::util::read_spv(&mut Cursor::new(spv))?;
                Ok(d.create_shader_module(
                    &vk::ShaderModuleCreateInfo::default().code(&code),
                    None,
                )?)
            };
            let vs = module(VERT_SPV)?;
            let fs = module(FRAG_SPV)?;
            let nv12_fs = module(NV12_FRAG_SPV)?;
            let hud_fs = module(HUD_FRAG_SPV)?;
            let video = self.triangle_pipeline(self.layout, vs, fs, false);
            let nv12 = self.triangle_pipeline(self.nv12_layout, vs, nv12_fs, false);
            let hud = self.triangle_pipeline(self.hud_layout, vs, hud_fs, true);
            for m in [vs, fs, nv12_fs, hud_fs] {
                d.destroy_shader_module(m, None);
            }
            // Whatever was made, for destroy() on failure.
            self.pipeline = *video.as_ref().unwrap_or(&vk::Pipeline::null());
            self.nv12_pipeline = *nv12.as_ref().unwrap_or(&vk::Pipeline::null());
            self.hud_pipeline = *hud.as_ref().unwrap_or(&vk::Pipeline::null());
            video?;
            nv12?;
            hud?;

            self.cmd_pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            self.cmd = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .command_buffer_count(1),
            )?[0];
            self.fence = d.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )?;
            self.acquired = d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
        }
        Ok(())
    }

    /// A pipeline that draws one triangle covering the viewport
    /// (video.vert), opaque or blended (premultiplied alpha).
    fn triangle_pipeline(
        &self,
        layout: vk::PipelineLayout,
        vs: vk::ShaderModule,
        fs: vk::ShaderModule,
        blend: bool,
    ) -> Result<vk::Pipeline> {
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fs)
                .name(c"main"),
        ];
        let vertex = vk::PipelineVertexInputStateCreateInfo::default();
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let mut attachment = vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        if blend {
            attachment = attachment
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD);
        }
        let attachments = [attachment];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
        let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
        let info = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&blend)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(self.render_pass)];
        // SAFETY: the infos are valid and reference live objects.
        let pipelines = unsafe {
            self.device
                .create_graphics_pipelines(vk::PipelineCache::null(), &info, None)
        };
        Ok(pipelines.map_err(|(_, e)| e)?[0])
    }

    fn make_texture(&self, format: vk::Format, width: u32, height: u32) -> Result<Texture> {
        let d = &self.device;
        // SAFETY: valid create infos; on failure, what was made is destroyed.
        unsafe {
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let mut t = Texture {
                image,
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
            };
            let made = (|| -> Result<()> {
                let req = d.get_image_memory_requirements(image);
                t.memory = d.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(self.memory_type(
                            req.memory_type_bits,
                            vk::MemoryPropertyFlags::DEVICE_LOCAL,
                        )?),
                    None,
                )?;
                d.bind_image_memory(image, t.memory, 0)?;
                t.view = d.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(color_range()),
                    None,
                )?;
                Ok(())
            })();
            if let Err(e) = made {
                self.destroy_texture(&t);
                return Err(e);
            }
            Ok(t)
        }
    }

    fn destroy_texture(&self, t: &Texture) {
        // SAFETY: not in use (callers wait); null handles are ignored.
        unsafe {
            self.device.destroy_image_view(t.view, None);
            self.device.destroy_image(t.image, None);
            self.device.free_memory(t.memory, None);
        }
    }

    fn make_staging(&self, bytes: u64) -> Result<Staging> {
        let d = &self.device;
        // SAFETY: valid create infos; on failure, what was made is destroyed.
        unsafe {
            let buffer = d.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes.max(1))
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )?;
            let mut s = Staging {
                buffer,
                memory: vk::DeviceMemory::null(),
                mapped: std::ptr::null_mut(),
            };
            let made = (|| -> Result<()> {
                let req = d.get_buffer_memory_requirements(buffer);
                s.memory = d.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(self.memory_type(
                            req.memory_type_bits,
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )?),
                    None,
                )?;
                d.bind_buffer_memory(buffer, s.memory, 0)?;
                s.mapped = d
                    .map_memory(s.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?
                    .cast();
                Ok(())
            })();
            if let Err(e) = made {
                self.destroy_staging(&s);
                return Err(e);
            }
            Ok(s)
        }
    }

    fn destroy_staging(&self, s: &Staging) {
        // SAFETY: not in use (callers wait); null handles are ignored.
        unsafe {
            if !s.mapped.is_null() {
                self.device.unmap_memory(s.memory);
            }
            self.device.destroy_buffer(s.buffer, None);
            self.device.free_memory(s.memory, None);
        }
    }

    /// Points a descriptor set's bindings 0.. at these views.
    fn bind_textures(
        &self,
        set: vk::DescriptorSet,
        views: &[vk::ImageView],
        layout: vk::ImageLayout,
    ) {
        let infos: Vec<[vk::DescriptorImageInfo; 1]> = views
            .iter()
            .map(|&v| {
                [vk::DescriptorImageInfo::default()
                    .sampler(self.sampler)
                    .image_view(v)
                    .image_layout(layout)]
            })
            .collect();
        let writes: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(i, info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(i as u32)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(info)
            })
            .collect();
        // SAFETY: the set is not in use (callers wait for the fence/device).
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Result<u32> {
        (0..self.mem_props.memory_type_count)
            .find(|&i| {
                bits & (1 << i) != 0
                    && self.mem_props.memory_types[i as usize]
                        .property_flags
                        .contains(want)
            })
            .context("no suitable GPU memory")
    }

    fn make_chain(&mut self, width: u32, height: u32) -> Result<()> {
        // SAFETY: the device is idle (callers wait), so the old chain's
        // objects are unused.
        unsafe {
            self.device.device_wait_idle()?;
            let caps = self
                .surface_fn
                .get_physical_device_surface_capabilities(self.pdev, self.surface)?;
            let extent = if caps.current_extent.width != u32::MAX {
                caps.current_extent
            } else {
                vk::Extent2D {
                    width: width.clamp(
                        caps.min_image_extent.width,
                        caps.max_image_extent.width.max(1),
                    ),
                    height: height.clamp(
                        caps.min_image_extent.height,
                        caps.max_image_extent.height.max(1),
                    ),
                }
            };
            let mut count = caps.min_image_count.max(3);
            if caps.max_image_count != 0 {
                count = count.min(caps.max_image_count);
            }
            let alpha = if caps
                .supported_composite_alpha
                .contains(vk::CompositeAlphaFlagsKHR::OPAQUE)
            {
                vk::CompositeAlphaFlagsKHR::OPAQUE
            } else {
                vk::CompositeAlphaFlagsKHR::INHERIT
            };
            let old = self.chain.take();
            let handle = self.swap_fn.create_swapchain(
                &vk::SwapchainCreateInfoKHR::default()
                    .surface(self.surface)
                    .min_image_count(count)
                    .image_format(self.format.format)
                    .image_color_space(self.format.color_space)
                    .image_extent(extent)
                    .image_array_layers(1)
                    .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
                    .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
                    .composite_alpha(alpha)
                    .present_mode(self.present_mode)
                    .clipped(true)
                    .old_swapchain(old.as_ref().map_or(vk::SwapchainKHR::null(), |c| c.handle)),
                None,
            );
            if let Some(old) = old {
                self.destroy_chain(old);
            }
            let handle = handle?;
            let images = self.swap_fn.get_swapchain_images(handle)?;
            let mut chain = Chain {
                handle,
                extent,
                views: Vec::new(),
                framebuffers: Vec::new(),
                rendered: Vec::new(),
            };
            for &image in &images {
                let view = self.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(self.format.format)
                        .subresource_range(color_range()),
                    None,
                )?;
                chain.views.push(view);
                let attachments = [view];
                chain.framebuffers.push(
                    self.device.create_framebuffer(
                        &vk::FramebufferCreateInfo::default()
                            .render_pass(self.render_pass)
                            .attachments(&attachments)
                            .width(extent.width)
                            .height(extent.height)
                            .layers(1),
                        None,
                    )?,
                );
                chain.rendered.push(
                    self.device
                        .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?,
                );
            }
            self.chain = Some(chain);
        }
        Ok(())
    }

    fn destroy_chain(&self, chain: Chain) {
        // SAFETY: the device is idle; these belong to the chain.
        unsafe {
            for f in chain.framebuffers {
                self.device.destroy_framebuffer(f, None);
            }
            for v in chain.views {
                self.device.destroy_image_view(v, None);
            }
            for s in chain.rendered {
                self.device.destroy_semaphore(s, None);
            }
            self.swap_fn.destroy_swapchain(chain.handle, None);
        }
    }

    fn make_planes(&mut self, frame: &Frame) -> Result<()> {
        // SAFETY: plain wait; after it the old planes are unused.
        unsafe { self.device.device_wait_idle()? };
        if let Some(old) = self.planes.take() {
            self.destroy_planes(old);
        }
        let (cw, ch) = frame.chroma();
        let dims = [(frame.width, frame.height), (cw, ch), (cw, ch)];
        let mut tex = Vec::new();
        let staging = (|| {
            for &(w, h) in &dims {
                tex.push(self.make_texture(vk::Format::R8_UNORM, w, h)?);
            }
            self.make_staging(dims.iter().map(|&(w, h)| u64::from(w) * u64::from(h)).sum())
        })();
        let staging = match staging {
            Ok(s) => s,
            Err(e) => {
                for t in &tex {
                    self.destroy_texture(t);
                }
                return Err(e);
            }
        };
        let views: Vec<_> = tex.iter().map(|t| t.view).collect();
        self.bind_textures(self.set, &views, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        self.planes = Some(Planes {
            width: frame.width,
            height: frame.height,
            tex,
            staging,
            filled: false,
            full_range: frame.full_range,
            matrix: frame.matrix,
        });
        Ok(())
    }

    fn destroy_planes(&self, p: Planes) {
        self.destroy_staging(&p.staging);
        for t in &p.tex {
            self.destroy_texture(t);
        }
    }

    /// Room for the HUD's bitmap; keeps what fits.
    fn make_hud(&mut self, width: u32, height: u32) -> Result<()> {
        // SAFETY: plain wait; after it the old texture is unused.
        unsafe { self.device.device_wait_idle()? };
        if let Some(old) = self.hud.take() {
            self.destroy_texture(&old.tex);
            self.destroy_staging(&old.staging);
        }
        let tex = self.make_texture(vk::Format::R8G8B8A8_UNORM, width, height)?;
        let staging = match self.make_staging(u64::from(width) * u64::from(height) * 4) {
            Ok(s) => s,
            Err(e) => {
                self.destroy_texture(&tex);
                return Err(e);
            }
        };
        self.bind_textures(
            self.hud_set,
            &[tex.view],
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        self.hud = Some(HudTex {
            tex,
            staging,
            cap: (width, height),
            shown: None,
            dirty: false,
            filled: false,
        });
        Ok(())
    }

    /// Takes a new HUD bitmap into staging memory, for draw to copy. Only
    /// after the fence: nothing reads the memory then.
    fn take_hud_bitmap(&mut self) -> Result<()> {
        let Some(change) = self.hud_pending.take() else {
            return Ok(());
        };
        let Some(bmp) = change else {
            if let Some(h) = self.hud.as_mut() {
                h.shown = None;
            }
            return Ok(());
        };
        let (cw, ch) = self.hud.as_ref().map_or((0, 0), |h| h.cap);
        if cw < bmp.width || ch < bmp.height {
            // Spare width for longer numbers, so it isn't remade each time.
            self.make_hud(cw.max(bmp.width + 64), ch.max(bmp.height))?;
        }
        let h = self.hud.as_mut().expect("made above");
        // SAFETY: staging holds cap.0 × cap.1 pixels, at least the bitmap's.
        unsafe {
            std::ptr::copy_nonoverlapping(bmp.pixels.as_ptr(), h.staging.mapped, bmp.pixels.len())
        };
        h.shown = Some((bmp.x, bmp.y, bmp.width, bmp.height));
        h.dirty = true;
        Ok(())
    }

    fn run(
        &mut self,
        plane: &Plane,
        queue: &mut wayland_client::EventQueue<State>,
        state: &mut State,
        conn: &Connection,
        viewport: &WpViewport,
    ) -> Result<()> {
        let fd = conn.backend().poll_fd().as_raw_fd();
        let mut current: Option<(u32, u32, f32)> = None;
        let mut redraw = false;
        // Reads the fonts now, while the console is still logging us in.
        let started = std::time::Instant::now();
        let mut painter = hud::Painter::new();
        log::debug!("HUD fonts read in {:?}", started.elapsed());
        let mut hud_now: Option<Hud> = None;
        let mut repaint = false;
        // T1 too: share our Vulkan device for zero-readback NV12 rendering when
        // supported, falling back to a standalone device otherwise.
        let initial_synth = plane.synthesis();
        let maker = match initial_synth {
            Synthesis::Off => None,
            mode => {
                let started = Instant::now();
                let shared_gpu = if self.t1_capable && std::env::var_os("PS_VK_DEVICE").is_none() {
                    // SAFETY: our Vulkan handles outlive `synth` (dropped below
                    // before `gpu.destroy()`).
                    unsafe {
                        interp::Gpu::from_shared(
                            self.instance.clone(),
                            self.pdev,
                            self.device.clone(),
                            self.queue,
                            self.queue_family,
                            self.shader_float16,
                        )
                    }
                    .ok()
                } else {
                    None
                };
                let made = match shared_gpu {
                    Some(g) => T1Maker::with_shared(g, plane.expect)
                        .or_else(|_| T1Maker::new(plane.expect)),
                    None => T1Maker::new(plane.expect),
                };
                match made {
                    Ok(m) => {
                        log::info!(
                            "frame synthesis: {mode:?}, T1 on {} ({}), set up in {:?}",
                            m.device(),
                            if m.is_shared() {
                                "zero-readback"
                            } else {
                                "host-copy"
                            },
                            started.elapsed()
                        );
                        Some(m)
                    }
                    Err(e) => {
                        log::warn!("frame synthesis off: T1 won't start: {e:#}");
                        None
                    }
                }
            }
        };
        let mut synth = Synth::new(initial_synth, maker);
        while !plane.stop.load(Ordering::Acquire) {
            pump(queue, state, fd)?;
            apply_output_refresh(state, plane);
            synth.set_mode(plane.synthesis());
            let size = *lock(&plane.size);
            if let Some((lw, lh, scale)) = size
                && (self.chain.is_none() || current != size)
            {
                let pw = ((lw as f32) * scale).round().max(1.0) as u32;
                let ph = ((lh as f32) * scale).round().max(1.0) as u32;
                self.make_chain(pw, ph)?;
                viewport.set_destination(lw.max(1) as i32, lh.max(1) as i32);
                current = size;
                redraw = true;
                repaint = true;
            }
            if let Some(hud) = plane.take_hud()
                && hud != hud_now
            {
                hud_now = hud;
                repaint = true;
            }
            if repaint && let Some((_, _, scale)) = current {
                repaint = false;
                self.hud_pending = Some(hud_now.as_ref().map(|h| painter.paint(h, scale)));
                redraw = true;
            }
            if self.last_draw_used_t1 {
                // Ensure the previous draw finished sampling T1's NV12 images
                // before T1 compute shaders can overwrite them.
                // SAFETY: `self.fence` is a live fence owned by this device.
                unsafe { self.device.wait_for_fences(&[self.fence], true, u64::MAX)? };
                self.last_draw_used_t1 = false;
            }
            // No size yet: nothing to show on.
            let out = next_picture(plane, &mut synth, self.chain.is_some());
            plane.set_synth_cost(synth.cost(plane));
            if self.chain.is_none() {
                continue;
            }
            if synth.made_gpu().is_none() && self.last_gpu.is_some() {
                // T1 stopped or resized out from under us: don't sample old views.
                self.last_gpu = None;
                self.nv12_bound = None;
            }
            let source = match &out {
                Out::Nothing => DrawSource::Keep,
                Out::Real(f) => match synth.kept_gpu(f.seq) {
                    Some(gpu_pic) => DrawSource::Gpu(gpu_pic),
                    None => DrawSource::Cpu(f),
                },
                Out::Made => match synth.made_gpu() {
                    Some(gpu_pic) => DrawSource::Gpu(gpu_pic),
                    None => DrawSource::Cpu(synth.made()),
                },
            };
            let has_picture = !matches!(source, DrawSource::Keep);
            if !has_picture && !redraw {
                continue;
            }
            match self.draw(source)? {
                Drawn::Shown => {
                    redraw = false;
                    if matches!(out, Out::Made) {
                        plane.made.fetch_add(1, Ordering::Relaxed);
                    }
                    if has_picture {
                        plane.note_shown();
                    }
                    if has_picture && plane.presented.fetch_add(1, Ordering::Release) == 0 {
                        let ext = self.chain.as_ref().map(|c| c.extent).unwrap_or_default();
                        log::info!(
                            "first picture on screen ({}x{}, {:?})",
                            ext.width,
                            ext.height,
                            self.present_mode
                        );
                    }
                }
                Drawn::OutOfDate => {
                    current = None;
                    redraw = true;
                }
            }
            conn.flush()?;
            if let Out::Real(f) = out {
                synth.after_real(&f);
                plane.give_back(f);
            }
        }
        // Finish and drop T1 before destroying the shared Vulkan device.
        synth.finish_gpu();
        let made = synth.counts;
        drop(synth);
        self.last_gpu = None;
        self.nv12_bound = None;
        // SAFETY: wait before the caller destroys everything.
        unsafe { self.device.device_wait_idle()? };
        log::info!(
            "video: {} pictures shown ({} made: {} in between, {} predicted), {} replaced before they could be",
            plane.presented.load(Ordering::Relaxed),
            plane.made.load(Ordering::Relaxed),
            made.between,
            made.predicted,
            plane.skipped.load(Ordering::Relaxed)
        );
        Ok(())
    }

    fn draw(&mut self, source: DrawSource<'_>) -> Result<Drawn> {
        let d = self.device.clone();
        // SAFETY: one command buffer, guarded by the fence; all handles live.
        unsafe {
            d.wait_for_fences(&[self.fence], true, u64::MAX)?;
            let cpu_frame = match source {
                DrawSource::Keep => None,
                DrawSource::Cpu(f) => {
                    self.last_gpu = None;
                    if self
                        .planes
                        .as_ref()
                        .is_none_or(|p| p.width != f.width || p.height != f.height)
                    {
                        self.make_planes(f)?;
                    }
                    Some(f)
                }
                DrawSource::Gpu(pic) => {
                    let pair = (pic.y_view, pic.uv_view);
                    if self.nv12_bound != Some(pair) {
                        self.bind_textures(
                            self.nv12_set,
                            &[pic.y_view, pic.uv_view],
                            vk::ImageLayout::GENERAL,
                        );
                        self.nv12_bound = Some(pair);
                    }
                    self.last_gpu = Some(pic);
                    None
                }
            };
            self.take_hud_bitmap()?;
            let chain = self.chain.as_ref().unwrap();
            let index = match self.swap_fn.acquire_next_image(
                chain.handle,
                1_000_000_000,
                self.acquired,
                vk::Fence::null(),
            ) {
                Ok((i, _)) => i as usize,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::TIMEOUT) => {
                    return Ok(Drawn::OutOfDate);
                }
                Err(e) => bail!("acquire: {e}"),
            };
            d.reset_fences(&[self.fence])?;
            let cmd = self.cmd;
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            if let (Some(f), Some(p)) = (cpu_frame, self.planes.as_mut()) {
                let mut offset = 0usize;
                for src in [&f.y, &f.u, &f.v] {
                    std::ptr::copy_nonoverlapping(
                        src.as_ptr(),
                        p.staging.mapped.add(offset),
                        src.len(),
                    );
                    offset += src.len();
                }
                p.full_range = f.full_range;
                p.matrix = f.matrix;
                let to_dst: Vec<_> = p
                    .tex
                    .iter()
                    .map(|t| to_transfer(t.image, p.filled))
                    .collect();
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_dst,
                );
                let (cw, ch) = f.chroma();
                let dims = [(f.width, f.height), (cw, ch), (cw, ch)];
                let mut offset = 0u64;
                for (i, &(w, h)) in dims.iter().enumerate() {
                    let copy = vk::BufferImageCopy::default()
                        .buffer_offset(offset)
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .layer_count(1),
                        )
                        .image_extent(vk::Extent3D {
                            width: w,
                            height: h,
                            depth: 1,
                        });
                    d.cmd_copy_buffer_to_image(
                        cmd,
                        p.staging.buffer,
                        p.tex[i].image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[copy],
                    );
                    offset += u64::from(w) * u64::from(h);
                }
                let to_read: Vec<_> = p.tex.iter().map(|t| to_sampled(t.image)).collect();
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_read,
                );
                p.filled = true;
            }
            if let Some(h) = self.hud.as_mut().filter(|h| h.dirty)
                && let Some((_, _, w, hh)) = h.shown
            {
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_transfer(h.tex.image, h.filled)],
                );
                let copy = vk::BufferImageCopy::default()
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_extent(vk::Extent3D {
                        width: w,
                        height: hh,
                        depth: 1,
                    });
                d.cmd_copy_buffer_to_image(
                    cmd,
                    h.staging.buffer,
                    h.tex.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[copy],
                );
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_sampled(h.tex.image)],
                );
                h.dirty = false;
                h.filled = true;
            }

            let ext = chain.extent;
            let clear = [vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            }];
            d.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(chain.framebuffers[index])
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D::default(),
                        extent: ext,
                    })
                    .clear_values(&clear),
                vk::SubpassContents::INLINE,
            );
            if let Some(g) = self.last_gpu {
                let (x, y, w, h) = fit(g.width, g.height, ext.width, ext.height);
                d.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport {
                        x,
                        y,
                        width: w,
                        height: h,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                d.cmd_set_scissor(
                    cmd,
                    0,
                    &[vk::Rect2D {
                        offset: vk::Offset2D::default(),
                        extent: ext,
                    }],
                );
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.nv12_pipeline);
                d.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.nv12_layout,
                    0,
                    &[self.nv12_set],
                    &[],
                );
                let m = yuv_to_rgb(g.matrix, g.full_range);
                let bytes: Vec<u8> = m.iter().flat_map(|v| v.to_ne_bytes()).collect();
                d.cmd_push_constants(
                    cmd,
                    self.nv12_layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &bytes,
                );
                d.cmd_draw(cmd, 3, 1, 0, 0);
                self.last_draw_used_t1 = true;
            } else if let Some(p) = self.planes.as_ref().filter(|p| p.filled) {
                let (x, y, w, h) = fit(p.width, p.height, ext.width, ext.height);
                d.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport {
                        x,
                        y,
                        width: w,
                        height: h,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                d.cmd_set_scissor(
                    cmd,
                    0,
                    &[vk::Rect2D {
                        offset: vk::Offset2D::default(),
                        extent: ext,
                    }],
                );
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
                d.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.layout,
                    0,
                    &[self.set],
                    &[],
                );
                let m = yuv_to_rgb(p.matrix, p.full_range);
                let bytes: Vec<u8> = m.iter().flat_map(|v| v.to_ne_bytes()).collect();
                d.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::FRAGMENT, 0, &bytes);
                d.cmd_draw(cmd, 3, 1, 0, 0);
                self.last_draw_used_t1 = false;
            }
            if let Some(h) = self.hud.as_ref().filter(|h| h.filled)
                && let Some((x, y, w, hh)) = h.shown
            {
                d.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport {
                        x: x as f32,
                        y: y as f32,
                        width: w as f32,
                        height: hh as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                d.cmd_set_scissor(
                    cmd,
                    0,
                    &[vk::Rect2D {
                        offset: vk::Offset2D::default(),
                        extent: ext,
                    }],
                );
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.hud_pipeline);
                d.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.hud_layout,
                    0,
                    &[self.hud_set],
                    &[],
                );
                let used = [w as f32 / h.cap.0 as f32, hh as f32 / h.cap.1 as f32];
                let bytes: Vec<u8> = used.iter().flat_map(|v| v.to_ne_bytes()).collect();
                d.cmd_push_constants(
                    cmd,
                    self.hud_layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &bytes,
                );
                d.cmd_draw(cmd, 3, 1, 0, 0);
            }
            d.cmd_end_render_pass(cmd);
            d.end_command_buffer(cmd)?;

            let waits = [self.acquired];
            let stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
            let signals = [chain.rendered[index]];
            let bufs = [cmd];
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default()
                    .wait_semaphores(&waits)
                    .wait_dst_stage_mask(&stages)
                    .command_buffers(&bufs)
                    .signal_semaphores(&signals)],
                self.fence,
            )?;
            let chains = [chain.handle];
            let indices = [index as u32];
            match self.swap_fn.queue_present(
                self.queue,
                &vk::PresentInfoKHR::default()
                    .wait_semaphores(&signals)
                    .swapchains(&chains)
                    .image_indices(&indices),
            ) {
                // Suboptimal still showed. Mesa says so on Wayland whenever
                // the compositor would prefer other buffers; rebuilding for it
                // every frame would cost more than it saves.
                Ok(_) => Ok(Drawn::Shown),
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(Drawn::OutOfDate),
                Err(e) => bail!("present: {e}"),
            }
        }
    }

    fn destroy(&mut self) {
        // SAFETY: after wait_idle nothing is in use; null handles are ignored.
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Some(c) = self.chain.take() {
                self.destroy_chain(c);
            }
            if let Some(p) = self.planes.take() {
                self.destroy_planes(p);
            }
            if let Some(h) = self.hud.take() {
                self.destroy_texture(&h.tex);
                self.destroy_staging(&h.staging);
            }
            let d = &self.device;
            d.destroy_semaphore(self.acquired, None);
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.cmd_pool, None);
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline(self.nv12_pipeline, None);
            d.destroy_pipeline(self.hud_pipeline, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_pipeline_layout(self.nv12_layout, None);
            d.destroy_pipeline_layout(self.hud_layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
            d.destroy_descriptor_set_layout(self.nv12_set_layout, None);
            d.destroy_descriptor_set_layout(self.hud_set_layout, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_render_pass(self.render_pass, None);
            d.destroy_device(None);
            self.surface_fn.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}

enum Drawn {
    Shown,
    /// The window changed size; rebuild the swapchain and draw again.
    OutOfDate,
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

/// Before copying into a texture; `filled` if it holds something already.
fn to_transfer(image: vk::Image, filled: bool) -> vk::ImageMemoryBarrier<'static> {
    let old = if filled {
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
    } else {
        vk::ImageLayout::UNDEFINED
    };
    vk::ImageMemoryBarrier::default()
        .old_layout(old)
        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .src_access_mask(vk::AccessFlags::SHADER_READ)
        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(color_range())
}

/// After copying: ready for the fragment shader.
fn to_sampled(image: vk::Image) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .dst_access_mask(vk::AccessFlags::SHADER_READ)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(color_range())
}

/// The largest rectangle of the picture's shape that fits the window,
/// centred: black bars instead of stretching.
fn fit(pw: u32, ph: u32, w: u32, h: u32) -> (f32, f32, f32, f32) {
    let (pw, ph, w, h) = (pw as f32, ph as f32, w as f32, h as f32);
    let scale = (w / pw).min(h / ph);
    let (vw, vh) = ((pw * scale).round(), (ph * scale).round());
    (((w - vw) / 2.0).floor(), ((h - vh) / 2.0).floor(), vw, vh)
}

/// Column-major 4×4 matrix from (Y, U, V, 1) as sampled (0..1) to RGB.
fn yuv_to_rgb(matrix: Matrix, full_range: bool) -> [f32; 16] {
    // R = Y + kr·V; G = Y + kgu·U + kgv·V; B = Y + kb·U.
    let (kr, kgu, kgv, kb) = match matrix {
        Matrix::Bt601 => (1.402, -0.344_136, -0.714_136, 1.772),
        Matrix::Bt709 => (1.5748, -0.187_324, -0.468_124, 1.8556),
        Matrix::Bt2020 => (1.4746, -0.164_553, -0.571_353, 1.8814),
    };
    let (ys, yo, cs, co) = if full_range {
        (1.0, 0.0, 1.0, -128.0 / 255.0)
    } else {
        (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0, -128.0 / 224.0)
    };
    // rgb = A · (ys·Y + yo, cs·U + co, cs·V + co).
    let a = [[1.0, 0.0, kr], [1.0, kgu, kgv], [1.0, kb, 0.0]];
    let mut m = [0.0f32; 16];
    for row in 0..3 {
        m[row] = a[row][0] * ys; // Y column
        m[4 + row] = a[row][1] * cs; // U column
        m[8 + row] = a[row][2] * cs; // V column
        m[12 + row] = a[row][0] * yo + (a[row][1] + a[row][2]) * co;
    }
    m[15] = 1.0;
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes nothing, but says where a made picture sits: `seq` in halves.
    struct Where;

    impl Maker for Where {
        fn keep(&mut self, _: u64, _: &Frame) -> Result<()> {
            Ok(())
        }
        fn make(&mut self, a: u64, b: u64, t: f32, out: &mut Frame) -> Result<()> {
            out.seq = ((a as f64 + f64::from(t) * (b - a) as f64) * 2.0).round() as u64;
            Ok(())
        }
    }

    /// The console sends `count` pictures, `fps` a second, but not the
    /// `lost` ones, and `late` ones some time after their turn; the
    /// presenter shows them through the jitter buffer and synth. What went
    /// on screen: (when, position in halves, made).
    fn present(
        fps: u32,
        synthesis: Synthesis,
        count: u64,
        lost: &[u64],
        late: &[(u64, Duration)],
    ) -> Vec<(Instant, u64, bool)> {
        let plane = Arc::new(Plane::new(fps, Duration::from_millis(50), synthesis, None));
        let period = Duration::from_secs(1) / fps;
        let start = Instant::now();
        let console = {
            let (plane, lost, late) = (plane.clone(), lost.to_vec(), late.to_vec());
            std::thread::spawn(move || {
                let (y, uv) = (vec![16u8; 64 * 64], vec![128u8; 32 * 32]);
                let mut order: Vec<(Instant, u64)> = (0..count)
                    .filter(|s| !lost.contains(s))
                    .map(|s| {
                        let extra = late
                            .iter()
                            .find(|l| l.0 == s)
                            .map_or(Duration::ZERO, |l| l.1);
                        (start + period * s as u32 + extra, s)
                    })
                    .collect();
                order.sort();
                for (at, seq) in order {
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    let pic = Picture {
                        width: 64,
                        height: 64,
                        planes: [(&y, 64), (&uv, 32), (&uv, 32)],
                        full_range: false,
                        matrix: Matrix::Bt709,
                    };
                    plane.publish(&pic, seq);
                }
            })
        };
        let mut synth = Synth::new(synthesis, Some(Where));
        let mut shown = Vec::new();
        let end = start + period * count as u32 + Duration::from_millis(150);
        while Instant::now() < end {
            match next_picture(&plane, &mut synth, true) {
                Out::Nothing => {}
                Out::Real(f) => {
                    shown.push((Instant::now(), f.seq * 2, false));
                    synth.after_real(&f);
                    plane.give_back(f);
                }
                Out::Made => shown.push((Instant::now(), synth.made().seq, true)),
            }
        }
        console.join().unwrap();
        shown
    }

    /// Positions in halves, of made pictures only.
    fn made(shown: &[(Instant, u64, bool)]) -> Vec<u64> {
        shown.iter().filter(|s| s.2).map(|s| s.1).collect()
    }

    #[test]
    fn lost_and_late_pictures_are_predicted_in_their_turn() {
        let period = Duration::from_secs(1) / 60;
        let shown = present(
            60,
            Synthesis::Conceal,
            90,
            &[40, 41],
            &[(70, Duration::from_millis(30))],
        );
        // In order, each position once, but a prediction may be replaced
        // by its picture coming late.
        for w in shown.windows(2) {
            assert!(
                w[1].1 > w[0].1 || (w[1].1 == w[0].1 && !w[1].2),
                "{shown:?}"
            );
        }
        let made = made(&shown);
        for p in [80, 82, 140] {
            assert!(made.contains(&p), "{p} not made: {made:?}");
        }
        assert!(made.len() <= 8, "{made:?}");
        // No hole longer than a period and a bit where 40 and 41 are missing.
        let around: Vec<_> = shown.iter().filter(|s| (78..=84).contains(&s.1)).collect();
        for w in around.windows(2) {
            let gap = w[1].0 - w[0].0;
            assert!(
                gap < period + Duration::from_millis(8),
                "{gap:?} in {around:?}"
            );
        }
    }

    #[test]
    fn doubling_puts_a_picture_halfway_between_every_two() {
        let shown = present(30, Synthesis::Double, 40, &[20], &[]);
        let made = made(&shown);
        // From the second picture on, every half is there: made between
        // two, and 20 predicted (with 20.5) when it didn't come.
        let positions: Vec<u64> = shown.iter().map(|s| s.1).collect();
        for p in 1..(39 * 2) {
            assert!(positions.contains(&p), "{p} missing from {positions:?}");
        }
        assert!(
            made.contains(&39) && made.contains(&40) && made.contains(&41),
            "{made:?}"
        );
        // Evenly, half a period apart, give or take what making takes.
        let half = Duration::from_secs(1) / 60;
        let mut gaps: Vec<Duration> = shown[4..].windows(2).map(|w| w[1].0 - w[0].0).collect();
        gaps.sort();
        let median = gaps[gaps.len() / 2];
        assert!(
            median.abs_diff(half) < Duration::from_millis(3),
            "{median:?}: {gaps:?}"
        );
    }

    #[test]
    fn low_latency_doubling_shows_real_pictures_on_time() {
        let shown = present(30, Synthesis::Lowlat, 40, &[20], &[]);
        let positions: Vec<u64> = shown.iter().map(|s| s.1).collect();
        for p in 2..(39 * 2) {
            assert!(positions.contains(&p), "{p} missing from {positions:?}");
        }
        // Every half after a real one is predicted, and so are 20, 20.5
        // (and the ones past the last picture, 39).
        let made: Vec<u64> = made(&shown).into_iter().filter(|&p| p < 78).collect();
        assert!(made.iter().all(|p| p % 2 == 1 || *p == 40), "{made:?}");
        assert!(made.contains(&40) && made.contains(&41), "{made:?}");
        // The real ones go out at their time, not half a period later as
        // with Double: within a few ms of the first one's beat.
        let period = Duration::from_secs(1) / 30;
        let (t0, p0, _) = shown.iter().find(|s| !s.2).copied().unwrap();
        for &(t, p, made) in &shown {
            if !made {
                let due = t0 + period * ((p - p0) / 2) as u32;
                assert!(
                    t.saturating_duration_since(due) < Duration::from_millis(6),
                    "{p}: {:?}",
                    t - due
                );
            }
        }
    }

    fn apply(m: &[f32; 16], y: f32, u: f32, v: f32) -> [f32; 3] {
        std::array::from_fn(|r| m[r] * y + m[4 + r] * u + m[8 + r] * v + m[12 + r])
    }

    #[test]
    fn limited_range_black_and_white_land_on_0_and_1() {
        let m = yuv_to_rgb(Matrix::Bt709, false);
        let black = apply(&m, 16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0);
        let white = apply(&m, 235.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0);
        for c in black {
            assert!(c.abs() < 1e-4, "{black:?}");
        }
        for c in white {
            assert!((c - 1.0).abs() < 1e-4, "{white:?}");
        }
    }

    #[test]
    fn a_16_by_9_picture_gets_bars_in_a_16_by_10_window() {
        assert_eq!(fit(1920, 1080, 1280, 800), (0.0, 40.0, 1280.0, 720.0));
        assert_eq!(fit(1920, 1080, 1920, 1080), (0.0, 0.0, 1920.0, 1080.0));
    }
}
