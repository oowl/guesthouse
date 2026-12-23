/* SPDX-License-Identifier: MIT */
/*
 * AV1: the headers written anew. VA-API hands over a frame's tiles and what a
 * decoder has to know of its headers, but not the headers. Nearly all of what
 * is missing a writer may choose for itself. Two things it has to keep track of:
 *
 * - What a header says only by its difference to an earlier frame (the global
 *   motion) or repeats of one (order hints) is kept for every frame that later
 *   ones may use.
 * - The reference slots a frame goes to. The application says which pictures it
 *   still has when the next frame comes, not which this one replaces. So the
 *   slots of the host's decoder are given out here: a picture goes to one whose
 *   own is not needed any more. When all eight are still needed, it is decoded
 *   without a slot, and once more, now with one, in front of the next frame,
 *   if that still has it.
 *
 * Included by kosm_drv_video.c after kosm_vdec_bitstream.h.
 */
#ifndef KOSM_VDEC_AV1_H
#define KOSM_VDEC_AV1_H

#define AV1_SLOTS	8u
#define AV1_REFS	7u
#define AV1_NO_SLOT	AV1_SLOTS
#define AV1_NO_PRIMARY	7u
#define AV1_MAX_TILES	64u	/* in a row or a column */

enum { AV1_KEY = 0, AV1_INTER = 1, AV1_INTRA_ONLY = 2, AV1_SWITCH = 3 };

/* What later frames' headers need of a decoded picture. */
struct kosm_av1_picture {
	VASurfaceID surface;		/* 0: none; the ids of this driver begin higher */
	uint8_t order_hint;
	int32_t gm[AV1_REFS][6];
};

struct kosm_av1 {
	struct kosm_av1_picture slots[AV1_SLOTS];
	/* The sequence header, and the largest picture it has room for. */
	uint8_t seq[32];
	size_t seq_len;
	uint32_t max_w, max_h;
	/* The last frame when no slot was free for it, and where its header
	 * says the slots. */
	struct bs_writer waiting;
	size_t waiting_slots_at;
	struct kosm_av1_picture waiting_picture;
};

/* A tile's place in the data the application gave. */
struct av1_tile {
	const uint8_t *data;
	uint32_t size;
};

/* Every reference is forgotten: the next frame that can be decoded needs none. */
static void av1_forget(struct kosm_av1 *a) {
	bs_free(&a->waiting);
	memset(a, 0, sizeof(*a));
}

/* =========================================================================
 * Slots
 * ========================================================================= */

static uint32_t av1_slot_of(const struct kosm_av1 *a, VASurfaceID surface) {
	uint32_t i = 0;
	while (i < AV1_SLOTS && (!surface || a->slots[i].surface != surface)) i++;
	return i;
}

static bool av1_in_map(const VADecPictureParameterBufferAV1 *p, VASurfaceID surface) {
	for (uint32_t i = 0; i < AV1_SLOTS; i++)
		if (p->ref_frame_map[i] == surface) return true;
	return false;
}

/* A slot without a picture the application still has, or with a second copy of one. */
static uint32_t av1_free_slot(const struct kosm_av1 *a, const VADecPictureParameterBufferAV1 *p) {
	uint32_t i = 0;
	while (i < AV1_SLOTS && a->slots[i].surface && av1_in_map(p, a->slots[i].surface) &&
	       av1_slot_of(a, a->slots[i].surface) == i)
		i++;
	return i;
}

/* =========================================================================
 * Parts of the headers (names and numbers as in the AV1 specification)
 * ========================================================================= */

static void av1_put_su(struct bs_writer *w, int bits, int32_t v) {
	bs_put_bits(w, bits, (uint32_t)v & ((1u << bits) - 1u));
}

/* ns(n): a value below n in as few bits as that takes. */
static void av1_put_ns(struct bs_writer *w, uint32_t n, uint32_t v) {
	int bits = 0;
	while (n >> bits) bits++;
	const uint32_t m = (1u << bits) - n;
	if (v < m) bs_put_bits(w, bits - 1, v);
	else bs_put_bits(w, bits, v + m);
}

static void av1_put_delta_q(struct bs_writer *w, int32_t v) {
	bs_put_bit(w, v != 0);
	if (v) av1_put_su(w, 7, v);
}

static void av1_put_leb128(struct bs_writer *w, size_t v) {
	do {
		bs_put_byte(w, (uint8_t)((v & 0x7fu) | (v > 0x7f ? 0x80u : 0u)));
		v >>= 7;
	} while (v);
}

static int av1_bits_for(uint32_t v) {
	int bits = 1;
	while (v >> bits) bits++;
	return bits;
}

/* The least k with blk << k >= target. */
static uint32_t av1_log2_up(uint32_t blk, uint32_t target) {
	uint32_t k = 0;
	while ((blk << k) < target) k++;
	return k;
}

static uint32_t av1_hint_bits(const VADecPictureParameterBufferAV1 *p) {
	return p->seq_info_fields.fields.enable_order_hint ? (p->order_hint_bits_minus_1 & 7u) + 1u : 0;
}

