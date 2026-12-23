// SPDX-License-Identifier: MIT
//
// Kosmodrom command buffer, stream chunking, and sync/commit for winemetal.dll (Protocol 1.4).

#include "wm_kosm_enc_priv.h"

#define MAX_NO_ATTACH_TARGETS 32u

struct no_attach_cache {
	uint32_t width;
	uint32_t height;
	obj_handle_t tex;
};

static struct no_attach_cache no_attach[MAX_NO_ATTACH_TARGETS];
static unsigned no_attach_count;

void wm_kosm_fail_cb(struct wm_kosm_cb *cb, const char *why)
{
	if (cb && !cb->failed) {
		cb->failed = true;
		snprintf(cb->why, sizeof(cb->why), "%s", why ? why : "kosm encode failed");
		pvg_log("FAILED: kosm cb: %s", cb->why);
	}
}

// Move the embedded first entry to a heap array on the second append.
// Subsequent growth uses realloc. Leave the old storage intact on failure.
static void *grow_records(void *records, const void *first, unsigned *cap, unsigned initial, size_t stride)
{
	bool embedded = records == first;
	unsigned ncap = *cap > 1 ? *cap * 2 : initial;
	size_t bytes;
	void *more;

	if (ncap <= *cap || __builtin_mul_overflow(ncap, stride, &bytes))
		return NULL;
	more = realloc(embedded ? NULL : records, bytes);
	if (!more)
		return NULL;
	if (embedded)
		memcpy(more, first, stride);
	*cap = ncap;
	return more;
}

static bool append_chunk(struct wm_kosm_cb *cb)
{
	uint32_t reg = 0, off = 0, cap = 0;
	void *va = NULL;

	if (!wm_kosm_stream_chunk_alloc(&reg, &off, &cap, &va)) {
		wm_kosm_fail_cb(cb, "out of stream chunks");
		return false;
	}
	if (cb->chunk_count == cb->chunk_cap) {
		struct kosm_stream_chunk *more = grow_records(cb->chunks, &cb->first_chunk, &cb->chunk_cap,
							     MAX_STREAM_CHUNKS_INIT, sizeof(*more));

		if (!more) {
			wm_kosm_stream_chunk_retire(reg, off, cap, wm_kosm_last_commit());
			wm_kosm_fail_cb(cb, "out of memory for chunks");
			return false;
		}
		cb->chunks = more;
	}
	struct kosm_stream_chunk *ch = &cb->chunks[cb->chunk_count++];

	ch->region = reg;
	ch->offset = off;
	ch->cap = cap;
	ch->used = 0;
	ch->va = (uint8_t *)va;
	return true;
}

void *wm_kosm_stream_emit(struct wm_kosm_cb *cb, uint32_t bytes)
{
	uint32_t aligned = (bytes + 3u) & ~3u;
	struct kosm_stream_chunk *cur;

	if (!cb || cb->failed)
		return NULL;
	if (!cb->chunk_count) {
		if (!append_chunk(cb))
			return NULL;
		struct kosm_s_begin *sb = (void *)cb->chunks[0].va;

		sb->hdr = KOSM_HDR(KOSM_OP_S_BEGIN, KOSM_WORDS(struct kosm_s_begin),
				   KOSM_STREAM_DIALECT_KK);
		sb->pad = 0;
		cb->chunks[0].used = sizeof(*sb);
	}
	cur = &cb->chunks[cb->chunk_count - 1];
	if (cur->used + aligned + sizeof(struct kosm_s_jump) > cur->cap) {
		if (!append_chunk(cb))
			return NULL;
		struct kosm_stream_chunk *nxt = &cb->chunks[cb->chunk_count - 1];
		// Appending may have moved the previous chunk's descriptor.
		cur = nxt - 1;
		struct kosm_s_jump *jmp = (void *)(cur->va + cur->used);

		jmp->hdr = KOSM_HDR(KOSM_OP_S_JUMP, KOSM_WORDS(struct kosm_s_jump), 0);
		jmp->next.region = nxt->region;
		jmp->next.offset = nxt->offset;
		cur->used += sizeof(*jmp);
		cur = nxt;
	}
	if (cur->used + aligned + sizeof(struct kosm_s_jump) > cur->cap) {
		wm_kosm_fail_cb(cb, "stream record larger than chunk");
		return NULL;
	}
	void *p = cur->va + cur->used;

	memset(p, 0, aligned);
	cur->used += aligned;
	if (!cb->has_work) {
		cb->has_work = true;
		wm_kosm_uncommitted_inc();
	}
	return p;
}

