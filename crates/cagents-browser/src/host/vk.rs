//! Copies CEF's frames into the host's own DMA-BUFs with Vulkan.
//!
//! CEF reuses a frame's buffer as soon as its paint callback returns, so the
//! host cannot hand that buffer to the compositor. This device, separate from
//! Chromium's, allocates the buffers the compositor reads, with a layout the
//! compositor imports, and copies each frame's changed regions into one
//! before the callback returns. Measured in issue #5557, a copy takes 0.6 to
//! 1.7 ms of the callback.

use std::{
    collections::HashMap,
    ffi::CStr,
    mem::ManuallyDrop,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    time::{Duration, Instant},
};

use ash::vk;
use cagents_browser::protocol::{Plane, Rect};

/// CEF paints BGRA in memory order.
const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;

/// Imported CEF buffers kept between frames. CEF cycles through a few, so a
/// handful covers them; the cache empties when the frame size changes.
const MAX_IMPORTS: usize = 8;

/// How long a frame copy, or the host's exit, waits for the GPU. A copy
/// takes a few milliseconds; one that takes this long has stalled.
const COPY_TIMEOUT_NS: u64 = 1_000_000_000;

/// One buffer the host owns and the compositor reads.
pub struct Target {
    image: vk::Image,
    memory: vk::DeviceMemory,
    pub modifier: u64,
    /// The exported DMA-BUF, which every plane shares.
    pub fd: OwnedFd,
    pub planes: Vec<Plane>,
    pub width: u32,
    pub height: u32,
    /// Whether a copy has written it, after which its layout is GENERAL.
    written: bool,
}

impl Target {
    /// Whether a copy has filled it, so it holds a frame to show.
    pub fn written(&self) -> bool {
        self.written
    }
}

/// A CEF frame buffer as the paint callback describes it.
pub struct Source<'a> {
    pub fd: BorrowedFd<'a>,
    pub planes: &'a [(u64, u32)],
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
}

/// One of the host's images copied over a frame, as a popup widget is over
/// the view it opened from, at `at` in the target.
pub struct Overlay<'a> {
    pub image: &'a Target,
    pub at: Rect,
}

