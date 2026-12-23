// SPDX-License-Identifier: MIT
//
// Kosmodrom render, blit, and compute encoder command translation for winemetal.dll (Protocol 1.4).

#include "wm_kosm_enc_priv.h"

static bool warned_patch_drop;

static void note_enc_drop(const char *msg)
{
	if (!warned_patch_drop) {
		warned_patch_drop = true;
		pvg_log("kosm: %s", msg);
	}
}

// Draws left out because their pipeline could not be made. Direct3D 11 makes
// it at the draw and has no error to return for it, so the count is in the
// user-mode driver's frame statistics (RUXNUMD_FRAME_STATS).
static volatile LONG draws_left_out;

__declspec(dllexport) unsigned WINAPI RuxnDrawsLeftOut(void)
{
	return (unsigned)draws_left_out;
}

static bool no_pipeline(const struct wm_kosm_enc *e)
{
	if (e->has_pipeline)
		return false;
	if (InterlockedIncrement(&draws_left_out) == 1)
		pvg_log("kosm: a draw is left out, its pipeline was not made");
	return true;
}

static void flush_render_tables(struct wm_kosm_enc *e)
{
	if (e->vs_dirty) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_VERTEX, wm_kosm_vs_table());
		e->vs_dirty = false;
	}
	if (e->fs_dirty) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_FRAGMENT, wm_kosm_fs_table());
		e->fs_dirty = false;
	}
	if (e->os_dirty && wm_kosm_os_table()) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_OBJECT, wm_kosm_os_table());
		e->os_dirty = false;
	}
	if (e->ms_dirty && wm_kosm_ms_table()) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_MESH, wm_kosm_ms_table());
		e->ms_dirty = false;
	}
}

enum rstage { RS_VS = 0, RS_FS = 1, RS_OS = 2, RS_MS = 3 };

static uint32_t rstage_table(enum rstage st)
{
	switch (st) {
	case RS_VS: return wm_kosm_vs_table();
	case RS_FS: return wm_kosm_fs_table();
	case RS_OS: return wm_kosm_os_table();
	case RS_MS: return wm_kosm_ms_table();
	}
	return 0;
}

static uint64_t *rstage_bases(struct wm_kosm_enc *e, enum rstage st, bool **dirty_out)
{
	switch (st) {
	case RS_VS: *dirty_out = &e->vs_dirty; return e->vs_base;
	case RS_FS: *dirty_out = &e->fs_dirty; return e->fs_base;
	case RS_OS: *dirty_out = &e->os_dirty; return e->os_base;
	case RS_MS: *dirty_out = &e->ms_dirty; return e->ms_base;
	}
	return NULL;
}

static void set_render_stage_buf(struct wm_kosm_enc *e, enum rstage st, uint32_t idx,
				 obj_handle_t buf_h, uint64_t offset)
{
	uint32_t tbl = rstage_table(st);
	bool *dirty = NULL;
	uint64_t *bases = rstage_bases(e, st, &dirty);
	uint64_t gpu = 0;

	if (!tbl || !bases || !buf_h || idx >= KOSM_ARG_MAX_BUFFERS)
		return;
	if (!wm_kosm_buf_info(buf_h, offset, NULL, &gpu, NULL, NULL))
		return;
	wm_kosm_emit_set_addr(e, tbl, idx, gpu);
	bases[idx] = gpu - offset;
	*dirty = true;
}

static void set_render_stage_buf_off(struct wm_kosm_enc *e, enum rstage st, uint32_t idx, uint64_t offset)
{
	uint32_t tbl = rstage_table(st);
	bool *dirty = NULL;
	uint64_t *bases = rstage_bases(e, st, &dirty);

	if (!tbl || !bases || idx >= KOSM_ARG_MAX_BUFFERS || !bases[idx])
		return;
	wm_kosm_emit_set_addr(e, tbl, idx, bases[idx] + offset);
	*dirty = true;
}

static uint32_t wmt_render_stages_to_mtl(uint32_t s)
{
	uint32_t out = 0;

	if (s & WMTRenderStageVertex)
		out |= KOSM_MTL_STAGE_VERTEX;
	if (s & WMTRenderStageFragment)
		out |= KOSM_MTL_STAGE_FRAGMENT;
	if (s & WMTRenderStageObject)
		out |= KOSM_MTL_STAGE_OBJECT;
	if (s & WMTRenderStageMesh)
		out |= KOSM_MTL_STAGE_MESH;
	return out ? out : (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT);
}

