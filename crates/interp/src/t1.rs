// SPDX-License-Identifier: AGPL-3.0-only
//! The T1 pipeline: luma pyramids, coarse-to-fine motion estimation on the
//! grid of the frame being made, a scene-change test, and motion-compensated
//! synthesis (see the shaders for the details).
//!
//! Source frames live in `slots`; each holds an NV12 frame (luma with its
//! pyramid as mip levels, interleaved chroma). [`T1::synthesize`] makes the
//! frame at time `t` between two slots: A at 0, B at 1, so 0.5 doubles the
//! frame rate and 2.0 predicts the frame after B.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use ash::vk;

use crate::{Frame, Gpu};

const DOWNSAMPLE_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/downsample.spv"));
const ME_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/me.spv"));
const SPLAT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/splat.spv"));
const CUT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cut.spv"));
const SYNTH_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/synth.spv"));
const SYNTH_F16_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/synth_f16.spv"));

/// Motion search block size in level pixels (`BLOCK` in common.glsl).
const BLOCK: u32 = 8;
/// Bytes per motion-field entry (`Block` in common.glsl).
const FIELD_ENTRY: u64 = 16;
const QUERIES: u32 = 8;
/// Pyramid level the scene-change histograms are taken on (or the coarsest,
/// if there are fewer): 120x68 pixels at 1080p.
const HIST_LEVEL: u32 = 4;
/// Scene-change history: calls needed before spikes count, and the weight
/// of each new call in the moving average.
const HISTORY_MIN_CALLS: u32 = 3;
const HISTORY_WEIGHT: f32 = 0.2;
/// Finest level on which temporal candidates pay `temporal_lambda`: a level
/// pixel there is 16 full-resolution pixels, so straying even a few hundred
/// pixels from the predictor costs little (finer levels use `lambda`).
const TEMPORAL_COARSE_LEVEL: u32 = 4;

/// Tuning knobs. The defaults are what docs/m0.md reports on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// Pyramid levels, full resolution included. The coarsest is searched
    /// exhaustively, so it sets how far things can move between two frames:
    /// with 7 and `search` 4, about 250 pixels plus what the finer levels'
    /// steps add. Small frames hold fewer levels: see [`Params::fit`].
    pub levels: u32,
    /// Finest level searched: 1 (half resolution) gives a vector per 16x16
    /// pixels, 2 per 32x32 at about two thirds of the time (3.4 against
    /// 4.6 ms at 1080p on the M0 machine), a little blurrier where motion
    /// varies across the picture (docs/m0.md).
    pub me_finest: u32,
    /// Exhaustive search radius on the coarsest level, in its pixels.
    pub search: i32,
    /// Smoothness: cost per level pixel of distance from the coarse predictor.
    pub lambda: f32,
    /// The same for the previous call's vectors on levels 4 and coarser, so
    /// that a wrong vector found once is not passed on from call to call.
    pub temporal_lambda: f32,
    /// Cost bonus of the zero vector (8-bit units), so static areas stay put.
    pub zero_bias: f32,
    /// Most whole-pixel diamond search steps per level.
    pub steps: i32,
    /// Sub-pixel refinement on the finest level: steps of half, quarter,
    /// eighth... of its pixel, this many. Half a full-resolution pixel is
    /// enough: 2 with `me_finest` 1, 3 with `me_finest` 2.
    pub subpel: u32,
    /// Finest level: block costs from a checkerboard of half the pixels
    /// (as good with `me_finest` 1, and 10% faster).
    pub sparse: bool,
    /// Use the previous call's motion field as candidates.
    pub temporal: bool,
    /// Synthesis: candidate weights fall by e per this much error (8-bit units).
    pub sigma: f32,
    /// Synthesis: prior weight of the zero vector (the field's priors sum to 1).
    pub zero_prior: f32,
    /// Synthesis: prior weight of the field interpolated at each quad.
    pub smooth_prior: f32,
    /// Synthesis: a 2x2 quad whose zero-vector error (mean |A - B|, 8-bit
    /// units) is at most this is taken as static, where the field supports
    /// that (when predicting, B's own block there does if its cost is at
    /// most this too)...
    pub static_limit: f32,
    /// ...with a static block whose texture (mean luma gradient, 8-bit units)
    /// is at least this.
    pub static_texture: f32,
    /// Scene change if the mean block cost (8-bit units) exceeds this...
    pub cut_mean: f32,
    /// ...or exceeds both `cut_hist_cost` and `cut_hist_spike` times its
    /// recent average (after a few calls without a scene change) while the
    /// luma histograms of the two frames differ by more than `cut_hist` (sum
    /// of absolute differences of the bin fractions, 0 to 2: a fast camera
    /// turn stays under 0.55, cuts and flashes go over 0.6, and so does a
    /// branch sweeping across the view, which costs only a little more than
    /// the busy frames around it)...
    pub cut_hist: f32,
    pub cut_hist_cost: f32,
    pub cut_hist_spike: f32,
    /// ...or exceeds both `cut_spike` times its recent average and
    /// `cut_spike_min` (after a few calls without a scene change)...
    pub cut_spike: f32,
    pub cut_spike_min: f32,
    /// ...or if more than `cut_bad_fraction` of the blocks cost over
    /// `cut_bad_cost`.
    pub cut_bad_cost: f32,
    pub cut_bad_fraction: f32,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            levels: 7,
            me_finest: 1,
            search: 4,
            lambda: 0.5,
            temporal_lambda: 1.0,
            zero_bias: 0.5,
            steps: 3,
            subpel: 2,
            sparse: true,
            temporal: true,
            sigma: 3.0,
            zero_prior: 0.25,
            smooth_prior: 4.0,
            static_limit: 2.0,
            static_texture: 8.0,
            cut_mean: 16.0,
            cut_hist: 0.6,
            cut_hist_cost: 6.0,
            cut_hist_spike: 1.8,
            cut_spike: 4.0,
            cut_spike_min: 4.0,
            cut_bad_cost: 32.0,
            cut_bad_fraction: 0.6,
        }
    }
}

impl Params {
    /// The cheaper search for slower GPUs (FR-FI-06): a vector per 32x32
    /// pixels, about three quarters of the default's time.
    pub fn light() -> Params {
        Params {
            me_finest: 2,
            subpel: 3,
            sparse: false,
            ..Params::default()
        }
    }

    /// These parameters with no more pyramid levels than `width` x `height`
    /// frames hold (the coarsest must fit a motion block, so 360p gets 6).
    pub fn fit(mut self, width: u32, height: u32) -> Params {
        while self.levels > 2 && width.min(height) >> (self.levels - 1) < BLOCK {
            self.levels -= 1;
        }
        self.me_finest = self.me_finest.min(self.levels - 1);
        self
    }
}

/// GPU times are in milliseconds and zero when the queue has no timestamps.
#[derive(Debug, Clone, Copy, Default)]
pub struct UploadStats {
    pub copy_ms: f64,
    pub pyramid_ms: f64,
    /// Host time from submit until the fence signalled.
    pub wall_ms: f64,
}

/// GPU times are in milliseconds and zero when the queue has no timestamps.
#[derive(Debug, Clone, Copy, Default)]
pub struct SynthStats {
    pub me_ms: f64,
    /// Carrying the field forward (extrapolation only).
    pub splat_ms: f64,
    pub cut_ms: f64,
    pub synth_ms: f64,
    /// Copying the result to host memory (only when it was asked for).
    pub readback_ms: f64,
    /// Host time from submit until the fence signalled.
    pub wall_ms: f64,
    pub scene_cut: bool,
    /// Mean block cost of the finest field, 8-bit units.
    pub mean_cost: f32,
    /// Fraction of blocks over `cut_bad_cost`.
    pub bad_fraction: f32,
    /// How much the luma histograms of A and B differ (see `cut_hist`).
    pub hist_change: f32,
}