/* How far a comes after b. */
static int32_t av1_distance(const VADecPictureParameterBufferAV1 *p, uint32_t a, uint32_t b) {
	const uint32_t bits = av1_hint_bits(p);
	if (!bits) return 0;
	const int32_t m = 1 << (bits - 1u), d = (int32_t)a - (int32_t)b;
	return (d & (m - 1)) - (d & m);
}

/* An OBU with its size, around a payload of whole bytes. */
static void av1_put_obu(struct bs_writer *w, uint32_t type, const struct bs_writer *payload) {
	bs_put_byte(w, (uint8_t)(type << 3 | 2u));
	av1_put_leb128(w, payload->len);
	bs_put_raw_bytes(w, payload->buf, payload->len);
	w->oom |= payload->oom;
}

/* The tools that a frame says itself whether it uses them are on. The range is
 * limited whatever the stream's is: the host's decoder converts nothing then,
 * and the application knows what the samples mean. */
static void av1_sequence(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p, uint32_t max_w,
			 uint32_t max_h) {
	struct bs_writer s;
	bs_init(&s);
	bs_put_bits(&s, 3, 0);			/* seq_profile */
	bs_put_bits(&s, 2, 0);			/* still_picture, reduced_still_picture_header */
	bs_put_bits(&s, 2, 0);			/* timing_info, initial_display_delay */
	bs_put_bits(&s, 5, 0);			/* one operating point, */
	bs_put_bits(&s, 12, 0);			/* of everything */
	bs_put_bits(&s, 5, 19);			/* level 6.3 */
	bs_put_bit(&s, 0);			/* main tier */
	const int w_bits = av1_bits_for(max_w - 1u), h_bits = av1_bits_for(max_h - 1u);
	bs_put_bits(&s, 4, (uint32_t)w_bits - 1u);
	bs_put_bits(&s, 4, (uint32_t)h_bits - 1u);
	bs_put_bits(&s, w_bits, max_w - 1u);
	bs_put_bits(&s, h_bits, max_h - 1u);
	bs_put_bit(&s, 0);			/* frame_id_numbers_present_flag */
	bs_put_bit(&s, p->seq_info_fields.fields.use_128x128_superblock);
	bs_put_bit(&s, p->seq_info_fields.fields.enable_filter_intra);
	bs_put_bit(&s, p->seq_info_fields.fields.enable_intra_edge_filter);
	bs_put_bit(&s, p->seq_info_fields.fields.enable_interintra_compound);
	bs_put_bit(&s, p->seq_info_fields.fields.enable_masked_compound);
	bs_put_bit(&s, 1);			/* enable_warped_motion */
	bs_put_bit(&s, p->seq_info_fields.fields.enable_dual_filter);
	bs_put_bit(&s, p->seq_info_fields.fields.enable_order_hint);
	if (p->seq_info_fields.fields.enable_order_hint) {
		bs_put_bit(&s, p->seq_info_fields.fields.enable_jnt_comp);
		bs_put_bit(&s, 1);		/* enable_ref_frame_mvs */
	}
	bs_put_bit(&s, 1);			/* seq_choose_screen_content_tools */
	bs_put_bit(&s, 1);			/* seq_choose_integer_mv */
	if (p->seq_info_fields.fields.enable_order_hint) bs_put_bits(&s, 3, av1_hint_bits(p) - 1u);
	bs_put_bit(&s, 1);			/* enable_superres */
	bs_put_bit(&s, p->seq_info_fields.fields.enable_cdef);
	bs_put_bit(&s, 1);			/* enable_restoration */
	bs_put_bit(&s, p->bit_depth_idx);	/* high_bitdepth */
	bs_put_bits(&s, 3, 0);			/* mono_chrome, color description, color_range */
	bs_put_bits(&s, 2, 0);			/* chroma_sample_position */
	bs_put_bit(&s, 1);			/* separate_uv_delta_q */
	bs_put_bit(&s, p->seq_info_fields.fields.film_grain_params_present);
	bs_put_rbsp_trailing(&s);
	av1_put_obu(w, 1, &s);
	bs_free(&s);
}

static bool av1_frame_size(struct bs_writer *w, const struct kosm_av1 *a, const VADecPictureParameterBufferAV1 *p) {
	const uint32_t fw = p->frame_width_minus1 + 1u, fh = p->frame_height_minus1 + 1u;
	if (fw != a->max_w || fh != a->max_h) {
		bs_put_bits(w, av1_bits_for(a->max_w - 1u), fw - 1u);
		bs_put_bits(w, av1_bits_for(a->max_h - 1u), fh - 1u);
	}
	const bool superres = p->pic_info_fields.bits.use_superres;
	bs_put_bit(w, superres);
	if (superres) {
		if (p->superres_scale_denominator < 9 || p->superres_scale_denominator > 16) return false;
		bs_put_bits(w, 3, p->superres_scale_denominator - 9u);
	}
	bs_put_bit(w, 0);	/* render_and_frame_size_different */
	return true;
}

