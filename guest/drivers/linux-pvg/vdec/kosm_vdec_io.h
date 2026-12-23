/* SPDX-License-Identifier: MIT */
/*
 * Driver internal state tables, ID lookups, and host vdec.sock wire I/O
 * helpers. Included by kosm_drv_video.c after kosm_vdec_proto.h.
 */
#ifndef KOSM_VDEC_IO_H
#define KOSM_VDEC_IO_H

#define KOSM_VA_MAX_CONFIGS   16
#define KOSM_VA_MAX_CONTEXTS  16
/* A browser holds about 30 a video. Chromium takes one it does not get in the
 * middle of a video for "all in use" and waits: enough for every context. */
#define KOSM_VA_MAX_SURFACES  1024
#define KOSM_VA_MAX_BUFFERS   2048
#define KOSM_VA_MAX_IMAGES    32
#define KOSM_VA_MAX_SLICES    600	/* the most an HEVC picture has */

#define KOSM_VA_CONFIG_BASE   0x01000000u
#define KOSM_VA_CONTEXT_BASE  0x02000000u
#define KOSM_VA_SURFACE_BASE  0x04000000u
#define KOSM_VA_BUFFER_BASE   0x08000000u
#define KOSM_VA_IMAGE_BASE    0x0a000000u

/* A program asks for every profile several times over. */
#define KOSM_VDEC_ASK_AGAIN_S 10
#define KOSM_VDEC_MIN_SIDE    64		/* VideoToolbox makes no VP9 or AV1 decoder for less */

/* Pictures of all videos together (mac/vdec's MAX_PICTURE_AREA): two of
 * 8192x4320, eight of 3840x2160. */
#define KOSM_VDEC_MAX_AREA    ((uint64_t)2 * 8192 * 4320)
/* What a config has of it at least: its video may go over to 4K. */
#define KOSM_VDEC_CONFIG_AREA ((uint64_t)3840 * 2160)

/* =========================================================================
 * Profiles
 * ========================================================================= */

struct kosm_va_profile {
	VAProfile profile;
	uint32_t codec;
	bool ten_bit;		/* also: AV1 has one profile for 8 bits and 10 */
};

static const struct kosm_va_profile kProfiles[] = {
	{ VAProfileH264ConstrainedBaseline, VDEC_CODEC_H264, false },
	{ VAProfileH264Main, VDEC_CODEC_H264, false },
	{ VAProfileH264High, VDEC_CODEC_H264, false },
	{ VAProfileHEVCMain, VDEC_CODEC_HEVC, false },
	{ VAProfileHEVCMain10, VDEC_CODEC_HEVC, true },
	{ VAProfileVP9Profile0, VDEC_CODEC_VP9, false },
	{ VAProfileVP9Profile2, VDEC_CODEC_VP9, true },
	{ VAProfileAV1Profile0, VDEC_CODEC_AV1, true },
};
#define KOSM_VA_PROFILES (sizeof(kProfiles) / sizeof(kProfiles[0]))

static const struct kosm_va_profile *profile_of(VAProfile p) {
	for (size_t i = 0; i < KOSM_VA_PROFILES; i++)
		if (kProfiles[i].profile == p) return &kProfiles[i];
	return NULL;
}

/* H.264 and HEVC every host decodes; of others it is asked (vdec_ask_host). */
static bool codec_is_asked_for(uint32_t codec) {
	return codec != VDEC_CODEC_H264 && codec != VDEC_CODEC_HEVC;
}

/* =========================================================================
 * Driver internal state
 * ========================================================================= */

struct kosm_va_config {
	bool used;
	VAProfile profile;
	VAEntrypoint entrypoint;
	uint32_t rt_format;
};

struct kosm_va_surface {
	bool used;
	uint32_t width;
	uint32_t height;
	uint32_t rt_format;
	uint32_t fourcc;
	/* Its memory, for as long as the surface lives: what an export hands
	 * out and every picture is copied to (kosm_vdec_gpu.h). Made at the
	 * first export or picture. */
	struct kosm_frame_buffer frame;
	/* Without such memory (an older kernel driver) the picture stays in
	 * the helper's IOSurface and is read from there for a VAImage. The
	 * helper keeps 32 of them: then the oldest is `lost`, and its handle
	 * is another picture's. */
	bool has_host_frame, lost;
	uint32_t host_session_id;
	uint32_t host_surface_handle;
};