/// Why a frame wasn't copied.
pub enum CopyError {
    /// A copy, this one or an earlier one, outlasted its wait and has been
    /// on the GPU this long. This frame is dropped, and later ones are
    /// copied once it finishes.
    Busy(Duration),
    /// The GPU was lost, and copies nothing more.
    Lost,
    /// This frame couldn't be copied; later ones may be.
    Failed(String),
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(stuck) => write!(
                f,
                "the GPU hasn't finished a frame copy in {} seconds",
                stuck.as_secs()
            ),
            Self::Lost => f.write_str("the GPU was lost"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

/// An image and the memory bound to it: a CEF buffer imported, or a target
/// waiting to be freed.
struct Imported {
    image: vk::Image,
    memory: vk::DeviceMemory,
}

impl Imported {
    /// # Safety
    ///
    /// No submitted work may still use the image, and `device` made it.
    unsafe fn destroy(self, device: &ash::Device) {
        // SAFETY: as the caller promises.
        unsafe {
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// The Vulkan instance, destroyed last.
struct Instance {
    raw: ash::Instance,
    _entry: ash::Entry,
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the device made from it is destroyed first: `Gpu` holds
        // this after the device, and Rust drops fields in order.
        unsafe { self.raw.destroy_instance(None) };
    }
}

/// The device and the objects every copy shares. A null pool or fence
/// destroys as nothing, so one dropped partway through
/// [`Blitter::new`] frees exactly what exists.
struct Gpu {
    device: ash::Device,
    /// Owns the one command buffer, which goes with it.
    pool: vk::CommandPool,
    fence: vk::Fence,
    instance: Instance,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: whoever drops it has made sure no submitted work is left
        // (see `Drop for Blitter`); the instance drops after this.
        unsafe {
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
        }
    }
}

pub struct Blitter {
    /// Dropped by hand, and not at all while the GPU may still be copying.
    gpu: ManuallyDrop<Gpu>,
    physical: vk::PhysicalDevice,
    queue: vk::Queue,
    family: u32,
    command: vk::CommandBuffer,
    memory_fd: ash::khr::external_memory_fd::Device,
    drm_modifier: ash::ext::image_drm_format_modifier::Device,
    pub name: String,
    /// BGRA8 modifiers this device can write, with their plane counts.
    writable: Vec<(u64, u32)>,
    imports: HashMap<(u64, u64, u64, u32, u32), Imported>,
    /// A submitted copy hasn't been seen to finish: it outlasted its wait,
    /// so the GPU may still use its images, the fence and the command
    /// buffer.
    in_flight: bool,
    /// The copy in flight has finished, but its fence couldn't be reset for
    /// the next one yet. Nothing is in use.
    signalled: bool,
    /// When the copy in flight was first found unfinished.
    busy_since: Option<Instant>,
    /// The device was lost: it copies nothing more, and what it made can be
    /// destroyed whatever was submitted.
    lost: bool,
    /// Images freed while a copy was in flight, destroyed once it finishes.
    retired: Vec<Imported>,
}

fn has_extension(properties: &[vk::ExtensionProperties], name: &CStr) -> bool {
    properties
        .iter()
        .any(|property| property.extension_name_as_c_str() == Ok(name))
}

/// The major and minor numbers of a `dev_t`, as glibc encodes them.
pub fn major_minor(device: u64) -> (u32, u32) {
    let major = ((device >> 32) & 0xffff_f000) | ((device >> 8) & 0xfff);
    let minor = ((device >> 12) & 0xffff_ff00) | (device & 0xff);
    (major as u32, minor as u32)
}

const DEVICE_EXTENSIONS: [&CStr; 4] = [
    ash::khr::external_memory_fd::NAME,
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
    ash::ext::queue_family_foreign::NAME,
];

impl Blitter {
    /// Opens the Vulkan device whose DRM node is `device`, the compositor's
    /// main device, so the compositor can import what it allocates.
    pub fn new(device: u64) -> Result<Self, String> {
        let wanted = major_minor(device);
        // SAFETY: plain Vulkan setup. Each handle is owned as soon as it
        // exists, by `Instance` or `Gpu`, so an early return destroys it.
        unsafe {
            let entry = ash::Entry::load().map_err(|error| format!("load Vulkan: {error}"))?;
            let application =
                vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 2, 0));
            let raw = entry
                .create_instance(
                    &vk::InstanceCreateInfo::default().application_info(&application),
                    None,
                )
                .map_err(|error| format!("create a Vulkan instance: {error}"))?;
            let instance = Instance { raw, _entry: entry };
            let mut chosen = None;
            let mut seen = Vec::new();
            let physicals = instance
                .raw
                .enumerate_physical_devices()
                .unwrap_or_default();
            for physical in physicals {
                let extensions = instance
                    .raw
                    .enumerate_device_extension_properties(physical)
                    .unwrap_or_default();
                if !has_extension(&extensions, ash::ext::physical_device_drm::NAME)
                    || !DEVICE_EXTENSIONS
                        .iter()
                        .all(|name| has_extension(&extensions, name))
                {
                    continue;
                }
                let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
                let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
                instance
                    .raw
                    .get_physical_device_properties2(physical, &mut properties);
                let name = properties
                    .properties
                    .device_name_as_c_str()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let primary = (drm.primary_major as u32, drm.primary_minor as u32);
                let render = (drm.render_major as u32, drm.render_minor as u32);
                seen.push(format!("{name} {primary:?}/{render:?}"));
                if (drm.has_primary != 0 && primary == wanted)
                    || (drm.has_render != 0 && render == wanted)
                {
                    chosen = Some((physical, name));
                    break;
                }
            }
            let Some((physical, name)) = chosen else {
                return Err(format!(
                    "no Vulkan device for the compositor's DRM device {wanted:?}; found {seen:?}"
                ));
            };
            let family = instance
                .raw
                .get_physical_device_queue_family_properties(physical)
                .iter()
                .position(|family| {
                    family
                        .queue_flags
                        .intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER)
                })
                .ok_or("the Vulkan device has no queue that copies")?
                as u32;
            let names = DEVICE_EXTENSIONS.map(CStr::as_ptr);
            let priorities = [1.0];
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&priorities)];
            let device = instance
                .raw
                .create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&queues)
                        .enabled_extension_names(&names),
                    None,
                )
                .map_err(|error| format!("create the Vulkan device: {error}"))?;
            let mut gpu = Gpu {
                device,
                pool: vk::CommandPool::null(),
                fence: vk::Fence::null(),
                instance,
            };
            let queue = gpu.device.get_device_queue(family, 0);
            gpu.pool = gpu
                .device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|error| format!("create a command pool: {error}"))?;
            let command = gpu
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(gpu.pool)
                        .command_buffer_count(1),
                )
                .map_err(|error| format!("allocate a command buffer: {error}"))?[0];
            gpu.fence = gpu
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .map_err(|error| format!("create a fence: {error}"))?;
            let writable = modifiers(&gpu.instance.raw, physical)
                .into_iter()
                .filter(|(_, _, features)| features.contains(vk::FormatFeatureFlags::TRANSFER_DST))
                .map(|(modifier, planes, _)| (modifier, planes))
                .collect();
            Ok(Self {
                memory_fd: ash::khr::external_memory_fd::Device::new(
                    &gpu.instance.raw,
                    &gpu.device,
                ),
                drm_modifier: ash::ext::image_drm_format_modifier::Device::new(
                    &gpu.instance.raw,
                    &gpu.device,
                ),
                gpu: ManuallyDrop::new(gpu),
                physical,
                queue,
                family,
                command,
                name,
                writable,
                imports: HashMap::new(),
                in_flight: false,
                signalled: false,
                busy_since: None,
                lost: false,
                retired: Vec::new(),
            })
        }
    }

    /// The modifiers this device writes that the compositor also imports.
    pub fn shared_modifiers(&self, compositor: &[u64]) -> Vec<u64> {
        self.writable
            .iter()
            .map(|(modifier, _)| *modifier)
            .filter(|modifier| compositor.contains(modifier))
            .collect()
    }

    /// Allocates one exportable buffer, letting the driver choose among
    /// `modifiers`.
    pub fn create_target(
        &self,
        width: u32,
        height: u32,
        modifiers: &[u64],
    ) -> Result<Target, String> {
        if modifiers.is_empty() {
            return Err("the compositor imports no modifier this GPU writes".into());
        }
        // SAFETY: every handle created here is owned by the returned target or
        // destroyed on the error path.
        unsafe {
            let mut list = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
                .drm_format_modifiers(modifiers);
            let mut external = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(FORMAT)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::TRANSFER_DST)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut list)
                .push_next(&mut external);
            let image = self
                .gpu
                .device
                .create_image(&info, None)
                .map_err(|error| format!("create a frame buffer: {error}"))?;
            let requirements = self.gpu.device.get_image_memory_requirements(image);
            let properties = self
                .gpu
                .instance
                .raw
                .get_physical_device_memory_properties(self.physical);
            let Some(memory_type) = (0..properties.memory_type_count).find(|index| {
                requirements.memory_type_bits & (1 << index) != 0
                    && properties.memory_types[*index as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            }) else {
                self.gpu.device.destroy_image(image, None);
                return Err("no device-local memory for a frame buffer".into());
            };
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let memory = match self.gpu.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(memory_type)
                    .push_next(&mut export)
                    .push_next(&mut dedicated),
                None,
            ) {
                Ok(memory) => memory,
                Err(error) => {
                    self.gpu.device.destroy_image(image, None);
                    return Err(format!("allocate a frame buffer: {error}"));
                }
            };
            let target = |fd, modifier, planes| Target {
                image,
                memory,
                modifier,
                fd,
                planes,
                width,
                height,
                written: false,
            };
            let destroy = || {
                self.gpu.device.destroy_image(image, None);
                self.gpu.device.free_memory(memory, None);
            };
            if let Err(error) = self.gpu.device.bind_image_memory(image, memory, 0) {
                destroy();
                return Err(error.to_string());
            }
            let mut layout = vk::ImageDrmFormatModifierPropertiesEXT::default();
            if let Err(error) = self
                .drm_modifier
                .get_image_drm_format_modifier_properties(image, &mut layout)
            {
                destroy();
                return Err(error.to_string());
            }
            let modifier = layout.drm_format_modifier;
            let fd = match self.memory_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            ) {
                Ok(fd) => OwnedFd::from_raw_fd(fd),
                Err(error) => {
                    destroy();
                    return Err(format!("export a frame buffer: {error}"));
                }
            };
            let plane_count = self
                .writable
                .iter()
                .find(|(candidate, _)| *candidate == modifier)
                .map_or(1, |(_, planes)| *planes);
            let aspects = [
                vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
            ];
            let planes = aspects
                .iter()
                .take(plane_count as usize)
                .map(|aspect| {
                    let layout = self.gpu.device.get_image_subresource_layout(
                        image,
                        vk::ImageSubresource {
                            aspect_mask: *aspect,
                            mip_level: 0,
                            array_layer: 0,
                        },
                    );
                    Plane {
                        offset: layout.offset as u32,
                        stride: layout.row_pitch as u32,
                    }
                })
                .collect();
            Ok(target(fd, modifier, planes))
        }
    }

    /// Frees a target, or keeps it until the copy in flight finishes. The
    /// compositor keeps the memory alive through its own DMA-BUF reference.
    pub fn destroy_target(&mut self, target: Target) {
        self.free(Imported {
            image: target.image,
            memory: target.memory,
        });
    }

    /// Forgets imported CEF buffers, which a new frame size replaces.
    pub fn forget_imports(&mut self) {
        for imported in std::mem::take(&mut self.imports).into_values() {
            self.free(imported);
        }
    }

    /// Destroys an image and its memory now if no copy may still use them,
    /// or else once it finishes.
    fn free(&mut self, image: Imported) {
        self.settle();
        if self.idle() {
            // SAFETY: no submitted work is left to use it.
            unsafe { image.destroy(&self.gpu.device) };
        } else {
            self.retired.push(image);
        }
    }

    /// Whether no copy is in flight, checked without waiting. A copy that
    /// outlasted its wait and has since finished is settled here: what
    /// waited for it is destroyed, and the fence is reset for the next one.
    /// So is a lost device's, which runs nothing more.
    fn settle(&mut self) -> bool {
        if !self.in_flight {
            return true;
        }
        // SAFETY: the fence is this device's. Once it has signalled, or the
        // device is lost, no submitted work is left to use anything.
        unsafe {
            if !self.lost && !self.signalled {
                match self.gpu.device.get_fence_status(self.gpu.fence) {
                    Ok(true) => self.signalled = true,
                    Err(vk::Result::ERROR_DEVICE_LOST) => self.lose(),
                    Ok(false) | Err(_) => {
                        self.busy_since.get_or_insert_with(Instant::now);
                        return false;
                    }
                }
            }
            // The GPU is done with everything, even if the fence still
            // needs resetting before the next copy.
            for image in self.retired.drain(..) {
                image.destroy(&self.gpu.device);
            }
            if !self.lost && self.gpu.device.reset_fences(&[self.gpu.fence]).is_err() {
                self.busy_since.get_or_insert_with(Instant::now);
                return false;
            }
            self.in_flight = false;
            self.signalled = false;
            self.busy_since = None;
        }
        true
    }

    /// Whether the GPU is using nothing, though a copy may not be ready to
    /// submit. Call it after `settle`.
    fn idle(&self) -> bool {
        !self.in_flight || self.signalled || self.lost
    }

    /// Notes that the device is lost. It finishes what it was given in
    /// finite time, after which nothing it made is in use.
    fn lose(&mut self) {
        if !std::mem::replace(&mut self.lost, true) {
            // SAFETY: waiting on this device; a lost one returns promptly.
            let _ = unsafe { self.gpu.device.device_wait_idle() };
        }
    }

    /// Whether a copy can be made now, checked without waiting. Check it
    /// before allocating for a frame, which a stalled GPU would only hold.
    pub fn ready(&mut self) -> Result<(), CopyError> {
        if !self.settle() {
            let stuck = self.busy_since.map_or(Duration::ZERO, |at| at.elapsed());
            return Err(CopyError::Busy(stuck));
        }
        if self.lost {
            return Err(CopyError::Lost);
        }
        Ok(())
    }

    unsafe fn import(&self, source: &Source<'_>) -> Result<Imported, String> {
        let layouts: Vec<_> = source
            .planes
            .iter()
            .map(|(offset, stride)| vk::SubresourceLayout {
                offset: *offset,
                row_pitch: u64::from(*stride),
                ..Default::default()
            })
            .collect();
        let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(source.modifier)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D {
                width: source.width,
                height: source.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut explicit)
            .push_next(&mut external);
        // SAFETY: the caller passes a live DMA-BUF; the image and memory are
        // destroyed on every error path or owned by the result.
        unsafe {
            let image = self.gpu.device.create_image(&info, None).map_err(|error| {
                format!("import a frame (modifier {:#x}): {error}", source.modifier)
            })?;
            let requirements = self.gpu.device.get_image_memory_requirements(image);
            let duplicate = match source.fd.try_clone_to_owned() {
                Ok(fd) => fd,
                Err(error) => {
                    self.gpu.device.destroy_image(image, None);
                    return Err(error.to_string());
                }
            };
            let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
            let types = match self.memory_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                duplicate.as_raw_fd(),
                &mut fd_properties,
            ) {
                Ok(()) => requirements.memory_type_bits & fd_properties.memory_type_bits,
                Err(_) => 0,
            };
            if types == 0 {
                self.gpu.device.destroy_image(image, None);
                return Err("no memory type imports the frame".into());
            }
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(duplicate.as_raw_fd());
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let memory = match self.gpu.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(types.trailing_zeros())
                    .push_next(&mut import)
                    .push_next(&mut dedicated),
                None,
            ) {
                Ok(memory) => memory,
                Err(error) => {
                    self.gpu.device.destroy_image(image, None);
                    return Err(format!("import a frame's memory: {error}"));
                }
            };
            // A successful import owns the descriptor.
            let _ = duplicate.into_raw_fd();
            if let Err(error) = self.gpu.device.bind_image_memory(image, memory, 0) {
                self.gpu.device.destroy_image(image, None);
                self.gpu.device.free_memory(memory, None);
                return Err(error.to_string());
            }
            Ok(Imported { image, memory })
        }
    }

    /// Copies `regions` of a CEF frame into `target`, then `overlay` over it,
    /// and waits for the copy, so CEF may reuse its buffer when the paint
    /// callback returns.
    pub fn copy(
        &mut self,
        source: &Source<'_>,
        target: &mut Target,
        regions: &[Rect],
        overlay: Option<Overlay<'_>>,
    ) -> Result<(), CopyError> {
        self.ready()?;
        let (device, inode) = identity(source.fd)
            .map_err(|error| CopyError::Failed(format!("identify a frame's buffer: {error}")))?;
        let key = (device, inode, source.modifier, source.width, source.height);
        if !self.imports.contains_key(&key) {
            if self.imports.len() >= MAX_IMPORTS {
                self.forget_imports();
            }
            // SAFETY: the paint callback's descriptor is live for this call.
            let imported = unsafe { self.import(source) }.map_err(CopyError::Failed)?;
            self.imports.insert(key, imported);
        }
        let image = self.imports[&key].image;
        // The GPU process may still be writing the frame, and the compositor
        // may still be reading the target: wait for both through the
        // buffers' implicit fences.
        wait_for_fences(source.fd.as_raw_fd(), DMA_BUF_SYNC_READ);
        wait_for_fences(target.fd.as_raw_fd(), DMA_BUF_SYNC_WRITE);
        // SAFETY: no copy is in flight (settled above), so the command buffer
        // and fence are free to record and submit.
        unsafe {
            record(
                &self.gpu.device,
                self.command,
                self.family,
                image,
                target,
                regions,
                overlay.as_ref(),
            )
            .map_err(CopyError::Failed)?;
            let commands = [self.command];
            let submitted = self.gpu.device.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&commands)],
                self.gpu.fence,
            );
            match submitted {
                Ok(()) => {}
                // Nothing is known of what a lost device took; it runs
                // nothing more, so what it made can go.
                Err(vk::Result::ERROR_DEVICE_LOST) => {
                    self.lose();
                    return Err(CopyError::Lost);
                }
                // A submission that fails otherwise changes nothing.
                Err(error) => {
                    return Err(CopyError::Failed(format!("submit a frame copy: {error}")));
                }
            }
            // From here until the fence is seen to signal, the GPU may use
            // the images, the fence and the command buffer.
            self.in_flight = true;
            match self
                .gpu
                .device
                .wait_for_fences(&[self.gpu.fence], true, COPY_TIMEOUT_NS)
            {
                Ok(()) => {}
                Err(vk::Result::ERROR_DEVICE_LOST) => {
                    self.lose();
                    self.settle();
                    return Err(CopyError::Lost);
                }
                // Possibly ordinary contention for the GPU: the frame waits
                // with the others' until the copy finishes.
                Err(_) => {
                    let since = *self.busy_since.get_or_insert_with(Instant::now);
                    return Err(CopyError::Busy(since.elapsed()));
                }
            }
            target.written = true;
            // The frame is copied. If the fence can't be reset yet, the
            // copy counts as in flight and the next one settles it first.
            self.signalled = true;
            self.settle();
        }
        Ok(())
    }
}

