/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: MIT
 *
 * Kosmodrom context-ring and stream records. Split out of kosm_protocol.h so
 * kernel drivers (which include only kosm_protocol.h) skip user-space command
 * records and every wire header stays under 1,000 lines. Outside __KERNEL__
 * and _KERNEL_MODE, kosm_protocol.h includes this file automatically.
 */

#ifndef KOSM_RECORDS_H
#define KOSM_RECORDS_H 1

#include "kosm_protocol.h"

KOSM_STATIC_ASSERT(sizeof(float) == 4, "float is IEEE single");

/* ------------------------------------------------------------------------
 * Context ring records, final (vkcube subset)
 * ------------------------------------------------------------------------ */

/* kosm_create_texture.flags */
#define KOSM_TEXTURE_LINEAR    (1u << 0) /* over region+offset, bytes shared */
#define KOSM_TEXTURE_OPTIMIZED (1u << 1) /* allowGPUOptimizedContents */
#define KOSM_TEXTURE_HEAP      (1u << 2) /* placed in KH_HEAP at memory.region/offset (1.4) */

/* KOSM_OP_CREATE_TEXTURE. region KOSM_REGION_PRIVATE: the helper places it
 * (optimal tiling). A GUEST/WINDOW region: linear over the region's buffer
 * at offset with linear_stride. A SURFACE region: the surface's texture,
 * offset 0. Its resource id comes back in the value slot at id. */
struct kosm_create_texture {
   uint32_t hdr;
   uint32_t id;
   uint32_t serial;
   struct kosm_ref memory;
   uint32_t width, height, depth, layers;
   uint16_t pixel_format;     /* MTLPixelFormat */
   uint8_t type;              /* mtl_texture_type */
   uint8_t samples;
   uint8_t levels;
   uint8_t flags;             /* KOSM_TEXTURE_* */
   uint16_t pad;
   uint32_t usage;            /* mtl_texture_usage */
   uint32_t linear_stride;    /* bytes a row, LINEAR only */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_texture) == 52, "create texture");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_texture, width) == 20, "ct");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_texture, pixel_format) == 36, "ct");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_texture, usage) == 44, "ct");

/* kosm_create_view.flags */
#define KOSM_VIEW_SWIZZLE (1u << 0)

/* KOSM_OP_CREATE_VIEW: mtl_new_texture_view_with. Resource id comes back in
 * the value slot at id. */
struct kosm_create_view {
   uint32_t hdr;
   uint32_t id;
   uint32_t serial;
   uint32_t texture;          /* parent id */
   uint32_t view_type;        /* VkImageViewType */
   uint16_t pixel_format;     /* MTLPixelFormat */
   uint8_t samples;
   uint8_t flags;             /* KOSM_VIEW_* */
   uint8_t base_level;
   uint8_t num_levels;
   uint16_t base_layer;
   uint16_t num_layers;
   uint8_t swizzle[4];        /* pipe_swizzle r, g, b, a */
   uint16_t pad;
   float min_lod_clamp;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_view) == 40, "create view");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_view, swizzle) == 30, "cv");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_view, min_lod_clamp) == 36, "cv");

/* KOSM_OP_CREATE_SAMPLER: the whole sampler descriptor. Resource id comes
 * back in the value slot at id. */
struct kosm_create_sampler {
   uint32_t hdr;
   uint32_t id;
   uint32_t serial;
   uint8_t normalized;
   uint8_t address[3];        /* mtl_sampler_address_mode u, v, w */
   uint8_t border;            /* mtl_sampler_border_color */
   uint8_t min_filter, mag_filter, mip_filter;
   uint8_t compare;           /* mtl_compare_function, 0xff none */
   uint8_t reduction;         /* mtl_sampler_reduction_mode */
   uint8_t max_anisotropy;
   uint8_t pad;
   float lod_min, lod_max, lod_bias;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_sampler) == 36, "create sampler");

/* kosm_create_library: arg */
#define KOSM_LIBRARY_METALLIB 0u /* mtl_new_library_with_data: AIR in a metallib */
#define KOSM_LIBRARY_MSL     1u /* mtl_new_library: MSL text */

/* KOSM_OP_CREATE_LIBRARY, arg = KOSM_LIBRARY_*. The bytes lie in a guest region
 * (a blob), not in the ring; the guest may reuse them once consumed passes
 * this record. */
struct kosm_create_library {
   uint32_t hdr;
   uint32_t id;
   struct kosm_ref blob;
   uint32_t size;
   uint32_t msl_version;      /* mtl_language_version, MSL only */
   uint8_t math_mode;         /* MSL only */
   uint8_t math_fp_functions; /* MSL only */
   uint16_t pad;
   uint32_t hash_lo, hash_hi; /* of the bytes: the helper's cache key */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_library) == 36, "create library");

/* KOSM_OP_CREATE_FUNCTION: an entry point; the name follows, NUL-terminated,
 * padded to a word, at most 128 bytes. */