/* One direction of the tiles. `log2` is what the counts beside them are coded by. */
static bool av1_tile_sizes(struct bs_writer *w, bool uniform, uint32_t count, uint32_t sbs, uint32_t min_log2,
			   uint32_t max_log2, uint32_t largest, const uint16_t *minus_1, uint32_t *log2) {
	if (!count || count > AV1_MAX_TILES) return false;
	if (uniform) {
		uint32_t k = min_log2;
		for (;; k++) {
			const uint32_t size = (sbs + (1u << k) - 1u) >> k;
			if ((sbs + size - 1u) / size == count) break;
			if (k >= max_log2) return false;
			bs_put_bit(w, 1);
		}
		if (k < max_log2) bs_put_bit(w, 0);
		*log2 = k;
		return true;
	}
	uint32_t at = 0;
	for (uint32_t i = 0; i < count; i++) {
		/* The last one's size is what is left. */
		if (at >= sbs) return false;
		const uint32_t left = sbs - at, size = i + 1u < count ? minus_1[i] + 1u : left;
		const uint32_t most = left < largest ? left : largest;
		if (size > most) return false;
		av1_put_ns(w, most, size - 1u);
		at += size;
	}
	*log2 = av1_log2_up(1, count);
	return at == sbs;
}

static bool av1_tile_info(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p) {
	uint32_t width = p->frame_width_minus1 + 1u;
	if (p->pic_info_fields.bits.use_superres)
		width = (width * 8u + p->superres_scale_denominator / 2u) / p->superres_scale_denominator;
	const uint32_t shift = p->seq_info_fields.fields.use_128x128_superblock ? 7 : 6;
	/* Sides are counted in units of 8 first. */
	const uint32_t cols = (((width + 7u) & ~7u) + (1u << shift) - 1u) >> shift;
	const uint32_t rows = (((p->frame_height_minus1 + 8u) & ~7u) + (1u << shift) - 1u) >> shift;
	const uint32_t max_width = 4096u >> shift;
	const uint32_t max_area = (4096u * 2304u) >> (2u * shift);
	const uint32_t min_cols = av1_log2_up(max_width, cols);
	const uint32_t min_tiles_area = av1_log2_up(max_area, rows * cols);
	const uint32_t min_tiles = min_cols > min_tiles_area ? min_cols : min_tiles_area;
	const bool uniform = p->pic_info_fields.bits.uniform_tile_spacing_flag;
	uint32_t cols_log2 = 0, rows_log2 = 0, tallest = 0;
	bs_put_bit(w, uniform);
	if (!av1_tile_sizes(w, uniform, p->tile_cols, cols, min_cols,
			    av1_log2_up(1, cols < AV1_MAX_TILES ? cols : AV1_MAX_TILES), max_width,
			    p->width_in_sbs_minus_1, &cols_log2))
		return false;
	if (!uniform) {
		uint32_t widest = 1, at = 0;
		for (uint32_t i = 0; i < p->tile_cols; i++) {
			const uint32_t size = i + 1u < p->tile_cols ? p->width_in_sbs_minus_1[i] + 1u : cols - at;
			if (size > widest) widest = size;
			at += size;
		}
		const uint32_t area = min_tiles ? (rows * cols) >> (min_tiles + 1u) : rows * cols;
		tallest = area / widest ? area / widest : 1;
	}
	if (!av1_tile_sizes(w, uniform, p->tile_rows, rows, min_tiles > cols_log2 ? min_tiles - cols_log2 : 0,
			    av1_log2_up(1, rows < AV1_MAX_TILES ? rows : AV1_MAX_TILES), tallest,
			    p->height_in_sbs_minus_1, &rows_log2))
		return false;
	if (cols_log2 + rows_log2) {
		if (p->context_update_tile_id >= (uint32_t)p->tile_cols * p->tile_rows) return false;
		bs_put_bits(w, (int)(cols_log2 + rows_log2), p->context_update_tile_id);
		bs_put_bits(w, 2, 3);	/* sizes of tiles take four bytes */
	}
	return true;
}

static void av1_quantization(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p) {
	bs_put_bits(w, 8, p->base_qindex);
	av1_put_delta_q(w, p->y_dc_delta_q);
	const bool differ = p->u_dc_delta_q != p->v_dc_delta_q || p->u_ac_delta_q != p->v_ac_delta_q;
	bs_put_bit(w, differ);
	av1_put_delta_q(w, p->u_dc_delta_q);
	av1_put_delta_q(w, p->u_ac_delta_q);
	if (differ) {
		av1_put_delta_q(w, p->v_dc_delta_q);
		av1_put_delta_q(w, p->v_ac_delta_q);
	}
	bs_put_bit(w, p->qmatrix_fields.bits.using_qmatrix);
	if (p->qmatrix_fields.bits.using_qmatrix) {
		bs_put_bits(w, 4, p->qmatrix_fields.bits.qm_y);
		bs_put_bits(w, 4, p->qmatrix_fields.bits.qm_u);
		bs_put_bits(w, 4, p->qmatrix_fields.bits.qm_v);
	}
}

