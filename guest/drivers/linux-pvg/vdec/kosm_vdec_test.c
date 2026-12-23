/* SPDX-License-Identifier: MIT */
/*
 * Checks of what the driver does to a stream, with no VM and no decoder:
 * slices that lean on the original parameter sets come out with the numbers
 * written in and everything else as it was, and no slice, however broken,
 * leads a read or write out of its buffer (run it with -fsanitize=address).
 * What it asks a host is checked in kosm_vdec_test_host.h, and the
 * headers it writes for AV1 in kosm_vdec_test_av1.h.
 *
 *   make check
 */
#include "kosm_drv_video.c"

#include <signal.h>
#include <sys/wait.h>

static int failures;
#define CHECK(x) do { \
	if (!(x)) { \
		fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #x); \
		failures++; \
	} \
} while (0)

static uint32_t seed = 1;
static uint32_t rnd(void) {
	seed ^= seed << 13;
	seed ^= seed >> 17;
	seed ^= seed << 5;
	return seed;
}

#include "kosm_vdec_test_av1.h"
#include "kosm_vdec_test_host.h"

/* Slice data: any bytes, with zeros often enough to need emulation bytes. */
static void put_data(struct bs_writer *w, unsigned bits) {
	for (; bits >= 8; bits -= 8) bs_put_byte(w, rnd() % 3 ? 0 : (uint8_t)rnd());
	while (bits--) bs_put_bit(w, rnd() & 1u);
}

/* The bits from `at` to the end of a NAL without its emulation bytes. */
struct plain {
	uint8_t buf[8192];
	struct bs_reader r;
};
static void plain_of(struct plain *p, const struct bs_writer *au) {
	size_t len = au->len;
	const uint8_t *nal = nal_without_start_code(au->buf, &len);
	p->r = (struct bs_reader){ .buf = p->buf, .bits = nal_unescape(p->buf, sizeof(p->buf), nal, len) * 8u };
}

static void h264_counts_are_written_in(bool cabac, uint32_t slice_type, uint32_t l0, uint32_t l1) {
	VAPictureParameterBufferH264 p;
	memset(&p, 0, sizeof(p));
	p.seq_fields.bits.frame_mbs_only_flag = 1;
	p.seq_fields.bits.log2_max_frame_num_minus4 = rnd() % 13;
	p.seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 = rnd() % 13;
	p.pic_fields.bits.entropy_coding_mode_flag = cabac;
	const uint32_t frame_num = rnd() & 15u, poc = rnd() & 15u, first_mb = rnd() % 5000, tail = rnd() & 0x7fffu;
	const unsigned data_bits = 8u * (rnd() % 200) + (cabac ? 0 : rnd() % 8);
	const uint32_t data_seed = rnd() | 1u;

	struct bs_writer rbsp, au, want;
	bs_init(&rbsp);
	bs_init(&au);
	bs_init(&want);
	/* Written twice: as the stream had it, and as it has to come out. */
	size_t data_at = 0;
	for (int out = 0; out < 2; out++) {
		struct bs_writer *w = out ? &want : &rbsp;
		bs_put_bits(w, 8, 0x41);
		bs_put_ue(w, first_mb);
		bs_put_ue(w, slice_type);
		bs_put_ue(w, 3);
		bs_put_bits(w, (int)p.seq_fields.bits.log2_max_frame_num_minus4 + 4, frame_num);
		bs_put_bits(w, (int)p.seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 + 4, poc);
		if (slice_type == 1) bs_put_bit(w, 1);
		bs_put_bit(w, out && (l0 || (slice_type == 1 && l1)));
		if (out && (l0 || (slice_type == 1 && l1))) {
			bs_put_ue(w, l0);
			if (slice_type == 1) bs_put_ue(w, l1);
		}
		bs_put_bits(w, 15, tail);
		if (!out) data_at = w->len * 8 + (size_t)w->bit_pos;
		while (cabac && w->bit_pos) bs_put_bit(w, 1);
		uint32_t keep = seed;
		seed = data_seed;
		put_data(w, data_bits);
		seed = keep;
		bs_put_rbsp_trailing(w);
	}
	struct bs_writer in;
	bs_init(&in);
	bs_emit_nal(&in, rbsp.buf, 1, rbsp.buf + 1, rbsp.len - 1);
	struct slice_fix fix;
	CHECK(h264_slice_look(in.buf + 4, in.len - 4, &p, l0, l1, &fix));
	CHECK(fix.pps_id == 3);
	CHECK(fix.rewrite == (l0 || (slice_type == 1 && l1)));
	if (fix.rewrite) {
		CHECK(h264_slice_rewrite(&au, in.buf + 4, in.len - 4, cabac, l0, l1, data_at, &fix));
		static struct plain got;
		plain_of(&got, &au);
		CHECK(got.r.bits == want.len * 8 && memcmp(got.buf, want.buf, want.len) == 0);
	}
	bs_free(&in);
	bs_free(&rbsp);
	bs_free(&au);
	bs_free(&want);
}