struct kosm_create_function {
   uint32_t hdr;
   uint32_t id;
   uint32_t library;
   uint32_t name_bytes;       /* with the NUL */
   /* char name[] */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_function) == 16, "create function");

/* one colour attachment of a render pipeline */
struct kosm_blend {
   uint8_t enabled;
   uint8_t src_rgb, dst_rgb, op_rgb;     /* MTLBlendFactor / MTLBlendOperation */
   uint8_t src_alpha, dst_alpha, op_alpha;
   uint8_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_blend) == 8, "blend");

/* KOSM_FEATURE_LOGIC_OP: common render and mesh pipeline arg bits.
 * The four-bit D3D logic op applies to all attachments, after conversion
 * to the target format. Logic and arithmetic blending are exclusive. */
#define KOSM_PL_WRITE_MASK   (1u << 0)
#define KOSM_PL_ALPHA_TO_COVERAGE (1u << 3)
#define KOSM_PL_LOGIC_ENABLE (1u << 4)
#define KOSM_PL_LOGIC_SHIFT  5u
#define KOSM_PL_LOGIC_MASK   (15u << KOSM_PL_LOGIC_SHIFT)
/* KOSM_FEATURE_MULTI_DRAW, render pipelines only: S_MULTI_DRAW may use it. */
#define KOSM_PL_MULTI_DRAW   (1u << 9)

/* KOSM_OP_CREATE_RENDER_PIPELINE: the whole render pipeline descriptor. The
 * helper builds it asynchronously; the id is usable at once. */
struct kosm_create_render_pipeline {
   uint32_t hdr;
   uint32_t id;
   uint32_t vertex;           /* function ids, 0 none */
   uint32_t fragment;
   uint8_t topology_class;    /* mtl_primitive_topology_class */
   uint8_t raster_samples;
   uint8_t rasterization;     /* 0 off */
   uint8_t max_amplification;
   uint16_t depth_format;     /* MTLPixelFormat, 0 none */
   uint16_t stencil_format;
   uint16_t color_format[KOSM_MAX_COLOR];
   struct kosm_blend blend[KOSM_MAX_COLOR];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_render_pipeline) == 104, "crp");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_render_pipeline, blend) == 40, "crp");

/* KOSM_OP_CREATE_COMPUTE_PIPELINE: built asynchronously too. */
struct kosm_create_compute_pipeline {
   uint32_t hdr;
   uint32_t id;
   uint32_t function;
   uint32_t max_threads;      /* max total threads per threadgroup */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_compute_pipeline) == 16, "ccp");

struct kosm_stencil_face {
   uint8_t fail, depth_fail, pass; /* VkStencilOp */
   uint8_t compare;                /* VkCompareOp */
   uint8_t read_mask, write_mask;
   uint8_t pad[2];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_stencil_face) == 8, "stencil face");

/* KOSM_OP_CREATE_DEPTH_STENCIL, arg bit 0 front stencil set, bit 1 back */
struct kosm_create_depth_stencil {
   uint32_t hdr;
   uint32_t id;
   uint8_t depth_compare;     /* VkCompareOp */
   uint8_t depth_write;
   uint8_t pad[2];
   struct kosm_stencil_face front, back;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_depth_stencil) == 28, "cds");

/* KOSM_OP_CREATE_ARGUMENT_TABLE */
struct kosm_create_argument_table {
   uint32_t hdr;
   uint32_t id;
   uint32_t max_buffers;      /* set_max_buffer_binding_count */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_argument_table) == 12, "cat");

/* KOSM_OP_CREATE_SYNC, arg = KOSM_SYNC_* */
#define KOSM_SYNC_FENCE       0u /* MTLFence, encoder level */
#define KOSM_SYNC_EVENT       1u /* MTLEvent, queue level */
#define KOSM_SYNC_SHARED_EVENT 2u /* MTLSharedEvent, mirrored in a slot */
struct kosm_create_sync {
   uint32_t hdr;
   uint32_t id;
   uint32_t slot;             /* SHARED_EVENT: event slot it mirrors into */
   uint32_t pad;
   struct kosm_u64 initial;    /* SHARED_EVENT: first value */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_sync) == 24, "create sync");

/* KOSM_OP_DESTROY, arg = count (1..250): ids follow */
struct kosm_destroy {
   uint32_t hdr;
   /* uint32_t id[count] */
};

/* kosm_commit.flags (in arg bits 8..15) */
#define KOSM_COMMIT_FEEDBACK (1u << 0) /* write a kosm_completion when done; the
                                         guest keeps at most compl_count such
                                         commits in flight (1.1) */

/* KOSM_OP_COMMIT, arg bits 0..3 queue, 4..7 count-1 (1..16 command buffers),
 * 8..15 KOSM_COMMIT_*. Each command buffer by the place of its first chunk. */
