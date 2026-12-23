// SPDX-License-Identifier: MIT
//
// Kosmodrom blit and compute encoder command translation for winemetal.dll (Protocol 1.10).

#include "wm_kosm_enc_priv.h"

static void flush_compute_table(struct wm_kosm_enc *e)
{
	if (e->cs_dirty) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_COMPUTE_TABLE, 0, wm_kosm_cs_table());
		e->cs_dirty = false;
	}
}

static void emit_copy_buf_tex(struct wm_kosm_enc *e, uint32_t op, uint32_t opt,
			      struct kosm_ref bref, uint32_t stride, uint32_t img_bytes,
			      uint32_t tex_id, uint32_t slice, uint32_t level,
			      const uint32_t org[3], const uint32_t sz[3])
{
	struct kosm_s_copy_buffer_texture *cp = wm_kosm_stream_emit_fixed(e->cb, sizeof(*cp));

	if (!cp)
		return;
	cp->hdr = KOSM_HDR(op, KOSM_WORDS(*cp), opt & 7u);
	cp->buffer = bref;
	cp->stride = stride;
	cp->image_2d_bytes = sz[2] > 1 ? img_bytes : 0u;
	cp->texture = tex_id;
	cp->slice = (uint16_t)slice;
	cp->level = (uint16_t)level;
	cp->origin[0] = org[0];
	cp->origin[1] = org[1];
	cp->origin[2] = org[2];
	cp->size[0] = sz[0];
	cp->size[1] = sz[1];
	cp->size[2] = sz[2];
	e->sub_ops++;
}

// DXMT emits a separate copy for each word of WriteBufferImmediate.
// Adjacent words can share one copy if the whole source and destination
// ranges are disjoint. Private buffer IDs can alias via a placed heap.
static const struct wmtcmd_base *copy_run(const struct wmtcmd_base *cmd, struct kosm_s_copy_buffer *cp)
{
	const struct wmtcmd_blit_copy_from_buffer_to_buffer *first = (const void *)cmd;
	uint64_t src_left, dst_left, limit;
	uint32_t src = cp->src.offset, dst = cp->dst.offset;
	uint32_t wire_limit = UINT32_MAX - (src > dst ? src : dst);

	if (!first->copy_length ||
	    first->src_offset > UINT32_MAX || first->dst_offset > UINT32_MAX ||
	    first->src_offset > src || first->dst_offset > dst)
		return cmd;
	if (!wm_kosm_buf_info(first->src, first->src_offset, NULL, NULL, &src_left, NULL) ||
	    !wm_kosm_buf_info(first->dst, first->dst_offset, NULL, NULL, &dst_left, NULL))
		return cmd;
	limit = src_left < dst_left ? src_left : dst_left;
	if (limit > wire_limit)
		limit = wire_limit;
	if (cp->src.region == cp->dst.region) {
		uint32_t distance = src > dst ? src - dst : dst - src;

		if (limit > distance)
			limit = distance;
	}
	if (first->copy_length > limit)
		return cmd;
	while (cp->size < limit && cmd->next.ptr) {
		const struct wmtcmd_base *base = cmd->next.ptr;
		if (base->type != WMTBlitCommandCopyFromBufferToBuffer)
			break;
		const struct wmtcmd_blit_copy_from_buffer_to_buffer *next = (const void *)base;

		if (next->src != first->src ||
		    next->dst != first->dst || next->src_offset != first->src_offset + cp->size ||
		    next->dst_offset != first->dst_offset + cp->size || !next->copy_length ||
		    next->copy_length > limit - cp->size)
			break;
		cp->size += (uint32_t)next->copy_length;
		cmd = (const void *)next;
	}
	return cmd;
}

