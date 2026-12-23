/* SPDX-License-Identifier: MIT */
/*
 * Slice headers that fit the parameter sets this driver makes up. Included by
 * kosm_drv_video.c after kosm_vdec_bitstream.h.
 *
 * VA-API hands over parsed parameters and the slices as they were in the
 * stream, but not the stream's parameter sets, which VideoToolbox needs. The
 * driver writes sets of its own (kosm_vdec_bitstream.h), and a slice header
 * may lean on what only the original ones said:
 *
 * - H.264: a P or B slice without num_ref_idx_active_override_flag has as
 *   many reference indices as its PPS says. VA-API gives the number of each
 *   slice. The PPS written here says one, so such a slice gets the flag and
 *   its numbers.
 * - HEVC: a slice may name one of the SPS's short-term reference picture
 *   sets, or predict its own from one. The SPS written here has none, so the
 *   slice gets the set itself, from the reference pictures VA-API lists.
 *
 * Slices that need neither go on as they are.
 */
#ifndef KOSM_VDEC_SLICE_H
#define KOSM_VDEC_SLICE_H

/* A slice header is read from its first bytes without emulation prevention. */
#define KOSM_SLICE_PEEK 512u

struct bs_reader {
	const uint8_t *buf;
	size_t bits;
	size_t pos;
	bool bad;	/* read past the end, or a number out of range */
};

static uint32_t br_u(struct bs_reader *r, unsigned n) {
	uint32_t v = 0;
	for (unsigned i = 0; i < n; i++) {
		if (r->pos >= r->bits) {
			r->bad = true;
			return 0;
		}
		v = (v << 1) | ((r->buf[r->pos >> 3] >> (7 - (r->pos & 7))) & 1u);
		r->pos++;
	}
	return v;
}

static uint32_t br_ue(struct bs_reader *r) {
	unsigned zeros = 0;
	while (br_u(r, 1) == 0) {
		if (r->bad || ++zeros > 31) {
			r->bad = true;
			return 0;
		}
	}
	return (uint32_t)(((uint64_t)1 << zeros) - 1u + br_u(r, zeros));
}

/* Drops emulation prevention bytes; returns the bytes written to dst. */
static size_t nal_unescape(uint8_t *dst, size_t dst_len, const uint8_t *src, size_t src_len) {
	size_t out = 0;
	unsigned zeros = 0;
	for (size_t i = 0; i < src_len && out < dst_len; i++) {
		if (zeros >= 2 && src[i] == 3) {
			zeros = 0;
			continue;
		}
		zeros = src[i] == 0 ? zeros + 1 : 0;
		dst[out++] = src[i];
	}
	return out;
}

/* The NAL behind a start code, if the application left one in. */
static const uint8_t *nal_without_start_code(const uint8_t *data, size_t *len) {
	if (*len >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1) {
		*len -= 4;
		return data + 4;
	}
	if (*len >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1) {
		*len -= 3;
		return data + 3;
	}
	return data;
}

static void bs_copy_bits(struct bs_writer *w, struct bs_reader *r, size_t bits) {
	/* Whole bytes at once when the writer stands on a byte. */
	while (bits >= 8 && w->bit_pos == 0 && (r->pos & 7) == 0 && r->pos + bits <= r->bits) {
		size_t n = bits / 8;
		bs_put_raw_bytes(w, r->buf + (r->pos >> 3), n);
		r->pos += n * 8;
		bits -= n * 8;
	}
	for (; bits >= 8; bits -= 8) bs_put_byte(w, (uint8_t)br_u(r, 8));
	if (bits) bs_put_bits(w, (int)bits, br_u(r, (unsigned)bits));
}

struct slice_fix {
	uint32_t pps_id;	/* the PPS the slice names */
	bool b_slice;
	bool rewrite;
	size_t cut_at;		/* the bits [cut_at, cut_end) of the NAL give way */
	size_t cut_end;
};

/* Reads an H.264 slice header as far as the reference index counts.
 * Returns false for one that cannot be read or decoded here. */
