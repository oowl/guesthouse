// SPDX-License-Identifier: MIT
//
// Kosmodrom texture CPU staging, state, shaders, pipelines, sync,
// and object destruction for winemetal.dll (Protocol 1.4).

#include "wm_internal.h"
#include "wm_kosm.h"
#include "kosm_records.h"
#include "helper_libraries.h"

struct helper_cache {
	uint32_t lib_id;
	uint32_t fn_id;
};

static struct helper_cache helper_cache[HELPER_COUNT];

void wm_kosm_texture_cpu_copy(obj_handle_t tex_h, struct WMTOrigin origin, struct WMTSize size,
			      uint64_t level, uint64_t slice, struct WMTMemoryPointer data,
			      uint64_t bytes_per_row, uint64_t bytes_per_image, bool to_texture)
{
	struct object *t = get(tex_h, K_TEXTURE);
	uint32_t fmt, bc, bpp, bw, bh, bpb;
	uint64_t copy_row, rows, depth, bpr, bpi, total;
	struct wm_kosm_slab *slab = NULL;
	uint32_t reg = 0, off = 0, alloc_sz = 0;
	uint64_t gpu = 0;
	void *va = NULL;
	bool own_reg = false;
	uint32_t reg_ser = 0;

	if (!t || !data.ptr || !size.width || !size.height)
		return;
	fmt = t->u.kosm.tex_info.pixel_format;
	bc = wm_kosm_bc_bytes(fmt);
	bpp = wm_kosm_bpp(fmt);
	bw = bc ? 4u : 1u;
	bh = bc ? 4u : 1u;
	bpb = bc ? bc : (bpp ? bpp : 4u);
	copy_row = ((size.width + bw - 1) / bw) * bpb;
	rows = (size.height + bh - 1) / bh;
	depth = size.depth ? size.depth : 1;
	bpr = copy_row;
	bpi = bpr * rows;
	total = bpi * depth;
	if (total <= (2u << 20)) {
		if (!wm_kosm_shared_alloc(total, 256, false, &slab, &reg, &off, &alloc_sz, &gpu, &va))
			return;
	} else {
		if (!wm_kosm_region_alloc_guest(total, false, false, &reg, &reg_ser, &gpu, &va))
			return;
		own_reg = true;
	}
	uint64_t user_bpr = bytes_per_row ? bytes_per_row : copy_row;
	uint64_t user_bpi = bytes_per_image ? bytes_per_image : user_bpr * rows;

	if (to_texture) {
		for (uint64_t z = 0; z < depth; z++)
			for (uint64_t y = 0; y < rows; y++)
				memcpy((uint8_t *)va + z * bpi + y * bpr,
				       (const uint8_t *)data.ptr + z * user_bpi + y * user_bpr,
				       (size_t)copy_row);
	}
	uint32_t sreg = 0, soff = 0, scap = 0;
	uint8_t *sva = NULL;

	if (wm_kosm_stream_chunk_alloc(&sreg, &soff, &scap, (void **)&sva)) {
		uint8_t *p = sva;
		struct kosm_s_begin *sb = (void *)p;
		sb->hdr = KOSM_HDR(KOSM_OP_S_BEGIN, KOSM_WORDS(struct kosm_s_begin), KOSM_STREAM_DIALECT_KK);
		sb->pad = 0;
		p += sizeof(*sb);
		*(uint32_t *)p = KOSM_HDR(KOSM_OP_S_COMPUTE_BEGIN, 1, 0);
		p += 4;
		struct kosm_s_copy_buffer_texture *cp = (void *)p;
		cp->hdr = KOSM_HDR(to_texture ? KOSM_OP_S_COPY_BUFFER_TEXTURE : KOSM_OP_S_COPY_TEXTURE_BUFFER,
				   KOSM_WORDS(struct kosm_s_copy_buffer_texture), 0);
		cp->buffer.region = reg;
		cp->buffer.offset = off;
		cp->stride = (uint32_t)bpr;
		cp->image_2d_bytes = depth > 1 ? (uint32_t)bpi : 0;
		cp->texture = t->u.kosm.id;
		cp->slice = (uint16_t)slice;
		cp->level = (uint16_t)level;
		cp->origin[0] = (uint32_t)origin.x;
		cp->origin[1] = (uint32_t)origin.y;
		cp->origin[2] = (uint32_t)origin.z;
		cp->size[0] = (uint32_t)size.width;
		cp->size[1] = (uint32_t)size.height;
		cp->size[2] = (uint32_t)depth;
		p += sizeof(*cp);
		*(uint32_t *)p = KOSM_HDR(KOSM_OP_S_END_ENCODER, 1, 0);
		p += 4;
		*(uint32_t *)p = KOSM_HDR(KOSM_OP_S_END, 1, 0);
		uint64_t cno = wm_kosm_next_commit_no();
		struct {
			struct kosm_commit c;
			struct kosm_ref ref;
		} cm;
		cm.c.hdr = KOSM_HDR(KOSM_OP_COMMIT, KOSM_WORDS(cm), 0);
		cm.c.pad = 0;
		cm.c.commit_no = kosm_u64_make(cno);
		cm.ref.region = sreg;
		cm.ref.offset = soff;
		if (wm_kosm_ring_write(&cm, sizeof(cm))) {
			wm_kosm_publish();
			wm_kosm_wait_queue(cno, 10000000000ULL);
		}
		wm_kosm_stream_chunk_retire(sreg, soff, scap, cno);
	}
	if (!to_texture) {
		for (uint64_t z = 0; z < depth; z++)
			for (uint64_t y = 0; y < rows; y++)
				memcpy((uint8_t *)data.ptr + z * user_bpi + y * user_bpr,
				       (const uint8_t *)va + z * bpi + y * bpr,
				       (size_t)copy_row);
	}
	if (own_reg)
		wm_kosm_region_free_deferred(reg, reg_ser, wm_kosm_last_commit());
	else
		wm_kosm_shared_free_deferred(slab, off, alloc_sz, wm_kosm_last_commit());
}