struct kosm_va_buffer {
	bool used;
	VABufferType type;
	uint32_t size;
	uint32_t num_elements;
	uint8_t *data;
	size_t alloc_bytes;
	bool mapped;
};

struct kosm_va_image {
	bool used;
	VAImageFormat format;
	uint16_t width;
	uint16_t height;
	VABufferID buf_id;
	VASurfaceID derived_surface;
};

/* A slice as the application described it, and where its bytes are. */
struct kosm_va_slice {
	VABufferID data;		/* VA_INVALID_ID until the data came */
	uint32_t offset, size;
	uint32_t data_at;		/* H.264: bits, HEVC: bytes from the NAL's start to
					 * the slice data, without emulation prevention */
	uint32_t tile;			/* AV1: its number in the frame */
	uint8_t l0_minus1, l1_minus1;	/* reference index counts */
};

struct kosm_va_context {
	bool used;
	VAConfigID config_id;
	VAProfile profile;
	uint32_t width;
	uint32_t height;
	uint32_t codec;          /* VDEC_CODEC_* */
	bool ten_bit;            /* the open session's output */
	uint32_t granted;        /* the VDEC_FEAT_* the host opened it with */
	uint32_t host_session;   /* session_id on /dev/virtio-ports/com.ruxn.guesthouse.vdec */
	uint64_t next_pts;
	/* The parameter sets the session was sent last. */
	struct bs_writer sent_sps, sent_pps;
	/* AV1: the references the session has. */
	struct kosm_av1 av1;
	/* In-progress picture assembly (vaBeginPicture .. vaEndPicture) */
	VASurfaceID cur_target;
	bool has_pic, has_iq;
	union {
		VAPictureParameterBufferH264 h264;
		VAPictureParameterBufferHEVC hevc;
		VADecPictureParameterBufferVP9 vp9;
		VADecPictureParameterBufferAV1 av1;
	} pic;
	union {
		VAIQMatrixBufferH264 h264;
		VAIQMatrixBufferHEVC hevc;
	} iq;
	struct kosm_va_slice slices[KOSM_VA_MAX_SLICES];
	uint32_t num_slices;
	VABufferID early_data;   /* came before the slices in it (Chromium's AV1) */
	bool bad_picture;        /* more slices than there is room for, or buffers too short */
};

struct kosm_va_driver {
	pthread_mutex_t lock;
	int vdec_fd;
	bool vdec_fresh;	/* just opened: the next session starts the host over */
	/* What the host said of the codecs it is asked for (vdec_ask_host). */
	bool asked;
	uint32_t decodes;	/* one bit for each of kProfiles */
	time_t ask_again;	/* not before, as the last question had no answer */
	struct kosm_gpu gpu;
	uint8_t *scratch;	/* a packed picture on its way through the CPU */
	size_t scratch_size;
	struct kosm_va_config configs[KOSM_VA_MAX_CONFIGS];
	struct kosm_va_context contexts[KOSM_VA_MAX_CONTEXTS];
	struct kosm_va_surface surfaces[KOSM_VA_MAX_SURFACES];
	struct kosm_va_buffer buffers[KOSM_VA_MAX_BUFFERS];
	struct kosm_va_image images[KOSM_VA_MAX_IMAGES];
};

static struct kosm_va_driver *drv_of(VADriverContextP ctx) {
	return ctx ? (struct kosm_va_driver *)ctx->pDriverData : NULL;
}

static struct kosm_va_config *get_config(struct kosm_va_driver *d, VAConfigID id) {
	if (id < KOSM_VA_CONFIG_BASE || id >= KOSM_VA_CONFIG_BASE + KOSM_VA_MAX_CONFIGS) return NULL;
	struct kosm_va_config *c = &d->configs[id - KOSM_VA_CONFIG_BASE];
	return c->used ? c : NULL;
}