/// BGRA8 modifiers the device supports, with plane counts and features.
fn modifiers(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
) -> Vec<(u64, u32, vk::FormatFeatureFlags)> {
    // SAFETY: two-call enumeration into a correctly sized buffer.
    unsafe {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        instance.get_physical_device_format_properties2(physical, FORMAT, &mut properties);
        let count = list.drm_format_modifier_count as usize;
        let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut entries);
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        instance.get_physical_device_format_properties2(physical, FORMAT, &mut properties);
        entries
            .iter()
            .map(|entry| {
                (
                    entry.drm_format_modifier,
                    entry.drm_format_modifier_plane_count,
                    entry.drm_format_modifier_tiling_features,
                )
            })
            .collect()
    }
}

/// The device and inode of a DMA-BUF, which name the buffer however many
/// descriptors refer to it.
fn identity(fd: BorrowedFd<'_>) -> rustix::io::Result<(u64, u64)> {
    let status = rustix::fs::fstat(fd)?;
    Ok((status.st_dev, status.st_ino))
}

const DMA_BUF_SYNC_READ: u32 = 1;
const DMA_BUF_SYNC_WRITE: u32 = 2;
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;

#[repr(C)]
struct ExportSyncFile {
    flags: u32,
    fd: i32,
}

/// Waits, for at most 100 ms, for the fences a reader (or writer) of a
/// DMA-BUF must respect. Kernels without the ioctl return at once.
fn wait_for_fences(fd: RawFd, flags: u32) {
    let mut export = ExportSyncFile { flags, fd: -1 };
    // SAFETY: the ioctl writes a new descriptor into `export`, closed below.
    unsafe {
        if libc::ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut export) != 0 || export.fd < 0 {
            return;
        }
        let fence = OwnedFd::from_raw_fd(export.fd);
        let mut poll = libc::pollfd {
            fd: fence.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        libc::poll(&mut poll, 1, 100);
    }
}