void wm_kosm_stream_emit_hdr(struct wm_kosm_cb *cb, uint32_t op, uint32_t arg)
{
	uint32_t *w = wm_kosm_stream_emit_fixed(cb, 4);

	if (w)
		*w = KOSM_HDR(op, 1, arg);
}

void wm_kosm_stream_emit_obj(struct wm_kosm_cb *cb, uint32_t op, uint32_t id)
{
	if (id < 0x10000u) {
		wm_kosm_stream_emit_hdr(cb, op, id);
		return;
	}
	struct kosm_s_object *o = wm_kosm_stream_emit_fixed(cb, sizeof(*o));

	if (!o)
		return;
	o->hdr = KOSM_HDR(op, KOSM_WORDS(*o), 0);
	o->id = id;
}

void wm_kosm_emit_barrier(struct wm_kosm_cb *cb, uint32_t arg, uint32_t after, uint32_t before)
{
	struct kosm_s_barrier *b = wm_kosm_stream_emit_fixed(cb, sizeof(*b));

	if (!b)
		return;
	b->hdr = KOSM_HDR(KOSM_OP_S_BARRIER, KOSM_WORDS(*b), arg);
	b->after = after;
	b->before = before;
}

bool wm_kosm_buf_info(obj_handle_t buf_h, uint64_t offset, struct kosm_ref *ref_out,
		     uint64_t *gpu_out, uint64_t *avail_out, struct wm_kosm_obj **obj_out)
{
	struct object *b = get(buf_h, K_BUFFER);
	struct wm_kosm_obj *k;

	if (!b || b->u.kosm.subkind != WK_BUFFER)
		return false;
	k = &b->u.kosm;
	k->fresh = false;
	if (offset > k->size)
		offset = k->size;
	if (ref_out) {
		if (k->is_private) {
			ref_out->region = k->id | KOSM_REF_BUFFER_BIT;
			ref_out->offset = (uint32_t)offset;
		} else {
			ref_out->region = k->region_id;
			ref_out->offset = k->slab_offset + (uint32_t)offset;
		}
	}
	if (gpu_out)
		*gpu_out = k->gpu_address + offset;
	if (avail_out)
		*avail_out = k->size > offset ? k->size - offset : 0;
	if (obj_out)
		*obj_out = k;
	return true;
}

static bool alloc_cb_slab(struct wm_kosm_cb *cb, uint32_t length, uint32_t *reg_out,
			  uint32_t *off_out, uint64_t *gpu_out, void **va_out)
{
	uint32_t len = length ? length : 16;
	struct wm_kosm_slab *slab = NULL;
	uint32_t reg = 0, off = 0, alloc_sz = 0;
	uint64_t gpu = 0;
	void *va = NULL;

	if (!wm_kosm_shared_alloc(len, 256, false, &slab, &reg, &off, &alloc_sz, &gpu, &va)) {
		wm_kosm_fail_cb(cb, "out of shared inline bytes");
		return false;
	}
	if (cb->inline_count == cb->inline_cap) {
		unsigned ncap = cb->inline_cap ? cb->inline_cap * 2 : MAX_INLINE_RECS_INIT;
		struct kosm_inline_rec *more = realloc(cb->inlines, ncap * sizeof(*more));

		if (!more) {
			wm_kosm_shared_free_deferred(slab, off, alloc_sz, wm_kosm_last_commit());
			wm_kosm_fail_cb(cb, "out of memory for inline list");
			return false;
		}
		cb->inlines = more;
		cb->inline_cap = ncap;
	}
	cb->inlines[cb->inline_count].slab = slab;
	cb->inlines[cb->inline_count].offset = off;
	cb->inlines[cb->inline_count].alloc_size = alloc_sz;
	cb->inline_count++;
	if (reg_out)
		*reg_out = reg;
	if (off_out)
		*off_out = off;
	if (gpu_out)
		*gpu_out = gpu;
	if (va_out)
		*va_out = va;
	return true;
}

