/* SPDX-License-Identifier: MIT */
/*
 * kosm_drm.h: the bypass (Kosmodrom) calls of the pvg driver's DRM file.
 *
 * Kosmodrom is the way around Apple's graphics wire: a process's KosmicKrisp
 * writes records into memory it shares with the Mac's helper (Mesa's
 * src/kosmickrisp/bridge/remote/PROTOCOL.md, the bytes in kosm_protocol.h).
 * These calls give a process that memory and let it sleep until the helper
 * has done something. The same file lives in Guesthouse's
 * guest/drivers/linux-pvg/uapi/ and in Mesa's bridge/remote/; the two copies
 * are kept the same byte for byte.
 *
 * In short:
 *  - DRM_PVG_BYPASS_OPEN makes the file's context (one a file, at most
 *    KOSM_MAX_CONTEXTS a guest) and says where to mmap the context block
 *    (read-write), the device page (read-only) and the doorbell page
 *    (write a 32-bit word of any value at its start, only when the device
 *    page's helper_sleeping reads 1). ENODEV: the device has no Kosmodrom (old
 *    QEMU, a helper without it, or it did not answer at probe): use PVG.
 *    EPROTO: the helper speaks another major version.
 *  - DRM_PVG_BYPASS_REGION makes a region: contiguous guest memory the
 *    helper sees too. Its id goes into kosm_ref.region; mmap it at
 *    mmap_offset. The helper writes its gpu_base into the context block's
 *    region table at the id once it has read the kernel's record (serial
 *    equal: valid).
 *  - DRM_PVG_BYPASS_REGION_FREE gives it back. The pages stay while the
 *    process still has them mapped and until the helper has let go.
 *  - DRM_PVG_BYPASS_WAIT sleeps until the helper has completed a commit,
 *    moved an event slot or written completion records; spin on the context
 *    block first, this is the slow way.
 *  - DRM_PVG_BYPASS_FENCE gives a sync_file that signals when a commit has
 *    completed (for WSI and KMS).
 *  - DRM_PVG_BYPASS_GATE takes a sync_file and gives an event slot and the
 *    value the kernel writes into it when the fence signals (acquire).
 *  - DRM_PVG_KOSM_FENCE_INFO inspects a sync_file for direct cross-context
 *    GPU waiting (KOSM_OP_QUEUE_WAIT_CTX) without a gate slot or callback.
 * Closing the file closes the context.
 *
 * All numbers are little-endian, as the guest's; the structures have no
 * implicit padding and are the same on aarch64 and x86_64.
 */
#ifndef _KOSM_DRM_H_
#define _KOSM_DRM_H_

#include "drm.h"