static void av1_segmentation(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p) {
	static const uint8_t bits[8] = { 8, 6, 6, 6, 6, 3, 0, 0 };
	const VASegmentationStructAV1 *s = &p->seg_info;
	bs_put_bit(w, s->segment_info_fields.bits.enabled);
	if (!s->segment_info_fields.bits.enabled) return;
	bool update = true;
	if (p->primary_ref_frame != AV1_NO_PRIMARY) {
		bs_put_bit(w, s->segment_info_fields.bits.update_map);
		if (s->segment_info_fields.bits.update_map) bs_put_bit(w, s->segment_info_fields.bits.temporal_update);
		update = s->segment_info_fields.bits.update_data;
		bs_put_bit(w, update);
	}
	for (int i = 0; update && i < 8; i++) {
		for (int j = 0; j < 8; j++) {
			const bool on = s->feature_mask[i] >> j & 1u;
			bs_put_bit(w, on);
			if (!on) continue;
			if (j < 5) av1_put_su(w, bits[j] + 1, s->feature_data[i][j]);
			else bs_put_bits(w, bits[j], (uint32_t)s->feature_data[i][j]);
		}
	}
}

/* CodedLossless: no segment's quantizer changes anything. */
static bool av1_lossless(const VADecPictureParameterBufferAV1 *p) {
	if (p->y_dc_delta_q || p->u_dc_delta_q || p->u_ac_delta_q || p->v_dc_delta_q || p->v_ac_delta_q) return false;
	const bool segments = p->seg_info.segment_info_fields.bits.enabled;
	for (int i = 0; i < (segments ? 8 : 1); i++) {
		int32_t q = p->base_qindex;
		if (segments && (p->seg_info.feature_mask[i] & 1u)) q += p->seg_info.feature_data[i][0];
		if (q > 0) return false;
	}
	return true;
}

static void av1_loop_filter(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p) {
	bs_put_bits(w, 6, p->filter_level[0]);
	bs_put_bits(w, 6, p->filter_level[1]);
	if (p->filter_level[0] || p->filter_level[1]) {
		bs_put_bits(w, 6, p->filter_level_u);
		bs_put_bits(w, 6, p->filter_level_v);
	}
	bs_put_bits(w, 3, p->loop_filter_info_fields.bits.sharpness_level);
	bs_put_bit(w, p->loop_filter_info_fields.bits.mode_ref_delta_enabled);
	if (!p->loop_filter_info_fields.bits.mode_ref_delta_enabled) return;
	bs_put_bit(w, p->loop_filter_info_fields.bits.mode_ref_delta_update);
	if (!p->loop_filter_info_fields.bits.mode_ref_delta_update) return;
	for (int i = 0; i < 10; i++) {
		bs_put_bit(w, 1);
		av1_put_su(w, 7, i < 8 ? p->ref_deltas[i] : p->mode_deltas[i - 8]);
	}
}

static void av1_cdef(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p) {
	bs_put_bits(w, 2, p->cdef_damping_minus_3);
	bs_put_bits(w, 2, p->cdef_bits);
	for (uint32_t i = 0; i < 1u << (p->cdef_bits & 3u); i++) {
		bs_put_bits(w, 6, p->cdef_y_strengths[i]);
		bs_put_bits(w, 6, p->cdef_uv_strengths[i]);
	}
}

static bool av1_restoration(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p) {
	static const uint8_t code[4] = { 0, 2, 3, 1 };	/* none, Wiener, self-guided, switchable */
	const uint32_t y = p->loop_restoration_fields.bits.yframe_restoration_type;
	const uint32_t cb = p->loop_restoration_fields.bits.cbframe_restoration_type;
	const uint32_t cr = p->loop_restoration_fields.bits.crframe_restoration_type;
	bs_put_bits(w, 2, code[y]);
	bs_put_bits(w, 2, code[cb]);
	bs_put_bits(w, 2, code[cr]);
	if (!(y | cb | cr)) return true;
	const uint32_t shift = p->loop_restoration_fields.bits.lr_unit_shift;
	if (shift > 2) return false;
	if (p->seq_info_fields.fields.use_128x128_superblock) {
		if (!shift) return false;
		bs_put_bit(w, shift == 2);
	} else {
		bs_put_bit(w, shift > 0);
		if (shift) bs_put_bit(w, shift == 2);
	}
	if (cb | cr) bs_put_bit(w, p->loop_restoration_fields.bits.lr_uv_shift);
	return true;
}

/* skipModeAllowed: a picture before and one after this, or two before. */
static bool av1_skip_mode_allowed(const VADecPictureParameterBufferAV1 *p, const uint8_t hints[AV1_REFS]) {
	if (!p->mode_control_fields.bits.reference_select || !p->seq_info_fields.fields.enable_order_hint) return false;
	int before = -1, after = -1, second = -1;
	for (int i = 0; i < (int)AV1_REFS; i++) {
		const int32_t d = av1_distance(p, hints[i], p->order_hint);
		if (d < 0 && (before < 0 || av1_distance(p, hints[i], hints[before]) > 0)) before = i;
		if (d > 0 && (after < 0 || av1_distance(p, hints[i], hints[after]) < 0)) after = i;
	}
	if (before < 0) return false;
	if (after >= 0) return true;
	for (int i = 0; i < (int)AV1_REFS; i++)
		if (av1_distance(p, hints[i], hints[before]) < 0 &&
		    (second < 0 || av1_distance(p, hints[i], hints[second]) > 0))
			second = i;
	return second >= 0;
}

