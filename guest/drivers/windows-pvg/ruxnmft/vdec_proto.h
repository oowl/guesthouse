/* SPDX-License-Identifier: MIT */
#ifndef RUXN_VDEC_PROTO_H
#define RUXN_VDEC_PROTO_H

#include <stdint.h>

#define VDEC_MAGIC 0x43454456u /* 'VDEC' */

/* H.264 and HEVC are always there. A vdec, or a Mac, that does not decode another one answers its
 * OPEN with ERR 1, which is how a guest finds out. */
enum vdec_codec {
	VDEC_CODEC_H264 = 1,
	VDEC_CODEC_HEVC = 2,
	/* Profiles 0 and 2 (10 bits). OPEN has no payload. A DECODE carries one frame, or a superframe
	 * with its index, and answers with the picture of the last frame in it, also when that frame
	 * is a hidden one. The samples are the stream's own, of whichever range it is. After an ERR
	 * every frame that needs others is one as well, until a frame that needs none. */
	VDEC_CODEC_VP9 = 3,
	/* Profile 0 with 8 or 10 bits. OPEN has no payload. A DECODE carries a sequence header OBU and up
	 * to eight frames, each one OBU_FRAME with a size and all of its tiles, and answers with the
	 * picture of the last frame, hidden or not and with its film grain. One operating point, no
	 * timing, no frame numbers, no colour description, limited range; a frame names its
	 * references, and its size when it is not the sequence's. The samples are the stream's own.
	 * After an ERR, and with another sequence header, only a frame that needs no other is decoded. */
	VDEC_CODEC_AV1 = 4,
};

enum vdec_cmd {
	VDEC_CMD_OPEN = 1,
	VDEC_CMD_DECODE = 2,
	VDEC_CMD_FLUSH = 3,
	VDEC_CMD_CLOSE = 4,
	/* Only after VDEC_FEAT_DISPLAY_ORDER was granted: every frame still held for reordering,
	 * as FRAME* then DONE (end of stream, or before a seek that keeps them). An older vdec
	 * does not answer it, so a guest sends it only when the feature bit came back. */
	VDEC_CMD_DRAIN = 5,
	/* Only after VDEC_FEAT_IOSURFACE was granted: release a host surface handle (extra =
	 * surface_handle) back to pvg-host's bounded vdec table and VideoToolbox's pool. */
	VDEC_CMD_FREE_SURFACE = 6,
	/* Only after VDEC_FEAT_IOSURFACE was granted: explicit CPU fallback readback for software
	 * consumers (e.g. VA-API vaGetImage/vaDeriveImage); extra = surface_handle. Replies with
	 * VDEC_RSP_FRAME (packed NV12 or P010) then VDEC_RSP_DONE. */
	VDEC_CMD_READ_SURFACE = 7,

	VDEC_RSP_OK = 0x81,
	VDEC_RSP_FRAME = 0x82,
	VDEC_RSP_DONE = 0x83,
	VDEC_RSP_ERR = 0x84,
	VDEC_RSP_LZ4 = 0x85,
	/* Zero-copy decoded frame metadata (payload_len == sizeof(struct vdec_surface_meta) == 64).
	 * Zero bytes of raw YUV cross QEMU or guest RAM; pixels stay in the host IOSurface. */
	VDEC_RSP_SURFACE = 0x86,
};

/*
 * OPEN: session_id carries the guest's VDEC_OPEN_* flags (0 from older guests, and ignored by an
 * older vdec); the OK reply's extra carries the VDEC_FEAT_* it granted (0 from an older vdec).
 *
 * VDEC_OPEN_DISPLAY_ORDER: frames come back in presentation order. A DECODE then answers with
 * zero or more FRAMEs before its DONE (a frame waits until no frame decoded later can come
 * before it), DRAIN returns the rest, FLUSH drops them. Without it a DECODE answers with the
 * frames of that access unit, in decode order, as before.
 *
 * DECODE: pts is the access unit's presentation time, extra its duration in the same unit (0 if
 * unknown). Older peers may use duration as an early display hint. Presentation order
 * must also work with repeated timestamps and nominal durations.
 */
#define VDEC_OPEN_DISPLAY_ORDER 0x1u
#define VDEC_FEAT_DISPLAY_ORDER 0x1u
/* With this bit a FRAME may instead be LZ4, one raw block of exactly the same NV12
 * bytes. Strides and PTS are unchanged. Each frame can fall back independently. */