static void hevc_sets_are_written_out(bool by_index, unsigned refs) {
	VAPictureParameterBufferHEVC p;
	memset(&p, 0, sizeof(p));
	p.pic_width_in_luma_samples = 1920;
	p.pic_height_in_luma_samples = 1080;
	p.log2_diff_max_min_luma_coding_block_size = 3;
	p.log2_max_pic_order_cnt_lsb_minus4 = 4;
	p.num_short_term_ref_pic_sets = 5;
	p.CurrPic.pic_order_cnt = 100;
	for (unsigned i = 0; i < 15; i++) {
		p.ReferenceFrames[i].picture_id = VA_INVALID_SURFACE;
		p.ReferenceFrames[i].flags = VA_PICTURE_HEVC_INVALID;
	}
	/* 97 and 90 before (the second kept for later pictures only), 104 after. */
	static const int32_t poc[3] = { 90, 104, 97 };
	static const uint32_t flags[3] = { 0, VA_PICTURE_HEVC_RPS_ST_CURR_AFTER, VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE };
	for (unsigned i = 0; i < refs; i++) {
		p.ReferenceFrames[i].picture_id = 1;
		p.ReferenceFrames[i].pic_order_cnt = poc[i];
		p.ReferenceFrames[i].flags = flags[i];
	}
	struct bs_writer w[2], in, au;
	const uint32_t data_seed = rnd() | 1u, tail = rnd() & 0x7ffffu, own = rnd() & 0x7ffu;
	size_t data_byte = 0;
	p.st_rps_bits = by_index ? 0 : 11;
	for (int out = 0; out < 2; out++) {
		bs_init(&w[out]);
		bs_put_bits(&w[out], 16, (1u << 9) | 1u);	/* TRAIL_R */
		bs_put_bit(&w[out], 1);
		bs_put_ue(&w[out], 2);				/* PPS */
		bs_put_ue(&w[out], 1);				/* P */
		bs_put_bits(&w[out], 8, 100);
		if (!out && by_index) {
			bs_put_bit(&w[out], 1);
			bs_put_bits(&w[out], 3, 4);
		} else if (!out) {
			bs_put_bit(&w[out], 0);
			bs_put_bits(&w[out], 11, own);
		} else {
			bs_put_bit(&w[out], 0);
			bs_put_ue(&w[out], refs >= 3 ? 2 : refs >= 1 ? 1 : 0);
			bs_put_ue(&w[out], refs >= 2 ? 1 : 0);
			if (refs >= 3) {
				bs_put_ue(&w[out], 2);		/* 97 */
				bs_put_bit(&w[out], 1);
				bs_put_ue(&w[out], 6);		/* 90 */
				bs_put_bit(&w[out], 0);
			} else if (refs >= 1) {
				bs_put_ue(&w[out], 9);
				bs_put_bit(&w[out], 0);
			}
			if (refs >= 2) {
				bs_put_ue(&w[out], 3);		/* 104 */
				bs_put_bit(&w[out], 1);
			}
		}
		bs_put_bits(&w[out], 19, tail);
		bs_put_rbsp_trailing(&w[out]);
		if (!out) data_byte = w[out].len;
		uint32_t keep = seed;
		seed = data_seed;
		put_data(&w[out], 8 * 300);
		seed = keep;
		bs_put_byte(&w[out], 0x80);
	}
	bs_init(&in);
	bs_init(&au);
	bs_emit_nal(&in, w[0].buf, 2, w[0].buf + 2, w[0].len - 2);
	struct slice_fix fix;
	CHECK(hevc_slice_look(in.buf + 4, in.len - 4, &p, &fix));
	CHECK(fix.pps_id == 2 && fix.rewrite);
	CHECK(hevc_slice_rewrite(&au, in.buf + 4, in.len - 4, &p, data_byte, &fix));
	static struct plain got;
	plain_of(&got, &au);
	CHECK(got.r.bits == w[1].len * 8 && memcmp(got.buf, w[1].buf, w[1].len) == 0);
	bs_free(&in);
	bs_free(&au);
	bs_free(&w[0]);
	bs_free(&w[1]);
}