static const struct wmtcmd_base *handle_blit_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	if (cmd->type == WMTBlitCommandNop)
		return cmd;
	if (e->sub_ops > 0 && cmd->type != WMTBlitCommandWaitForFence &&
	    cmd->type != WMTBlitCommandUpdateFence &&
	    cmd->type != WMTBlitCommandWriteTimestamp)
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_BLIT);

	switch (cmd->type) {
	case WMTBlitCommandCopyFromBufferToBuffer: {
		const struct wmtcmd_blit_copy_from_buffer_to_buffer *c = (const void *)cmd;
		struct kosm_s_copy_buffer *cp;
		struct kosm_ref sref = {0}, dref = {0};
		if (!wm_kosm_buf_info(c->src, c->src_offset, &sref, NULL, NULL, NULL) ||
		    !wm_kosm_buf_info(c->dst, c->dst_offset, &dref, NULL, NULL, NULL))
			break;
		cp = wm_kosm_stream_emit_fixed(cb, sizeof(*cp));
		if (!cp)
			break;
		cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_BUFFER, KOSM_WORDS(*cp), 0);
		cp->src = sref;
		cp->dst = dref;
		cp->size = (uint32_t)c->copy_length;
		const struct wmtcmd_base *base = cmd->next.ptr;
		if (base && base->type == WMTBlitCommandCopyFromBufferToBuffer) {
			const struct wmtcmd_blit_copy_from_buffer_to_buffer *next = (const void *)base;
			if (next->dst_offset - c->dst_offset == c->copy_length &&
			    !(sref.region & dref.region & KOSM_REF_BUFFER_BIT) &&
			    next->src_offset - c->src_offset == c->copy_length)
				cmd = copy_run(cmd, cp);
		}
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandFillBuffer: {
		const struct wmtcmd_blit_fillbuffer *c = (const void *)cmd;
		struct kosm_ref dref = {0};
		struct wm_kosm_obj *bo = NULL;
		if (!wm_kosm_buf_info(c->buffer, c->offset, &dref, NULL, NULL, &bo))
			break;
		if (c->value == 0 && bo->fresh)
			break;
		struct kosm_s_fill_buffer *fb = wm_kosm_stream_emit_fixed(cb, sizeof(*fb));
		if (!fb)
			break;
		fb->hdr = KOSM_HDR(KOSM_OP_S_FILL_BUFFER, KOSM_WORDS(*fb), c->value & 0xffu);
		fb->dst = dref;
		fb->length = (uint32_t)c->length;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandCopyFromBufferToTexture:
	case WMTBlitCommandCopyFromBufferToTextureWithBlitOption:
	case WMTBlitCommandCopyFromTextureToBuffer:
	case WMTBlitCommandCopyFromTextureToBufferWithBlitOption: {
		bool to_tex = (cmd->type == WMTBlitCommandCopyFromBufferToTexture ||
			       cmd->type == WMTBlitCommandCopyFromBufferToTextureWithBlitOption);
		obj_handle_t buf_h, tex_h;
		uint64_t boff, bpr, bpi;
		uint32_t lvl, slice, opt = 0;
		struct WMTOrigin org;
		struct WMTSize sz;
		if (to_tex) {
			const struct wmtcmd_blit_copy_from_buffer_to_texture *c = (const void *)cmd;
			buf_h = c->src; tex_h = c->dst; boff = c->src_offset;
			bpr = c->bytes_per_row; bpi = c->bytes_per_image;
			slice = c->slice; lvl = c->level; org = c->origin; sz = c->size;
			if (cmd->type == WMTBlitCommandCopyFromBufferToTextureWithBlitOption) {
				const struct wmtcmd_blit_copy_from_buffer_to_texture_withblitoption *o = (const void *)cmd;
				opt = o->options; lvl = o->level;
			}
		} else {
			const struct wmtcmd_blit_copy_from_texture_to_buffer *c = (const void *)cmd;
			buf_h = c->dst; tex_h = c->src; boff = c->offset;
			bpr = c->bytes_per_row; bpi = c->bytes_per_image;
			slice = c->slice; lvl = c->level; org = c->origin; sz = c->size;
			if (cmd->type == WMTBlitCommandCopyFromTextureToBufferWithBlitOption) {
				const struct wmtcmd_blit_copy_from_texture_to_buffer_withblitoption *o = (const void *)cmd;
				opt = o->options; lvl = o->level;
			}
		}
		struct kosm_ref bref = {0};
		struct object *t = get(tex_h, K_TEXTURE);
		if (!t || t->u.kosm.subkind != WK_TEXTURE || !wm_kosm_buf_info(buf_h, boff, &bref, NULL, NULL, NULL))
			break;
		uint32_t borg[3] = { (uint32_t)org.x, (uint32_t)org.y, (uint32_t)org.z };
		uint32_t bsz[3] = { (uint32_t)sz.width, (uint32_t)sz.height, (uint32_t)(sz.depth ? sz.depth : 1) };
		emit_copy_buf_tex(e, to_tex ? KOSM_OP_S_COPY_BUFFER_TEXTURE : KOSM_OP_S_COPY_TEXTURE_BUFFER,
				  opt, bref, (uint32_t)bpr, (uint32_t)bpi, t->u.kosm.id, slice, lvl, borg, bsz);
		break;
	}
	case WMTBlitCommandCopyFromTextureToTexture: {
		const struct wmtcmd_blit_copy_from_texture_to_texture *c = (const void *)cmd;
		struct object *st = get(c->src, K_TEXTURE);
		struct object *dt = get(c->dst, K_TEXTURE);
		if (!st || !dt || st->u.kosm.subkind != WK_TEXTURE || dt->u.kosm.subkind != WK_TEXTURE)
			break;
		uint32_t sw = (uint32_t)c->src_size.width, sh = (uint32_t)c->src_size.height;
		uint32_t sd = c->src_size.depth ? (uint32_t)c->src_size.depth : 1u;
		if (!sw || !sh || c->src_level >= st->u.kosm.tex_levels || c->dst_level >= dt->u.kosm.tex_levels)
			break;
		if (st->u.kosm.tex_info.sample_count > 1 || dt->u.kosm.tex_info.sample_count > 1)
			break;
		uint32_t s_slice = st->u.kosm.tex_info.type == WMTTextureType3D ? 0u : (uint32_t)c->src_slice;
		uint32_t d_slice = dt->u.kosm.tex_info.type == WMTTextureType3D ? 0u : (uint32_t)c->dst_slice;
		uint32_t s_bc = wm_kosm_bc_bytes(st->u.kosm.tex_info.pixel_format);
		uint32_t d_bc = wm_kosm_bc_bytes(dt->u.kosm.tex_info.pixel_format);
		if ((s_bc == 0) != (d_bc == 0)) {
			uint32_t s_bpp = wm_kosm_bpp(st->u.kosm.tex_info.pixel_format);
			uint32_t d_bpp = wm_kosm_bpp(dt->u.kosm.tex_info.pixel_format);
			uint32_t dw, dh, row_bytes;
			uint64_t img_bytes, total;
			struct kosm_ref tmp = {0};

			if (!s_bc && d_bc && s_bpp == d_bc) {
				uint32_t dlw = dt->u.kosm.tex_info.width >> c->dst_level;
				uint32_t dlh = dt->u.kosm.tex_info.height >> c->dst_level;
				uint32_t daw = ((dlw ? dlw : 1u) + 3u) & ~3u;
				uint32_t dah = ((dlh ? dlh : 1u) + 3u) & ~3u;
				if (c->dst_origin.x >= daw || c->dst_origin.y >= dah)
					break;
				dw = sw * 4u;
				dh = sh * 4u;
				if (dw > daw - (uint32_t)c->dst_origin.x)
					dw = daw - (uint32_t)c->dst_origin.x;
				if (dh > dah - (uint32_t)c->dst_origin.y)
					dh = dah - (uint32_t)c->dst_origin.y;
				row_bytes = (sw * s_bpp + 255u) & ~255u;
				img_bytes = (uint64_t)row_bytes * sh;
			} else if (s_bc && !d_bc && d_bpp == s_bc) {
				dw = (sw + 3u) / 4u;
				dh = (sh + 3u) / 4u;
				row_bytes = (dw * d_bpp + 255u) & ~255u;
				img_bytes = (uint64_t)row_bytes * dh;
			} else {
				break;
			}
			total = img_bytes * sd;
			if (!img_bytes || total > 0xffffffffULL ||
			    !wm_kosm_alloc_temp_ref(cb, (uint32_t)total, &tmp))
				break;
			uint32_t sorg[3] = { (uint32_t)c->src_origin.x, (uint32_t)c->src_origin.y, (uint32_t)c->src_origin.z };
			uint32_t ssz[3] = { sw, sh, sd };
			uint32_t dorg[3] = { (uint32_t)c->dst_origin.x, (uint32_t)c->dst_origin.y, (uint32_t)c->dst_origin.z };
			uint32_t dsz[3] = { dw, dh, sd };
			emit_copy_buf_tex(e, KOSM_OP_S_COPY_TEXTURE_BUFFER, 0, tmp, row_bytes,
					  (uint32_t)img_bytes, st->u.kosm.id, s_slice, (uint32_t)c->src_level, sorg, ssz);
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_BLIT);
			emit_copy_buf_tex(e, KOSM_OP_S_COPY_BUFFER_TEXTURE, 0, tmp, row_bytes,
					  (uint32_t)img_bytes, dt->u.kosm.id, d_slice, (uint32_t)c->dst_level, dorg, dsz);
			break;
		}
		struct kosm_s_copy_texture *cp = wm_kosm_stream_emit_fixed(cb, sizeof(*cp));
		if (!cp)
			break;
		cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_TEXTURE, KOSM_WORDS(*cp), 0);
		cp->src = st->u.kosm.id;
		cp->dst = dt->u.kosm.id;
		cp->src_slice = (uint16_t)s_slice;
		cp->src_level = (uint16_t)c->src_level;
		cp->dst_slice = (uint16_t)d_slice;
		cp->dst_level = (uint16_t)c->dst_level;
		cp->src_origin[0] = (uint32_t)c->src_origin.x;
		cp->src_origin[1] = (uint32_t)c->src_origin.y;
		cp->src_origin[2] = (uint32_t)c->src_origin.z;
		cp->size[0] = sw;
		cp->size[1] = sh;
		cp->size[2] = sd;
		cp->dst_origin[0] = (uint32_t)c->dst_origin.x;
		cp->dst_origin[1] = (uint32_t)c->dst_origin.y;
		cp->dst_origin[2] = (uint32_t)c->dst_origin.z;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandCopyTexture: {
		const struct wmtcmd_blit_copy_texture *c = (const void *)cmd;
		struct object *st = get(c->src, K_TEXTURE);
		struct object *dt = get(c->dst, K_TEXTURE);
		if (!st || !dt)
			break;
		uint32_t lvls = st->u.kosm.tex_levels < dt->u.kosm.tex_levels ?
				st->u.kosm.tex_levels : dt->u.kosm.tex_levels;
		if (!lvls)
			lvls = 1;
		for (uint32_t lvl = 0; lvl < lvls; lvl++) {
			struct kosm_s_copy_texture *cp = wm_kosm_stream_emit_fixed(cb, sizeof(*cp));
			if (!cp)
				break;
			uint32_t w = st->u.kosm.tex_info.width >> lvl;
			uint32_t h = st->u.kosm.tex_info.height >> lvl;
			cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_TEXTURE, KOSM_WORDS(*cp), 0);
			cp->src = st->u.kosm.id;
			cp->dst = dt->u.kosm.id;
			cp->src_level = (uint16_t)lvl;
			cp->dst_level = (uint16_t)lvl;
			cp->size[0] = w ? w : 1;
			cp->size[1] = h ? h : 1;
			cp->size[2] = 1;
			e->sub_ops++;
		}
		break;
	}
	case WMTBlitCommandGenerateMipmaps: {
		const struct wmtcmd_blit_generate_mipmaps *c = (const void *)cmd;
		struct object *t = get(c->texture, K_TEXTURE);
		if (!t || t->u.kosm.subkind != WK_TEXTURE || t->u.kosm.tex_levels <= 1)
			break;
		struct kosm_s_object *o = wm_kosm_stream_emit(cb, sizeof(*o));
		if (!o)
			break;
		o->hdr = KOSM_HDR(KOSM_OP_S_GENERATE_MIPMAPS, KOSM_WORDS(*o), 0);
		o->id = t->u.kosm.id;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandUpdateFence:
	case WMTBlitCommandWaitForFence: {
		const struct wmtcmd_blit_fence_op *c = (const void *)cmd;
		struct object *f = get(c->fence, K_FENCE);
		if (!f || f->u.kosm.subkind != WK_FENCE)
			break;
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(cmd->type == WMTBlitCommandUpdateFence ?
				  KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = f->u.kosm.id;
		r->stages = KOSM_MTL_STAGE_BLIT;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandWriteTimestamp: {
		const struct wmtcmd_blit_writetimestamp *c = (const void *)cmd;
		struct object *ch = get(c->heap, K_COUNTER_HEAP);
		if (!ch || ch->u.kosm.subkind != WK_COUNTER_HEAP || c->index >= ch->u.kosm.size)
			break;
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_END_ENCODER, 0);
		struct kosm_s_timestamp *ts = wm_kosm_stream_emit(cb, sizeof(*ts));
		if (ts) {
			ts->hdr = KOSM_HDR(KOSM_OP_S_CB_TIMESTAMP, KOSM_WORDS(*ts), 0);
			ts->heap = ch->u.kosm.id;
			ts->index = c->index;
		}
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_COMPUTE_BEGIN, 0);
		if (e->sub_ops > 0) {
			cb->pending_for_render |= (KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT);
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
					     KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT,
					     KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT);
		}
		e->cs_dirty = true;
		e->has_pipeline = false;
		e->sub_ops = 0;
		break;
	}
	case WMTBlitCommandResolveCounters: {
		const struct wmtcmd_blit_resolvecounters *c = (const void *)cmd;
		struct object *ch = get(c->sample_buffer, K_COUNTER_HEAP);
		uint64_t dst_gpu = 0, dst_avail = 0;
		uint32_t fid = wm_kosm_resolve_fence();
		if (!ch || ch->u.kosm.subkind != WK_COUNTER_HEAP || !c->len ||
		    c->start >= ch->u.kosm.size || c->len > ch->u.kosm.size - c->start ||
		    !wm_kosm_buf_info(c->dst_buffer, c->dst_offset, NULL, &dst_gpu, &dst_avail, NULL) ||
		    dst_avail < (uint64_t)c->len * sizeof(uint64_t))
			break;
		if (fid) {
			struct kosm_s_fence *fu = wm_kosm_stream_emit(cb, sizeof(*fu));
			if (fu) {
				fu->hdr = KOSM_HDR(KOSM_OP_S_FENCE_UPDATE, KOSM_WORDS(*fu), 0);
				fu->fence = fid;
				fu->stages = KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT;
			}
		}
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_END_ENCODER, 0);
		struct kosm_s_resolve_counters *rc = wm_kosm_stream_emit(cb, sizeof(*rc));
		if (rc) {
			rc->hdr = KOSM_HDR(KOSM_OP_S_RESOLVE_COUNTERS, KOSM_WORDS(*rc), 0);
			rc->heap = ch->u.kosm.id;
			rc->start = c->start;
			rc->count = c->len;
			rc->dst_address = kosm_u64_make(dst_gpu);
			rc->dst_length = kosm_u64_make(dst_avail);
			rc->wait_fence = fid;
			rc->update_fence = fid;
		}
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_COMPUTE_BEGIN, 0);
		if (fid) {
			struct kosm_s_fence *fw = wm_kosm_stream_emit(cb, sizeof(*fw));
			if (fw) {
				fw->hdr = KOSM_HDR(KOSM_OP_S_FENCE_WAIT, KOSM_WORDS(*fw), 0);
				fw->fence = fid;
				fw->stages = KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT;
			}
		}
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES, KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_ALL);
		cb->pending_for_render |= (KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT);
		e->cs_dirty = true;
		e->has_pipeline = false;
		e->sub_ops++;
		break;
	}
	default:
		wm_kosm_fail_cb(cb, "unsupported blit command");
		break;
	}
	return cmd;
}