bool wm_kosm_alloc_inline_bytes(struct wm_kosm_cb *cb, const void *bytes, uint64_t length,
			       uint64_t *gpu_out)
{
	void *va = NULL;

	if (!bytes && length)
		return false;
	if (!alloc_cb_slab(cb, (uint32_t)length, NULL, NULL, gpu_out, &va))
		return false;
	if (length)
		memcpy(va, bytes, (size_t)length);
	return true;
}

bool wm_kosm_alloc_temp_ref(struct wm_kosm_cb *cb, uint32_t length, struct kosm_ref *ref_out)
{
	uint32_t reg = 0, off = 0;

	if (!alloc_cb_slab(cb, length, &reg, &off, NULL, NULL))
		return false;
	ref_out->region = reg;
	ref_out->offset = off;
	return true;
}

static bool is_uint_format(uint32_t fmt)
{
	switch (fmt & 0xfffu) {
	case WMTPixelFormatR8Uint: case WMTPixelFormatRG8Uint: case WMTPixelFormatRGBA8Uint:
	case WMTPixelFormatR16Uint: case WMTPixelFormatRG16Uint: case WMTPixelFormatRGBA16Uint:
	case WMTPixelFormatR32Uint: case WMTPixelFormatRG32Uint: case WMTPixelFormatRGBA32Uint:
	case WMTPixelFormatRGB10A2Uint:
		return true;
	default:
		return false;
	}
}

static bool is_sint_format(uint32_t fmt)
{
	switch (fmt & 0xfffu) {
	case WMTPixelFormatR8Sint: case WMTPixelFormatRG8Sint: case WMTPixelFormatRGBA8Sint:
	case WMTPixelFormatR16Sint: case WMTPixelFormatRG16Sint: case WMTPixelFormatRGBA16Sint:
	case WMTPixelFormatR32Sint: case WMTPixelFormatRG32Sint: case WMTPixelFormatRGBA32Sint:
		return true;
	default:
		return false;
	}
}

static uint32_t encode_clear_channel(double v, uint32_t fmt)
{
	uint32_t out = 0;

	if (is_uint_format(fmt)) {
		out = v <= 0.0 ? 0u : (uint32_t)v;
	} else if (is_sint_format(fmt)) {
		int32_t s = (int32_t)v;
		memcpy(&out, &s, 4);
	} else {
		float f = (float)v;
		memcpy(&out, &f, 4);
	}
	return out;
}

static obj_handle_t get_no_attach_target(uint32_t w, uint32_t h)
{
	struct WMTTextureInfo info;
	obj_handle_t t;

	for (unsigned i = 0; i < no_attach_count; i++)
		if (no_attach[i].width == w && no_attach[i].height == h)
			return no_attach[i].tex;
	memset(&info, 0, sizeof(info));
	info.type = WMTTextureType2D;
	info.pixel_format = WMTPixelFormatR8Unorm;
	info.width = w;
	info.height = h;
	info.depth = 1;
	info.mipmap_level_count = 1;
	info.sample_count = 1;
	info.array_length = 1;
	info.usage = WMTTextureUsageRenderTarget;
	info.options = WMTResourceStorageModePrivate;
	t = wm_kosm_new_texture(&info);
	if (t && no_attach_count < MAX_NO_ATTACH_TARGETS) {
		no_attach[no_attach_count].width = w;
		no_attach[no_attach_count].height = h;
		no_attach[no_attach_count].tex = t;
		no_attach_count++;
	}
	return t;
}

void wm_kosm_emit_set_addr(struct wm_kosm_enc *e, uint32_t table, uint32_t slot, uint64_t addr)
{
	struct kosm_s_addr *a = wm_kosm_stream_emit_fixed(e->cb, sizeof(*a));

	if (!a)
		return;
	a->hdr = KOSM_HDR(KOSM_OP_S_ADDR, KOSM_WORDS(*a), slot);
	a->table = table;
	a->address = kosm_u64_make(addr);
}

