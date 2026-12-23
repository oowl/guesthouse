/* SPDX-License-Identifier: MIT */
/*
 * Annex-B / RBSP bitstream writer and H.264 / HEVC parameter-set synthesizers
 * from VA-API picture parameter buffers. Included by kosm_drv_video.c after
 * the VA-API headers.
 */
#ifndef KOSM_VDEC_BITSTREAM_H
#define KOSM_VDEC_BITSTREAM_H

/* =========================================================================
 * Annex-B / RBSP bitstream writer (with 0x00 0x00 0x03 emulation prevention)
 * ========================================================================= */

struct bs_writer {
	uint8_t *buf;
	size_t len;
	size_t cap;
	uint8_t cur_byte;
	int bit_pos; /* 0..7 bits currently placed in cur_byte */
	bool oom;
};

static void bs_init(struct bs_writer *w) {
	memset(w, 0, sizeof(*w));
}

static void bs_free(struct bs_writer *w) {
	free(w->buf);
	memset(w, 0, sizeof(*w));
}

static bool bs_reserve(struct bs_writer *w, size_t extra) {
	if (w->oom) return false;
	if (w->len + extra <= w->cap) return true;
	size_t next = w->cap ? w->cap * 2 : 1024;
	while (next < w->len + extra) next *= 2;
	uint8_t *p = realloc(w->buf, next);
	if (!p) {
		w->oom = true;
		return false;
	}
	w->buf = p;
	w->cap = next;
	return true;
}

static void bs_put_raw_bytes(struct bs_writer *w, const uint8_t *data, size_t n) {
	if (!n || !bs_reserve(w, n)) return;
	memcpy(w->buf + w->len, data, n);
	w->len += n;
}

static void bs_put_bit(struct bs_writer *w, uint32_t bit) {
	w->cur_byte = (uint8_t)((w->cur_byte << 1) | (bit & 1u));
	w->bit_pos++;
	if (w->bit_pos == 8) {
		if (bs_reserve(w, 1)) w->buf[w->len++] = w->cur_byte;
		w->cur_byte = 0;
		w->bit_pos = 0;
	}
}

static void bs_put_bits(struct bs_writer *w, int nbits, uint32_t val) {
	for (int i = nbits - 1; i >= 0; i--)
		bs_put_bit(w, (val >> i) & 1u);
}

static void bs_put_byte(struct bs_writer *w, uint8_t byte) {
	if (w->bit_pos == 0) bs_put_raw_bytes(w, &byte, 1);
	else bs_put_bits(w, 8, byte);
}

static void bs_put_ue(struct bs_writer *w, uint32_t val) {
	uint32_t code = val + 1u;
	int bits = 0;
	for (uint32_t t = code; t > 0; t >>= 1) bits++;
	int zeros = bits - 1;
	for (int i = 0; i < zeros; i++) bs_put_bit(w, 0);
	bs_put_bits(w, bits, code);
}

static void bs_put_se(struct bs_writer *w, int32_t val) {
	uint32_t mapped = val <= 0 ? (uint32_t)(-2 * val) : (uint32_t)(2 * val - 1);
	bs_put_ue(w, mapped);
}

static void bs_put_rbsp_trailing(struct bs_writer *w) {
	bs_put_bit(w, 1);
	while (w->bit_pos != 0) bs_put_bit(w, 0);
}

/* Appends a 4-byte Annex-B start code + NAL header + emulation-prevented RBSP. */
static void bs_emit_nal(struct bs_writer *dst, const uint8_t *nal_hdr, size_t hdr_len,
			const uint8_t *rbsp, size_t rbsp_len) {
	static const uint8_t sc[4] = { 0, 0, 0, 1 };
	bs_put_raw_bytes(dst, sc, 4);
	bs_put_raw_bytes(dst, nal_hdr, hdr_len);
	/* One more byte for every two at most. */
	if (!bs_reserve(dst, rbsp_len + rbsp_len / 2 + 1)) return;
	uint8_t *out = dst->buf + dst->len;
	int zeros = 0;
	for (size_t i = 0; i < rbsp_len; i++) {
		uint8_t b = rbsp[i];
		if (zeros >= 2 && b <= 3) {
			*out++ = 3;
			zeros = 0;
		}
		*out++ = b;
		zeros = (b == 0) ? zeros + 1 : 0;
	}
	dst->len = (size_t)(out - dst->buf);
}

