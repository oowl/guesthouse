/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: MIT
 *
 * Kosmodrom: KosmicKrisp remote. The wire between a Linux guest's KosmicKrisp
 * (bridge/remote/, the guest side) and the Mac helper that runs the
 * upstream bridge/ *.m files against Metal (bridge/remote/host/, loaded by
 * guesthouse-pvg-host). PROTOCOL.md beside this file is the text; this
 * header is the bytes.
 *
 * Version 1.9: changelog at the top of PROTOCOL.md.
 *
 * The zero rule (1.2): every pad field, every reserved word and every arg
 * bit an op does not define is written as 0; the helper refuses a record
 * with anything else there (KOSM_ERR_OP). Later versions give such bits a
 * meaning only where 0 keeps today's meaning.
 *
 * Rules for this file: plain C11, fixed-width little-endian fields, no
 * pointers, no enums or bools as field types, no bitfields, explicit
 * padding, every structure's size and every field's offset asserted. The
 * same bytes come out of an aarch64 and an x86_64 build (the x86_64 build
 * is the guest driver under FEX's thunk-less path and the checker's).
 *
 * Two kinds of memory carry these structures:
 *  - shared pages (device page, kernel block, context block): naturally
 *    aligned, 64-bit fields at 8-byte offsets, read and written with
 *    atomics where PROTOCOL.md says so;
 *  - records (context ring, kernel ring, command streams): 4-byte aligned
 *    only. A 64-bit value in a record is a struct kosm_u64 (two words) so
 *    that no record needs 8-byte alignment.
 *
 * "Final" records (the vkcube subset) have their layout here and may not
 * change within KOSM_VERSION_MAJOR. "Planned" op numbers are reserved; their
 * forms are in PROTOCOL.md and get a structure here when they are built
 * (a minor version step).
 */

#ifndef KOSM_PROTOCOL_H
#define KOSM_PROTOCOL_H 1

#ifdef __KERNEL__
/* Guest kernel drivers (linux-pvg, ruxnwddm) build this header unchanged:
 * linux-pvg under __KERNEL__ takes <linux/types.h> and <linux/stddef.h>;
 * the context-ring and stream records (and float fields) live in
 * kosm_records.h and are skipped under __KERNEL__ and _KERNEL_MODE. */
#include <linux/stddef.h>
#include <linux/types.h>
#else
#include <stddef.h>
#include <stdint.h>
#endif

#if defined(__BYTE_ORDER__) && __BYTE_ORDER__ != __ORDER_LITTLE_ENDIAN__
#error "kosm: the wire is little-endian and so must be the build"
#endif

#ifdef __cplusplus
#define KOSM_STATIC_ASSERT(c, m) static_assert(c, m)
#else
#define KOSM_STATIC_ASSERT(c, m) _Static_assert(c, m)
#endif

/* ------------------------------------------------------------------------
 * Constants
 * ------------------------------------------------------------------------ */

/* "KKR1" in ASCII, from the protocol's working name; the wire keeps it. */
#define KOSM_MAGIC         0x31524b4bu
#define KOSM_VERSION_MAJOR 1u
#define KOSM_VERSION_MINOR 12u
#define KOSM_VERSION       ((KOSM_VERSION_MAJOR << 16) | KOSM_VERSION_MINOR)

#define KOSM_HOST_PAGE     16384u /* regions and blocks are aligned to it */
#define KOSM_LINE          128u   /* cache line of the Mac's cores */
#define KOSM_MAX_CONTEXTS  256u   /* processes with a device open, per guest (1.2) */
#define KOSM_MAX_QUEUES    16u    /* queues a context may use (1.2) */
#define KOSM_MAX_COLOR     8u     /* colour attachments */
#define KOSM_MAX_VIEWPORTS 16u
#define KOSM_PIXEL_FORMATS 640u   /* MTLPixelFormat values tabled in caps */
#define KOSM_VALUES_DEFAULT 65536u /* value slots a context (1 MiB) */
#define KOSM_GATE_SLOTS    64u    /* the last event slots of a context: the kernel's gates (§7) */
#define KOSM_MAX_STREAM_CHUNKS 1024u /* chunks a command buffer's stream may chain */
#define KOSM_FENCE_TIMEOUT_NS 30000000000ull /* exported fences: error after it */

/* Object ids: chosen by the guest, per context, 1..KOSM_ID_MAX. 0 is "none".
 * Objects with a value the guest reads back (textures, views, samplers)
 * take ids below the context's values_count (K_CTX_OPEN, KOSM_VALUES_DEFAULT);
 * the low range is "values and stream-named objects": pipelines and
 * depth-stencil states take low ids too, for the 4-byte stream forms, and
 * leave their value slots unused;
 * when none is left the guest fails the create with
 * VK_ERROR_OUT_OF_DEVICE_MEMORY. */
#define KOSM_ID_NONE       0u
#define KOSM_ID_MAX        0x000fffffu

/* Region ids: chosen by the guest kernel, per context, 1..regions_count-1.
 * KOSM_REGION_PRIVATE stands for memory the helper owns alone (optimal
 * textures: no guest pages, no offset). */
#define KOSM_REGION_NONE    0u
#define KOSM_REGION_PRIVATE 0xffffffffu
#define KOSM_REF_BUFFER_BIT (1u << 31) /* kosm_ref.region names a KH_BUFFER id (1.4) */

/* ------------------------------------------------------------------------
 * Scalars in records
 * ------------------------------------------------------------------------ */

struct kosm_u64 {
   uint32_t lo, hi;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_u64) == 8, "kosm_u64");

static inline struct kosm_u64
kosm_u64_make(uint64_t v)
{
   struct kosm_u64 r = {(uint32_t)v, (uint32_t)(v >> 32)};
   return r;
}

static inline uint64_t
kosm_u64_get(struct kosm_u64 v)
{
   return (uint64_t)v.lo | ((uint64_t)v.hi << 32);
}

/* A place in guest-visible memory: region and byte offset in it. Regions are
 * at most 4 GiB - KOSM_HOST_PAGE, so 32 bits of offset are enough. The GPU
 * address of the place is region base + offset (kosm_region_slot). */
struct kosm_ref {
   uint32_t region;
   uint32_t offset;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_ref) == 8, "kosm_ref");

/* ------------------------------------------------------------------------
 * Record header (rings and streams alike)
 *
 *   bits  0..7   op
 *   bits  8..15  length of the record in 4-byte words, header included,
 *                1..255; 0 only for KOSM_OP_PAD meaning "to the ring's end"
 *   bits 16..31  arg: a small operand of the op (PROTOCOL.md, per op)
 * ------------------------------------------------------------------------ */

#define KOSM_HDR(op, words, arg)                                              \
   ((uint32_t)(op) | ((uint32_t)(words) << 8) | ((uint32_t)(arg) << 16))