struct kosm_commit {
   uint32_t hdr;
   uint32_t pad;
   struct kosm_u64 commit_no;  /* per queue, +1 each commit, from 1 */
   /* struct kosm_ref first_chunk[count] */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_commit) == 16, "commit");

/* KOSM_OP_QUEUE_SIGNAL and KOSM_OP_QUEUE_WAIT, arg = queue. KOSM_OP_QUEUE_WAIT_GATE
 * too, with event = an event slot the guest kernel writes (a sync_file's
 * gate): the helper holds that queue's later commits until slot >= value. */
struct kosm_queue_event {
   uint32_t hdr;
   uint32_t event;            /* KOSM_SYNC_EVENT or SHARED_EVENT id */
   struct kosm_u64 value;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_queue_event) == 16, "queue event");

/* KOSM_OP_QUEUE_WAIT_CTX, arg = consumer queue (KOSM_FEATURE_QUEUE_WAIT_CTX):
 * orders the consumer queue's subsequent Metal commits after the named
 * producer context/queue reaches producer_commit_no on the host GPU without
 * a guest completion IRQ or kernel gate slot. If producer_commit_no is 0, or
 * the producer context is gone, reopened (open_serial mismatch), refused,
 * already completed through producer_commit_no, or names the same
 * (context, queue) as the consumer, the record is a no-op. */
struct kosm_queue_wait_ctx {
   uint32_t hdr;
   uint32_t producer_ctx;
   uint32_t producer_queue;
   uint32_t producer_open_serial;
   struct kosm_u64 producer_commit_no;
   uint32_t pad;              /* must be 0 */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_queue_wait_ctx) == 28, "queue wait ctx");
KOSM_STATIC_ASSERT(offsetof(struct kosm_queue_wait_ctx, producer_ctx) == 4, "qwc");
KOSM_STATIC_ASSERT(offsetof(struct kosm_queue_wait_ctx, producer_queue) == 8, "qwc");
KOSM_STATIC_ASSERT(offsetof(struct kosm_queue_wait_ctx, producer_open_serial) == 12, "qwc");
KOSM_STATIC_ASSERT(offsetof(struct kosm_queue_wait_ctx, producer_commit_no) == 16, "qwc");
KOSM_STATIC_ASSERT(offsetof(struct kosm_queue_wait_ctx, pad) == 24, "qwc");
#ifdef __cplusplus
KOSM_STATIC_ASSERT(alignof(struct kosm_queue_wait_ctx) == 4, "qwc align");
#else
KOSM_STATIC_ASSERT(_Alignof(struct kosm_queue_wait_ctx) == 4, "qwc align");
#endif

/* KOSM_OP_EVENT_SET: mtl_shared_event_set_signaled_value from the CPU */
struct kosm_event_set {
   uint32_t hdr;
   uint32_t event;
   struct kosm_u64 value;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_event_set) == 16, "event set");

/* ------------------------------------------------------------------------
 * Stream records, final (vkcube subset)
 * ------------------------------------------------------------------------ */

/* KOSM_OP_S_BEGIN: first record of a command buffer's stream. arg = the
 * stream's dialect, KOSM_STREAM_DIALECT_KK (0) (1.2). */
struct kosm_s_begin {
   uint32_t hdr;
   uint32_t pad;
};

/* KOSM_OP_S_END: last record. KOSM_OP_S_END_ENCODER: end of an encoder. Both
 * are the header alone. */

/* KOSM_OP_S_JUMP: the stream goes on at the record the jump names, in
 * another chunk or in this one. A stream takes at most
 * KOSM_MAX_STREAM_CHUNKS jumps; the helper refuses the context at the next
 * one (KOSM_ERR_STREAM), so a cycle ends. */
struct kosm_s_jump {
   uint32_t hdr;
   struct kosm_ref next;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_jump) == 12, "jump");

/* render pass attachment, inside kosm_s_render_begin */
#define KOSM_ATT_LOAD_SHIFT     0  /* 2 bits mtl_load_action */
#define KOSM_ATT_STORE_SHIFT    2  /* 3 bits mtl_store_action */
#define KOSM_ATT_CLEAR          (1u << 5) /* a clear value follows */
#define KOSM_ATT_RESOLVE        (1u << 6) /* resolve fields are valid */
struct kosm_attachment {
   uint32_t texture;          /* id */
   uint32_t resolve_texture;  /* id, 0 none */
   uint16_t slice;
   uint16_t resolve_slice;
   uint8_t level;
   uint8_t resolve_level;
   uint8_t actions;           /* KOSM_ATT_* */
   uint8_t resolve_filter;    /* depth or stencil resolve filter */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_attachment) == 16, "attachment");

/* kosm_s_render_begin: arg bits 0..7 colour mask (attachment i present),
 * bit 8 depth present, bit 9 stencil present, bit 10 visibility buffer,
 * bits 11..15 sample position count. After the fixed part come, in order:
 * the colour attachments in index order, depth, stencil (each a
 * kosm_attachment); then the clear values of those with KOSM_ATT_CLEAR in the
 * same order (colour: 4 x 32-bit raw, as VkClearColorValue; depth: float;
 * stencil: uint32); then the sample positions (2 floats each). */