void wm_kosm_emit_set_table(struct wm_kosm_enc *e, uint32_t op, uint32_t stages, uint32_t table)
{
	struct kosm_s_table *t = wm_kosm_stream_emit_fixed(e->cb, sizeof(*t));

	if (!t)
		return;
	t->hdr = KOSM_HDR(op, KOSM_WORDS(*t), stages);
	t->table = table;
}

void wm_kosm_emit_set_tex(struct wm_kosm_enc *e, uint32_t table, uint32_t idx, obj_handle_t tex_h)
{
	struct object *t = get(tex_h, K_TEXTURE);
	struct kosm_s_texture *s;

	if (!t || t->u.kosm.subkind != WK_TEXTURE || idx >= KOSM_ARG_MAX_TEXTURES)
		return;
	s = wm_kosm_stream_emit_fixed(e->cb, sizeof(*s));
	if (!s)
		return;
	s->hdr = KOSM_HDR(KOSM_OP_S_TEXTURE, KOSM_WORDS(*s), idx);
	s->table = table;
	s->texture = t->u.kosm.id;
}

obj_handle_t wm_kosm_new_queue(void)
{
	obj_handle_t h;

	EnterCriticalSection(&lock);
	h = new_object(K_QUEUE);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t wm_kosm_new_command_buffer(obj_handle_t queue)
{
	obj_handle_t h = 0;
	struct wm_kosm_cb *cb;

	EnterCriticalSection(&lock);
	if (!get(queue, K_QUEUE))
		goto out;
	cb = calloc(1, sizeof(*cb));
	if (!cb)
		goto out;
	cb->chunks = &cb->first_chunk;
	cb->waits = &cb->first_wait;
	cb->signals = &cb->first_signal;
	cb->chunk_cap = cb->wait_cap = cb->signal_cap = 1;
	cb->pending_for_render = KOSM_MTL_STAGE_ALL;
	cb->pending_for_compute = KOSM_MTL_STAGE_ALL;
	h = new_object(K_COMMAND_BUFFER);
	if (!h) {
		free(cb);
		goto out;
	}
	autorelease(h);
	objects[h].u.kosm_cb = cb;
out:
	LeaveCriticalSection(&lock);
	return h;
}

static void retire_cb_allocations(struct wm_kosm_cb *cb, uint64_t after_commit)
{
	if (!cb || cb->retired)
		return;
	for (unsigned i = 0; i < cb->chunk_count; i++)
		wm_kosm_stream_chunk_retire(cb->chunks[i].region, cb->chunks[i].offset,
					    cb->chunks[i].cap, after_commit);
	for (unsigned i = 0; i < cb->inline_count; i++)
		wm_kosm_inline_retire(cb->inlines[i].slab, cb->inlines[i].offset,
				      cb->inlines[i].alloc_size, after_commit);
	cb->retired = true;
}

void wm_kosm_free_cb(struct wm_kosm_cb *cb)
{
	if (!cb)
		return;
	if (cb->has_work && !cb->committed)
		wm_kosm_uncommitted_dec();
	retire_cb_allocations(cb, cb->commit_no ? cb->commit_no : wm_kosm_destroy_commit_no());
	if (cb->chunks != &cb->first_chunk)
		free(cb->chunks);
	free(cb->inlines);
	free(cb->multi_waiting);
	if (cb->waits != &cb->first_wait)
		free(cb->waits);
	if (cb->signals != &cb->first_signal)
		free(cb->signals);
	free(cb);
}

void wm_kosm_free_enc(struct wm_kosm_enc *enc)
{
	free(enc);
}

static uint32_t render_stage_mask(void)
{
	return wm_kosm_has_mesh()
		? (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT |
		   KOSM_MTL_STAGE_OBJECT | KOSM_MTL_STAGE_MESH)
		: (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT);
}

static const uint32_t k_compute_stages = KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT;

obj_handle_t wm_kosm_begin_render(obj_handle_t cmdbuf, struct WMTRenderPassInfo *info)
{
	EnterCriticalSection(&lock);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	struct wm_kosm_cb *cb;
	struct wm_kosm_enc *e;
	obj_handle_t eh = 0;
	uint32_t cmask = 0, n_att = 0, n_clr_words = 0, w = 0, h = 0, layers = 1, samples = 1;
	struct kosm_attachment atts[KOSM_MAX_COLOR + 2];
	uint32_t clr_words[KOSM_MAX_COLOR * 4 + 2];

	if (!c || !c->u.kosm_cb || !info)
		goto out;
	cb = c->u.kosm_cb;
	if (cb->open_encoder) {
		wm_kosm_fail_cb(cb, "render encoder begun while another is open");
		goto out;
	}
	e = calloc(1, sizeof(*e));
	if (!e)
		goto out;
	e->cmdbuf_h = cmdbuf;
	e->cb = cb;
	e->kind = 0;
	memset(atts, 0, sizeof(atts));
	for (unsigned i = 0; i < KOSM_MAX_COLOR; i++) {
		const struct WMTColorAttachmentInfo *ca = &info->colors[i];
		struct object *to = ca->texture ? get(ca->texture, K_TEXTURE) : NULL;
		if (!to || to->u.kosm.subkind != WK_TEXTURE)
			continue;
		uint32_t fmt = to->u.kosm.tex_info.pixel_format;
		e->rt_formats[i] = fmt;
		cmask |= (1u << i);
		struct kosm_attachment *a = &atts[n_att++];
		a->texture = to->u.kosm.id;
		a->slice = ca->slice;
		a->level = (uint8_t)ca->level;
		a->actions = (uint8_t)((ca->load_action & 3u) << KOSM_ATT_LOAD_SHIFT) |
			     (uint8_t)((ca->store_action & 7u) << KOSM_ATT_STORE_SHIFT);
		if (ca->load_action == WMTLoadActionClear) {
			a->actions |= KOSM_ATT_CLEAR;
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.r, fmt);
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.g, fmt);
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.b, fmt);
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.a, fmt);
		}
		if (ca->resolve_texture) {
			struct object *ro = get(ca->resolve_texture, K_TEXTURE);
			if (ro && ro->u.kosm.subkind == WK_TEXTURE) {
				a->actions |= KOSM_ATT_RESOLVE;
				a->resolve_texture = ro->u.kosm.id;
				a->resolve_slice = ca->resolve_slice;
				a->resolve_level = (uint8_t)ca->resolve_level;
			}
		}
		if (!w) {
			w = to->u.kosm.tex_info.width >> ca->level;
			h = to->u.kosm.tex_info.height >> ca->level;
			if (!w) w = 1;
			if (!h) h = 1;
			samples = to->u.kosm.tex_info.sample_count ? to->u.kosm.tex_info.sample_count : 1;
		}
	}
	bool has_depth = false, has_stencil = false;
	if (info->depth.texture) {
		struct object *dt = get(info->depth.texture, K_TEXTURE);
		if (dt && dt->u.kosm.subkind == WK_TEXTURE) {
			has_depth = true;
			struct kosm_attachment *a = &atts[n_att++];
			a->texture = dt->u.kosm.id;
			a->slice = info->depth.slice;
			a->level = (uint8_t)info->depth.level;
			a->actions = (uint8_t)((info->depth.load_action & 3u) << KOSM_ATT_LOAD_SHIFT) |
				     (uint8_t)((info->depth.store_action & 7u) << KOSM_ATT_STORE_SHIFT);
			if (info->depth.load_action == WMTLoadActionClear) {
				float fl = info->depth.clear_depth;
				if (fl < 0.0f) fl = 0.0f;
				if (fl > 1.0f) fl = 1.0f;
				a->actions |= KOSM_ATT_CLEAR;
				memcpy(&clr_words[n_clr_words++], &fl, 4);
			}
			if (!w) {
				w = dt->u.kosm.tex_info.width >> info->depth.level;
				h = dt->u.kosm.tex_info.height >> info->depth.level;
				if (!w) w = 1;
				if (!h) h = 1;
				samples = dt->u.kosm.tex_info.sample_count ? dt->u.kosm.tex_info.sample_count : 1;
			}
		}
	}
	if (info->stencil.texture) {
		struct object *st = get(info->stencil.texture, K_TEXTURE);
		if (st && st->u.kosm.subkind == WK_TEXTURE) {
			has_stencil = true;
			struct kosm_attachment *a = &atts[n_att++];
			a->texture = st->u.kosm.id;
			a->slice = info->stencil.slice;
			a->level = (uint8_t)info->stencil.level;
			a->actions = (uint8_t)((info->stencil.load_action & 3u) << KOSM_ATT_LOAD_SHIFT) |
				     (uint8_t)((info->stencil.store_action & 7u) << KOSM_ATT_STORE_SHIFT);
			if (info->stencil.load_action == WMTLoadActionClear) {
				a->actions |= KOSM_ATT_CLEAR;
				clr_words[n_clr_words++] = info->stencil.clear_stencil & 0xffu;
			}
		}
	}
	if (!cmask && !has_depth && !has_stencil) {
		uint32_t nw = info->render_target_width ? info->render_target_width : 1;
		uint32_t nh = info->render_target_height ? info->render_target_height : 1;
		obj_handle_t nt = get_no_attach_target(nw, nh);
		struct object *to = nt ? get(nt, K_TEXTURE) : NULL;
		if (to) {
			cmask = 1u;
			atts[0].texture = to->u.kosm.id;
			atts[0].actions = 0;
			n_att = 1;
			w = nw;
			h = nh;
		}
	}
	if (info->render_target_width && info->render_target_height) {
		w = info->render_target_width;
		h = info->render_target_height;
	}
	if (!w) w = 1;
	if (!h) h = 1;
	if (info->render_target_array_length > 1)
		layers = info->render_target_array_length;
	if (info->default_raster_sample_count > 1)
		samples = info->default_raster_sample_count;
	if (info->visibility_buffer && wm_kosm_buf_info(info->visibility_buffer, 0, &e->vis_base, NULL, NULL, NULL))
		e->has_vis = true;

	uint32_t arg = cmask | (has_depth ? (1u << 8) : 0u) | (has_stencil ? (1u << 9) : 0u) |
		       (e->has_vis ? (1u << 10) : 0u);
	uint32_t words = KOSM_WORDS(struct kosm_s_render_begin) + n_att * 4 + n_clr_words;
	struct kosm_s_render_begin *rb = wm_kosm_stream_emit(cb, words * 4);
	if (!rb) {
		free(e);
		goto out;
	}
	rb->hdr = KOSM_HDR(KOSM_OP_S_RENDER_BEGIN, words, arg);
	rb->width = (uint16_t)w;
	rb->height = (uint16_t)h;
	rb->layers = (uint16_t)layers;
	rb->samples = (uint8_t)samples;
	if (e->has_vis)
		rb->visibility = e->vis_base;
	uint8_t *tail = (uint8_t *)(rb + 1);
	if (n_att) {
		memcpy(tail, atts, n_att * sizeof(struct kosm_attachment));
		tail += n_att * sizeof(struct kosm_attachment);
	}
	if (n_clr_words)
		memcpy(tail, clr_words, n_clr_words * 4);
	if (cb->pending_for_render) {
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
				     cb->pending_for_render, render_stage_mask());
		cb->pending_for_render = 0;
	}

	eh = new_object(K_ENCODER);
	if (!eh) {
		free(e);
		goto out;
	}
	autorelease(eh);
	objects[eh].u.kosm_enc = e;
	cb->open_encoder = eh;
	cb->has_non_empty_encoder = true;
	e->width = w;
	e->height = h;