impl SynthStats {
    /// Everything a frame costs on the GPU, readback excluded.
    pub fn gpu_ms(&self) -> f64 {
        self.me_ms + self.splat_ms + self.cut_ms + self.synth_ms
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DownPc {
    src_size: [f32; 2],
    dst_size: [i32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MePc {
    level_size: [f32; 2],
    grid: [i32; 2],
    coarse_grid: [i32; 2],
    prev_grid: [i32; 2],
    prev_block: [f32; 2],
    lod: f32,
    scale: f32,
    t: f32,
    lambda: f32,
    temporal_lambda: f32,
    zero_bias: f32,
    search: i32,
    subpel: i32,
    sparse: i32,
    steps: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SplatPc {
    grid: [i32; 2],
    block: f32,
    dt: f32,
    coarse_count: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CutPc {
    count: u32,
    mean_limit: f32,
    bad_cost: f32,
    bad_limit: f32,
    spike_limit: f32,
    hist_lod: i32,
    hist_cost: f32,
    hist_spike: f32,
    hist_limit: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SynthPc {
    size: [f32; 2],
    grid: [i32; 2],
    block: f32,
    t: f32,
    sigma: f32,
    zero_prior: f32,
    smooth_prior: f32,
    static_limit: f32,
    static_texture: f32,
    splat: i32,
}

// Layouts must match the push_constant blocks (all members 4 bytes, vec2s
// first, so there is no padding on either side).
const _: () = assert!(size_of::<DownPc>() == 16);
const _: () = assert!(size_of::<MePc>() == 80);
const _: () = assert!(size_of::<SplatPc>() == 20);
const _: () = assert!(size_of::<CutPc>() == 36);
const _: () = assert!(size_of::<SynthPc>() == 48);

fn bytes<T: Copy>(value: &T) -> &[u8] {
    // SAFETY: only used on the padding-free #[repr(C)] structs above.
    unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) }
}

/// Packs planar U and V into interleaved UV (NV12) in 16-byte vectorizable chunks.
fn interleave_uv(u: &[u8], v: &[u8], dst: &mut [u8]) {
    let mut uc = u.chunks_exact(16);
    let mut vc = v.chunks_exact(16);
    let mut dc = dst.chunks_exact_mut(32);
    for ((u16, v16), d32) in uc.by_ref().zip(vc.by_ref()).zip(dc.by_ref()) {
        for i in 0..16 {
            d32[2 * i] = u16[i];
            d32[2 * i + 1] = v16[i];
        }
    }
    for ((pair, &u), &v) in dc
        .into_remainder()
        .chunks_exact_mut(2)
        .zip(uc.remainder())
        .zip(vc.remainder())
    {
        pair[0] = u;
        pair[1] = v;
    }
}

/// Unpacks interleaved UV (NV12) into planar U and V in 16-byte vectorizable chunks.
fn deinterleave_uv(src: &[u8], u: &mut [u8], v: &mut [u8]) {
    let mut sc = src.chunks_exact(32);
    let mut uc = u.chunks_exact_mut(16);
    let mut vc = v.chunks_exact_mut(16);
    for ((s32, u16), v16) in sc.by_ref().zip(uc.by_ref()).zip(vc.by_ref()) {
        for i in 0..16 {
            u16[i] = s32[2 * i];
            v16[i] = s32[2 * i + 1];
        }
    }
    for ((pair, u), v) in sc
        .remainder()
        .chunks_exact(2)
        .zip(uc.into_remainder())
        .zip(vc.into_remainder())
    {
        *u = pair[0];
        *v = pair[1];
    }
}

#[derive(Clone, Copy, Default)]
struct Pipe {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
}

#[derive(Clone, Copy)]
struct Buf {
    buffer: vk::Buffer,
    /// Mapped memory for host-visible buffers, else null.
    ptr: *mut u8,
}

#[derive(Clone, Copy)]
struct Field {
    buf: Buf,
    grid: [u32; 2],
}

struct Slot {
    luma: vk::Image,
    /// All mip levels, for sampling.
    pyramid: vk::ImageView,
    /// One view per level, for writing it and reading it while making the next.
    levels: Vec<vk::ImageView>,
    chroma: vk::Image,
    chroma_view: vk::ImageView,
}

enum Bind {
    Sampled(vk::ImageView),
    Storage(vk::ImageView),
    Buffer(vk::Buffer),
}

/// Every Vulkan object T1 creates, destroyed together.
struct Owned {
    gpu: Arc<Gpu>,
    images: Vec<(vk::Image, vk::DeviceMemory)>,
    views: Vec<vk::ImageView>,
    buffers: Vec<(vk::Buffer, vk::DeviceMemory)>,
    samplers: Vec<vk::Sampler>,
    pipelines: Vec<vk::Pipeline>,
    layouts: Vec<vk::PipelineLayout>,
    set_layouts: Vec<vk::DescriptorSetLayout>,
    pool: vk::CommandPool,
    fence: vk::Fence,
    queries: vk::QueryPool,
}

impl Owned {
    fn new(gpu: Arc<Gpu>) -> Result<Owned> {
        let mut owned = Owned {
            gpu,
            images: Vec::new(),
            views: Vec::new(),
            buffers: Vec::new(),
            samplers: Vec::new(),
            pipelines: Vec::new(),
            layouts: Vec::new(),
            set_layouts: Vec::new(),
            pool: vk::CommandPool::null(),
            fence: vk::Fence::null(),
            queries: vk::QueryPool::null(),
        };
        let d = &owned.gpu.device;
        // SAFETY: valid create infos; the handles are destroyed in Drop.
        unsafe {
            owned.pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(owned.gpu.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            owned.fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            if owned.gpu.timestamp_period.is_some() {
                owned.queries = d.create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(QUERIES),
                    None,
                )?;
            }
        }
        Ok(owned)
    }

    fn image(
        &mut self,
        width: u32,
        height: u32,
        format: vk::Format,
        mips: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<vk::Image> {
        let d = &self.gpu.device;
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(mips)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: valid create info; registered for Drop before anything can fail.
        unsafe {
            let image = d.create_image(&info, None)?;
            self.images.push((image, vk::DeviceMemory::null()));
            let req = d.get_image_memory_requirements(image);
            let ty = self.gpu.memory_type(
                req.memory_type_bits,
                &[
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                    vk::MemoryPropertyFlags::empty(),
                ],
            )?;
            let memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(ty),
                None,
            )?;
            self.images.last_mut().expect("just pushed").1 = memory;
            d.bind_image_memory(image, memory, 0)?;
            Ok(image)
        }
    }

    fn view(
        &mut self,
        image: vk::Image,
        format: vk::Format,
        base_mip: u32,
        mips: u32,
    ) -> Result<vk::ImageView> {
        let info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: base_mip,
                level_count: mips,
                base_array_layer: 0,
                layer_count: 1,
            });
        // SAFETY: valid create info for an image of this device.
        let view = unsafe { self.gpu.device.create_image_view(&info, None) }?;
        self.views.push(view);
        Ok(view)
    }

    fn buffer(&mut self, size: u64, usage: vk::BufferUsageFlags, host: bool) -> Result<Buf> {
        let d = &self.gpu.device;
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let wanted: &[vk::MemoryPropertyFlags] = if host {
            &[
                vk::MemoryPropertyFlags::HOST_VISIBLE
                    | vk::MemoryPropertyFlags::HOST_COHERENT
                    | vk::MemoryPropertyFlags::HOST_CACHED,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            ]
        } else {
            &[
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                vk::MemoryPropertyFlags::empty(),
            ]
        };
        // SAFETY: valid create info; registered for Drop before anything can fail.
        unsafe {
            let buffer = d.create_buffer(&info, None)?;
            self.buffers.push((buffer, vk::DeviceMemory::null()));
            let req = d.get_buffer_memory_requirements(buffer);
            let ty = self.gpu.memory_type(req.memory_type_bits, wanted)?;
            let memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(ty),
                None,
            )?;
            self.buffers.last_mut().expect("just pushed").1 = memory;
            d.bind_buffer_memory(buffer, memory, 0)?;
            let ptr = if host {
                d.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?
                    .cast::<u8>()
            } else {
                std::ptr::null_mut()
            };
            Ok(Buf { buffer, ptr })
        }
    }

    fn sampler(&mut self) -> Result<vk::Sampler> {
        let info = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .min_lod(0.0)
            .max_lod(vk::LOD_CLAMP_NONE);
        // SAFETY: valid create info.
        let sampler = unsafe { self.gpu.device.create_sampler(&info, None) }?;
        self.samplers.push(sampler);
        Ok(sampler)
    }

    fn pipe(
        &mut self,
        spv: &[u8],
        bindings: &[vk::DescriptorType],
        push_size: u32,
    ) -> Result<Pipe> {
        Ok(self.pipe_variants(spv, bindings, push_size, &[&[]])?[0])
    }

    /// Creates one compute pipeline per specialization-constant list, sharing
    /// the descriptor-set layout, pipeline layout, and shader module.
    fn pipe_variants(
        &mut self,
        spv: &[u8],
        bindings: &[vk::DescriptorType],
        push_size: u32,
        variants: &[&[i32]],
    ) -> Result<Vec<Pipe>> {
        let code = ash::util::read_spv(&mut Cursor::new(spv)).context("reading SPIR-V")?;
        let d = self.gpu.device.clone();
        let set_bindings: Vec<_> = bindings
            .iter()
            .enumerate()
            .map(|(i, &ty)| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(i as u32)
                    .descriptor_type(ty)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        // SAFETY: valid create infos; every handle is recorded on self as soon
        // as it exists, so Drop cleans up after a failure.
        unsafe {
            let set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default()
                    .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                    .bindings(&set_bindings),
                None,
            )?;
            self.set_layouts.push(set_layout);
            let ranges = [vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::COMPUTE,
                offset: 0,
                size: push_size,
            }];
            let set_layouts = [set_layout];
            let layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&ranges),
                None,
            )?;
            self.layouts.push(layout);
            let module =
                d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;

            let entries_list: Vec<Vec<vk::SpecializationMapEntry>> = variants
                .iter()
                .map(|vals| {
                    (0..vals.len())
                        .map(|i| vk::SpecializationMapEntry {
                            constant_id: i as u32,
                            offset: (i * size_of::<i32>()) as u32,
                            size: size_of::<i32>(),
                        })
                        .collect()
                })
                .collect();
            let data_list: Vec<Vec<u8>> = variants
                .iter()
                .map(|vals| vals.iter().flat_map(|v| v.to_ne_bytes()).collect())
                .collect();
            let spec_infos: Vec<vk::SpecializationInfo<'_>> = entries_list
                .iter()
                .zip(&data_list)
                .map(|(entries, data)| {
                    vk::SpecializationInfo::default()
                        .map_entries(entries)
                        .data(data)
                })
                .collect();
            let infos: Vec<_> = spec_infos
                .iter()
                .enumerate()
                .map(|(idx, spec)| {
                    let mut stage = vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(module)
                        .name(c"main");
                    if !variants[idx].is_empty() {
                        stage = stage.specialization_info(spec);
                    }
                    vk::ComputePipelineCreateInfo::default()
                        .stage(stage)
                        .layout(layout)
                })
                .collect();
            let res = d.create_compute_pipelines(vk::PipelineCache::null(), &infos, None);
            d.destroy_shader_module(module, None);
            let created = res
                .map_err(|(_, e)| e)
                .context("creating compute pipelines")?;
            self.pipelines.extend_from_slice(&created);
            Ok(created
                .into_iter()
                .map(|pipeline| Pipe { pipeline, layout })
                .collect())
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let d = &self.gpu.device;
        // SAFETY: every submit is waited for before returning, so nothing is
        // in flight; the handles were created from this device (or are null,
        // which the destroy functions accept).
        unsafe {
            {
                let _queue = self
                    .gpu
                    .queue_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let _ = d.queue_wait_idle(self.gpu.queue);
            }
            for &p in &self.pipelines {
                d.destroy_pipeline(p, None);
            }
            for &l in &self.layouts {
                d.destroy_pipeline_layout(l, None);
            }
            for &sl in &self.set_layouts {
                d.destroy_descriptor_set_layout(sl, None);
            }
            for &s in &self.samplers {
                d.destroy_sampler(s, None);
            }
            for &v in &self.views {
                d.destroy_image_view(v, None);
            }
            for &(image, memory) in &self.images {
                d.destroy_image(image, None);
                d.free_memory(memory, None);
            }
            for &(buffer, memory) in &self.buffers {
                d.destroy_buffer(buffer, None);
                d.free_memory(memory, None);
            }
            d.destroy_query_pool(self.queries, None);
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.pool, None);
        }
    }
}

