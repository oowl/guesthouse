/* SPDX-License-Identifier: MIT */
/*
 * The driver's own small Kosmodrom client: frame buffers in guest memory that
 * leave as dma-bufs, and the copy of a decoded picture into one by the Mac's
 * GPU. Included by kosm_drv_video.c after kosm_vdec_proto.h.
 *
 * Why a copy. Browsers export a VA surface once, before anything is decoded
 * into it, make a texture of the dma-buf and keep both while pictures come
 * and go. VideoToolbox puts every picture into an IOSurface of its own
 * choice. So the surface's memory has to stay and the picture has to come to
 * it: the pvg driver makes a buffer (BO_CREATE), Kosmodrom sees its pages as
 * memory (a GUEST region with a handle, PVG_FEATURE_BO_MEMORY), and a blit
 * takes the two planes from the picture's IOSurface (VDEC_IMPORT) into it.
 * No pixel passes through a CPU.
 *
 * The records are Kosmodrom's (kosm_protocol.h; the few of its stream and
 * context ring this file needs are declared below, as in Mesa's
 * src/kosmickrisp/bridge/remote/kosm_records.h). One thread at a time: the
 * driver's lock is held around every call.
 */
#ifndef KOSM_VDEC_GPU_H
#define KOSM_VDEC_GPU_H

/* Rows and planes start at a multiple of this: more than Metal asks of a
 * linear texture of one or two channels, and what other drivers use. */
#define KOSM_FRAME_ALIGN 256u

struct kosm_frame_buffer {
	uint32_t handle;	/* GEM handle on the client's file, 0: none */
	int dmabuf_fd;
	uint32_t region, serial;
	uint64_t size;
	uint64_t map_offset;
	uint8_t *cpu;		/* mapped at the first need */
	uint32_t pitch;		/* of both planes */
	uint32_t uv_offset;
};

/* A picture of two planes, luma then interleaved chroma of half its rows; cpp
 * is the bytes of a luma sample. Returns the rows of both. */
static inline uint32_t kosm_gpu_frame_layout(struct kosm_frame_buffer *fb, uint32_t width, uint32_t height,
					     uint32_t cpp) {
	const uint32_t luma_rows = (height + 1u) & ~1u;
	memset(fb, 0, sizeof(*fb));
	fb->dmabuf_fd = -1;
	fb->pitch = (((width + 1u) & ~1u) * cpp + KOSM_FRAME_ALIGN - 1u) & ~(KOSM_FRAME_ALIGN - 1u);
	fb->uv_offset = fb->pitch * luma_rows;
	return luma_rows + luma_rows / 2u;
}

#ifdef KOSM_VDEC_USE_STUB_VA

struct kosm_gpu {
	bool tried, buffers;
};
static void kosm_gpu_init(struct kosm_gpu *g) { memset(g, 0, sizeof(*g)); }
static bool kosm_gpu_open(struct kosm_gpu *g) { g->tried = true; return g->buffers; }
static void kosm_gpu_close(struct kosm_gpu *g) { (void)g; }
static bool kosm_gpu_frame_new(struct kosm_gpu *g, uint32_t width, uint32_t height, uint32_t cpp,
			       struct kosm_frame_buffer *fb) {
	(void)g; (void)width; (void)height; (void)cpp;
	memset(fb, 0, sizeof(*fb));
	fb->dmabuf_fd = -1;
	return false;
}
static bool kosm_gpu_frame_adopt(struct kosm_gpu *g, int fd, uint32_t width, uint32_t height, uint32_t cpp,
				 const uint32_t pitches[2], const uint32_t offsets[2],
				 struct kosm_frame_buffer *fb) {
	(void)fd; (void)pitches; (void)offsets;
	return kosm_gpu_frame_new(g, width, height, cpp, fb);
}
static void kosm_gpu_frame_region(struct kosm_gpu *g, struct kosm_frame_buffer *fb) { (void)g; (void)fb; }
static uint8_t *kosm_gpu_frame_map(struct kosm_gpu *g, struct kosm_frame_buffer *fb) {
	(void)g; (void)fb;
	return NULL;
}
static void kosm_gpu_frame_free(struct kosm_gpu *g, struct kosm_frame_buffer *fb) { (void)g; (void)fb; }
static bool kosm_gpu_copy(struct kosm_gpu *g, uint32_t surface, const struct kosm_frame_buffer *fb,
			  uint32_t width, uint32_t height) {
	(void)g; (void)surface; (void)fb; (void)width; (void)height;
	return false;
}

