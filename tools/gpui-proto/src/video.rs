// SPDX-License-Identifier: AGPL-3.0-only
//! The video plane: a Wayland subsurface of GPUI's window surface, presented
//! by our own Vulkan swapchain on its own thread, on our own event queue of
//! GPUI's connection. GPUI never sees the video. Placed below GPUI's surface,
//! GPUI only has to leave its pixels transparent where the video should show
//! through; placed above, it covers GPUI entirely.
//!
//! Each present carries a wp_presentation feedback, so the statistics are the
//! compositor's own presentation times and vblank counters, not our guesses.

use std::ffi::{CStr, c_void};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use ash::vk;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_compositor::WlCompositor, wl_region::WlRegion, wl_registry::WlRegistry,
    wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

/// Raw pointers from GPUI's window. libwayland proxies may be used from any
/// thread; GPUI keeps both alive until after we are joined.
pub struct Handles {
    pub display: *mut c_void,
    pub surface: *mut c_void,
    /// Stack the video above GPUI's surface instead of below it.
    pub above: bool,
}
unsafe impl Send for Handles {}

#[derive(Clone, Copy, Debug)]
pub struct Presented {
    pub frame: u64,
    /// Presentation time on the compositor's clock, in nanoseconds.
    pub time_ns: u64,
    pub refresh_ns: u32,
    pub msc: u64,
    pub flags: u32,
}

#[derive(Default)]
pub struct Stats {
    pub device: String,
    pub format: String,
    pub extent: (u32, u32),
    pub clock_id: u32,
    pub submitted: u64,
    pub presented: Vec<Presented>,
    pub discarded: u64,
    pub swapchains: u32,
    pub error: Option<String>,
    pub done: bool,
}

#[derive(Default)]
pub struct Shared {
    pub stop: AtomicBool,
    pub paused: AtomicBool,
    /// Logical size and scale of GPUI's window content.
    pub size: Mutex<Option<(u32, u32, f32)>>,
    pub stats: Mutex<Stats>,
}

pub fn spawn(handles: Handles, shared: Arc<Shared>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("video".into())
        .spawn(move || {
            let result = run(handles, &shared);
            let mut stats = shared.stats.lock().unwrap();
            if let Err(e) = result {
                stats.error = Some(format!("{e:#}"));
            }
            stats.done = true;
        })
        .unwrap()
}

struct State {
    shared: Arc<Shared>,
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
delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: ignore WlSurface);

impl Dispatch<WpPresentation, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            state.shared.stats.lock().unwrap().clock_id = clk_id;
        }
    }
}

impl Dispatch<WpPresentationFeedback, u64> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        frame: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut stats = state.shared.stats.lock().unwrap();
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                seq_hi,
                seq_lo,
                flags,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                stats.presented.push(Presented {
                    frame: *frame,
                    time_ns: secs * 1_000_000_000 + u64::from(tv_nsec),
                    refresh_ns: refresh,
                    msc: (u64::from(seq_hi) << 32) | u64::from(seq_lo),
                    flags: flags.into(),
                });
            }
            wp_presentation_feedback::Event::Discarded => stats.discarded += 1,
            _ => {}
        }
    }
}

const BAR_W: u32 = 48;
const MAX_H: u32 = 4096;
const IN_FLIGHT: usize = 2;

struct Swapchain {
    handle: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    rendered: Vec<vk::Semaphore>,
}