/* =========================================================================
 * Global motion
 * ========================================================================= */

static void av1_no_motion(int32_t gm[AV1_REFS][6]) {
	for (uint32_t i = 0; i < AV1_REFS; i++)
		for (int k = 0; k < 6; k++) gm[i][k] = k % 3 == 2 ? 1 << 16 : 0;
}

static void av1_put_subexp(struct bs_writer *w, uint32_t count, uint32_t v) {
	uint32_t mk = 0;
	for (int i = 0;; i++) {
		const int b2 = i ? 3 + i - 1 : 3;
		const uint32_t a = 1u << b2;
		if (count <= mk + 3u * a) {
			av1_put_ns(w, count - mk, v - mk);
			return;
		}
		const bool more = v >= mk + a;
		bs_put_bit(w, more);
		if (!more) {
			bs_put_bits(w, b2, v - mk);
			return;
		}
		mk += a;
	}
}

static uint32_t av1_recenter(uint32_t r, uint32_t v) {
	if (v > 2u * r) return v;
	return v >= r ? (v - r) << 1 : ((r - v) << 1) - 1u;
}

/* read_global_param() the other way round. false: not a value it can give. */
static bool av1_put_motion(struct bs_writer *w, bool translation, bool high_precision, int k, int32_t value,
			   int32_t before) {
	int abs_bits = 12, precision = 15;
	if (k < 2) {
		abs_bits = translation ? 9 - !high_precision : 12;
		precision = translation ? 3 - !high_precision : 6;
	}
	const int shift = 16 - precision;
	const int32_t round = k % 3 == 2 ? 1 << 16 : 0, sub = k % 3 == 2 ? 1 << precision : 0;
	const int32_t mx = 1 << abs_bits, v = (value - round) >> shift;
	if ((value - round) & ((1 << shift) - 1) || v < -mx || v > mx) return false;
	/* Below `count`, near `r`, and coded from the nearer end. */
	const uint32_t count = 2u * (uint32_t)mx + 1u;
	int32_t near = (before >> shift) - sub + mx;
	if (near < 0 || near >= (int32_t)count) return false;
	const uint32_t r = (uint32_t)near, x = (uint32_t)(v + mx);
	av1_put_subexp(w, count, r << 1 <= count ? av1_recenter(r, x) : av1_recenter(count - 1u - r, count - 1u - x));
	return true;
}

static bool av1_global_motion(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p,
			      int32_t before[AV1_REFS][6], int32_t gm[AV1_REFS][6]) {
	const bool high_precision = p->pic_info_fields.bits.allow_high_precision_mv;
	for (uint32_t i = 0; i < AV1_REFS; i++) {
		const VAWarpedMotionParamsAV1 *m = &p->wm[i];
		const uint32_t type = (uint32_t)m->wmtype;
		bs_put_bit(w, type != VAAV1TransformationIdentity);
		if (type == VAAV1TransformationIdentity) continue;
		if (type > VAAV1TransformationAffine) return false;
		const bool translation = type == VAAV1TransformationTranslation;
		bs_put_bit(w, type == VAAV1TransformationRotzoom);
		if (type != VAAV1TransformationRotzoom) bs_put_bit(w, translation);
		static const uint8_t order[6] = { 2, 3, 4, 5, 0, 1 };
		for (int n = translation ? 4 : 0; n < 6; n++) {
			const int k = order[n];
			gm[i][k] = m->wmmat[k];
			if ((k == 4 || k == 5) && type == VAAV1TransformationRotzoom) {
				if (m->wmmat[k] != (k == 4 ? -m->wmmat[3] : m->wmmat[2])) return false;
				continue;
			}
			if (!av1_put_motion(w, translation, high_precision, k, m->wmmat[k], before[i][k])) return false;
		}
	}
	return true;
}

/* =========================================================================
 * Film grain
 * ========================================================================= */