obj_handle_t wm_kosm_new_sampler(struct WMTSamplerInfo *info)
{
	uint32_t id = wm_kosm_alloc_id(true);
	uint32_t ser = wm_kosm_next_serial();
	struct kosm_create_sampler r;
	uint64_t val = 0;
	uint32_t st = 0;
	obj_handle_t h;

	if (!id)
		return 0;
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_SAMPLER, KOSM_WORDS(struct kosm_create_sampler), 0);
	r.id = id;
	r.serial = ser;
	r.normalized = info->normalized_coords ? 1 : 0;
	r.address[0] = info->s_address_mode;
	r.address[1] = info->t_address_mode;
	r.address[2] = info->r_address_mode;
	r.border = info->border_color;
	r.min_filter = info->min_filter;
	r.mag_filter = info->mag_filter;
	r.mip_filter = info->mip_filter;
	r.compare = info->compare_function <= 7 ? info->compare_function : 0xff;
	r.max_anisotropy = (uint8_t)(info->max_anisotroy ? (info->max_anisotroy > 16 ? 16 : info->max_anisotroy) : 1);
	r.lod_min = info->lod_min_clamp >= 0.0f ? info->lod_min_clamp : 0.0f;
	r.lod_max = info->lod_max_clamp >= r.lod_min ? info->lod_max_clamp : r.lod_min;
	if (!wm_kosm_ring_write(&r, sizeof(r)) ||
	    !wm_kosm_wait_value(id, ser, &val, &st) || st != 0) {
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	h = new_object(K_SAMPLER);
	if (!h) {
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_SAMPLER;
	objects[h].u.kosm.id = id;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.resource_id = val;
	info->gpu_resource_id = val;
	return h;
}

obj_handle_t wm_kosm_new_depth_stencil(const struct WMTDepthStencilInfo *info)
{
	uint32_t id = wm_kosm_alloc_id(false);
	uint32_t arg = (info->front_stencil.enabled ? 1u : 0u) |
		       (info->back_stencil.enabled ? 2u : 0u);
	struct kosm_create_depth_stencil r;
	obj_handle_t h;

	if (!id)
		return 0;
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_DEPTH_STENCIL,
			 KOSM_WORDS(struct kosm_create_depth_stencil), arg);
	r.id = id;
	r.depth_compare = info->depth_compare_function;
	r.depth_write = info->depth_write_enabled ? 1 : 0;
	if (info->front_stencil.enabled) {
		r.front.fail = info->front_stencil.stencil_fail_op;
		r.front.depth_fail = info->front_stencil.depth_fail_op;
		r.front.pass = info->front_stencil.depth_stencil_pass_op;
		r.front.compare = info->front_stencil.stencil_compare_function;
		r.front.read_mask = info->front_stencil.read_mask;
		r.front.write_mask = info->front_stencil.write_mask;
	}
	if (info->back_stencil.enabled) {
		r.back.fail = info->back_stencil.stencil_fail_op;
		r.back.depth_fail = info->back_stencil.depth_fail_op;
		r.back.pass = info->back_stencil.depth_stencil_pass_op;
		r.back.compare = info->back_stencil.stencil_compare_function;
		r.back.read_mask = info->back_stencil.read_mask;
		r.back.write_mask = info->back_stencil.write_mask;
	}
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(id);
		return 0;
	}
	h = new_object(K_DEPTH_STENCIL);
	if (!h) {
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_DEPTH_STENCIL;
	objects[h].u.kosm.id = id;
	objects[h].u.kosm.owns_id = true;
	return h;
}

