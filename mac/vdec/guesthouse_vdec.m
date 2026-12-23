// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
#import <CoreFoundation/CoreFoundation.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <IOSurface/IOSurface.h>
#import <VideoToolbox/VideoToolbox.h>

#include <compression.h>
#include <errno.h>
#include <fcntl.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <poll.h>
#include <servers/bootstrap.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#ifdef VDEC_TIMING
/* Measurement build only (mac/vdec/build.sh never sets it): per frame, the decoder's time from
 * submit to output callback, the NV12 copy and the socket write, in nanoseconds, written to stderr
 * as "vdec-timing" lines when the session closes. */
#define VDEC_TIMING_MAX 8192
struct vdec_timing {
	uint64_t submit, callback, copied, written, waited;
};
#endif

#include "vdec_av1.h"
#include "vdec_mach_proto.h"
#include "vdec_parameters.h"
#include "vdec_proto.h"
#include "vdec_vp9.h"
#if __has_include("kosm_bus_proto.h")
#include "kosm_bus_proto.h"
#else
#include "../../shared/kosm-bus-proto/include/kosm_bus_proto.h"
#endif

#define KOSM_VDEC_SHM_MAX_SLICE (64ULL << 20)

struct vdec_transport {
	int sock_fd;
	uint8_t preread[sizeof(struct kosm_vdec_shm_hello)];
	size_t preread_pos;
	size_t preread_len;
	bool use_shm;
	uint8_t *shm_base;
	size_t shm_size;
	struct kosm_ring_hdr *tx;
	uint8_t *tx_data;
	size_t tx_size;
	struct kosm_ring_hdr *rx;
	uint8_t *rx_data;
	size_t rx_size;
	int kick_rx_fd;
	int irq_tx_fd;
	bool guest_tells;  /* the guest's driver says whether a program has the port open */
	/* The last bytes read, for a program's OPEN among them (next_open). */
	uint8_t last[sizeof(struct vdec_msg_hdr) + VDEC_MAX_HEADER];
	size_t nlast;
};

/* How long the rest of a message may stay away before next_open() looks at what came. Nothing is
 * given up for the time alone. */
#define QUIET_MS 200

#define MAX_SESSIONS 16
#define MAX_PAYLOAD VDEC_MAX_AU
/* All sessions of a connection together hold at most this much (20 frames of 3840x2160). A
 * stream beyond it loses display order before the Mac loses memory. */
#define MAX_HELD_BYTES ((size_t)256 << 20)
/* Pixels the decoders of a connection may be made for together: two pictures of 8192x4320, eight
 * of 3840x2160. A decoder keeps up to 17 pictures of its size, so without this sixteen sessions
 * with the largest parameter sets would ask the Mac for more memory than it has. */
#define MAX_PICTURE_AREA ((uint64_t)2 * 8192 * 4320)
/* Lines the process may write to its log: this many at once, then one more every LOG_LINE_SECONDS.
 * A guest makes every one of them, as often as it likes (it ends the connection with one bad
 * header, and the decoder connects again), and the log is a file that nothing shortens. */
#define MAX_LOG_LINES 64
#define LOG_LINE_SECONDS 10

/* A decoded frame waiting for its turn in presentation order. */
struct vdec_held {
	uint8_t *nv12;         /* legacy raw/LZ4 mode */
	CVPixelBufferRef pb;   /* zero-copy IOSurface mode (+1 retained) */
	size_t bytes;
	uint32_t w, h;
	int64_t pts;  /* the guest's sample time, which may be negative */
};

/* A zero-copy frame currently exported to pvg-host, kept for optional
 * VDEC_CMD_READ_SURFACE CPU fallback and deterministic pool release. */
struct vdec_exported {
	uint32_t handle;
	uint32_t fourcc;
	int64_t pts;
	CVPixelBufferRef pb;
};