static bool av1_film_grain(struct bs_writer *w, const VADecPictureParameterBufferAV1 *p, bool inter) {
	const VAFilmGrainStructAV1 *g = &p->film_grain_info;
	const bool apply = g->film_grain_info_fields.bits.apply_grain;
	bs_put_bit(w, apply);
	if (!apply) return true;
	if (g->num_y_points > 14 || g->num_cb_points > 10 || g->num_cr_points > 10) return false;
	bs_put_bits(w, 16, g->grain_seed);
	if (inter) bs_put_bit(w, 1);	/* update_grain: everything is said here */
	bs_put_bits(w, 4, g->num_y_points);
	for (int i = 0; i < g->num_y_points; i++) {
		bs_put_bits(w, 8, g->point_y_value[i]);
		bs_put_bits(w, 8, g->point_y_scaling[i]);
	}
	const bool from_luma = g->film_grain_info_fields.bits.chroma_scaling_from_luma;
	bs_put_bit(w, from_luma);
	uint32_t cb = 0, cr = 0;
	if (!from_luma && g->num_y_points) {
		cb = g->num_cb_points;
		cr = g->num_cr_points;
		bs_put_bits(w, 4, cb);
		for (uint32_t i = 0; i < cb; i++) {
			bs_put_bits(w, 8, g->point_cb_value[i]);
			bs_put_bits(w, 8, g->point_cb_scaling[i]);
		}
		bs_put_bits(w, 4, cr);
		for (uint32_t i = 0; i < cr; i++) {
			bs_put_bits(w, 8, g->point_cr_value[i]);
			bs_put_bits(w, 8, g->point_cr_scaling[i]);
		}
	}
	bs_put_bits(w, 2, g->film_grain_info_fields.bits.grain_scaling_minus_8);
	const uint32_t lag = g->film_grain_info_fields.bits.ar_coeff_lag;
	bs_put_bits(w, 2, lag);
	const uint32_t luma = 2u * lag * (lag + 1u), chroma = luma + (g->num_y_points ? 1u : 0u);
	for (uint32_t i = 0; g->num_y_points && i < luma; i++) bs_put_bits(w, 8, (uint32_t)(g->ar_coeffs_y[i] + 128));
	for (uint32_t i = 0; (from_luma || cb) && i < chroma; i++)
		bs_put_bits(w, 8, (uint32_t)(g->ar_coeffs_cb[i] + 128));
	for (uint32_t i = 0; (from_luma || cr) && i < chroma; i++)
		bs_put_bits(w, 8, (uint32_t)(g->ar_coeffs_cr[i] + 128));
	bs_put_bits(w, 2, g->film_grain_info_fields.bits.ar_coeff_shift_minus_6);
	bs_put_bits(w, 2, g->film_grain_info_fields.bits.grain_scale_shift);
	if (cb) {
		bs_put_bits(w, 8, g->cb_mult);
		bs_put_bits(w, 8, g->cb_luma_mult);
		bs_put_bits(w, 9, g->cb_offset);
	}
	if (cr) {
		bs_put_bits(w, 8, g->cr_mult);
		bs_put_bits(w, 8, g->cr_luma_mult);
		bs_put_bits(w, 9, g->cr_offset);
	}
	bs_put_bit(w, g->film_grain_info_fields.bits.overlap_flag);
	bs_put_bit(w, g->film_grain_info_fields.bits.clip_to_restricted_range);
	return true;
}

/* =========================================================================
 * The frame
 * ========================================================================= */

/* The uncompressed header. `ref` are the slots of the seven references, `next`
 * what later frames need of this one, `*slots_at` the bit where the slots it
 * goes to are said (none here). */