/* Anything an application may hand over, exactly as large as it says. */
static void broken_slices_stay_in_their_buffers(unsigned rounds) {
	static struct kosm_va_context c;
	for (unsigned i = 0; i < rounds; i++) {
		size_t len = rnd() % 64 + (rnd() % 8 ? 0 : 1000);
		uint8_t *nal = malloc(len ? len : 1);
		if (!nal) abort();
		for (size_t k = 0; k < len; k++) nal[k] = rnd() % 4 ? (uint8_t)rnd() : 0;
		if (len) nal[0] = i & 1u ? 0x41 : (uint8_t)((rnd() % 22) << 1);
		uint8_t *pic = (uint8_t *)&c.pic, *iq = (uint8_t *)&c.iq;
		for (size_t k = 0; k < sizeof(c.pic); k++) pic[k] = rnd() % 3 ? 0 : (uint8_t)rnd();
		for (size_t k = 0; k < sizeof(c.iq); k++) iq[k] = (uint8_t)rnd();
		c.codec = i & 1u ? VDEC_CODEC_H264 : VDEC_CODEC_HEVC;
		c.profile = i & 1u ? VAProfileH264High : VAProfileHEVCMain;
		c.has_iq = rnd() & 1u;
		struct kosm_va_slice sl = {
			.data_at = rnd() % 700, .l0_minus1 = (uint8_t)rnd(), .l1_minus1 = (uint8_t)rnd(),
		};
		struct bs_writer au;
		bs_init(&au);
		(void)picture_put_slice(&au, &c, &sl, nal, len);
		bs_free(&au);
		free(nal);
	}
	bs_free(&c.sent_sps);
	bs_free(&c.sent_pps);
}

/* The first answer is found behind what the host said to somebody before. */
static void the_first_answer_is_found(void) {
	for (unsigned before = 0; before < 100000; before = before * 3 + 1) {
		int fd[2];
		if (pipe(fd)) abort();
		uint8_t *stale = malloc(before + 1);
		if (!stale) abort();
		for (unsigned i = 0; i < before; i++) stale[i] = (uint8_t)rnd();
		if (before >= 100) memcpy(stale + 50, "VDEC", 4);
		struct vdec_msg_hdr rsp;
		pid_t child = fork();
		if (child == 0) {
			(void)kosm_vdec_write_all(fd[1], stale, before);
			(void)kosm_vdec_send_hdr(fd[1], VDEC_RSP_OK, 7, 0, 0x123456789abcull, 0, 0, 0);
			_exit(0);
		}
		CHECK(vdec_read_first_ok(fd[0], 0x123456789abcull, &rsp) && rsp.session_id == 7);
		free(stale);
		close(fd[0]);
		close(fd[1]);
	}
}

int main(int argc, char **argv) {
	unsigned rounds = argc > 1 ? (unsigned)atoi(argv[1]) : 200000;
	for (unsigned i = 0; i < 2000; i++) {
		static const uint32_t types[3] = { 0, 1, 2 };	/* P, B, I */
		h264_counts_are_written_in(i & 1u, types[rnd() % 2], rnd() % 16, rnd() % 16);
		hevc_sets_are_written_out(i & 1u, rnd() % 4);
	}
	h264_counts_are_written_in(true, 0, 0, 5);	/* one reference: as it came */
	the_first_answer_is_found();
	signal(SIGPIPE, SIG_IGN);	/* a host that has gone is an error to the driver */
	setenv("KOSM_VDEC_GPU_COPY", "0", 1);	/* the pictures here are nobody's */
	only_what_the_host_decodes_is_offered();
	a_vp9_frame_goes_out_as_it_is();
	a_surface_has_its_own_picture_or_none();
	videos_beyond_the_budget_are_refused_at_once();
	the_largest_picture_has_a_surface();
	an_av1_frame_finds_its_tiles_and_its_surface();
	av1_references_are_the_ones_meant(20000);
	av1_refuses_what_it_cannot_say();
	av1_motion_reads_back(rounds / 4);
	av1_motion_and_grain_read_back(rounds / 4);
	broken_av1_stays_in_its_buffers(rounds / 4);
	broken_slices_stay_in_their_buffers(rounds);
	if (failures) fprintf(stderr, "%d checks failed\n", failures);
	else printf("ok\n");
	return failures != 0;
}