struct vdec_session {
	bool active;
	uint32_t id;
	uint32_t codec;
	uint32_t width;
	uint32_t height;
	struct vdec_ps vps[MAX_PS_COUNT];
	size_t nvps;
	struct vdec_ps sps[MAX_PS_COUNT];
	size_t nsps;
	struct vdec_ps pps[MAX_PS_COUNT];
	size_t npps;
	bool params_dirty;
	CMFormatDescriptionRef fmt;
	VTDecompressionSessionRef dec;
	uint64_t area;   /* of the picture `dec` was made for, counted in g_area; 0 without one */
	bool too_large;  /* the newest parameter sets were refused for their picture size */
	bool backpressure; /* pvg-host surface table is full; guest must FREE_SURFACE */
	struct vdec_transport *io;
	int send_err;
	int dec_err; /* VideoToolbox had no picture for the unit */
	bool unseen; /* the frame being decoded is not its unit's last: its picture is dropped */
	/* Presentation order, stable for equal times. Nominal durations can
	 * overlap or repeat, so they cannot prove that a later B picture
	 * won't precede the next queued picture. Use the SPS reorder depth. */
	bool display_order;
	bool lz4, prefer_raw;
	bool iosurface;  /* zero-copy IOSurface Mach handoff to pvg-host */
	bool ten_bit;    /* request P010 ('x420') output for a stream of 10 bits (not H.264) */
	uint64_t frame_count, nv12_bytes, payload_bytes;
	uint32_t reorder;
	struct h264_order order;
	struct vp9_format vp9; /* what `dec` was made for */
	uint8_t vp9_have;      /* the reference slots that hold a picture */
	uint8_t av1_sequence[AV1_MAX_SEQUENCE]; /* the header `dec` was made for */
	size_t av1_sequence_len;
	uint8_t av1_have;      /* as vp9_have */
	struct vdec_held held[MAX_HELD];
	size_t nheld;
	struct vdec_exported exported[VDEC_MACH_MAX_SLOTS];
	int64_t last_out_pts;
	bool any_out;
	bool cur_idr;          /* the access unit being decoded is an IDR or BLA */
	uint32_t logged_reorder; /* the depth last written to the log, UINT32_MAX before the first */
	uint32_t late;
#ifdef VDEC_TIMING
	struct vdec_timing *timing;
	size_t ntiming;
#endif
};

/* One connection at a time: both are reset when a client connects. */
static size_t g_held_bytes;
static uint64_t g_area;

/* Zero-copy Mach channel to guesthouse-pvg-host (NULL unless --vdec-service is set). */
static void on_sig(int sig) {
	(void)sig;
	_exit(0);
}

/* Whether one more line may go to the log (see MAX_LOG_LINES). */
static bool log_line(void) {
	static unsigned left = MAX_LOG_LINES;
	static time_t since;
	struct timespec now;
	clock_gettime(CLOCK_MONOTONIC, &now);
	if (left < MAX_LOG_LINES && now.tv_sec - since >= LOG_LINE_SECONDS) {
		time_t more = (now.tv_sec - since) / LOG_LINE_SECONDS;
		left = more > MAX_LOG_LINES - left ? MAX_LOG_LINES : left + (unsigned)more;
		since += more * LOG_LINE_SECONDS;
	}
	if (left == 0) return false;
	if (left == MAX_LOG_LINES) since = now.tv_sec;
	left--;
	return true;
}

static void set_fd_nonblock(int fd) {
	int flags = fcntl(fd, F_GETFL, 0);
	if (flags >= 0) fcntl(fd, F_SETFL, flags | O_NONBLOCK);
}

static void shm_drain_kick(int fd) {
	uint8_t sink[64];
	for (;;) {
		ssize_t n = read(fd, sink, sizeof(sink));
		if (n > 0) continue;
		if (n < 0 && errno == EINTR) continue;
		break;
	}
}

static bool shm_send_irq(int fd) {
	uint8_t byte = 1;
	for (;;) {
		ssize_t n = write(fd, &byte, 1);
		if (n == 1) return true;
		if (n < 0 && errno == EINTR) continue;
		if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) return true;
		return false;
	}
}

enum shm_wake { SHM_LOST, SHM_KICK, SHM_QUIET };

/* Until the guest rings, or for timeout_ms (-1: for as long as it takes). */
static enum shm_wake shm_poll_wait(struct vdec_transport *io, int timeout_ms) {
	struct pollfd pfds[2] = {
		{ .fd = io->kick_rx_fd, .events = POLLIN, .revents = 0 },
		{ .fd = io->sock_fd, .events = POLLIN, .revents = 0 },
	};
	for (;;) {
		int rc = poll(pfds, 2, timeout_ms);
		if (rc < 0) {
			if (errno == EINTR) continue;
			return SHM_LOST;
		}
		if (rc == 0) return SHM_QUIET;
		if (pfds[1].revents & (POLLHUP | POLLERR | POLLNVAL))
			return SHM_LOST;
		if (pfds[1].revents & POLLIN) {
			uint8_t tmp;
			ssize_t n = recv(io->sock_fd, &tmp, 1, MSG_DONTWAIT);
			if (n == 0 || (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR))
				return SHM_LOST;
		}
		if (pfds[0].revents & POLLIN) {
			shm_drain_kick(io->kick_rx_fd);
			return SHM_KICK;
		}
		if (pfds[0].revents & (POLLHUP | POLLERR | POLLNVAL))
			return SHM_LOST;
	}
}

/* How a read ended. */
enum vdec_read {
	READ_OK,
	READ_LOST,   /* the connection is over */
	READ_QUIET,  /* nothing came for QUIET_MS */
	READ_LEFT,   /* the program that began the message closed the port */
	READ_NEXT,   /* it is gone, and what came last is another one's OPEN */
};