static inline uint32_t kosm_hdr_op(uint32_t h) { return h & 0xffu; }
static inline uint32_t kosm_hdr_words(uint32_t h) { return (h >> 8) & 0xffu; }
static inline uint32_t kosm_hdr_arg(uint32_t h) { return h >> 16; }

#define KOSM_WORDS(type) ((uint32_t)(sizeof(type) / 4u))

/* ------------------------------------------------------------------------
 * Ops, and the policy for new ones (1.2)
 *
 * 0x00        padding, everywhere
 * 0x01..0x2f  context ring (guest process -> helper)
 * 0x30..0x3f  kernel ring (guest kernel -> helper)
 * 0x40..0x7f  command streams, KosmicKrisp's seam (Vulkan)
 * 0x80..0xbf  API additions (ring or stream records another guest API
 *             needs, e.g. a D3D executor's), given out by minor versions
 * 0xc0..0xfe  reserved, refused
 * 0xff        escape: the record's second word holds a 16-bit extended op
 *             in bits 0..15 (bits 16..31 zero); its length counts that word
 *
 * A stream's dialect is S_BEGIN's arg: 0 is the records of this header;
 * another dialect is a later version's, and the helper refuses one it does
 * not know.
 * ------------------------------------------------------------------------ */

enum kosm_op {
   KOSM_OP_PAD = 0x00,

   /* context ring: objects (final) */
   KOSM_OP_CREATE_TEXTURE = 0x01,
   KOSM_OP_CREATE_VIEW = 0x02,
   KOSM_OP_CREATE_SAMPLER = 0x03,
   KOSM_OP_CREATE_LIBRARY = 0x04,
   KOSM_OP_CREATE_FUNCTION = 0x05,
   KOSM_OP_CREATE_RENDER_PIPELINE = 0x06,
   KOSM_OP_CREATE_COMPUTE_PIPELINE = 0x07,
   KOSM_OP_CREATE_DEPTH_STENCIL = 0x08,
   KOSM_OP_CREATE_ARGUMENT_TABLE = 0x09,
   KOSM_OP_CREATE_SYNC = 0x0a,
   /* context ring: objects (planned) */
   KOSM_OP_CREATE_COUNTER_HEAP = 0x0b,
   /* context ring: lifetime and queues (final) */
   KOSM_OP_DESTROY = 0x10,
   KOSM_OP_COMMIT = 0x11,
   KOSM_OP_QUEUE_SIGNAL = 0x12,
   KOSM_OP_QUEUE_WAIT = 0x13,
   KOSM_OP_EVENT_SET = 0x14,
   KOSM_OP_QUEUE_WAIT_GATE = 0x15, /* kosm_queue_event, event = gate slot */
   /* context ring: planned */
   KOSM_OP_TEXTURE_WRITE = 0x16,
   KOSM_OP_TEXTURE_READ = 0x17,
   KOSM_OP_TIME_SAMPLE = 0x18, /* not needed since 1.1 (clock line) */
   KOSM_OP_CAPTURE = 0x19,
   KOSM_OP_CHUNKS_READY = 0x1a,
   /* context ring: cross-context GPU wait (KOSM_FEATURE_QUEUE_WAIT_CTX) */
   KOSM_OP_QUEUE_WAIT_CTX = 0x1b, /* kosm_queue_wait_ctx */

   /* kernel ring (final) */
   KOSM_OP_K_CTX_OPEN = 0x30,
   KOSM_OP_K_CTX_CLOSE = 0x31,
   KOSM_OP_K_REGION_NEW = 0x32,
   KOSM_OP_K_REGION_FREE = 0x33,
   /* kernel ring (final in 1.7) */
   KOSM_OP_K_SHOW = 0x34,
   /* kernel ring (final in 1.8) */
   KOSM_OP_K_DISPLAY = 0x35,
   KOSM_OP_K_CURSOR = 0x36,
   KOSM_OP_K_UNSHOW = 0x37,
   /* kernel ring (final in 1.9) */
   KOSM_OP_K_SURFACE_NEW = 0x38,
   KOSM_OP_K_SURFACE_FREE = 0x39,

   /* streams: command buffer level (final) */
   KOSM_OP_S_BEGIN = 0x40,
   KOSM_OP_S_END = 0x41,
   KOSM_OP_S_JUMP = 0x42,
   KOSM_OP_S_RENDER_BEGIN = 0x43,
   KOSM_OP_S_COMPUTE_BEGIN = 0x44,
   KOSM_OP_S_END_ENCODER = 0x45,
   KOSM_OP_S_BARRIER = 0x46,
   /* streams: command buffer level (planned) */
   KOSM_OP_S_FENCE_UPDATE = 0x47,
   KOSM_OP_S_FENCE_WAIT = 0x48,
   KOSM_OP_S_RESOLVE_COUNTERS = 0x49,
   KOSM_OP_S_DEBUG = 0x4a,

   /* streams: argument tables (final) */
   KOSM_OP_S_ADDR = 0x50,
   KOSM_OP_S_ADDR_DELTA = 0x51,
   KOSM_OP_S_RENDER_TABLE = 0x52,
   KOSM_OP_S_COMPUTE_TABLE = 0x53,

   /* streams: render state (final) */
   KOSM_OP_S_RENDER_PIPELINE = 0x58,
   KOSM_OP_S_DEPTH_STENCIL = 0x59,
   KOSM_OP_S_RASTER = 0x5a,
   KOSM_OP_S_STENCIL_REF = 0x5b,
   KOSM_OP_S_DEPTH_BIAS = 0x5c,
   KOSM_OP_S_VIEWPORTS = 0x5d,
   KOSM_OP_S_SCISSORS = 0x5e,
   KOSM_OP_S_AMPLIFICATION = 0x5f,
   KOSM_OP_S_STORE_ACTION = 0x60,
   /* streams: render state (final in 1.3) */
   KOSM_OP_S_DEPTH_BOUNDS = 0x61,
   KOSM_OP_S_VISIBILITY_MODE = 0x62,
   /* streams: render state (planned) */
   KOSM_OP_S_VISIBILITY_BUFFER = 0x63, /* not needed: S_VISIBILITY_MODE names its place (1.3) */
   KOSM_OP_S_RENDER_TIMESTAMP = 0x64,

   /* streams: draws (final) */
   KOSM_OP_S_DRAW = 0x68,
   KOSM_OP_S_DRAW_SHORT = 0x69,
   KOSM_OP_S_DRAW_INDEXED = 0x6a,
   KOSM_OP_S_DRAW_INDEXED_SHORT = 0x6b,
   KOSM_OP_S_INDEX_BASE = 0x6c,
   /* streams: draws (final in 1.3) */
   KOSM_OP_S_DRAW_INDIRECT = 0x6d,
   KOSM_OP_S_DRAW_INDEXED_INDIRECT = 0x6e,