static uint64_t fnv1a_64(const void *data, size_t len)
{
	const uint8_t *p = data;
	uint64_t h = 0xcbf29ce484222325ULL;

	while (len--)
		h = (h ^ *p++) * 0x100000001b3ULL;
	return h;
}

static bool has_bytes(const void *hay, size_t hay_len, const char *needle)
{
	size_t nlen = strlen(needle);
	const unsigned char *p = hay;

	if (!nlen || hay_len < nlen)
		return false;
	for (size_t i = 0; i <= hay_len - nlen; i++)
		if (p[i] == (unsigned char)needle[0] && memcmp(p + i, needle, nlen) == 0)
			return true;
	return false;
}

static bool send_create_library(const void *bytes, uint32_t size, uint32_t *id_out)
{
	uint32_t id = wm_kosm_alloc_id(false);
	uint32_t reg = 0, off = 0;
	uint64_t hash = fnv1a_64(bytes, size);
	struct kosm_create_library r;

	if (!id)
		return false;
	if (!wm_kosm_stage_blob(bytes, size, &reg, &off)) {
		wm_kosm_free_id(id);
		return false;
	}
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_LIBRARY, KOSM_WORDS(struct kosm_create_library),
			 KOSM_LIBRARY_METALLIB);
	r.id = id;
	r.blob.region = reg;
	r.blob.offset = off;
	r.size = size;
	r.hash_lo = (uint32_t)hash;
	r.hash_hi = (uint32_t)(hash >> 32);
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(id);
		return false;
	}
	*id_out = id;
	return true;
}

static bool send_create_function(uint32_t lib_id, const char *name, uint32_t *id_out)
{
	uint32_t id = wm_kosm_alloc_id(false);
	size_t nlen = name ? strlen(name) + 1 : 0;
	uint32_t words;
	uint32_t buf[64];

	if (!id || !name || nlen < 2 || nlen > 128) {
		if (id)
			wm_kosm_free_id(id);
		return false;
	}
	words = KOSM_WORDS(struct kosm_create_function) + (uint32_t)((nlen + 3) / 4);
	memset(buf, 0, words * 4);
	struct kosm_create_function *f = (struct kosm_create_function *)buf;

	f->hdr = KOSM_HDR(KOSM_OP_CREATE_FUNCTION, words, 0);
	f->id = id;
	f->library = lib_id;
	f->name_bytes = (uint32_t)nlen;
	memcpy(f + 1, name, nlen);
	if (!wm_kosm_ring_write(buf, words * 4)) {
		wm_kosm_free_id(id);
		return false;
	}
	*id_out = id;
	return true;
}