/* The guest's driver sets this word when a program opens the port and clears it when the program is
 * gone, after its last byte, and rings both times. One that never sets it does not tell. */
static bool shm_guest_left(struct vdec_transport *io) {
	const uint32_t *open = (const uint32_t *)(io->tx->svc_state + KOSM_STREAM_STATE_GUEST_CONN_OFF);
	if (__atomic_load_n(open, __ATOMIC_ACQUIRE) != 0) {
		io->guest_tells = true;
		return false;
	}
	return io->guest_tells;
}

/* Some bytes, at most len, once there are any. `inside`: a message has begun. */
static enum vdec_read shm_read_some(struct vdec_transport *io, void *buf, size_t len, bool inside, int timeout_ms,
				    size_t *got) {
	uint8_t *dst = buf;
	struct kosm_ring_hdr *tx = io->tx;
	const uint8_t *ring = io->tx_data;
	const size_t cap = io->tx_size;
	const size_t mask = cap - 1;

	for (;;) {
		uint64_t tail = __atomic_load_n(&tx->tail, __ATOMIC_RELAXED);
		uint64_t head = __atomic_load_n(&tx->head, __ATOMIC_ACQUIRE);
		uint64_t avail = head - tail;
		if (avail > cap) return READ_LOST;
		if (avail == 0) {
			enum shm_wake wake = SHM_KICK;
			__atomic_store_n(&tx->cons_sleeping, 1u, __ATOMIC_RELAXED);
			__atomic_thread_fence(__ATOMIC_SEQ_CST);
			/* First whether the program is there, then whether it wrote something more. */
			const bool left = shm_guest_left(io);
			head = __atomic_load_n(&tx->head, __ATOMIC_ACQUIRE);
			if (head == tail && !(left && inside)) wake = shm_poll_wait(io, timeout_ms);
			__atomic_store_n(&tx->cons_sleeping, 0u, __ATOMIC_RELEASE);
			if (head == tail && left && inside) return READ_LEFT;
			if (wake == SHM_LOST) return READ_LOST;
			if (wake == SHM_QUIET) return READ_QUIET;
			continue;
		}
		size_t take = len < avail ? len : (size_t)avail;
		size_t pos = (size_t)tail & mask;
		size_t first = cap - pos;
		if (first > take) first = take;
		memcpy(dst, ring + pos, first);
		if (take > first)
			memcpy(dst + first, ring, take - first);
		tail += take;
		__atomic_store_n(&tx->tail, tail, __ATOMIC_RELEASE);
		__atomic_thread_fence(__ATOMIC_SEQ_CST);
		if (__atomic_load_n(&tx->prod_sleeping, __ATOMIC_ACQUIRE) != 0) {
			if (!shm_send_irq(io->irq_tx_fd)) return READ_LOST;
		}
		*got = take;
		return READ_OK;
	}
}

static bool shm_write_all(struct vdec_transport *io, const void *buf, size_t len) {
	const uint8_t *src = buf;
	size_t rem = len;
	struct kosm_ring_hdr *rx = io->rx;
	uint8_t *ring = io->rx_data;
	const size_t cap = io->rx_size;
	const size_t mask = cap - 1;

	while (rem > 0) {
		uint64_t head = __atomic_load_n(&rx->head, __ATOMIC_RELAXED);
		uint64_t tail = __atomic_load_n(&rx->tail, __ATOMIC_ACQUIRE);
		uint64_t used = head - tail;
		if (used > cap) return false;
		size_t space = cap - (size_t)used;
		if (space == 0) {
			__atomic_store_n(&rx->prod_sleeping, 1u, __ATOMIC_RELAXED);
			__atomic_thread_fence(__ATOMIC_SEQ_CST);
			tail = __atomic_load_n(&rx->tail, __ATOMIC_ACQUIRE);
			if (head - tail >= cap) {
				uint32_t st = __atomic_load_n(&rx->irq_state, __ATOMIC_ACQUIRE);
				if (st == KOSM_IRQ_ALWAYS ||
				    (st == KOSM_IRQ_ARMED &&
				     __atomic_compare_exchange_n(&rx->irq_state, &st, KOSM_IRQ_FIRED, false,
								 __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))) {
					__atomic_fetch_add(&rx->prod_kicks, 1u, __ATOMIC_RELAXED);
					if (!shm_send_irq(io->irq_tx_fd)) {
						__atomic_store_n(&rx->prod_sleeping, 0u, __ATOMIC_RELEASE);
						return false;
					}
				}
				if (shm_poll_wait(io, -1) == SHM_LOST) {
					__atomic_store_n(&rx->prod_sleeping, 0u, __ATOMIC_RELEASE);
					return false;
				}
			}
			__atomic_store_n(&rx->prod_sleeping, 0u, __ATOMIC_RELEASE);
			continue;
		}
		size_t put = rem < space ? rem : space;
		size_t pos = (size_t)head & mask;
		size_t first = cap - pos;
		if (first > put) first = put;
		memcpy(ring + pos, src, first);
		if (put > first)
			memcpy(ring, src + first, put - first);
		head += put;
		__atomic_store_n(&rx->head, head, __ATOMIC_RELEASE);
		__atomic_thread_fence(__ATOMIC_SEQ_CST);
		uint32_t st = __atomic_load_n(&rx->irq_state, __ATOMIC_ACQUIRE);
		if (st == KOSM_IRQ_ALWAYS ||
		    (st == KOSM_IRQ_ARMED &&
		     __atomic_compare_exchange_n(&rx->irq_state, &st, KOSM_IRQ_FIRED, false,
						 __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))) {
			__atomic_fetch_add(&rx->prod_kicks, 1u, __ATOMIC_RELAXED);
			if (!shm_send_irq(io->irq_tx_fd)) return false;
		}
		src += put;
		rem -= put;
	}
	return true;
}

