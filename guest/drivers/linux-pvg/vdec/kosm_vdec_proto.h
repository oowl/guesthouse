/* SPDX-License-Identifier: MIT */
/*
 * Guest <-> host wire protocol for zero-copy hardware video decode over
 * /dev/virtio-ports/com.ruxn.guesthouse.vdec (matches mac/vdec/vdec_proto.h).
 */
#ifndef KOSM_VDEC_PROTO_H
#define KOSM_VDEC_PROTO_H

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#define KOSM_VDEC_DEFAULT_DEV "/dev/virtio-ports/com.ruxn.guesthouse.vdec"
#define KOSM_VDEC_ENV_DEV     "KOSM_VDEC_DEV"

#define VDEC_MAGIC 0x43454456u /* 'VDEC' */

enum vdec_codec {
	VDEC_CODEC_H264 = 1,
	VDEC_CODEC_HEVC = 2,
	/* A host that does not decode one of these says ERR 1 to its OPEN. */
	VDEC_CODEC_VP9 = 3,
	VDEC_CODEC_AV1 = 4,
};

enum vdec_cmd {
	VDEC_CMD_OPEN = 1,
	VDEC_CMD_DECODE = 2,
	VDEC_CMD_FLUSH = 3,
	VDEC_CMD_CLOSE = 4,
	VDEC_CMD_DRAIN = 5,
	VDEC_CMD_FREE_SURFACE = 6,
	VDEC_CMD_READ_SURFACE = 7,

	VDEC_RSP_OK = 0x81,
	VDEC_RSP_FRAME = 0x82,
	VDEC_RSP_DONE = 0x83,
	VDEC_RSP_ERR = 0x84,
	VDEC_RSP_LZ4 = 0x85,
	VDEC_RSP_SURFACE = 0x86,
};

#define VDEC_OPEN_DISPLAY_ORDER 0x1u
#define VDEC_FEAT_DISPLAY_ORDER 0x1u
#define VDEC_OPEN_LZ4           0x2u
#define VDEC_FEAT_LZ4           0x2u
#define VDEC_DECODE_RAW         0x1u
#define VDEC_OPEN_RESET         0x4u
#define VDEC_FEAT_RESET         0x4u
#define VDEC_OPEN_IOSURFACE     0x8u
#define VDEC_FLAG_IOSURFACE     VDEC_OPEN_IOSURFACE
#define VDEC_FEAT_IOSURFACE     0x8u
#define VDEC_OPEN_10BIT         0x10u
#define VDEC_FEAT_10BIT         0x10u

#define VDEC_ERR_TOO_LARGE      5u
#define VDEC_ERR_BACKPRESSURE   6u
#define VDEC_MAX_SIDE           8192u

#define VDEC_FOURCC_NV12        0x3231564eu /* 'NV12' */
#define VDEC_FOURCC_P010        0x30313050u /* 'P010' */

#define VDEC_PS_COUNT           4u
#define VDEC_PS_BYTES           2048u
#define VDEC_MAX_HEADER         (3u * VDEC_PS_COUNT * (4u + VDEC_PS_BYTES))
#define VDEC_MAX_AU             (16u << 20)

/* The largest picture there is, P010 of 8192x8192. */
#define VDEC_MAX_FRAME          (VDEC_MAX_SIDE * VDEC_MAX_SIDE * 3u)

/* How long an answer may take. The host decodes a picture in milliseconds; a
 * decoder that went away never answers, and a browser's GPU process must not
 * wait for it. */
#define KOSM_VDEC_TIMEOUT_MS    3000

/* A picture of two planes with rows packed: a chroma row holds pairs, so it is
 * a sample longer than a luma row of an odd width. */
static inline uint32_t kosm_vdec_chroma_row(uint32_t w) { return (w + 1u) & ~1u; }
static inline uint64_t kosm_vdec_packed(uint32_t w, uint32_t h, uint32_t cpp) {
	return cpp * ((uint64_t)w * h + (uint64_t)kosm_vdec_chroma_row(w) * ((h + 1u) / 2u));
}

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

struct vdec_surface_meta {
	uint64_t frame_id;
	uint64_t pts;
	uint32_t surface_handle;
	uint32_t width;
	uint32_t height;
	uint32_t fourcc;
	uint32_t status;
	uint32_t flags;
	uint32_t y_stride;
	uint32_t uv_stride;
	uint32_t crop_w;
	uint32_t crop_h;
	uint32_t iosurface_id;
	uint32_t reserved;
};

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(struct vdec_msg_hdr) == 36, "vdec_msg_hdr must be 36 bytes");
_Static_assert(sizeof(struct vdec_surface_meta) == 64, "vdec_surface_meta must be 64 bytes");
#endif

