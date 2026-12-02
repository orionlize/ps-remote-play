// SPDX-License-Identifier: AGPL-3.0-only
//! Vulkan setup for compute: instance, one device, one queue.
//!
//! Environment:
//! - `PS_VK_DEVICE=<text>`: use the first device whose name contains it
//!   (case-insensitive); default is the first discrete GPU, then integrated,
//!   then anything else (lavapipe last).
//! - `PS_VK_VALIDATION=1`: enable `VK_LAYER_KHRONOS_validation` and count
//!   its errors ([`validation_errors`]).

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;

static VALIDATION_ERRORS: AtomicUsize = AtomicUsize::new(0);

/// Validation-layer errors reported so far in this process.
pub fn validation_errors() -> usize {
    VALIDATION_ERRORS.load(Ordering::SeqCst)
}

const IMAGE_FEATURES: vk::FormatFeatureFlags = vk::FormatFeatureFlags::from_raw(
    vk::FormatFeatureFlags::SAMPLED_IMAGE.as_raw()
        | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR.as_raw()
        | vk::FormatFeatureFlags::STORAGE_IMAGE.as_raw()
        | vk::FormatFeatureFlags::TRANSFER_SRC.as_raw()
        | vk::FormatFeatureFlags::TRANSFER_DST.as_raw(),
);

pub struct Gpu {
    _entry: Option<ash::Entry>,
    pub(crate) instance: ash::Instance,
    debug: Option<(ash::ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
    pub(crate) device: ash::Device,
    pub(crate) push_descriptor: ash::khr::push_descriptor::Device,
    pub(crate) queue: vk::Queue,
    /// Held around every use of `queue`, which Vulkan requires to be
    /// externally synchronized.
    pub(crate) queue_lock: Mutex<()>,
    pub(crate) queue_family: u32,
    memory: vk::PhysicalDeviceMemoryProperties,
    /// Nanoseconds per timestamp tick; `None` if the queue has no timestamps.
    pub(crate) timestamp_period: Option<f64>,
    /// True when `Gpu` created (and must destroy) `instance` and `device`.
    owned_device: bool,
    pub name: String,
    pub driver: String,
    pub device_type: vk::PhysicalDeviceType,
    pub subgroup_size: u32,
    pub shader_float16: bool,
}

impl Gpu {
    pub fn new() -> Result<Arc<Gpu>> {
        // SAFETY: loads libvulkan; nothing else touches it concurrently.
        let entry =
            unsafe { ash::Entry::load() }.context("loading the Vulkan loader (libvulkan.so.1)")?;
        let validation = std::env::var_os("PS_VK_VALIDATION").is_some_and(|v| v != "0");
        let layer = c"VK_LAYER_KHRONOS_validation";
        // SAFETY: plain query.
        let have_layer = validation
            && unsafe { entry.enumerate_instance_layer_properties() }?
                .iter()
                .any(|l| l.layer_name_as_c_str() == Ok(layer));
        if validation && !have_layer {
            log::warn!("PS_VK_VALIDATION is set, but {layer:?} is not installed");
        }
        let layers: Vec<*const c_char> = if have_layer {
            vec![layer.as_ptr()]
        } else {
            Vec::new()
        };
        let extensions: Vec<*const c_char> = if have_layer {
            vec![ash::ext::debug_utils::NAME.as_ptr()]
        } else {
            Vec::new()
        };
        let app = vk::ApplicationInfo::default()
            .application_name(c"ps-streaming")
            .api_version(vk::API_VERSION_1_2);
        let info = vk::InstanceCreateInfo::default()
            .application_info(&app)
            .enabled_layer_names(&layers)
            .enabled_extension_names(&extensions);
        // SAFETY: valid create info; the pointers outlive the call.
        let instance =
            unsafe { entry.create_instance(&info, None) }.context("creating a Vulkan instance")?;

        let debug = if have_layer {
            let utils = ash::ext::debug_utils::Instance::new(&entry, &instance);
            let info = vk::DebugUtilsMessengerCreateInfoEXT::default()
                .message_severity(
                    vk::DebugUtilsMessageSeverityFlagsEXT::WARNING
                        | vk::DebugUtilsMessageSeverityFlagsEXT::ERROR,
                )
                .message_type(
                    vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                        | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                        | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
                )
                .pfn_user_callback(Some(debug_callback));
            // SAFETY: valid create info; the callback is a plain function.
            match unsafe { utils.create_debug_utils_messenger(&info, None) } {
                Ok(messenger) => Some((utils, messenger)),
                Err(e) => {
                    log::warn!("could not install the validation callback: {e}");
                    None
                }
            }
        } else {
            None
        };

        match Self::open(&instance) {
            Ok(opened) => Ok(Arc::new(Gpu {
                _entry: Some(entry),
                instance,
                debug,
                device: opened.device,
                push_descriptor: opened.push_descriptor,
                queue: opened.queue,
                queue_lock: Mutex::new(()),
                queue_family: opened.queue_family,
                memory: opened.memory,
                timestamp_period: opened.timestamp_period,
                owned_device: true,
                name: opened.name,
                driver: opened.driver,
                device_type: opened.device_type,
                subgroup_size: opened.subgroup_size,
                shader_float16: opened.shader_float16,
            })),
            Err(e) => {
                // SAFETY: nothing else was created from the instance.
                unsafe {
                    if let Some((utils, messenger)) = debug {
                        utils.destroy_debug_utils_messenger(messenger, None);
                    }
                    instance.destroy_instance(None);
                }
                Err(e)
            }
        }
    }