static bool vdec_transport_init(struct vdec_transport *io, int sock_fd) {
	memset(io, 0, sizeof(*io));
	io->sock_fd = sock_fd;
	io->kick_rx_fd = -1;
	io->irq_tx_fd = -1;

	uint8_t buf[sizeof(struct kosm_vdec_shm_hello)];
	union {
		char buf[CMSG_SPACE(3 * sizeof(int))];
		struct cmsghdr align;
	} cbuf;
	struct iovec iov = { .iov_base = buf, .iov_len = sizeof(buf) };
	struct msghdr msg;
	ssize_t n;
	for (;;) {
		memset(&msg, 0, sizeof(msg));
		memset(&cbuf, 0, sizeof(cbuf));
		msg.msg_iov = &iov;
		msg.msg_iovlen = 1;
		msg.msg_control = cbuf.buf;
		msg.msg_controllen = sizeof(cbuf.buf);
		n = recvmsg(sock_fd, &msg, 0);
		if (n < 0 && errno == EINTR) continue;
		break;
	}

	int fds[3] = { -1, -1, -1 };
	size_t nfds = 0;
	if (n > 0) {
		for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm; cm = CMSG_NXTHDR(&msg, cm)) {
			if (cm->cmsg_level != SOL_SOCKET || cm->cmsg_type != SCM_RIGHTS) continue;
			if (cm->cmsg_len < CMSG_LEN(0)) continue;
			size_t data_bytes = (size_t)cm->cmsg_len - CMSG_LEN(0);
			size_t count = data_bytes / sizeof(int);
			const uint8_t *raw = CMSG_DATA(cm);
			for (size_t i = 0; i < count; i++) {
				int rfd = -1;
				memcpy(&rfd, raw + i * sizeof(int), sizeof(int));
				if (nfds < 3) {
					fds[nfds++] = rfd;
				} else if (rfd >= 0) {
					close(rfd);
				}
			}
		}
	}

	if (n <= 0) {
		for (size_t i = 0; i < nfds; i++)
			if (fds[i] >= 0) close(fds[i]);
		return false;
	}

	if (nfds == 3 && !(msg.msg_flags & MSG_CTRUNC)) {
		size_t got = (size_t)n;
		while (got < sizeof(buf)) {
			ssize_t more = read(sock_fd, buf + got, sizeof(buf) - got);
			if (more < 0 && errno == EINTR) continue;
			if (more <= 0) {
				for (size_t i = 0; i < 3; i++)
					if (fds[i] >= 0) close(fds[i]);
				return false;
			}
			got += (size_t)more;
		}
		struct kosm_vdec_shm_hello hello;
		memcpy(&hello, buf, sizeof(hello));
		if (hello.magic == KOSM_VDEC_SHM_MAGIC && hello.version == KOSM_VDEC_SHM_VERSION &&
		    hello.slice_size >= KOSM_STREAM_VDEC_USED_SIZE &&
		    hello.slice_size <= KOSM_VDEC_SHM_MAX_SLICE &&
		    fds[0] >= 0 && fds[1] >= 0 && fds[2] >= 0) {
			void *mapped = mmap(NULL, (size_t)hello.slice_size, PROT_READ | PROT_WRITE,
					    MAP_SHARED, fds[0], 0);
			/* Drop vdec_shm_fd immediately so the confined decoder holds only the 4 MiB mapping. */
			close(fds[0]);
			fds[0] = -1;
			if (mapped == MAP_FAILED) {
				close(fds[1]);
				close(fds[2]);
				return false;
			}
			set_fd_nonblock(fds[1]);
			set_fd_nonblock(fds[2]);
			(void)fcntl(fds[2], F_SETNOSIGPIPE, 1);

			io->use_shm = true;
			io->shm_base = mapped;
			io->shm_size = (size_t)hello.slice_size;
			io->tx = (struct kosm_ring_hdr *)(io->shm_base + KOSM_STREAM_VDEC_TX_OFFSET);
			io->tx_data = io->shm_base + KOSM_STREAM_VDEC_TX_OFFSET + KOSM_STREAM_RING_DATA_OFFSET;
			io->tx_size = KOSM_STREAM_VDEC_TX_DATA_SIZE;
			io->rx = (struct kosm_ring_hdr *)(io->shm_base + KOSM_STREAM_VDEC_RX_OFFSET);
			io->rx_data = io->shm_base + KOSM_STREAM_VDEC_RX_OFFSET + KOSM_STREAM_RING_DATA_OFFSET;
			io->rx_size = KOSM_STREAM_VDEC_RX_DATA_SIZE;
			io->kick_rx_fd = fds[1];
			io->irq_tx_fd = fds[2];
			if (log_line())
				fprintf(stderr, "guesthouse-vdec: connected via Kosm-Bus SHM (4 MiB isolated slice)\n");
			return true;
		}
		for (size_t i = 0; i < 3; i++)
			if (fds[i] >= 0) close(fds[i]);
		return false;
	}

	/* Unexpected partial FDs or legacy stream with 0 ancillary FDs: keep legacy Unix socket path. */
	for (size_t i = 0; i < nfds; i++)
		if (fds[i] >= 0) close(fds[i]);
	memcpy(io->preread, buf, (size_t)n);
	io->preread_pos = 0;
	io->preread_len = (size_t)n;
	return true;
}

