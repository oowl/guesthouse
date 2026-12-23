// SPDX-License-Identifier: MIT
//
// Kosmodrom backend for winemetal.dll: every process, DWM included, draws
// through a Kosmodrom context of its own.

#ifndef WM_KOSM_H
#define WM_KOSM_H

#include <stdbool.h>
#include <stdint.h>
#include <windows.h>

#include "winemetal.h"
#include "kosm_protocol.h"

// Metal 4 stage and render-stage masks matching kosmICKrisp's mtl_types.h.
#define KOSM_MTL_STAGE_VERTEX      (1u << 0)
#define KOSM_MTL_STAGE_FRAGMENT    (1u << 1)
#define KOSM_MTL_STAGE_OBJECT      (1u << 3)
#define KOSM_MTL_STAGE_MESH        (1u << 4)
#define KOSM_MTL_STAGE_DISPATCH    (1u << 27)
#define KOSM_MTL_STAGE_BLIT        (1u << 28)
#define KOSM_MTL_STAGE_ALL         0x7c00001fu

#define KOSM_MTL_RENDER_VERTEX     (1u << 0)
#define KOSM_MTL_RENDER_FRAGMENT   (1u << 1)
#define KOSM_MTL_RENDER_OBJECT     (1u << 3)
#define KOSM_MTL_RENDER_MESH       (1u << 4)

#define KOSM_ARG_MAX_BUFFERS       31u
#define KOSM_ARG_MAX_TEXTURES      128u

enum wm_kosm_subkind {
	WK_NONE = 0,
	WK_HEAP,
	WK_BUFFER,
	WK_TEXTURE,
	WK_SAMPLER,
	WK_DEPTH_STENCIL,
	WK_LIBRARY,
	WK_FUNCTION,
	WK_RENDER_PIPELINE,
	WK_COMPUTE_PIPELINE,
	WK_EVENT,
	WK_FENCE,
	WK_COUNTER_HEAP,
};

struct wm_kosm_slab;

struct wm_kosm_obj {
	enum wm_kosm_subkind subkind;
	uint32_t id;			// Kosmodrom object id (0 if view alias or placeholder)
	bool owns_id;			// emit KOSM_OP_DESTROY on last release

	// Heaps
	bool is_private;
	bool placed_views;		// heap or buffer participating in placed view reuse
	uint32_t region_id;
	uint32_t region_serial;
	uint64_t size;
	uint64_t gpu_address;
	uint64_t heap_shift;		// base offset inside host heap for 64K/4M alignment
	void *cpu_va;

	// Buffers (private via CREATE_BUFFER, or shared subrange in slab / dedicated region)
	struct wm_kosm_slab *slab;
	union {
		uint32_t slab_offset;
		uint32_t placed_offset;
	};
	uint32_t slab_alloc_size;
	bool fresh;
	bool own_region;		// dedicated guest region freed on destroy
	obj_handle_t over;		// held heap / parent texture / parent buffer

	// Textures & views
	struct WMTTextureInfo tex_info;
	uint64_t resource_id;
	uint32_t tex_levels;		// device mip levels (all levels on Kosmodrom)
	bool is_view;
	bool is_surface;
	ULONG surf_handle;		// the driver's handle of its surface (released on destroy)

	// Libraries, functions, pipelines
	bool placeholder;
	bool blending;
	bool persistent_compute;
	bool multi_draw;	// a render pipeline S_MULTI_DRAW may use
	bool pixel_order;	// a fragment function whose ordered views run once a pixel
	uint64_t lib_hash;
	char placeholder_name[48];
	uint32_t helper_lib_id;		// cached library id for placeholder library? (unused here)

	// Events
	uint32_t event_slot;
	uint64_t event_value;
};

struct wm_kosm_cb;
struct wm_kosm_enc;

// Initialization and context helpers (under winemetal's global lock where noted).
bool wm_kosm_try_open(void);
uint64_t wm_kosm_working_set(void);
uint64_t wm_kosm_allocated_bytes(void);
uint64_t wm_kosm_completed(void);
uint64_t wm_kosm_last_commit(void);
uint64_t wm_kosm_next_commit_no(void);
uint64_t wm_kosm_destroy_commit_no(void);
void wm_kosm_uncommitted_inc(void);
void wm_kosm_uncommitted_dec(void);
uint32_t wm_kosm_vs_table(void);
uint32_t wm_kosm_fs_table(void);
uint32_t wm_kosm_cs_table(void);
uint32_t wm_kosm_os_table(void);
uint32_t wm_kosm_ms_table(void);
uint32_t wm_kosm_resolve_fence(void);
// The device page, once this process has its context; NULL before.
const struct kosm_device_page *wm_kosm_device_page(void);
uint32_t wm_kosm_version(void);
bool wm_kosm_has_logic_op(void);
bool wm_kosm_has_mesh(void);
uint32_t wm_kosm_multi_draw(void);
bool wm_kosm_has_timestamps(void);
uint64_t wm_kosm_timestamp_frequency(void);
bool wm_kosm_clock_calibration(uint64_t *gpu_ts, uint64_t *cpu_qpc);