    fn open(instance: &ash::Instance) -> Result<Opened> {
        // SAFETY: plain queries on a live instance.
        let physical =
            unsafe { instance.enumerate_physical_devices() }.context("listing Vulkan devices")?;
        let wanted = std::env::var("PS_VK_DEVICE").ok().map(|w| w.to_lowercase());
        let mut best: Option<(u32, Candidate)> = None;
        let mut rejected = Vec::new();
        for pd in physical {
            match Candidate::check(instance, pd) {
                Ok(c) => {
                    if wanted
                        .as_ref()
                        .is_some_and(|w| !c.name.to_lowercase().contains(w.as_str()))
                    {
                        continue;
                    }
                    let score = match c.device_type {
                        vk::PhysicalDeviceType::DISCRETE_GPU => 4,
                        vk::PhysicalDeviceType::INTEGRATED_GPU => 3,
                        vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
                        vk::PhysicalDeviceType::CPU => 1,
                        _ => 0,
                    };
                    if best.as_ref().is_none_or(|(s, _)| score > *s) {
                        best = Some((score, c));
                    }
                }
                Err(e) => rejected.push(e.to_string()),
            }
        }
        let Some((_, c)) = best else {
            bail!(
                "no usable Vulkan device{}{}",
                wanted
                    .map(|w| format!(" matching {w:?}"))
                    .unwrap_or_default(),
                if rejected.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", rejected.join("; "))
                }
            );
        };