fn run(handles: Handles, shared: &Arc<Shared>) -> Result<()> {
    // Our own queue on GPUI's connection.
    let backend = unsafe { Backend::from_foreign_display(handles.display.cast()) };
    let conn = Connection::from_backend(backend);
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let subcompositor: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ())?;
    let presentation: WpPresentation = globals.bind(&qh, 1..=2, ())?;

    let parent_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), handles.surface.cast()) }
        .map_err(|_| anyhow!("GPUI's window handle is not a wl_surface"))?;
    let parent = WlSurface::from_id(&conn, parent_id)?;

    let child = compositor.create_surface(&qh, ());
    let subsurface = subcompositor.get_subsurface(&child, &parent, &qh, ());
    subsurface.set_position(0, 0);
    if handles.above {
        subsurface.place_above(&parent);
    } else {
        subsurface.place_below(&parent);
    }
    subsurface.set_desync();
    let empty = compositor.create_region(&qh, ());
    child.set_input_region(Some(&empty));
    empty.destroy();
    let viewport = viewporter.get_viewport(&child, &qh, ());
    conn.flush()?;

    let mut state = State {
        shared: shared.clone(),
    };
    queue.roundtrip(&mut state)?;

    // Vulkan on the child surface.
    let entry = unsafe { ash::Entry::load()? };
    let app = vk::ApplicationInfo::default()
        .application_name(c"gpui-proto")
        .api_version(vk::API_VERSION_1_2);
    let instance_exts = [
        ash::khr::surface::NAME.as_ptr(),
        ash::khr::wayland_surface::NAME.as_ptr(),
    ];
    let instance = unsafe {
        entry.create_instance(
            &vk::InstanceCreateInfo::default()
                .application_info(&app)
                .enabled_extension_names(&instance_exts),
            None,
        )?
    };
    let surface_fn = ash::khr::surface::Instance::new(&entry, &instance);
    let wayland_fn = ash::khr::wayland_surface::Instance::new(&entry, &instance);
    let child_ptr = child.id().as_ptr();
    let surface = unsafe {
        wayland_fn.create_wayland_surface(
            &vk::WaylandSurfaceCreateInfoKHR::default()
                .display(handles.display.cast())
                .surface(child_ptr.cast()),
            None,
        )?
    };

    let mut chosen = None;
    for pdev in unsafe { instance.enumerate_physical_devices()? } {
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        if props.device_type == vk::PhysicalDeviceType::CPU {
            continue;
        }
        let families = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
        for (i, f) in families.iter().enumerate() {
            let present =
                unsafe { surface_fn.get_physical_device_surface_support(pdev, i as u32, surface)? };
            if present && f.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) };
                chosen = Some((pdev, i as u32, name.to_string_lossy().into_owned()));
                break;
            }
        }
        if chosen.is_some() {
            break;
        }
    }
    let (pdev, family, name) = chosen.context("no GPU can present to the subsurface")?;
    shared.stats.lock().unwrap().device = name;

    let priorities = [1.0];
    let queues = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(family)
        .queue_priorities(&priorities)];
    let device_exts = [ash::khr::swapchain::NAME.as_ptr()];
    let device = unsafe {
        instance.create_device(
            pdev,
            &vk::DeviceCreateInfo::default()
                .queue_create_infos(&queues)
                .enabled_extension_names(&device_exts),
            None,
        )?
    };
    let gfx = unsafe { device.get_device_queue(family, 0) };
    let swap_fn = ash::khr::swapchain::Device::new(&instance, &device);

    // A white source for the moving bar.
    let bar_bytes = u64::from(BAR_W * MAX_H * 4);
    let bar_buf = unsafe {
        device.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(bar_bytes)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC),
            None,
        )?
    };
    let req = unsafe { device.get_buffer_memory_requirements(bar_buf) };
    let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };
    let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    let mem_type = (0..mem_props.memory_type_count)
        .find(|&i| {
            req.memory_type_bits & (1 << i) != 0
                && mem_props.memory_types[i as usize]
                    .property_flags
                    .contains(want)
        })
        .context("no host-visible memory")?;
    let bar_mem = unsafe {
        device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_type),
            None,
        )?
    };
    unsafe {
        device.bind_buffer_memory(bar_buf, bar_mem, 0)?;
        let p = device.map_memory(bar_mem, 0, bar_bytes, vk::MemoryMapFlags::empty())?;
        std::ptr::write_bytes(p.cast::<u8>(), 0xff, bar_bytes as usize);
        device.unmap_memory(bar_mem);
    }

    let pool = unsafe {
        device.create_command_pool(
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )?
    };
    let cmds = unsafe {
        device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .command_buffer_count(IN_FLIGHT as u32),
        )?
    };
    let mut acquired = Vec::new();
    let mut fences = Vec::new();
    for _ in 0..IN_FLIGHT {
        unsafe {
            acquired.push(device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?);
            fences.push(device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )?);
        }
    }

    let mut chain: Option<Swapchain> = None;
    let mut current: Option<(u32, u32, f32)> = None;
    let mut frame: u64 = 0;
    let mut x: i64 = 0;
    let fd = conn.backend().poll_fd().as_raw_fd();

    while !shared.stop.load(Ordering::Acquire) {
        pump(&mut queue, &mut state, fd)?;
        if shared.paused.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let size = *shared.size.lock().unwrap();
        let Some((lw, lh, scale)) = size else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        if chain.is_none() || current != size {
            let pw = ((lw as f32) * scale).round() as u32;
            let ph = ((lh as f32) * scale).round().min(MAX_H as f32) as u32;
            unsafe { device.device_wait_idle()? };
            let old = chain.take();
            let new = create_swapchain(
                &surface_fn,
                &swap_fn,
                &device,
                pdev,
                surface,
                pw.max(1),
                ph.max(1),
                old.as_ref().map(|c| c.handle),
                shared,
            )?;
            if let Some(old) = old {
                destroy_swapchain(&device, &swap_fn, old);
            }
            viewport.set_destination(lw as i32, lh as i32);
            chain = Some(new);
            current = size;
        }
        let sc = chain.as_ref().unwrap();
        let slot = (frame % IN_FLIGHT as u64) as usize;
        unsafe { device.wait_for_fences(&[fences[slot]], true, u64::MAX)? };
        let index = match unsafe {
            swap_fn.acquire_next_image(sc.handle, 1_000_000_000, acquired[slot], vk::Fence::null())
        } {
            Ok((i, _)) => i,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::TIMEOUT) => {
                current = None;
                continue;
            }
            Err(e) => bail!("acquire: {e}"),
        };
        unsafe { device.reset_fences(&[fences[slot]])? };

        let cmd = cmds[slot];
        let image = sc.images[index as usize];
        let ext = sc.extent;
        let t = frame as f32 / 60.0;
        let colour = [
            0.10 + 0.08 * (t * 0.7).sin(),
            0.22 + 0.10 * (t * 0.5 + 1.0).sin(),
            0.35 + 0.12 * (t * 0.3 + 2.0).sin(),
            1.0,
        ];
        // One bar width per frame: any skipped or repeated frame is a jump.
        let span = i64::from(ext.width.saturating_sub(BAR_W).max(1));
        let step = i64::from(ext.width / 120).max(1);
        x = (x + step) % span;
        unsafe {
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            let to_dst = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(range);
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_dst],
            );
            device.cmd_clear_color_image(
                cmd,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearColorValue { float32: colour },
                &[range],
            );
            let waw = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(range);
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[waw],
            );
            let copy = vk::BufferImageCopy::default()
                .buffer_row_length(BAR_W)
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .layer_count(1),
                )
                .image_offset(vk::Offset3D {
                    x: x as i32,
                    y: 0,
                    z: 0,
                })
                .image_extent(vk::Extent3D {
                    width: BAR_W.min(ext.width),
                    height: ext.height,
                    depth: 1,
                });
            device.cmd_copy_buffer_to_image(
                cmd,
                bar_buf,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy],
            );
            let to_present = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(range);
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_present],
            );
            device.end_command_buffer(cmd)?;

            let waits = [acquired[slot]];
            let stages = [vk::PipelineStageFlags::TRANSFER];
            let signals = [sc.rendered[index as usize]];
            let bufs = [cmd];
            device.queue_submit(
                gfx,
                &[vk::SubmitInfo::default()
                    .wait_semaphores(&waits)
                    .wait_dst_stage_mask(&stages)
                    .command_buffers(&bufs)
                    .signal_semaphores(&signals)],
                fences[slot],
            )?;

            // Marshalled before the WSI's commit, so it is for this frame.
            presentation.feedback(&child, &qh, frame);
            let chains = [sc.handle];
            let indices = [index];
            match swap_fn.queue_present(
                gfx,
                &vk::PresentInfoKHR::default()
                    .wait_semaphores(&signals)
                    .swapchains(&chains)
                    .image_indices(&indices),
            ) {
                Ok(_) => {}
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => current = None,
                Err(e) => bail!("present: {e}"),
            }
        }
        conn.flush()?;
        frame += 1;
        shared.stats.lock().unwrap().submitted = frame;
    }

    unsafe {
        device.device_wait_idle()?;
    }
    // Collect the last feedbacks.
    let deadline = std::time::Instant::now() + Duration::from_millis(100);
    while std::time::Instant::now() < deadline {
        pump(&mut queue, &mut state, fd)?;
        std::thread::sleep(Duration::from_millis(5));
    }
    unsafe {
        if let Some(old) = chain.take() {
            destroy_swapchain(&device, &swap_fn, old);
        }
        for i in 0..IN_FLIGHT {
            device.destroy_semaphore(acquired[i], None);
            device.destroy_fence(fences[i], None);
        }
        device.destroy_command_pool(pool, None);
        device.destroy_buffer(bar_buf, None);
        device.free_memory(bar_mem, None);
        device.destroy_device(None);
        surface_fn.destroy_surface(surface, None);
        instance.destroy_instance(None);
    }
    viewport.destroy();
    subsurface.destroy();
    child.destroy();
    conn.flush()?;
    Ok(())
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