obj_handle_t wm_kosm_new_library(obj_handle_t data, obj_handle_t *err_out)
{
	struct object *d = get(data, K_DATA);
	obj_handle_t h = 0;

	if (!d) {
		set_error(err_out, "newLibrary: no data");
		return 0;
	}
	if (d->u.data.length == 0) {
		h = new_object(K_LIBRARY);
		if (h) {
			objects[h].u.kosm.subkind = WK_LIBRARY;
			objects[h].u.kosm.placeholder = true;
		}
		return h;
	}
	uint32_t lid = 0;

	if (!send_create_library(d->u.data.data, (uint32_t)d->u.data.length, &lid)) {
		set_error(err_out, "newLibrary: failed to queue library");
		return 0;
	}
	h = new_object(K_LIBRARY);
	if (!h) {
		wm_kosm_defer_id_destroy(lid, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_LIBRARY;
	objects[h].u.kosm.id = lid;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.persistent_compute =
		has_bytes(d->u.data.data, (size_t)d->u.data.length, "air.load.device_coherent") &&
		has_bytes(d->u.data.data, (size_t)d->u.data.length, "air.wg.barrier") &&
		!has_bytes(d->u.data.data, (size_t)d->u.data.length, "threadgroup_position_in_grid") &&
		!has_bytes(d->u.data.data, (size_t)d->u.data.length, "thread_position_in_grid");
	objects[h].u.kosm.pixel_order =
		has_bytes(d->u.data.data, (size_t)d->u.data.length, "dxmt.rov.per_pixel");
	return h;
}

obj_handle_t wm_kosm_new_function(obj_handle_t library, const char *name)
{
	struct object *l = get(library, K_LIBRARY);
	obj_handle_t h = 0;

	if (!l || l->u.kosm.subkind != WK_LIBRARY || !name)
		return 0;
	if (l->u.kosm.placeholder) {
		unsigned i;

		for (i = 0; i < HELPER_COUNT; i++)
			if (!strcmp(helper_names[i], name))
				break;
		h = new_object(K_FUNCTION);
		if (!h)
			return 0;
		objects[h].u.kosm.subkind = WK_FUNCTION;
		if (i < HELPER_COUNT) {
			if (!helper_cache[i].fn_id) {
				uint32_t lid = 0, fid = 0;
				if (send_create_library(helper_bytes[i], (uint32_t)helper_sizes[i], &lid) &&
				    send_create_function(lid, name, &fid)) {
					helper_cache[i].lib_id = lid;
					helper_cache[i].fn_id = fid;
				}
			}
			if (helper_cache[i].fn_id) {
				objects[h].u.kosm.id = helper_cache[i].fn_id;
				objects[h].u.kosm.owns_id = false;
				return h;
			}
		}
		objects[h].u.kosm.placeholder = true;
		snprintf(objects[h].u.kosm.placeholder_name,
			 sizeof(objects[h].u.kosm.placeholder_name), "%s", name);
		return h;
	}
	uint32_t fid = 0;

	if (!send_create_function(l->u.kosm.id, name, &fid))
		return 0;
	h = new_object(K_FUNCTION);
	if (!h) {
		wm_kosm_defer_id_destroy(fid, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_FUNCTION;
	objects[h].u.kosm.id = fid;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.persistent_compute = l->u.kosm.persistent_compute;
	objects[h].u.kosm.pixel_order = l->u.kosm.pixel_order;
	return h;
}

// Rasterizer ordered views of a shader that runs once a pixel, on a multisampled
// target: the host GPU runs such a shader for more than one of the pixel's
// samples, so what it adds up would be wrong. No pipeline then, rather than a
// wrong picture. A shader that runs for each sample is ordered by sample.
static bool ordered_views_refused(const struct object *fs, uint32_t samples, obj_handle_t *err_out)
{
	if (!fs || !fs->u.kosm.pixel_order || samples <= 1)
		return false;
	pvg_log("pipeline refused: rasterizer ordered views at pixel frequency with %u samples", samples);
	set_error(err_out, "rasterizer ordered views at pixel frequency on a multisampled target");
	return true;
}

obj_handle_t wm_kosm_new_compute_pipeline(const struct WMTComputePipelineInfo *info, obj_handle_t *err_out)
{
	struct object *f = get(info->compute_function, K_FUNCTION);
	obj_handle_t h;

	if (!f || f->u.kosm.subkind != WK_FUNCTION) {
		set_error(err_out, "newComputePipelineState: no function");
		return 0;
	}
	if (f->u.kosm.placeholder) {
		h = new_object(K_PLACEHOLDER);
		if (h)
			snprintf(objects[h].u.placeholder_name, sizeof(objects[h].u.placeholder_name),
				 "%s", f->u.kosm.placeholder_name);
		return h;
	}
	uint32_t pid = wm_kosm_alloc_id(false);
	struct kosm_create_compute_pipeline r;

	if (!pid) {
		set_error(err_out, "newComputePipelineState: out of kosm ids");
		return 0;
	}
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_COMPUTE_PIPELINE,
			 KOSM_WORDS(struct kosm_create_compute_pipeline), 0);
	r.id = pid;
	r.function = f->u.kosm.id;
	r.max_threads = 0;
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(pid);
		set_error(err_out, "newComputePipelineState: ring write failed");
		return 0;
	}
	h = new_object(K_COMPUTE_PIPELINE);
	if (!h) {
		wm_kosm_defer_id_destroy(pid, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_COMPUTE_PIPELINE;
	objects[h].u.kosm.id = pid;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.persistent_compute = f->u.kosm.persistent_compute;
	return h;
}

static void fill_kosm_color_blend(const struct WMTColorAttachmentBlendInfo colors[8],
				  enum WMTPixelFormat depth_fmt,
				  enum WMTPixelFormat stencil_fmt,
				  uint16_t color_out[KOSM_MAX_COLOR],
				  struct kosm_blend blend_out[KOSM_MAX_COLOR],
				  bool *blending_out)
{
	bool any_target = false, blending = false;

	for (unsigned i = 0; i < KOSM_MAX_COLOR; i++) {
		const struct WMTColorAttachmentBlendInfo *c = &colors[i];

		if (!c->pixel_format)
			continue;
		any_target = true;
		color_out[i] = (uint16_t)wm_base_format(c->pixel_format);
		blend_out[i].pad = c->write_mask & 0xfu;
		if (c->blending_enabled) {
			blending = true;
			blend_out[i].enabled = 1;
			blend_out[i].src_rgb = c->src_rgb_blend_factor;
			blend_out[i].dst_rgb = c->dst_rgb_blend_factor;
			blend_out[i].op_rgb = c->rgb_blend_operation;
			blend_out[i].src_alpha = c->src_alpha_blend_factor;
			blend_out[i].dst_alpha = c->dst_alpha_blend_factor;
			blend_out[i].op_alpha = c->alpha_blend_operation;
		}
	}
	if (!any_target && !wm_depth_format(depth_fmt) && !wm_stencil_format(stencil_fmt)) {
		color_out[0] = WMTPixelFormatR8Unorm;
		blend_out[0].pad = 0;
	}
	*blending_out = blending;
}

bool wm_kosm_has_logic_op(void)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();
	return dp && (dp->caps.features & KOSM_FEATURE_LOGIC_OP) != 0;
}

static bool pipeline_logic_arg(bool enabled, enum WMTLogicOperation op,
			       uint32_t *arg, obj_handle_t *err_out)
{
	if (!enabled)
		return true;
	if (op > WMTLogicOperationOrInverted || !wm_kosm_has_logic_op()) {
		set_error(err_out, "unsupported pipeline logic operation");
		return false;
	}
	*arg |= KOSM_PL_LOGIC_ENABLE | ((uint32_t)op << KOSM_PL_LOGIC_SHIFT);
	return true;
}

obj_handle_t wm_kosm_new_render_pipeline(const struct WMTRenderPipelineInfo *info, obj_handle_t *err_out)
{
	struct object *vs = get(info->vertex_function, K_FUNCTION);
	struct object *fs = info->fragment_function ? get(info->fragment_function, K_FUNCTION) : NULL;
	struct kosm_create_render_pipeline r;
	bool blending = false;
	uint32_t pid;
	obj_handle_t h;

	if (vs && vs->u.kosm.placeholder) {
		h = new_object(K_PLACEHOLDER);
		if (h)
			snprintf(objects[h].u.placeholder_name, sizeof(objects[h].u.placeholder_name),
				 "%s", vs->u.kosm.placeholder_name);
		return h;
	}
	if (!vs || vs->u.kosm.subkind != WK_FUNCTION || (info->fragment_function && (!fs || fs->u.kosm.placeholder))) {
		set_error(err_out, "newRenderPipelineState: missing function");
		return 0;
	}
	if (ordered_views_refused(fs, info->raster_sample_count, err_out))
		return 0;
	uint32_t arg = KOSM_PL_WRITE_MASK;
	if (info->logic_operation_enabled && info->alpha_to_coverage_enabled)
		arg |= KOSM_PL_ALPHA_TO_COVERAGE;
	if (!pipeline_logic_arg(info->logic_operation_enabled, info->logic_operation, &arg, err_out))
		return 0;
	bool multi_draw = info->support_indirect_command_buffers && wm_kosm_multi_draw();
	if (multi_draw)
		arg |= KOSM_PL_MULTI_DRAW;
	pid = wm_kosm_alloc_id(false);
	if (!pid) {
		set_error(err_out, "newRenderPipelineState: out of kosm ids");
		return 0;
	}
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_RENDER_PIPELINE,
			 KOSM_WORDS(struct kosm_create_render_pipeline), arg);
	r.id = pid;
	r.vertex = vs->u.kosm.id;
	r.fragment = fs ? fs->u.kosm.id : 0;
	r.topology_class = (uint8_t)info->input_primitive_topology;
	r.raster_samples = info->raster_sample_count ? info->raster_sample_count : 1;
	r.rasterization = info->rasterization_enabled ? 1 : 0;
	r.depth_format = (uint16_t)wm_depth_format(info->depth_pixel_format);
	r.stencil_format = (uint16_t)wm_stencil_format(info->stencil_pixel_format);
	fill_kosm_color_blend(info->colors, info->depth_pixel_format, info->stencil_pixel_format,
			      r.color_format, r.blend, &blending);
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(pid);
		set_error(err_out, "newRenderPipelineState: ring write failed");
		return 0;
	}
	h = new_object(K_RENDER_PIPELINE);
	if (!h) {
		wm_kosm_defer_id_destroy(pid, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_RENDER_PIPELINE;
	objects[h].u.kosm.id = pid;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.blending = blending;
	objects[h].u.kosm.multi_draw = multi_draw;
	return h;
}

obj_handle_t wm_kosm_new_mesh_render_pipeline(const struct WMTMeshRenderPipelineInfo *info, obj_handle_t *err_out)
{
	struct object *os = info->object_function ? get(info->object_function, K_FUNCTION) : NULL;
	struct object *ms = info->mesh_function ? get(info->mesh_function, K_FUNCTION) : NULL;
	struct object *fs = info->fragment_function ? get(info->fragment_function, K_FUNCTION) : NULL;
	struct kosm_create_mesh_pipeline r;
	bool blending = false;
	uint32_t pid, arg;
	obj_handle_t h;

	if (!ms || ms->u.kosm.subkind != WK_FUNCTION || ms->u.kosm.placeholder ||
	    (info->object_function && (!os || os->u.kosm.subkind != WK_FUNCTION || os->u.kosm.placeholder)) ||
	    (info->fragment_function && (!fs || fs->u.kosm.subkind != WK_FUNCTION || fs->u.kosm.placeholder))) {
		set_error(err_out, "newMeshRenderPipelineState: missing function");
		return 0;
	}
	if (ordered_views_refused(fs, info->raster_sample_count, err_out))
		return 0;
	arg = KOSM_PL_WRITE_MASK;
	if (!pipeline_logic_arg(info->logic_operation_enabled, info->logic_operation, &arg, err_out))
		return 0;
	pid = wm_kosm_alloc_id(false);
	if (!pid) {
		set_error(err_out, "newMeshRenderPipelineState: out of kosm ids");
		return 0;
	}
	if (info->object_tgsize_is_multiple_of_sgwidth)
		arg |= 2u;
	if (info->mesh_tgsize_is_multiple_of_sgwidth)
		arg |= 4u;
	if (info->alpha_to_coverage_enabled)
		arg |= KOSM_PL_ALPHA_TO_COVERAGE;
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_MESH_PIPELINE,
			 KOSM_WORDS(struct kosm_create_mesh_pipeline), arg);
	r.id = pid;
	r.object_fn = os ? os->u.kosm.id : 0;
	r.mesh_fn = ms->u.kosm.id;
	if (info->logic_operation_enabled) {
		r.logic_depth = (uint8_t)wm_depth_format(info->depth_pixel_format);
		r.logic_stencil = (uint8_t)wm_stencil_format(info->stencil_pixel_format);
	}
	r.fragment_fn = fs ? fs->u.kosm.id : 0;
	r.payload_bytes = info->payload_memory_length;
	r.raster_samples = info->raster_sample_count ? info->raster_sample_count : 1;
	r.rasterization = info->rasterization_enabled ? 1 : 0;
	fill_kosm_color_blend(info->colors, info->depth_pixel_format, info->stencil_pixel_format,
			      r.color_format, r.blend, &blending);
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(pid);
		set_error(err_out, "newMeshRenderPipelineState: ring write failed");
		return 0;
	}
	h = new_object(K_RENDER_PIPELINE);
	if (!h) {
		wm_kosm_defer_id_destroy(pid, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_RENDER_PIPELINE;
	objects[h].u.kosm.id = pid;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.blending = blending;
	return h;
}

obj_handle_t wm_kosm_new_counter_heap(uint32_t count)
{
	uint32_t id = wm_kosm_alloc_id(false);
	struct kosm_create_counter_heap r;
	obj_handle_t h;

	if (!id || !count)
		return 0;
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_COUNTER_HEAP,
			 KOSM_WORDS(struct kosm_create_counter_heap), 0);
	r.id = id;
	r.count = count;
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(id);
		return 0;
	}
	h = new_object(K_COUNTER_HEAP);
	if (!h) {
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_COUNTER_HEAP;
	objects[h].u.kosm.id = id;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.size = count;
	return h;
}

bool wm_kosm_has_mesh(void)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();
	return dp && wm_kosm_version() >= ((KOSM_VERSION_MAJOR << 16) | 10u) &&
	       (dp->caps.features & KOSM_FEATURE_MESH) != 0 &&
	       wm_kosm_os_table() && wm_kosm_ms_table();
}

// The fewest draws of an ExecuteIndirect to hand over in one record, 0 for
// none: the Mac does not take it, or RUXN_MULTI_DRAW=0. RUXN_MULTI_DRAW=N
// sets another least number. With few draws single records cost less.
uint32_t wm_kosm_multi_draw(void)
{
	static LONG least = -1;
	const struct kosm_device_page *dp = wm_kosm_device_page();

	if (!dp || !(dp->caps.features & KOSM_FEATURE_MULTI_DRAW))
		return 0;
	if (least < 0) {
		char value[16];
		DWORD n = GetEnvironmentVariableA("RUXN_MULTI_DRAW", value, sizeof(value));
		long v = n && n < sizeof(value) ? strtol(value, NULL, 10) : 32;

		least = v < 0 || v > (long)KOSM_MULTI_COMMIT_MOST ? 32 : v;
		pvg_log("kosm: indirect draws in one record from %ld on", (long)least);
	}
	return (uint32_t)least;
}

bool wm_kosm_has_timestamps(void)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();
	return dp && wm_kosm_version() >= ((KOSM_VERSION_MAJOR << 16) | 10u) &&
	       (dp->caps.features & KOSM_FEATURE_TIMESTAMPS) != 0;
}

