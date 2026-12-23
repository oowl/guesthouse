// SPDX-License-Identifier: MIT
//
// Internal types and stream helpers shared between wm_kosm_cb.c and wm_kosm_enc.c.

#ifndef WM_KOSM_ENC_PRIV_H
#define WM_KOSM_ENC_PRIV_H

#include "wm_internal.h"
#include "wm_kosm.h"
#include "kosm_records.h"

#define MAX_STREAM_CHUNKS_INIT   16u
#define MAX_INLINE_RECS_INIT     32u
#define MAX_SYNC_RECS_INIT       16u

struct kosm_stream_chunk {
	uint32_t region;
	uint32_t offset;
	uint32_t cap;
	uint32_t used;
	uint8_t *va;
};

struct kosm_inline_rec {
	struct wm_kosm_slab *slab;
	uint32_t offset;
	uint32_t alloc_size;
};

struct kosm_sync_rec {
	uint32_t event_id;
	uint64_t value;
};

struct wm_kosm_cb {
	struct kosm_stream_chunk *chunks;
	unsigned chunk_count;
	unsigned chunk_cap;

	struct kosm_inline_rec *inlines;
	unsigned inline_count;
	unsigned inline_cap;

	struct kosm_sync_rec *waits;
	unsigned wait_count;
	unsigned wait_cap;

	struct kosm_sync_rec *signals;
	unsigned signal_count;
	unsigned signal_cap;

	// Draws prepared and not drawn yet, by slot (S_MULTI_PREPARE)
	uint32_t *multi_waiting;
	uint32_t multi_total;

	obj_handle_t open_encoder;
	uint64_t commit_no;
	uint32_t pending_for_render;
	uint32_t pending_for_compute;
	bool has_work;
	bool has_non_empty_encoder;
	bool committed;
	bool retired;
	bool failed;
	char why[192];

	// Most submissions need only one stream chunk and one event per direction.
	struct kosm_stream_chunk first_chunk;
	struct kosm_sync_rec first_wait, first_signal;
};

struct wm_kosm_enc {
	obj_handle_t cmdbuf_h;
	struct wm_kosm_cb *cb;
	uint8_t kind;		// 0 render, 1 blit, 2 compute
	bool concurrent;
	bool ended;
	bool failed;
	uint32_t width;
	uint32_t height;
	uint32_t op_count;
	uint32_t sub_ops;
	uint32_t multi_ops;	// prepares among them, which need no order

	uint32_t rt_formats[KOSM_MAX_COLOR];
	uint64_t vs_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t fs_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t cs_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t os_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t ms_base[KOSM_ARG_MAX_BUFFERS];
	bool vs_dirty;
	bool fs_dirty;
	bool cs_dirty;
	bool os_dirty;
	bool ms_dirty;
	bool has_pipeline;
	bool multi_draw;	// the render pipeline takes S_MULTI_DRAW
	bool blending;
	bool persistent_compute;
	uint16_t local_threads[3];
	uint32_t cull_mode;
	uint32_t winding;
	uint32_t depth_clip;
	struct kosm_ref vis_base;
	bool has_vis;
};

void wm_kosm_fail_cb(struct wm_kosm_cb *cb, const char *why);
void *wm_kosm_stream_emit(struct wm_kosm_cb *cb, uint32_t bytes);

// Keep the zero fill next to the fixed-size record stores. This lets the
// compiler discard overwritten zeros while still clearing all wire padding.
// The regular emitter owns the first record, jumps and allocation failures.
static inline __attribute__((always_inline)) void *wm_kosm_stream_emit_fixed(struct wm_kosm_cb *cb, uint32_t bytes)
{
	if (cb && !cb->failed && cb->has_work && cb->chunk_count && !(bytes & 3u)) {
		struct kosm_stream_chunk *cur = &cb->chunks[cb->chunk_count - 1];

		if ((uint64_t)cur->used + bytes + sizeof(struct kosm_s_jump) <= cur->cap) {
			void *p = cur->va + cur->used;

			cur->used += bytes;
			memset(p, 0, bytes);
			return p;
		}
	}
	return wm_kosm_stream_emit(cb, bytes);
}

void wm_kosm_stream_emit_hdr(struct wm_kosm_cb *cb, uint32_t op, uint32_t arg);
void wm_kosm_stream_emit_obj(struct wm_kosm_cb *cb, uint32_t op, uint32_t id);
void wm_kosm_emit_barrier(struct wm_kosm_cb *cb, uint32_t arg, uint32_t after, uint32_t before);
bool wm_kosm_buf_info(obj_handle_t buf_h, uint64_t offset, struct kosm_ref *ref_out,
		      uint64_t *gpu_out, uint64_t *avail_out, struct wm_kosm_obj **obj_out);
bool wm_kosm_alloc_inline_bytes(struct wm_kosm_cb *cb, const void *bytes, uint64_t length,
				uint64_t *gpu_out);
bool wm_kosm_alloc_temp_ref(struct wm_kosm_cb *cb, uint32_t length, struct kosm_ref *ref_out);
void wm_kosm_emit_set_addr(struct wm_kosm_enc *e, uint32_t table, uint32_t slot, uint64_t addr);
void wm_kosm_emit_set_table(struct wm_kosm_enc *e, uint32_t op, uint32_t stages, uint32_t table);
void wm_kosm_emit_set_tex(struct wm_kosm_enc *e, uint32_t table, uint32_t idx, obj_handle_t tex_h);

#endif