#[allow(clippy::too_many_arguments)]
fn create_swapchain(
    surface_fn: &ash::khr::surface::Instance,
    swap_fn: &ash::khr::swapchain::Device,
    device: &ash::Device,
    pdev: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
    width: u32,
    height: u32,
    old: Option<vk::SwapchainKHR>,
    shared: &Shared,
) -> Result<Swapchain> {
    let caps = unsafe { surface_fn.get_physical_device_surface_capabilities(pdev, surface)? };
    let formats = unsafe { surface_fn.get_physical_device_surface_formats(pdev, surface)? };
    let format = formats
        .iter()
        .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
        .or_else(|| formats.first())
        .copied()
        .context("surface has no formats")?;
    if !caps
        .supported_usage_flags
        .contains(vk::ImageUsageFlags::TRANSFER_DST)
    {
        bail!("swapchain images cannot be transfer destinations");
    }
    let extent = if caps.current_extent.width != u32::MAX {
        caps.current_extent
    } else {
        vk::Extent2D {
            width: width.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
            height: height.clamp(caps.min_image_extent.height, caps.max_image_extent.height),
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
    let handle = unsafe {
        swap_fn.create_swapchain(
            &vk::SwapchainCreateInfoKHR::default()
                .surface(surface)
                .min_image_count(count)
                .image_format(format.format)
                .image_color_space(format.color_space)
                .image_extent(extent)
                .image_array_layers(1)
                .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
                .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
                .composite_alpha(alpha)
                .present_mode(vk::PresentModeKHR::FIFO)
                .clipped(true)
                .old_swapchain(old.unwrap_or_default()),
            None,
        )?
    };
    let images = unsafe { swap_fn.get_swapchain_images(handle)? };
    let mut rendered = Vec::new();
    for _ in &images {
        rendered
            .push(unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)? });
    }
    let mut stats = shared.stats.lock().unwrap();
    stats.format = format!(
        "{:?} {:?}, {} images",
        format.format,
        format.color_space,
        images.len()
    );
    stats.extent = (extent.width, extent.height);
    stats.swapchains += 1;
    Ok(Swapchain {
        handle,
        images,
        extent,
        rendered,
    })
}

fn destroy_swapchain(device: &ash::Device, swap_fn: &ash::khr::swapchain::Device, sc: Swapchain) {
    unsafe {
        let _ = device.device_wait_idle();
        for s in sc.rendered {
            device.destroy_semaphore(s, None);
        }
        swap_fn.destroy_swapchain(sc.handle, None);
    }
}