uint64_t wm_kosm_timestamp_frequency(void)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();
	if (!dp || !dp->caps.timestamp_frequency)
		return 1000000000ull;
	return dp->caps.timestamp_frequency;
}

bool wm_kosm_clock_calibration(uint64_t *gpu_ts, uint64_t *cpu_qpc)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();
	LARGE_INTEGER qpc, qpf;
	uint32_t seq1, seq2;
	uint64_t host_c, gpu, cnt_freq, ts_freq;
	int64_t off;

	if (!dp || !gpu_ts || !cpu_qpc)
		return false;
	ts_freq = dp->caps.timestamp_frequency;
	if (!ts_freq)
		return false;
	for (;;) {
		seq1 = __atomic_load_n(&dp->clock_seq, __ATOMIC_ACQUIRE);
		if (seq1 & 1u)
			continue;
		host_c = dp->host_counter;
		gpu = dp->gpu_ts;
		off = dp->counter_offset;
		cnt_freq = dp->counter_frequency;
		__atomic_thread_fence(__ATOMIC_ACQUIRE);
		seq2 = __atomic_load_n(&dp->clock_seq, __ATOMIC_ACQUIRE);
		if (seq1 == seq2 && seq1 != 0)
			break;
	}
	if (!cnt_freq)
		return false;
	QueryPerformanceCounter(&qpc);
	QueryPerformanceFrequency(&qpf);
	uint64_t guest_c = (uint64_t)qpc.QuadPart;
