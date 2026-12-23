//! Linux RM and DRM ioctl layouts. NV_ALIGN_BYTES(8) and NvP64 have the
//! same wire layout on little-endian AArch64 and x86-64. Use the offsets
//! when writing bytes, never borrow a struct from an unaligned buffer.

use std::mem::{align_of, offset_of};

macro_rules! layout {
    ($name:ident, $size:literal, $align:literal, { $($field:ident: $ty:ty = $at:literal),+ $(,)? }) => {
        #[repr(C)]
        pub(crate) struct $name {
            $(pub(crate) $field: $ty),+
        }

        const _: () = {
            assert!(size_of::<$name>() == $size);
            assert!(align_of::<$name>() == $align);
            $(assert!(offset_of!($name, $field) == $at);)+
        };
    };
}

// nv-ioctl.h. The version is copied as bytes irrespective of C char signedness.
layout!(Version, 72, 4, { command: u32 = 0, reply: u32 = 4, text: [libc::c_char; 64] = 8 });
layout!(RegisterFd, 4, 4, { fd: i32 = 0 });

// nvos.h, NVOS21, NVOS54, NVOS00.
layout!(Alloc, 32, 8, {
    root: u32 = 0, parent: u32 = 4, handle: u32 = 8, class: u32 = 12,
    params: u64 = 16, length: u32 = 24, status: u32 = 28,
});
layout!(Control, 32, 8, {
    client: u32 = 0, object: u32 = 4, command: u32 = 8, flags: u32 = 12,
    params: u64 = 16, length: u32 = 24, status: u32 = 28,
});
layout!(Free, 16, 4, { client: u32 = 0, parent: u32 = 4, handle: u32 = 8, status: u32 = 12 });

// nv-unix-nvos-params-wrappers.h appends an fd *after* the padded NVOS02 or NVOS33.
layout!(AllocMemory, 48, 8, {
    client: u32 = 0, device: u32 = 4, handle: u32 = 8, class: u32 = 12, flags: u32 = 16,
    address: u64 = 24, limit: u64 = 32, status: u32 = 40,
});
layout!(AllocMemoryFd, 56, 8, { params: AllocMemory = 0, fd: i32 = 48 });
layout!(MapMemory, 48, 8, {
    client: u32 = 0, subdevice: u32 = 4, memory: u32 = 8, offset: u64 = 16,
    length: u64 = 24, address: u64 = 32, status: u32 = 40, flags: u32 = 44,
});
layout!(MapMemoryFd, 56, 8, { params: MapMemory = 0, fd: i32 = 48 });

// NVOS46 and NVOS47.
layout!(MapDma, 64, 8, {
    client: u32 = 0, device: u32 = 4, range: u32 = 8, memory: u32 = 12,
    offset: u64 = 16, length: u64 = 24, flags: u32 = 32, flags2: u32 = 36,
    kind: u32 = 40, address: u64 = 48, status: u32 = 56,
});
layout!(UnmapDma, 48, 8, {
    client: u32 = 0, device: u32 = 4, range: u32 = 8, memory: u32 = 12,
    flags: u32 = 16, address: u64 = 24, length: u64 = 32, status: u32 = 40,
});

// Allocation blocks referenced by NVOS21. These use NvP64 and aligned
// NvU64 even when the data passed to an ioctl is a byte slice.
layout!(ClientParams, 120, 8, {
    client: u32 = 0, pid: u32 = 4, name: [libc::c_char; 100] = 8, os_pid_info: u64 = 112,
});
layout!(DeviceParams, 56, 8, {
    instance: u32 = 0, client: u32 = 4, target_client: u32 = 8, target_device: u32 = 12,
    flags: u32 = 16, size: u64 = 24, start: u64 = 32, limit: u64 = 40, va_mode: u32 = 48,
});
layout!(SubdeviceParams, 4, 4, { id: u32 = 0 });
layout!(MemoryParams, 128, 8, {
    owner: u32 = 0, kind: u32 = 4, flags: u32 = 8, width: u32 = 12, height: u32 = 16, pitch: i32 = 20,
    attributes: u32 = 24, attributes2: u32 = 28, format: u32 = 32, compression: u32 = 36, zcull: u32 = 40,
    low: u64 = 48, high: u64 = 56, size: u64 = 64, alignment: u64 = 72, offset: u64 = 80, limit: u64 = 88,
    address: u64 = 96, tag_offset: u32 = 104, address_space: u32 = 108, internal_flags: u32 = 112,
    tag: u32 = 116, numa_node: i32 = 120,
});
layout!(AddressSpaceParams, 56, 8, {
    index: u32 = 0, flags: u32 = 4, size: u64 = 8, start: u64 = 16, limit: u64 = 24,
    big_page_size: u32 = 32, base: u64 = 40, pasid: u32 = 48,
});
// The two branches share a prefix. 620 added one reserved handle to each.
layout!(GroupParams, 28, 4, {
    error: u32 = 0, ecc_error: u32 = 4, address_space: u32 = 8, engine: u32 = 12,
    plugin: u8 = 16, reserved: u32 = 20, internal_flags: u32 = 24,
});
layout!(GroupParams620, 32, 4, {
    error: u32 = 0, ecc_error: u32 = 4, address_space: u32 = 8, engine: u32 = 12,
    plugin: u8 = 16, reserved: u32 = 20, reserved2: u32 = 24, internal_flags: u32 = 28,
});
layout!(ShareParams, 12, 4, { address_space: u32 = 0, flags: u32 = 4, subcontext: u32 = 8 });
layout!(ShareParams620, 16, 4, { common: ShareParams = 0, reserved: u32 = 12 });
layout!(MemoryDesc, 24, 8, { base: u64 = 0, size: u64 = 8, address_space: u32 = 16, cache: u32 = 20 });
layout!(ChannelParams, 376, 8, {
    error: u32 = 0, buffer: u32 = 4, ring: u64 = 8, entries: u32 = 16, flags: u32 = 20, share: u32 = 24,
    address_space: u32 = 28, address_space_handle: u32 = 32, userd_memory: [u32; 8] = 36,
    userd_offset: [u64; 8] = 72, engine: u32 = 136, context_id: u32 = 140, subdevice: u32 = 144,
    ecc_error: u32 = 148, instance: MemoryDesc = 152, userd: MemoryDesc = 176,
    ramfc: MemoryDesc = 200, methods: MemoryDesc = 224, group: u32 = 248, internal_flags: u32 = 252,
    notifier: MemoryDesc = 256, ecc_notifier: MemoryDesc = 280, pid: u32 = 304, subpid: u32 = 308,
    encrypt_iv: [u32; 3] = 312, decrypt_iv: [u32; 3] = 324, hmac_nonce: [u32; 8] = 336, tpc_config: u32 = 368,
});