out:
	LeaveCriticalSection(&lock);
	return eh;
}

static obj_handle_t begin_compute_or_blit(obj_handle_t cmdbuf, uint8_t kind, bool concurrent)
{
	EnterCriticalSection(&lock);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	struct wm_kosm_cb *cb;
	struct wm_kosm_enc *e;
	obj_handle_t eh = 0;

	if (!c || !c->u.kosm_cb)
		goto out;
	cb = c->u.kosm_cb;
	if (cb->open_encoder) {
		wm_kosm_fail_cb(cb, "encoder begun while another is open");
		goto out;
	}
	e = calloc(1, sizeof(*e));
	if (!e)
		goto out;
	e->cmdbuf_h = cmdbuf;
	e->cb = cb;
	e->kind = kind;
	e->concurrent = concurrent;
	e->local_threads[0] = 1;
	e->local_threads[1] = 1;
	e->local_threads[2] = 1;
	wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_COMPUTE_BEGIN, 0);
	if (cb->pending_for_compute) {
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
				     cb->pending_for_compute, k_compute_stages);
		cb->pending_for_compute = 0;
	}

	eh = new_object(K_ENCODER);
	if (!eh) {
		free(e);
		goto out;
	}
	autorelease(eh);
	objects[eh].u.kosm_enc = e;
	cb->open_encoder = eh;
	cb->has_non_empty_encoder = true;