struct kosm_s_render_begin {
   uint32_t hdr;
   uint16_t width, height;    /* render target size */
   uint16_t layers;           /* render target array length */
   uint8_t samples;           /* default raster sample count */
   uint8_t pad;
   struct kosm_ref visibility; /* visibility result buffer, if arg bit 10 */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_render_begin) == 20, "render begin");

/* KOSM_OP_S_COMPUTE_BEGIN: the header alone (compute encoder, also copies) */

/* KOSM_OP_S_BARRIER, arg = KOSM_BARRIER_* */
#define KOSM_BARRIER_STAGES        0u /* mtl_barrier_after_stages */
#define KOSM_BARRIER_ENCODER_STAGES 1u /* mtl_barrier_after_encoder_stages */
#define KOSM_BARRIER_QUEUE_STAGES  2u /* mtl_barrier_after_queue_stages */
struct kosm_s_barrier {
   uint32_t hdr;
   uint32_t after;            /* mtl_stages */
   uint32_t before;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_barrier) == 12, "barrier");

/* KOSM_OP_S_ADDR, arg = binding: mtl_set_address on a table. It also makes
 * the table the stream's current table for KOSM_OP_S_ADDR_DELTA. */
struct kosm_s_addr {
   uint32_t hdr;
   uint32_t table;
   struct kosm_u64 address;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_addr) == 16, "addr");

/* KOSM_OP_S_ADDR_DELTA, header alone: arg bits 14..15 binding, bits 0..13 the
 * step in 16-byte units from that binding's last address on the current
 * table (address = last + 16 * step). The root table's per-draw rebind. */
#define KOSM_ADDR_DELTA_ARG(binding, step) \
   ((uint32_t)((binding) << 14) | (uint32_t)(step))
#define KOSM_ADDR_DELTA_MAX_STEP 0x3fffu

/* KOSM_OP_S_RENDER_TABLE, arg = mtl_render_stages; KOSM_OP_S_COMPUTE_TABLE */
struct kosm_s_table {
   uint32_t hdr;
   uint32_t table;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_table) == 8, "table");

/* KOSM_OP_S_RENDER_PIPELINE, KOSM_OP_S_DEPTH_STENCIL,
 * KOSM_OP_S_COMPUTE_PIPELINE: one word with the id in arg when the id is
 * below 0x10000, else two words with the id in the second. */
struct kosm_s_object {
   uint32_t hdr;
   uint32_t id;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_object) == 8, "object");

/* KOSM_OP_S_RASTER, header alone: arg bits 0..1 mtl_cull_mode, bit 2
 * mtl_winding, bit 3 mtl_depth_clip_mode. */
#define KOSM_RASTER_ARG(cull, winding, clip) \
   ((uint32_t)(cull) | ((uint32_t)(winding) << 2) | ((uint32_t)(clip) << 3))

/* KOSM_OP_S_STENCIL_REF: header alone with arg = front | back << 8 when both
 * fit in 8 bits, else this form with arg 0. */
struct kosm_s_stencil_ref {
   uint32_t hdr;
   uint32_t front, back;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_stencil_ref) == 12, "stencil ref");

/* KOSM_OP_S_DEPTH_BIAS */
struct kosm_s_depth_bias {
   uint32_t hdr;
   float bias, slope_scale, clamp;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_depth_bias) == 16, "depth bias");

/* KOSM_OP_S_VIEWPORTS, arg = count (1..16); count of these follow */
struct kosm_viewport {
   float x, y, width, height, znear, zfar;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_viewport) == 24, "viewport");

/* KOSM_OP_S_SCISSORS, arg = count (1..16); count of these follow */
struct kosm_scissor {
   uint32_t x, y, width, height;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_scissor) == 16, "scissor");

/* KOSM_OP_S_AMPLIFICATION, arg = count (0..8): layer ids follow, uint32 each */

/* KOSM_OP_S_STORE_ACTION, header alone: arg bits 0..1 which (0 colour, 1
 * depth, 2 stencil), bits 2..4 colour index, bits 5..7 mtl_store_action. */
#define KOSM_STORE_ARG(which, index, action) \
   ((uint32_t)(which) | ((uint32_t)(index) << 2) | ((uint32_t)(action) << 5))

/* Draws. arg bits 0..2 mtl_primitive_type; indexed: bit 3 mtl_index_type,
 * bits 4..5 the index base slot (KOSM_OP_S_INDEX_BASE). */
#define KOSM_DRAW_ARG(prim, index_type, slot) \
   ((uint32_t)(prim) | ((uint32_t)(index_type) << 3) | ((uint32_t)(slot) << 4))