pub struct T1 {
    owned: Owned,
    width: u32,
    height: u32,
    params: Params,
    slots: Vec<Slot>,
    /// Motion fields, finest searched level first.
    fields: Vec<Field>,
    /// The previous call's finest field, for temporal candidates.
    prev: Field,
    has_prev: bool,
    /// Moving average of the mean block cost over calls without a scene
    /// change, and how many calls it covers.
    cost_history: f32,
    history_calls: u32,
    verdict: Buf,
    /// Extrapolation: cleaned/temporally-damped motion field and claims.
    extrap_field: Buf,
    claims: Buf,
    out_y: vk::Image,
    out_y_view: vk::ImageView,
    out_uv: vk::Image,
    out_uv_view: vk::ImageView,
    staging: Buf,
    readback: Buf,
    sampler: vk::Sampler,
    down: Pipe,
    /// Specialized ME pipelines:
    /// index = `(FINEST << 2) | (EXTRAP << 1) | SPARSE` (8 variants).
    me: [Pipe; 8],
    splat: Pipe,
    cut: Pipe,
    /// Specialized synth pipelines: 0 = interp, 1 = extrap.
    synth: [Pipe; 2],
    cmd: vk::CommandBuffer,
    /// True when `cmd` was submitted via `*_async` and `owned.fence` has not
    /// been waited for yet.
    in_flight: bool,
    /// True when the in-flight async submit was a synthesis (so `wait_idle`
    /// must collect `verdict` and its GPU timestamp).
    pending_synth: bool,
    last_submit: Option<Instant>,
}

// SAFETY: the raw pointers are mappings of memory T1 owns, used only through
// &mut self; the Vulkan handles may be used from any thread.
unsafe impl Send for T1 {}

fn check_params(width: u32, height: u32, params: &Params) -> Result<()> {
    ensure!((2..=8).contains(&params.levels), "levels must be 2..=8");
    ensure!(
        params.me_finest < params.levels,
        "me_finest must be below levels"
    );
    ensure!(
        width.min(height) >> (params.levels - 1) >= BLOCK,
        "{} pyramid levels are too many for {width}x{height}",
        params.levels
    );
    ensure!(
        params.search >= 0 && params.steps >= 0 && params.subpel <= 4 && params.sigma > 0.0,
        "bad search, steps, subpel or sigma"
    );
    Ok(())
}

/// The motion fields of the levels searched (finest first), the previous
/// call's finest field, the cleaned extrapolation field, and the claims buffer.
fn field_buffers(
    o: &mut Owned,
    width: u32,
    height: u32,
    params: &Params,
) -> Result<(Vec<Field>, Field, Buf, Buf)> {
    let grid = |l: u32| {
        let w = (width >> l).max(1);
        let h = (height >> l).max(1);
        [w.div_ceil(BLOCK), h.div_ceil(BLOCK)]
    };
    let g = grid(params.me_finest);
    ensure!(
        g[0] * g[1] < 0xffff,
        "too many motion blocks ({}x{}); raise me_finest",
        g[0],
        g[1]
    );
    let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC;
    let mut fields = Vec::new();
    for l in params.me_finest..params.levels {
        let g = grid(l);
        let buf = o.buffer(u64::from(g[0] * g[1]) * FIELD_ENTRY, usage, false)?;
        fields.push(Field { buf, grid: g });
    }
    let prev = Field {
        buf: o.buffer(u64::from(g[0] * g[1]) * FIELD_ENTRY, usage, false)?,
        grid: g,
    };
    let extrap_field = o.buffer(
        u64::from(g[0] * g[1]) * FIELD_ENTRY,
        vk::BufferUsageFlags::STORAGE_BUFFER,
        false,
    )?;
    let claims = o.buffer(
        u64::from(g[0] * g[1]) * 4,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
        false,
    )?;
    Ok((fields, prev, extrap_field, claims))
}