#else

#include <sched.h>
#include <sys/mman.h>
#include <time.h>

/* Without kosm_records.h, which this tree has no copy of. */
#define _KERNEL_MODE 1
#include "../driver/kosm_protocol.h"
#undef _KERNEL_MODE
#include "../uapi/kosm_drm.h"

struct kosm_rec_vdec_import {	/* KOSM_OP_VDEC_IMPORT, arg = plane */
	uint32_t hdr, id, serial, surface_id, flags;
};
struct kosm_rec_commit {	/* KOSM_OP_COMMIT, arg = queue | (count - 1) << 4 */
	uint32_t hdr, pad;
	struct kosm_u64 commit_no;
	struct kosm_ref first_chunk;
};
struct kosm_rec_destroy {	/* KOSM_OP_DESTROY, arg = count */
	uint32_t hdr, id[2];
};
struct kosm_rec_copy {		/* KOSM_OP_S_COPY_TEXTURE_BUFFER */
	uint32_t hdr;
	struct kosm_ref buffer;
	uint32_t stride, image_2d_bytes, texture;
	uint16_t slice, level;
	uint32_t origin[3], size[3];
};
struct kosm_rec_stream {
	uint32_t begin[2];	/* S_BEGIN */
	uint32_t compute;	/* S_COMPUTE_BEGIN */
	struct kosm_rec_copy plane[2];
	uint32_t end_encoder, end;
};
_Static_assert(sizeof(struct kosm_rec_vdec_import) == 20, "vdec import");
_Static_assert(sizeof(struct kosm_rec_commit) == 24, "commit of one");
_Static_assert(sizeof(struct kosm_rec_copy) == 52, "texture to buffer");
_Static_assert(sizeof(struct kosm_rec_stream) == 124, "the stream has no holes");

#define KOSM_GPU_WAIT_NS 2000000000ll	/* a copy takes well under a millisecond */

struct kosm_gpu {
	bool tried;
	bool buffers;		/* the kernel makes and shares frame buffers */
	bool copies;		/* a context is open and well */
	int fd;
	void *block, *bell, *page;
	size_t block_size, bell_size, page_size;
	struct kosm_ctx_header *hdr;
	const struct kosm_region_slot *slots;
	uint32_t slots_count;
	uint8_t *ring;
	uint32_t ring_size;
	uint64_t head, commit_no;
	uint32_t object_serial;
	bool planes_live;	/* the last copy's two textures wait for DESTROY */
	uint32_t stream_region, stream_serial;
	struct kosm_rec_stream *stream;
};

static int kosm_gpu_ioctl(int fd, unsigned long request, void *arg) {
	int ret;
	do {
		ret = ioctl(fd, request, arg);
	} while (ret == -1 && (errno == EINTR || errno == EAGAIN));
	return ret == -1 ? -errno : 0;
}

static uint64_t kosm_gpu_now(void) {
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC, &t);
	return (uint64_t)t.tv_sec * 1000000000ull + (uint64_t)t.tv_nsec;
}

static void kosm_gpu_init(struct kosm_gpu *g) {
	memset(g, 0, sizeof(*g));
	g->fd = -1;
}

static int kosm_gpu_open_node(void) {
	for (int minor = 128; minor < 192; minor++) {
		char path[64], name[16] = { 0 };
		snprintf(path, sizeof(path), "/dev/dri/renderD%d", minor);
		int fd = open(path, O_RDWR | O_CLOEXEC);
		if (fd < 0) continue;
		struct drm_version version = { .name = name, .name_len = sizeof(name) - 1 };
		if (kosm_gpu_ioctl(fd, DRM_IOCTL_VERSION, &version) == 0 && strcmp(name, "pvg") == 0)
			return fd;
		close(fd);
	}
	return -1;
}

