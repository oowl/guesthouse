/* SPDX-License-Identifier: MIT */
/*
 * The headers the driver writes for an AV1 frame, read back as the
 * specification does. Part of kosm_vdec_test.c.
 */
#ifndef KOSM_VDEC_TEST_AV1_H
#define KOSM_VDEC_TEST_AV1_H

/* What a decoder reads at the start of a frame's header made by av1_build()
 * with 7 bits of order hint and no tools a test does not ask for. */
struct av1_seen {
	uint32_t type, show, hint, slots, ref[AV1_REFS];
};

static uint32_t take(const uint8_t *b, size_t *at, unsigned n) {
	uint32_t v = 0;
	for (; n--; ++*at) v = v << 1 | (b[*at >> 3] >> (7 - (*at & 7)) & 1u);
	return v;
}

/* The OBU at `at`: its type, and where its payload begins and ends. */
static uint32_t av1_obu(const struct bs_writer *au, size_t at, size_t *from, size_t *to) {
	size_t size = 0, p = at + 1;
	unsigned shift = 0;
	do size |= (size_t)(au->buf[p] & 0x7f) << shift, shift += 7;
	while (au->buf[p++] & 0x80);
	CHECK((au->buf[at] & 0x87) == 2 && p + size <= au->len);
	*from = p;
	*to = p + size;
	return au->buf[at] >> 3;
}

static struct av1_seen av1_look(const uint8_t *b) {
	size_t at = 0;
	struct av1_seen s = { 0 };
	CHECK(take(b, &at, 1) == 0);
	s.type = take(b, &at, 2);
	s.show = take(b, &at, 1);
	if (!s.show) take(b, &at, 1);
	const bool key_shown = s.type == AV1_KEY && s.show;
	if (!key_shown) CHECK(take(b, &at, 1) == 0);
	CHECK(take(b, &at, 3) == 0);	/* CDF update on, no screen content, the sequence's size */
	s.hint = take(b, &at, 7);
	if (s.type == AV1_INTER) CHECK(take(b, &at, 3) == AV1_NO_PRIMARY);
	s.slots = key_shown ? 0xff : take(b, &at, 8);
	if (s.type != AV1_INTER) return s;
	CHECK(take(b, &at, 1) == 0);
	for (uint32_t i = 0; i < AV1_REFS; i++) s.ref[i] = take(b, &at, 3);
	return s;
}

static void av1_plain(VADecPictureParameterBufferAV1 *p, uint32_t type, bool show) {
	memset(p, 0, sizeof(*p));
	p->order_hint_bits_minus_1 = 6;
	p->matrix_coefficients = 2;
	p->seq_info_fields.fields.enable_order_hint = 1;
	p->seq_info_fields.fields.subsampling_x = p->seq_info_fields.fields.subsampling_y = 1;
	p->frame_width_minus1 = 127;
	p->frame_height_minus1 = 95;
	p->primary_ref_frame = AV1_NO_PRIMARY;
	p->tile_cols = p->tile_rows = 1;
	p->base_qindex = 80;
	p->mode_control_fields.bits.tx_mode = 2;
	p->superres_scale_denominator = 8;
	p->pic_info_fields.bits.frame_type = type;
	p->pic_info_fields.bits.show_frame = show;
	p->pic_info_fields.bits.uniform_tile_spacing_flag = 1;
	for (uint32_t i = 0; i < AV1_SLOTS; i++) p->ref_frame_map[i] = VA_INVALID_SURFACE;
}

/* An application with eight slots of its own that sends frames to any of them,
 * and a decoder that knows only the units: what a frame names has to be the
 * picture the application means. A tile's bytes are the picture's number. */