/* =========================================================================
 * H.264 & HEVC Annex-B parameter-set synthesizers from VA-API buffers
 * ========================================================================= */

/* The scans the lists travel in: H.264's zig-zag, whatever the picture. VA-API
 * has its lists in raster order. */
static const uint8_t kZigzag4x4[16] = { 0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15 };
static const uint8_t kZigzag8x8[64] = {
	0,  1,  8,  16, 9,  2,  3,  10, 17, 24, 32, 25, 18, 11, 4,  5,  12, 19, 26, 33, 40, 48,
	41, 34, 27, 20, 13, 6,  7,  14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23,
	30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
};

/* One list as differences from 8 (or from the 16x16 and 32x32 DC). */
static void bs_put_scaling_deltas(struct bs_writer *w, const uint8_t *list, const uint8_t *scan,
				  unsigned count, int32_t last) {
	for (unsigned i = 0; i < count; i++) {
		int32_t next = list[scan[i]];
		int32_t delta = next - last;
		if (delta > 127) delta -= 256;
		if (delta < -128) delta += 256;
		bs_put_se(w, delta);
		last = next;
	}
}

static bool bytes_are(const uint8_t *p, size_t n, uint8_t value) {
	for (size_t i = 0; i < n; i++)
		if (p[i] != value) return false;
	return true;
}

