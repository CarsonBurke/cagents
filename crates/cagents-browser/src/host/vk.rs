//! Copies CEF's frames into the host's own DMA-BUFs with Vulkan.
//!
//! CEF reuses a frame's buffer as soon as its paint callback returns, so the
//! host cannot hand that buffer to the compositor. This device, separate from
//! Chromium's, allocates the buffers the compositor reads, with a layout the
//! compositor imports, and copies each frame's changed regions into one
//! before the callback returns. Measured in issue #5557, a copy takes 0.6 to
//! 1.7 ms of the callback.
//!
//! A copy that doesn't finish within a second may still run on the GPU, and
//! read the imported frame and the overlay and write the target. Until its
//! fence signals, nothing it may use is freed: what would be is kept, and
//! freed once a later call finds the fence signalled (issue #7805).

use std::{
    collections::HashMap,
    ffi::CStr,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    sync::atomic::{AtomicU64, Ordering},
};

use ash::vk;
pub use cagents_browser::blitter_state::CopyError;
use cagents_browser::{
    blitter_state::{DeviceOps, FenceStatus, Flight, ResetOutcome, SubmitOutcome, WaitOutcome},
    protocol::{Plane, Rect},
};

/// Monotonic ID identifying each [`Blitter`] instance so targets from a lost
/// device can never be passed to its replacement.
static NEXT_BLITTER_ID: AtomicU64 = AtomicU64::new(1);

/// CEF paints BGRA in memory order.
const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;

/// Imported CEF buffers kept between frames. CEF cycles through a few, so a
/// handful covers them; the cache empties when the frame size changes.
const MAX_IMPORTS: usize = 8;

/// One buffer the host owns and the compositor reads.
pub struct Target {
    blitter_id: u64,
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

struct Imported {
    image: vk::Image,
    memory: vk::DeviceMemory,
}

struct VkOps<'a> {
    device: &'a ash::Device,
    fence: vk::Fence,
}

impl DeviceOps<(vk::Image, vk::DeviceMemory)> for VkOps<'_> {
    fn fence_status(&mut self) -> FenceStatus {
        // SAFETY: querying the single copy fence owned by this blitter.
        match unsafe { self.device.get_fence_status(self.fence) } {
            Ok(true) => FenceStatus::Signalled,
            Ok(false) => FenceStatus::Pending,
            Err(vk::Result::ERROR_DEVICE_LOST) => FenceStatus::DeviceLost,
            Err(error) => FenceStatus::Error(error.to_string()),
        }
    }

    fn wait_fence(&mut self, timeout_ns: u64) -> WaitOutcome {
        // SAFETY: waiting on the single copy fence owned by this blitter.
        match unsafe { self.device.wait_for_fences(&[self.fence], true, timeout_ns) } {
            Ok(()) => WaitOutcome::Signalled,
            Err(vk::Result::ERROR_DEVICE_LOST) => WaitOutcome::DeviceLost,
            Err(error) => WaitOutcome::Failed(error.to_string()),
        }
    }

    fn reset_fence(&mut self) -> ResetOutcome {
        // SAFETY: resetting the signalled copy fence.
        match unsafe { self.device.reset_fences(&[self.fence]) } {
            Ok(()) => ResetOutcome::Reset,
            Err(vk::Result::ERROR_DEVICE_LOST) => ResetOutcome::DeviceLost,
            Err(error) => ResetOutcome::Failed(error.to_string()),
        }
    }

    fn wait_idle(&mut self) {
        // SAFETY: per Vulkan §4.2.4, `vkDeviceWaitIdle` returns in finite time
        // on a lost device so all child objects can be destroyed cleanly.
        let _ = unsafe { self.device.device_wait_idle() };
    }

    fn destroy_image(&mut self, (image, memory): (vk::Image, vk::DeviceMemory)) {
        // SAFETY: `Flight` only invokes `destroy_image` once no non-lost copy
        // may still reference this image/memory pair.
        unsafe { destroy(self.device, image, memory) };
    }
}