static void av1_references_are_the_ones_meant(unsigned frames) {
	struct kosm_av1 a = { 0 };
	uint32_t app[AV1_SLOTS] = { 0 }, host[AV1_SLOTS] = { 0 }, hint_of[64] = { 0 };
	unsigned twice = 0, full = 0;
	for (uint32_t n = 1; n <= frames; n++) {
		VADecPictureParameterBufferAV1 p;
		const uint32_t kind = n == 1 ? 0 : rnd() % 40;
		const uint32_t type = kind < 2 ? AV1_KEY : kind < 4 ? AV1_INTRA_ONLY : kind < 6 ? AV1_SWITCH : AV1_INTER;
		const bool show = n == 1 || (rnd() & 1u), all = (type == AV1_KEY && show) || type == AV1_SWITCH;
		av1_plain(&p, type, show);
		p.order_hint = (uint8_t)(rnd() & 0x7f);
		/* A surface that no slot has: there are more surfaces than slots. */
		uint32_t surface;
		bool used;
		do {
			surface = 1 + rnd() % 63;
			used = false;
			for (uint32_t i = 0; i < AV1_SLOTS; i++) used |= app[i] >> 16 == surface;
		} while (used);
		p.current_frame = surface;
		uint32_t distinct = 0;
		for (uint32_t i = 0; i < AV1_SLOTS; i++) {
			bool first = app[i] != 0;
			for (uint32_t k = 0; k < i; k++) first &= app[k] != app[i];
			distinct += first;
			if (app[i]) p.ref_frame_map[i] = app[i] >> 16;
		}
		full += distinct == AV1_SLOTS;
		for (uint32_t i = 0; i < AV1_REFS; i++) p.ref_frame_idx[i] = (uint8_t)(rnd() % AV1_SLOTS);

		uint8_t number[4] = { (uint8_t)n, (uint8_t)(n >> 8), (uint8_t)surface, 0x5a };
		const struct av1_tile tile = { number, sizeof(number) };
		struct bs_writer au;
		bs_init(&au);
		CHECK(av1_build(&au, &a, &p, 128, 96, &tile, 1));
		size_t from, to = 0, count = 0;
		CHECK(av1_obu(&au, 0, &from, &to) == 1);
		while (to < au.len) {
			CHECK(av1_obu(&au, to, &from, &to) == 6);
			const struct av1_seen s = av1_look(au.buf + from);
			const uint8_t *t = au.buf + to - sizeof(number);
			const uint32_t picture = (uint32_t)(t[0] | t[1] << 8) | (uint32_t)t[2] << 16;
			CHECK(t[3] == 0x5a);
			if (to == au.len) {
				CHECK(picture == (n & 0xffff) + (surface << 16) && s.hint == p.order_hint && s.show == show);
				CHECK(s.type == (type == AV1_SWITCH ? (uint32_t)AV1_INTER : type));
				for (uint32_t i = 0; s.type == AV1_INTER && i < AV1_REFS; i++) {
					CHECK(host[s.ref[i]] == app[p.ref_frame_idx[i]]);
					CHECK(a.slots[s.ref[i]].order_hint == hint_of[app[p.ref_frame_idx[i]] >> 16] ||
					      s.slots >> s.ref[i] & 1u);
				}
			}
			for (uint32_t i = 0; i < AV1_SLOTS; i++)
				if (s.slots >> i & 1u) host[i] = picture;
			count++;
		}
		CHECK(count == 1 || count == 2);
		twice += count == 2;
		bs_free(&au);
		hint_of[surface] = p.order_hint;
		const uint32_t refresh = all ? 0xff : rnd() % 4 ? 1u << rnd() % 8 : rnd() & rnd() & 0xff;
		for (uint32_t i = 0; i < AV1_SLOTS; i++)
			if (refresh >> i & 1u) app[i] = (n & 0xffff) + (surface << 16);
	}
	/* It did come to the case that this is about, and not always. */
	CHECK(full > frames / 100 && twice > frames / 200 && twice < full);
	av1_forget(&a);
}