   /* streams: compute and copies (final) */
   KOSM_OP_S_COMPUTE_PIPELINE = 0x70,
   KOSM_OP_S_DISPATCH = 0x71,
   KOSM_OP_S_COPY_BUFFER = 0x72,
   KOSM_OP_S_COPY_BUFFER_TEXTURE = 0x73,
   KOSM_OP_S_COPY_TEXTURE_BUFFER = 0x77, /* final in 1.2: kosm_s_copy_buffer_texture */
   /* streams: compute and copies (final in 1.3) */
   KOSM_OP_S_DISPATCH_INDIRECT = 0x75,
   KOSM_OP_S_DISPATCH_THREADS_INDIRECT = 0x76,
   KOSM_OP_S_COPY_TEXTURE = 0x78,
   /* streams: compute and copies (planned) */
   KOSM_OP_S_THREADGROUP_MEMORY = 0x74,
   KOSM_OP_S_COMPUTE_TIMESTAMP = 0x79,

   /* 0x80..0xbf API additions, 0xc0..0xfe reserved (1.2); 1.4 adds 0x80..0x87 */
   KOSM_OP_CREATE_HEAP = 0x80,
   KOSM_OP_CREATE_BUFFER = 0x81,
   KOSM_OP_S_TEXTURE = 0x82,
   KOSM_OP_S_FILL_BUFFER = 0x83,
   KOSM_OP_S_GENERATE_MIPMAPS = 0x84,
   KOSM_OP_S_BLEND_COLOR = 0x85,
   KOSM_OP_S_DISPATCH_GROUPS = 0x86,
   KOSM_OP_S_FILL_MODE = 0x87,
   /* 1.10 adds 0x0b, 0x49, 0x64, 0x79 (finalized) and 0x88..0x8b (mesh & cb ts) */
   KOSM_OP_CREATE_MESH_PIPELINE = 0x88,
   KOSM_OP_S_DRAW_MESH = 0x89,
   KOSM_OP_S_DRAW_MESH_INDIRECT = 0x8a,
   KOSM_OP_S_CB_TIMESTAMP = 0x8b,
   KOSM_OP_S_MESH_RANGE = 0x8c,
   KOSM_OP_S_MESH_NEXT = 0x8d,
   /* Many indirect draws in two records (KOSM_FEATURE_MULTI_DRAW). */
   KOSM_OP_S_MULTI_PREPARE = 0x8e,
   KOSM_OP_S_MULTI_DRAW = 0x8f,

   /* Full host-side Split-ICD Vulkan ring (KOSM_FEATURE_VK_SPLIT). */
   KOSM_OP_VK_INIT = 0x90,
   KOSM_OP_VK_CALL = 0x91,
   KOSM_OP_VK_BLOB = 0x92,
   KOSM_OP_VK_SUBMIT = 0x93,
   KOSM_OP_VK_MEM_IMPORT = 0x94,
   KOSM_OP_VK_MEM_RELEASE = 0x95,
   KOSM_OP_VK_WAIT_GATE = 0x96,

   /* Zero-copy decoded video IOSurface texture import (KOSM_FEATURE_VDEC_IOSURFACE). */
   KOSM_OP_VDEC_IMPORT = 0x97,

   /* Variable-geometry ray queries (KOSM_FEATURE_RAY_QUERY). */
   KOSM_OP_QUERY_AS_SIZES = 0x0c,
   KOSM_OP_CREATE_AS = 0x0d,
   KOSM_OP_S_BUILD_AS = 0x7a,
   KOSM_OP_S_BIND_AS = 0x7b,

   KOSM_OP_EXTENDED = 0xff,
};

#define KOSM_OP_API_FIRST  0x80u
#define KOSM_OP_API_LAST   0xbfu
#define KOSM_STREAM_DIALECT_KK 0u /* S_BEGIN arg: this header's stream records */

/* KOSM_OP_EXTENDED: header, then this word, then the extended op's fields */
static inline uint32_t kosm_ext_op(uint32_t second_word) { return second_word & 0xffffu; }

/* ------------------------------------------------------------------------
 * Shared page 1: the device page. One per guest, 16 KiB, written by the
 * helper, mapped read-only into every process and read by the kernel.
 * ------------------------------------------------------------------------ */

/* kosm_caps.features */
#define KOSM_FEATURE_BC                (1u << 0)
#define KOSM_FEATURE_FLOAT32_FILTERING (1u << 1)
#define KOSM_FEATURE_BC_3D             (1u << 2)
#define KOSM_FEATURE_PRIVATE_TEXTURES  (1u << 3) /* pageless memory type */
#define KOSM_FEATURE_METALLIB          (1u << 4) /* libraries as AIR/metallib */
#define KOSM_FEATURE_MSL               (1u << 5) /* libraries as MSL text */
#define KOSM_FEATURE_SURFACE_RGBA8     (1u << 6) /* an RGBA8 texture over a surface */
/* a texture narrower than its surface: the image in a surface made wider */
#define KOSM_FEATURE_SURFACE_TEXTURE_WIDTH (1u << 7)
/* the helper shows a surface at K_SHOW and answers in the kernel block (1.7) */
#define KOSM_FEATURE_DISPLAY           (1u << 8)
/* the helper is the whole display (1.8): K_SHOW of any surface and size,
 * K_DISPLAY, K_CURSOR, K_UNSHOW, and the mode list in the kernel block */
#define KOSM_FEATURE_DISPLAY_ALL       (1u << 9)
/* the helper keeps surfaces over guest pages itself (1.9): K_SURFACE_NEW and
 * K_SURFACE_FREE, and a mapping id with KOSM_SURFACE_OWN names such a surface
 * wherever a mapper's may stand */
#define KOSM_FEATURE_SURFACES          (1u << 10)
/* textures of ETC2 and EAC formats (1.9 addition): CREATE_TEXTURE and the
 * copies take them, 4x4 blocks; never 3D */
#define KOSM_FEATURE_ETC2              (1u << 11)
/* textures of ASTC formats, LDR (unorm, sRGB) and HDR (1.9 addition), blocks
 * of 4x4 to 12x12 */
#define KOSM_FEATURE_ASTC              (1u << 12)
/* Experimental placement sparse buffers. Buffer pages only; independent
 * of sparse_tile_bytes and of the Vulkan sparse feature bits. */