        let priorities = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(c.queue_family)
            .queue_priorities(&priorities)];
        let features =
            vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(true);
        let mut vk12 = vk::PhysicalDeviceVulkan12Features::default()
            .shader_float16(c.shader_float16);
        let extensions = [ash::khr::push_descriptor::NAME.as_ptr()];
        let info = vk::DeviceCreateInfo::default()
            .push_next(&mut vk12)
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions)
            .enabled_features(&features);
        // SAFETY: the device supports everything requested (checked above).
        let device = unsafe { instance.create_device(c.physical, &info, None) }
            .context("creating the device")?;
        // SAFETY: queue 0 of a family requested above.
        let queue = unsafe { device.get_device_queue(c.queue_family, 0) };
        let push_descriptor = ash::khr::push_descriptor::Device::new(instance, &device);
        // SAFETY: plain query.
        let memory = unsafe { instance.get_physical_device_memory_properties(c.physical) };
        Ok(Opened {
            device,
            push_descriptor,
            queue,
            queue_family: c.queue_family,
            memory,
            timestamp_period: c.timestamp_period,
            name: c.name,
            driver: c.driver,
            device_type: c.device_type,
            subgroup_size: c.subgroup_size,
            shader_float16: c.shader_float16,
        })
    }

    /// Wraps an existing Vulkan 1.2+ device and compute-capable queue owned by
    /// the caller so T1 can synthesize directly into GPU images presented by
    /// the caller (zero readback).
    ///
    /// # Safety
    /// `instance`, `physical`, `device` and `queue` must be valid Vulkan
    /// handles that outlive the returned `Gpu` and every `T1` created from it.
    /// `device` must have `VK_KHR_push_descriptor` and
    /// `shaderStorageImageExtendedFormats` enabled (and `shaderFloat16` if
    /// `shader_float16` is true); `queue` must belong to `queue_family` and
    /// not be submitted to concurrently with T1.
    pub unsafe fn from_shared(
        instance: ash::Instance,
        physical: vk::PhysicalDevice,
        device: ash::Device,
        queue: vk::Queue,
        queue_family: u32,
        shader_float16: bool,
    ) -> Result<Arc<Gpu>> {
        let c = Candidate::check(&instance, physical)?;
        // SAFETY: plain queries on a live instance / physical device.
        let families = unsafe { instance.get_physical_device_queue_family_properties(physical) };
        let Some(fam) = families.get(queue_family as usize) else {
            bail!("{}: bad queue family {queue_family}", c.name);
        };
        if !fam.queue_flags.contains(vk::QueueFlags::COMPUTE) {
            bail!("{}: queue family {queue_family} lacks COMPUTE", c.name);
        }
        let props = unsafe { instance.get_physical_device_properties(physical) };
        let timestamp_period =
            (fam.timestamp_valid_bits > 0).then_some(f64::from(props.limits.timestamp_period));
        let push_descriptor = ash::khr::push_descriptor::Device::new(&instance, &device);
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        Ok(Arc::new(Gpu {
            _entry: None,
            instance,
            debug: None,
            device,
            push_descriptor,
            queue,
            queue_lock: Mutex::new(()),
            queue_family,
            memory,
            timestamp_period,
            owned_device: false,
            name: c.name,
            driver: c.driver,
            device_type: c.device_type,
            subgroup_size: c.subgroup_size,
            shader_float16: shader_float16 && c.shader_float16,
        }))
    }

    /// Whether the queue records timestamps (stage times are zero otherwise).
    pub fn has_timestamps(&self) -> bool {
        self.timestamp_period.is_some()
    }

    pub(crate) fn memory_type(&self, bits: u32, wanted: &[vk::MemoryPropertyFlags]) -> Result<u32> {
        for flags in wanted {
            let found = (0..self.memory.memory_type_count).find(|&i| {
                bits & (1 << i) != 0
                    && self.memory.memory_types[i as usize]
                        .property_flags
                        .contains(*flags)
            });
            if let Some(i) = found {
                return Ok(i);
            }
        }
        Err(anyhow!("no memory type with {wanted:?} among {bits:#b}"))
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if !self.owned_device {
            return;
        }
        // SAFETY: every object created from the device is owned by
        // something holding an Arc<Gpu>, so all of them are gone by now.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            if let Some((utils, messenger)) = self.debug.take() {
                utils.destroy_debug_utils_messenger(messenger, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

struct Opened {
    device: ash::Device,
    push_descriptor: ash::khr::push_descriptor::Device,
    queue: vk::Queue,
    queue_family: u32,
    memory: vk::PhysicalDeviceMemoryProperties,
    timestamp_period: Option<f64>,
    name: String,
    driver: String,
    device_type: vk::PhysicalDeviceType,
    subgroup_size: u32,
    shader_float16: bool,
}

struct Candidate {
    physical: vk::PhysicalDevice,
    queue_family: u32,
    timestamp_period: Option<f64>,
    name: String,
    driver: String,
    device_type: vk::PhysicalDeviceType,
    subgroup_size: u32,
    shader_float16: bool,
}

impl Candidate {
    fn check(instance: &ash::Instance, pd: vk::PhysicalDevice) -> Result<Candidate> {
        // SAFETY: plain queries on a device of this instance.
        unsafe {
            let props = instance.get_physical_device_properties(pd);
            let name = props
                .device_name_as_c_str()
                .unwrap_or(c"?")
                .to_string_lossy()
                .into_owned();
            let version = props.api_version;
            if vk::api_version_major(version) == 1 && vk::api_version_minor(version) < 2 {
                bail!("{name}: Vulkan 1.2 or newer needed");
            }
            let has_push = instance
                .enumerate_device_extension_properties(pd)?
                .iter()
                .any(|e| e.extension_name_as_c_str() == Ok(ash::khr::push_descriptor::NAME));
            if !has_push {
                bail!("{name}: no VK_KHR_push_descriptor");
            }
            let families = instance.get_physical_device_queue_family_properties(pd);
            let Some(family) = families
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE))
            else {
                bail!("{name}: no compute queue");
            };

            let mut subgroup = vk::PhysicalDeviceSubgroupProperties::default();
            let mut driver = vk::PhysicalDeviceDriverProperties::default();
            let mut props2 = vk::PhysicalDeviceProperties2::default()
                .push_next(&mut subgroup)
                .push_next(&mut driver);
            instance.get_physical_device_properties2(pd, &mut props2);
            let ops = vk::SubgroupFeatureFlags::BASIC
                | vk::SubgroupFeatureFlags::ARITHMETIC
                | vk::SubgroupFeatureFlags::BALLOT;
            if !subgroup.supported_operations.contains(ops)
                || !subgroup
                    .supported_stages
                    .contains(vk::ShaderStageFlags::COMPUTE)
            {
                bail!("{name}: no subgroup arithmetic in compute shaders");
            }
            let mut vk12_feats = vk::PhysicalDeviceVulkan12Features::default();
            let mut feats2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut vk12_feats);
            instance.get_physical_device_features2(pd, &mut feats2);
            if feats2.features.shader_storage_image_extended_formats == 0 {
                bail!("{name}: no shaderStorageImageExtendedFormats");
            }
            let shader_float16 = vk12_feats.shader_float16 != 0;
            for format in [vk::Format::R8_UNORM, vk::Format::R8G8_UNORM] {
                let features = instance
                    .get_physical_device_format_properties(pd, format)
                    .optimal_tiling_features;
                if !features.contains(IMAGE_FEATURES) {
                    bail!("{name}: {format:?} lacks {:?}", IMAGE_FEATURES & !features);
                }
            }
            let timestamp_period = (families[family].timestamp_valid_bits > 0)
                .then_some(f64::from(props.limits.timestamp_period));
            let driver = format!(
                "{} {}",
                driver
                    .driver_name_as_c_str()
                    .unwrap_or(c"?")
                    .to_string_lossy(),
                driver
                    .driver_info_as_c_str()
                    .unwrap_or(c"")
                    .to_string_lossy()
            )
            .trim()
            .to_owned();
            Ok(Candidate {
                physical: pd,
                queue_family: family as u32,
                timestamp_period,
                name,
                driver,
                device_type: props.device_type,
                subgroup_size: subgroup.subgroup_size,
                shader_float16,
            })
        }
    }
}

unsafe extern "system" fn debug_callback(
    severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    _types: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _user: *mut c_void,
) -> vk::Bool32 {
    // SAFETY: the layer passes valid callback data for the call.
    let message = unsafe { data.as_ref() }
        .filter(|d| !d.p_message.is_null())
        .map(|d| {
            unsafe { CStr::from_ptr(d.p_message) }
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_default();
    if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR) {
        VALIDATION_ERRORS.fetch_add(1, Ordering::SeqCst);
        if log::max_level() == log::LevelFilter::Off {
            // No logger (as in tests): errors must not vanish.
            eprintln!("vulkan: {message}");
        } else {
            log::error!(target: "vulkan", "{message}");
        }
    } else {
        log::warn!(target: "vulkan", "{message}");
    }
    vk::FALSE
}