unsafe fn record(
    device: &ash::Device,
    command: vk::CommandBuffer,
    family: u32,
    source: vk::Image,
    target: &Target,
    regions: &[Rect],
    overlay: Option<&Overlay<'_>>,
) -> Result<(), String> {
    let range = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };
    let foreign = vk::QUEUE_FAMILY_FOREIGN_EXT;
    // Ownership of both images comes from, and returns to, the foreign queue
    // family: Chromium's GPU process and the compositor.
    let mut acquire = vec![
        vk::ImageMemoryBarrier::default()
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(foreign)
            .dst_queue_family_index(family)
            .image(source)
            .subresource_range(range),
        vk::ImageMemoryBarrier::default()
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(if target.written {
                vk::ImageLayout::GENERAL
            } else {
                vk::ImageLayout::UNDEFINED
            })
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(if target.written {
                foreign
            } else {
                vk::QUEUE_FAMILY_IGNORED
            })
            .dst_queue_family_index(if target.written {
                family
            } else {
                vk::QUEUE_FAMILY_IGNORED
            })
            .image(target.image)
            .subresource_range(range),
    ];
    let layer = vk::ImageSubresourceLayers {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        base_array_layer: 0,
        layer_count: 1,
    };
    let copies: Vec<_> = regions
        .iter()
        .map(|region| {
            let offset = vk::Offset3D {
                x: region.x as i32,
                y: region.y as i32,
                z: 0,
            };
            vk::ImageCopy {
                src_subresource: layer,
                src_offset: offset,
                dst_subresource: layer,
                dst_offset: offset,
                extent: vk::Extent3D {
                    width: region.width,
                    height: region.height,
                    depth: 1,
                },
            }
        })
        .collect();
    let mut release = vec![
        vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(family)
            .dst_queue_family_index(foreign)
            .image(source)
            .subresource_range(range),
        vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(family)
            .dst_queue_family_index(foreign)
            .image(target.image)
            .subresource_range(range),
    ];
    // An overlay was written by an earlier copy, which left it, like the
    // frames, with the foreign queue family.
    let overlay_copy = overlay.and_then(|overlay| {
        let extent = |at: u32, size: u32, available: u32| size.min(available.saturating_sub(at));
        let width = extent(overlay.at.x, overlay.at.width, target.width);
        let height = extent(overlay.at.y, overlay.at.height, target.height);
        (width > 0 && height > 0).then(|| vk::ImageCopy {
            src_subresource: layer,
            src_offset: vk::Offset3D::default(),
            dst_subresource: layer,
            dst_offset: vk::Offset3D {
                x: overlay.at.x as i32,
                y: overlay.at.y as i32,
                z: 0,
            },
            extent: vk::Extent3D {
                width: width.min(overlay.image.width),
                height: height.min(overlay.image.height),
                depth: 1,
            },
        })
    });
    if let (Some(overlay), Some(_)) = (overlay, overlay_copy) {
        acquire.push(
            vk::ImageMemoryBarrier::default()
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(foreign)
                .dst_queue_family_index(family)
                .image(overlay.image.image)
                .subresource_range(range),
        );
        release.push(
            vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(family)
                .dst_queue_family_index(foreign)
                .image(overlay.image.image)
                .subresource_range(range),
        );
    }
    // The overlay's copy writes over what the frame's copy wrote.
    let between = [vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(target.image)
        .subresource_range(range)];
    // SAFETY: the caller owns the command buffer and waits for it.
    unsafe {
        device
            .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
            .map_err(|error| error.to_string())?;
        device
            .begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(|error| error.to_string())?;
        device.cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &acquire,
        );
        if !copies.is_empty() {
            device.cmd_copy_image(
                command,
                source,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                target.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copies,
            );
        }
        if let (Some(overlay), Some(overlay_copy)) = (overlay, overlay_copy) {
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &between,
            );
            device.cmd_copy_image(
                command,
                overlay.image.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                target.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[overlay_copy],
            );
        }
        device.cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &release,
        );
        device
            .end_command_buffer(command)
            .map_err(|error| error.to_string())
    }
}