out:
	LeaveCriticalSection(&lock);
	return eh;
}

obj_handle_t wm_kosm_begin_blit(obj_handle_t cmdbuf)
{
	return begin_compute_or_blit(cmdbuf, 1, false);
}

obj_handle_t wm_kosm_begin_compute(obj_handle_t cmdbuf, bool concurrent)
{
	return begin_compute_or_blit(cmdbuf, 2, concurrent);
}

static void end_encoding_locked(obj_handle_t encoder)
{
	struct object *eo = get(encoder, K_ENCODER);
	struct wm_kosm_enc *e = eo ? eo->u.kosm_enc : NULL;

	if (!e || e->ended)
		return;
	e->ended = true;
	if (e->cb->open_encoder == encoder)
		e->cb->open_encoder = 0;
	if (e->kind == 0) {
		uint32_t rs = render_stage_mask();
		e->cb->pending_for_render |= rs;
		e->cb->pending_for_compute |= rs;
	} else if (e->sub_ops > 0) {
		e->cb->pending_for_render |= k_compute_stages;
		e->cb->pending_for_compute |= k_compute_stages;
	}
	wm_kosm_stream_emit_hdr(e->cb, KOSM_OP_S_END_ENCODER, 0);
}

void wm_kosm_end_encoding(obj_handle_t encoder)
{
	EnterCriticalSection(&lock);
	end_encoding_locked(encoder);
	LeaveCriticalSection(&lock);
}