#if defined(__aarch64__) || defined(_M_ARM64)
	__asm__ volatile("mrs %0, cntvct_el0" : "=r"(guest_c));
#else
	if (qpf.QuadPart > 0 && (uint64_t)qpf.QuadPart != cnt_freq) {
		int64_t q = (int64_t)guest_c / qpf.QuadPart;
		int64_t r = (int64_t)guest_c % qpf.QuadPart;
		guest_c = (uint64_t)(q * (int64_t)cnt_freq + (r * (int64_t)cnt_freq) / qpf.QuadPart);
	}
#endif
	int64_t delta = (int64_t)(guest_c + (uint64_t)off - host_c);
	int64_t dq = delta / (int64_t)cnt_freq;
	int64_t dr = delta % (int64_t)cnt_freq;
	int64_t scaled = dq * (int64_t)ts_freq + (dr * (int64_t)ts_freq) / (int64_t)cnt_freq;
	*gpu_ts = (uint64_t)((int64_t)gpu + scaled);
	*cpu_qpc = (uint64_t)qpc.QuadPart;
	return true;
}

obj_handle_t wm_kosm_new_shared_event(void)
{
	uint32_t id = wm_kosm_alloc_id(false);
	uint32_t slot = wm_kosm_alloc_event_slot();
	struct kosm_create_sync r;
	obj_handle_t h;

	if (!id || slot == UINT32_MAX) {
		if (id)
			wm_kosm_free_id(id);
		return 0;
	}
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_SYNC, KOSM_WORDS(struct kosm_create_sync),
			 KOSM_SYNC_SHARED_EVENT);
	r.id = id;
	r.slot = slot;
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(id);
		return 0;
	}
	wm_kosm_publish();
	h = new_object(K_EVENT);
	if (!h) {
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_EVENT;
	objects[h].u.kosm.id = id;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.event_slot = slot;
	objects[h].u.kosm.event_value = 0;
	return h;
}