// Checked here as the Mac checks it, which gives up the whole context for a
// record it refuses. A slot not prepared draws nothing, so DXMT looks at the
// same limits before it chooses this way (d3d12_command_list_multi_draw.inc)
// and draws one by one what is past them.
_Static_assert(WMT_MULTI_DRAW_SLOTS == KOSM_MULTI_SLOTS && WMT_MULTI_DRAW_MOST == KOSM_MULTI_COUNT_MOST &&
	       WMT_MULTI_DRAW_WAITING_MOST == KOSM_MULTI_COMMIT_MOST &&
	       WMT_MULTI_DRAW_STRIDE_MOST == KOSM_MULTI_STRIDE_MOST, "the limits DXMT keeps to");
static void prepare_multi_draw(struct wm_kosm_enc *e, const struct wmtcmd_compute_prepare_multi_draw *c)
{
	struct wm_kosm_cb *cb = e->cb;
	const bool indexed = c->index_buffer != 0;
	const uint32_t size = indexed ? 20 : 16;
	uint64_t args = 0, args_left = 0, count = 0, count_left = 0, index = 0, index_left = 0;
	uint32_t max = c->max_count;

	// What an earlier prepare left in the slot is not to be drawn. It stays
	// in multi_total, which so is never less than what the Mac counts.
	if (cb->multi_waiting && c->slot < KOSM_MULTI_SLOTS)
		cb->multi_waiting[c->slot] = 0;
	if (!wm_kosm_multi_draw() || c->slot >= KOSM_MULTI_SLOTS || !max || max > KOSM_MULTI_COUNT_MOST ||
	    c->stride < size || c->stride > KOSM_MULTI_STRIDE_MOST || (c->stride & 3) ||
	    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &args, &args_left, NULL) ||
	    args_left < size || (args & 3))
		return;
	if (c->count_buffer &&
	    (!wm_kosm_buf_info(c->count_buffer, c->count_offset, NULL, &count, &count_left, NULL) ||
	     count_left < 4 || (count & 3)))
		return;
	if (indexed &&
	    (!wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset, NULL, &index, &index_left, NULL) ||
	     (index & (c->index_type ? 3 : 1))))
		return;
	// an application may ask for more than its buffer holds
	if ((uint64_t)(max - 1) * c->stride > args_left - size)
		max = (uint32_t)((args_left - size) / c->stride) + 1;
	if (!cb->multi_waiting && !(cb->multi_waiting = calloc(KOSM_MULTI_SLOTS, sizeof(*cb->multi_waiting)))) {
		wm_kosm_fail_cb(cb, "no memory for the indirect draws");
		return;
	}
	if (max > KOSM_MULTI_COMMIT_MOST - cb->multi_total) {
		static bool said;
		if (!said)
			pvg_log("kosm: too many indirect draws wait in one command buffer; %u left out", max);
		said = true;
		return;
	}
	if (!e->concurrent && e->sub_ops > e->multi_ops)
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
	struct kosm_s_multi_prepare *p = wm_kosm_stream_emit(cb, sizeof(*p));
	if (!p)
		return;
	p->hdr = KOSM_HDR(KOSM_OP_S_MULTI_PREPARE, KOSM_WORDS(*p), c->slot);
	p->flags = KOSM_DRAW_ARG(c->primitive_type, indexed ? c->index_type & 1u : 0, 0) |
		   (indexed ? KOSM_MULTI_INDEXED : 0);
	p->args = kosm_u64_make(args);
	p->count = kosm_u64_make(count);
	p->stride = c->stride;
	p->max_count = max;
	p->first = count ? c->first : 0;
	p->index_address = kosm_u64_make(index);
	p->index_length = kosm_u64_make(index_left);
	cb->multi_waiting[c->slot] = max;
	cb->multi_total += max;
	e->has_pipeline = false;	// the Mac's encoder has none after
	e->sub_ops++;
	e->multi_ops++;
}

