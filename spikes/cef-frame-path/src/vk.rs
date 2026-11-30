//! A small Vulkan device of its own, separate from any iced/wgpu device: it
//! owns the DMA-BUF swapchain the compositor reads and blits CEF's pooled
//! frames into it inside `OnAcceleratedPaint`.

use ash::vk;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::time::Instant;

pub const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const RING: usize = 8;

pub struct Plane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

pub struct Target {
    pub image: vk::Image,
    memory: vk::DeviceMemory,
    pub modifier: u64,
    pub planes: Vec<Plane>,
    pub initialized: bool,
}

struct Imported {
    image: vk::Image,
    memory: vk::DeviceMemory,
}

pub struct Blitter {
    _entry: ash::Entry,
    instance: ash::Instance,
    pub device: ash::Device,
    queue: vk::Queue,
    family: u32,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    queries: vk::QueryPool,
    timestamp_period: f64,
    memory_fd: ash::khr::external_memory_fd::Device,
    drm_modifier: ash::ext::image_drm_format_modifier::Device,
    pub device_name: String,
    pub supported: Vec<(u64, u32, vk::FormatFeatureFlags)>,
    cache: HashMap<(u64, u64, u64, u32), Imported>,
    pub cache_imports: bool,
    semaphore_fd: ash::khr::external_semaphore_fd::Device,
    /// Async mode: one timeline semaphore counts finished copies; each ring
    /// slot has its own command buffer, queries and exportable binary
    /// semaphore (the sync_file we hand back).
    pub timeline: vk::Semaphore,
    next_value: u64,
    ring: Vec<Slot>,
    ring_index: usize,
}

struct Slot {
    cmd: vk::CommandBuffer,
    queries: vk::QueryPool,
    export: vk::Semaphore,
    value: u64,
    seq: u64,
}

pub struct AsyncCopy {
    pub import_us: f64,
    pub record_submit_us: f64,
    /// Time spent waiting for this ring slot's previous copy (should be 0).
    pub slot_wait_us: f64,
    pub export_us: f64,
    pub cache_hit: bool,
    /// Timeline value that signals when this copy is done.
    pub value: u64,
    /// sync_file that signals when this copy is done.
    pub sync_file: OwnedFd,
    /// GPU time of the copy that last used this slot, with its sequence.
    pub previous: Option<(u64, f64)>,
}