#define KOSM_FEATURE_SPARSE_BUFFER_BIND (1u << 13)
/* Metal 4 object/mesh render pipelines and mesh draws (1.10 addition) */
#define KOSM_FEATURE_MESH              (1u << 14)
/* MTL4CounterHeap GPU timestamps and resolveCounterHeap (1.10 addition) */
#define KOSM_FEATURE_TIMESTAMPS        (1u << 15)
/* 1.11: owned SURFACE_NEW, REGION_NEW and SHOW accept linear RGBA16Float
 * (Metal 115, eight bytes per pixel, scRGB). Mapper SHOW remains BGRA8. */
#define KOSM_FEATURE_SURFACE_FP16      (1u << 16)
/* 1.12, tentative: owned RGB10A2Unorm (90) / BGR10A2Unorm (94).
 * NEW and REGION specify storage, SHOW arg selects transfer. For packed
 * pixels arg zero is SDR (G22 P709); arg one is ST 2084 with BT.2020 RGB.
 * BGRA8 SDR and FP16 linear scRGB retain the original arg zero. */
#define KOSM_FEATURE_SURFACE_HDR10     (1u << 17)
#define KOSM_SHOW_PQ                   (1u << 0)
/* K_SHOW arg bit 1: record is struct kosm_k_show_wait, carrying a producer
 * queue commit that the display export waits for on the GPU. */
#define KOSM_SHOW_WAIT_COMMIT          (1u << 1)
/* Variable-geometry acceleration structure builds and inline ray queries. */
#define KOSM_FEATURE_RAY_QUERY         (1u << 18)
#define KOSM_FEATURE_MESH_RANGE        (1u << 19)
/* K_SHOW accepts KOSM_SHOW_WAIT_COMMIT (struct kosm_k_show_wait). */
#define KOSM_FEATURE_SHOW_WAIT         (1u << 20)
/* Context ring accepts KOSM_OP_QUEUE_WAIT_CTX (struct kosm_queue_wait_ctx). */
#define KOSM_FEATURE_QUEUE_WAIT_CTX    (1u << 21)
/* Control-plane IRQ coalescing via kosm_kernel_block.irq_state. */
#define KOSM_FEATURE_IRQ_ARMED         (1u << 22)
#define KOSM_FEATURE_LOGIC_OP          (1u << 23) /* render/mesh arg bits 4..8 */
/* KOSM_REGION_WINDOW backed by PCI BAR 2 host-memory window. */
#define KOSM_FEATURE_HOSTMEM_BAR       (1u << 24)
#define KOSM_FEATURE_VK_SPLIT          (1u << 25) /* native host KosmicKrisp Split-ICD */
/* Zero-copy VideoToolbox decoded IOSurfaces bound into host surface slots
 * [KOSM_VDEC_SURFACE_BASE .. KOSM_VDEC_SURFACE_BASE + KOSM_VDEC_SURFACE_SLOTS)
 * and importable via KOSM_OP_VDEC_IMPORT or K_REGION_NEW(SURFACE). */
#define KOSM_FEATURE_VDEC_IOSURFACE    (1u << 26)
/* S_MULTI_PREPARE, S_MULTI_DRAW and KOSM_PL_MULTI_DRAW. */
#define KOSM_FEATURE_MULTI_DRAW        (1u << 27)

struct kosm_caps {
   char name[64];                      /* mtl_device_get_name, NUL padded */
   char architecture[32];              /* mtl_device_get_architecture_name */
   uint64_t registry_id;
   uint64_t max_buffer_length;
   uint64_t recommended_working_set;
   uint64_t timestamp_frequency;
   uint32_t apple_family;              /* mtl_device_get_gpu_apple_family */
   uint32_t max_threads_per_group[3];
   uint32_t max_threadgroup_memory;
   uint32_t max_argument_sampler_count;
   uint32_t sample_counts;             /* bit n: sample count n supported */
   uint32_t features;                  /* KOSM_FEATURE_* */
   uint32_t sparse_tile_bytes;         /* 0: no sparse */
   uint32_t buffer_align;              /* guest rule for buffers in regions */
   uint32_t region_align;              /* KOSM_HOST_PAGE */
   uint32_t max_region_size;           /* bytes, <= 4 GiB - KOSM_HOST_PAGE */
   uint32_t os_version;                /* the Mac's macOS: major << 16 |
                                          minor << 8 | patch (1.1) */
   uint32_t pad0;
   /* log2 of minimumLinearTextureAlignmentForPixelFormat, by MTLPixelFormat;
    * 0xff: no linear texture of that format. */
   uint8_t linear_align_log2[KOSM_PIXEL_FORMATS];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_caps) == 824, "kosm_caps size");
KOSM_STATIC_ASSERT(offsetof(struct kosm_caps, registry_id) == 96, "caps");
KOSM_STATIC_ASSERT(offsetof(struct kosm_caps, apple_family) == 128, "caps");
KOSM_STATIC_ASSERT(offsetof(struct kosm_caps, max_region_size) == 172, "caps");
KOSM_STATIC_ASSERT(offsetof(struct kosm_caps, os_version) == 176, "caps");
KOSM_STATIC_ASSERT(offsetof(struct kosm_caps, linear_align_log2) == 184, "caps");

/* kosm_device_page.helper_state */
#define KOSM_HELPER_STARTING 0u
#define KOSM_HELPER_READY   1u
#define KOSM_HELPER_GONE    2u /* set by the kernel when the helper goes */

#define KOSM_GPU_BUSY_TAG 0x31555047u /* "GPU1" */
#define KOSM_GPU_BUSY_UNAVAILABLE 0xffffu

struct kosm_device_page {
   /* line 0: helper-written, rarely */
   uint32_t magic;            /* KOSM_MAGIC once caps are filled */
   uint32_t version;          /* KOSM_VERSION of the helper */
   uint32_t helper_epoch;     /* +1 at each helper start */
   uint32_t helper_state;     /* KOSM_HELPER_* */
   uint32_t pad0[28];
   /* line 1: helper-written, often: the doorbell decision */
   uint32_t helper_sleeping;  /* 1: ring thread sleeps, ring the doorbell */
   uint32_t pad1[31];
   /* line 2: helper-written: the device-wide memory budget (1.1) */
   uint64_t allocated_bytes;  /* all contexts, Metal's currentAllocatedSize */
   uint64_t private_bytes;    /* of it: private textures the helper placed */
   /* Optional per-VM Metal GPU usage, published atomically once a second.
    * Upper u32: 0x31555047 ("GPU1"); next u16: wrapping sample sequence;
    * low u16: 0..10000 hundredths of a percent, or 0xffff if unavailable.
    * No tag means this optional counter is absent. */
   uint64_t gpu_busy_sample;
   uint64_t hostmem_bytes;    /* BAR 2 host-memory window bytes, 0 if absent */
   uint64_t pad2[12];
   /* line 3: helper-written: the clock (1.1), a seqlock: clock_seq odd while
    * written. GPU time of a guest counter value c (CNTVCT_EL0):
    *   gpu_ts + (c + counter_offset - host_counter)
    *            * caps.timestamp_frequency / counter_frequency */
   uint32_t clock_seq;
   uint32_t pad3;
   uint64_t host_counter;     /* Mac's counter at the sample */
   uint64_t gpu_ts;           /* Metal's GPU timestamp at the sample */
   int64_t counter_offset;    /* Mac counter - guest counter (QEMU's vtimer) */
   uint64_t counter_frequency;
   uint64_t pad4[11];
   /* from 512 */
   struct kosm_caps caps;
};
KOSM_STATIC_ASSERT(offsetof(struct kosm_device_page, helper_sleeping) == 128,
                  "doorbell word on its own line");