impl Drop for Blitter {
    fn drop(&mut self) {
        if self.in_flight && !self.signalled && !self.lost {
            // SAFETY: waiting on this device's own fence.
            let _ = unsafe {
                self.gpu
                    .device
                    .wait_for_fences(&[self.gpu.fence], true, COPY_TIMEOUT_NS)
            };
        }
        self.settle();
        if !self.idle() {
            // Destroying what the GPU may still use is undefined; the
            // process is ending, and its exit frees them.
            eprintln!("cagents-browser: the GPU never finished a frame copy; its objects are left");
            return;
        }
        self.forget_imports();
        // SAFETY: the GPU uses nothing, so the device and everything made
        // from it can go, and `gpu` is not used again.
        unsafe { ManuallyDrop::drop(&mut self.gpu) };
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use super::*;

    #[test]
    fn a_buffer_is_known_by_its_file_whatever_descriptor_names_it() {
        let (one, _) = std::io::pipe().unwrap();
        let (other, _) = std::io::pipe().unwrap();
        let one = OwnedFd::from(one);
        let again = one.try_clone().unwrap();
        let id = identity(one.as_fd()).unwrap();
        assert_eq!(identity(again.as_fd()).unwrap(), id);
        assert_ne!(identity(OwnedFd::from(other).as_fd()).unwrap(), id);
    }
}