pub struct Blitter {
    id: u64,
    _entry: ash::Entry,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    family: u32,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    memory_fd: ash::khr::external_memory_fd::Device,
    drm_modifier: ash::ext::image_drm_format_modifier::Device,
    pub name: String,
    /// BGRA8 modifiers this device can write, with their plane counts.
    writable: Vec<(u64, u32)>,
    imports: HashMap<(u64, u64, u64, u32, u32), Imported>,
    flight: Flight<(vk::Image, vk::DeviceMemory)>,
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
        // SAFETY: plain Vulkan setup. The instance is destroyed here if
        // anything after it fails, and in Drop otherwise.
        unsafe {
            let entry = ash::Entry::load().map_err(|error| format!("load Vulkan: {error}"))?;
            let application =
                vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 2, 0));
            let instance = entry
                .create_instance(
                    &vk::InstanceCreateInfo::default().application_info(&application),
                    None,
                )
                .map_err(|error| format!("create a Vulkan instance: {error}"))?;
            match Self::open(&entry, instance.clone(), wanted) {
                Ok(blitter) => Ok(blitter),
                Err(message) => {
                    instance.destroy_instance(None);
                    Err(message)
                }
            }
        }
    }

    /// Opens the device for `wanted` on `instance`, which the caller
    /// destroys if this fails, while `entry` still holds the loader. What
    /// this creates before failing it destroys.
    unsafe fn open(
        entry: &ash::Entry,
        instance: ash::Instance,
        wanted: (u32, u32),
    ) -> Result<Self, String> {
        // SAFETY: as `new`; the device is destroyed here on failure.
        unsafe {
            let mut chosen = None;
            let mut seen = Vec::new();
            let physicals = instance.enumerate_physical_devices().unwrap_or_default();
            for physical in physicals {
                let extensions = instance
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
                instance.get_physical_device_properties2(physical, &mut properties);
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
                .create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&queues)
                        .enabled_extension_names(&names),
                    None,
                )
                .map_err(|error| format!("create the Vulkan device: {error}"))?;
            let (pool, command, fence) = match commands(&device, family) {
                Ok(made) => made,
                Err(message) => {
                    device.destroy_device(None);
                    return Err(message);
                }
            };
            let queue = device.get_device_queue(family, 0);
            let writable = modifiers(&instance, physical)
                .into_iter()
                .filter(|(_, _, features)| features.contains(vk::FormatFeatureFlags::TRANSFER_DST))
                .map(|(modifier, planes, _)| (modifier, planes))
                .collect();
            Ok(Self {
                id: NEXT_BLITTER_ID.fetch_add(1, Ordering::Relaxed),
                memory_fd: ash::khr::external_memory_fd::Device::new(&instance, &device),
                drm_modifier: ash::ext::image_drm_format_modifier::Device::new(&instance, &device),
                _entry: entry.clone(),
                instance,
                physical,
                device,
                queue,
                family,
                pool,
                command,
                fence,
                name,
                writable,
                imports: HashMap::new(),
                flight: Flight::default(),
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

    /// Whether this Vulkan logical device has observed `VK_ERROR_DEVICE_LOST`.
    pub fn is_lost(&self) -> bool {
        self.flight.is_lost()
    }

    /// Whether this lost blitter has freed all of its targets, retired images,
    /// and cached imports and can be dropped so a fresh blitter can take its
    /// place.
    pub fn can_reclaim(&self) -> bool {
        self.flight.can_reclaim(self.imports.is_empty())
    }

    fn drain_imports_after_loss(&mut self) {
        if !self.flight.is_lost() {
            return;
        }
        let mut ops = VkOps {
            device: &self.device,
            fence: self.fence,
        };
        for (_, imported) in self.imports.drain() {
            ops.destroy_image((imported.image, imported.memory));
        }
    }

    fn lose(&mut self) {
        let mut ops = VkOps {
            device: &self.device,
            fence: self.fence,
        };
        self.flight.lose(&mut ops);
        self.drain_imports_after_loss();
    }

    fn map_vk_error(&mut self, error: vk::Result, context: &str) -> CopyError {
        if error == vk::Result::ERROR_DEVICE_LOST {
            self.lose();
            CopyError::Lost
        } else if context.is_empty() {
            CopyError::Failed(error.to_string())
        } else {
            CopyError::Failed(format!("{context}: {error}"))
        }
    }

    /// Allocates one exportable buffer, letting the driver choose among
    /// `modifiers`.
    pub fn create_target(
        &mut self,
        width: u32,
        height: u32,
        modifiers: &[u64],
    ) -> Result<Target, CopyError> {
        self.ready()?;
        if modifiers.is_empty() {
            return Err(CopyError::Failed(
                "the compositor imports no modifier this GPU writes".into(),
            ));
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
            let image = match self.device.create_image(&info, None) {
                Ok(image) => image,
                Err(error) => return Err(self.map_vk_error(error, "create a frame buffer")),
            };
            let requirements = self.device.get_image_memory_requirements(image);
            let properties = self
                .instance
                .get_physical_device_memory_properties(self.physical);
            let Some(memory_type) = (0..properties.memory_type_count).find(|index| {
                requirements.memory_type_bits & (1 << index) != 0
                    && properties.memory_types[*index as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            }) else {
                self.device.destroy_image(image, None);
                return Err(CopyError::Failed(
                    "no device-local memory for a frame buffer".into(),
                ));
            };
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let memory = match self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(memory_type)
                    .push_next(&mut export)
                    .push_next(&mut dedicated),
                None,
            ) {
                Ok(memory) => memory,
                Err(error) => {
                    self.device.destroy_image(image, None);
                    return Err(self.map_vk_error(error, "allocate a frame buffer"));
                }
            };
            if let Err(error) = self.device.bind_image_memory(image, memory, 0) {
                destroy(&self.device, image, memory);
                return Err(self.map_vk_error(error, ""));
            }
            let mut layout = vk::ImageDrmFormatModifierPropertiesEXT::default();
            if let Err(error) = self
                .drm_modifier
                .get_image_drm_format_modifier_properties(image, &mut layout)
            {
                destroy(&self.device, image, memory);
                return Err(self.map_vk_error(error, ""));
            }
            let modifier = layout.drm_format_modifier;
            let fd = match self.memory_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            ) {
                Ok(fd) => OwnedFd::from_raw_fd(fd),
                Err(error) => {
                    destroy(&self.device, image, memory);
                    return Err(self.map_vk_error(error, "export a frame buffer"));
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
                    let layout = self.device.get_image_subresource_layout(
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
            self.flight.note_target_created();
            Ok(Target {
                blitter_id: self.id,
                image,
                memory,
                modifier,
                fd,
                planes,
                width,
                height,
                written: false,
            })
        }
    }

    /// Frees a buffer, once no copy may still write it. The compositor
    /// keeps the memory alive through its own DMA-BUF reference.
    pub fn destroy_target(&mut self, target: Target) {
        debug_assert_eq!(
            target.blitter_id, self.id,
            "destroyed a Target on a different Vulkan blitter"
        );
        let mut ops = VkOps {
            device: &self.device,
            fence: self.fence,
        };
        self.flight
            .destroy_target(&mut ops, (target.image, target.memory));
        self.drain_imports_after_loss();
    }

    /// Forgets imported CEF buffers, which a new frame size replaces.
    pub fn forget_imports(&mut self) {
        let imports: Vec<_> = self.imports.drain().map(|(_, imported)| imported).collect();
        let mut ops = VkOps {
            device: &self.device,
            fence: self.fence,
        };
        for imported in imports {
            self.flight
                .free(&mut ops, (imported.image, imported.memory));
        }
        self.drain_imports_after_loss();
    }

    /// Checks whether the device is ready for another copy, distinguishing
    /// device loss from a still-stalled copy.
    pub fn ready(&mut self) -> Result<(), CopyError> {
        let mut ops = VkOps {
            device: &self.device,
            fence: self.fence,
        };
        let result = self.flight.ready(&mut ops);
        self.drain_imports_after_loss();
        result
    }

    unsafe fn import(&mut self, source: &Source<'_>) -> Result<Imported, CopyError> {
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
            let image = match self.device.create_image(&info, None) {
                Ok(image) => image,
                Err(error) => {
                    return Err(self.map_vk_error(
                        error,
                        &format!("import a frame (modifier {:#x})", source.modifier),
                    ));
                }
            };
            let requirements = self.device.get_image_memory_requirements(image);
            let duplicate = match source.fd.try_clone_to_owned() {
                Ok(fd) => fd,
                Err(error) => {
                    self.device.destroy_image(image, None);
                    return Err(CopyError::Failed(error.to_string()));
                }
            };
            let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
            let types = match self.memory_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                duplicate.as_raw_fd(),
                &mut fd_properties,
            ) {
                Ok(()) => requirements.memory_type_bits & fd_properties.memory_type_bits,
                Err(vk::Result::ERROR_DEVICE_LOST) => {
                    self.device.destroy_image(image, None);
                    self.lose();
                    return Err(CopyError::Lost);
                }
                Err(_) => 0,
            };
            if types == 0 {
                self.device.destroy_image(image, None);
                return Err(CopyError::Failed("no memory type imports the frame".into()));
            }
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(duplicate.as_raw_fd());
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let memory = match self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(types.trailing_zeros())
                    .push_next(&mut import)
                    .push_next(&mut dedicated),
                None,
            ) {
                Ok(memory) => memory,
                Err(error) => {
                    self.device.destroy_image(image, None);
                    return Err(self.map_vk_error(error, "import a frame's memory"));
                }
            };
            // A successful import owns the descriptor.
            let _ = duplicate.into_raw_fd();
            if let Err(error) = self.device.bind_image_memory(image, memory, 0) {
                destroy(&self.device, image, memory);
                return Err(self.map_vk_error(error, ""));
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
        debug_assert_eq!(
            target.blitter_id, self.id,
            "copied into a Target belonging to a different Vulkan blitter"
        );
        if let Some(overlay) = &overlay {
            debug_assert_eq!(
                overlay.image.blitter_id, self.id,
                "copied an overlay Target belonging to a different Vulkan blitter"
            );
        }
        self.ready()?;
        let (device, inode) = identity(source.fd.as_raw_fd()).map_err(CopyError::Failed)?;
        let key = (device, inode, source.modifier, source.width, source.height);
        if !self.imports.contains_key(&key) {
            if self.imports.len() >= MAX_IMPORTS {
                self.forget_imports();
            }
            // SAFETY: the paint callback's descriptor is live for this call.
            let imported = unsafe { self.import(source)? };
            self.imports.insert(key, imported);
        }
        let image = self.imports[&key].image;
        // The GPU process may still be writing the frame, and the compositor
        // may still be reading the target: wait for both through the
        // buffers' implicit fences.
        wait_for_fences(source.fd.as_raw_fd(), DMA_BUF_SYNC_READ);
        wait_for_fences(target.fd.as_raw_fd(), DMA_BUF_SYNC_WRITE);
        // SAFETY: one command buffer, recorded and waited for here.
        let submitted = unsafe {
            if let Err(error) = record(
                &self.device,
                self.command,
                self.family,
                image,
                target,
                regions,
                overlay.as_ref(),
            ) {
                return Err(self.map_vk_error(error, "record a frame copy"));
            }
            let commands = [self.command];
            match self.device.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&commands)],
                self.fence,
            ) {
                Ok(()) => SubmitOutcome::Submitted,
                Err(vk::Result::ERROR_DEVICE_LOST) => SubmitOutcome::DeviceLost,
                Err(
                    error @ (vk::Result::ERROR_OUT_OF_HOST_MEMORY
                    | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
                ) => SubmitOutcome::OutOfMemory(error.to_string()),
                Err(error) => SubmitOutcome::Other(error.to_string()),
            }
        };
        let mut ops = VkOps {
            device: &self.device,
            fence: self.fence,
        };
        let result = self
            .flight
            .finish_submit(&mut ops, submitted, 1_000_000_000);
        self.drain_imports_after_loss();
        result?;
        target.written = true;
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

/// The device and inode of a CEF frame's DMA-BUF, which name it in the
/// import cache. One that can't be stated has no name to cache it by.
fn identity(fd: RawFd) -> Result<(u64, u64), String> {
    // SAFETY: fstat writes into a zeroed struct.
    unsafe {
        let mut status: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut status) != 0 {
            return Err(format!(
                "identify a frame's buffer: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok((status.st_dev, status.st_ino))
    }
}

/// Creates the command pool, its one command buffer and the copy fence,
/// destroying what it made if a later step fails.
unsafe fn commands(
    device: &ash::Device,
    family: u32,
) -> Result<(vk::CommandPool, vk::CommandBuffer, vk::Fence), String> {
    // SAFETY: the pool is destroyed on failure, with the buffer it holds.
    unsafe {
        let pool = device
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
            .map_err(|error| format!("create a command pool: {error}"))?;
        let made = device
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1),
            )
            .map_err(|error| format!("allocate a command buffer: {error}"))
            .and_then(|buffers| {
                let fence = device
                    .create_fence(&vk::FenceCreateInfo::default(), None)
                    .map_err(|error| format!("create a fence: {error}"))?;
                Ok((buffers[0], fence))
            });
        match made {
            Ok((command, fence)) => Ok((pool, command, fence)),
            Err(message) => {
                device.destroy_command_pool(pool, None);
                Err(message)
            }
        }
    }
}

/// Destroys an image and frees its memory.
///
/// # Safety
/// No pending work may use either.
unsafe fn destroy(device: &ash::Device, image: vk::Image, memory: vk::DeviceMemory) {
    // SAFETY: the caller's.
    unsafe {
        device.destroy_image(image, None);
        device.free_memory(memory, None);
    }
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
) -> Result<(), vk::Result> {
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
        device.reset_command_buffer(command, vk::CommandBufferResetFlags::empty())?;
        device.begin_command_buffer(
            command,
            &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
        )?;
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
        device.end_command_buffer(command)
    }
}

/// How long dropping the blitter waits for a stalled copy.
const DROP_WAIT_NS: u64 = 1_000_000_000;

impl Drop for Blitter {
    fn drop(&mut self) {
        let mut ops = VkOps {
            device: &self.device,
            fence: self.fence,
        };
        if !self.flight.release_for_drop(&mut ops, DROP_WAIT_NS) {
            // The GPU may still be running a non-lost copy: leak the device and
            // everything on it, and the loader they need, rather than free
            // them under it.
            eprintln!("cagents-browser: a frame copy never finished; leaving its device open");
            std::mem::forget(self._entry.clone());
            return;
        }
        for (_, imported) in self.imports.drain() {
            // SAFETY: `release_for_drop` confirmed no GPU work is pending.
            unsafe { destroy(&self.device, imported.image, imported.memory) };
        }
        // SAFETY: no copy is in flight (or the lost device has completed
        // `vkDeviceWaitIdle`) and all child images/memory have been destroyed.
        unsafe {
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