/* Copies are over; the frames made so far are still filled by the CPU. */
static void kosm_gpu_lost(struct kosm_gpu *g, const char *why) {
	if (g->copies)
		fprintf(stderr, "kosm_drv_video: no more GPU copies (%s: state %u, error %u, op %#x)\n", why,
			g->hdr->state, g->hdr->error, g->hdr->error_op);
	g->copies = false;
}

static bool kosm_gpu_well(const struct kosm_gpu *g) {
	const struct kosm_device_page *page = g->page;
	return __atomic_load_n(&g->hdr->state, __ATOMIC_ACQUIRE) == KOSM_STATE_OK &&
	       __atomic_load_n(&page->helper_state, __ATOMIC_ACQUIRE) == KOSM_HELPER_READY;
}

/* Spins a moment, as most of what is waited for takes microseconds, then
 * sleeps in the kernel. *seen moves to at least want, or the context ends. */
static bool kosm_gpu_wait(struct kosm_gpu *g, uint32_t what, const uint64_t *seen, uint64_t want) {
	const uint64_t start = kosm_gpu_now();
	for (;;) {
		if (__atomic_load_n(seen, __ATOMIC_ACQUIRE) >= want) return true;
		if (!kosm_gpu_well(g)) return false;
		uint64_t past = kosm_gpu_now() - start;
		if (past > KOSM_GPU_WAIT_NS) return false;
		if (past < 20000) {
			sched_yield();
			continue;
		}
		/* VALUE waits for "more than", the others for "at least". */
		struct drm_pvg_bypass_wait wait = {
			.what = what,
			.value = what == KOSM_WAIT_VALUE ? want - 1 : want,
			.timeout_ns = 100000000,
		};
		int ret = kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_BYPASS_WAIT, &wait);
		if (ret && ret != -ETIME) return false;
	}
}

/* The helper has taken the region in: large ones it maps on another thread,
 * and a record that names one too early costs the context. */
static bool kosm_gpu_region_ready(struct kosm_gpu *g, uint32_t region, uint32_t serial) {
	if (!region || region >= g->slots_count) return false;
	const struct kosm_region_slot *slot = &g->slots[region];
	for (;;) {
		uint64_t seq = __atomic_load_n(&g->hdr->values_seq, __ATOMIC_ACQUIRE);
		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial) return slot->status == 0;
		if (!kosm_gpu_wait(g, KOSM_WAIT_VALUE, &g->hdr->values_seq, seq + 1)) return false;
	}
}

static void kosm_gpu_put(struct kosm_gpu *g, const void *record, uint32_t bytes) {
	uint32_t at = (uint32_t)(g->head & (g->ring_size - 1));
	if (at + bytes > g->ring_size) {	/* a record never wraps */
		uint32_t pad = KOSM_HDR(KOSM_OP_PAD, 0, 0);
		memcpy(g->ring + at, &pad, sizeof(pad));
		g->head += g->ring_size - at;
		at = 0;
	}
	memcpy(g->ring + at, record, bytes);
	g->head += bytes;
}

static void kosm_gpu_publish(struct kosm_gpu *g) {
	const struct kosm_device_page *page = g->page;
	__atomic_store_n(&g->hdr->ring_head, g->head, __ATOMIC_RELEASE);
	__atomic_thread_fence(__ATOMIC_SEQ_CST);
	if (__atomic_load_n(&page->helper_sleeping, __ATOMIC_ACQUIRE)) {
#ifdef __aarch64__
		/* A plain store of a general register. GCC took one of a vector's
		 * lane here, which a hypervisor gets no description of: SIGBUS. */
		__asm__ volatile("str %w1, [%0]" : : "r"(g->bell), "r"(1u) : "memory");
#else
		*(volatile uint32_t *)g->bell = 1;
#endif
	}
}