pub struct CopyTiming {
    pub import_us: f64,
    pub record_submit_us: f64,
    pub fence_wait_us: f64,
    pub gpu_us: f64,
    pub cache_hit: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

fn has_ext(props: &[vk::ExtensionProperties], name: &std::ffi::CStr) -> bool {
    props
        .iter()
        .any(|p| p.extension_name_as_c_str().map(|n| n == name).unwrap_or(false))
}

impl Blitter {
    /// Picks the physical device whose DRM node is `dev` (major, minor).
    pub fn new(dev: (u32, u32), cache_imports: bool) -> Result<Self, String> {
        unsafe {
            let entry = ash::Entry::load().map_err(|e| e.to_string())?;
            let app = vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 3, 0));
            let instance = entry
                .create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None)
                .map_err(|e| format!("create_instance: {e}"))?;
            let mut chosen = None;
            let mut seen = Vec::new();
            for pd in instance.enumerate_physical_devices().map_err(|e| e.to_string())? {
                let exts = instance.enumerate_device_extension_properties(pd).unwrap_or_default();
                if !has_ext(&exts, ash::ext::physical_device_drm::NAME) {
                    continue;
                }
                let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
                let properties = {
                    let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
                    instance.get_physical_device_properties2(pd, &mut p2);
                    p2.properties
                };
                let name = properties
                    .device_name_as_c_str()
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let primary = (drm.primary_major as u32, drm.primary_minor as u32);
                let render = (drm.render_major as u32, drm.render_minor as u32);
                seen.push(format!("{name} primary={primary:?} render={render:?}"));
                if (drm.has_primary != 0 && primary == dev) || (drm.has_render != 0 && render == dev) {
                    chosen = Some((pd, name, properties.limits.timestamp_period));
                }
            }
            let (pd, device_name, timestamp_period) =
                chosen.ok_or_else(|| format!("no Vulkan device for DRM node {dev:?}; saw {seen:?}"))?;
            let families = instance.get_physical_device_queue_family_properties(pd);
            let family = families
                .iter()
                .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS) && f.timestamp_valid_bits > 0)
                .ok_or("no graphics queue")? as u32;
            let names = [
                ash::khr::external_memory_fd::NAME.as_ptr(),
                ash::ext::external_memory_dma_buf::NAME.as_ptr(),
                ash::ext::image_drm_format_modifier::NAME.as_ptr(),
                ash::ext::queue_family_foreign::NAME.as_ptr(),
                ash::khr::external_semaphore_fd::NAME.as_ptr(),
            ];
            let priorities = [1.0f32];
            let queue_info = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&priorities)];
            let mut v12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
            let device = instance
                .create_device(
                    pd,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&queue_info)
                        .enabled_extension_names(&names)
                        .push_next(&mut v12),
                    None,
                )
                .map_err(|e| format!("create_device: {e}"))?;
            let queue = device.get_device_queue(family, 0);
            let pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|e| e.to_string())?;
            let cmd = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .map_err(|e| e.to_string())?[0];
            let fence = device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .map_err(|e| e.to_string())?;
            let queries = device
                .create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(2),
                    None,
                )
                .map_err(|e| e.to_string())?;

            // Modifiers this device can use for BGRA8 with DRM-modifier tiling.
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            {
                let mut fp2 = vk::FormatProperties2::default().push_next(&mut list);
                instance.get_physical_device_format_properties2(pd, FORMAT, &mut fp2);
            }
            let mut props =
                vec![vk::DrmFormatModifierPropertiesEXT::default(); list.drm_format_modifier_count as usize];
            {
                let mut list =
                    vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut props);
                let mut fp2 = vk::FormatProperties2::default().push_next(&mut list);
                instance.get_physical_device_format_properties2(pd, FORMAT, &mut fp2);
            }
            let supported = props
                .iter()
                .map(|p| {
                    (
                        p.drm_format_modifier,
                        p.drm_format_modifier_plane_count,
                        p.drm_format_modifier_tiling_features,
                    )
                })
                .collect();
            let memory_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
            let drm_modifier = ash::ext::image_drm_format_modifier::Device::new(&instance, &device);
            let semaphore_fd = ash::khr::external_semaphore_fd::Device::new(&instance, &device);
            let mut timeline_info =
                vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE).initial_value(0);
            let timeline = device
                .create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut timeline_info), None)
                .map_err(|e| format!("timeline semaphore: {e}"))?;
            let ring_cmds = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(RING as u32),
                )
                .map_err(|e| e.to_string())?;
            let mut ring = Vec::new();
            for cmd in ring_cmds {
                let queries = device
                    .create_query_pool(
                        &vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2),
                        None,
                    )
                    .map_err(|e| e.to_string())?;
                let mut export_info = vk::ExportSemaphoreCreateInfo::default()
                    .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
                let export = device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut export_info), None)
                    .map_err(|e| format!("exportable semaphore: {e}"))?;
                ring.push(Slot { cmd, queries, export, value: 0, seq: 0 });
            }
            Ok(Self {
                _entry: entry,
                instance,
                device,
                queue,
                family,
                pool,
                cmd,
                fence,
                queries,
                timestamp_period: timestamp_period as f64,
                memory_fd,
                drm_modifier,
                device_name,
                supported,
                cache: HashMap::new(),
                cache_imports,
                semaphore_fd,
                timeline,
                next_value: 0,
                ring,
                ring_index: 0,
            })
        }
    }

    fn physical(&self) -> vk::PhysicalDevice {
        // Only used for memory properties; re-enumerate the matching device.
        unsafe { self.instance.enumerate_physical_devices().unwrap() }
            .into_iter()
            .find(|pd| {
                let p = unsafe { self.instance.get_physical_device_properties(*pd) };
                p.device_name_as_c_str()
                    .map(|c| c.to_string_lossy() == self.device_name)
                    .unwrap_or(false)
            })
            .unwrap()
    }

    /// Allocates one exportable swapchain image, letting the driver choose
    /// among `modifiers` (the compositor/Vulkan intersection).
    pub fn create_target(&self, width: u32, height: u32, modifiers: &[u64]) -> Result<Target, String> {
        unsafe {
            let mut list = vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);
            let mut external = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(FORMAT)
                .extent(vk::Extent3D { width, height, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut list)
                .push_next(&mut external);
            let image = self
                .device
                .create_image(&info, None)
                .map_err(|e| format!("create target image: {e}"))?;
            let req = self.device.get_image_memory_requirements(image);
            let mem_props = self.instance.get_physical_device_memory_properties(self.physical());
            let type_index = (0..mem_props.memory_type_count)
                .find(|i| {
                    req.memory_type_bits & (1 << i) != 0
                        && mem_props.memory_types[*i as usize]
                            .property_flags
                            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                })
                .ok_or("no device-local memory type")?;
            let mut export =
                vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let memory = self
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(type_index)
                        .push_next(&mut export)
                        .push_next(&mut dedicated),
                    None,
                )
                .map_err(|e| format!("allocate target: {e}"))?;
            self.device
                .bind_image_memory(image, memory, 0)
                .map_err(|e| e.to_string())?;
            let mut modifier_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
            self.drm_modifier
                .get_image_drm_format_modifier_properties(image, &mut modifier_props)
                .map_err(|e| e.to_string())?;
            let modifier = modifier_props.drm_format_modifier;
            let plane_count = self
                .supported
                .iter()
                .find(|s| s.0 == modifier)
                .map(|s| s.1)
                .unwrap_or(1);
            let fd = self
                .memory_fd
                .get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(memory)
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
                )
                .map_err(|e| format!("export target fd: {e}"))?;
            let fd = OwnedFd::from_raw_fd_checked(fd);
            let aspects = [
                vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
            ];
            let mut planes = Vec::new();
            for aspect in aspects.iter().take(plane_count as usize) {
                let layout = self.device.get_image_subresource_layout(
                    image,
                    vk::ImageSubresource { aspect_mask: *aspect, mip_level: 0, array_layer: 0 },
                );
                planes.push(Plane {
                    fd: fd.try_clone().map_err(|e| e.to_string())?,
                    offset: layout.offset as u32,
                    stride: layout.row_pitch as u32,
                });
            }
            Ok(Target { image, memory, modifier, planes, initialized: false })
        }
    }

    unsafe fn import(
        &self,
        fd: RawFd,
        planes: &[(u64, u32)],
        modifier: u64,
        width: u32,
        height: u32,
    ) -> Result<Imported, String> {
        let layouts: Vec<_> = planes
            .iter()
            .map(|(offset, stride)| vk::SubresourceLayout {
                offset: *offset,
                row_pitch: u64::from(*stride),
                ..Default::default()
            })
            .collect();
        let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let mut external =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut explicit)
            .push_next(&mut external);
        let image = self
            .device
            .create_image(&info, None)
            .map_err(|e| format!("create source image (modifier {modifier:#x}): {e}"))?;
        let req = self.device.get_image_memory_requirements(image);
        let dup = BorrowedFd::borrow_raw(fd).try_clone_to_owned().map_err(|e| e.to_string())?;
        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        self.memory_fd
            .get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, dup.as_raw_fd(), &mut fd_props)
            .map_err(|e| format!("source fd properties: {e}"))?;
        let bits = req.memory_type_bits & fd_props.memory_type_bits;
        let type_index = bits.trailing_zeros();
        if bits == 0 {
            self.device.destroy_image(image, None);
            return Err("no memory type for source DMA-BUF".into());
        }
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(dup.as_raw_fd());
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let memory = match self.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(type_index)
                .push_next(&mut import)
                .push_next(&mut dedicated),
            None,
        ) {
            Ok(m) => m,
            Err(e) => {
                self.device.destroy_image(image, None);
                return Err(format!("import source memory: {e}"));
            }
        };
        let _ = dup.into_raw_fd(); // Vulkan owns it now.
        self.device
            .bind_image_memory(image, memory, 0)
            .map_err(|e| e.to_string())?;
        Ok(Imported { image, memory })
    }

    /// Copies `regions` of CEF's frame into `target`, waits for completion.
    #[allow(clippy::too_many_arguments)]
    pub fn copy(
        &mut self,
        source_fd: RawFd,
        source_identity: (u64, u64),
        planes: &[(u64, u32)],
        modifier: u64,
        width: u32,
        height: u32,
        target: &mut Target,
        regions: &[Region],
    ) -> Result<CopyTiming, String> {
        unsafe {
            let t0 = Instant::now();
            let key = (source_identity.0, source_identity.1, modifier, width);
            let mut cache_hit = false;
            let source = if self.cache_imports {
                if let Some(found) = self.cache.get(&key) {
                    cache_hit = true;
                    found.image
                } else {
                    let imported = self.import(source_fd, planes, modifier, width, height)?;
                    let image = imported.image;
                    self.cache.insert(key, imported);
                    image
                }
            } else {
                let imported = self.import(source_fd, planes, modifier, width, height)?;
                let image = imported.image;
                self.cache.insert((0, 0, 0, 0), imported);
                image
            };
            let t1 = Instant::now();
            let d = &self.device;
            record(d, self.cmd, self.queries, self.family, source, target, regions)?;
            let cmds = [self.cmd];
            d.queue_submit(self.queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], self.fence)
                .map_err(|e| format!("submit: {e}"))?;
            let t2 = Instant::now();
            d.wait_for_fences(&[self.fence], true, 1_000_000_000)
                .map_err(|e| format!("fence: {e}"))?;
            let t3 = Instant::now();
            d.reset_fences(&[self.fence]).map_err(|e| e.to_string())?;
            let mut stamps = [0u64; 2];
            d.get_query_pool_results(
                self.queries,
                0,
                &mut stamps,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )
            .map_err(|e| e.to_string())?;
            target.initialized = true;
            if !self.cache_imports {
                if let Some(imported) = self.cache.remove(&(0, 0, 0, 0)) {
                    d.destroy_image(imported.image, None);
                    d.free_memory(imported.memory, None);
                }
            }
            Ok(CopyTiming {
                import_us: (t1 - t0).as_secs_f64() * 1e6,
                record_submit_us: (t2 - t1).as_secs_f64() * 1e6,
                fence_wait_us: (t3 - t2).as_secs_f64() * 1e6,
                gpu_us: stamps[1].wrapping_sub(stamps[0]) as f64 * self.timestamp_period / 1000.0,
                cache_hit,
            })
        }
    }

    /// Like `copy`, but returns as soon as the copy is submitted. The caller
    /// gets a sync_file that signals when the copy is done, to put into the
    /// source DMA-BUF (so CEF's next write waits for our read) and into the
    /// target (so the compositor's read waits for our write). Requires
    /// cached imports: the imported source must outlive the callback.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_async(
        &mut self,
        source_fd: RawFd,
        source_identity: (u64, u64),
        planes: &[(u64, u32)],
        modifier: u64,
        width: u32,
        height: u32,
        target: &mut Target,
        regions: &[Region],
        seq: u64,
    ) -> Result<AsyncCopy, String> {
        unsafe {
            let t0 = Instant::now();
            let key = (source_identity.0, source_identity.1, modifier, width);
            let mut cache_hit = false;
            let source = if let Some(found) = self.cache.get(&key) {
                cache_hit = true;
                found.image
            } else {
                let imported = self.import(source_fd, planes, modifier, width, height)?;
                let image = imported.image;
                self.cache.insert(key, imported);
                image
            };
            let t1 = Instant::now();
            let index = self.ring_index;
            self.ring_index = (self.ring_index + 1) % self.ring.len();
            let d = &self.device;
            let slot = &mut self.ring[index];
            // The slot's previous copy must be done before its command buffer
            // and queries are reused.
            let mut previous = None;
            if slot.value > 0 {
                let values = [slot.value];
                let semaphores = [self.timeline];
                d.wait_semaphores(
                    &vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values),
                    1_000_000_000,
                )
                .map_err(|e| format!("slot wait: {e}"))?;
                let mut stamps = [0u64; 2];
                if d.get_query_pool_results(slot.queries, 0, &mut stamps, vk::QueryResultFlags::TYPE_64).is_ok() {
                    previous =
                        Some((slot.seq, stamps[1].wrapping_sub(stamps[0]) as f64 * self.timestamp_period / 1000.0));
                }
            }
            let t2 = Instant::now();
            record(d, slot.cmd, slot.queries, self.family, source, target, regions)?;
            self.next_value += 1;
            slot.value = self.next_value;
            slot.seq = seq;
            let cmds = [slot.cmd];
            let signals = [self.timeline, slot.export];
            let values = [slot.value, 0];
            let mut timeline_info = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&values);
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default()
                    .command_buffers(&cmds)
                    .signal_semaphores(&signals)
                    .push_next(&mut timeline_info)],
                vk::Fence::null(),
            )
            .map_err(|e| format!("submit: {e}"))?;
            let t3 = Instant::now();
            let fd = self
                .semaphore_fd
                .get_semaphore_fd(
                    &vk::SemaphoreGetFdInfoKHR::default()
                        .semaphore(slot.export)
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                )
                .map_err(|e| format!("export sync_file: {e}"))?;
            let t4 = Instant::now();
            target.initialized = true;
            Ok(AsyncCopy {
                import_us: (t1 - t0).as_secs_f64() * 1e6,
                slot_wait_us: (t2 - t1).as_secs_f64() * 1e6,
                record_submit_us: (t3 - t2).as_secs_f64() * 1e6,
                export_us: (t4 - t3).as_secs_f64() * 1e6,
                cache_hit,
                value: slot.value,
                sync_file: OwnedFd::from_raw_fd_checked(fd),
                previous,
            })
        }
    }

    /// What a waiter thread needs to observe copy completion.
    pub fn waiter(&self) -> (ash::Device, vk::Semaphore) {
        (self.device.clone(), self.timeline)
    }

    /// Value of the completed-copies timeline.
    pub fn completed(&self) -> u64 {
        unsafe { self.device.get_semaphore_counter_value(self.timeline).unwrap_or(0) }
    }

    pub fn cached_imports(&self) -> usize {
        self.cache.len()
    }
}