uint64_t wm_kosm_shared_event_value(obj_handle_t event)
{
	struct object *e = get(event, K_EVENT);

	if (!e || e->u.kosm.subkind != WK_EVENT)
		return 0;
	uint64_t v = wm_kosm_read_event(e->u.kosm.event_slot);

	return v > e->u.kosm.event_value ? v : e->u.kosm.event_value;
}

void wm_kosm_shared_event_signal(obj_handle_t event, uint64_t value)
{
	struct object *e = get(event, K_EVENT);
	struct kosm_event_set r;

	if (!e || e->u.kosm.subkind != WK_EVENT)
		return;
	if (value > e->u.kosm.event_value)
		e->u.kosm.event_value = value;
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_EVENT_SET, KOSM_WORDS(struct kosm_event_set), 0);
	r.event = e->u.kosm.id;
	r.value = kosm_u64_make(value);
	wm_kosm_ring_write(&r, sizeof(r));
	wm_kosm_publish();
}

bool wm_kosm_shared_event_lookup(obj_handle_t event, uint32_t *slot_out, uint64_t *val_out)
{
	struct object *e = get(event, K_EVENT);

	if (!e || e->u.kosm.subkind != WK_EVENT)
		return false;
	uint64_t v = wm_kosm_read_event(e->u.kosm.event_slot);

	if (e->u.kosm.event_value > v)
		v = e->u.kosm.event_value;
	*slot_out = e->u.kosm.event_slot;
	if (val_out)
		*val_out = v;
	return true;
}