static void synth_h264_sps_pps(struct bs_writer *sps, struct bs_writer *pps, VAProfile profile,
			       const VAPictureParameterBufferH264 *p,
			       const VAIQMatrixBufferH264 *iq, uint32_t pps_id) {
	uint8_t profile_idc = 100; /* High */
	uint8_t constraint = 0;
	if (profile == VAProfileH264ConstrainedBaseline) {
		profile_idc = 66;
		constraint = 0xc0; /* constraint_set0_flag | constraint_set1_flag */
	} else if (profile == VAProfileH264Main) {
		profile_idc = 77;
		constraint = 0x40;
	}

	/* --- SPS (NAL type 7) --- */
	struct bs_writer rbsp;
	bs_init(&rbsp);
	bs_put_bits(&rbsp, 8, profile_idc);
	bs_put_bits(&rbsp, 8, constraint);
	/* 5.1 covers up to 4096x2304, 6.2 every size there is. */
	uint32_t mbs = (p->picture_width_in_mbs_minus1 + 1u) * (p->picture_height_in_mbs_minus1 + 1u);
	bs_put_bits(&rbsp, 8, mbs > 36864u ? 62 : 51);
	bs_put_ue(&rbsp, 0);       /* seq_parameter_set_id */
	if (profile_idc == 100 || profile_idc == 110 || profile_idc == 122 || profile_idc == 244) {
		bs_put_ue(&rbsp, p->seq_fields.bits.chroma_format_idc ? p->seq_fields.bits.chroma_format_idc : 1);
		if (p->seq_fields.bits.chroma_format_idc == 3)
			bs_put_bit(&rbsp, p->seq_fields.bits.residual_colour_transform_flag);
		bs_put_ue(&rbsp, p->bit_depth_luma_minus8);
		bs_put_ue(&rbsp, p->bit_depth_chroma_minus8);
		bs_put_bit(&rbsp, 0); /* qpprime_y_zero_transform_bypass_flag */
		bs_put_bit(&rbsp, 0); /* seq_scaling_matrix_present_flag */
	}
	bs_put_ue(&rbsp, p->seq_fields.bits.log2_max_frame_num_minus4);
	bs_put_ue(&rbsp, p->seq_fields.bits.pic_order_cnt_type);
	if (p->seq_fields.bits.pic_order_cnt_type == 0) {
		bs_put_ue(&rbsp, p->seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4);
	} else if (p->seq_fields.bits.pic_order_cnt_type == 1) {
		bs_put_bit(&rbsp, p->seq_fields.bits.delta_pic_order_always_zero_flag);
		bs_put_se(&rbsp, 0);
		bs_put_se(&rbsp, 0);
		bs_put_ue(&rbsp, 0);
	}
	bs_put_ue(&rbsp, p->num_ref_frames ? p->num_ref_frames : 4);
	bs_put_bit(&rbsp, p->seq_fields.bits.gaps_in_frame_num_value_allowed_flag);
	bs_put_ue(&rbsp, p->picture_width_in_mbs_minus1);
	uint32_t pic_h_mbs_minus1 = p->picture_height_in_mbs_minus1;
	uint32_t map_units_minus1 = p->seq_fields.bits.frame_mbs_only_flag
		? pic_h_mbs_minus1
		: ((pic_h_mbs_minus1 + 1u) / 2u > 0 ? (pic_h_mbs_minus1 + 1u) / 2u - 1u : 0u);
	bs_put_ue(&rbsp, map_units_minus1);
	bs_put_bit(&rbsp, p->seq_fields.bits.frame_mbs_only_flag);
	if (!p->seq_fields.bits.frame_mbs_only_flag)
		bs_put_bit(&rbsp, p->seq_fields.bits.mb_adaptive_frame_field_flag);
	bs_put_bit(&rbsp, p->seq_fields.bits.direct_8x8_inference_flag);
	bs_put_bit(&rbsp, 0); /* frame_cropping_flag */
	bs_put_bit(&rbsp, 0); /* vui_parameters_present_flag */
	bs_put_rbsp_trailing(&rbsp);
	uint8_t sps_hdr = 0x67; /* nal_ref_idc=3, type=7 */
	bs_emit_nal(sps, &sps_hdr, 1, rbsp.buf, rbsp.len);
	bs_free(&rbsp);

	/* --- PPS (NAL type 8), under the id the slices name --- */
	bs_init(&rbsp);
	bs_put_ue(&rbsp, pps_id);
	bs_put_ue(&rbsp, 0); /* seq_parameter_set_id */
	bs_put_bit(&rbsp, p->pic_fields.bits.entropy_coding_mode_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.pic_order_present_flag);
	bs_put_ue(&rbsp, 0); /* num_slice_groups_minus1 */
	/* One each: a slice that relied on more is rewritten (kosm_vdec_slice.h). */
	bs_put_ue(&rbsp, 0); /* num_ref_idx_l0_default_active_minus1 */
	bs_put_ue(&rbsp, 0); /* num_ref_idx_l1_default_active_minus1 */
	bs_put_bit(&rbsp, p->pic_fields.bits.weighted_pred_flag);
	bs_put_bits(&rbsp, 2, p->pic_fields.bits.weighted_bipred_idc);
	bs_put_se(&rbsp, p->pic_init_qp_minus26);
	bs_put_se(&rbsp, p->pic_init_qs_minus26);
	bs_put_se(&rbsp, p->chroma_qp_index_offset);
	bs_put_bit(&rbsp, p->pic_fields.bits.deblocking_filter_control_present_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.constrained_intra_pred_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.redundant_pic_cnt_present_flag);
	const bool transform_8x8 = p->pic_fields.bits.transform_8x8_mode_flag;
	const bool matrix = iq && !(bytes_are(&iq->ScalingList4x4[0][0], sizeof(iq->ScalingList4x4), 16) &&
				    bytes_are(&iq->ScalingList8x8[0][0], sizeof(iq->ScalingList8x8), 16));
	if (profile_idc == 100 &&
	    (transform_8x8 || matrix || p->second_chroma_qp_index_offset != p->chroma_qp_index_offset)) {
		bs_put_bit(&rbsp, transform_8x8);
		bs_put_bit(&rbsp, matrix); /* pic_scaling_matrix_present_flag */
		if (matrix) {
			for (unsigned i = 0; i < 6; i++) {
				bs_put_bit(&rbsp, 1);
				bs_put_scaling_deltas(&rbsp, iq->ScalingList4x4[i], kZigzag4x4, 16, 8);
			}
			for (unsigned i = 0; transform_8x8 && i < 2; i++) {
				bs_put_bit(&rbsp, 1);
				bs_put_scaling_deltas(&rbsp, iq->ScalingList8x8[i], kZigzag8x8, 64, 8);
			}
		}
		bs_put_se(&rbsp, p->second_chroma_qp_index_offset);
	}
	bs_put_rbsp_trailing(&rbsp);
	uint8_t pps_hdr = 0x68; /* nal_ref_idc=3, type=8 */
	bs_emit_nal(pps, &pps_hdr, 1, rbsp.buf, rbsp.len);
	bs_free(&rbsp);
}