static bool h264_slice_look(const uint8_t *nal, size_t len, const VAPictureParameterBufferH264 *p,
			    uint32_t l0_minus1, uint32_t l1_minus1, struct slice_fix *fix) {
	uint8_t head[KOSM_SLICE_PEEK];
	struct bs_reader r = { .buf = head, .bits = nal_unescape(head, sizeof(head), nal, len) * 8u };
	memset(fix, 0, sizeof(*fix));
	uint32_t nal_type = br_u(&r, 8) & 0x1fu;
	if (nal_type != 1 && nal_type != 5) return false;	/* no data partitions, no layers */
	br_ue(&r);						/* first_mb_in_slice */
	uint32_t type = br_ue(&r) % 5u;
	fix->pps_id = br_ue(&r);
	br_u(&r, p->seq_fields.bits.log2_max_frame_num_minus4 + 4u);
	bool field = false;
	if (!p->seq_fields.bits.frame_mbs_only_flag) {
		field = br_u(&r, 1);
		if (field) br_u(&r, 1);
	}
	if (nal_type == 5) br_ue(&r);				/* idr_pic_id */
	if (p->seq_fields.bits.pic_order_cnt_type == 0) {
		br_u(&r, p->seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 + 4u);
		if (p->pic_fields.bits.pic_order_present_flag && !field) br_ue(&r);
	}
	if (p->pic_fields.bits.redundant_pic_cnt_present_flag) br_ue(&r);
	fix->b_slice = type == 1;
	if (type == 1) br_u(&r, 1);				/* direct_spatial_mv_pred_flag */
	if (type == 0 || type == 1 || type == 3) {		/* P, B, SP */
		size_t at = r.pos;
		bool own = br_u(&r, 1);
		if (!own && (l0_minus1 || (type == 1 && l1_minus1))) {
			fix->rewrite = true;
			fix->cut_at = at;
			fix->cut_end = at + 1u;
		}
	}
	return !r.bad && fix->pps_id < 256u;
}

/* The slice with its own reference index counts, as a whole NAL. */
static bool h264_slice_rewrite(struct bs_writer *au, const uint8_t *nal, size_t len, bool cabac,
			       uint32_t l0_minus1, uint32_t l1_minus1, size_t data_bit,
			       const struct slice_fix *fix) {
	uint8_t *plain = malloc(len);
	if (!plain) return false;
	size_t n = nal_unescape(plain, len, nal, len);
	while (n > 1 && plain[n - 1] == 0) n--;			/* cabac_zero_words, padding */
	struct bs_reader r = { .buf = plain, .bits = n * 8u };
	struct bs_writer w;
	bs_init(&w);
	bool ok = data_bit >= fix->cut_end && data_bit < r.bits;
	if (ok) {
		bs_copy_bits(&w, &r, fix->cut_at);
		bs_put_bit(&w, 1);
		bs_put_ue(&w, l0_minus1);
		if (fix->b_slice) bs_put_ue(&w, l1_minus1);
		r.pos = fix->cut_end;
		bs_copy_bits(&w, &r, data_bit - r.pos);
		if (cabac) {
			/* The data starts on a byte, after ones. */
			while (w.bit_pos != 0) bs_put_bit(&w, 1);
			r.pos = (r.pos + 7u) & ~(size_t)7u;
			bs_copy_bits(&w, &r, r.bits - r.pos);
		} else {
			/* To the stop bit, the last one set, and zeros after it. */
			size_t end = r.bits;
			while (end > r.pos && !((plain[(end - 1) >> 3] >> (7 - ((end - 1) & 7))) & 1u)) end--;
			bs_copy_bits(&w, &r, end - r.pos);
			while (w.bit_pos != 0) bs_put_bit(&w, 0);
		}
		ok = !r.bad && !w.oom && w.len > 1;
	}
	if (ok) bs_emit_nal(au, w.buf, 1, w.buf + 1, w.len - 1);
	bs_free(&w);
	free(plain);
	return ok;
}

static unsigned ceil_log2(uint32_t v) {
	unsigned bits = 0;
	while (bits < 32 && ((uint64_t)1 << bits) < v) bits++;
	return bits;
}

/* Reads an HEVC slice segment header as far as its short-term reference
 * picture set. */
static bool hevc_slice_look(const uint8_t *nal, size_t len, const VAPictureParameterBufferHEVC *p,
			    struct slice_fix *fix) {
	uint8_t head[KOSM_SLICE_PEEK];
	struct bs_reader r = { .buf = head, .bits = nal_unescape(head, sizeof(head), nal, len) * 8u };
	memset(fix, 0, sizeof(*fix));
	uint32_t nal_type = (br_u(&r, 16) >> 9) & 0x3fu;
	if (nal_type > 21) return false;
	bool first = br_u(&r, 1);
	if (nal_type >= 16) br_u(&r, 1);			/* no_output_of_prior_pics_flag */
	fix->pps_id = br_ue(&r);
	if (!first) {
		bool dependent = p->slice_parsing_fields.bits.dependent_slice_segments_enabled_flag && br_u(&r, 1);
		unsigned ctb = p->log2_min_luma_coding_block_size_minus3 + 3u +
			       p->log2_diff_max_min_luma_coding_block_size;
		if (ctb > 6) return false;
		uint32_t w = (p->pic_width_in_luma_samples + (1u << ctb) - 1u) >> ctb;
		uint32_t h = (p->pic_height_in_luma_samples + (1u << ctb) - 1u) >> ctb;
		br_u(&r, ceil_log2(w * h));
		if (dependent) return !r.bad && fix->pps_id < 64u;	/* the rest is the slice's before it */
	}
	br_u(&r, p->num_extra_slice_header_bits);
	br_ue(&r);						/* slice_type */
	if (p->slice_parsing_fields.bits.output_flag_present_flag) br_u(&r, 1);
	if (nal_type != 19 && nal_type != 20) {			/* not an IDR */
		br_u(&r, p->log2_max_pic_order_cnt_lsb_minus4 + 4u);
		uint32_t sets = p->num_short_term_ref_pic_sets;
		if (sets > 0) {
			fix->rewrite = true;
			fix->cut_at = r.pos;
			if (br_u(&r, 1)) br_u(&r, ceil_log2(sets));
			else r.pos += p->st_rps_bits;
			fix->cut_end = r.pos;
		}
		/* Long-term pictures the SPS listed have no other place here. */
		if (p->slice_parsing_fields.bits.long_term_ref_pics_present_flag && p->num_long_term_ref_pic_sps)
			return false;
	}
	return !r.bad && r.pos <= r.bits && fix->pps_id < 64u;
}