static bool kosm_gpu_context(struct kosm_gpu *g) {
	struct drm_pvg_bypass_open open_args = {
		.version = KOSM_VERSION,
		.queues = 1,
		.ring_size = 4096,
		.values_count = 256,
		.events_count = 128,
		.compl_count = 16,
	};
	if (kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_BYPASS_OPEN, &open_args)) return false;
	g->page_size = open_args.device_size;
	g->block_size = open_args.block_size;
	g->bell_size = (size_t)sysconf(_SC_PAGESIZE);
	g->page = mmap(NULL, g->page_size, PROT_READ, MAP_SHARED, g->fd, (off_t)open_args.device_offset);
	g->block = mmap(NULL, g->block_size, PROT_READ | PROT_WRITE, MAP_SHARED, g->fd,
			(off_t)open_args.block_offset);
	g->bell = mmap(NULL, g->bell_size, PROT_WRITE, MAP_SHARED, g->fd, (off_t)open_args.doorbell_offset);
	if (g->page == MAP_FAILED || g->block == MAP_FAILED || g->bell == MAP_FAILED) return false;
	g->hdr = g->block;
	const struct kosm_device_page *page = g->page;
	if (page->magic != KOSM_MAGIC || !(page->caps.features & KOSM_FEATURE_VDEC_IOSURFACE)) return false;
	g->ring = (uint8_t *)g->block + g->hdr->ring_offset;
	g->ring_size = g->hdr->ring_size;
	g->slots = (const void *)((uint8_t *)g->block + g->hdr->regions_offset);
	g->slots_count = g->hdr->regions_count;
	g->head = g->hdr->ring_head;

	struct drm_pvg_bypass_region region = {
		.size = KOSM_HOST_PAGE,
		.kind = KOSM_REGION_GUEST,
		.flags = KOSM_REGION_STREAMS,
	};
	if (kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_BYPASS_REGION, &region)) return false;
	g->stream_region = region.region;
	g->stream_serial = region.serial;
	void *stream = mmap(NULL, KOSM_HOST_PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, g->fd,
			    (off_t)region.mmap_offset);
	if (stream == MAP_FAILED) return false;
	g->stream = stream;
	return kosm_gpu_region_ready(g, g->stream_region, g->stream_serial);
}

/* Whether surfaces can have frame buffers. Tried once. */
static bool kosm_gpu_open(struct kosm_gpu *g) {
	if (g->tried) return g->buffers;
	g->tried = true;
	g->fd = kosm_gpu_open_node();
	if (g->fd < 0) return false;
	struct drm_pvg_get_param features = { .param = PVG_PARAM_FEATURES };
	g->buffers = kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_GET_PARAM, &features) == 0 &&
		     (features.value & PVG_FEATURE_BO_MEMORY);
	const char *off = getenv("KOSM_VDEC_GPU_COPY");	/* 0: the CPU copies, for comparison */
	if (g->buffers && !(off && strcmp(off, "0") == 0)) g->copies = kosm_gpu_context(g);
	return g->buffers;
}

/* Closing the file ends the context and gives back its regions. */
static void kosm_gpu_close(struct kosm_gpu *g) {
	if (g->stream) munmap(g->stream, KOSM_HOST_PAGE);
	if (g->bell && g->bell != MAP_FAILED) munmap(g->bell, g->bell_size);
	if (g->block && g->block != MAP_FAILED) munmap(g->block, g->block_size);
	if (g->page && g->page != MAP_FAILED) munmap(g->page, g->page_size);
	if (g->fd >= 0) close(g->fd);
	kosm_gpu_init(g);
}