KOSM_STATIC_ASSERT(offsetof(struct kosm_device_page, allocated_bytes) == 256, "dp");
KOSM_STATIC_ASSERT(offsetof(struct kosm_device_page, gpu_busy_sample) == 272, "dp GPU usage");
KOSM_STATIC_ASSERT(offsetof(struct kosm_device_page, hostmem_bytes) == 280, "dp hostmem");
KOSM_STATIC_ASSERT(offsetof(struct kosm_device_page, clock_seq) == 384, "dp");
KOSM_STATIC_ASSERT(offsetof(struct kosm_device_page, counter_frequency) == 416, "dp");
KOSM_STATIC_ASSERT(offsetof(struct kosm_device_page, caps) == 512, "caps at 512");
KOSM_STATIC_ASSERT(sizeof(struct kosm_device_page) <= KOSM_HOST_PAGE, "one page");

/* ------------------------------------------------------------------------
 * Shared page 2: the kernel block. One per guest, kernel-only (never mapped
 * into a process). Holds the kernel ring and what the kernel trusts for
 * fences and sleeping threads.
 * ------------------------------------------------------------------------ */

/* kosm_kernel_block.ctx_wait[] bits, kernel-written */
#define KOSM_WAIT_QUEUE  (1u << 0) /* a thread or a fence waits for a commit */
#define KOSM_WAIT_EVENT  (1u << 1) /* a thread waits for an event slot */
#define KOSM_WAIT_COMPL  (1u << 2) /* the drain thread waits for records */
#define KOSM_WAIT_VALUE  (1u << 3) /* a thread waits for a value or region slot (1.1) */
#define KOSM_WAIT_CONSUMED (1u << 4) /* a thread waits for ring or chunk room (1.1) */
#define KOSM_WAIT_CLOSE  (1u << 5) /* the kernel waits for closed or free_done (1.1) */

/* kosm_kernel_block.irq_state (KOSM_FEATURE_IRQ_ARMED): 3-state self-negotiating
 * MSI vector 2 coalescing.
 *   0 (LEGACY): old guest; helper raises vector 2 unconditionally.
 *   1 (ARMED):  guest is ready for vector 2; helper CAS 1 -> 2 and raises once.
 *   2 (FIRED):  helper already raised vector 2; further raises are coalesced
 *               until the guest stores 1 + full barrier before draining. */
#define KOSM_IRQ_LEGACY 0u
#define KOSM_IRQ_ARMED  1u
#define KOSM_IRQ_FIRED  2u

/* kosm_kernel_block.modes[]: as many as its line has room for */
#define KOSM_MODES_MOST 12u

/* per context, helper-written: the copy the kernel trusts */
struct kosm_kernel_ctx {
   /* line 0 */
   uint64_t completed[KOSM_MAX_QUEUES]; /* highest commit_no done, per queue */
   /* line 1 */
   uint64_t events_seq;                /* +1 whenever an event slot moved */
   uint64_t values_seq;                /* +1 whenever a value or region slot
                                          was written (1.1) */
   uint64_t consumed;                  /* copy of the header's consumed, written
                                          when KOSM_WAIT_CONSUMED is set (1.1) */
   uint64_t free_done;                 /* highest K_REGION_FREE free_seq whose
                                          pages Metal no longer uses (1.1) */
   uint32_t state;                     /* KOSM_STATE_* */
   uint32_t closed;                    /* open_serial of K_CTX_OPEN, written
                                          when the helper writes nothing more
                                          into the block (1.1) */
   uint32_t pad[22];
};
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_ctx, events_seq) == 128, "kctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_ctx, free_done) == 152, "kctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_ctx, state) == 160, "kctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_ctx, closed) == 164, "kctx");
KOSM_STATIC_ASSERT(sizeof(struct kosm_kernel_ctx) == 2 * KOSM_LINE, "kernel ctx lines");

struct kosm_kernel_block {
   /* line 0: kernel-written at probe; irq_state shared at runtime */
   uint32_t magic;
   uint32_t version;
   uint32_t kring_offset;     /* bytes from the block's start */
   uint32_t kring_size;       /* bytes, power of two */
   uint32_t irq_state;        /* KOSM_IRQ_* (KOSM_FEATURE_IRQ_ARMED) */
   uint32_t pad0[27];
   /* line 1: kernel-written */
   uint64_t kring_head;
   uint64_t pad1[15];
   /* line 2: helper-written */
   uint64_t kring_tail;
   uint64_t shown_seq;        /* highest K_SHOW seq the helper is done with (1.7) */
   uint64_t show_refused;     /* K_SHOW records it did not show, counted (1.7) */
   /* The display's mode list (1.8, KOSM_FEATURE_DISPLAY_ALL), a seqlock:
    * modes_seq is odd while the list is written and two more after each
    * list; 0: the helper has written none. A mode is width | height << 16 |
    * hertz << 32, the first the size of the window the picture is shown in. */
   uint32_t modes_seq;
   uint32_t modes_count;      /* 0..KOSM_MODES_MOST */
   uint64_t modes[KOSM_MODES_MOST];
   /* lines 3..10: kernel-written, one word a context */
   uint32_t ctx_wait[KOSM_MAX_CONTEXTS];
   /* from 1408: helper-written, two lines a context */
   struct kosm_kernel_ctx ctx[KOSM_MAX_CONTEXTS];
   /* then the kernel ring at kring_offset */
};
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, irq_state) == 16, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, kring_head) == 128, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, kring_tail) == 256, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, shown_seq) == 264, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, show_refused) == 272, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, modes_seq) == 280, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, modes) == 288, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, ctx_wait) == 384, "kb");
KOSM_STATIC_ASSERT(offsetof(struct kosm_kernel_block, ctx) == 1408, "kb");
KOSM_STATIC_ASSERT(sizeof(struct kosm_kernel_block) == 1408 + 256 * 256, "kb");

/* The line after the contexts' lines (1.9, KOSM_FEATURE_SURFACES), at
 * sizeof(struct kosm_kernel_block) from the block's start: helper-written.
 * A kernel that sends K_SURFACE_NEW has laid its ring behind this line; the
 * helper offers the feature only to a block whose ring starts behind it and
 * writes the line only after it took such a record. */