static void synth_hevc_ptl(struct bs_writer *rbsp, uint32_t profile_idc, uint32_t level_idc) {
	bs_put_bits(rbsp, 2, 0); /* general_profile_space */
	bs_put_bit(rbsp, 0);     /* general_tier_flag */
	bs_put_bits(rbsp, 5, profile_idc);
	bs_put_bits(rbsp, 32, 1u << (31 - profile_idc)); /* general_profile_compatibility_flag */
	bs_put_bit(rbsp, 1);     /* general_progressive_source_flag */
	bs_put_bit(rbsp, 0);     /* general_interlaced_source_flag */
	bs_put_bit(rbsp, 0);     /* general_non_packed_constraint_flag */
	bs_put_bit(rbsp, 1);     /* general_frame_only_constraint_flag */
	bs_put_bits(rbsp, 32, 0);
	bs_put_bits(rbsp, 12, 0); /* 44 reserved zero bits */
	bs_put_bits(rbsp, 8, level_idc);
}

/* The order HEVC's lists travel in, up and to the right along the diagonals of
 * a square, as places in raster order, which VA-API has its lists in. */
static void hevc_diagonal_scan(uint8_t *scan, unsigned side) {
	unsigned at = 0;
	for (unsigned diagonal = 0; diagonal < 2 * side - 1; diagonal++)
		for (unsigned x = 0; x <= diagonal; x++)
			if (x < side && diagonal - x < side) scan[at++] = (uint8_t)((diagonal - x) * side + x);
}

/* scaling_list_data(), every list written out. */
static void synth_hevc_scaling_lists(struct bs_writer *w, const VAIQMatrixBufferHEVC *iq) {
	uint8_t scan4x4[16], scan8x8[64];
	hevc_diagonal_scan(scan4x4, 4);
	hevc_diagonal_scan(scan8x8, 8);
	for (unsigned size = 0; size < 4; size++) {
		for (unsigned i = 0; i < (size == 3 ? 2u : 6u); i++) {
			const uint8_t *list = size == 0	  ? iq->ScalingList4x4[i]
					      : size == 1 ? iq->ScalingList8x8[i]
					      : size == 2 ? iq->ScalingList16x16[i]
							  : iq->ScalingList32x32[i];
			int32_t last = 8;
			bs_put_bit(w, 1); /* scaling_list_pred_mode_flag: not predicted */
			if (size > 1) {
				last = size == 2 ? iq->ScalingListDC16x16[i] : iq->ScalingListDC32x32[i];
				bs_put_se(w, last - 8);
			}
			bs_put_scaling_deltas(w, list, size ? scan8x8 : scan4x4, size ? 64 : 16, last);
		}
	}
}