static void handle_compute_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	switch (cmd->type) {
	case WMTComputeCommandNop:
	case WMTComputeCommandUseResource:
		break;
	case WMTComputeCommandSetPSO: {
		const struct wmtcmd_compute_setpso *c = (const void *)cmd;
		struct object *p = get(c->pso, K_COMPUTE_PIPELINE);
		if (!p || p->u.kosm.subkind != WK_COMPUTE_PIPELINE)
			break;
		wm_kosm_stream_emit_obj(cb, KOSM_OP_S_COMPUTE_PIPELINE, p->u.kosm.id);
		e->has_pipeline = true;
		e->persistent_compute = p->u.kosm.persistent_compute;
		e->local_threads[0] = (uint16_t)(c->threadgroup_size.width ? c->threadgroup_size.width : 1);
		e->local_threads[1] = (uint16_t)(c->threadgroup_size.height ? c->threadgroup_size.height : 1);
		e->local_threads[2] = (uint16_t)(c->threadgroup_size.depth ? c->threadgroup_size.depth : 1);
		break;
	}
	case WMTComputeCommandSetBuffer: {
		const struct wmtcmd_compute_setbuffer *c = (const void *)cmd;
		uint64_t gpu = 0;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !c->buffer ||
		    !wm_kosm_buf_info(c->buffer, c->offset, NULL, &gpu, NULL, NULL))
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, gpu);
		e->cs_base[c->index] = gpu - c->offset;
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandSetBufferOffset: {
		const struct wmtcmd_compute_setbufferoffset *c = (const void *)cmd;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !e->cs_base[c->index])
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, e->cs_base[c->index] + c->offset);
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandSetBytes: {
		const struct wmtcmd_compute_setbytes *c = (const void *)cmd;
		uint64_t gpu = 0;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !wm_kosm_alloc_inline_bytes(cb, c->bytes.ptr, c->length, &gpu))
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, gpu);
		e->cs_base[c->index] = gpu;
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandSetTexture: {
		const struct wmtcmd_compute_settexture *c = (const void *)cmd;
		wm_kosm_emit_set_tex(e, wm_kosm_cs_table(), c->index, c->texture);
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandDispatch:
	case WMTComputeCommandDispatchThreads: {
		const struct wmtcmd_compute_dispatch *c = (const void *)cmd;
		if (!e->has_pipeline)
			break;
		if (!e->concurrent && e->sub_ops > 0)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		flush_compute_table(e);
		struct kosm_s_dispatch *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		bool by_threads = cmd->type == WMTComputeCommandDispatchThreads;
		uint32_t g0 = (uint32_t)(c->size.width ? c->size.width : 1);
		uint32_t g1 = (uint32_t)(c->size.height ? c->size.height : 1);
		uint32_t g2 = (uint32_t)(c->size.depth ? c->size.depth : 1);
		if (!by_threads && e->persistent_compute && g1 == 1 && g2 == 1) {
			uint32_t max_g = wm_persistent_max_groups();
			if (max_g && g0 > max_g)
				g0 = max_g;
		}
		d->hdr = KOSM_HDR(by_threads ? KOSM_OP_S_DISPATCH : KOSM_OP_S_DISPATCH_GROUPS,
				  KOSM_WORDS(*d), 0);
		d->grid[0] = g0;
		d->grid[1] = g1;
		d->grid[2] = g2;
		d->local[0] = e->local_threads[0];
		d->local[1] = e->local_threads[1];
		d->local[2] = e->local_threads[2];
		e->sub_ops++;
		break;
	}
	case WMTComputeCommandDispatchIndirect: {
		const struct wmtcmd_compute_dispatch_indirect *c = (const void *)cmd;
		uint64_t ind_gpu = 0;
		if (!e->has_pipeline ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL))
			break;
		if (!e->concurrent && e->sub_ops > 0)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		flush_compute_table(e);
		struct kosm_s_dispatch_indirect *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DISPATCH_INDIRECT, KOSM_WORDS(*d), 0);
		d->indirect = kosm_u64_make(ind_gpu);
		d->local[0] = e->local_threads[0];
		d->local[1] = e->local_threads[1];
		d->local[2] = e->local_threads[2];
		e->sub_ops++;
		break;
	}
	case WMTComputeCommandPrepareMultiDraw:
		prepare_multi_draw(e, (const void *)cmd);
		break;
	case WMTComputeCommandMemoryBarrier:
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		break;
	case WMTComputeCommandUpdateFence:
	case WMTComputeCommandWaitForFence: {
		const struct wmtcmd_compute_fence_op *c = (const void *)cmd;
		struct object *f = get(c->fence, K_FENCE);
		if (!f || f->u.kosm.subkind != WK_FENCE)
			break;
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(cmd->type == WMTComputeCommandUpdateFence ?
				  KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = f->u.kosm.id;
		r->stages = KOSM_MTL_STAGE_DISPATCH;
		e->sub_ops++;
		break;
	}
	case WMTComputeCommandWriteTimestamp: {
		const struct wmtcmd_compute_writetimestamp *c = (const void *)cmd;
		struct object *ch = get(c->heap, K_COUNTER_HEAP);
		if (!ch || ch->u.kosm.subkind != WK_COUNTER_HEAP || c->index >= ch->u.kosm.size)
			break;
		struct kosm_s_timestamp *ts = wm_kosm_stream_emit(cb, sizeof(*ts));
		if (!ts)
			break;
		ts->hdr = KOSM_HDR(KOSM_OP_S_COMPUTE_TIMESTAMP, KOSM_WORDS(*ts), (1u << 8));
		ts->heap = ch->u.kosm.id;
		ts->index = c->index;
		e->sub_ops++;
		break;
	}
	default:
		wm_kosm_fail_cb(cb, "unsupported compute command");
		break;
	}
}

void wm_kosm_encode_blit(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	EnterCriticalSection(&lock);
	struct object *eo = get(encoder, K_ENCODER);
	struct wm_kosm_enc *e = eo ? eo->u.kosm_enc : NULL;

	if (e && !e->ended && e->kind == 1) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			cmd_head = handle_blit_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

void wm_kosm_encode_compute(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	EnterCriticalSection(&lock);
	struct object *eo = get(encoder, K_ENCODER);
	struct wm_kosm_enc *e = eo ? eo->u.kosm_enc : NULL;

	if (e && !e->ended && e->kind == 2) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			handle_compute_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