static bool av1_frame_header(struct bs_writer *w, const struct kosm_av1 *a, const VADecPictureParameterBufferAV1 *p,
			     const uint32_t ref[AV1_REFS], struct kosm_av1_picture *next, size_t *slots_at) {
	const uint32_t hint_bits = av1_hint_bits(p);
	const bool show = p->pic_info_fields.bits.show_frame, showable = p->pic_info_fields.bits.showable_frame;
	/* A switch frame is an inter frame that goes to every slot, and says so
	 * by its type alone. The slots are this driver's matter. */
	const uint32_t type = p->pic_info_fields.bits.frame_type == AV1_SWITCH ? (uint32_t)AV1_INTER
										: p->pic_info_fields.bits.frame_type;
	const bool intra = type != AV1_INTER, key_shown = type == AV1_KEY && show;
	/* Robust against lost frames is what a frame says of itself; what follows
	 * from it is said in the fields below. */
	const bool resilient = key_shown;
	const bool sized = p->frame_width_minus1 + 1u != a->max_w || p->frame_height_minus1 + 1u != a->max_h;
	const bool screen = p->pic_info_fields.bits.allow_screen_content_tools;
	const uint32_t primary = p->primary_ref_frame;

	bs_put_bit(w, 0);	/* show_existing_frame */
	bs_put_bits(w, 2, type);
	bs_put_bit(w, show);
	if (!show) bs_put_bit(w, showable);
	if (!key_shown) bs_put_bit(w, 0);	/* error_resilient_mode */
	bs_put_bit(w, p->pic_info_fields.bits.disable_cdf_update);
	bs_put_bit(w, screen);
	if (screen) bs_put_bit(w, p->pic_info_fields.bits.force_integer_mv);
	bs_put_bit(w, sized);
	bs_put_bits(w, (int)hint_bits, p->order_hint);
	if (primary > AV1_NO_PRIMARY || (intra && primary != AV1_NO_PRIMARY)) return false;
	if (!intra) bs_put_bits(w, 3, primary);
	*slots_at = w->len * 8u + (size_t)w->bit_pos;
	if (!key_shown) bs_put_bits(w, 8, 0);

	uint8_t hints[AV1_REFS] = { 0 };
	const bool intrabc = intra && p->pic_info_fields.bits.allow_intrabc;
	if (intra) {
		if (!av1_frame_size(w, a, p)) return false;
		if (screen && !p->pic_info_fields.bits.use_superres) bs_put_bit(w, intrabc);
		else if (intrabc) return false;
	} else {
		if (hint_bits) bs_put_bit(w, 0);	/* frame_refs_short_signaling */
		for (uint32_t i = 0; i < AV1_REFS; i++) {
			bs_put_bits(w, 3, ref[i]);
			hints[i] = a->slots[ref[i]].order_hint;
		}
		if (sized) bs_put_bits(w, AV1_REFS, 0);	/* found_ref */
		if (!av1_frame_size(w, a, p)) return false;
		if (!screen || !p->pic_info_fields.bits.force_integer_mv)
			bs_put_bit(w, p->pic_info_fields.bits.allow_high_precision_mv);
		if (p->interp_filter > 4) return false;
		bs_put_bit(w, p->interp_filter == 4);
		if (p->interp_filter != 4) bs_put_bits(w, 2, p->interp_filter);
		bs_put_bit(w, p->pic_info_fields.bits.is_motion_mode_switchable);
		if (hint_bits) bs_put_bit(w, p->pic_info_fields.bits.use_ref_frame_mvs);
		else if (p->pic_info_fields.bits.use_ref_frame_mvs) return false;
	}
	if (!p->pic_info_fields.bits.disable_cdf_update)
		bs_put_bit(w, p->pic_info_fields.bits.disable_frame_end_update_cdf);
	if (!av1_tile_info(w, p)) return false;
	av1_quantization(w, p);
	av1_segmentation(w, p);
	const bool delta_q = p->mode_control_fields.bits.delta_q_present_flag;
	if (p->base_qindex) bs_put_bit(w, delta_q);
	else if (delta_q) return false;
	if (delta_q) {
		bs_put_bits(w, 2, p->mode_control_fields.bits.log2_delta_q_res);
		const bool delta_lf = p->mode_control_fields.bits.delta_lf_present_flag;
		if (!intrabc) bs_put_bit(w, delta_lf);
		if (!intrabc && delta_lf) {
			bs_put_bits(w, 2, p->mode_control_fields.bits.log2_delta_lf_res);
			bs_put_bit(w, p->mode_control_fields.bits.delta_lf_multi);
		}
	}
	const bool lossless = av1_lossless(p);
	if (!lossless && !intrabc) {
		av1_loop_filter(w, p);
		if (p->seq_info_fields.fields.enable_cdef) av1_cdef(w, p);
	}
	if (!(lossless && !p->pic_info_fields.bits.use_superres) && !intrabc && !av1_restoration(w, p)) return false;
	if (!lossless) {
		if (p->mode_control_fields.bits.tx_mode != 1 && p->mode_control_fields.bits.tx_mode != 2) return false;
		bs_put_bit(w, p->mode_control_fields.bits.tx_mode == 2);
	}
	if (!intra) {
		bs_put_bit(w, p->mode_control_fields.bits.reference_select);
		if (av1_skip_mode_allowed(p, hints)) bs_put_bit(w, p->mode_control_fields.bits.skip_mode_present);
		else if (p->mode_control_fields.bits.skip_mode_present) return false;
	}
	if (!intra && !resilient) bs_put_bit(w, p->pic_info_fields.bits.allow_warped_motion);
	bs_put_bit(w, p->mode_control_fields.bits.reduced_tx_set_used);

	*next = (struct kosm_av1_picture){ .surface = p->current_frame, .order_hint = p->order_hint };
	av1_no_motion(next->gm);
	if (!intra) {
		int32_t before[AV1_REFS][6];
		av1_no_motion(before);
		if (primary != AV1_NO_PRIMARY) memcpy(before, a->slots[ref[primary]].gm, sizeof(before));
		if (!av1_global_motion(w, p, before, next->gm)) return false;
	}
	if (p->seq_info_fields.fields.film_grain_params_present && (show || showable))
		return av1_film_grain(w, p, !intra);
	return !p->film_grain_info.film_grain_info_fields.bits.apply_grain;
}

static void av1_set_slots(struct bs_writer *w, size_t at, uint32_t slots) {
	for (int i = 7; i >= 0; i--, at++) {
		const uint8_t bit = (uint8_t)(0x80u >> (at & 7u));
		if (at >> 3 < w->len) w->buf[at >> 3] = (uint8_t)((w->buf[at >> 3] & ~bit) | (slots >> i & 1u ? bit : 0u));
	}
}