// ctrl0000unix.h, nv_drm_common_ioctl.h and drm.h.
layout!(Export, 24, 4, {
    kind: u32 = 0, device: u32 = 4, parent: u32 = 8, object: u32 = 12, fd: i32 = 16, flags: u32 = 20,
});
// NvKmsKapiPrivImportMemoryParams, including the block-linear fields.
layout!(GemImportParams, 28, 4, {
    fd: i32 = 0, layout: u32 = 4, log2_gobs: [u32; 3] = 8, pitch: u32 = 20, generic: u8 = 24,
});
layout!(GemImport, 32, 8, {
    size: u64 = 0, params: u64 = 8, length: u64 = 16, handle: u32 = 24, pad: u32 = 28,
});
layout!(Prime, 12, 4, { handle: u32 = 0, flags: u32 = 4, fd: i32 = 8 });
layout!(GemClose, 8, 4, { handle: u32 = 0, pad: u32 = 4 });

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::BRANCHES;

    #[test]
    fn every_supported_rm_profile_matches_the_linux_headers() {
        for branch in BRANCHES {
            assert_eq!(branch.alloc_request, size_of::<Alloc>());
            assert_eq!(branch.alloc_request_status, offset_of!(Alloc, status));
            assert_eq!(branch.control_request, size_of::<Control>());
            assert_eq!(branch.control_request_status, offset_of!(Control, status));
            assert_eq!(branch.free_request, size_of::<Free>());
            assert_eq!(branch.free_request_status, offset_of!(Free, status));
            assert_eq!(branch.alloc_memory_request, size_of::<AllocMemoryFd>());
            assert_eq!(branch.alloc_memory_request_status, offset_of!(AllocMemoryFd, params.status));
            assert_eq!(branch.alloc_memory_request_fd, offset_of!(AllocMemoryFd, fd));
            assert_eq!(branch.map_memory_request, size_of::<MapMemoryFd>());
            assert_eq!(branch.map_memory_request_status, offset_of!(MapMemoryFd, params.status));
            assert_eq!(branch.map_memory_request_fd, offset_of!(MapMemoryFd, fd));
            assert_eq!(branch.map_dma_request, size_of::<MapDma>());
            assert_eq!(branch.map_dma_request_address, offset_of!(MapDma, address));
            assert_eq!(branch.map_dma_request_kind, offset_of!(MapDma, kind));
            assert_eq!(branch.map_dma_request_status, offset_of!(MapDma, status));
            assert_eq!(branch.unmap_dma_request, size_of::<UnmapDma>());
            assert_eq!(branch.unmap_dma_request_status, offset_of!(UnmapDma, status));
            assert_eq!(branch.client_params, size_of::<ClientParams>());
            assert_eq!(branch.device_params, size_of::<DeviceParams>());
            assert_eq!(branch.subdevice_params, size_of::<SubdeviceParams>());
            assert_eq!(branch.memory_params, size_of::<MemoryParams>());
            assert_eq!(branch.address_space_params, size_of::<AddressSpaceParams>());
            assert_eq!(branch.channel_params, size_of::<ChannelParams>());
            let sizes = match branch.name {
                "615" => (size_of::<GroupParams>(), size_of::<ShareParams>()),
                "620" => (size_of::<GroupParams620>(), size_of::<ShareParams620>()),
                other => panic!("missing allocation layout checks for branch {other}"),
            };
            assert_eq!((branch.channel_group_params, branch.context_share_params), sizes);
            assert_eq!(branch.export_object_params, size_of::<Export>());
            assert_eq!(branch.gem_import_params, size_of::<GemImportParams>());
            assert_eq!(branch.gem_import_request, size_of::<GemImport>());
            assert_eq!(branch.gem_import_request_handle, offset_of!(GemImport, handle));
        }
    }
}