static struct kosm_va_context *get_context(struct kosm_va_driver *d, VAContextID id) {
	if (id < KOSM_VA_CONTEXT_BASE || id >= KOSM_VA_CONTEXT_BASE + KOSM_VA_MAX_CONTEXTS) return NULL;
	struct kosm_va_context *c = &d->contexts[id - KOSM_VA_CONTEXT_BASE];
	return c->used ? c : NULL;
}

static struct kosm_va_surface *get_surface(struct kosm_va_driver *d, VASurfaceID id) {
	if (id < KOSM_VA_SURFACE_BASE || id >= KOSM_VA_SURFACE_BASE + KOSM_VA_MAX_SURFACES) return NULL;
	struct kosm_va_surface *s = &d->surfaces[id - KOSM_VA_SURFACE_BASE];
	return s->used ? s : NULL;
}

static struct kosm_va_buffer *get_buffer(struct kosm_va_driver *d, VABufferID id) {
	if (id < KOSM_VA_BUFFER_BASE || id >= KOSM_VA_BUFFER_BASE + KOSM_VA_MAX_BUFFERS) return NULL;
	struct kosm_va_buffer *b = &d->buffers[id - KOSM_VA_BUFFER_BASE];
	return b->used ? b : NULL;
}

static struct kosm_va_image *get_image(struct kosm_va_driver *d, VAImageID id) {
	if (id < KOSM_VA_IMAGE_BASE || id >= KOSM_VA_IMAGE_BASE + KOSM_VA_MAX_IMAGES) return NULL;
	struct kosm_va_image *im = &d->images[id - KOSM_VA_IMAGE_BASE];
	return im->used ? im : NULL;
}

/* =========================================================================
 * Host vdec.sock transport helpers
 * ========================================================================= */

static bool vdec_ensure_fd(struct kosm_va_driver *d) {
	if (d->vdec_fd >= 0) return true;
	const char *path = getenv(KOSM_VDEC_ENV_DEV);
	d->vdec_fd = kosm_vdec_open_dev(path);
	/* Another program may have it for the moment its question takes. */
	for (int i = 0; d->vdec_fd < 0 && errno == EBUSY && i < 10; i++) {
		nanosleep(&(struct timespec){ .tv_nsec = 10000000 }, NULL);
		d->vdec_fd = kosm_vdec_open_dev(path);
	}
	d->vdec_fresh = true;
	/* With no decoder at the other end a write would not return. */
	if (d->vdec_fd >= 0 && !kosm_vdec_wait(d->vdec_fd, POLLOUT, 500)) {
		close(d->vdec_fd);
		d->vdec_fd = -1;
		errno = ENOTCONN;
	}
	return d->vdec_fd >= 0;
}

static void vdec_session_forget(struct kosm_va_context *c) {
	c->host_session = 0;
	bs_free(&c->sent_sps);
	bs_free(&c->sent_pps);
	av1_forget(&c->av1);
}

/* The picture that stayed on the host is there no longer. */
static void surface_lose(struct kosm_va_surface *s) {
	s->lost |= s->has_host_frame;
	s->has_host_frame = false;
}

/* The channel has one owner at a time and what the host kept for this one
 * goes with it: every context starts a session anew. */
static void vdec_close_fd(struct kosm_va_driver *d) {
	if (d->vdec_fd >= 0) {
		close(d->vdec_fd);
		d->vdec_fd = -1;
	}
	for (int i = 0; i < KOSM_VA_MAX_CONTEXTS; i++) vdec_session_forget(&d->contexts[i]);
	for (int i = 0; i < KOSM_VA_MAX_SURFACES; i++) surface_lose(&d->surfaces[i]);
}

/* Gives the channel back when no context has it: another program may decode. */
static void vdec_close_fd_unused(struct kosm_va_driver *d) {
	for (int i = 0; i < KOSM_VA_MAX_CONTEXTS; i++)
		if (d->contexts[i].used) return;
	vdec_close_fd(d);
}

/* The first answer on a channel somebody else had before. What the host still
 * said to them may lie in front of it, cut off anywhere; nothing lies behind
 * it, as nothing else was asked. */
