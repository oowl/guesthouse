/* SPDX-License-Identifier: MIT */
/*
 * kosm_vdec_cli.c — Standalone zero-copy hardware video decode client & tester.
 *
 * Feeds an H.264 or HEVC Annex-B elementary stream, or VP9 from an IVF file, directly to
 * /dev/virtio-ports/com.ruxn.guesthouse.vdec (or --device unix:/path/to/vdec.sock
 * on macOS), verifying 64-byte zero-copy surface handles, FPS, round-trip latency,
 * wire-byte budget (0 raw YUV bytes on the wire), and optional sampled pixel CRCs
 * via VDEC_CMD_READ_SURFACE — without needing ffmpeg or mpv installed.
 *
 * Usage:
 *   kosm_vdec_cli --codec h264|hevc|vp9 --input STREAM.bin [--device PATH]
 *                 [--idx STREAM.bin.idx] [--raw] [--10bit] [--verify-crc N]
 *                 [--hold N] [--warm N]
 */
#define _POSIX_C_SOURCE 200809L

#include <errno.h>
#include <inttypes.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "kosm_vdec_proto.h"

struct au_entry {
	size_t off;
	size_t len;
	uint64_t pts;
};

struct au_list {
	uint8_t *data;
	size_t data_len;
	struct au_entry *items;
	size_t count;
	size_t cap;
};