static void kosm_gpu_frame_free(struct kosm_gpu *g, struct kosm_frame_buffer *fb) {
	if (fb->cpu) munmap(fb->cpu, fb->size);
	if (fb->region) {
		struct drm_pvg_bypass_region_free gone = { .region = fb->region, .serial = fb->serial };
		(void)kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_BYPASS_REGION_FREE, &gone);
	}
	if (fb->dmabuf_fd >= 0) close(fb->dmabuf_fd);
	if (fb->handle) {
		struct drm_gem_close gone = { .handle = fb->handle };
		(void)kosm_gpu_ioctl(g->fd, DRM_IOCTL_GEM_CLOSE, &gone);
	}
	memset(fb, 0, sizeof(*fb));
	fb->dmabuf_fd = -1;
}

/* Kosmodrom learns of the buffer's pages. Without that the CPU fills it. */
static void kosm_gpu_frame_region(struct kosm_gpu *g, struct kosm_frame_buffer *fb) {
	struct drm_pvg_bypass_region region = { .kind = KOSM_REGION_GUEST, .handle = fb->handle };
	if (!g->copies || kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_BYPASS_REGION, &region)) return;
	fb->region = region.region;
	fb->serial = region.serial;
	if (fb->region && !kosm_gpu_region_ready(g, fb->region, fb->serial)) {
		struct drm_pvg_bypass_region_free gone = { .region = fb->region, .serial = fb->serial };
		(void)kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_BYPASS_REGION_FREE, &gone);
		fb->region = 0;
	}
}

/* A buffer for such a picture. */
static bool kosm_gpu_frame_new(struct kosm_gpu *g, uint32_t width, uint32_t height, uint32_t cpp,
			       struct kosm_frame_buffer *fb) {
	const uint32_t rows = kosm_gpu_frame_layout(fb, width, height, cpp);
	if (!g->buffers) return false;
	/* The kernel's buffers are pictures of four bytes a pixel. */
	struct drm_pvg_bo_create bo = {
		.flags = PVG_BO_SURFACE,
		.width = fb->pitch / 4u,
		.height = rows,
	};
	if (kosm_gpu_ioctl(g->fd, DRM_IOCTL_PVG_BO_CREATE, &bo)) return false;
	fb->handle = bo.handle;
	fb->size = bo.size;
	fb->map_offset = bo.offset;
	struct drm_prime_handle prime = { .handle = bo.handle, .flags = DRM_CLOEXEC | DRM_RDWR, .fd = -1 };
	if (bo.pitch != fb->pitch || bo.size < (uint64_t)fb->pitch * bo.height ||
	    kosm_gpu_ioctl(g->fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &prime) || prime.fd < 0) {
		kosm_gpu_frame_free(g, fb);
		return false;
	}
	fb->dmabuf_fd = prime.fd;
	kosm_gpu_frame_region(g, fb);
	return true;
}

/* A buffer kosm_gpu_frame_new() made, back from the application as a dma-buf
 * after its surface was destroyed. Memory laid out any other way is refused. */
static bool kosm_gpu_frame_adopt(struct kosm_gpu *g, int fd, uint32_t width, uint32_t height, uint32_t cpp,
				 const uint32_t pitches[2], const uint32_t offsets[2],
				 struct kosm_frame_buffer *fb) {
	const uint32_t rows = kosm_gpu_frame_layout(fb, width, height, cpp);
	const off_t size = lseek(fd, 0, SEEK_END);
	if (!g->buffers || pitches[0] != fb->pitch || pitches[1] != fb->pitch || offsets[0] != 0 ||
	    offsets[1] != fb->uv_offset || size < 0 || (uint64_t)size < (uint64_t)fb->pitch * rows)
		return false;
	struct drm_prime_handle prime = { .fd = fd };
	if (kosm_gpu_ioctl(g->fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &prime)) return false;
	fb->handle = prime.handle;
	fb->size = (uint64_t)size;
	fb->dmabuf_fd = fcntl(fd, F_DUPFD_CLOEXEC, 0);
	return fb->dmabuf_fd >= 0;
}