/// Records acquire (from foreign), copy, release (to foreign) and timestamps.
unsafe fn record(
    d: &ash::Device,
    cmd: vk::CommandBuffer,
    queries: vk::QueryPool,
    family: u32,
    source: vk::Image,
    target: &Target,
    regions: &[Region],
) -> Result<(), String> {
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
        .map_err(|e| e.to_string())?;
    d.begin_command_buffer(
        cmd,
        &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
    )
    .map_err(|e| e.to_string())?;
    d.cmd_reset_query_pool(cmd, queries, 0, 2);
    d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, queries, 0);
    let range = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };
    let foreign = vk::QUEUE_FAMILY_FOREIGN_EXT;
    let acquire = [
        vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(foreign)
            .dst_queue_family_index(family)
            .image(source)
            .subresource_range(range),
        vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(if target.initialized {
                vk::ImageLayout::GENERAL
            } else {
                vk::ImageLayout::UNDEFINED
            })
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(if target.initialized { foreign } else { vk::QUEUE_FAMILY_IGNORED })
            .dst_queue_family_index(if target.initialized { family } else { vk::QUEUE_FAMILY_IGNORED })
            .image(target.image)
            .subresource_range(range),
    ];
    d.cmd_pipeline_barrier(
        cmd,
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::PipelineStageFlags::TRANSFER,
        vk::DependencyFlags::empty(),
        &[],
        &[],
        &acquire,
    );
    let layer = vk::ImageSubresourceLayers {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        base_array_layer: 0,
        layer_count: 1,
    };
    let copies: Vec<_> = regions
        .iter()
        .map(|r| {
            let offset = vk::Offset3D { x: r.x as i32, y: r.y as i32, z: 0 };
            vk::ImageCopy {
                src_subresource: layer,
                src_offset: offset,
                dst_subresource: layer,
                dst_offset: offset,
                extent: vk::Extent3D { width: r.w, height: r.h, depth: 1 },
            }
        })
        .collect();
    if !copies.is_empty() {
        d.cmd_copy_image(
            cmd,
            source,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            target.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &copies,
        );
    }
    let release = [
        vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_READ)
            .dst_access_mask(vk::AccessFlags::empty())
            .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(family)
            .dst_queue_family_index(foreign)
            .image(source)
            .subresource_range(range),
        vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::empty())
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(family)
            .dst_queue_family_index(foreign)
            .image(target.image)
            .subresource_range(range),
    ];
    d.cmd_pipeline_barrier(
        cmd,
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
        vk::DependencyFlags::empty(),
        &[],
        &[],
        &release,
    );
    d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, queries, 1);
    d.end_command_buffer(cmd).map_err(|e| e.to_string())?;
    Ok(())
}

impl Drop for Blitter {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            for (_, imported) in self.cache.drain() {
                self.device.destroy_image(imported.image, None);
                self.device.free_memory(imported.memory, None);
            }
            self.device.destroy_query_pool(self.queries, None);
            for slot in &self.ring {
                self.device.destroy_query_pool(slot.queries, None);
                self.device.destroy_semaphore(slot.export, None);
            }
            self.device.destroy_semaphore(self.timeline, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
        }
    }
}

impl Target {
    pub fn destroy(&self, blitter: &Blitter) {
        unsafe {
            blitter.device.destroy_image(self.image, None);
            blitter.device.free_memory(self.memory, None);
        }
    }
}

trait FromRawChecked {
    fn from_raw_fd_checked(fd: i32) -> OwnedFd;
}
impl FromRawChecked for OwnedFd {
    fn from_raw_fd_checked(fd: i32) -> OwnedFd {
        use std::os::fd::FromRawFd;
        assert!(fd >= 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }
}