static void emit_draw_mesh(struct wm_kosm_enc *e, const uint32_t grid[3],
			   const uint32_t object_tg[3], const uint32_t mesh_tg[3])
{
	flush_render_tables(e);
	struct kosm_s_draw_mesh *d = wm_kosm_stream_emit(e->cb, sizeof(*d));
	if (!d)
		return;
	d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_MESH, KOSM_WORDS(*d), 0);
	memcpy(d->grid, grid, sizeof(d->grid));
	memcpy(d->object_tg, object_tg, sizeof(d->object_tg));
	memcpy(d->mesh_tg, mesh_tg, sizeof(d->mesh_tg));
	e->sub_ops++;
}

static void emit_draw_mesh_indirect(struct wm_kosm_enc *e, uint64_t ind_gpu,
				    const uint32_t object_tg[3], const uint32_t mesh_tg[3])
{
	flush_render_tables(e);
	struct kosm_s_draw_mesh_indirect *d = wm_kosm_stream_emit(e->cb, sizeof(*d));
	if (!d)
		return;
	d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_MESH_INDIRECT, KOSM_WORDS(*d), 0);
	d->indirect = kosm_u64_make(ind_gpu);
	memcpy(d->object_tg, object_tg, sizeof(d->object_tg));
	memcpy(d->mesh_tg, mesh_tg, sizeof(d->mesh_tg));
	e->sub_ops++;
}