/* sets gets VPS and SPS, pps the PPS under the id the slices name. */
static void synth_hevc_vps_sps_pps(struct bs_writer *sets, struct bs_writer *pps, VAProfile profile,
				   const VAPictureParameterBufferHEVC *p,
				   const VAIQMatrixBufferHEVC *iq, uint32_t pps_id) {
	/* Level 5.1 covers up to 4096x2176, 6.2 every size there is. */
	uint32_t level_idc = (uint32_t)p->pic_width_in_luma_samples * p->pic_height_in_luma_samples > 8912896u
				     ? 186u
				     : 153u;
	bool lists = p->pic_fields.bits.scaling_list_enabled_flag;
	uint32_t profile_idc = (profile == VAProfileHEVCMain10 || p->bit_depth_luma_minus8 > 0) ? 2u : 1u;
	struct bs_writer rbsp;

	/* --- VPS (NAL type 32: hdr 0x40 0x01) --- */
	bs_init(&rbsp);
	bs_put_bits(&rbsp, 4, 0);     /* vps_video_parameter_set_id */
	bs_put_bits(&rbsp, 2, 3);     /* vps_base_layer_internal/available */
	bs_put_bits(&rbsp, 6, 0);     /* vps_max_layers_minus1 */
	bs_put_bits(&rbsp, 3, 0);     /* vps_max_sub_layers_minus1 */
	bs_put_bit(&rbsp, 1);         /* vps_temporal_id_nesting_flag */
	bs_put_bits(&rbsp, 16, 0xffffu);
	synth_hevc_ptl(&rbsp, profile_idc, level_idc);
	bs_put_bit(&rbsp, 0); /* vps_sub_layer_ordering_info_present_flag */
	bs_put_ue(&rbsp, p->sps_max_dec_pic_buffering_minus1);
	bs_put_ue(&rbsp, p->pic_fields.bits.NoPicReorderingFlag ? 0 : p->sps_max_dec_pic_buffering_minus1);
	bs_put_ue(&rbsp, 0);  /* vps_max_latency_increase_plus1 */
	bs_put_bits(&rbsp, 6, 0);
	bs_put_ue(&rbsp, 0);
	bs_put_bit(&rbsp, 0);
	bs_put_bit(&rbsp, 0);
	bs_put_rbsp_trailing(&rbsp);
	uint8_t vps_hdr[2] = { (uint8_t)(32u << 1), 0x01 };
	bs_emit_nal(sets, vps_hdr, 2, rbsp.buf, rbsp.len);
	bs_free(&rbsp);

	/* --- SPS (NAL type 33: hdr 0x42 0x01) --- */
	bs_init(&rbsp);
	bs_put_bits(&rbsp, 4, 0); /* sps_video_parameter_set_id */
	bs_put_bits(&rbsp, 3, 0); /* sps_max_sub_layers_minus1 */
	bs_put_bit(&rbsp, 1);     /* sps_temporal_id_nesting_flag */
	synth_hevc_ptl(&rbsp, profile_idc, level_idc);
	bs_put_ue(&rbsp, 0);      /* sps_seq_parameter_set_id */
	uint32_t chroma = p->pic_fields.bits.chroma_format_idc ? p->pic_fields.bits.chroma_format_idc : 1u;
	bs_put_ue(&rbsp, chroma);
	if (chroma == 3) bs_put_bit(&rbsp, p->pic_fields.bits.separate_colour_plane_flag);
	bs_put_ue(&rbsp, p->pic_width_in_luma_samples);
	bs_put_ue(&rbsp, p->pic_height_in_luma_samples);
	bs_put_bit(&rbsp, 0); /* conformance_window_flag */
	bs_put_ue(&rbsp, p->bit_depth_luma_minus8);
	bs_put_ue(&rbsp, p->bit_depth_chroma_minus8);
	bs_put_ue(&rbsp, p->log2_max_pic_order_cnt_lsb_minus4);
	bs_put_bit(&rbsp, 0); /* sps_sub_layer_ordering_info_present_flag */
	bs_put_ue(&rbsp, p->sps_max_dec_pic_buffering_minus1);
	bs_put_ue(&rbsp, p->pic_fields.bits.NoPicReorderingFlag ? 0 : p->sps_max_dec_pic_buffering_minus1);
	bs_put_ue(&rbsp, 0);  /* sps_max_latency_increase_plus1 */
	bs_put_ue(&rbsp, p->log2_min_luma_coding_block_size_minus3);
	bs_put_ue(&rbsp, p->log2_diff_max_min_luma_coding_block_size);
	bs_put_ue(&rbsp, p->log2_min_transform_block_size_minus2);
	bs_put_ue(&rbsp, p->log2_diff_max_min_transform_block_size);
	bs_put_ue(&rbsp, p->max_transform_hierarchy_depth_inter);
	bs_put_ue(&rbsp, p->max_transform_hierarchy_depth_intra);
	bs_put_bit(&rbsp, lists); /* scaling_list_enabled_flag */
	if (lists) bs_put_bit(&rbsp, 0); /* sps_scaling_list_data_present_flag: in the PPS */
	bs_put_bit(&rbsp, p->pic_fields.bits.amp_enabled_flag);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.sample_adaptive_offset_enabled_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.pcm_enabled_flag);
	if (p->pic_fields.bits.pcm_enabled_flag) {
		bs_put_bits(&rbsp, 4, p->pcm_sample_bit_depth_luma_minus1);
		bs_put_bits(&rbsp, 4, p->pcm_sample_bit_depth_chroma_minus1);
		bs_put_ue(&rbsp, p->log2_min_pcm_luma_coding_block_size_minus3);
		bs_put_ue(&rbsp, p->log2_diff_max_min_pcm_luma_coding_block_size);
		bs_put_bit(&rbsp, p->pic_fields.bits.pcm_loop_filter_disabled_flag);
	}
	bs_put_ue(&rbsp, 0); /* num_short_term_ref_pic_sets (kosm_vdec_slice.h) */
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.long_term_ref_pics_present_flag);
	if (p->slice_parsing_fields.bits.long_term_ref_pics_present_flag)
		bs_put_ue(&rbsp, 0);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.sps_temporal_mvp_enabled_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.strong_intra_smoothing_enabled_flag);
	bs_put_bit(&rbsp, 0); /* vui_parameters_present_flag */
	bs_put_bit(&rbsp, 0); /* sps_extension_present_flag */
	bs_put_rbsp_trailing(&rbsp);
	uint8_t sps_hdr[2] = { (uint8_t)(33u << 1), 0x01 };
	bs_emit_nal(sets, sps_hdr, 2, rbsp.buf, rbsp.len);
	bs_free(&rbsp);

	/* --- PPS (NAL type 34: hdr 0x44 0x01) --- */
	bs_init(&rbsp);
	bs_put_ue(&rbsp, pps_id);
	bs_put_ue(&rbsp, 0); /* pps_seq_parameter_set_id */
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.dependent_slice_segments_enabled_flag);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.output_flag_present_flag);
	bs_put_bits(&rbsp, 3, p->num_extra_slice_header_bits & 7u);
	bs_put_bit(&rbsp, p->pic_fields.bits.sign_data_hiding_enabled_flag);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.cabac_init_present_flag);
	bs_put_ue(&rbsp, p->num_ref_idx_l0_default_active_minus1);
	bs_put_ue(&rbsp, p->num_ref_idx_l1_default_active_minus1);
	bs_put_se(&rbsp, p->init_qp_minus26);
	bs_put_bit(&rbsp, p->pic_fields.bits.constrained_intra_pred_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.transform_skip_enabled_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.cu_qp_delta_enabled_flag);
	if (p->pic_fields.bits.cu_qp_delta_enabled_flag)
		bs_put_ue(&rbsp, p->diff_cu_qp_delta_depth);
	bs_put_se(&rbsp, p->pps_cb_qp_offset);
	bs_put_se(&rbsp, p->pps_cr_qp_offset);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.pps_slice_chroma_qp_offsets_present_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.weighted_pred_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.weighted_bipred_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.transquant_bypass_enabled_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.tiles_enabled_flag);
	bs_put_bit(&rbsp, p->pic_fields.bits.entropy_coding_sync_enabled_flag);
	if (p->pic_fields.bits.tiles_enabled_flag) {
		bs_put_ue(&rbsp, p->num_tile_columns_minus1);
		bs_put_ue(&rbsp, p->num_tile_rows_minus1);
		bs_put_bit(&rbsp, 0); /* uniform_spacing_flag */
		/* The last column and row are what is left. */
		for (unsigned i = 0; i < p->num_tile_columns_minus1 && i < 19; i++)
			bs_put_ue(&rbsp, p->column_width_minus1[i]);
		for (unsigned i = 0; i < p->num_tile_rows_minus1 && i < 21; i++)
			bs_put_ue(&rbsp, p->row_height_minus1[i]);
		bs_put_bit(&rbsp, p->pic_fields.bits.loop_filter_across_tiles_enabled_flag);
	}
	bs_put_bit(&rbsp, p->pic_fields.bits.pps_loop_filter_across_slices_enabled_flag);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.deblocking_filter_override_enabled_flag ||
			  p->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag ||
			  p->pps_beta_offset_div2 != 0 || p->pps_tc_offset_div2 != 0);
	if (p->slice_parsing_fields.bits.deblocking_filter_override_enabled_flag ||
	    p->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag ||
	    p->pps_beta_offset_div2 != 0 || p->pps_tc_offset_div2 != 0) {
		bs_put_bit(&rbsp, p->slice_parsing_fields.bits.deblocking_filter_override_enabled_flag);
		bs_put_bit(&rbsp, p->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag);
		if (!p->slice_parsing_fields.bits.pps_disable_deblocking_filter_flag) {
			bs_put_se(&rbsp, p->pps_beta_offset_div2);
			bs_put_se(&rbsp, p->pps_tc_offset_div2);
		}
	}
	bs_put_bit(&rbsp, lists && iq); /* pps_scaling_list_data_present_flag */
	if (lists && iq) synth_hevc_scaling_lists(&rbsp, iq);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.lists_modification_present_flag);
	bs_put_ue(&rbsp, p->log2_parallel_merge_level_minus2);
	bs_put_bit(&rbsp, p->slice_parsing_fields.bits.slice_segment_header_extension_present_flag);
	bs_put_bit(&rbsp, 0); /* pps_extension_present_flag */
	bs_put_rbsp_trailing(&rbsp);
	uint8_t pps_hdr[2] = { (uint8_t)(34u << 1), 0x01 };
	bs_emit_nal(pps, pps_hdr, 2, rbsp.buf, rbsp.len);
	bs_free(&rbsp);
}

#endif /* KOSM_VDEC_BITSTREAM_H */