/* Nothing is made up for a picture that is not there. */
static void av1_refuses_what_it_cannot_say(void) {
	struct kosm_av1 a = { 0 };
	uint8_t byte = 1;
	const struct av1_tile tile[2] = { { &byte, 1 }, { &byte, 1 } };
	VADecPictureParameterBufferAV1 p;
	struct bs_writer au;
	bs_init(&au);
	av1_plain(&p, AV1_INTER, true);
	p.current_frame = 5;
	for (uint32_t i = 0; i < AV1_SLOTS; i++) p.ref_frame_map[i] = 4;
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));	/* a start in the middle */
	av1_plain(&p, AV1_KEY, true);
	p.current_frame = 4;
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 2));	/* more tiles than it says */
	CHECK(av1_build(&au, &a, &p, 128, 96, tile, 1));
	av1_plain(&p, AV1_INTER, true);
	p.current_frame = 5;
	for (uint32_t i = 0; i < AV1_SLOTS; i++) p.ref_frame_map[i] = 4;
	p.ref_frame_idx[3] = 8;
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	p.ref_frame_idx[3] = 0;
	p.frame_width_minus1 = 128;	/* wider than the sequence */
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	p.frame_width_minus1 = 127;
	p.current_frame = 4;		/* onto its own reference */
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	p.current_frame = 5;
	p.bit_depth_idx = 1;		/* another sequence: the host's decoder is a new one */
	CHECK(!av1_build(&au, &a, &p, 128, 96, tile, 1));
	av1_plain(&p, AV1_KEY, true);
	CHECK(av1_fits(&p, false) && !av1_fits(&p, true));
	p.seq_info_fields.fields.mono_chrome = 1;
	CHECK(!av1_fits(&p, false));
	bs_free(&au);
	av1_forget(&a);
}

/* decode_signed_subexp_with_ref() and read_global_param() as in the
 * specification (5.9.25 to 5.9.28), to read back what was written. */
static uint32_t read_ns(const uint8_t *b, size_t *at, uint32_t n) {
	unsigned w = 0;
	while (n >> w) w++;
	const uint32_t m = (1u << w) - n, v = take(b, at, w - 1);
	return v < m ? v : (v << 1) - m + take(b, at, 1);
}

static uint32_t read_subexp(const uint8_t *b, size_t *at, uint32_t count) {
	uint32_t mk = 0;
	for (unsigned i = 0;; i++) {
		const unsigned b2 = i ? 3 + i - 1 : 3;
		if (count <= mk + (3u << b2)) return read_ns(b, at, count - mk) + mk;
		if (!take(b, at, 1)) return take(b, at, b2) + mk;
		mk += 1u << b2;
	}
}

static int32_t recentered(int32_t r, int32_t v) {
	return v > 2 * r ? v : v & 1 ? r - ((v + 1) >> 1) : r + (v >> 1);
}

static int32_t read_motion(const uint8_t *b, size_t *at, bool translation, bool high_precision, int k, int32_t before) {
	const int abs_bits = k >= 2 ? 12 : translation ? 9 - !high_precision : 12;
	const int bits = k >= 2 ? 15 : translation ? 3 - !high_precision : 6, diff = 16 - bits;
	const int32_t round = k % 3 == 2 ? 1 << 16 : 0, sub = k % 3 == 2 ? 1 << bits : 0, mx = 1 << abs_bits;
	const int32_t count = 2 * mx + 1, r = (before >> diff) - sub + mx;
	const int32_t v = (int32_t)read_subexp(b, at, (uint32_t)count);
	const int32_t x = r << 1 <= count ? recentered(r, v) : count - 1 - recentered(count - 1 - r, v);
	return ((x - mx) * (1 << diff)) + round;
}

static void av1_motion_reads_back(unsigned rounds) {
	for (unsigned i = 0; i < rounds; i++) {
		const bool translation = rnd() & 1u, high = rnd() & 1u;
		const int k = translation ? (int)(rnd() % 2) : (int)(rnd() % 6);
		const int mx = 1 << (k >= 2 || !translation ? 12 : 9 - !high);
		const int unit = 1 << (k >= 2 ? 1 : translation ? 13 + !high : 10);
		const int32_t round = k % 3 == 2 ? 1 << 16 : 0;
		int32_t v[2];
		for (int n = 0; n < 2; n++) {
			const int span = rnd() % 4 ? mx : 9;
			v[n] = ((int32_t)(rnd() % (2u * (unsigned)span + 1u)) - span) * unit + round;
		}
		struct bs_writer w;
		bs_init(&w);
		CHECK(av1_put_motion(&w, translation, high, k, v[0], v[1]));
		const size_t bits = w.len * 8 + (size_t)w.bit_pos;
		bs_put_rbsp_trailing(&w);
		size_t at = 0;
		CHECK(read_motion(w.buf, &at, translation, high, k, v[1]) == v[0] && at == bits);
		CHECK(!av1_put_motion(&w, translation, high, k, v[0] + unit / 2, v[1]));
		CHECK(!av1_put_motion(&w, translation, high, k, (mx + 1) * unit + round, v[1]));
		bs_free(&w);
	}
}