void wm_kosm_ids_init(uint32_t value_slots);
uint32_t wm_kosm_alloc_id(bool need_value_slot);
void wm_kosm_free_id(uint32_t id);
uint32_t wm_kosm_next_serial(void);
uint32_t wm_kosm_alloc_event_slot(void);

bool wm_kosm_ring_write(const void *rec, uint32_t bytes);
void wm_kosm_publish(void);
bool wm_kosm_wait_value(uint32_t id, uint32_t serial, uint64_t *val_out, uint32_t *status_out);
bool wm_kosm_wait_queue(uint64_t commit_no, uint64_t timeout_ns);
bool wm_kosm_wait_event(uint32_t slot, uint64_t value, uint64_t timeout_ms);
bool wm_kosm_bind_event(uint32_t slot, uint64_t value, HANDLE win32_event);
uint64_t wm_kosm_read_event(uint32_t slot);
bool wm_kosm_has_error(char *why, size_t size);

// Guest region and slab allocation helpers.
bool wm_kosm_region_alloc_guest(uint64_t size, bool wc, bool streams,
				uint32_t *region_out, uint32_t *serial_out,
				uint64_t *gpu_base_out, void **va_out);
bool wm_kosm_region_import_surface(ULONG64 token, uint32_t pixel_format,
				   uint32_t *region_out, uint32_t *serial_out,
				   uint32_t *w_out, uint32_t *h_out, uint32_t *pitch_out);
void wm_kosm_region_free_deferred(uint32_t region, uint32_t serial, uint64_t after_commit);

bool wm_kosm_shared_alloc(uint64_t size, uint64_t align, bool gpu64k,
			  struct wm_kosm_slab **slab_out, uint32_t *region_out,
			  uint32_t *offset_out, uint32_t *alloc_size_out,
			  uint64_t *gpu_out, void **va_out);
void wm_kosm_shared_free_deferred(struct wm_kosm_slab *slab, uint32_t offset, uint32_t alloc_size,
				  uint64_t after_commit);

bool wm_kosm_stream_chunk_alloc(uint32_t *region_out, uint32_t *offset_out, uint32_t *cap_out,
				void **va_out);
void wm_kosm_stream_chunk_retire(uint32_t region, uint32_t offset, uint32_t cap,
				 uint64_t after_commit);

bool wm_kosm_inline_alloc(uint32_t size, uint32_t *region_out, uint32_t *offset_out,
			  void **va_out, uint64_t commit_hint, struct wm_kosm_slab **slab_out,
			  uint32_t *alloc_len_out);
void wm_kosm_inline_retire(struct wm_kosm_slab *slab, uint32_t offset, uint32_t alloc_len,
			   uint64_t after_commit);

bool wm_kosm_stage_blob(const void *bytes, uint32_t size, uint32_t *region_out, uint32_t *offset_out);
void wm_kosm_defer_id_destroy(uint32_t id, uint64_t after_commit);
void wm_kosm_reap(void);

// Object destruction hook (wm_objects.c) and shared resource helpers.
obj_handle_t wm_kosm_destroy_object(obj_handle_t h);
uint32_t wm_kosm_bpp(uint32_t fmt);
uint32_t wm_kosm_bc_bytes(uint32_t fmt);
void wm_kosm_priv_free_deferred(uint32_t heap_id, uint32_t offset, uint32_t len, uint64_t after_commit);
bool wm_kosm_placed_return(const struct wm_kosm_obj *k, uint64_t after);
void wm_kosm_placed_flush(uint32_t heap_id);
uint32_t wm_kosm_placed_reclaim(void);