struct kosm_kernel_surfaces {
   uint64_t free_done;        /* highest K_SURFACE_FREE free_seq up to which
                                 every surface's pages are let go of */
   uint64_t pad[15];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_kernel_surfaces) == KOSM_LINE, "ks line");
#define KOSM_KERNEL_SURFACES_OFFSET sizeof(struct kosm_kernel_block)
#define KOSM_KERNEL_BLOCK_MOST \
   (KOSM_KERNEL_SURFACES_OFFSET + sizeof(struct kosm_kernel_surfaces))

/* ------------------------------------------------------------------------
 * Shared page 3: the context block. One per process with a device open,
 * allocated by the kernel, mapped read-write into that process alone,
 * announced to the helper by KOSM_OP_K_CTX_OPEN.
 * ------------------------------------------------------------------------ */

/* kosm_ctx_header.state and kosm_kernel_ctx.state */
#define KOSM_STATE_OK         0u
#define KOSM_STATE_REFUSED    1u /* the helper refused a record: error_* */
#define KOSM_STATE_LOST       2u /* Metal lost a command buffer: error_* */
#define KOSM_STATE_HELPER_GONE 3u /* set by the kernel */
#define KOSM_STATE_CLOSED     4u

/* kosm_ctx_header.error */
#define KOSM_ERR_NONE         0u
#define KOSM_ERR_OP           1u  /* unknown op or bad length */
#define KOSM_ERR_ID           2u  /* id out of range, unknown, or wrong kind */
#define KOSM_ERR_REGION       3u  /* region unknown, or a ref past its end */
#define KOSM_ERR_RANGE        4u  /* a value outside what Metal takes */
#define KOSM_ERR_STREAM       5u  /* a chunk or jump out of bounds */
#define KOSM_ERR_RING         6u  /* head behind tail or past the room */
#define KOSM_ERR_NO_MEMORY    7u  /* the helper could not make the object */
#define KOSM_ERR_METAL        8u  /* command buffer error: error_detail */
#define KOSM_ERR_LIMIT        9u  /* a per-context limit (objects, bytes) */
#define KOSM_ERR_TIMEOUT      10u /* kernel: an exported fence ran out (1.1) */

struct kosm_ctx_header {
   /* line 0: kernel-written at open, for the process. The helper never reads
    * it: it takes the layout from K_CTX_OPEN (1.1). */
   uint32_t magic;
   uint32_t version;          /* KOSM_VERSION the kernel agreed on */
   uint32_t ctx_index;        /* 0..KOSM_MAX_CONTEXTS-1 */
   uint32_t queues;           /* 1..KOSM_MAX_QUEUES */
   uint32_t ring_offset;      /* context ring: offset, size (power of two) */
   uint32_t ring_size;
   uint32_t compl_offset;     /* completion ring: records of 32 B */
   uint32_t compl_count;      /* power of two */
   uint32_t values_offset;    /* value table: kosm_value_slot */
   uint32_t values_count;
   uint32_t events_offset;    /* event slots: uint64_t */
   uint32_t events_count;
   uint32_t regions_offset;   /* region table: kosm_region_slot */
   uint32_t regions_count;
   uint32_t block_size;       /* bytes of the whole block */
   uint32_t pad0[17];
   /* line 1: guest-written (the process) */
   uint64_t ring_head;        /* bytes produced, monotonic; store-release */
   uint64_t compl_tail;       /* completion records taken */
   uint64_t pad1[14];
   /* line 2: helper-written */
   uint64_t ring_tail;        /* bytes read: room; store-release */
   uint64_t consumed;         /* ring position decoded with its streams */
   uint32_t state;            /* KOSM_STATE_* */
   uint32_t error;            /* KOSM_ERR_* */
   uint64_t error_pos;        /* ring position of the failed record */
   uint32_t error_op;         /* its op, or a stream op */
   uint32_t error_detail;     /* Metal's MTLCommandBufferError and the like */
   uint64_t allocated_bytes;  /* mtl_device_current_allocated_size */
   uint64_t refusals;         /* non-fatal: records skipped (failed pipelines) */
   uint64_t pad2[9];
   /* line 3: helper-written */
   uint64_t completed[KOSM_MAX_QUEUES]; /* highest commit_no done, per queue */
   /* line 4: helper-written */
   uint64_t compl_head;       /* completion records written */
   uint64_t values_seq;       /* as kosm_kernel_ctx.values_seq (1.1) */
   uint32_t vk_sleeping;      /* Split-ICD: 1 while kvk-decode is parked in cond_wait */
   uint32_t pad4_hi;
   uint64_t pad4[13];
};
KOSM_STATIC_ASSERT(offsetof(struct kosm_ctx_header, ring_head) == 128, "ctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_ctx_header, ring_tail) == 256, "ctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_ctx_header, error_pos) == 280, "ctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_ctx_header, allocated_bytes) == 296, "ctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_ctx_header, completed) == 384, "ctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_ctx_header, compl_head) == 512, "ctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_ctx_header, values_seq) == 520, "ctx");
KOSM_STATIC_ASSERT(sizeof(struct kosm_ctx_header) == 640, "ctx header");

/* A value the helper made for an object (a texture's, view's or sampler's
 * MTLResourceID), at the object's id. Valid when serial equals the serial
 * the guest put in the create record; written serial last, release. */
struct kosm_value_slot {
   uint64_t value;
   uint32_t serial;
   uint32_t status;           /* 0 pending/ok, else KOSM_ERR_* */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_value_slot) == 16, "value slot");

/* A region as the helper sees it, at the region's id. gpu_base is the
 * region's MTLBuffer gpuAddress (0 for surfaces and private memory). Valid
 * when serial equals the one in KOSM_OP_K_REGION_NEW. */
struct kosm_region_slot { /* written before values_seq is bumped */
   uint64_t gpu_base;
   uint64_t size;
   uint32_t serial;
   uint32_t status;           /* 0 ok, else KOSM_ERR_*; for the process only,
                                 the kernel reads free_done (1.1) */
   uint64_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_region_slot) == 32, "region slot");

/* A command buffer commit that is done (helper -> guest). */
struct kosm_completion {
   uint64_t commit_no;
   uint32_t queue;
   uint32_t error;            /* mtl_command_queue_error, 0 none */
   uint64_t gpu_start_ns;
   uint64_t gpu_end_ns;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_completion) == 32, "completion");

/* ------------------------------------------------------------------------
 * Kernel ring records (guest kernel -> helper), final
 * ------------------------------------------------------------------------ */