/* KOSM_OP_S_DRAW: mtl_draw_primitives */
struct kosm_s_draw {
   uint32_t hdr;
   uint32_t vertex_start, vertex_count;
   uint32_t instance_count, base_instance;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_draw) == 20, "draw");

/* KOSM_OP_S_DRAW_SHORT: one instance, base instance 0 */
struct kosm_s_draw_short {
   uint32_t hdr;
   uint32_t vertex_start, vertex_count;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_draw_short) == 12, "draw short");

/* KOSM_OP_S_DRAW_INDEXED: mtl_draw_indexed_primitives, everything given */
struct kosm_s_draw_indexed {
   uint32_t hdr;
   uint32_t index_count;
   uint32_t instance_count;
   int32_t base_vertex;
   uint32_t base_instance;
   struct kosm_u64 index_address;
   struct kosm_u64 index_length;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_draw_indexed) == 36, "draw indexed");

/* KOSM_OP_S_INDEX_BASE, arg = slot (0..3): an index buffer's address and
 * length that short indexed draws name by slot. */
struct kosm_s_index_base {
   uint32_t hdr;
   struct kosm_u64 address;
   struct kosm_u64 length;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_index_base) == 20, "index base");

/* KOSM_OP_S_DRAW_INDEXED_SHORT: one instance, base instance 0; index
 * address = slot's address + first_byte, index length = slot's length -
 * first_byte. */
struct kosm_s_draw_indexed_short {
   uint32_t hdr;
   uint32_t index_count;
   uint32_t first_byte;
   int32_t base_vertex;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_draw_indexed_short) == 16, "dis");

/* KOSM_OP_S_DISPATCH: mtl_dispatch_threads */
struct kosm_s_dispatch {
   uint32_t hdr;
   uint32_t grid[3];
   uint16_t local[3];
   uint16_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_dispatch) == 24, "dispatch");

/* KOSM_OP_S_COPY_BUFFER: mtl_copy_from_buffer_to_buffer */
struct kosm_s_copy_buffer {
   uint32_t hdr;
   struct kosm_ref src;
   struct kosm_ref dst;
   uint32_t size;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_copy_buffer) == 24, "copy buffer");

/* KOSM_OP_S_COPY_BUFFER_TEXTURE (mtl_copy_from_buffer_to_texture) and
 * KOSM_OP_S_COPY_TEXTURE_BUFFER (mtl_copy_from_texture_to_buffer, final in
 * 1.2), the same form: struct mtl_buffer_image_copy; arg = mtl_blit_options. */
struct kosm_s_copy_buffer_texture {
   uint32_t hdr;
   struct kosm_ref buffer;
   uint32_t stride;           /* bytes a row */
   uint32_t image_2d_bytes;   /* bytes a 2D image */
   uint32_t texture;
   uint16_t slice;
   uint16_t level;
   uint32_t origin[3];
   uint32_t size[3];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_copy_buffer_texture) == 52, "cbt");

/* ------------------------------------------------------------------------
 * Stream records, final in 1.3 (what the CTS's draw, query and copy
 * groups need). A GPU address in them (indirect arguments) must lie inside
 * one of the context's GUEST or WINDOW regions with room for the arguments
 * (the helper checks it, unlike draw and index addresses).
 * ------------------------------------------------------------------------ */

/* KOSM_OP_S_DRAW_INDIRECT (mtl_draw_primitives_indirect), arg =
 * mtl_primitive_type; KOSM_OP_S_DISPATCH_THREADS_INDIRECT
 * (mtl_dispatch_threads_with_indirect_buffer), arg 0. indirect: 4-byte
 * aligned; 16 bytes of MTLDrawPrimitivesIndirectArguments, or 12 of the
 * grid. */
struct kosm_s_indirect {
   uint32_t hdr;
   struct kosm_u64 indirect;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_indirect) == 12, "indirect");

/* KOSM_OP_S_DRAW_INDEXED_INDIRECT (mtl_draw_indexed_primitives_indirect):
 * arg as KOSM_DRAW_ARG(prim, index_type, 0); 20 bytes of
 * MTLDrawIndexedPrimitivesIndirectArguments at indirect. */
struct kosm_s_draw_indexed_indirect {
   uint32_t hdr;
   struct kosm_u64 index_address;
   struct kosm_u64 index_length;
   struct kosm_u64 indirect;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_draw_indexed_indirect) == 28, "dii");

/* KOSM_OP_S_DISPATCH_INDIRECT (mtl_dispatch_threadgroups_with_indirect_buffer),
 * arg 0: 12 bytes of threadgroup counts at indirect. */
struct kosm_s_dispatch_indirect {
   uint32_t hdr;
   struct kosm_u64 indirect;
   uint16_t local[3];
   uint16_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_dispatch_indirect) == 20, "dispatch indirect");

/* KOSM_OP_S_VISIBILITY_MODE (mtl_set_visibility_result_mode), arg =
 * mtl_visibility_result_mode (0 disabled, 1 boolean, 2 counting). result is
 * where the mode's 8-byte result goes: inside the pass's visibility region
 * (S_RENDER_BEGIN arg bit 10), 8-byte aligned; {0, 0} with mode 0. The
 * helper sets the pass's visibility buffer to that whole region. */
