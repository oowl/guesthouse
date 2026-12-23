//! Headless `ash` Vulkan dmabuf thumbnail grabber.
//!
//! Runs at most once every 30s, on the preview picture's own thread, to downscale and detile GPU dmabuf
//! frames (`XR24`, `AR24`, `XB30` HDR PQ) for the management app's preview of a machine.

use crate::frames::CpuFrame;
use crate::frames::slot_hold::PQ_TRANSFER;
use crate::vulkan::import::{drm_fourcc_to_vk, find_memory_type};
use crate::vulkan::offload::drm_nodes_for_pci;
use ash::vk;
use guesthouse_frame_socket::Descriptor;
use std::ffi::CStr;
use std::os::fd::{IntoRawFd, OwnedFd};

pub struct ThumbnailGrabber {
    _entry: ash::Entry,
    instance: ash::Instance,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    device: ash::Device,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
}

impl ThumbnailGrabber {
    /// Opens a minimal headless Vulkan device on the guest GPU (no swapchain/WSI required).
    pub fn new(guest_card_pci: &str) -> Result<Self, String> {
        // SAFETY: Dynamically loads `libvulkan.so.1`.
        let entry = unsafe { ash::Entry::load().map_err(|e| format!("vulkan load: {e}"))? };
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"guesthouse-thumb")
            .api_version(vk::make_api_version(0, 1, 1, 0));
        let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: `inst_info` is valid.
        let instance =
            unsafe { entry.create_instance(&inst_info, None).map_err(|e| format!("vkCreateInstance: {e}"))? };