/* KOSM_OP_K_CTX_OPEN, arg = ctx index. Carries the block's layout (1.1):
 * the helper uses these numbers, never the process-writable header, and
 * checks each area lies inside size and none overlaps another. */
struct kosm_k_ctx_open {
   uint32_t hdr;
   uint32_t version;          /* the agreed KOSM_VERSION */
   struct kosm_u64 gpa;        /* where the block is, by kind (below) */
   uint32_t size;             /* bytes */
   uint32_t pid;              /* for the helper's log only */
   uint32_t open_serial;      /* echoed in kosm_kernel_ctx.closed */
   uint32_t queues;
   uint32_t ring_offset, ring_size;
   uint32_t compl_offset, compl_count;
   uint32_t values_offset, values_count;
   uint32_t events_offset, events_count;
   uint32_t regions_offset, regions_count;
   uint32_t kind;             /* KOSM_REGION_GUEST: gpa is a guest physical
                                 address; KOSM_REGION_WINDOW: gpa is an offset
                                 in the BAR window (1.2); KOSM_REGION_PAGES:
                                 gpa is that of a table of pieces (1.5) */
   uint32_t pad;              /* PAGES: the number of pieces in the table */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_ctx_open) == 80, "k ctx open");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_ctx_open, kind) == 72, "kco");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_ctx_open, ring_offset) == 32, "kco");

/* KOSM_OP_K_CTX_CLOSE, arg = ctx index. The helper stops reading the ring,
 * lets the context's commits finish, releases its objects and regions, then
 * writes kosm_kernel_ctx.closed = open_serial; only then the kernel frees the
 * block (1.1). */
struct kosm_k_ctx_close {
   uint32_t hdr;
   uint32_t open_serial;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_ctx_close) == 8, "k ctx close");

/* kosm_k_region_new.kind */
#define KOSM_REGION_GUEST  1u /* contiguous guest RAM at gpa */
#define KOSM_REGION_WINDOW 2u /* helper memory shown as BAR (pattern 2) */
#define KOSM_REGION_SURFACE 3u /* a mapper surface (display), by mapping id */
#define KOSM_REGION_PAGES  4u /* guest RAM in pieces, listed in a table (1.5) */

/* A KOSM_REGION_PAGES region's bytes, in order, are pieces of contiguous
 * guest RAM: the kernel need not find the whole region in one stretch. The
 * table is kosm_k_region_new.mapping_id entries at the guest physical
 * address `where`, in contiguous guest RAM that only the kernel writes and
 * keeps until the region is freed. The pieces' pages sum to the region's
 * size. The helper shows them to Metal as one range (1.5). */
struct kosm_region_piece {
   struct kosm_u64 gpa;       /* guest physical, KOSM_HOST_PAGE aligned */
   uint32_t pages;            /* of KOSM_HOST_PAGE, 1 or more */
   uint32_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_region_piece) == 16, "region piece");
#define KOSM_REGION_PIECES_MOST 65536u

/* kosm_k_region_new.flags */
#define KOSM_REGION_WRITE_COMBINED (1u << 0)
#define KOSM_REGION_STREAMS       (1u << 1) /* holds command stream chunks */
#define KOSM_REGION_IMPORTED      (1u << 2) /* from a dma-buf */

/* KOSM_OP_K_REGION_NEW, arg = ctx index */
struct kosm_k_region_new {
   uint32_t hdr;
   uint32_t region;           /* id in the context */
   uint32_t serial;           /* echoed in kosm_region_slot */
   uint32_t kind;             /* KOSM_REGION_GUEST .. PAGES */
   uint32_t flags;
   uint32_t size;             /* bytes, multiple of KOSM_HOST_PAGE */
   struct kosm_u64 where;      /* GUEST: gpa. WINDOW: offset in the BAR.
                                 PAGES: gpa of the table of pieces. */
   uint32_t mapping_id;       /* SURFACE: the mapper's mapping id, or with
                                 KOSM_SURFACE_OWN a surface of the
                                 helper's own keeping (1.9).
                                 PAGES: the number of pieces in the table */
   uint32_t width;            /* SURFACE: pixels */
   uint32_t height;
   uint32_t pitch;            /* SURFACE: bytes a row */
   uint32_t format;           /* SURFACE: MTLPixelFormat */
   uint32_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_region_new) == 56, "k region new");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_region_new, where) == 24, "krn");

/* KOSM_OP_K_REGION_FREE, arg = ctx index. free_seq counts frees per context
 * from 1; the kernel keeps the pages until kosm_kernel_ctx.free_done reaches
 * it (1.1). */
struct kosm_k_region_free {
   uint32_t hdr;
   uint32_t region;
   uint32_t serial;
   uint32_t free_seq;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_region_free) == 16, "k region free");

/* KOSM_OP_K_SHOW, arg = 0 (1.7): the display shows this mapper surface from
 * now on, all of it. Sent only to a helper with KOSM_FEATURE_DISPLAY. seq
 * counts the guest's shows from 1 and only grows. The helper answers every
 * record: kosm_kernel_block.shown_seq reaches seq once the picture is on its
 * way to the screen or the record was not shown (show_refused is then one
 * more), and vector 2 is raised. Of records that pile up the helper may show
 * the newest only. The surface's pages must hold the picture until the next
 * record's answer. */
struct kosm_k_show {
   uint32_t hdr;
   uint32_t mapping_id;       /* the mapper's mapping id */
   uint32_t width;            /* pixels, as the surface was mapped */
   uint32_t height;
   uint32_t pitch;            /* bytes a row */
   uint32_t format;           /* BGRA8Unorm (80), or owned RGBA16Float (115)
                                 with KOSM_FEATURE_SURFACE_FP16 */
   struct kosm_u64 seq;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_show) == 32, "k show");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_show, seq) == 24, "ks");

/* KOSM_OP_K_SHOW with KOSM_SHOW_WAIT_COMMIT (arg bit 1): sent only to a
 * helper with KOSM_FEATURE_SHOW_WAIT. Extends kosm_k_show with a producer
 * queue commit that the display export waits for on the GPU before reading
 * the surface. If wait_commit_no is 0, or the context is gone, reopened
 * (open_serial mismatch), refused, or already completed through
 * wait_commit_no, the helper shows the surface without a GPU wait. */
struct kosm_k_show_wait {
   struct kosm_k_show show;
   uint32_t wait_ctx;         /* 0..KOSM_MAX_CONTEXTS-1 */
   uint32_t wait_queue;       /* 0..KOSM_MAX_QUEUES-1 */
   struct kosm_u64 wait_commit_no; /* 0: no wait; else commit_no on queue */
   uint32_t wait_open_serial; /* K_CTX_OPEN.open_serial of wait_ctx */
   uint32_t pad;              /* must be 0 */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_show_wait) == 56, "k show wait");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_show_wait, wait_ctx) == 32, "ksw");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_show_wait, wait_queue) == 36, "ksw");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_show_wait, wait_commit_no) == 40, "ksw");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_show_wait, wait_open_serial) == 48, "ksw");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_show_wait, pad) == 52, "ksw");