struct kosm_s_visibility_mode {
   uint32_t hdr;
   struct kosm_ref result;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_visibility_mode) == 12, "visibility mode");

/* KOSM_OP_S_DEPTH_BOUNDS (mtl_set_depth_test_bounds), arg 0: 0 <= min <= max
 * <= 1 (Metal's rule; 0 and 1 turn the test off). */
struct kosm_s_depth_bounds {
   uint32_t hdr;
   float min, max;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_depth_bounds) == 12, "depth bounds");

/* KOSM_OP_S_COPY_TEXTURE (mtl_copy_from_texture_to_texture), arg 0: one
 * region of one slice. The helper takes the same pixel format size class
 * and one sample only (no copies of multisampled textures), the region
 * inside both levels, block aligned for compressed formats. */
struct kosm_s_copy_texture {
   uint32_t hdr;
   uint32_t src, dst;         /* texture ids */
   uint16_t src_slice, src_level;
   uint16_t dst_slice, dst_level;
   uint32_t src_origin[3];
   uint32_t size[3];
   uint32_t dst_origin[3];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_copy_texture) == 56, "copy texture");

/* ------------------------------------------------------------------------
 * Protocol 1.4 additions: heaps, private/placed buffers, encoder fences,
 * threadgroup memory, textures on argument tables, fills, mipmaps,
 * blend color, threadgroup dispatches, triangle fill mode.
 * ------------------------------------------------------------------------ */

/* KOSM_OP_CREATE_HEAP: placement MTLHeap on the host (0x80), arg 0. With
 * kind KOSM_HEAP_RANGE (1.6) it is no MTLHeap but a range of the helper's
 * own addresses with no bytes behind it yet: size a multiple of
 * KOSM_HOST_PAGE, storage_mode 0. Only CREATE_BUFFER names such a heap. */
#define KOSM_HEAP_PLACEMENT 0u
#define KOSM_HEAP_RANGE     1u
#define KOSM_HEAP_SPARSE_BACKING 2u /* private placement, KOSM_SPARSE_PAGE bytes/page */
struct kosm_create_heap {
   uint32_t hdr;
   uint32_t id;
   struct kosm_u64 size;
   uint8_t storage_mode;      /* 0 Shared, 2 Private */
   uint8_t kind;              /* KOSM_HEAP_*; 0 before 1.6 */
   uint8_t pad[2];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_heap) == 20, "create heap");

/* KOSM_OP_CREATE_BUFFER: host MTLBuffer standalone or placed in KH_HEAP (0x81),
 * arg 0. GPU address is returned in values[id]. Over a heap of kind
 * KOSM_HEAP_RANGE (1.6) it is a buffer over the range's pages from offset
 * on, both multiples of KOSM_HOST_PAGE: buffers over the same pages share
 * their bytes, and the Mac holds bytes only for pages a buffer lies over. */
struct kosm_create_buffer {
   uint32_t hdr;
   uint32_t id;
   uint32_t serial;
   uint32_t heap_id;          /* 0 standalone private, else KH_HEAP id */
   struct kosm_u64 offset;
   struct kosm_u64 size;
   uint32_t options;          /* MTLResourceOptions (untracked forced) */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_buffer) == 36, "create buffer");

/* Optional KOSM_FEATURE_SPARSE_BUFFER_BIND. CREATE_BUFFER arg 1 creates
 * an unmapped, whole-page buffer associated with one sparse backing heap.
 * A mapping is one queue commit with one inline range instead of streams.
 * The queue number, commit number and feedback bit have their usual meaning. */
#define KOSM_BUFFER_SPARSE 1u
#define KOSM_COMMIT_SPARSE_BUFFER (1u << 1)
#define KOSM_SPARSE_PAGE 16384u
#define KOSM_SPARSE_UNMAP UINT32_MAX
struct kosm_sparse_buffer_range {
   uint32_t buffer, first_page, page_count, heap_page;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_sparse_buffer_range) == 16, "sparse buffer range");

/* KOSM_OP_S_FENCE_UPDATE (0x47), KOSM_OP_S_FENCE_WAIT (0x48), arg 0 */
struct kosm_s_fence {
   uint32_t hdr;
   uint32_t fence;            /* KH_FENCE id */
   uint32_t stages;           /* MTLStages */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_fence) == 12, "s fence");

/* KOSM_OP_S_THREADGROUP_MEMORY (0x74), arg = index (0..31) */
struct kosm_s_tg_mem {
   uint32_t hdr;
   uint32_t length;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_tg_mem) == 8, "s tg mem");

/* KOSM_OP_S_TEXTURE (0x82), arg = binding index (0..max_textures-1) */
struct kosm_s_texture {
   uint32_t hdr;
   uint32_t table;            /* KH_ARG_TABLE id */
   uint32_t texture;          /* KH_TEXTURE id */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_texture) == 12, "s texture");