/* KOSM_VDEC_DEBUG=1 says on stderr why something did not work. */
#define KOSM_VDEC_SAY(...) do { \
	const char *say = getenv("KOSM_VDEC_DEBUG"); \
	if (say && say[0] == '1') { \
		fprintf(stderr, "kosm_vdec: " __VA_ARGS__); \
		fputc('\n', stderr); \
	} \
} while (0)

static inline bool kosm_vdec_write_all(int fd, const void *buf, size_t len) {
	const uint8_t *p = (const uint8_t *)buf;
	while (len > 0) {
		ssize_t n = write(fd, p, len);
		if (n < 0) {
			if (errno == EINTR) continue;
			return false;
		}
		if (n == 0) return false;
		p += (size_t)n;
		len -= (size_t)n;
	}
	return true;
}

static inline bool kosm_vdec_wait(int fd, short events, int timeout_ms) {
	struct pollfd p = { .fd = fd, .events = events };
	int n;
	do {
		n = poll(&p, 1, timeout_ms);
	} while (n < 0 && errno == EINTR);
	return n > 0 && (p.revents & events);
}

static inline bool kosm_vdec_wait_readable(int fd) {
	return kosm_vdec_wait(fd, POLLIN, KOSM_VDEC_TIMEOUT_MS);
}

static inline bool kosm_vdec_read_all(int fd, void *buf, size_t len) {
	uint8_t *p = (uint8_t *)buf;
	while (len > 0) {
		if (!kosm_vdec_wait_readable(fd)) return false;
		ssize_t n = read(fd, p, len);
		if (n == 0) return false;
		if (n < 0) {
			if (errno == EINTR) continue;
			return false;
		}
		p += (size_t)n;
		len -= (size_t)n;
	}
	return true;
}

static inline bool kosm_vdec_send_hdr(int fd, uint32_t cmd, uint32_t sid, uint32_t payload_len,
				      uint64_t pts, uint32_t w, uint32_t h, uint32_t extra) {
	struct vdec_msg_hdr hdr = {
		.magic = VDEC_MAGIC,
		.cmd = cmd,
		.session_id = sid,
		.payload_len = payload_len,
		.pts_lo = (uint32_t)(pts & 0xffffffffu),
		.pts_hi = (uint32_t)(pts >> 32),
		.w = w,
		.h = h,
		.extra = extra,
	};
	return kosm_vdec_write_all(fd, &hdr, sizeof(hdr));
}

/* Opens either a virtio-serial character device (/dev/virtio-ports/...), a
 * Unix domain socket ("unix:/path" or S_ISSOCK), or binds and accepts one
 * connection as QEMU's chardev does ("listen:/path") for host-side testing. */
static inline int kosm_vdec_open_dev(const char *path) {
	if (!path || !path[0]) path = KOSM_VDEC_DEFAULT_DEV;
	if (strncmp(path, "listen:", 7) == 0) {
		const char *sock_path = path + 7;
		int ls = socket(AF_UNIX, SOCK_STREAM, 0);
		if (ls < 0) return -1;
		struct sockaddr_un addr;
		memset(&addr, 0, sizeof(addr));
		addr.sun_family = AF_UNIX;
		if (strlen(sock_path) >= sizeof(addr.sun_path)) {
			close(ls);
			errno = ENAMETOOLONG;
			return -1;
		}
		unlink(sock_path);
		strcpy(addr.sun_path, sock_path);
		if (bind(ls, (struct sockaddr *)&addr, sizeof(addr)) != 0 || listen(ls, 1) != 0) {
			int saved = errno;
			close(ls);
			errno = saved;
			return -1;
		}
		int fd = accept(ls, NULL, NULL);
		int saved = errno;
		close(ls);
		unlink(sock_path);
		if (fd < 0) errno = saved;
		return fd;
	}
	bool want_unix = strncmp(path, "unix:", 5) == 0;
	const char *real_path = want_unix ? path + 5 : path;
	if (!want_unix) {
		struct stat st;
		if (stat(real_path, &st) == 0 && S_ISSOCK(st.st_mode))
			want_unix = true;
	}
	if (want_unix) {
		int fd = socket(AF_UNIX, SOCK_STREAM, 0);
		if (fd < 0) return -1;
		struct sockaddr_un addr;
		memset(&addr, 0, sizeof(addr));
		addr.sun_family = AF_UNIX;
		if (strlen(real_path) >= sizeof(addr.sun_path)) {
			close(fd);
			errno = ENAMETOOLONG;
			return -1;
		}
		strcpy(addr.sun_path, real_path);
		if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
			int saved = errno;
			close(fd);
			errno = saved;
			return -1;
		}
		return fd;
	}
	return open(real_path, O_RDWR | O_CLOEXEC);
}

#endif /* KOSM_VDEC_PROTO_H */