static uint8_t *kosm_gpu_frame_map(struct kosm_gpu *g, struct kosm_frame_buffer *fb) {
	if (!fb->cpu && fb->handle) {
		/* One that came back is known by its dma-buf only. */
		void *cpu = mmap(NULL, fb->size, PROT_READ | PROT_WRITE, MAP_SHARED,
				 fb->map_offset ? g->fd : fb->dmabuf_fd, (off_t)fb->map_offset);
		if (cpu != MAP_FAILED) fb->cpu = cpu;
		else KOSM_VDEC_SAY("a frame buffer of %llu bytes at %#llx: %s", (unsigned long long)fb->size,
				   (unsigned long long)fb->map_offset, strerror(errno));
	}
	return fb->cpu;
}

static struct kosm_rec_copy kosm_gpu_plane_copy(const struct kosm_frame_buffer *fb, uint32_t plane,
						uint32_t width, uint32_t height) {
	return (struct kosm_rec_copy){
		.hdr = KOSM_HDR(KOSM_OP_S_COPY_TEXTURE_BUFFER, KOSM_WORDS(struct kosm_rec_copy), 0),
		.buffer = { fb->region, plane ? fb->uv_offset : 0 },
		.stride = fb->pitch,
		.texture = plane + 1u,
		.size = { width, height, 1 },
	};
}

/* The picture the helper has under `surface` into the frame buffer, by the
 * Mac's GPU. Returns once it is there, so nobody who takes the dma-buf needs
 * a fence. false: nothing was copied (the CPU may). */
static bool kosm_gpu_copy(struct kosm_gpu *g, uint32_t surface, const struct kosm_frame_buffer *fb,
			  uint32_t width, uint32_t height) {
	if (!g->copies || !fb->region) return false;
	if (!kosm_gpu_well(g)) {
		kosm_gpu_lost(g, "context");
		return false;
	}
	*g->stream = (struct kosm_rec_stream){
		.begin = { KOSM_HDR(KOSM_OP_S_BEGIN, 2, KOSM_STREAM_DIALECT_KK), 0 },
		.compute = KOSM_HDR(KOSM_OP_S_COMPUTE_BEGIN, 1, 0),
		.plane = { kosm_gpu_plane_copy(fb, 0, width, height),
			   kosm_gpu_plane_copy(fb, 1, (width + 1u) / 2u, (height + 1u) / 2u) },
		.end_encoder = KOSM_HDR(KOSM_OP_S_END_ENCODER, 1, 0),
		.end = KOSM_HDR(KOSM_OP_S_END, 1, 0),
	};
	/* Every commit is waited for, so the ring is empty here and the last
	 * copy's textures are free to go. */
	if (g->planes_live) {
		struct kosm_rec_destroy destroy = { KOSM_HDR(KOSM_OP_DESTROY, 3, 2), { 1, 2 } };
		kosm_gpu_put(g, &destroy, sizeof(destroy));
	}
	for (uint32_t plane = 0; plane < 2; plane++) {
		struct kosm_rec_vdec_import import = {
			.hdr = KOSM_HDR(KOSM_OP_VDEC_IMPORT, KOSM_WORDS(import),
					plane ? KOSM_VDEC_PLANE_UV : KOSM_VDEC_PLANE_Y),
			.id = plane + 1u,
			.serial = ++g->object_serial,
			.surface_id = surface,
		};
		kosm_gpu_put(g, &import, sizeof(import));
	}
	g->planes_live = true;
	struct kosm_rec_commit commit = {
		.hdr = KOSM_HDR(KOSM_OP_COMMIT, KOSM_WORDS(commit), 0),
		.commit_no = kosm_u64_make(++g->commit_no),
		.first_chunk = { g->stream_region, 0 },
	};
	kosm_gpu_put(g, &commit, sizeof(commit));
	kosm_gpu_publish(g);
	if (!kosm_gpu_wait(g, KOSM_WAIT_QUEUE, &g->hdr->completed[0], g->commit_no)) {
		kosm_gpu_lost(g, "copy");
		return false;
	}
	return true;
}

#endif /* !KOSM_VDEC_USE_STUB_VA */

#endif /* KOSM_VDEC_GPU_H */