impl T1 {
    /// Sets up for `width` x `height` frames with `slots` source frame slots.
    pub fn new(gpu: Arc<Gpu>, width: u32, height: u32, slots: usize, params: Params) -> Result<T1> {
        ensure!(
            width % 2 == 0 && height % 2 == 0 && width >= 64 && height >= 64,
            "frame size must be even and at least 64x64, got {width}x{height}"
        );
        check_params(width, height, &params)?;
        ensure!(slots >= 2, "need at least two frame slots");

        let mut o = Owned::new(gpu)?;
        let luma_usage = vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::STORAGE
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSFER_SRC;
        let chroma_usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST;
        let mut slot_list = Vec::with_capacity(slots);
        for _ in 0..slots {
            let luma = o.image(
                width,
                height,
                vk::Format::R8_UNORM,
                params.levels,
                luma_usage,
            )?;
            let pyramid = o.view(luma, vk::Format::R8_UNORM, 0, params.levels)?;
            let levels = (0..params.levels)
                .map(|l| o.view(luma, vk::Format::R8_UNORM, l, 1))
                .collect::<Result<Vec<_>>>()?;
            let chroma = o.image(
                width / 2,
                height / 2,
                vk::Format::R8G8_UNORM,
                1,
                chroma_usage,
            )?;
            let chroma_view = o.view(chroma, vk::Format::R8G8_UNORM, 0, 1)?;
            slot_list.push(Slot {
                luma,
                pyramid,
                levels,
                chroma,
                chroma_view,
            });
        }

        let out_usage = vk::ImageUsageFlags::STORAGE
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC;
        let out_y = o.image(width, height, vk::Format::R8_UNORM, 1, out_usage)?;
        let out_y_view = o.view(out_y, vk::Format::R8_UNORM, 0, 1)?;
        let out_uv = o.image(width / 2, height / 2, vk::Format::R8G8_UNORM, 1, out_usage)?;
        let out_uv_view = o.view(out_uv, vk::Format::R8G8_UNORM, 0, 1)?;

        let (fields, prev, extrap_field, claims) = field_buffers(&mut o, width, height, &params)?;
        let verdict = o.buffer(16, vk::BufferUsageFlags::STORAGE_BUFFER, true)?;
        let frame_bytes = Frame::size(width, height) as u64;
        let staging = o.buffer(frame_bytes, vk::BufferUsageFlags::TRANSFER_SRC, true)?;
        let readback = o.buffer(frame_bytes, vk::BufferUsageFlags::TRANSFER_DST, true)?;
        let sampler = o.sampler()?;

        use vk::DescriptorType as D;
        let down = o.pipe(
            DOWNSAMPLE_SPV,
            &[D::COMBINED_IMAGE_SAMPLER, D::STORAGE_IMAGE],
            size_of::<DownPc>() as u32,
        )?;
        let me_vec = o.pipe_variants(
            ME_SPV,
            &[
                D::COMBINED_IMAGE_SAMPLER,
                D::COMBINED_IMAGE_SAMPLER,
                D::STORAGE_BUFFER,
                D::STORAGE_BUFFER,
                D::STORAGE_BUFFER,
            ],
            size_of::<MePc>() as u32,
            &[
                // [SPARSE, EXTRAP, FINEST]; idx = (FINEST << 2) | (EXTRAP << 1) | SPARSE
                &[0, 0, 0], // 0: coarse dense interp
                &[1, 0, 0], // 1: coarse sparse interp
                &[0, 1, 0], // 2: coarse dense extrap
                &[1, 1, 0], // 3: coarse sparse extrap
                &[0, 0, 1], // 4: finest dense interp
                &[1, 0, 1], // 5: finest sparse interp
                &[0, 1, 1], // 6: finest dense extrap
                &[1, 1, 1], // 7: finest sparse extrap
            ],
        )?;
        let me: [Pipe; 8] = me_vec.try_into().ok().expect("8 ME variants");
        let splat = o.pipe(
            SPLAT_SPV,
            &[
                D::STORAGE_BUFFER,
                D::STORAGE_BUFFER,
                D::STORAGE_BUFFER,
                D::STORAGE_BUFFER,
            ],
            size_of::<SplatPc>() as u32,
        )?;
        let cut = o.pipe(
            CUT_SPV,
            &[
                D::STORAGE_BUFFER,
                D::STORAGE_BUFFER,
                D::COMBINED_IMAGE_SAMPLER,
                D::COMBINED_IMAGE_SAMPLER,
            ],
            size_of::<CutPc>() as u32,
        )?;
        let synth_spv = if o.gpu.shader_float16 {
            SYNTH_F16_SPV
        } else {
            SYNTH_SPV
        };
        let synth_vec = o.pipe_variants(
            synth_spv,
            &[
                D::COMBINED_IMAGE_SAMPLER,
                D::COMBINED_IMAGE_SAMPLER,
                D::COMBINED_IMAGE_SAMPLER,
                D::COMBINED_IMAGE_SAMPLER,
                D::STORAGE_BUFFER,
                D::STORAGE_BUFFER,
                D::STORAGE_IMAGE,
                D::STORAGE_IMAGE,
                D::STORAGE_BUFFER,
            ],
            size_of::<SynthPc>() as u32,
            &[&[0], &[1]],
        )?;
        let synth: [Pipe; 2] = synth_vec.try_into().ok().expect("2 synth variants");

        // SAFETY: allocates from the pool T1 owns.
        let cmd = unsafe {
            o.gpu.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(o.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }?[0];

        let mut t1 = T1 {
            owned: o,
            width,
            height,
            params,
            slots: slot_list,
            fields,
            prev,
            has_prev: false,
            cost_history: 0.0,
            history_calls: 0,
            verdict,
            extrap_field,
            claims,
            out_y,
            out_y_view,
            out_uv,
            out_uv_view,
            staging,
            readback,
            sampler,
            down,
            me,
            splat,
            cut,
            synth,
            cmd,
            in_flight: false,
            pending_synth: false,
            last_submit: None,
        };
        t1.init_layouts()?;
        Ok(t1)
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    /// Switches to other parameters, keeping the frames uploaded so far: a
    /// slower GPU can drop to a cheaper search mid-stream. Only the number of
    /// pyramid levels is fixed at creation. (A changed `me_finest` gets new
    /// motion fields; the old ones are freed with T1.)
    pub fn set_params(&mut self, params: Params) -> Result<()> {
        self.wait_idle()?;
        ensure!(
            params.levels == self.params.levels,
            "levels are fixed at creation"
        );
        check_params(self.width, self.height, &params)?;
        if params.me_finest != self.params.me_finest {
            let (fields, prev, extrap_field, claims) =
                field_buffers(&mut self.owned, self.width, self.height, &params)?;
            self.fields = fields;
            self.prev = prev;
            self.extrap_field = extrap_field;
            self.claims = claims;
            self.has_prev = false;
            // Costs on another level aren't comparable.
            self.cost_history = 0.0;
            self.history_calls = 0;
        }
        self.params = params;
        Ok(())
    }

    /// Number of source frame slots.
    pub fn slots(&self) -> usize {
        self.slots.len()
    }

    /// Output NV12 image views (`R8_UNORM` luma, `R8G8_UNORM` interleaved
    /// chroma), permanently in `vk::ImageLayout::GENERAL`. Valid until `T1`
    /// is dropped.
    pub fn output_views(&self) -> (vk::ImageView, vk::ImageView) {
        (self.out_y_view, self.out_uv_view)
    }

    /// Source slot NV12 image views (mip-0 `R8_UNORM` luma, `R8G8_UNORM`
    /// interleaved chroma), permanently in `vk::ImageLayout::GENERAL`.
    pub fn slot_views(&self, slot: usize) -> Option<(vk::ImageView, vk::ImageView)> {
        self.slots.get(slot).map(|s| (s.levels[0], s.chroma_view))
    }

    /// Waits for any in-flight async upload or synthesis to finish. If it was
    /// a synthesis, updates scene-cut history and returns its GPU time (ms;
    /// wall time when the queue has no timestamps).
    pub fn wait_idle(&mut self) -> Result<Option<f64>> {
        if !self.in_flight {
            return Ok(None);
        }
        let d = &self.owned.gpu.device;
        // SAFETY: `in_flight` guarantees `fence` was submitted and not reset.
        let waited = unsafe { d.wait_for_fences(&[self.owned.fence], true, u64::MAX) };
        let wall_ms = self
            .last_submit
            .take()
            .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);
        // SAFETY: fence is signalled (or wait failed); reset before returning.
        unsafe { d.reset_fences(&[self.owned.fence])? };
        self.in_flight = false;
        let was_synth = std::mem::take(&mut self.pending_synth);
        waited.context("waiting for the GPU")?;
        if !was_synth {
            return Ok(None);
        }
        // SAFETY: host-visible verdict buffer written by the finished submit.
        let verdict = unsafe { std::ptr::read_volatile(self.verdict.ptr.cast::<[u32; 4]>()) };
        let scene_cut = verdict[0] != 0;
        let mean_cost = f32::from_bits(verdict[1]);
        self.record_cost(scene_cut, mean_cost);
        let gpu_ms = if self.owned.gpu.has_timestamps() {
            self.read_timestamps(2)?[0]
        } else {
            wall_ms
        };
        Ok(Some(gpu_ms))
    }

    fn record_cost(&mut self, scene_cut: bool, mean_cost: f32) {
        if !scene_cut && mean_cost.is_finite() {
            self.cost_history = if self.history_calls == 0 {
                mean_cost
            } else {
                self.cost_history + HISTORY_WEIGHT * (mean_cost - self.cost_history)
            };
            self.history_calls = self.history_calls.saturating_add(1);
        }
    }

    /// Copies a frame into `slot` and builds its pyramid asynchronously on the
    /// queue (without blocking on a fence). Ends with a barrier making the
    /// slot readable by compute and fragment shaders on the same queue.
    /// Returns the GPU time (ms) of the previous async synthesis, if any.
    pub fn upload_planes_async(&mut self, slot: usize, planes: [&[u8]; 3]) -> Result<Option<f64>> {
        ensure!(slot < self.slots.len(), "no slot {slot}");
        self.check_planes([planes[0].len(), planes[1].len(), planes[2].len()])?;
        let (cmd, prev_ms) = self.begin_fast(false)?;
        self.stage_planes(planes);
        self.record_upload_copy(cmd, slot);
        self.barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::SHADER_READ,
        );
        self.record_pyramid(cmd, slot, None);
        self.submit_async(false)?;
        Ok(prev_ms)
    }