static void vdec_transport_destroy(struct vdec_transport *io) {
	if (io->shm_base && io->shm_size > 0) {
		munmap(io->shm_base, io->shm_size);
		io->shm_base = NULL;
		io->shm_size = 0;
	}
	if (io->kick_rx_fd >= 0) {
		close(io->kick_rx_fd);
		io->kick_rx_fd = -1;
	}
	if (io->irq_tx_fd >= 0) {
		close(io->irq_tx_fd);
		io->irq_tx_fd = -1;
	}
}

static bool write_all(struct vdec_transport *io, const void *buf, size_t len) {
	if (io->use_shm) return shm_write_all(io, buf, len);
	const uint8_t *p = buf;
	while (len > 0) {
		ssize_t n = write(io->sock_fd, p, len);
		if (n < 0) {
			if (errno == EINTR) continue;
			return false;
		}
		p += n;
		len -= (size_t)n;
	}
	return true;
}

static enum vdec_read sock_read_some(struct vdec_transport *io, void *buf, size_t len, int timeout_ms,
				     size_t *got) {
	if (io->preread_pos < io->preread_len) {
		size_t avail = io->preread_len - io->preread_pos;
		*got = len < avail ? len : avail;
		memcpy(buf, io->preread + io->preread_pos, *got);
		io->preread_pos += *got;
		return READ_OK;
	}
	for (;;) {
		struct pollfd p = { .fd = io->sock_fd, .events = POLLIN };
		int rc = poll(&p, 1, timeout_ms);
		if (rc == 0) return READ_QUIET;
		ssize_t n = rc < 0 ? rc : read(io->sock_fd, buf, len);
		if (n > 0) {
			*got = (size_t)n;
			return READ_OK;
		}
		if (n == 0 || errno != EINTR) return READ_LOST;
	}
}

static void last_put(struct vdec_transport *io, const uint8_t *p, size_t n) {
	const size_t room = sizeof(io->last);
	if (n > room) {
		p += n - room;
		n = room;
	}
	const size_t keep = io->nlast < room - n ? io->nlast : room - n;
	memmove(io->last, io->last + io->nlast - keep, keep);
	memcpy(io->last + keep, p, n);
	io->nlast = keep + n;
}

/* Where in io->last an OPEN begins that is the last thing that came; nlast if none does. The guest's
 * port has one owner at a time. One that ends in the middle of a message leaves it short, and the
 * next owner's OPEN, which says RESET and waits for its answer, is taken for the rest of it. */
static size_t next_open(const struct vdec_transport *io) {
	struct vdec_msg_hdr hdr;
	for (size_t at = 0; at + sizeof(hdr) <= io->nlast; at++) {
		memcpy(&hdr, io->last + at, sizeof(hdr));
		if (hdr.magic == VDEC_MAGIC && hdr.cmd == VDEC_CMD_OPEN && (hdr.session_id & VDEC_OPEN_RESET) &&
		    hdr.payload_len == io->nlast - at - sizeof(hdr))
			return at;
	}
	return io->nlast;
}