/* A value of a motion that a stream can have, now and then at the end of its range. */
static int32_t motion_value(bool translation, bool high_precision, int k) {
	const int mx = 1 << (k >= 2 || !translation ? 12 : 9 - !high_precision);
	const int unit = 1 << (k >= 2 ? 1 : translation ? 13 + !high_precision : 10);
	const int span = rnd() % 2 ? mx : 9;
	const int32_t v = rnd() % 8 ? (int32_t)(rnd() % (2u * (unsigned)span + 1u)) - span : rnd() & 1u ? mx : -mx;
	return v * unit + (k % 3 == 2 ? 1 << 16 : 0);
}

static void some_motion(VAWarpedMotionParamsAV1 *m, bool high_precision) {
	const uint32_t type = rnd() % 4;
	const bool translation = type == VAAV1TransformationTranslation;
	m->wmtype = (VAAV1TransformationType)type;
	for (int k = 0; k < 6; k++) {
		const bool said = type >= VAAV1TransformationRotzoom || (translation && k < 2);
		m->wmmat[k] = said ? motion_value(translation, high_precision, k) : k % 3 == 2 ? 1 << 16 : 0;
	}
	if (type != VAAV1TransformationRotzoom) return;
	m->wmmat[4] = -m->wmmat[3];
	m->wmmat[5] = m->wmmat[2];
}

static void some_grain(VAFilmGrainStructAV1 *g) {
	uint8_t *any = (uint8_t *)g;
	for (size_t i = 0; i < sizeof(*g); i++) any[i] = (uint8_t)(rnd() >> 8);
	g->film_grain_info_fields.bits.apply_grain = rnd() % 4 != 0;
	g->num_y_points = (uint8_t)(rnd() % 15);
	g->num_cb_points = (uint8_t)(rnd() % 11);
	g->num_cr_points = (uint8_t)(rnd() % 11);
	g->cb_offset &= 511;
	g->cr_offset &= 511;
}

/* global_motion_params() (5.9.24); `before` is prevGmParams. */
static void read_global_motion(const uint8_t *b, size_t *at, const VADecPictureParameterBufferAV1 *p,
			       int32_t before[AV1_REFS][6]) {
	const bool high = p->pic_info_fields.bits.allow_high_precision_mv;
	for (uint32_t i = 0; i < AV1_REFS; i++) {
		uint32_t type = VAAV1TransformationIdentity;
		if (take(b, at, 1))
			type = take(b, at, 1) ? VAAV1TransformationRotzoom
			       : take(b, at, 1) ? VAAV1TransformationTranslation : VAAV1TransformationAffine;
		CHECK(type == (uint32_t)p->wm[i].wmtype);
		const bool translation = type == VAAV1TransformationTranslation;
		int32_t v[6] = { 0, 0, 1 << 16, 0, 0, 1 << 16 };
		if (type >= VAAV1TransformationRotzoom) {
			for (int k = 2; k < (type == VAAV1TransformationAffine ? 6 : 4); k++)
				v[k] = read_motion(b, at, false, high, k, before[i][k]);
			if (type == VAAV1TransformationRotzoom) {
				v[4] = -v[3];
				v[5] = v[2];
			}
		}
		for (int k = 0; type != VAAV1TransformationIdentity && k < 2; k++)
			v[k] = read_motion(b, at, translation, high, k, before[i][k]);
		CHECK(memcmp(v, p->wm[i].wmmat, sizeof(v)) == 0);
	}
}

