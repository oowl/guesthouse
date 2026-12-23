/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
/* What of a VP9 unit has to be known before VideoToolbox sees it: whether its frames can be decoded
 * at all, and the picture they are for. VP9 has no parameter sets, every whole frame says it. */
#ifndef GUESTHOUSE_VDEC_VP9_H
#define GUESTHOUSE_VDEC_VP9_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define VP9_MAX_FRAMES 8

/* What a decoder is made for. */
struct vp9_format {
	uint32_t profile, bits, w, h;
};

struct vp9_frame {
	bool existing;        /* shows the picture of slot `refs` and decodes nothing */
	bool key, whole;      /* whole: needs no other picture (a key frame or an intra-only one) */
	uint8_t refs;         /* the reference slots it reads, one bit each */
	uint8_t refresh;      /* the slots its picture goes to */
	struct vp9_format fmt; /* w is 0 where the frame takes its size from a reference */
};

struct vp9_bits {
	const uint8_t *b;
	size_t len, pos;
	bool bad;
};

static uint32_t vp9_u(struct vp9_bits *r, unsigned n) {
	uint32_t v = 0;
	while (n--) {
		if (r->pos >= r->len * 8) {
			r->bad = true;
			return 0;
		}
		v = (v << 1) | ((r->b[r->pos >> 3] >> (7 - (r->pos & 7))) & 1u);
		r->pos++;
	}
	return v;
}

static void vp9_size(struct vp9_bits *r, struct vp9_format *f) {
	f->w = vp9_u(r, 16) + 1;
	f->h = vp9_u(r, 16) + 1;
}

/* The start of a frame's header. false: not VP9, or not 4:2:0 with 8 bits (profile 0) or 10 (2). */
static bool vp9_frame_read(const uint8_t *buf, size_t len, struct vp9_frame *f) {
	struct vp9_bits r = { .b = buf, .len = len };
	*f = (struct vp9_frame){ .fmt = { .bits = 8 } };
	if (vp9_u(&r, 2) != 2) return false;
	f->fmt.profile = vp9_u(&r, 1);
	f->fmt.profile |= vp9_u(&r, 1) << 1;
	if (f->fmt.profile & 1u) return false;
	if (vp9_u(&r, 1)) {
		f->existing = true;
		f->refs = (uint8_t)(1u << vp9_u(&r, 3));
		return !r.bad;
	}
	f->key = !vp9_u(&r, 1);
	bool show = vp9_u(&r, 1), resilient = vp9_u(&r, 1);
	bool intra_only = !f->key && !show && vp9_u(&r, 1);
	if (!f->key && !resilient) vp9_u(&r, 2);
	f->whole = f->key || intra_only;
	if (f->whole) {
		if (vp9_u(&r, 24) != 0x498342) return false;
		if (f->fmt.profile == 2) f->fmt.bits = vp9_u(&r, 1) ? 12 : 10;
		if (f->key || f->fmt.profile == 2) {
			if (vp9_u(&r, 3) == 7) return false; /* RGB */
			vp9_u(&r, 1);
		}
		f->refresh = f->key ? 0xff : (uint8_t)vp9_u(&r, 8);
		vp9_size(&r, &f->fmt);
		return !r.bad && f->fmt.bits != 12;
	}
	f->refresh = (uint8_t)vp9_u(&r, 8);
	for (int i = 0; i < 3; i++) {
		f->refs |= (uint8_t)(1u << vp9_u(&r, 3));
		vp9_u(&r, 1);
	}
	bool from_reference = false;
	for (int i = 0; i < 3 && !from_reference; i++) from_reference = vp9_u(&r, 1);
	if (!from_reference) vp9_size(&r, &f->fmt);
	return !r.bad;
}

/* The frames of a unit: those a superframe's index names, else the one it is. 0: a broken index. */
static size_t vp9_split(const uint8_t *buf, size_t len, size_t sizes[VP9_MAX_FRAMES]) {
	if (len == 0) return 0;
	const uint8_t mark = buf[len - 1];
	const size_t n = (mark & 7u) + 1u, width = ((mark >> 3) & 3u) + 1u, index = 2 + n * width;
	if ((mark & 0xe0) != 0xc0 || len < index || buf[len - index] != mark) {
		sizes[0] = len;
		return 1;
	}
	const uint8_t *p = buf + len - index + 1;
	size_t left = len - index;
	for (size_t i = 0; i < n; i++) {
		size_t size = 0;
		for (size_t k = 0; k < width; k++) size |= (size_t)*p++ << (8 * k);
		if (size == 0 || size > left) return 0;
		sizes[i] = size;
		left -= size;
	}
	return n;
}

/* Whether a unit can be decoded with the pictures in the slots `have`, and which hold one after it.
 * *fmt is the format the decoder has (w 0: there is none) and becomes the one the unit needs.
 *
 * VideoToolbox does not decode a frame of another size than its references (macOS 27.3), and a
 * new decoder has no references. Either is refused here, as is every frame that builds on one that
 * was: a program is told of the frame it cannot have, and never shown one made from the wrong
 * pictures. */
static bool vp9_unit_read(const uint8_t *buf, size_t len, struct vp9_format *fmt, uint8_t *have) {
	size_t sizes[VP9_MAX_FRAMES];
	const size_t n = vp9_split(buf, len, sizes);
	for (size_t i = 0; i < n; i++) {
		struct vp9_frame f;
		if (!vp9_frame_read(buf, sizes[i], &f)) return false;
		buf += sizes[i];
		if (f.whole) {
			const bool same = f.fmt.profile == fmt->profile && f.fmt.bits == fmt->bits &&
					  f.fmt.w == fmt->w && f.fmt.h == fmt->h;
			if (!same && i > 0) return false;
			if (!same) *have = 0;
			*fmt = f.fmt;
		} else if ((*have & f.refs) != f.refs || f.fmt.profile != fmt->profile ||
			   (f.fmt.w && (f.fmt.w != fmt->w || f.fmt.h != fmt->h))) {
			return false;
		}
		*have |= f.refresh;
	}
	return n > 0;
}

#endif