/* All of a message, or of the part of it that buf is. A guest may be slow, and it or the Mac may have
 * slept: that a message stays short means nothing by itself. */
static enum vdec_read read_all(struct vdec_transport *io, void *buf, size_t len, bool inside) {
	uint8_t *p = buf;
	int timeout_ms = QUIET_MS;
	while (len > 0) {
		size_t n = 0;
		const int wait_ms = inside ? timeout_ms : -1;
		enum vdec_read end = io->use_shm ? shm_read_some(io, p, len, inside, wait_ms, &n)
						 : sock_read_some(io, p, len, wait_ms, &n);
		if (end == READ_QUIET) {
			if (next_open(io) < io->nlast) return READ_NEXT;
			timeout_ms = -1; /* once is enough, until more comes */
			continue;
		}
		if (end != READ_OK) return end;
		last_put(io, p, n);
		p += n;
		len -= n;
		inside = true;
		timeout_ms = QUIET_MS;
	}
	return READ_OK;
}

/* What came is no message. It may be an OPEN, or the end of one, whose beginning completed a header or
 * a message that a program left short: that OPEN is still in io->last once all of it is there. */
static enum vdec_read find_step(struct vdec_transport *io) {
	uint8_t more[64];
	for (size_t left = sizeof(io->last); left > 0;) {
		size_t n = 0;
		enum vdec_read end = io->use_shm ? shm_read_some(io, more, sizeof(more), true, QUIET_MS, &n)
						 : sock_read_some(io, more, sizeof(more), QUIET_MS, &n);
		if (end == READ_QUIET) return next_open(io) < io->nlast ? READ_NEXT : READ_LOST;
		if (end != READ_OK) return end;
		last_put(io, more, n);
		left -= n < left ? n : left;
	}
	return READ_LOST;
}

/* The next message, its payload in memory of its own. */
static enum vdec_read read_message(struct vdec_transport *io, struct vdec_msg_hdr *hdr, uint8_t **payload) {
	*payload = NULL;
	enum vdec_read end = read_all(io, hdr, sizeof(*hdr), false);
	if (end == READ_OK &&
	    (hdr->magic != VDEC_MAGIC || hdr->cmd == VDEC_MAGIC || hdr->payload_len > MAX_PAYLOAD))
		end = find_step(io);
	if (end == READ_OK) {
		if (hdr->payload_len == 0) return READ_OK;
		*payload = malloc(hdr->payload_len);
		if (!*payload) return READ_LOST;
		end = read_all(io, *payload, hdr->payload_len, true);
		if (end == READ_OK) return READ_OK;
		free(*payload);
		*payload = NULL;
	}
	if (end == READ_NEXT) {
		const size_t at = next_open(io);
		memcpy(hdr, io->last + at, sizeof(*hdr));
		if (hdr->payload_len > 0) {
			*payload = malloc(hdr->payload_len);
			if (!*payload) return READ_LOST;
			memcpy(*payload, io->last + at + sizeof(*hdr), hdr->payload_len);
		}
	}
	if (end == READ_NEXT || end == READ_LEFT) {
		io->nlast = 0;
		if (log_line()) fprintf(stderr, "guesthouse-vdec: a program ended in the middle of a message\n");
	}
	return end;
}

static bool send_hdr(struct vdec_transport *io, uint32_t cmd, uint32_t sid, uint32_t payload_len,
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
	return write_all(io, &hdr, sizeof(hdr));
}

/* Packs a bi-planar pixel buffer (NV12 1 byte/sample or P010 2 bytes/sample) with strides dropped. */
#include "vdec_mach.h"
#include "vdec_decode.h"