static void handle_render_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	switch (cmd->type) {
	case WMTRenderCommandNop:
	case WMTRenderCommandUseResource:
		break;
	case WMTRenderCommandSetVertexBuffer:
	case WMTRenderCommandSetFragmentBuffer:
	case WMTRenderCommandSetObjectBuffer:
	case WMTRenderCommandSetMeshBuffer: {
		const struct wmtcmd_render_setbuffer *c = (const void *)cmd;
		enum rstage st = cmd->type == WMTRenderCommandSetVertexBuffer ? RS_VS
			       : cmd->type == WMTRenderCommandSetFragmentBuffer ? RS_FS
			       : cmd->type == WMTRenderCommandSetObjectBuffer ? RS_OS : RS_MS;
		set_render_stage_buf(e, st, c->index, c->buffer, c->offset);
		break;
	}
	case WMTRenderCommandSetFragmentBytes: {
		const struct wmtcmd_render_setbytes *c = (const void *)cmd;
		uint64_t gpu = 0;

		if (c->index >= KOSM_ARG_MAX_BUFFERS)
			break;
		if (!wm_kosm_alloc_inline_bytes(cb, c->bytes.ptr, c->length, &gpu))
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_fs_table(), c->index, gpu);
		e->fs_base[c->index] = gpu;
		e->fs_dirty = true;
		break;
	}
	case WMTRenderCommandSetVertexBufferOffset:
	case WMTRenderCommandSetFragmentBufferOffset:
	case WMTRenderCommandSetObjectBufferOffset:
	case WMTRenderCommandSetMeshBufferOffset: {
		const struct wmtcmd_render_setbufferoffset *c = (const void *)cmd;
		enum rstage st = cmd->type == WMTRenderCommandSetVertexBufferOffset ? RS_VS
			       : cmd->type == WMTRenderCommandSetFragmentBufferOffset ? RS_FS
			       : cmd->type == WMTRenderCommandSetObjectBufferOffset ? RS_OS : RS_MS;
		set_render_stage_buf_off(e, st, c->index, c->offset);
		break;
	}
	case WMTRenderCommandSetFragmentTexture: {
		const struct wmtcmd_render_settexture *c = (const void *)cmd;
		wm_kosm_emit_set_tex(e, wm_kosm_fs_table(), c->index, c->texture);
		e->fs_dirty = true;
		break;
	}
	case WMTRenderCommandSetRasterizerState: {
		const struct wmtcmd_render_setrasterizerstate *c = (const void *)cmd;
		uint32_t fill = c->fill_mode != WMTTriangleFillModeFill ? 1u : 0u;
		uint32_t clip = c->depth_clip_mode != WMTDepthClipModeClip ? 1u : 0u;

		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_FILL_MODE, fill);
		e->cull_mode = c->cull_mode & 3u;
		e->winding = c->winding & 1u;
		e->depth_clip = clip;
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_RASTER,
				KOSM_RASTER_ARG(e->cull_mode, e->winding, e->depth_clip));
		if (c->depth_bias != 0.0f || c->scole_scale != 0.0f || c->depth_bias_clamp != 0.0f) {
			struct kosm_s_depth_bias *db = wm_kosm_stream_emit(cb, sizeof(*db));
			if (db) {
				db->hdr = KOSM_HDR(KOSM_OP_S_DEPTH_BIAS, KOSM_WORDS(*db), 0);
				db->bias = c->depth_bias;
				db->slope_scale = c->scole_scale;
				db->clamp = c->depth_bias_clamp;
			}
		} else {
			struct kosm_s_depth_bias *db = wm_kosm_stream_emit(cb, sizeof(*db));
			if (db)
				db->hdr = KOSM_HDR(KOSM_OP_S_DEPTH_BIAS, KOSM_WORDS(*db), 0);
		}
		break;
	}
	case WMTRenderCommandSetViewports:
	case WMTRenderCommandSetViewport: {
		uint32_t cnt = 1;
		const struct WMTViewport *vp;
		if (cmd->type == WMTRenderCommandSetViewports) {
			const struct wmtcmd_render_setviewports *c = (const void *)cmd;
			cnt = c->viewport_count ? (c->viewport_count > 16 ? 16 : c->viewport_count) : 0;
			vp = (const struct WMTViewport *)c->viewports.ptr;
		} else {
			const struct wmtcmd_render_setviewport *c = (const void *)cmd;
			vp = &c->viewport;
		}
		if (!cnt || !vp)
			break;
		uint32_t *hdr = wm_kosm_stream_emit(cb, 4 + cnt * sizeof(struct kosm_viewport));
		if (!hdr)
			break;
		*hdr = KOSM_HDR(KOSM_OP_S_VIEWPORTS, 1 + cnt * KOSM_WORDS(struct kosm_viewport), cnt);
		struct kosm_viewport *out = (struct kosm_viewport *)(hdr + 1);
		for (uint32_t i = 0; i < cnt; i++) {
			out[i].x = (float)vp[i].originX;
			out[i].y = (float)vp[i].originY;
			out[i].width = (float)vp[i].width;
			out[i].height = (float)vp[i].height;
			out[i].znear = (float)vp[i].znear;
			out[i].zfar = (float)vp[i].zfar;
		}
		break;
	}
	case WMTRenderCommandSetScissorRects:
	case WMTRenderCommandSetScissorRect: {
		uint32_t cnt = 1;
		const struct WMTScissorRect *sr;
		if (cmd->type == WMTRenderCommandSetScissorRects) {
			const struct wmtcmd_render_setscissorrects *c = (const void *)cmd;
			cnt = c->rect_count ? (c->rect_count > 16 ? 16 : c->rect_count) : 0;
			sr = (const struct WMTScissorRect *)c->scissor_rects.ptr;
		} else {
			const struct wmtcmd_render_setscissorrect *c = (const void *)cmd;
			sr = &c->scissor_rect;
		}
		if (!cnt || !sr)
			break;
		uint32_t *hdr = wm_kosm_stream_emit(cb, 4 + cnt * sizeof(struct kosm_scissor));
		if (!hdr)
			break;
		*hdr = KOSM_HDR(KOSM_OP_S_SCISSORS, 1 + cnt * KOSM_WORDS(struct kosm_scissor), cnt);
		struct kosm_scissor *out = (struct kosm_scissor *)(hdr + 1);
		for (uint32_t i = 0; i < cnt; i++) {
			out[i].x = (uint32_t)sr[i].x;
			out[i].y = (uint32_t)sr[i].y;
			out[i].width = (uint32_t)sr[i].width;
			out[i].height = (uint32_t)sr[i].height;
		}
		break;
	}
	case WMTRenderCommandSetPSO: {
		const struct wmtcmd_render_setpso *c = (const void *)cmd;
		struct object *p = get(c->pso, K_RENDER_PIPELINE);
		// One that was not made: its draws are left out, not drawn with
		// the pipeline before it.
		if (!p || p->u.kosm.subkind != WK_RENDER_PIPELINE) {
			e->has_pipeline = false;
			break;
		}
		wm_kosm_stream_emit_obj(cb, KOSM_OP_S_RENDER_PIPELINE, p->u.kosm.id);
		e->has_pipeline = true;
		e->blending = p->u.kosm.blending;
		e->multi_draw = p->u.kosm.multi_draw;
		break;
	}
	case WMTRenderCommandSetDSSO:
	case WMTRenderCommandSetDepthStencilState: {
		obj_handle_t h;
		if (cmd->type == WMTRenderCommandSetDSSO) {
			const struct wmtcmd_render_setdsso *c = (const void *)cmd;
			h = c->dsso;
		} else {
			const struct wmtcmd_render_setdepthstencilstate *c = (const void *)cmd;
			h = c->depth_stencil_state;
		}
		struct object *d = get(h, K_DEPTH_STENCIL);
		if (d && d->u.kosm.subkind == WK_DEPTH_STENCIL)
			wm_kosm_stream_emit_obj(cb, KOSM_OP_S_DEPTH_STENCIL, d->u.kosm.id);
		break;
	}
	case WMTRenderCommandSetBlendFactorAndStencilRef:
	case WMTRenderCommandSetBlendFactor: {
		const struct wmtcmd_render_setblendcolor *c = (const void *)cmd;
		struct kosm_s_blend_color *bc = wm_kosm_stream_emit(cb, sizeof(*bc));
		if (bc) {
			bc->hdr = KOSM_HDR(KOSM_OP_S_BLEND_COLOR, KOSM_WORDS(*bc), 0);
			bc->r = c->red;
			bc->g = c->green;
			bc->b = c->blue;
			bc->a = c->alpha;
		}
		if (cmd->type == WMTRenderCommandSetBlendFactorAndStencilRef) {
			uint32_t v = c->stencil_ref;
			if (v <= 0xffu) {
				wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_STENCIL_REF, v | (v << 8));
			} else {
				struct kosm_s_stencil_ref *sr = wm_kosm_stream_emit(cb, sizeof(*sr));
				if (sr) {
					sr->hdr = KOSM_HDR(KOSM_OP_S_STENCIL_REF, KOSM_WORDS(*sr), 0);
					sr->front = v;
					sr->back = v;
				}
			}
		}
		break;
	}
	case WMTRenderCommandSetStencilRef: {
		const struct wmtcmd_render_setstencilref *c = (const void *)cmd;
		uint32_t v = c->stencil_ref;
		if (v <= 0xffu) {
			wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_STENCIL_REF, v | (v << 8));
		} else {
			struct kosm_s_stencil_ref *sr = wm_kosm_stream_emit(cb, sizeof(*sr));
			if (sr) {
				sr->hdr = KOSM_HDR(KOSM_OP_S_STENCIL_REF, KOSM_WORDS(*sr), 0);
				sr->front = v;
				sr->back = v;
			}
		}
		break;
	}
	case WMTRenderCommandSetVisibilityMode: {
		const struct wmtcmd_render_setvisibilitymode *c = (const void *)cmd;
		struct kosm_s_visibility_mode *vm;
		if (!e->has_vis && c->mode != 0)
			break;
		vm = wm_kosm_stream_emit(cb, sizeof(*vm));
		if (!vm)
			break;
		vm->hdr = KOSM_HDR(KOSM_OP_S_VISIBILITY_MODE, KOSM_WORDS(*vm), c->mode & 3u);
		if (c->mode != 0) {
			vm->result.region = e->vis_base.region;
			vm->result.offset = e->vis_base.offset + (uint32_t)c->offset;
		}
		break;
	}
	case WMTRenderCommandDraw: {
		const struct wmtcmd_render_draw *c = (const void *)cmd;
		if (no_pipeline(e))
			break;
		flush_render_tables(e);
		struct kosm_s_draw *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW, KOSM_WORDS(*d), KOSM_DRAW_ARG(c->primitive_type, 0, 0));
		d->vertex_start = (uint32_t)c->vertex_start;
		d->vertex_count = (uint32_t)c->vertex_count;
		d->instance_count = (uint32_t)c->instance_count;
		d->base_instance = (uint32_t)c->base_instance;
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandDrawIndexed: {
		const struct wmtcmd_render_draw_indexed *c = (const void *)cmd;
		uint64_t idx_gpu = 0, idx_avail = 0;
		if (no_pipeline(e) || !wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset,
						 NULL, &idx_gpu, &idx_avail, NULL))
			break;
		flush_render_tables(e);
		struct kosm_s_draw_indexed *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_INDEXED, KOSM_WORDS(*d),
				  KOSM_DRAW_ARG(c->primitive_type, c->index_type & 1u, 0));
		d->index_count = (uint32_t)c->index_count;
		d->instance_count = (uint32_t)c->instance_count;
		d->base_vertex = (int32_t)c->base_vertex;
		d->base_instance = (uint32_t)c->base_instance;
		d->index_address = kosm_u64_make(idx_gpu);
		d->index_length = kosm_u64_make(idx_avail);
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandDrawIndirect: {
		const struct wmtcmd_render_draw_indirect *c = (const void *)cmd;
		uint64_t ind_gpu = 0;
		if (no_pipeline(e) || !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset,
						 NULL, &ind_gpu, NULL, NULL))
			break;
		flush_render_tables(e);
		struct kosm_s_indirect *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_INDIRECT, KOSM_WORDS(*d), c->primitive_type & 7u);
		d->indirect = kosm_u64_make(ind_gpu);
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandDrawIndexedIndirect: {
		const struct wmtcmd_render_draw_indexed_indirect *c = (const void *)cmd;
		uint64_t idx_gpu = 0, idx_avail = 0, ind_gpu = 0;
		if (no_pipeline(e) ||
		    !wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset, NULL, &idx_gpu, &idx_avail, NULL) ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL))
			break;
		flush_render_tables(e);
		struct kosm_s_draw_indexed_indirect *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_INDEXED_INDIRECT, KOSM_WORDS(*d),
				  KOSM_DRAW_ARG(c->primitive_type, c->index_type & 1u, 0));
		d->index_address = kosm_u64_make(idx_gpu);
		d->index_length = kosm_u64_make(idx_avail);
		d->indirect = kosm_u64_make(ind_gpu);
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandMultiDraw: {
		const struct wmtcmd_render_multi_draw *c = (const void *)cmd;
		// One that was not prepared, or another pipeline, ends the context.
		if (c->slot >= KOSM_MULTI_SLOTS || !cb->multi_waiting || !cb->multi_waiting[c->slot])
			break;
		if (no_pipeline(e) || !e->multi_draw) {
			note_enc_drop("dropped indirect draws: the pipeline was not made for them");
			break;
		}
		flush_render_tables(e);
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_MULTI_DRAW, c->slot);
		cb->multi_total -= cb->multi_waiting[c->slot];
		cb->multi_waiting[c->slot] = 0;
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandMemoryBarrier: {
		const struct wmtcmd_render_memory_barrier *c = (const void *)cmd;
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES,
			     wmt_render_stages_to_mtl(c->stages_after),
			     wmt_render_stages_to_mtl(c->stages_before));
		break;
	}
	case WMTRenderCommandUpdateFence:
	case WMTRenderCommandWaitForFence: {
		const struct wmtcmd_render_fence_op *c = (const void *)cmd;
		struct object *f = get(c->fence, K_FENCE);
		if (!f || f->u.kosm.subkind != WK_FENCE)
			break;
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(cmd->type == WMTRenderCommandUpdateFence ?
				  KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = f->u.kosm.id;
		r->stages = wmt_render_stages_to_mtl(c->stages);
		break;
	}
	case WMTRenderCommandDrawMeshThreadgroups: {
		const struct wmtcmd_render_draw_meshthreadgroups *c = (const void *)cmd;
		if (no_pipeline(e))
			break;
		uint32_t grid[3] = { (uint32_t)c->threadgroup_per_grid.width,
				     (uint32_t)c->threadgroup_per_grid.height,
				     (uint32_t)c->threadgroup_per_grid.depth };
		uint32_t otg[3] = { (uint32_t)c->object_threadgroup_size.width,
				    (uint32_t)c->object_threadgroup_size.height,
				    (uint32_t)c->object_threadgroup_size.depth };
		uint32_t mtg[3] = { (uint32_t)c->mesh_threadgroup_size.width,
				    (uint32_t)c->mesh_threadgroup_size.height,
				    (uint32_t)c->mesh_threadgroup_size.depth };
		emit_draw_mesh(e, grid, otg, mtg);
		break;
	}
	case WMTRenderCommandDrawMeshThreadgroupsIndirect: {
		const struct wmtcmd_render_draw_meshthreadgroups_indirect *c = (const void *)cmd;
		uint64_t ind_gpu = 0;
		if (no_pipeline(e) ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL))
			break;
		uint32_t otg[3] = { (uint32_t)c->object_threadgroup_size.width,
				    (uint32_t)c->object_threadgroup_size.height,
				    (uint32_t)c->object_threadgroup_size.depth };
		uint32_t mtg[3] = { (uint32_t)c->mesh_threadgroup_size.width,
				    (uint32_t)c->mesh_threadgroup_size.height,
				    (uint32_t)c->mesh_threadgroup_size.depth };
		emit_draw_mesh_indirect(e, ind_gpu, otg, mtg);
		break;
	}
	case WMTRenderCommandDXMTTessellationMeshDraw:
	case WMTRenderCommandDXMTTessellationMeshDrawIndexed: {
		if (no_pipeline(e))
			break;
		uint32_t grid[3], otg[3], mtg[3] = { 32u, 1u, 1u };
		if (cmd->type == WMTRenderCommandDXMTTessellationMeshDrawIndexed) {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw_indexed *c = (const void *)cmd;
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDEX_BUFFER,
					     c->index_buffer, c->index_buffer_offset);
			set_render_stage_buf_off(e, RS_OS, SM50_BINDING_INDEX_DRAW_ARGUMENTS,
						 c->draw_arguments_offset);
			grid[0] = c->patch_per_mesh_instance; grid[1] = c->instance_count; grid[2] = 1u;
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
		} else {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw *c = (const void *)cmd;
			set_render_stage_buf_off(e, RS_OS, SM50_BINDING_INDEX_DRAW_ARGUMENTS,
						 c->draw_arguments_offset);
			grid[0] = c->patch_per_mesh_instance; grid[1] = c->instance_count; grid[2] = 1u;
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
		}
		emit_draw_mesh(e, grid, otg, mtg);
		break;
	}
	case WMTRenderCommandDXMTTessellationMeshDrawIndirect:
	case WMTRenderCommandDXMTTessellationMeshDrawIndexedIndirect: {
		uint64_t disp_gpu = 0;
		obj_handle_t imm_buf = 0;
		uint32_t otg[3], mtg[3] = { 32u, 1u, 1u };
		if (no_pipeline(e))
			break;
		if (cmd->type == WMTRenderCommandDXMTTessellationMeshDrawIndexedIndirect) {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw_indexed_indirect *c = (const void *)cmd;
			if (!wm_kosm_buf_info(c->dispatch_args_buffer, c->dispatch_args_offset, NULL, &disp_gpu, NULL, NULL))
				break;
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDEX_BUFFER,
					     c->index_buffer, c->index_buffer_offset);
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDIRECT_ARGUMENTS,
					     c->indirect_args_buffer, c->indirect_args_offset);
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
			imm_buf = c->imm_draw_arguments;
		} else {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw_indirect *c = (const void *)cmd;
			if (!wm_kosm_buf_info(c->dispatch_args_buffer, c->dispatch_args_offset, NULL, &disp_gpu, NULL, NULL))
				break;
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDIRECT_ARGUMENTS,
					     c->indirect_args_buffer, c->indirect_args_offset);
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
			imm_buf = c->imm_draw_arguments;
		}
		emit_draw_mesh_indirect(e, disp_gpu, otg, mtg);
		if (imm_buf)
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_DRAW_ARGUMENTS, imm_buf, 0);
		break;
	}
	case WMTRenderCommandWriteTimestamp: {
		const struct wmtcmd_render_writetimestamp *c = (const void *)cmd;
		struct object *ch = get(c->heap, K_COUNTER_HEAP);
		if (!ch || ch->u.kosm.subkind != WK_COUNTER_HEAP || c->index >= ch->u.kosm.size)
			break;
		struct kosm_s_timestamp *ts = wm_kosm_stream_emit(cb, sizeof(*ts));
		if (!ts)
			break;
		uint32_t st = KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT |
			      KOSM_MTL_STAGE_OBJECT | KOSM_MTL_STAGE_MESH;
		ts->hdr = KOSM_HDR(KOSM_OP_S_RENDER_TIMESTAMP, KOSM_WORDS(*ts), (1u << 8) | st);
		ts->heap = ch->u.kosm.id;
		ts->index = c->index;
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandSetTessellationFactorBuffer:
	case WMTRenderCommandDrawPatches:
	case WMTRenderCommandDrawPatchesIndirect:
	case WMTRenderCommandDXMTGeometryDraw:
	case WMTRenderCommandDXMTGeometryDrawIndexed:
	case WMTRenderCommandDXMTGeometryDrawIndirect:
	case WMTRenderCommandDXMTGeometryDrawIndexedIndirect:
		note_enc_drop("dropped tessellation/mesh/geometry command on Metal 4");
		break;
	default:
		wm_kosm_fail_cb(cb, "unsupported render command");
		break;
	}
}

void wm_kosm_encode_render(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	EnterCriticalSection(&lock);
	struct object *eo = get(encoder, K_ENCODER);
	struct wm_kosm_enc *e = eo ? eo->u.kosm_enc : NULL;

	if (e && !e->ended && e->kind == 0) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			handle_render_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