    /// Synthesizes into T1's GPU output images (`output_views()`) without
    /// readback and without blocking on a fence. Ends with a barrier making
    /// `output_views()` readable by fragment shaders on the same queue.
    /// Returns the GPU time (ms) of the previous async synthesis, if any.
    pub fn synthesize_gpu_async(&mut self, a: usize, b: usize, t: f32) -> Result<Option<f64>> {
        self.check_synth_args(a, b, t)?;
        let (cmd, prev_ms) = self.begin_fast(true)?;
        self.record_synth_passes(cmd, a, b, t, false);
        self.timestamp(cmd, 1);
        self.barrier(
            cmd,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_WRITE,
            vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_READ,
        );
        self.submit_async(true)?;
        std::mem::swap(&mut self.fields[0], &mut self.prev);
        self.has_prev = true;
        Ok(prev_ms)
    }

    /// Uploads `planes` into `slot`, builds its pyramid, and synthesizes
    /// `(a, b, t)` into `output_views()` in a single GPU submission with no
    /// intermediate fence stall and no readback.
    pub fn upload_and_synthesize_gpu_async(
        &mut self,
        slot: usize,
        planes: [&[u8]; 3],
        a: usize,
        b: usize,
        t: f32,
    ) -> Result<Option<f64>> {
        ensure!(slot < self.slots.len(), "no slot {slot}");
        self.check_planes([planes[0].len(), planes[1].len(), planes[2].len()])?;
        self.check_synth_args(a, b, t)?;
        let (cmd, prev_ms) = self.begin_fast(false)?;
        self.stage_planes(planes);
        self.record_upload_copy(cmd, slot);
        self.barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::SHADER_READ,
        );
        if self.owned.queries != vk::QueryPool::null() {
            // SAFETY: recording into our command buffer.
            unsafe {
                self.owned
                    .gpu
                    .device
                    .cmd_reset_query_pool(cmd, self.owned.queries, 0, 2);
            }
        }
        // Time pyramid + synthesis together (same metric as T1 total).
        self.timestamp(cmd, 0);
        self.record_pyramid(cmd, slot, None);
        self.record_synth_passes(cmd, a, b, t, false);
        self.timestamp(cmd, 1);
        self.barrier(
            cmd,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_WRITE,
            vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_READ,
        );
        self.submit_async(true)?;
        std::mem::swap(&mut self.fields[0], &mut self.prev);
        self.has_prev = true;
        Ok(prev_ms)
    }

    /// The motion field of the last [`T1::synthesize`] call on the finest
    /// level searched, row by row: vector (full-resolution pixels per A-to-B
    /// interval), cost and texture (8-bit units); and the grid size. For
    /// inspection.
    pub fn last_field(&mut self) -> Result<(Vec<[f32; 4]>, [u32; 2])> {
        ensure!(self.has_prev, "no motion field yet");
        let field = self.prev;
        let size = u64::from(field.grid[0] * field.grid[1]) * FIELD_ENTRY;
        ensure!(
            size <= Frame::size(self.width, self.height) as u64,
            "field larger than the readback buffer"
        );
        let cmd = self.begin()?;
        // SAFETY: recording into our command buffer; both buffers are ours
        // and at least `size` bytes.
        unsafe {
            self.owned.gpu.device.cmd_copy_buffer(
                cmd,
                field.buf.buffer,
                self.readback.buffer,
                &[vk::BufferCopy {
                    src_offset: 0,
                    dst_offset: 0,
                    size,
                }],
            );
        }
        self.barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::HOST,
            vk::AccessFlags::HOST_READ,
        );
        self.submit()?;
        // SAFETY: the finished submit wrote `size` bytes of 16-byte entries.
        let raw = unsafe {
            std::slice::from_raw_parts(
                self.readback.ptr.cast::<[f32; 4]>(),
                (size / FIELD_ENTRY) as usize,
            )
        };
        Ok((raw.to_vec(), field.grid))
    }

    /// Drops the motion and cost history, e.g. after a seek. Scene changes
    /// don't need this; the search recovers on its own.
    pub fn forget_motion(&mut self) {
        self.has_prev = false;
        self.cost_history = 0.0;
        self.history_calls = 0;
    }

    /// Copies a frame into `slot` and builds its pyramid.
    pub fn upload(&mut self, slot: usize, frame: &Frame) -> Result<UploadStats> {
        self.check_size(frame)?;
        self.copy_in(slot, [frame.y(), frame.u(), frame.v()], true)
    }

    /// [`T1::upload`] from three separate planes, tightly packed: Y, U, V.
    pub fn upload_planes(&mut self, slot: usize, planes: [&[u8]; 3]) -> Result<UploadStats> {
        self.copy_in(slot, planes, true)
    }

    /// Copies a frame into `slot` without building its pyramid, which leaves
    /// the slot unfit for [`T1::synthesize`] until [`T1::rebuild_pyramid`].
    /// For measuring what the copy alone costs.
    pub fn load(&mut self, slot: usize, frame: &Frame) -> Result<UploadStats> {
        self.check_size(frame)?;
        self.copy_in(slot, [frame.y(), frame.u(), frame.v()], false)
    }

    fn check_size(&self, frame: &Frame) -> Result<()> {
        ensure!(
            frame.width == self.width && frame.height == self.height,
            "frame is {}x{}, expected {}x{}",
            frame.width,
            frame.height,
            self.width,
            self.height
        );
        Ok(())
    }

    /// Plane lengths for this size: Y, then U and V.
    fn check_planes(&self, lens: [usize; 3]) -> Result<()> {
        let n = (self.width * self.height) as usize;
        ensure!(
            lens == [n, n / 4, n / 4],
            "planes are {lens:?} bytes, expected {:?} for {}x{}",
            [n, n / 4, n / 4],
            self.width,
            self.height
        );
        Ok(())
    }

    fn stage_planes(&mut self, [y, u, v]: [&[u8]; 3]) {
        let n = (self.width * self.height) as usize;
        // SAFETY: the staging buffer is Frame::size bytes, mapped, and not in
        // use by the GPU (caller waited via `begin` / `begin_fast`).
        let staging = unsafe { std::slice::from_raw_parts_mut(self.staging.ptr, n + n / 2) };
        staging[..n].copy_from_slice(y);
        interleave_uv(u, v, &mut staging[n..]);
    }

    fn record_upload_copy(&self, cmd: vk::CommandBuffer, slot: usize) {
        let n = (self.width * self.height) as usize;
        let d = &self.owned.gpu.device;
        let s = &self.slots[slot];
        let layers = vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        // SAFETY: recording into our command buffer; images are in GENERAL.
        unsafe {
            d.cmd_copy_buffer_to_image(
                cmd,
                self.staging.buffer,
                s.luma,
                vk::ImageLayout::GENERAL,
                &[vk::BufferImageCopy::default()
                    .image_subresource(layers)
                    .image_extent(vk::Extent3D {
                        width: self.width,
                        height: self.height,
                        depth: 1,
                    })],
            );
            d.cmd_copy_buffer_to_image(
                cmd,
                self.staging.buffer,
                s.chroma,
                vk::ImageLayout::GENERAL,
                &[vk::BufferImageCopy::default()
                    .buffer_offset(n as u64)
                    .image_subresource(layers)
                    .image_extent(vk::Extent3D {
                        width: self.width / 2,
                        height: self.height / 2,
                        depth: 1,
                    })],
            );
        }
    }

    fn copy_in(
        &mut self,
        slot: usize,
        planes: [&[u8]; 3],
        pyramid: bool,
    ) -> Result<UploadStats> {
        ensure!(slot < self.slots.len(), "no slot {slot}");
        self.check_planes([planes[0].len(), planes[1].len(), planes[2].len()])?;
        let cmd = self.begin()?;
        self.stage_planes(planes);
        self.record_upload_copy(cmd, slot);
        self.timestamp(cmd, 1);
        self.barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_READ,
        );
        if pyramid {
            self.record_pyramid(cmd, slot, Some(2));
        } else {
            self.timestamp(cmd, 2);
        }
        let wall_ms = self.submit()?;
        let ts = self.read_timestamps(3)?;
        Ok(UploadStats {
            copy_ms: ts[0],
            pyramid_ms: ts[1],
            wall_ms,
        })
    }

    /// Rebuilds the pyramid of a slot already holding a frame, as when a
    /// decoder has written it in place. Returns GPU milliseconds.
    pub fn rebuild_pyramid(&mut self, slot: usize) -> Result<f64> {
        ensure!(slot < self.slots.len(), "no slot {slot}");
        let cmd = self.begin()?;
        self.record_pyramid(cmd, slot, Some(1));
        self.submit()?;
        Ok(self.read_timestamps(2)?[0])
    }

    fn check_synth_args(&self, a: usize, b: usize, t: f32) -> Result<()> {
        ensure!(
            a < self.slots.len() && b < self.slots.len() && a != b,
            "bad slots {a}, {b}"
        );
        ensure!(
            t.is_finite() && t > 0.0 && t != 1.0,
            "t must be in (0, 1) or above 1, got {t}"
        );
        Ok(())
    }

    /// Makes the frame at time `t` (A = slot `a` at 0, B = slot `b` at 1) and,
    /// if `out` is given, copies it there.
    pub fn synthesize(
        &mut self,
        a: usize,
        b: usize,
        t: f32,
        out: Option<&mut Frame>,
    ) -> Result<SynthStats> {
        if let Some(out) = &out {
            ensure!(
                out.width == self.width && out.height == self.height,
                "output frame has the wrong size"
            );
        }
        self.synthesize_planes(a, b, t, out.map(Frame::planes_mut))
    }

    /// [`T1::synthesize`] into three separate planes, tightly packed: Y, U, V.
    pub fn synthesize_planes(
        &mut self,
        a: usize,
        b: usize,
        t: f32,
        out: Option<[&mut [u8]; 3]>,
    ) -> Result<SynthStats> {
        self.check_synth_args(a, b, t)?;
        if let Some([y, u, v]) = &out {
            self.check_planes([y.len(), u.len(), v.len()])?;
        }
        let cmd = self.begin()?;
        self.record_synth_passes(cmd, a, b, t, true);

        let n = (self.width * self.height) as usize;
        if out.is_some() {
            self.barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::AccessFlags::SHADER_WRITE,
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_READ,
            );
            let layers = vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            };
            let d = &self.owned.gpu.device;
            // SAFETY: recording into our command buffer; images are in GENERAL.
            unsafe {
                d.cmd_copy_image_to_buffer(
                    cmd,
                    self.out_y,
                    vk::ImageLayout::GENERAL,
                    self.readback.buffer,
                    &[vk::BufferImageCopy::default()
                        .image_subresource(layers)
                        .image_extent(vk::Extent3D {
                            width: self.width,
                            height: self.height,
                            depth: 1,
                        })],
                );
                d.cmd_copy_image_to_buffer(
                    cmd,
                    self.out_uv,
                    vk::ImageLayout::GENERAL,
                    self.readback.buffer,
                    &[vk::BufferImageCopy::default()
                        .buffer_offset(n as u64)
                        .image_subresource(layers)
                        .image_extent(vk::Extent3D {
                            width: self.width / 2,
                            height: self.height / 2,
                            depth: 1,
                        })],
                );
            }
            self.timestamp(cmd, 5);
            self.barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::HOST,
                vk::AccessFlags::HOST_READ,
            );
        } else {
            self.timestamp(cmd, 5);
        }
        let wall_ms = self.submit()?;
        let ts = self.read_timestamps(6)?;

        // SAFETY: host-visible, written by the finished submit.
        let verdict = unsafe { std::ptr::read_volatile(self.verdict.ptr.cast::<[u32; 4]>()) };
        if let Some([y, u, v]) = out {
            // SAFETY: the readback buffer holds a whole NV12 frame written by
            // the finished submit.
            let src = unsafe { std::slice::from_raw_parts(self.readback.ptr, n + n / 2) };
            y.copy_from_slice(&src[..n]);
            deinterleave_uv(&src[n..], u, v);
        }

        // This field seeds the next call.
        std::mem::swap(&mut self.fields[0], &mut self.prev);
        self.has_prev = true;
        let stats = SynthStats {
            me_ms: ts[0],
            splat_ms: ts[1],
            cut_ms: ts[2],
            synth_ms: ts[3],
            readback_ms: ts[4],
            wall_ms,
            scene_cut: verdict[0] != 0,
            mean_cost: f32::from_bits(verdict[1]),
            bad_fraction: f32::from_bits(verdict[2]),
            hist_change: f32::from_bits(verdict[3]),
        };
        self.record_cost(stats.scene_cut, stats.mean_cost);
        Ok(stats)
    }

    fn record_synth_passes(
        &self,
        cmd: vk::CommandBuffer,
        a: usize,
        b: usize,
        t: f32,
        detailed_ts: bool,
    ) {
        let p = self.params;
        // Prediction searches on B's grid and carries the field forward.
        let extrap = t > 1.0;
        let temporal = self.has_prev && p.temporal;
        let prev_block = (BLOCK << p.me_finest) as f32;
        for i in (0..self.fields.len()).rev() {
            let level = p.me_finest + i as u32;
            let field = self.fields[i];
            let coarse = self.fields.get(i + 1).copied();
            let use_sparse = p.sparse && i <= 1;
            let pc = MePc {
                level_size: [
                    (self.width >> level).max(1) as f32,
                    (self.height >> level).max(1) as f32,
                ],
                grid: [field.grid[0] as i32, field.grid[1] as i32],
                coarse_grid: coarse.map_or([0, 0], |c| [c.grid[0] as i32, c.grid[1] as i32]),
                prev_grid: if temporal {
                    [self.prev.grid[0] as i32, self.prev.grid[1] as i32]
                } else {
                    [0, 0]
                },
                prev_block: [prev_block; 2],
                lod: level as f32,
                scale: (1u32 << level) as f32,
                t: if extrap { 1.0 } else { t },
                lambda: p.lambda,
                temporal_lambda: if level >= TEMPORAL_COARSE_LEVEL {
                    p.temporal_lambda
                } else {
                    p.lambda
                },
                // Coarse levels have little texture left, so a bias there
                // would pin slow-looking motion to zero for good.
                zero_bias: if i == 0 { p.zero_bias } else { 0.0 },
                search: p.search,
                subpel: if i == 0 { p.subpel as i32 } else { 0 },
                sparse: i32::from(use_sparse),
                steps: if i == 0 { p.steps } else { p.steps.min(2) },
            };
            let binds = [
                Bind::Sampled(self.slots[a].pyramid),
                Bind::Sampled(self.slots[b].pyramid),
                Bind::Buffer(coarse.unwrap_or(self.prev).buf.buffer),
                Bind::Buffer(self.prev.buf.buffer),
                Bind::Buffer(field.buf.buffer),
            ];
            let idx = (usize::from(i == 0) << 2) | (usize::from(extrap) << 1) | usize::from(use_sparse);
            let me_pipe = &self.me[idx];
            self.dispatch(
                cmd,
                me_pipe,
                &binds,
                bytes(&pc),
                [field.grid[0], field.grid[1]],
            );
            if detailed_ts && i == 0 {
                self.timestamp(cmd, 1);
                if !extrap {
                    // No carry-forward stage: an empty interval, without the
                    // barrier that stage would need.
                    self.timestamp(cmd, 2);
                }
            }
            self.compute_barrier(cmd);
        }

        let finest = self.fields[0];
        if extrap {
            let d = &self.owned.gpu.device;
            // SAFETY: recording into our command buffer; the claims buffer is
            // ours and has TRANSFER_DST usage.
            unsafe { d.cmd_fill_buffer(cmd, self.claims.buffer, 0, vk::WHOLE_SIZE, 0) };
            self.barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
            );
            // Pick the coarsest motion field with >= 6 blocks (up to 32) so the
            // median reliably estimates dominant camera motion across the frame.
            let vcam_field = self
                .fields
                .iter()
                .rev()
                .find(|f| f.grid[0] * f.grid[1] >= 6)
                .unwrap_or_else(|| self.fields.last().unwrap());
            let coarse_count = (vcam_field.grid[0] * vcam_field.grid[1]).min(32) as i32;
            let pc = SplatPc {
                grid: [finest.grid[0] as i32, finest.grid[1] as i32],
                block: prev_block,
                dt: t - 1.0,
                coarse_count,
            };
            let binds = [
                Bind::Buffer(finest.buf.buffer),
                Bind::Buffer(self.extrap_field.buffer),
                Bind::Buffer(self.claims.buffer),
                Bind::Buffer(vcam_field.buf.buffer),
            ];
            self.dispatch(
                cmd,
                &self.splat,
                &binds,
                bytes(&pc),
                [(finest.grid[0] * finest.grid[1]).div_ceil(64), 1],
            );
            if detailed_ts {
                self.timestamp(cmd, 2);
            }
            // cut.comp reads only `finest`, not `claims`, so it needs no
            // barrier after splat; the barrier after cut orders both before
            // synth.comp.
        }

        let pc = CutPc {
            count: finest.grid[0] * finest.grid[1],
            mean_limit: p.cut_mean,
            bad_cost: p.cut_bad_cost,
            bad_limit: p.cut_bad_fraction,
            spike_limit: if self.history_calls >= HISTORY_MIN_CALLS {
                (p.cut_spike * self.cost_history).max(p.cut_spike_min)
            } else {
                f32::MAX
            },
            hist_lod: HIST_LEVEL.min(p.levels - 1) as i32,
            hist_cost: p.cut_hist_cost,
            hist_spike: if self.history_calls >= HISTORY_MIN_CALLS {
                p.cut_hist_spike * self.cost_history
            } else {
                0.0
            },
            hist_limit: p.cut_hist,
        };
        let binds = [
            Bind::Buffer(finest.buf.buffer),
            Bind::Buffer(self.verdict.buffer),
            Bind::Sampled(self.slots[a].pyramid),
            Bind::Sampled(self.slots[b].pyramid),
        ];
        self.dispatch(cmd, &self.cut, &binds, bytes(&pc), [1, 1]);
        if detailed_ts {
            self.timestamp(cmd, 3);
        }
        self.compute_barrier(cmd);

        let pc = SynthPc {
            size: [self.width as f32, self.height as f32],
            grid: [finest.grid[0] as i32, finest.grid[1] as i32],
            block: prev_block,
            t,
            sigma: p.sigma,
            zero_prior: p.zero_prior,
            smooth_prior: p.smooth_prior,
            static_limit: p.static_limit,
            static_texture: p.static_texture,
            splat: i32::from(extrap),
        };
        let synth_field = if extrap {
            self.extrap_field.buffer
        } else {
            finest.buf.buffer
        };
        let binds = [
            Bind::Sampled(self.slots[a].pyramid),
            Bind::Sampled(self.slots[a].chroma_view),
            Bind::Sampled(self.slots[b].pyramid),
            Bind::Sampled(self.slots[b].chroma_view),
            Bind::Buffer(synth_field),
            Bind::Buffer(self.verdict.buffer),
            Bind::Storage(self.out_y_view),
            Bind::Storage(self.out_uv_view),
            Bind::Buffer(self.claims.buffer),
        ];
        self.dispatch(
            cmd,
            &self.synth[usize::from(extrap)],
            &binds,
            bytes(&pc),
            [(self.width / 2).div_ceil(8), (self.height / 2).div_ceil(8)],
        );
        if detailed_ts {
            self.timestamp(cmd, 4);
        }
    }

    /// Records the pyramid build, optionally writing timestamp `end` after the
    /// last level.
    fn record_pyramid(&self, cmd: vk::CommandBuffer, slot: usize, end: Option<u32>) {
        let s = &self.slots[slot];
        for l in 1..self.params.levels {
            let pc = DownPc {
                src_size: [
                    (self.width >> (l - 1)).max(1) as f32,
                    (self.height >> (l - 1)).max(1) as f32,
                ],
                dst_size: [
                    (self.width >> l).max(1) as i32,
                    (self.height >> l).max(1) as i32,
                ],
            };
            let binds = [
                Bind::Sampled(s.levels[l as usize - 1]),
                Bind::Storage(s.levels[l as usize]),
            ];
            self.dispatch(
                cmd,
                &self.down,
                &binds,
                bytes(&pc),
                [
                    (pc.dst_size[0] as u32).div_ceil(8),
                    (pc.dst_size[1] as u32).div_ceil(8),
                ],
            );
            if l == self.params.levels - 1 {
                if let Some(end) = end {
                    self.timestamp(cmd, end);
                }
            }
            self.compute_barrier(cmd);
        }
    }

    /// Moves every image to GENERAL, where they stay.
    fn init_layouts(&mut self) -> Result<()> {
        let cmd = self.begin()?;
        let barriers: Vec<_> = self
            .owned
            .images
            .iter()
            .map(|&(image, _)| {
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: vk::REMAINING_MIP_LEVELS,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
            })
            .collect();
        // SAFETY: recording into our command buffer.
        unsafe {
            self.owned.gpu.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers,
            );
        }
        self.submit()?;
        Ok(())
    }

    fn begin(&mut self) -> Result<vk::CommandBuffer> {
        self.wait_idle()?;
        let d = &self.owned.gpu.device;
        // SAFETY: the command buffer is idle (waited above).
        unsafe {
            d.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            if self.owned.queries != vk::QueryPool::null() {
                d.cmd_reset_query_pool(self.cmd, self.owned.queries, 0, QUERIES);
            }
        }
        self.timestamp(self.cmd, 0);
        // Order against everything submitted earlier on the queue.
        self.barrier(
            self.cmd,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::MEMORY_WRITE,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
        );
        Ok(self.cmd)
    }

    fn begin_fast(&mut self, with_timestamp: bool) -> Result<(vk::CommandBuffer, Option<f64>)> {
        let prev_ms = self.wait_idle()?;
        let d = &self.owned.gpu.device;
        // SAFETY: the command buffer is idle (waited above).
        unsafe {
            d.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            if with_timestamp && self.owned.queries != vk::QueryPool::null() {
                d.cmd_reset_query_pool(self.cmd, self.owned.queries, 0, 2);
            }
        }
        if with_timestamp {
            self.timestamp(self.cmd, 0);
        }
        // Order against everything submitted earlier on the queue (including
        // prior fragment reads of `out_y`/`out_uv` on a shared queue).
        self.barrier(
            self.cmd,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::MEMORY_WRITE | vk::AccessFlags::MEMORY_READ,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
        );
        Ok((self.cmd, prev_ms))
    }

    fn submit_async(&mut self, is_synth: bool) -> Result<()> {
        let gpu = &self.owned.gpu;
        let d = &gpu.device;
        let cmds = [self.cmd];
        // SAFETY: a fully recorded command buffer; the fence is unsignalled;
        // the queue is locked while it is used.
        unsafe {
            d.end_command_buffer(self.cmd)?;
            {
                let _queue = gpu.queue_lock.lock().unwrap_or_else(|e| e.into_inner());
                d.queue_submit(
                    gpu.queue,
                    &[vk::SubmitInfo::default().command_buffers(&cmds)],
                    self.owned.fence,
                )?;
            }
        }
        self.in_flight = true;
        self.pending_synth = is_synth;
        self.last_submit = Some(Instant::now());
        Ok(())
    }

    /// Submits the command buffer and waits; returns host milliseconds.
    fn submit(&mut self) -> Result<f64> {
        let gpu = &self.owned.gpu;
        let d = &gpu.device;
        let cmds = [self.cmd];
        // SAFETY: a fully recorded command buffer; the fence is unsignalled;
        // the queue is locked while it is used.
        unsafe {
            d.end_command_buffer(self.cmd)?;
            let start = Instant::now();
            {
                let _queue = gpu.queue_lock.lock().unwrap_or_else(|e| e.into_inner());
                d.queue_submit(
                    gpu.queue,
                    &[vk::SubmitInfo::default().command_buffers(&cmds)],
                    self.owned.fence,
                )?;
            }
            let waited = d.wait_for_fences(&[self.owned.fence], true, u64::MAX);
            let elapsed = start.elapsed().as_secs_f64() * 1e3;
            d.reset_fences(&[self.owned.fence])?;
            waited.context("waiting for the GPU")?;
            Ok(elapsed)
        }
    }

    /// Timestamps go right after a stage's last command and before the barrier
    /// that follows it (begin() writes number 0). Some drivers can only time
    /// whole runs of dispatches between barriers: Honeykrisp writes a
    /// timestamp when the run that is open at the time ends, so a timestamp
    /// placed after a barrier would include the next stage's first dispatch.
    fn timestamp(&self, cmd: vk::CommandBuffer, index: u32) {
        if self.owned.queries != vk::QueryPool::null() {
            // SAFETY: recording into our command buffer; the query was reset
            // in begin().
            unsafe {
                self.owned.gpu.device.cmd_write_timestamp(
                    cmd,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    self.owned.queries,
                    index,
                );
            }
        }
    }

    /// Milliseconds between consecutive timestamps 0..count.
    fn read_timestamps(&self, count: u32) -> Result<Vec<f64>> {
        let Some(period) = self.owned.gpu.timestamp_period else {
            return Ok(vec![0.0; count.saturating_sub(1) as usize]);
        };
        let mut ticks = vec![0u64; count as usize];
        // SAFETY: the queries were written by the finished submit.
        unsafe {
            self.owned.gpu.device.get_query_pool_results(
                self.owned.queries,
                0,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )?;
        }
        Ok(ticks
            .windows(2)
            .map(|w| w[1].wrapping_sub(w[0]) as f64 * period / 1e6)
            .collect())
    }

    fn barrier(
        &self,
        cmd: vk::CommandBuffer,
        src_stage: vk::PipelineStageFlags,
        src: vk::AccessFlags,
        dst_stage: vk::PipelineStageFlags,
        dst: vk::AccessFlags,
    ) {
        let barrier = vk::MemoryBarrier::default()
            .src_access_mask(src)
            .dst_access_mask(dst);
        // SAFETY: recording into our command buffer.
        unsafe {
            self.owned.gpu.device.cmd_pipeline_barrier(
                cmd,
                src_stage,
                dst_stage,
                vk::DependencyFlags::empty(),
                &[barrier],
                &[],
                &[],
            );
        }
    }

    fn compute_barrier(&self, cmd: vk::CommandBuffer) {
        self.barrier(
            cmd,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_WRITE,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
        );
    }

    fn dispatch(
        &self,
        cmd: vk::CommandBuffer,
        pipe: &Pipe,
        binds: &[Bind],
        push: &[u8],
        groups: [u32; 2],
    ) {
        let mut images = Vec::with_capacity(binds.len());
        let mut buffers = Vec::with_capacity(binds.len());
        for bind in binds {
            match *bind {
                Bind::Sampled(view) => images.push(vk::DescriptorImageInfo {
                    sampler: self.sampler,
                    image_view: view,
                    image_layout: vk::ImageLayout::GENERAL,
                }),
                Bind::Storage(view) => images.push(vk::DescriptorImageInfo {
                    sampler: vk::Sampler::null(),
                    image_view: view,
                    image_layout: vk::ImageLayout::GENERAL,
                }),
                Bind::Buffer(buffer) => buffers.push(vk::DescriptorBufferInfo {
                    buffer,
                    offset: 0,
                    range: vk::WHOLE_SIZE,
                }),
            }
        }
        let (mut i, mut b) = (0, 0);
        let writes: Vec<_> = binds
            .iter()
            .enumerate()
            .map(|(binding, bind)| {
                let w = vk::WriteDescriptorSet::default().dst_binding(binding as u32);
                match bind {
                    Bind::Sampled(_) | Bind::Storage(_) => {
                        let ty = if matches!(bind, Bind::Sampled(_)) {
                            vk::DescriptorType::COMBINED_IMAGE_SAMPLER
                        } else {
                            vk::DescriptorType::STORAGE_IMAGE
                        };
                        i += 1;
                        w.descriptor_type(ty).image_info(&images[i - 1..i])
                    }
                    Bind::Buffer(_) => {
                        b += 1;
                        w.descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                            .buffer_info(&buffers[b - 1..b])
                    }
                }
            })
            .collect();
        let d = &self.owned.gpu.device;
        // SAFETY: recording into our command buffer with descriptors that
        // match the pipeline's push-descriptor set layout.
        unsafe {
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipe.pipeline);
            self.owned.gpu.push_descriptor.cmd_push_descriptor_set(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                pipe.layout,
                0,
                &writes,
            );
            d.cmd_push_constants(cmd, pipe.layout, vk::ShaderStageFlags::COMPUTE, 0, push);
            d.cmd_dispatch(cmd, groups[0], groups[1], 1);
        }
    }
}