/* What the made-up headers have no words for, or the host's decoder no picture. */
static bool av1_fits(const VADecPictureParameterBufferAV1 *p, bool ten_bit) {
	return p->profile == 0 && p->bit_depth_idx == (ten_bit ? 1 : 0) && !p->seq_info_fields.fields.mono_chrome &&
	       p->seq_info_fields.fields.subsampling_x && p->seq_info_fields.fields.subsampling_y &&
	       p->matrix_coefficients != 0 && !p->pic_info_fields.bits.large_scale_tile &&
	       p->frame_width_minus1 < VDEC_MAX_SIDE && p->frame_height_minus1 < VDEC_MAX_SIDE;
}

/* Puts a frame into `au`: the sequence header, the frame before it where that
 * waits for a slot, the frame. After false, or when the host did not decode it,
 * av1_forget() is due: the slots here are those it would have had. */
static bool av1_build(struct bs_writer *au, struct kosm_av1 *a, const VADecPictureParameterBufferAV1 *p,
		      uint32_t width, uint32_t height, const struct av1_tile *tiles, uint32_t num_tiles) {
	const uint32_t type = p->pic_info_fields.bits.frame_type;
	const bool key_shown = type == AV1_KEY && p->pic_info_fields.bits.show_frame;
	const uint32_t fw = p->frame_width_minus1 + 1u, fh = p->frame_height_minus1 + 1u;
	if (!p->current_frame || !num_tiles || num_tiles != (uint32_t)p->tile_cols * p->tile_rows) return false;

	if (key_shown || !a->seq_len) {
		a->max_w = fw > width ? fw : width;
		a->max_h = fh > height ? fh : height;
	}
	if (fw > a->max_w || fh > a->max_h) return false;
	struct bs_writer seq;
	bs_init(&seq);
	av1_sequence(&seq, p, a->max_w, a->max_h);
	if (seq.oom || seq.len > sizeof(a->seq)) {
		bs_free(&seq);
		return false;
	}
	if (seq.len != a->seq_len || memcmp(seq.buf, a->seq, seq.len) != 0) {
		/* The host makes a new decoder for it, without a reference. */
		bs_free(&a->waiting);
		memset(a->slots, 0, sizeof(a->slots));
		memcpy(a->seq, seq.buf, seq.len);
		a->seq_len = seq.len;
	}
	bs_put_raw_bytes(au, seq.buf, seq.len);
	bs_free(&seq);

	if (a->waiting.len && !key_shown && av1_in_map(p, a->waiting_picture.surface)) {
		const uint32_t slot = av1_free_slot(a, p);
		if (slot == AV1_NO_SLOT) return false;
		av1_set_slots(&a->waiting, a->waiting_slots_at, 1u << slot);
		bs_put_raw_bytes(au, a->waiting.buf, a->waiting.len);
		a->slots[slot] = a->waiting_picture;
	}
	bs_free(&a->waiting);

	uint32_t ref[AV1_REFS] = { 0 };
	const bool inter = type == AV1_INTER || type == AV1_SWITCH;
	for (uint32_t i = 0; inter && i < AV1_REFS; i++) {
		if (p->ref_frame_idx[i] >= AV1_SLOTS) return false;
		ref[i] = av1_slot_of(a, p->ref_frame_map[p->ref_frame_idx[i]]);
		if (ref[i] == AV1_NO_SLOT) return false;
	}
	/* The picture would take the place of one it may need. */
	if (inter && av1_in_map(p, p->current_frame)) return false;

	struct bs_writer frame;
	struct kosm_av1_picture next;
	size_t slots_at = 0;
	bs_init(&frame);
	bool ok = av1_frame_header(&frame, a, p, ref, &next, &slots_at);
	while (frame.bit_pos) bs_put_bit(&frame, 0);
	if (num_tiles > 1) bs_put_byte(&frame, 0);	/* tile_start_and_end_present_flag */
	for (uint32_t i = 0; ok && i < num_tiles; i++) {
		if (!tiles[i].size) ok = false;
		for (int k = 0; i + 1u < num_tiles && k < 4; k++) bs_put_byte(&frame, (uint8_t)((tiles[i].size - 1u) >> (8 * k)));
		bs_put_raw_bytes(&frame, tiles[i].data, tiles[i].size);
	}
	if (ok) {
		/* A surface used again: what it had before is nobody's now. */
		const uint32_t old = av1_slot_of(a, p->current_frame);
		if (old != AV1_NO_SLOT) a->slots[old].surface = 0;
		const uint32_t slot = key_shown ? 0 : av1_free_slot(a, p);
		if (slot != AV1_NO_SLOT && !key_shown) av1_set_slots(&frame, slots_at, 1u << slot);
		const size_t from = au->len;
		av1_put_obu(au, 6, &frame);
		if (slot == AV1_NO_SLOT) {
			bs_put_raw_bytes(&a->waiting, au->buf + from, au->len - from);
			a->waiting_slots_at = slots_at + 8u * (au->len - from - frame.len);
			a->waiting_picture = next;
			ok = !a->waiting.oom;
		}
		for (uint32_t i = 0; i < AV1_SLOTS; i++)
			if (key_shown || i == slot) a->slots[i] = next;
	}
	ok = ok && !frame.oom && !au->oom;
	bs_free(&frame);
	return ok;
}

#endif /* KOSM_VDEC_AV1_H */