/* short_term_ref_pic_set_sps_flag = 0 and the set, from the picture's
 * references. In an SPS without sets nothing says that one is predicted. */
static void hevc_put_ref_pic_set(struct bs_writer *w, const VAPictureParameterBufferHEVC *p) {
	struct {
		int32_t delta;
		bool used;
	} set[2][15];
	unsigned count[2] = { 0, 0 };
	for (size_t i = 0; i < sizeof(p->ReferenceFrames) / sizeof(p->ReferenceFrames[0]); i++) {
		const VAPictureHEVC *ref = &p->ReferenceFrames[i];
		if (ref->picture_id == VA_INVALID_SURFACE ||
		    (ref->flags & (VA_PICTURE_HEVC_INVALID | VA_PICTURE_HEVC_LONG_TERM_REFERENCE |
				   VA_PICTURE_HEVC_RPS_LT_CURR)))
			continue;
		int64_t delta = (int64_t)ref->pic_order_cnt - p->CurrPic.pic_order_cnt;
		if (delta == 0 || delta > 32768 || delta < -32768) continue;	/* no picture's */
		unsigned side = delta > 0;
		int32_t dist = (int32_t)(side ? delta : -delta);
		unsigned at = count[side];
		if (at == 15) continue;
		while (at > 0 && set[side][at - 1].delta > dist) {
			set[side][at] = set[side][at - 1];
			at--;
		}
		set[side][at].delta = dist;
		set[side][at].used = (ref->flags & (VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE |
						    VA_PICTURE_HEVC_RPS_ST_CURR_AFTER)) != 0;
		count[side]++;
	}
	bs_put_bit(w, 0);
	bs_put_ue(w, count[0]);
	bs_put_ue(w, count[1]);
	for (unsigned side = 0; side < 2; side++) {
		int32_t last = 0;
		for (unsigned i = 0; i < count[side]; i++) {
			bs_put_ue(w, (uint32_t)(set[side][i].delta - last - 1));
			bs_put_bit(w, set[side][i].used);
			last = set[side][i].delta;
		}
	}
}

/* The slice with its reference picture set written out, as a whole NAL. */
static bool hevc_slice_rewrite(struct bs_writer *au, const uint8_t *nal, size_t len,
			       const VAPictureParameterBufferHEVC *p, size_t data_byte,
			       const struct slice_fix *fix) {
	uint8_t *plain = malloc(len);
	if (!plain) return false;
	size_t n = nal_unescape(plain, len, nal, len);
	struct bs_reader r = { .buf = plain, .bits = n * 8u };
	struct bs_writer w;
	bs_init(&w);
	/* The header ends with a one and zeros up to the data's first byte. */
	size_t end = data_byte * 8u;
	bool ok = data_byte <= n && end > fix->cut_end;
	if (ok) {
		while (end > fix->cut_end && !((plain[(end - 1) >> 3] >> (7 - ((end - 1) & 7))) & 1u)) end--;
		ok = end > fix->cut_end;
	}
	if (ok) {
		bs_copy_bits(&w, &r, fix->cut_at);
		hevc_put_ref_pic_set(&w, p);
		r.pos = fix->cut_end;
		bs_copy_bits(&w, &r, end - r.pos);
		while (w.bit_pos != 0) bs_put_bit(&w, 0);
		r.pos = data_byte * 8u;
		bs_copy_bits(&w, &r, r.bits - r.pos);
		ok = !r.bad && !w.oom && w.len > 2;
	}
	if (ok) bs_emit_nal(au, w.buf, 2, w.buf + 2, w.len - 2);
	bs_free(&w);
	free(plain);
	return ok;
}

#endif /* KOSM_VDEC_SLICE_H */