/* KOSM_OP_K_DISPLAY, arg = 0 (1.8): whose the display is from now on. Sent
 * only to a helper with KOSM_FEATURE_DISPLAY_ALL. With take 1 the guest
 * shows every frame with K_SHOW, whatever its surface and size (the helper's
 * frames follow the record's size), tells the cursor with K_CURSOR and reads
 * the mode list from the kernel block: the helper hands the device's display
 * no mode list any more and writes its newest list into the block at once.
 * With take 0 all of that is the device's again. A guest that set up anew
 * has taken nothing. No answer. */
struct kosm_k_display {
   uint32_t hdr;
   uint32_t take;             /* 1 or 0 */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_display) == 8, "k display");

/* kosm_k_cursor.flags */
#define KOSM_CURSOR_SHOWN (1u << 0) /* the cursor shows */
#define KOSM_CURSOR_GLYPH (1u << 1) /* a new picture: width .. glyph count */
#define KOSM_CURSOR_MOST_SIDE 256u

/* KOSM_OP_K_CURSOR, arg = 0 (1.8): the display's cursor, after K_DISPLAY
 * with take 1. x and y are where its hot spot is on the picture. With
 * KOSM_CURSOR_GLYPH the cursor has a new picture: width by height pixels
 * (each 1..KOSM_CURSOR_MOST_SIDE) of four bytes, blue first and alpha last,
 * rows one behind the other with no gap, at guest physical address glyph
 * (16 KiB aligned) in contiguous memory of the kernel's that the helper reads
 * while it takes the record; hot_x and hot_y are the hot spot in it. Without the flag those
 * words are 0 and the picture stays. No answer. */
struct kosm_k_cursor {
   uint32_t hdr;
   uint32_t flags;            /* KOSM_CURSOR_* */
   int32_t x;
   int32_t y;
   uint32_t width;
   uint32_t height;
   uint32_t hot_x;
   uint32_t hot_y;
   struct kosm_u64 glyph;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_cursor) == 40, "k cursor");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_cursor, glyph) == 32, "kc");

/* KOSM_OP_K_UNSHOW, arg = 0 (1.8): the guest gives up a surface it showed
 * with K_SHOW and is about to unmap it. The helper lets go of what it keeps
 * of that surface for the display (the mapper unmaps none the helper still
 * has a use of). Sent only to a helper with KOSM_FEATURE_DISPLAY_ALL. No
 * answer: the guest asks the mapper again in its own time. */
struct kosm_k_unshow {
   uint32_t hdr;
   uint32_t mapping_id;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_unshow) == 8, "k unshow");

/* A surface of the helper's own keeping (1.9): its id, 1..KOSM_SURFACES_MOST
 * - 1, chosen by the guest kernel, with KOSM_SURFACE_OWN set stands where a
 * mapper's mapping id may: kosm_k_region_new.mapping_id of a SURFACE region,
 * kosm_k_show.mapping_id, kosm_k_unshow.mapping_id. A mapper's ids never have
 * the bit. */
#define KOSM_SURFACE_OWN   0x80000000u
#define KOSM_SURFACES_MOST 16384u

/* Reserved own-surface ID range for zero-copy host video decode IOSurfaces.
 * Lies inside 1..KOSM_SURFACES_MOST-1 without overlapping guest kernel IDs. */
#define KOSM_VDEC_SURFACE_BASE  16000u
#define KOSM_VDEC_SURFACE_SLOTS 32u
#define KOSM_VDEC_PLANE_Y       0u /* NV12 R8Unorm or P010 R16Unorm */
#define KOSM_VDEC_PLANE_UV      1u /* NV12 RG8Unorm or P010 RG16Unorm */
#define KOSM_VDEC_PLANE_BGRA    2u /* GPU-converted BGRA8Unorm */

/* KOSM_OP_K_SURFACE_NEW, arg = 0 (1.9): a surface the helper keeps itself,
 * with no device's mapper: width by height pixels of the given format, pitch bytes
 * a row, in size bytes of guest RAM in pieces. The table is as a
 * KOSM_REGION_PAGES region's: `pieces` entries of kosm_region_piece at guest
 * physical address `table`, contiguous memory only the kernel writes and
 * keeps until the surface's free is answered; the pieces' pages sum to size.
 * The helper shows them to Metal as one range and lays its textures over
 * that: a SURFACE region's (whose record names the surface with
 * KOSM_SURFACE_OWN and repeats its size, pitch and format) and the display's
 * at K_SHOW. Sent only to a helper with KOSM_FEATURE_SURFACES. No answer: a
 * surface the helper could not take is unknown to it, and a region or a show
 * that names it is refused. */
struct kosm_k_surface_new {
   uint32_t hdr;
   uint32_t surface;          /* 1..KOSM_SURFACES_MOST - 1, without the bit */
   uint32_t width;            /* pixels, 1..16384 */
   uint32_t height;
   uint32_t pitch;            /* bytes a row: at least bytes/pixel * width, a multiple
                                 of the format's linear alignment */
   uint32_t format;           /* BGRA8Unorm (80), or owned RGBA16Float (115)
                                 with KOSM_FEATURE_SURFACE_FP16 */
   uint32_t size;             /* bytes, a multiple of KOSM_HOST_PAGE, at least
                                 pitch * height */
   uint32_t pieces;           /* entries in the table, 1..KOSM_REGION_PIECES_MOST */
   struct kosm_u64 table;      /* guest physical, KOSM_HOST_PAGE aligned */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_surface_new) == 40, "k surface new");
KOSM_STATIC_ASSERT(offsetof(struct kosm_k_surface_new, table) == 32, "ksn");

/* KOSM_OP_K_SURFACE_FREE, arg = 0 (1.9): the guest gives the surface up.
 * free_seq counts these records from 1, one more each. The kernel has freed
 * every region over the surface first (their free_done); it keeps the pages
 * and the id until kosm_kernel_surfaces.free_done reaches free_seq, which the
 * helper writes, with vector 2, once Metal has let go of everything it laid
 * over the surface: the display's texture too, and a copy of a frame on its
 * way. A record for a surface the helper does not know is answered as well. */
struct kosm_k_surface_free {
   uint32_t hdr;
   uint32_t surface;          /* without the bit */
   struct kosm_u64 free_seq;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_k_surface_free) == 16, "k surface free");

#if !defined(__KERNEL__) && !defined(_KERNEL_MODE)
#include "kosm_records.h"
#endif

#endif /* KOSM_PROTOCOL_H */