        let (physical, queue_family, dev_exts) = pick_headless_device(&instance, guest_card_pci)
            .ok_or_else(|| "no Vulkan dmabuf device for thumbnails".to_owned())?;
        // SAFETY: `physical` belongs to `instance`.
        let mem_props = unsafe { instance.get_physical_device_memory_properties(physical) };
        let prio = [1.0f32];
        let q_info =
            vk::DeviceQueueCreateInfo::default().queue_family_index(queue_family).queue_priorities(&prio);
        let dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&q_info))
            .enabled_extension_names(&dev_exts);
        // SAFETY: Device creation parameters are valid.
        let device = unsafe {
            instance.create_device(physical, &dev_info, None).map_err(|e| format!("vkCreateDevice: {e}"))?
        };
        // SAFETY: Queue family 0 was requested.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let cmd_pool = unsafe {
            device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(queue_family),
                    None,
                )
                .map_err(|e| format!("cmd pool: {e}"))?
        };
        let cmd_buf = unsafe {
            device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(cmd_pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .map_err(|e| format!("cmd buf: {e}"))?[0]
        };
        let fence =
            unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| e.to_string())? };

        Ok(Self { _entry: entry, instance, mem_props, device, queue, cmd_pool, cmd_buf, fence })
    }

    /// Blits a GPU dmabuf frame down to `target_w` pixels on the GPU and reads it back.
    pub fn grab(
        &mut self,
        file: &OwnedFd,
        d: Descriptor,
        target_w: usize,
        sdr_white_nits: Option<u32>,
    ) -> Option<CpuFrame> {
        if d.width == 0 || d.height == 0 {
            return None;
        }
        let (src_fmt, _) = drm_fourcc_to_vk(d.format.fourcc)?;
        let out_w = (target_w as u32).min(d.width).max(1);
        let out_h = ((u64::from(d.height) * u64::from(out_w)) / u64::from(d.width)).max(1) as u32;
        let dst_bytes = (out_w as usize).checked_mul(out_h as usize)?.checked_mul(4)?;

        let (src_img, src_mem) = import_dmabuf_src(&self.device, &self.mem_props, file, d, src_fmt)?;
        let res = self.blit_and_readback(src_img, d, out_w, out_h, dst_bytes, sdr_white_nits);
        // SAFETY: `blit_and_readback` waits for the fence before returning.
        unsafe {
            self.device.destroy_image(src_img, None);
            self.device.free_memory(src_mem, None);
        }
        res
    }

    fn blit_and_readback(
        &mut self,
        src_img: vk::Image,
        d: Descriptor,
        out_w: u32,
        out_h: u32,
        dst_bytes: usize,
        sdr_white_nits: Option<u32>,
    ) -> Option<CpuFrame> {
        let halvings = halvings(d.width, out_w);
        let dev = &self.device;
        let dst_img = unsafe {
            dev.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .extent(vk::Extent3D { width: out_w << halvings, height: out_h << halvings, depth: 1 })
                    .mip_levels(halvings + 1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
            .ok()?
        };
        let ireqs = unsafe { dev.get_image_memory_requirements(dst_img) };
        let img_mem_type =
            find_memory_type(&self.mem_props, ireqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| {
                    find_memory_type(
                        &self.mem_props,
                        ireqs.memory_type_bits,
                        vk::MemoryPropertyFlags::empty(),
                    )
                });
        let Some(img_mem_type) = img_mem_type else {
            unsafe { dev.destroy_image(dst_img, None) };
            return None;
        };
        let dst_mem = match unsafe {
            dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(ireqs.size)
                    .memory_type_index(img_mem_type),
                None,
            )
        } {
            Ok(m) => m,
            Err(_) => {
                unsafe { dev.destroy_image(dst_img, None) };
                return None;
            }
        };
        if unsafe { dev.bind_image_memory(dst_img, dst_mem, 0) }.is_err() {
            unsafe {
                dev.destroy_image(dst_img, None);
                dev.free_memory(dst_mem, None);
            }
            return None;
        }

        let buf = match unsafe {
            dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(dst_bytes as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        } {
            Ok(b) => b,
            Err(_) => {
                unsafe {
                    dev.destroy_image(dst_img, None);
                    dev.free_memory(dst_mem, None);
                }
                return None;
            }
        };
        let breqs = unsafe { dev.get_buffer_memory_requirements(buf) };
        let readable = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        // Memory that isn't cached is many times slower to read.
        let buf_mem_type = [readable | vk::MemoryPropertyFlags::HOST_CACHED, readable]
            .into_iter()
            .find_map(|wanted| find_memory_type(&self.mem_props, breqs.memory_type_bits, wanted));
        let Some(buf_mem_type) = buf_mem_type else {
            unsafe {
                dev.destroy_buffer(buf, None);
                dev.destroy_image(dst_img, None);
                dev.free_memory(dst_mem, None);
            }
            return None;
        };
        let buf_mem = match unsafe {
            dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(breqs.size)
                    .memory_type_index(buf_mem_type),
                None,
            )
        } {
            Ok(m) => m,
            Err(_) => {
                unsafe {
                    dev.destroy_buffer(buf, None);
                    dev.destroy_image(dst_img, None);
                    dev.free_memory(dst_mem, None);
                }
                return None;
            }
        };
        let ok = unsafe { self.device.bind_buffer_memory(buf, buf_mem, 0).is_ok() }
            && self.record_and_submit(src_img, dst_img, buf, d.width, d.height, out_w, out_h);
        let dev = &self.device;

        let frame = if ok {
            let mapped = unsafe { dev.map_memory(buf_mem, 0, dst_bytes as u64, vk::MemoryMapFlags::empty()) };
            if let Ok(ptr) = mapped {
                let mut bgra = vec![0u8; dst_bytes];
                // SAFETY: `ptr` points to `dst_bytes` of coherent host-visible memory after fence wait.
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), bgra.as_mut_ptr(), dst_bytes);
                    dev.unmap_memory(buf_mem);
                }
                if d.colour.transfer == PQ_TRANSFER {
                    tone_map_pq_bgra(&mut bgra, sdr_white_nits.unwrap_or(240));
                }
                Some(CpuFrame { width: out_w, height: out_h, stride: out_w * 4, bgra })
            } else {
                None
            }
        } else {
            None
        };

        // SAFETY: Fence wait finished before cleanup.
        unsafe {
            dev.destroy_buffer(buf, None);
            dev.free_memory(buf_mem, None);
            dev.destroy_image(dst_img, None);
            dev.free_memory(dst_mem, None);
        }
        frame
    }

    #[allow(clippy::too_many_arguments)]
    fn record_and_submit(
        &mut self,
        src_img: vk::Image,
        dst_img: vk::Image,
        buf: vk::Buffer,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> bool {
        let dev = &self.device;
        let halvings = halvings(src_w, out_w);
        let range = |base_mip_level, level_count| vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level,
            level_count,
            base_array_layer: 0,
            layer_count: 1,
        };
        let layers = |mip_level| vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level,
            base_array_layer: 0,
            layer_count: 1,
        };
        let whole = |width: u32, height: u32| {
            [vk::Offset3D::default(), vk::Offset3D { x: width as i32, y: height as i32, z: 1 }]
        };
        unsafe {
            if dev.reset_fences(&[self.fence]).is_err()
                || dev.reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty()).is_err()
                || dev
                    .begin_command_buffer(
                        self.cmd_buf,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                    .is_err()
            {
                return false;
            }
            let pre = [
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(src_img)
                    .subresource_range(range(0, 1))
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ),
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dst_img)
                    .subresource_range(range(0, halvings + 1))
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE),
            ];
            dev.cmd_pipeline_barrier(
                self.cmd_buf,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &pre,
            );
            // A blit takes the mean of four pixels at most, so more than a half at once would leave most of
            // them out: first to the largest level, which is more than half as wide, then level by level.
            for level in 0..=halvings {
                let (from, from_level, from_size) = match level.checked_sub(1) {
                    None => (src_img, 0, whole(src_w, src_h)),
                    Some(above) => {
                        let left = halvings - above;
                        (dst_img, above, whole(out_w << left, out_h << left))
                    }
                };
                let left = halvings - level;
                let region = vk::ImageBlit {
                    src_subresource: layers(from_level),
                    src_offsets: from_size,
                    dst_subresource: layers(level),
                    dst_offsets: whole(out_w << left, out_h << left),
                };
                dev.cmd_blit_image(
                    self.cmd_buf,
                    from,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst_img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                    vk::Filter::LINEAR,
                );
                let written = vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dst_img)
                    .subresource_range(range(level, 1))
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
                dev.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[written],
                );
            }
            let copy = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: layers(halvings),
                image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                image_extent: vk::Extent3D { width: out_w, height: out_h, depth: 1 },
            };
            dev.cmd_copy_image_to_buffer(
                self.cmd_buf,
                dst_img,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buf,
                &[copy],
            );
            if dev.end_command_buffer(self.cmd_buf).is_err() {
                return false;
            }
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&self.cmd_buf));
            if dev.queue_submit(self.queue, &[submit], self.fence).is_err() {
                return false;
            }
            dev.wait_for_fences(&[self.fence], true, 1_000_000_000).is_ok()
        }
    }
}