#if defined(__cplusplus)
extern "C" {
#endif

/* The version of these calls. */
#define KOSM_DRM_VERSION			1

#define DRM_PVG_BYPASS_OPEN		0x10
#define DRM_PVG_BYPASS_REGION		0x11
#define DRM_PVG_BYPASS_REGION_FREE	0x12
#define DRM_PVG_BYPASS_WAIT		0x13
#define DRM_PVG_BYPASS_FENCE		0x14
#define DRM_PVG_BYPASS_GATE		0x15
#define DRM_PVG_KOSM_FENCE_INFO		0x16

/*
 * Every size and count in may be 0 for the kernel's choice; the kernel
 * writes what it chose. Sizes are powers of two.
 */
struct drm_pvg_bypass_open {
	__u32 version;		/* in: the process's KOSM_VERSION; out: agreed */
	__u32 flags;		/* in: 0 */
	__u32 queues;		/* in/out: 1..KOSM_MAX_QUEUES, 0: 1 */
	__u32 ring_size;	/* in/out: context ring bytes, 0: 64 KiB */
	__u32 values_count;	/* in/out: value slots, 0: 65536 (KOSM_VALUES_DEFAULT) */
	__u32 events_count;	/* in/out: event slots, 0: 4096 */
	__u32 compl_count;	/* in/out: completion records, 0: 1024 */
	__u32 regions_count;	/* out: region ids are 1..regions_count-1 */
	__u32 ctx_index;	/* out: 0..KOSM_MAX_CONTEXTS-1 */
	__u32 block_size;	/* out: bytes of the context block */
	__u64 block_offset;	/* out: mmap offset of the context block, rw */
	__u64 device_offset;	/* out: mmap offset of the device page, ro */
	__u64 device_size;	/* out: its bytes (KOSM_HOST_PAGE) */
	__u64 doorbell_offset;	/* out: mmap offset of the doorbell, one page, wo */
};

/*
 * drm_pvg_bypass_region.kind is KOSM_REGION_GUEST or KOSM_REGION_SURFACE;
 * flags are KOSM_REGION_*. A SURFACE region is a pvg surface buffer (handle,
 * a GEM handle of this file; KOSM_REGION_IMPORTED when it came as a dma-buf):
 * the kernel maps it to the mapper at once and announces its mapping id,
 * size, pitch and format; size is then 0 in and the buffer's bytes out, and
 * mmap_offset is 0 (the buffer is mapped through GEM as before).
 *
 * A GUEST region with a handle (PVG_FEATURE_BO_MEMORY, pvg_drm.h) is such a
 * buffer's pages as plain memory: buffers and linear textures of any format
 * lie in it at any offset, as the planes of a video frame do. Sizes and
 * mmap_offset are as for SURFACE. EBUSY: the buffer was a SURFACE region or
 * on the display before.
 */
struct drm_pvg_bypass_region {
	__u64 size;		/* in: bytes, a multiple of KOSM_HOST_PAGE */
	__u32 kind;		/* in: KOSM_REGION_GUEST or KOSM_REGION_SURFACE */
	__u32 flags;		/* in: KOSM_REGION_WRITE_COMBINED, STREAMS, IMPORTED */
	__u32 region;		/* out: the id, 1..regions_count-1 */
	__u32 serial;		/* out: as the region slot will have it */
	__u64 mmap_offset;	/* out: where to mmap it, rw, size bytes */
	__u32 handle;		/* in: the GEM handle of the surface buffer, or 0 */
	__u32 pad;		/* 0 */
};

struct drm_pvg_bypass_region_free {
	__u32 region;
	__u32 serial;
};

/*
 * drm_pvg_bypass_wait.what, one of kosm_protocol.h's KOSM_WAIT_* (1.1):
 *   KOSM_WAIT_QUEUE    until the helper's completed[index] >= value
 *   KOSM_WAIT_EVENT    until event slot index >= value
 *   KOSM_WAIT_COMPL    until the header's compl_head > value
 *   KOSM_WAIT_VALUE    until the helper's values_seq > value (W1, W2: pass
 *                      the values_seq seen before the slot was found empty)
 *   KOSM_WAIT_CONSUMED until the helper's consumed >= value (W6)
 * index is 0 but for QUEUE and EVENT. timeout_ns is relative; 0 looks once. Returns 0 when it is so, ETIME when
 * the time ran out, EINTR or ERESTARTSYS for a signal, EIO when the context
 * is REFUSED or LOST, ENODEV when the helper is gone (the context's state
 * says which). seen is the value the kernel last read.
 */
struct drm_pvg_bypass_wait {
	__u32 what;
	__u32 index;
	__u64 value;
	__s64 timeout_ns;
	__u64 seen;		/* out */
};

/*
 * A sync_file (fd out) that signals once the helper's completed[queue] >=
 * commit_no; with an error if the context is lost or the helper gone.
 */
struct drm_pvg_bypass_fence {
	__u32 queue;
	__u32 flags;		/* in: 0 */
	__u64 commit_no;
	__s32 fd;		/* out */
	__u32 pad;
};

/*
 * A sync_file in; an event slot out, and the value the kernel writes into
 * it (a count per slot) when the fence signals, after which it rings the
 * doorbell. The guest writes QUEUE_WAIT_GATE (event, value) before the
 * queue's next COMMIT. The slot is one of the context's last KOSM_GATE_SLOTS
 * event slots; the kernel frees it as soon as the fence has signalled and
 * the value is written (PROTOCOL.md 7): a slot's values only grow, so a
 * later gate on it never opens an older wait.
 */
struct drm_pvg_bypass_gate {
	__s32 fd;		/* in */
	__u32 event;		/* out */
	__u32 pad;		/* 0 */
	__u64 value;		/* out */
};

/* drm_pvg_kosm_fence_info.flags (out) */
#define PVG_KOSM_FENCE_SIGNALED		(1u << 0)
#define PVG_KOSM_FENCE_CTX_WAIT		(1u << 1)

/*
 * Inspect a sync_file (fd in) for direct cross-context GPU waiting without
 * allocating a kernel gate slot or registering a dma_fence callback.
 * flags out:
 *  - PVG_KOSM_FENCE_SIGNALED: all component fences are already signaled.
 *  - PVG_KOSM_FENCE_CTX_WAIT: producer (ctx_index, queue, open_serial,
 *    commit_no) may be waited on directly via KOSM_OP_QUEUE_WAIT_CTX.
 *  - 0: fall back to DRM_IOCTL_PVG_BYPASS_GATE or CPU wait.
 */
struct drm_pvg_kosm_fence_info {
	__s32 fd;		/* in */
	__u32 flags;		/* in: 0; out: PVG_KOSM_FENCE_* */
	__u32 ctx_index;	/* out */
	__u32 queue;		/* out */
	__u32 open_serial;	/* out */
	__u32 pad;		/* in/out: 0 */
	__u64 commit_no;	/* out */
};

#define DRM_IOCTL_PVG_BYPASS_OPEN \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_BYPASS_OPEN, struct drm_pvg_bypass_open)
#define DRM_IOCTL_PVG_BYPASS_REGION \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_BYPASS_REGION, struct drm_pvg_bypass_region)
#define DRM_IOCTL_PVG_BYPASS_REGION_FREE \
	DRM_IOW(DRM_COMMAND_BASE + DRM_PVG_BYPASS_REGION_FREE, struct drm_pvg_bypass_region_free)
#define DRM_IOCTL_PVG_BYPASS_WAIT \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_BYPASS_WAIT, struct drm_pvg_bypass_wait)
#define DRM_IOCTL_PVG_BYPASS_FENCE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_BYPASS_FENCE, struct drm_pvg_bypass_fence)
#define DRM_IOCTL_PVG_BYPASS_GATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_BYPASS_GATE, struct drm_pvg_bypass_gate)
#define DRM_IOCTL_PVG_KOSM_FENCE_INFO \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_KOSM_FENCE_INFO, struct drm_pvg_kosm_fence_info)

#if defined(__cplusplus)
}
#endif

#endif