static bool vdec_read_first_ok(int fd, uint64_t nonce, struct vdec_msg_hdr *rsp) {
	uint8_t buf[16384 + sizeof(*rsp)];
	size_t have = 0;
	for (;;) {
		if (!kosm_vdec_wait_readable(fd)) return false;
		ssize_t n = read(fd, buf + have, sizeof(buf) - have);
		if (n < 0 && errno == EINTR) continue;
		if (n <= 0) return false;
		have += (size_t)n;
		if (have < sizeof(*rsp)) continue;
		memcpy(rsp, buf + have - sizeof(*rsp), sizeof(*rsp));
		if (rsp->magic == VDEC_MAGIC && rsp->payload_len == 0 && rsp->pts_lo == (uint32_t)nonce &&
		    rsp->pts_hi == (uint32_t)(nonce >> 32))
			return true;
		memmove(buf, buf + have - sizeof(*rsp), sizeof(*rsp));
		have = sizeof(*rsp);
	}
}

/* Ends the context's session. false: the channel is gone. */
static bool vdec_session_close(struct kosm_va_driver *d, struct kosm_va_context *c) {
	struct vdec_msg_hdr rsp;
	if (c->host_session != 0 && d->vdec_fd >= 0 &&
	    (!kosm_vdec_send_hdr(d->vdec_fd, VDEC_CMD_CLOSE, c->host_session, 0, 0, 0, 0, 0) ||
	     !kosm_vdec_read_all(d->vdec_fd, &rsp, sizeof(rsp))))
		vdec_close_fd(d);
	vdec_session_forget(c);
	return d->vdec_fd >= 0;
}