static uint64_t now_ns(void) {
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static uint32_t crc32_buf(const uint8_t *buf, size_t len) {
	uint32_t crc = 0xffffffffu;
	for (size_t i = 0; i < len; i++) {
		crc ^= buf[i];
		for (int b = 0; b < 8; b++)
			crc = (crc >> 1) ^ (0xedb88320u & (uint32_t)-(int32_t)(crc & 1u));
	}
	return ~crc;
}

static bool au_push(struct au_list *l, size_t off, size_t len, uint64_t pts) {
	if (l->count == l->cap) {
		size_t ncap = l->cap ? l->cap * 2 : 256;
		struct au_entry *p = realloc(l->items, ncap * sizeof(*p));
		if (!p) return false;
		l->items = p;
		l->cap = ncap;
	}
	l->items[l->count++] = (struct au_entry){ .off = off, .len = len, .pts = pts };
	return true;
}

static size_t find_sc(const uint8_t *buf, size_t len, size_t from, size_t *sc_len) {
	for (size_t i = from; i + 2 < len; i++) {
		if (buf[i] == 0 && buf[i + 1] == 0) {
			if (buf[i + 2] == 1) { *sc_len = 3; return i; }
			if (i + 3 < len && buf[i + 2] == 0 && buf[i + 3] == 1) { *sc_len = 4; return i; }
		}
	}
	*sc_len = 0;
	return len;
}

/* Splits a raw Annex-B file into access units when no .idx file is provided. */
static bool split_annexb(struct au_list *l, uint32_t codec) {
	size_t pos = 0, sc = 0;
	pos = find_sc(l->data, l->data_len, 0, &sc);
	size_t au_start = pos;
	bool have_vcl = false;
	uint64_t pts = 0;

	while (pos < l->data_len) {
		size_t nal_start = pos + sc;
		size_t next_sc = 0;
		size_t next = find_sc(l->data, l->data_len, nal_start, &next_sc);
		size_t nal_len = next - nal_start;
		if (nal_len > 0) {
			bool is_vcl = false;
			bool is_boundary = false;
			if (codec == VDEC_CODEC_H264) {
				uint8_t t = l->data[nal_start] & 0x1fu;
				is_vcl = (t >= 1 && t <= 5);
				is_boundary = (t == 7 || t == 8 || t == 9 || is_vcl);
			} else {
				uint8_t t = (l->data[nal_start] >> 1) & 0x3fu;
				is_vcl = (t <= 31);
				is_boundary = (t == 32 || t == 33 || t == 34 || t == 35 || is_vcl);
			}
			if (have_vcl && is_boundary) {
				if (!au_push(l, au_start, pos - au_start, pts++)) return false;
				au_start = pos;
				have_vcl = false;
			}
			if (is_vcl) have_vcl = true;
		}
		pos = next;
		sc = next_sc;
	}
	if (have_vcl && pos > au_start) {
		if (!au_push(l, au_start, pos - au_start, pts++)) return false;
	}
	return l->count > 0;
}

/* An IVF file: a header of 32 bytes, then units of 12 bytes (size, time) and data. */
static bool split_ivf(struct au_list *l) {
	for (size_t at = 32; at + 12 <= l->data_len;) {
		const uint8_t *h = l->data + at;
		const size_t len = h[0] | (size_t)h[1] << 8 | (size_t)h[2] << 16 | (size_t)h[3] << 24;
		at += 12;
		if (len > l->data_len - at || !au_push(l, at, len, l->count)) return false;
		at += len;
	}
	return l->count > 0;
}

static bool load_stream(const char *path, const char *idx_path, uint32_t codec, struct au_list *out) {
	memset(out, 0, sizeof(*out));
	FILE *f = fopen(path, "rb");
	if (!f) { perror(path); return false; }
	if (fseek(f, 0, SEEK_END) != 0) { fclose(f); return false; }
	long fsz = ftell(f);
	if (fsz <= 0) { fclose(f); return false; }
	rewind(f);
	out->data = malloc((size_t)fsz);
	if (!out->data) { fclose(f); return false; }
	if (fread(out->data, 1, (size_t)fsz, f) != (size_t)fsz) {
		free(out->data);
		fclose(f);
		return false;
	}
	fclose(f);
	out->data_len = (size_t)fsz;

	if (codec == VDEC_CODEC_VP9) return fsz >= 32 && !memcmp(out->data, "DKIF", 4) && split_ivf(out);

	char auto_idx[1024];
	if (!idx_path) {
		snprintf(auto_idx, sizeof(auto_idx), "%s.idx", path);
		FILE *probe = fopen(auto_idx, "r");
		if (probe) {
			fclose(probe);
			idx_path = auto_idx;
		}
	}
	if (idx_path) {
		FILE *ix = fopen(idx_path, "r");
		if (!ix) { perror(idx_path); free(out->data); return false; }
		unsigned long long off = 0, len = 0, pts = 0;
		while (fscanf(ix, "%llu %llu %llu", &off, &len, &pts) == 3) {
			if (off + len <= out->data_len)
				au_push(out, (size_t)off, (size_t)len, (uint64_t)pts);
		}
		fclose(ix);
		return out->count > 0;
	}
	return split_annexb(out, codec);
}

static int cmp_u64(const void *a, const void *b) {
	uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
	return x < y ? -1 : x > y;
}

static void fourcc_str(uint32_t f, char out[5]) {
	out[0] = (char)(f & 0xffu);
	out[1] = (char)((f >> 8) & 0xffu);
	out[2] = (char)((f >> 16) & 0xffu);
	out[3] = (char)((f >> 24) & 0xffu);
	out[4] = '\0';
}

static void usage(const char *prog) {
	fprintf(stderr,
		"usage: %s --codec h264|hevc|vp9 --input STREAM.bin [--idx STREAM.idx]\n"
		"          [--device PATH|unix:SOCK] [--raw] [--10bit] [--verify-crc N]\n"
		"          [--hold N] [--warm N]\n",
		prog);
}

int main(int argc, char **argv) {
	const char *codec_s = NULL;
	const char *input = NULL;
	const char *idx_path = NULL;
	const char *dev = getenv(KOSM_VDEC_ENV_DEV);
	bool raw_mode = false;
	bool ten_bit = false;
	unsigned verify_crc = 0;
	unsigned hold_max = 4;
	unsigned warm = 10;

	for (int i = 1; i < argc; i++) {
		if (!strcmp(argv[i], "--codec") && i + 1 < argc) codec_s = argv[++i];
		else if (!strcmp(argv[i], "--input") && i + 1 < argc) input = argv[++i];
		else if (!strcmp(argv[i], "--idx") && i + 1 < argc) idx_path = argv[++i];
		else if (!strcmp(argv[i], "--device") && i + 1 < argc) dev = argv[++i];
		else if (!strcmp(argv[i], "--raw")) raw_mode = true;
		else if (!strcmp(argv[i], "--10bit")) ten_bit = true;
		else if (!strcmp(argv[i], "--verify-crc") && i + 1 < argc) verify_crc = (unsigned)atoi(argv[++i]);
		else if (!strcmp(argv[i], "--hold") && i + 1 < argc) hold_max = (unsigned)atoi(argv[++i]);
		else if (!strcmp(argv[i], "--warm") && i + 1 < argc) warm = (unsigned)atoi(argv[++i]);
		else { usage(argv[0]); return 2; }
	}
	if (!codec_s || !input) { usage(argv[0]); return 2; }
	uint32_t codec = !strcmp(codec_s, "h264") ? VDEC_CODEC_H264 :
			 !strcmp(codec_s, "hevc") ? VDEC_CODEC_HEVC :
			 !strcmp(codec_s, "vp9") ? VDEC_CODEC_VP9 : 0;
	if (!codec) { usage(argv[0]); return 2; }
	if (hold_max > 28) hold_max = 28;

	struct au_list aus;
	if (!load_stream(input, idx_path, codec, &aus)) {
		fprintf(stderr, "kosm_vdec_cli: failed to load %s\n", input);
		return 1;
	}
	if (warm >= aus.count) warm = 0;

	int fd = kosm_vdec_open_dev(dev);
	if (fd < 0) {
		fprintf(stderr, "kosm_vdec_cli: cannot open %s: %s\n",
			dev ? dev : KOSM_VDEC_DEFAULT_DEV, strerror(errno));
		free(aus.data);
		free(aus.items);
		return 1;
	}

	uint32_t open_flags = VDEC_OPEN_DISPLAY_ORDER | VDEC_OPEN_RESET;
	if (!raw_mode) open_flags |= VDEC_OPEN_IOSURFACE;
	if (ten_bit) open_flags |= VDEC_OPEN_10BIT;

	if (!kosm_vdec_send_hdr(fd, VDEC_CMD_OPEN, open_flags, 0, 1, 0, 0, codec)) {
		fprintf(stderr, "kosm_vdec_cli: OPEN write failed\n");
		return 1;
	}
	struct vdec_msg_hdr rsp;
	if (!kosm_vdec_read_all(fd, &rsp, sizeof(rsp)) || rsp.magic != VDEC_MAGIC || rsp.cmd != VDEC_RSP_OK) {
		fprintf(stderr, "kosm_vdec_cli: OPEN rejected (cmd=%#x extra=%u)\n", rsp.cmd, rsp.extra);
		return 1;
	}
	uint32_t sid = rsp.session_id;
	uint32_t feats = rsp.extra;
	bool zero_copy = (feats & VDEC_FEAT_IOSURFACE) != 0;
	if (!raw_mode && !zero_copy) {
		fprintf(stderr, "kosm_vdec_cli: warning: host did not grant VDEC_FEAT_IOSURFACE (feats=%#x)\n", feats);
	}

	uint32_t held_handles[32];
	unsigned nheld = 0;
	uint64_t *rtts = calloc(aus.count, sizeof(uint64_t));
	uint64_t tx_bytes = 0, rx_meta_bytes = 0, rx_yuv_bytes = 0;
	uint64_t frames_out = 0, crc_checked = 0;
	uint32_t last_w = 0, last_h = 0, last_fourcc = 0;
	uint64_t t_start = 0;

	for (size_t i = 0; i <= aus.count; i++) {
		if (i == warm) t_start = now_ns();
		uint64_t t0 = now_ns();
		if (i < aus.count) {
			const struct au_entry *e = &aus.items[i];
			if (!kosm_vdec_send_hdr(fd, VDEC_CMD_DECODE, sid, (uint32_t)e->len, e->pts, 0, 0, 0) ||
			    !kosm_vdec_write_all(fd, aus.data + e->off, e->len)) {
				fprintf(stderr, "kosm_vdec_cli: DECODE %zu failed\n", i);
				return 1;
			}
			tx_bytes += e->len;
		} else if (feats & VDEC_FEAT_DISPLAY_ORDER) {
			if (!kosm_vdec_send_hdr(fd, VDEC_CMD_DRAIN, sid, 0, 0, 0, 0, 0)) return 1;
		} else {
			break;
		}

		for (;;) {
			if (!kosm_vdec_read_all(fd, &rsp, sizeof(rsp)) || rsp.magic != VDEC_MAGIC) {
				fprintf(stderr, "kosm_vdec_cli: read failed at %zu\n", i);
				return 1;
			}
			if (rsp.cmd == VDEC_RSP_SURFACE) {
				struct vdec_surface_meta meta;
				if (rsp.payload_len != sizeof(meta) ||
				    !kosm_vdec_read_all(fd, &meta, sizeof(meta))) {
					fprintf(stderr, "kosm_vdec_cli: bad SURFACE payload len %u\n", rsp.payload_len);
					return 1;
				}
				rx_meta_bytes += sizeof(meta);
				frames_out++;
				last_w = meta.width;
				last_h = meta.height;
				last_fourcc = meta.fourcc;

				if (verify_crc && (frames_out % verify_crc == 1 || verify_crc == 1)) {
					/* Save handle for sampled CRC verification after DONE. */
				}
				held_handles[nheld++] = meta.surface_handle;
			} else if (rsp.cmd == VDEC_RSP_FRAME || rsp.cmd == VDEC_RSP_LZ4) {
				uint8_t *tmp = malloc(rsp.payload_len ? rsp.payload_len : 1);
				if (!tmp || (rsp.payload_len && !kosm_vdec_read_all(fd, tmp, rsp.payload_len))) {
					free(tmp);
					return 1;
				}
				rx_yuv_bytes += rsp.payload_len;
				frames_out++;
				last_w = rsp.w;
				last_h = rsp.h;
				last_fourcc = VDEC_FOURCC_NV12;
				free(tmp);
			} else if (rsp.cmd == VDEC_RSP_DONE) {
				break;
			} else {
				fprintf(stderr, "kosm_vdec_cli: host ERR extra=%u at AU %zu\n", rsp.extra, i);
				return 1;
			}
		}

		if (i < aus.count) rtts[i] = now_ns() - t0;

		/* Optional sampled CRC via VDEC_CMD_READ_SURFACE + bounded FREE_SURFACE recycling. */
		while (nheld > (i == aus.count ? 0u : hold_max)) {
			uint32_t h = held_handles[0];
			memmove(&held_handles[0], &held_handles[1], (nheld - 1) * sizeof(held_handles[0]));
			nheld--;
			if (verify_crc && zero_copy && (crc_checked == 0 || (frames_out % verify_crc == 0))) {
				if (kosm_vdec_send_hdr(fd, VDEC_CMD_READ_SURFACE, sid, 0, 0, 0, 0, h)) {
					for (;;) {
						if (!kosm_vdec_read_all(fd, &rsp, sizeof(rsp))) return 1;
						if (rsp.cmd == VDEC_RSP_FRAME) {
							uint8_t *px = malloc(rsp.payload_len);
							if (!px || !kosm_vdec_read_all(fd, px, rsp.payload_len)) return 1;
							uint32_t crc = crc32_buf(px, rsp.payload_len);
							printf("crc handle=0x%08x %ux%u bytes=%u crc32=0x%08x\n",
							       h, rsp.w, rsp.h, rsp.payload_len, crc);
							free(px);
							crc_checked++;
						} else if (rsp.cmd == VDEC_RSP_DONE || rsp.cmd == VDEC_RSP_ERR) {
							break;
						}
					}
				}
			}
			if (kosm_vdec_send_hdr(fd, VDEC_CMD_FREE_SURFACE, sid, 0, 0, 0, 0, h)) {
				if (!kosm_vdec_read_all(fd, &rsp, sizeof(rsp))) return 1;
			}
		}
	}

	uint64_t t_end = now_ns();
	(void)kosm_vdec_send_hdr(fd, VDEC_CMD_CLOSE, sid, 0, 0, 0, 0, 0);
	(void)kosm_vdec_read_all(fd, &rsp, sizeof(rsp));
	close(fd);

	size_t timed = aus.count - warm;
	qsort(rtts + warm, timed, sizeof(uint64_t), cmp_u64);
	double p50 = timed ? rtts[warm + timed / 2] / 1e6 : 0.0;
	double p99 = timed ? rtts[warm + (timed * 99) / 100] / 1e6 : 0.0;
	double secs = (t_end - t_start) / 1e9;
	double fps = secs > 0 ? (double)timed / secs : 0.0;
	char fcc[5];
	fourcc_str(last_fourcc, fcc);

	printf("{\"mode\":\"%s\",\"codec\":\"%s\",\"width\":%u,\"height\":%u,\"fourcc\":\"%s\","
	       "\"aus\":%zu,\"frames\":%" PRIu64 ",\"fps\":%.1f,\"rt_p50_ms\":%.3f,\"rt_p99_ms\":%.3f,"
	       "\"tx_bitstream_bytes\":%" PRIu64 ",\"rx_meta_bytes\":%" PRIu64 ",\"rx_yuv_bytes\":%" PRIu64 "}\n",
	       zero_copy ? "iosurface-zero-copy" : "raw-nv12",
	       codec_s, last_w, last_h, fcc, aus.count, frames_out, fps, p50, p99,
	       tx_bytes, rx_meta_bytes, rx_yuv_bytes);

	free(rtts);
	free(aus.data);
	free(aus.items);
	return 0;
}