/* film_grain_params() (5.9.30) of a frame with 4:2:0. */
static void read_film_grain(const uint8_t *b, size_t *at, const VAFilmGrainStructAV1 *g, bool inter) {
	CHECK(take(b, at, 1) == g->film_grain_info_fields.bits.apply_grain);
	if (!g->film_grain_info_fields.bits.apply_grain) return;
	CHECK(take(b, at, 16) == g->grain_seed);
	if (inter) CHECK(take(b, at, 1) == 1);
	const uint32_t y = take(b, at, 4);
	CHECK(y == g->num_y_points);
	for (uint32_t i = 0; i < y; i++)
		CHECK(take(b, at, 8) == g->point_y_value[i] && take(b, at, 8) == g->point_y_scaling[i]);
	const uint32_t from_luma = take(b, at, 1);
	CHECK(from_luma == g->film_grain_info_fields.bits.chroma_scaling_from_luma);
	uint32_t cb = 0, cr = 0;
	if (!from_luma && y) {
		cb = take(b, at, 4);
		CHECK(cb == g->num_cb_points);
		for (uint32_t i = 0; i < cb; i++)
			CHECK(take(b, at, 8) == g->point_cb_value[i] && take(b, at, 8) == g->point_cb_scaling[i]);
		cr = take(b, at, 4);
		CHECK(cr == g->num_cr_points);
		for (uint32_t i = 0; i < cr; i++)
			CHECK(take(b, at, 8) == g->point_cr_value[i] && take(b, at, 8) == g->point_cr_scaling[i]);
	}
	CHECK(take(b, at, 2) == g->film_grain_info_fields.bits.grain_scaling_minus_8);
	const uint32_t lag = take(b, at, 2), luma = 2 * lag * (lag + 1), chroma = y ? luma + 1 : luma;
	CHECK(lag == g->film_grain_info_fields.bits.ar_coeff_lag);
	for (uint32_t i = 0; y && i < luma; i++) CHECK((int)take(b, at, 8) - 128 == g->ar_coeffs_y[i]);
	for (uint32_t i = 0; (from_luma || cb) && i < chroma; i++)
		CHECK((int)take(b, at, 8) - 128 == g->ar_coeffs_cb[i]);
	for (uint32_t i = 0; (from_luma || cr) && i < chroma; i++)
		CHECK((int)take(b, at, 8) - 128 == g->ar_coeffs_cr[i]);
	CHECK(take(b, at, 2) == g->film_grain_info_fields.bits.ar_coeff_shift_minus_6);
	CHECK(take(b, at, 2) == g->film_grain_info_fields.bits.grain_scale_shift);
	if (cb) CHECK(take(b, at, 8) == g->cb_mult && take(b, at, 8) == g->cb_luma_mult && take(b, at, 9) == g->cb_offset);
	if (cr) CHECK(take(b, at, 8) == g->cr_mult && take(b, at, 8) == g->cr_luma_mult && take(b, at, 9) == g->cr_offset);
	CHECK(take(b, at, 1) == g->film_grain_info_fields.bits.overlap_flag);
	CHECK(take(b, at, 1) == g->film_grain_info_fields.bits.clip_to_restricted_range);
}

/* Motion and grain are the end of a frame's header. What is before them is as
 * long as in the same frame without either, and a motion is told by the one of
 * the frame's primary reference, which came with that one's header. */