static bool vdec_session_open(struct kosm_va_driver *d, struct kosm_va_context *c, bool ten_bit) {
	if (c->host_session != 0 && d->vdec_fd >= 0 && c->ten_bit == ten_bit) return true;
	if (!vdec_ensure_fd(d)) return false;
	if (c->host_session != 0 && !vdec_session_close(d, c)) return false;

	/* RESET ends every session of the channel: those of an owner that went
	 * away without a word, and never this driver's own. */
	uint32_t flags = VDEC_OPEN_IOSURFACE;
	uint64_t nonce = 0;
	if (d->vdec_fresh) {
		struct timespec now;
		clock_gettime(CLOCK_MONOTONIC, &now);
		flags |= VDEC_OPEN_RESET;
		nonce = ((uint64_t)getpid() << 40) ^ ((uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec);
	}
	if (ten_bit) flags |= VDEC_OPEN_10BIT;
	struct vdec_msg_hdr rsp;
	if (!kosm_vdec_send_hdr(d->vdec_fd, VDEC_CMD_OPEN, flags, 0, nonce, c->width, c->height, c->codec) ||
	    !(d->vdec_fresh ? vdec_read_first_ok(d->vdec_fd, nonce, &rsp)
			    : kosm_vdec_read_all(d->vdec_fd, &rsp, sizeof(rsp))) ||
	    rsp.magic != VDEC_MAGIC) {
		vdec_close_fd(d);
		return false;
	}
	d->vdec_fresh = false;
	if (rsp.cmd != VDEC_RSP_OK || rsp.session_id == 0) return false;
	c->host_session = rsp.session_id;
	c->ten_bit = ten_bit;
	c->granted = rsp.extra;
	return true;
}

/* Asks the host which of the other codecs it decodes: a session of one opens
 * or does not. The channel is given back unless a context has it. With no
 * answer, as when another program decodes just now, they are not offered: an
 * application then decodes on the CPU, while one that finds out at the first
 * picture may show none. */
static void vdec_ask_host(struct kosm_va_driver *d) {
	struct timespec now;
	clock_gettime(CLOCK_MONOTONIC, &now);
	if (d->asked || now.tv_sec < d->ask_again) return;
	d->ask_again = now.tv_sec + KOSM_VDEC_ASK_AGAIN_S;
	struct kosm_va_context *c = calloc(1, sizeof(*c));
	if (!c) return;
	/* A refusal does not say whose it is, so the channel is started over with
	 * a codec that is always there. After that there is room for a session,
	 * and a no is one to the codec. */
	c->codec = VDEC_CODEC_H264;
	bool well = vdec_ensure_fd(d) && vdec_session_open(d, c, false) && vdec_session_close(d, c);
	uint32_t decodes = 0;
	for (uint32_t i = 0; well && i < KOSM_VA_PROFILES; i++) {
		const struct kosm_va_profile *p = &kProfiles[i];
		if (!codec_is_asked_for(p->codec)) continue;
		c->codec = p->codec;
		if (vdec_session_open(d, c, p->ten_bit) && (!p->ten_bit || (c->granted & VDEC_FEAT_10BIT)))
			decodes |= 1u << i;
		well = vdec_session_close(d, c);
	}
	if (well) {
		d->asked = true;
		d->decodes = decodes;
	}
	free(c);
	vdec_close_fd_unused(d);
}

static bool profile_supported(struct kosm_va_driver *d, const struct kosm_va_profile *p) {
	if (!p) return false;
	if (!codec_is_asked_for(p->codec)) return true;
	vdec_ask_host(d);
	return d->decodes & (1u << (p - kProfiles));
}

static void vdec_host_surface_free(struct kosm_va_driver *d, uint32_t session, uint32_t handle) {
	struct vdec_msg_hdr rsp;
	if (d->vdec_fd < 0) return;
	if (!kosm_vdec_send_hdr(d->vdec_fd, VDEC_CMD_FREE_SURFACE, session, 0, 0, 0, 0, handle) ||
	    !kosm_vdec_read_all(d->vdec_fd, &rsp, sizeof(rsp)) || rsp.magic != VDEC_MAGIC)
		vdec_close_fd(d);
}

static void vdec_surface_release_host(struct kosm_va_driver *d, struct kosm_va_surface *s) {
	if (!s->has_host_frame) return;
	s->has_host_frame = false;
	vdec_host_surface_free(d, s->host_session_id, s->host_surface_handle);
}

static bool vdec_scratch(struct kosm_va_driver *d, size_t size) {
	if (d->scratch_size >= size) return true;
	uint8_t *p = realloc(d->scratch, size);
	if (!p) return false;
	d->scratch = p;
	d->scratch_size = size;
	return true;
}

/* Reads a message's payload: into the scratch buffer, or nowhere. */
static bool vdec_take_payload(struct kosm_va_driver *d, uint32_t len, bool keep) {
	if (len <= VDEC_MAX_FRAME && vdec_scratch(d, keep ? len : 4096)) {
		if (keep) return kosm_vdec_read_all(d->vdec_fd, d->scratch, len);
		while (len > 0) {
			uint32_t part = len > 4096 ? 4096 : len;
			if (!kosm_vdec_read_all(d->vdec_fd, d->scratch, part)) return false;
			len -= part;
		}
		return true;
	}
	return false;
}

/* A picture of the helper's into the scratch buffer, packed. */
static bool vdec_read_host_surface(struct kosm_va_driver *d, uint32_t session, uint32_t handle,
				   struct vdec_msg_hdr *frame) {
	if (d->vdec_fd < 0) return false;
	if (!kosm_vdec_send_hdr(d->vdec_fd, VDEC_CMD_READ_SURFACE, session, 0, 0, 0, 0, handle)) {
		vdec_close_fd(d);
		return false;
	}
	bool got = false;
	for (;;) {
		struct vdec_msg_hdr rsp;
		if (!kosm_vdec_read_all(d->vdec_fd, &rsp, sizeof(rsp)) || rsp.magic != VDEC_MAGIC ||
		    !vdec_take_payload(d, rsp.payload_len, rsp.cmd == VDEC_RSP_FRAME)) {
			vdec_close_fd(d);
			return false;
		}
		if (rsp.cmd == VDEC_RSP_FRAME) {
			*frame = rsp;
			got = true;
		} else {
			return got && rsp.cmd == VDEC_RSP_DONE;
		}
	}
}

#endif /* KOSM_VDEC_IO_H */