static void handle_client(int fd) {
	struct vdec_transport io;
	if (!vdec_transport_init(&io, fd)) return;

	struct vdec_session sessions[MAX_SESSIONS];
	memset(sessions, 0, sizeof(sessions));
	uint32_t next_sid = 1;
	g_held_bytes = 0;
	g_area = 0;

	for (;;) {
		struct vdec_msg_hdr hdr;
		uint8_t *payload;
		const enum vdec_read end = read_message(&io, &hdr, &payload);
		if (end == READ_LOST) break;
		if (end == READ_LEFT) {
			/* Nobody is left to use them, and an older guest does not say RESET. */
			for (int i = 0; i < MAX_SESSIONS; i++)
				if (sessions[i].active) session_destroy(&sessions[i]);
			continue;
		}
		uint64_t pts = ((uint64_t)hdr.pts_hi << 32) | hdr.pts_lo;

		if (hdr.cmd == VDEC_CMD_OPEN) {
			if (hdr.payload_len > VDEC_MAX_HEADER) {
				send_hdr(&io, VDEC_RSP_ERR, 0, 0, 0, 0, 0, VDEC_ERR_TOO_LARGE);
				free(payload);
				continue;
			}
			/* The guest's port has one owner at a time, and one that went away without CLOSE
			 * (a program that was ended) left its sessions here: the next owner says so. */
			bool reset = (hdr.session_id & VDEC_OPEN_RESET) != 0;
			for (int i = 0; reset && i < MAX_SESSIONS; i++)
				if (sessions[i].active) session_destroy(&sessions[i]);
			struct vdec_session *slot = NULL;
			for (int i = 0; i < MAX_SESSIONS; i++) {
				if (!sessions[i].active) { slot = &sessions[i]; break; }
			}
			if (!slot || !codec_known(hdr.extra)) {
				send_hdr(&io, VDEC_RSP_ERR, 0, 0, 0, 0, 0, 1);
				free(payload);
				continue;
			}
			memset(slot, 0, sizeof(*slot));
			slot->active = true;
			slot->id = next_sid++;
			slot->codec = hdr.extra;
			slot->width = hdr.w;
			slot->height = hdr.h;
			slot->io = &io;
			/* An older guest sends 0 here and keeps frames in decode order, one DECODE's own. */
			slot->lz4 = (hdr.session_id & VDEC_OPEN_LZ4) != 0;
			slot->display_order = (hdr.session_id & VDEC_OPEN_DISPLAY_ORDER) != 0;
			if ((hdr.session_id & VDEC_OPEN_IOSURFACE) != 0 && mach_connect(false)) {
				slot->iosurface = true;
				slot->lz4 = false; /* zero-copy IOSurface mode never sends raw/LZ4 frames */
				if ((hdr.session_id & VDEC_OPEN_10BIT) != 0 && slot->codec != VDEC_CODEC_H264)
					slot->ten_bit = true;
			}
			slot->logged_reorder = UINT32_MAX;
			if (payload && hdr.payload_len > 0 && codec_has_parameter_sets(slot->codec)) {
				parse_and_decode(slot, payload, hdr.payload_len, 0, false);
				ensure_decoder(slot);
			}
			uint32_t granted = (slot->display_order ? VDEC_FEAT_DISPLAY_ORDER : 0) |
					   (slot->lz4 ? VDEC_FEAT_LZ4 : 0) |
					   (reset ? VDEC_FEAT_RESET : 0) |
					   (slot->iosurface ? VDEC_FEAT_IOSURFACE : 0) |
					   (slot->ten_bit ? VDEC_FEAT_10BIT : 0);
			send_hdr(&io, VDEC_RSP_OK, slot->id, 0, reset ? pts : 0, slot->width, slot->height, granted);
		} else {
			struct vdec_session *s = NULL;
			for (int i = 0; i < MAX_SESSIONS; i++) {
				if (sessions[i].active && sessions[i].id == hdr.session_id) { s = &sessions[i]; break; }
			}
			if (!s) {
				send_hdr(&io, VDEC_RSP_ERR, hdr.session_id, 0, 0, 0, 0, 2);
			} else if (hdr.cmd == VDEC_CMD_DECODE) {
				s->send_err = 0;
				s->backpressure = false;
				s->prefer_raw = (hdr.w & VDEC_DECODE_RAW) != 0;
				bool ok = payload && hdr.payload_len > 0
					  ? decode_unit(s, payload, hdr.payload_len, pts)
					  : true;
				if (!ok || s->send_err) {
					uint32_t code = s->backpressure ? VDEC_ERR_BACKPRESSURE
							: (!ok && s->too_large ? VDEC_ERR_TOO_LARGE : 3);
					send_hdr(&io, VDEC_RSP_ERR, s->id, 0, 0, 0, 0, code);
				} else {
					send_hdr(&io, VDEC_RSP_DONE, s->id, 0, 0, 0, 0, 0);
				}
			} else if (hdr.cmd == VDEC_CMD_DRAIN && s->display_order) {
				s->send_err = 0;
				s->backpressure = false;
				if (s->dec) VTDecompressionSessionWaitForAsynchronousFrames(s->dec);
				held_emit(s, 0);
				s->any_out = false; /* what comes next may start anywhere (a seek) */
				s->late = 0;
				s->order.consecutive = false;
				if (s->send_err)
					send_hdr(&io, VDEC_RSP_ERR, s->id, 0, 0, 0, 0,
						 s->backpressure ? VDEC_ERR_BACKPRESSURE : 3);
				else
					send_hdr(&io, VDEC_RSP_DONE, s->id, 0, 0, 0, 0, 0);
			} else if (hdr.cmd == VDEC_CMD_FLUSH) {
				/* A seek: frames still held are dropped, as an MFT drops its output. */
				if (s->dec) VTDecompressionSessionWaitForAsynchronousFrames(s->dec);
				held_drop(s);
				s->order.consecutive = false;
				send_hdr(&io, VDEC_RSP_DONE, s->id, 0, 0, 0, 0, 0);
			} else if (hdr.cmd == VDEC_CMD_FREE_SURFACE && s->iosurface) {
				uint32_t handle = hdr.extra;
				exported_drop_handle(s, handle);
				mach_release_surface(s->id, handle);
				send_hdr(&io, VDEC_RSP_DONE, s->id, 0, 0, 0, 0, handle);
			} else if (hdr.cmd == VDEC_CMD_READ_SURFACE && s->iosurface) {
				uint32_t handle = hdr.extra;
				struct vdec_exported *found = NULL;
				for (size_t i = 0; i < VDEC_MACH_MAX_SLOTS; i++) {
					if (s->exported[i].pb && s->exported[i].handle == handle) {
						found = &s->exported[i];
						break;
					}
				}
				if (!found) {
					send_hdr(&io, VDEC_RSP_ERR, s->id, 0, 0, 0, 0, 2);
				} else {
					size_t pw = 0, ph = 0, pbytes = 0, rbytes = 0;
					uint8_t *packed = frame_pack_planar(found->pb, &pw, &ph, &pbytes, &rbytes);
					if (!packed) {
						send_hdr(&io, VDEC_RSP_ERR, s->id, 0, 0, 0, 0, 3);
					} else {
						uint32_t extra = ((uint32_t)rbytes & 0xffffu) |
								 (((uint32_t)(rbytes + (pw & 1) * (rbytes / pw)) & 0xffffu)
								  << 16);
						bool ok = send_hdr(&io, VDEC_RSP_FRAME, s->id, (uint32_t)pbytes,
								   (uint64_t)found->pts, (uint32_t)pw, (uint32_t)ph,
								   extra) &&
							  write_all(&io, packed, pbytes);
						free(packed);
						send_hdr(&io, ok ? VDEC_RSP_DONE : VDEC_RSP_ERR, s->id, 0, 0, 0, 0,
							 ok ? 0 : 3);
					}
				}
			} else if (hdr.cmd == VDEC_CMD_CLOSE) {
				session_destroy(s);
				send_hdr(&io, VDEC_RSP_DONE, hdr.session_id, 0, 0, 0, 0, 0);
			} else {
				/* An older vdec stayed silent here, and the guest waited for ever. */
				send_hdr(&io, VDEC_RSP_ERR, s->id, 0, 0, 0, 0, 4);
			}
		}
		free(payload);
	}
	for (int i = 0; i < MAX_SESSIONS; i++)
		if (sessions[i].active) session_destroy(&sessions[i]);
	vdec_transport_destroy(&io);
}