bool wm_kosm_shared_event_wait(obj_handle_t event, uint64_t value, uint64_t timeout_ms)
{
	struct object *e = get(event, K_EVENT);

	if (!e || e->u.kosm.subkind != WK_EVENT)
		return false;
	return wm_kosm_wait_event(e->u.kosm.event_slot, value, timeout_ms);
}

void wm_kosm_shared_event_bind_win32(obj_handle_t event, void *nt_event_handle, uint64_t at_value)
{
	struct object *e = get(event, K_EVENT);

	if (!e || e->u.kosm.subkind != WK_EVENT || !nt_event_handle)
		return;
	if (wm_kosm_shared_event_value(event) >= at_value) {
		SetEvent((HANDLE)nt_event_handle);
		return;
	}
	wm_kosm_bind_event(e->u.kosm.event_slot, at_value, (HANDLE)nt_event_handle);
}

obj_handle_t wm_kosm_new_fence(void)
{
	uint32_t id = wm_kosm_alloc_id(false);
	struct kosm_create_sync r;
	obj_handle_t h;

	if (!id)
		return 0;
	memset(&r, 0, sizeof(r));
	r.hdr = KOSM_HDR(KOSM_OP_CREATE_SYNC, KOSM_WORDS(struct kosm_create_sync),
			 KOSM_SYNC_FENCE);
	r.id = id;
	if (!wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(id);
		return 0;
	}
	h = new_object(K_FENCE);
	if (!h) {
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_FENCE;
	objects[h].u.kosm.id = id;
	objects[h].u.kosm.owns_id = true;
	return h;
}

obj_handle_t wm_kosm_destroy_object(obj_handle_t h)
{
	struct object *o = &objects[h];
	struct wm_kosm_obj *k = &o->u.kosm;
	uint64_t after = wm_kosm_destroy_commit_no();
	obj_handle_t over = 0;

	if (o->kind == K_COMMAND_BUFFER) {
		wm_kosm_free_cb(o->u.kosm_cb);
		o->u.kosm_cb = NULL;
		return 0;
	}
	if (o->kind == K_ENCODER) {
		wm_kosm_free_enc(o->u.kosm_enc);
		o->u.kosm_enc = NULL;
		return 0;
	}
	switch (k->subkind) {
	case WK_HEAP:
		if (k->placed_views)
			wm_kosm_placed_flush(k->id);
		if (k->owns_id && k->id)
			wm_kosm_defer_id_destroy(k->id, after);
		if (k->slab)
			wm_kosm_shared_free_deferred(k->slab, k->slab_offset, k->slab_alloc_size, after);
		else if (k->own_region && k->region_id)
			wm_kosm_region_free_deferred(k->region_id, k->region_serial, after);
		break;
	case WK_BUFFER:
		if (k->owns_id && k->id && !(k->placed_views && wm_kosm_placed_return(k, after)))
			wm_kosm_defer_id_destroy(k->id, after);
		if (k->helper_lib_id)
			wm_kosm_defer_id_destroy(k->helper_lib_id, after);
		if (k->slab)
			wm_kosm_shared_free_deferred(k->slab, k->slab_offset,
						     k->slab_alloc_size, after);
		else if (k->is_private && k->slab_alloc_size && k->region_id)
			wm_kosm_priv_free_deferred(k->region_id, k->slab_offset,
						   k->slab_alloc_size, after);
		else if (k->own_region && k->region_id)
			wm_kosm_region_free_deferred(k->region_id, k->region_serial, after);
		over = k->over;
		break;
	case WK_TEXTURE:
		if (k->owns_id && k->id)
			wm_kosm_defer_id_destroy(k->id, after);
		if (k->is_surface) {
			if (k->region_id)
				wm_kosm_region_free_deferred(k->region_id, k->region_serial, after);
			if (k->surf_handle)
				wm_surface_release(k->surf_handle);
		}
		over = k->over;
		break;
	case WK_SAMPLER:
	case WK_DEPTH_STENCIL:
	case WK_LIBRARY:
	case WK_FUNCTION:
	case WK_RENDER_PIPELINE:
	case WK_COMPUTE_PIPELINE:
	case WK_EVENT:
	case WK_FENCE:
	case WK_COUNTER_HEAP:
		if (k->owns_id && k->id)
			wm_kosm_defer_id_destroy(k->id, after);
		break;
	default:
		break;
	}
	return over;
}