static void av1_motion_and_grain_read_back(unsigned frames) {
	struct kosm_av1 a = { .max_w = 128, .max_h = 96 };
	unsigned moved = 0, grained = 0;
	for (uint32_t i = 0; i < AV1_SLOTS; i++) av1_no_motion(a.slots[i].gm);
	for (unsigned n = 0; n < frames; n++) {
		VADecPictureParameterBufferAV1 p;
		const uint32_t type = rnd() % 8 ? AV1_INTER : rnd() & 1u ? AV1_KEY : AV1_INTRA_ONLY;
		const bool inter = type == AV1_INTER, show = rnd() & 1u;
		av1_plain(&p, type, show);
		p.current_frame = 9;
		p.seq_info_fields.fields.film_grain_params_present = rnd() & 1u;
		p.pic_info_fields.bits.showable_frame = !show && (rnd() & 1u);
		p.pic_info_fields.bits.allow_high_precision_mv = inter && (rnd() & 1u);
		if (inter && rnd() % 4) p.primary_ref_frame = (uint8_t)(rnd() % AV1_REFS);
		uint32_t ref[AV1_REFS];
		for (uint32_t i = 0; i < AV1_REFS; i++) ref[i] = rnd() % AV1_SLOTS;
		const bool grain = p.seq_info_fields.fields.film_grain_params_present &&
				   (show || p.pic_info_fields.bits.showable_frame);

		struct bs_writer w;
		struct kosm_av1_picture next;
		size_t slots_at;
		bs_init(&w);
		CHECK(av1_frame_header(&w, &a, &p, ref, &next, &slots_at));
		size_t at = w.len * 8u + (size_t)w.bit_pos - (inter ? AV1_REFS : 0u) - grain;
		bs_free(&w);

		for (uint32_t i = 0; inter && i < AV1_REFS; i++)
			some_motion(&p.wm[i], p.pic_info_fields.bits.allow_high_precision_mv);
		if (grain) some_grain(&p.film_grain_info);
		int32_t before[AV1_REFS][6];
		av1_no_motion(before);
		if (p.primary_ref_frame != AV1_NO_PRIMARY) memcpy(before, a.slots[ref[p.primary_ref_frame]].gm, sizeof(before));
		bs_init(&w);
		CHECK(av1_frame_header(&w, &a, &p, ref, &next, &slots_at));
		const size_t end = w.len * 8u + (size_t)w.bit_pos;
		bs_put_rbsp_trailing(&w);
		if (inter) read_global_motion(w.buf, &at, &p, before);
		if (grain) read_film_grain(w.buf, &at, &p.film_grain_info, inter);
		CHECK(at == end);
		bs_free(&w);
		moved += inter && p.wm[0].wmtype != VAAV1TransformationIdentity;
		grained += grain && p.film_grain_info.film_grain_info_fields.bits.apply_grain;
		a.slots[rnd() % AV1_SLOTS] = next;
	}
	CHECK(moved > frames / 4 && grained > frames / 8);
}

/* Any parameters, with buffers exactly as large as they say. */
static void broken_av1_stays_in_its_buffers(unsigned rounds) {
	struct kosm_av1 a = { 0 };
	unsigned built = 0;
	for (unsigned i = 0; i < rounds; i++) {
		VADecPictureParameterBufferAV1 p;
		av1_plain(&p, i % 8 ? rnd() % 4 : (uint32_t)AV1_KEY, rnd() & 1u);
		/* Half of them with motion and grain that are right, or were before this: */
		const bool rich = rnd() & 1u;
		for (uint32_t k = 0; rich && k < AV1_REFS; k++)
			some_motion(&p.wm[k], p.pic_info_fields.bits.allow_high_precision_mv);
		if (rich) {
			p.seq_info_fields.fields.film_grain_params_present = 1;
			some_grain(&p.film_grain_info);
		}
		for (unsigned k = rnd() % 12; k--;) ((uint8_t *)&p)[rnd() % sizeof(p)] = (uint8_t)(rnd() >> 8);
		p.anchor_frames_list = NULL;
		for (uint32_t k = 0; k < AV1_SLOTS; k++) p.ref_frame_map[k] = 1 + rnd() % 12;
		p.current_frame = 1 + rnd() % 12;
		struct av1_tile tiles[8];
		const uint32_t n = 1 + rnd() % 8;
		if (rnd() & 1u) p.tile_cols = (uint8_t)n, p.tile_rows = 1;
		for (uint32_t k = 0; k < n; k++) {
			tiles[k].size = 1 + rnd() % 40;
			uint8_t *data = malloc(tiles[k].size);
			if (!data) abort();
			memset(data, (int)k, tiles[k].size);
			tiles[k].data = data;
		}
		struct bs_writer au;
		bs_init(&au);
		if (av1_fits(&p, rnd() & 1u) && av1_build(&au, &a, &p, 128, 96, tiles, n)) built++;
		else av1_forget(&a);
		bs_free(&au);
		for (uint32_t k = 0; k < n; k++) free((void *)(uintptr_t)tiles[k].data);
	}
	CHECK(built > rounds / 100);
	av1_forget(&a);
}

#endif