/* KOSM_OP_S_FILL_BUFFER (0x83), arg = byte value (0..255) */
struct kosm_s_fill_buffer {
   uint32_t hdr;
   struct kosm_ref dst;       /* region or KOSM_REF_BUFFER_BIT | buffer id */
   uint32_t length;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_fill_buffer) == 16, "s fill buffer");

/* KOSM_OP_S_BLEND_COLOR (0x85), arg 0 */
struct kosm_s_blend_color {
   uint32_t hdr;
   float r, g, b, a;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_blend_color) == 20, "s blend color");

/* KOSM_OP_S_GENERATE_MIPMAPS (0x84): struct kosm_s_object (id = KH_TEXTURE), arg 0.
 * KOSM_OP_S_DISPATCH_GROUPS (0x86): struct kosm_s_dispatch (grid = threadgroups), arg 0.
 * KOSM_OP_S_FILL_MODE (0x87): 1-word header, arg = 0 Fill | 1 Lines. */

/* ------------------------------------------------------------------------
 * Protocol 1.10 additions: mesh/object render pipelines & draws, counter heaps
 * and hardware GPU timestamps.
 * ------------------------------------------------------------------------ */

/* arg = buffer binding; scene must be a built TLAS. */
struct kosm_s_bind_as {
   uint32_t hdr, table, scene;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_bind_as) == 12, "bind as");

/* QUERY and BUILD arg = shape. CREATE arg = 0. The value in token_slot
 * identifies this allocation in prepared instances, even across ID reuse.
 * The object ID slot holds its Metal resource ID for shader descriptors. */
#define KOSM_AS_TRIANGLES 0u
#define KOSM_AS_INSTANCES 1u
#define KOSM_AS_BOXES 2u
#define KOSM_AS_MAX_COUNT 65535u
#define KOSM_AS_INACTIVE UINT64_MAX
struct kosm_query_geometry_sizes {
   uint32_t hdr, slot, serial, count;
};
struct kosm_create_as_storage {
   uint32_t hdr, id, serial, bytes, token_slot;
};
struct kosm_s_build_geometry {
   uint32_t hdr, id, count, opaque;
   struct kosm_u64 input, scratch;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_query_geometry_sizes) == 16, "query geometry sizes");
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_as_storage) == 20, "AS storage");
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_build_geometry) == 32, "build geometry");

static inline uint32_t
kosm_as_stride(uint32_t shape)
{
   return shape == KOSM_AS_INSTANCES ? 72 : shape == KOSM_AS_BOXES ? 24 : 36;
}

/* KOSM_OP_CREATE_COUNTER_HEAP (0x0b), arg = 0 (MTL4CounterHeapTypeTimestamp) */
struct kosm_create_counter_heap {
   uint32_t hdr;
   uint32_t id;
   uint32_t count;            /* entries (1..65536) */
   uint32_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_counter_heap) == 16, "create counter heap");

/* KOSM_OP_S_RENDER_TIMESTAMP (0x64): arg bits 0..4 MTLRenderStages, bit 8 granularity.
 * KOSM_OP_S_COMPUTE_TIMESTAMP (0x79): arg bit 8 granularity (0 relaxed, 1 precise).
 * KOSM_OP_S_CB_TIMESTAMP (0x8b): arg 0. */
struct kosm_s_timestamp {
   uint32_t hdr;
   uint32_t heap;             /* KH_COUNTER_HEAP id */
   uint32_t index;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_timestamp) == 12, "s timestamp");

/* KOSM_OP_S_RESOLVE_COUNTERS (0x49): command-buffer level (s->enc == NULL), arg 0 */
struct kosm_s_resolve_counters {
   uint32_t hdr;
   uint32_t heap;             /* KH_COUNTER_HEAP id */
   uint32_t start;
   uint32_t count;
   struct kosm_u64 dst_address;
   struct kosm_u64 dst_length;
   uint32_t wait_fence;       /* KH_FENCE id, 0 none */
   uint32_t update_fence;     /* KH_FENCE id, 0 none */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_resolve_counters) == 40, "s resolve counters");

/* KOSM_OP_CREATE_MESH_PIPELINE (0x88): built asynchronously like render pipelines.
 * arg bit 0: use blend[i].pad & 0xf as write_mask; bit 1: object_tg_mult;
 * bit 2: mesh_tg_mult; bit 3: alpha_to_coverage.
 * Bits 4..8 use the common KOSM_PL_LOGIC_* encoding above. */