// Resource / state / shader / sync API handlers (wm_kosm_res.c).
struct WMTSizeAndAlign wm_kosm_heap_buf_size_align(uint64_t length, enum WMTResourceOptions options);
struct WMTSizeAndAlign wm_kosm_heap_tex_size_align(struct WMTTextureInfo *info);
obj_handle_t wm_kosm_new_heap(const struct WMTHeapInfo *info);
obj_handle_t wm_kosm_heap_new_buffer(obj_handle_t heap_h, struct WMTBufferInfo *info, uint64_t offset);
obj_handle_t wm_kosm_heap_new_texture(obj_handle_t heap_h, struct WMTTextureInfo *info, uint64_t offset);
obj_handle_t wm_kosm_new_buffer(struct WMTBufferInfo *info, bool visibility_next);
void wm_kosm_buffer_did_modify(obj_handle_t buffer);
void wm_kosm_buffer_update_contents(obj_handle_t buffer, uint64_t offset,
				    struct WMTConstMemoryPointer data, uint64_t length);
obj_handle_t wm_kosm_new_texture(struct WMTTextureInfo *info);
obj_handle_t wm_kosm_buffer_new_texture(obj_handle_t buffer, struct WMTTextureInfo *info,
					uint64_t offset, uint64_t bytes_per_row);
obj_handle_t wm_kosm_new_texture_view(obj_handle_t texture, enum WMTPixelFormat format,
				      enum WMTTextureType texture_type, uint16_t level_start,
				      uint16_t level_count, uint16_t slice_start, uint16_t slice_count,
				      struct WMTTextureSwizzleChannels swizzle,
				      uint64_t *out_gpu_resource_id);
void wm_kosm_texture_cpu_copy(obj_handle_t tex_h, struct WMTOrigin origin, struct WMTSize size,
			      uint64_t level, uint64_t slice, struct WMTMemoryPointer data,
			      uint64_t bytes_per_row, uint64_t bytes_per_image, bool to_texture);
obj_handle_t wm_kosm_new_sampler(struct WMTSamplerInfo *info);
obj_handle_t wm_kosm_new_depth_stencil(const struct WMTDepthStencilInfo *info);
obj_handle_t wm_kosm_new_library(obj_handle_t data, obj_handle_t *err_out);
obj_handle_t wm_kosm_new_function(obj_handle_t library, const char *name);
obj_handle_t wm_kosm_new_compute_pipeline(const struct WMTComputePipelineInfo *info, obj_handle_t *err_out);
obj_handle_t wm_kosm_new_render_pipeline(const struct WMTRenderPipelineInfo *info, obj_handle_t *err_out);
obj_handle_t wm_kosm_new_mesh_render_pipeline(const struct WMTMeshRenderPipelineInfo *info, obj_handle_t *err_out);
obj_handle_t wm_kosm_new_counter_heap(uint32_t count);
obj_handle_t wm_kosm_new_shared_event(void);
uint64_t wm_kosm_shared_event_value(obj_handle_t event);
void wm_kosm_shared_event_signal(obj_handle_t event, uint64_t value);
bool wm_kosm_shared_event_lookup(obj_handle_t event, uint32_t *slot_out, uint64_t *val_out);
bool wm_kosm_shared_event_wait(obj_handle_t event, uint64_t value, uint64_t timeout_ms);
void wm_kosm_shared_event_bind_win32(obj_handle_t event, void *nt_event_handle, uint64_t at_value);
obj_handle_t wm_kosm_new_fence(void);

// Command buffer & encoder API handlers (wm_kosm_enc.c).
obj_handle_t wm_kosm_new_queue(void);
obj_handle_t wm_kosm_new_command_buffer(obj_handle_t queue);
void wm_kosm_free_cb(struct wm_kosm_cb *cb);
void wm_kosm_free_enc(struct wm_kosm_enc *enc);
obj_handle_t wm_kosm_begin_render(obj_handle_t cmdbuf, struct WMTRenderPassInfo *info);
obj_handle_t wm_kosm_begin_blit(obj_handle_t cmdbuf);
obj_handle_t wm_kosm_begin_compute(obj_handle_t cmdbuf, bool concurrent);
void wm_kosm_encode_render(obj_handle_t encoder, const struct wmtcmd_base *cmd_head);
void wm_kosm_encode_blit(obj_handle_t encoder, const struct wmtcmd_base *cmd_head);
void wm_kosm_encode_compute(obj_handle_t encoder, const struct wmtcmd_base *cmd_head);
void wm_kosm_end_encoding(obj_handle_t encoder);
void wm_kosm_cb_signal_event(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value);
void wm_kosm_cb_wait_event(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value);
void wm_kosm_cb_commit(obj_handle_t cmdbuf);
void wm_kosm_cb_wait(obj_handle_t cmdbuf);
enum WMTCommandBufferStatus wm_kosm_cb_status(obj_handle_t cmdbuf);
obj_handle_t wm_kosm_cb_error(obj_handle_t cmdbuf);

#endif