static bool append_sync(struct kosm_sync_rec **arr, struct kosm_sync_rec *first, unsigned *cnt, unsigned *cap,
			obj_handle_t event, uint64_t value)
{
	struct object *e = get(event, K_EVENT);

	if (!e || e->u.kosm.subkind != WK_EVENT)
		return false;
	if (*cnt == *cap) {
		struct kosm_sync_rec *more = grow_records(*arr, first, cap, MAX_SYNC_RECS_INIT, sizeof(*more));
		if (!more)
			return false;
		*arr = more;
	}
	(*arr)[*cnt].event_id = e->u.kosm.id;
	(*arr)[*cnt].value = value;
	(*cnt)++;
	return true;
}

void wm_kosm_cb_signal_event(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value)
{
	EnterCriticalSection(&lock);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	if (c && c->u.kosm_cb)
		append_sync(&c->u.kosm_cb->signals, &c->u.kosm_cb->first_signal, &c->u.kosm_cb->signal_count,
			    &c->u.kosm_cb->signal_cap, event, value);
	LeaveCriticalSection(&lock);
}

void wm_kosm_cb_wait_event(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value)
{
	EnterCriticalSection(&lock);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	if (c && c->u.kosm_cb)
		append_sync(&c->u.kosm_cb->waits, &c->u.kosm_cb->first_wait, &c->u.kosm_cb->wait_count,
			    &c->u.kosm_cb->wait_cap, event, value);
	LeaveCriticalSection(&lock);
}