int main(int argc, char **argv) {
	const char *sock_path = NULL;
	for (int i = 1; i < argc; i++) {
		if (strcmp(argv[i], "--socket") == 0 && i + 1 < argc)
			sock_path = argv[++i];
		else if (strcmp(argv[i], "--vdec-service") == 0 && i + 1 < argc)
			g_vdec_service = argv[++i];
		else if (argv[i][0] != '-')
			sock_path = argv[i];
	}
	if (!sock_path || strlen(sock_path) >= sizeof(((struct sockaddr_un *)0)->sun_path)) {
		fprintf(stderr, "usage: %s --socket /path/to/vdec.sock\n", argv[0]);
		return 2;
	}
	signal(SIGPIPE, SIG_IGN);
	signal(SIGINT, on_sig);
	signal(SIGTERM, on_sig);

	for (;;) {
		int fd = socket(AF_UNIX, SOCK_STREAM, 0);
		if (fd < 0) { usleep(100000); continue; }
		struct sockaddr_un addr;
		memset(&addr, 0, sizeof(addr));
		addr.sun_family = AF_UNIX;
		strncpy(addr.sun_path, sock_path, sizeof(addr.sun_path) - 1);
		if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0) {
			/* A frame is 3 MB at 1920x1080 and 12 MB at 3840x2160. With a Unix socket's
			 * default 8 KiB it crossed to QEMU in 8 KiB steps, each one a wakeup of both
			 * processes: most of a frame's time and of both processes' CPU. */
			int sndbuf = 0;
			for (int size = 8 << 20; size >= 256 << 10; size /= 2) {
				if (setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &size, sizeof(size)) == 0) {
					sndbuf = size;
					break;
				}
			}
			if (log_line())
				fprintf(stderr, "guesthouse-vdec: connected to %s (send buffer %d KiB)\n", sock_path,
					sndbuf >> 10);
			handle_client(fd);
			if (log_line()) fprintf(stderr, "guesthouse-vdec: disconnected from %s\n", sock_path);
		}
		close(fd);
		usleep(100000);
	}
}