#define VDEC_OPEN_LZ4 0x2u
#define VDEC_FEAT_LZ4 0x2u
/* Only with LZ4 negotiated: DECODE.w bit 0 requests raw replies for this call.
 * The guest measures actual payload reads, excluding decode and presentation. */
#define VDEC_DECODE_RAW 0x1u
/* The guest's port has one owner at a time. With this bit an OPEN ends every session the
 * connection still has (those of an owner that went away without CLOSE), and the OK reply carries
 * VDEC_FEAT_RESET and the OPEN's pts, so that a reply left for the owner before is not taken for
 * this one. An older vdec ignores the bit and answers pts 0 without the feature. */
#define VDEC_OPEN_RESET 0x4u
#define VDEC_FEAT_RESET 0x4u
/* Zero-copy IOSurface output mode: VideoToolbox decodes directly into a hardware-backed IOSurface
 * transferred via Mach port to guesthouse-pvg-host, returning only a 64-byte vdec_surface_meta
 * reply (VDEC_RSP_SURFACE). Granted only when guesthouse-vdec is connected to pvg-host's vdec
 * Mach service. */
#define VDEC_OPEN_IOSURFACE 0x8u
#define VDEC_FLAG_IOSURFACE VDEC_OPEN_IOSURFACE
#define VDEC_FEAT_IOSURFACE 0x8u
/* Request 10-bit P010 ('P010' / kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange) output for
 * HEVC Main10, VP9 profile 2 and AV1 streams of 10 bits in IOSurface mode. */
#define VDEC_OPEN_10BIT 0x10u
#define VDEC_FEAT_10BIT 0x10u
/* FRAME: rows without gaps, luma then interleaved chroma of half as many rows (rounded up). A chroma
 * row of an odd width is one sample longer than a luma row.
 * ERR.extra: 1 OPEN without a free session or with an unknown codec, 2 unknown session, 3 the
 * access unit was not decoded, 4 unknown command, 5 picture beyond VDEC_MAX_SIDE or budget,
 * 6 host surface table full (back-pressure: guest must release surfaces via FREE_SURFACE). */
#define VDEC_ERR_TOO_LARGE 5u
#define VDEC_ERR_BACKPRESSURE 6u
#define VDEC_MAX_SIDE 8192u
/* FourCC codes matching Linux DRM_FORMAT_NV12 and DRM_FORMAT_P010. */
#define VDEC_FOURCC_NV12 0x3231564eu /* 'NV12' */
#define VDEC_FOURCC_P010 0x30313050u /* 'P010' */
/* Optional OPEN payload: Annex B sequence header (VPS, SPS and PPS).
 * Up to four sets per kind, including at most four start-code bytes each. */
#define VDEC_PS_COUNT 4u
#define VDEC_PS_BYTES 2048u
#define VDEC_MAX_HEADER (3u * VDEC_PS_COUNT * (4u + VDEC_PS_BYTES))
#define VDEC_MAX_AU (16u << 20)

struct vdec_msg_hdr {
	uint32_t magic;
	uint32_t cmd;
	uint32_t session_id;
	uint32_t payload_len;
	uint32_t pts_lo;
	uint32_t pts_hi;
	uint32_t w;
	uint32_t h;
	uint32_t extra;
};

/* 64-byte zero-copy frame metadata payload of VDEC_RSP_SURFACE. */
struct vdec_surface_meta {
	uint64_t frame_id;       /* monotonic per-session frame counter */
	uint64_t pts;            /* presentation timestamp (matches DECODE pts) */
	uint32_t surface_handle; /* host surface handle (KOSM_SURFACE_OWN | slot) */
	uint32_t width;          /* picture width in pixels */
	uint32_t height;         /* picture height in pixels */
	uint32_t fourcc;         /* VDEC_FOURCC_NV12 or VDEC_FOURCC_P010 */
	uint32_t status;         /* 0 = ok, nonzero = error */
	uint32_t flags;          /* bit 0: full range; bit 1: 10-bit */
	uint32_t y_stride;       /* plane 0 bytes per row in host IOSurface */
	uint32_t uv_stride;      /* plane 1 bytes per row in host IOSurface */
	uint32_t crop_w;         /* visible width */
	uint32_t crop_h;         /* visible height */
	uint32_t iosurface_id;   /* host IOSurfaceID (diagnostic / cache key) */
	uint32_t reserved;       /* 0 */
};

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(struct vdec_surface_meta) == 64, "vdec_surface_meta must be 64 bytes");
#endif

#endif