void wm_kosm_cb_commit(obj_handle_t cmdbuf)
{
	EnterCriticalSection(&lock);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	struct wm_kosm_cb *cb = c ? c->u.kosm_cb : NULL;

	if (!cb || cb->committed)
		goto out;
	if (cb->open_encoder)
		end_encoding_locked(cb->open_encoder);
	for (unsigned i = 0; i < cb->wait_count; i++) {
		struct kosm_queue_event r;
		memset(&r, 0, sizeof(r));
		r.hdr = KOSM_HDR(KOSM_OP_QUEUE_WAIT, KOSM_WORDS(r), 0);
		r.event = cb->waits[i].event_id;
		r.value = kosm_u64_make(cb->waits[i].value);
		wm_kosm_ring_write(&r, sizeof(r));
	}
	if (cb->has_work && !cb->failed) {
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_END, 0);
		uint64_t cno = wm_kosm_next_commit_no();
		struct {
			struct kosm_commit c;
			struct kosm_ref ref;
		} cm;
		memset(&cm, 0, sizeof(cm));
		cm.c.hdr = KOSM_HDR(KOSM_OP_COMMIT, KOSM_WORDS(cm), 0);
		cm.c.commit_no = kosm_u64_make(cno);
		cm.ref.region = cb->chunks[0].region;
		cm.ref.offset = cb->chunks[0].offset;
		if (wm_kosm_ring_write(&cm, sizeof(cm)))
			cb->commit_no = cno;
		else
			wm_kosm_fail_cb(cb, "commit ring write failed");
	} else if (!cb->failed) {
		cb->commit_no = wm_kosm_last_commit();
	}
	if (cb->has_work)
		wm_kosm_uncommitted_dec();
	for (unsigned i = 0; i < cb->signal_count; i++) {
		struct kosm_queue_event r;
		memset(&r, 0, sizeof(r));
		r.hdr = KOSM_HDR(KOSM_OP_QUEUE_SIGNAL, KOSM_WORDS(r), 0);
		r.event = cb->signals[i].event_id;
		r.value = kosm_u64_make(cb->signals[i].value);
		wm_kosm_ring_write(&r, sizeof(r));
	}
	cb->committed = true;
	wm_kosm_publish();
	retire_cb_allocations(cb, cb->commit_no ? cb->commit_no : wm_kosm_last_commit());
	wm_kosm_reap();
out:
	LeaveCriticalSection(&lock);
}

void wm_kosm_cb_wait(obj_handle_t cmdbuf)
{
	uint64_t cno = 0;
	bool need = false;

	wm_gaps_lock(2);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	struct wm_kosm_cb *cb = c ? c->u.kosm_cb : NULL;
	if (cb && cb->committed && cb->commit_no && wm_kosm_completed() < cb->commit_no) {
		cno = cb->commit_no;
		need = true;
	}
	LeaveCriticalSection(&lock);

	if (need) {
		wm_kosm_wait_queue(cno, 30000000000ULL);
		wm_gaps_lock(2);
		wm_kosm_reap();
		LeaveCriticalSection(&lock);
	}
}

enum WMTCommandBufferStatus wm_kosm_cb_status(obj_handle_t cmdbuf)
{
	wm_gaps_lock(2);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	struct wm_kosm_cb *cb = c ? c->u.kosm_cb : NULL;
	enum WMTCommandBufferStatus status;

	if (!cb)
		status = WMTCommandBufferStatusNotEnqueued;
	else if (cb->failed || wm_kosm_has_error(NULL, 0))
		status = WMTCommandBufferStatusError;
	else if (!cb->committed)
		status = WMTCommandBufferStatusNotEnqueued;
	else if (!cb->commit_no || wm_kosm_completed() >= cb->commit_no)
		status = WMTCommandBufferStatusCompleted;
	else
		status = WMTCommandBufferStatusCommitted;
	LeaveCriticalSection(&lock);
	return status;
}

static obj_handle_t make_kosm_error(const char *msg)
{
	obj_handle_t h = new_string(msg);

	if (h)
		objects[h].kind = K_ERROR;
	return h;
}

obj_handle_t wm_kosm_cb_error(obj_handle_t cmdbuf)
{
	EnterCriticalSection(&lock);
	struct object *c = get(cmdbuf, K_COMMAND_BUFFER);
	struct wm_kosm_cb *cb = c ? c->u.kosm_cb : NULL;
	char msg[256];
	obj_handle_t h = 0;

	if (!cb)
		goto out;
	if (cb->failed)
		h = make_kosm_error(cb->why);
	else if (wm_kosm_has_error(msg, sizeof(msg)))
		h = make_kosm_error(msg);
out:
	LeaveCriticalSection(&lock);
	return h;
}