struct kosm_create_mesh_pipeline {
   uint32_t hdr;
   uint32_t id;
   uint32_t object_fn;        /* KH_FUNCTION id (Object), 0 none */
   uint32_t mesh_fn;          /* KH_FUNCTION id (Mesh) */
   uint32_t fragment_fn;      /* KH_FUNCTION id (Fragment), 0 none */
   uint16_t payload_bytes;
   uint8_t raster_samples;
   uint8_t rasterization;     /* 0 off */
   uint8_t max_amplification;
   uint8_t logic_depth, logic_stencil; /* split Metal formats, zero without logic */
   uint8_t pad;
   uint16_t color_format[KOSM_MAX_COLOR];
   struct kosm_blend blend[KOSM_MAX_COLOR];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_create_mesh_pipeline) == 108, "cmp");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_mesh_pipeline, logic_depth) == 25, "cmp logic_depth");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_mesh_pipeline, logic_stencil) == 26, "cmp logic_stencil");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_mesh_pipeline, pad) == 27, "cmp pad");
KOSM_STATIC_ASSERT(offsetof(struct kosm_create_mesh_pipeline, color_format) == 28, "cmp color_format");

/* KOSM_OP_S_DRAW_MESH (0x89), arg 0 */
struct kosm_s_draw_mesh {
   uint32_t hdr;
   uint32_t grid[3];
   uint32_t object_tg[3];
   uint32_t mesh_tg[3];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_draw_mesh) == 40, "s draw mesh");

/* KOSM_OP_S_DRAW_MESH_INDIRECT (0x8a), arg 0 */
struct kosm_s_draw_mesh_indirect {
   uint32_t hdr;
   struct kosm_u64 indirect;  /* GPU address of MTLDispatchThreadgroupsIndirectArguments */
   uint32_t object_tg[3];
   uint32_t mesh_tg[3];
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_draw_mesh_indirect) == 36, "s draw mesh indirect");

/* A GPU-produced uint32_t in mapped storage. A range cannot nest and
 * includes one potentially empty indirect mesh batch even for count 0. */
struct kosm_s_mesh_range {
   uint32_t hdr;
   struct kosm_u64 count;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_mesh_range) == 12, "s mesh range");

/* KOSM_OP_S_MULTI_PREPARE (0x8e, KOSM_FEATURE_MULTI_DRAW), in a compute
 * encoder, arg = slot, below KOSM_MULTI_SLOTS. The GPU reads the arguments of
 * max_count draws of one kind and builds them for one S_MULTI_DRAW with that
 * slot, in a later render encoder of the same commit. Command i's arguments
 * are at args + i * stride, laid out as for S_DRAW_INDIRECT or
 * S_DRAW_INDEXED_INDIRECT. With a count address only the first
 * *count - first commands draw, at most max_count; first is what came before
 * args in the application's list when it was cut into several records. An
 * indexed draw reads no index past index_length. The encoder's pipeline is
 * unset after.
 * The arguments and the count are read in the encoder's dispatch stage: the
 * guest orders the record behind what writes them, as it would a dispatch.
 * A slot prepared again before its draw has only the new draws. */
#define KOSM_MULTI_SLOTS       1024u
#define KOSM_MULTI_COUNT_MOST  (1u << 18) /* max_count of one record */
#define KOSM_MULTI_COMMIT_MOST (1u << 20) /* max_count summed over a commit's
                                             slots waiting for their draw */
#define KOSM_MULTI_STRIDE_MOST 4096u
/* flags: KOSM_DRAW_ARG(primitive, index type, 0) and */
#define KOSM_MULTI_INDEXED     (1u << 4)
struct kosm_s_multi_prepare {
   uint32_t hdr;
   uint32_t flags;
   struct kosm_u64 args;
   struct kosm_u64 count;         /* 0: max_count commands */
   uint32_t stride;               /* bytes, a multiple of 4 */
   uint32_t max_count;
   uint32_t first;                /* 0 without a count address */
   uint32_t pad;
   struct kosm_u64 index_address; /* 0 without KOSM_MULTI_INDEXED, as the length */
   struct kosm_u64 index_length;
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_s_multi_prepare) == 56, "s multi prepare");

/* KOSM_OP_S_MULTI_DRAW (0x8f), header alone, arg = slot: the prepared draws in
 * order, with the encoder's pipeline (KOSM_PL_MULTI_DRAW), tables and state.
 * The slot is empty afterwards. */

/* KOSM_OP_VDEC_IMPORT (0x97): arg = plane (KOSM_VDEC_PLANE_Y / UV / BGRA).
 * Imports a zero-copy decoded video IOSurface plane bound in the helper as a
 * read-only KH_TEXTURE object and writes its Metal resource ID into values[id]. */
struct kosm_vdec_import {
   uint32_t hdr;
   uint32_t id;               /* KH_TEXTURE object id */
   uint32_t serial;           /* value slot serial */
   uint32_t surface_id;       /* KOSM_SURFACE_OWN | (KOSM_VDEC_SURFACE_BASE + slot) */
   uint32_t flags;            /* reserved, must be 0 */
};
KOSM_STATIC_ASSERT(sizeof(struct kosm_vdec_import) == 20, "vdec import");

#endif /* KOSM_RECORDS_H */