impl Drop for ThumbnailGrabber {
    fn drop(&mut self) {
        // SAFETY: All resources belong to `self.device` / `self.instance`.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// How often the picture is halved to come to `out_w`. The first step before that makes it a little larger
/// where the width is no power of two times that, as one that shrinks it would weigh its pixels unevenly.
fn halvings(src_w: u32, out_w: u32) -> u32 {
    src_w.div_ceil(out_w).max(1).next_power_of_two().ilog2()
}

fn pick_headless_device(
    instance: &ash::Instance,
    guest_card_pci: &str,
) -> Option<(vk::PhysicalDevice, u32, Vec<*const i8>)> {
    let wanted = drm_nodes_for_pci(guest_card_pci);
    // SAFETY: `instance` is valid.
    let devices = unsafe { instance.enumerate_physical_devices().ok()? };
    let mut best: Option<(u32, vk::PhysicalDevice, u32, Vec<*const i8>)> = None;
    for pd in devices {
        let exts = unsafe { instance.enumerate_device_extension_properties(pd).unwrap_or_default() };
        let has_ext =
            |name: &CStr| exts.iter().any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == name });
        if !(has_ext(ash::khr::external_memory_fd::NAME)
            && has_ext(ash::ext::external_memory_dma_buf::NAME)
            && has_ext(ash::ext::image_drm_format_modifier::NAME))
        {
            continue;
        }
        let families = unsafe { instance.get_physical_device_queue_family_properties(pd) };
        let Some(qf) =
            families.iter().position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS)).map(|i| i as u32)
        else {
            continue;
        };
        let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default();
        let has_drm = has_ext(ash::ext::physical_device_drm::NAME);
        if has_drm {
            props2 = props2.push_next(&mut drm_props);
        }
        unsafe { instance.get_physical_device_properties2(pd, &mut props2) };
        let device_type = props2.properties.device_type;
        let matched = has_drm
            && wanted.is_some_and(|w| {
                (drm_props.has_render == vk::TRUE
                    && w.render == Some((drm_props.render_major, drm_props.render_minor)))
                    || (drm_props.has_primary == vk::TRUE
                        && w.primary == Some((drm_props.primary_major, drm_props.primary_minor)))
            });
        let mut score = if matched { 1000 } else { 10 };
        if device_type == vk::PhysicalDeviceType::DISCRETE_GPU {
            score += 40;
        }
        let mut enabled = vec![
            ash::khr::external_memory_fd::NAME.as_ptr(),
            ash::ext::external_memory_dma_buf::NAME.as_ptr(),
            ash::ext::image_drm_format_modifier::NAME.as_ptr(),
        ];
        if has_ext(ash::khr::image_format_list::NAME) {
            enabled.push(ash::khr::image_format_list::NAME.as_ptr());
        }
        if best.as_ref().is_none_or(|(s, ..)| score > *s) {
            best = Some((score, pd, qf, enabled));
        }
    }
    best.map(|(_, pd, qf, exts)| (pd, qf, exts))
}

fn import_dmabuf_src(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    file: &OwnedFd,
    d: Descriptor,
    format: vk::Format,
) -> Option<(vk::Image, vk::DeviceMemory)> {
    let plane_layout = vk::SubresourceLayout {
        offset: d.offset,
        size: 0,
        row_pitch: u64::from(d.stride),
        array_pitch: 0,
        depth_pitch: 0,
    };
    let mut mod_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(d.format.modifier)
        .plane_layouts(std::slice::from_ref(&plane_layout));
    let mut ext_info = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let img_info = vk::ImageCreateInfo::default()
        .push_next(&mut ext_info)
        .push_next(&mut mod_info)
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width: d.width, height: d.height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let image = unsafe { device.create_image(&img_info, None).ok()? };
    let reqs = unsafe { device.get_image_memory_requirements(image) };
    let Some(mem_type) = find_memory_type(mem_props, reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
    else {
        unsafe { device.destroy_image(image, None) };
        return None;
    };
    let Ok(dup) = rustix::io::fcntl_dupfd_cloexec(file, 0) else {
        unsafe { device.destroy_image(image, None) };
        return None;
    };
    let raw_fd = dup.into_raw_fd();
    let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(raw_fd);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let alloc_info = vk::MemoryAllocateInfo::default()
        .push_next(&mut import_fd)
        .push_next(&mut dedicated)
        .allocation_size(reqs.size)
        .memory_type_index(mem_type);
    let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
        Ok(m) => m,
        Err(_) => {
            unsafe {
                libc::close(raw_fd);
                device.destroy_image(image, None);
            }
            return None;
        }
    };
    if unsafe { device.bind_image_memory(image, memory, 0) }.is_err() {
        unsafe {
            device.free_memory(memory, None);
            device.destroy_image(image, None);
        }
        return None;
    }
    Some((image, memory))
}

/// Converts ST.2084 PQ-encoded 8-bit channels to sRGB for HDR desktop preview thumbnails.
fn tone_map_pq_bgra(bgra: &mut [u8], sdr_white_nits: u32) {
    let white = f32::from(sdr_white_nits.clamp(80, 1000) as u16);
    let mut lut = [0u8; 256];
    let m1 = 2610.0_f32 / 16384.0;
    let m2 = 2523.0_f32 / 4096.0 * 128.0;
    let c1 = 3424.0_f32 / 4096.0;
    let c2 = 2413.0_f32 / 4096.0 * 32.0;
    let c3 = 2392.0_f32 / 4096.0 * 32.0;
    for (i, slot) in lut.iter_mut().enumerate() {
        let v = (i as f32 / 255.0).powf(1.0 / m2);
        let num = (v - c1).max(0.0);
        let den = (c2 - c3 * v).max(1e-6);
        let nits = (num / den).powf(1.0 / m1) * 10_000.0;
        let lin = (nits / white).clamp(0.0, 1.0);
        let srgb = if lin <= 0.003_130_8 { lin * 12.92 } else { 1.055 * lin.powf(1.0 / 2.4) - 0.055 };
        *slot = (srgb * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    for px in bgra.as_chunks_mut::<4>().0 {
        px[0] = lut[px[0] as usize];
        px[1] = lut[px[1] as usize];
        px[2] = lut[px[2] as usize];
    }
}

#[cfg(test)]
mod tests {
    use super::halvings;

    #[test]
    fn only_exact_halves_shrink_the_picture() {
        for (src_w, expected) in [(800, 0), (1024, 0), (1920, 1), (2048, 1), (3840, 2), (4096, 2), (7680, 3)]
        {
            let out_w = 1024.min(src_w);
            let steps = halvings(src_w, out_w);
            assert_eq!(steps, expected, "{src_w}");
            assert!(src_w <= out_w << steps && out_w << steps < src_w * 2, "{src_w}");
        }
    }
}
