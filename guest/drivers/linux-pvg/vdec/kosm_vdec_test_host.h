/* SPDX-License-Identifier: MIT */
/*
 * What the driver asks a host and makes of its answers. The host is a process
 * of its own that knows as much as a check gives it. Part of kosm_vdec_test.c.
 */
#ifndef KOSM_VDEC_TEST_HOST_H
#define KOSM_VDEC_TEST_HOST_H

/* What a host knows, and what it says of a picture. */
struct fake_host {
	uint32_t codecs;	/* a bit each */
	uint32_t features;	/* granted of those asked for */
	uint32_t w, h;
	/* Places for pictures, up to 4. With them all taken a picture gets the
	 * oldest one's and its handle, and the n-th is n brighter than the
	 * first. 0: one place, and every picture is the same. */
	uint32_t places;
};

static const uint8_t kFrame[] = { 0x82, 0x49, 0x83, 0x42, 0, 0, 1, 0, 0, 3, 0xc0 };

static uint8_t fake_sample(uint32_t row, uint32_t col) { return (uint8_t)(row * 7u + col * 3u + 1u); }

static bool fake_pixels(int fd, const struct fake_host *host, uint32_t sid, uint32_t number) {
	const uint32_t row = kosm_vdec_chroma_row(host->w), bytes = (uint32_t)kosm_vdec_packed(host->w, host->h, 1);
	uint8_t line[256];
	bool ok = kosm_vdec_send_hdr(fd, VDEC_RSP_FRAME, sid, bytes, 0, host->w, host->h, 0);
	for (uint32_t y = 0; ok && y < host->h + (host->h + 1u) / 2u; y++) {
		for (uint32_t x = 0; x < row; x++) line[x] = (uint8_t)(fake_sample(y, x) + number);
		ok = kosm_vdec_write_all(fd, line, y < host->h ? host->w : row);
	}
	return ok;
}

static void fake_host_serve(int fd, const struct fake_host *host) {
	struct vdec_msg_hdr q;
	uint8_t unit[64];
	uint32_t pictures = 0, held[4] = { 0 };	/* which one is in a place, from 1 */
	while (kosm_vdec_read_all(fd, &q, sizeof(q)) && q.payload_len <= sizeof(unit) &&
	       (!q.payload_len || kosm_vdec_read_all(fd, unit, q.payload_len))) {
		uint32_t cmd = VDEC_RSP_DONE, sid = q.session_id, extra = 0;
		uint64_t pts = 0;
		if (q.cmd == VDEC_CMD_OPEN) {
			const bool known = q.extra < 32 && (host->codecs & (1u << q.extra));
			cmd = known ? VDEC_RSP_OK : VDEC_RSP_ERR;
			sid = known ? 1 : 0;
			extra = known ? q.session_id & host->features : 1;
			/* As the real one: a refusal does not repeat the time. */
			pts = known ? ((uint64_t)q.pts_hi << 32) | q.pts_lo : 0;
		} else if (q.cmd == VDEC_CMD_DECODE) {
			const uint32_t place = pictures % (host->places ? host->places : 1);
			struct vdec_surface_meta meta = {
				.surface_handle = 5 + place, .width = host->w, .height = host->h, .fourcc = VDEC_FOURCC_NV12,
			};
			/* The VP9 frame of the test below, or any unit of AV1. */
			const bool same = (q.payload_len == sizeof(kFrame) && !memcmp(unit, kFrame, sizeof(kFrame))) ||
					  unit[0] == 0x0a;
			if (same) held[place] = ++pictures;
			if (same && (!kosm_vdec_send_hdr(fd, VDEC_RSP_SURFACE, sid, sizeof(meta), 0, 0, 0, 5) ||
				     !kosm_vdec_write_all(fd, &meta, sizeof(meta))))
				return;
			if (!same) cmd = VDEC_RSP_ERR;
		} else if (q.cmd == VDEC_CMD_FREE_SURFACE && q.extra - 5 < 4) {
			held[q.extra - 5] = 0;
		} else if (q.cmd == VDEC_CMD_READ_SURFACE) {
			const uint32_t number = q.extra - 5 < 4 ? held[q.extra - 5] : 0;
			if (!number) cmd = VDEC_RSP_ERR;
			else if (!fake_pixels(fd, host, sid, host->places ? number - 1 : 0)) return;
		}
		if (!kosm_vdec_send_hdr(fd, cmd, sid, 0, pts, 0, 0, extra)) return;
	}
}

static pid_t fake_host_start(const struct fake_host *host, char *path, size_t size) {
	static unsigned number;
	snprintf(path, size, "/tmp/kosm-vdec-test-%d-%u", (int)getpid(), number++);
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", path);
	int ls = socket(AF_UNIX, SOCK_STREAM, 0);
	if (ls < 0 || bind(ls, (struct sockaddr *)&addr, sizeof(addr)) || listen(ls, 64)) abort();
	pid_t child = fork();
	if (child == 0) {
		for (;;) {
			const int fd = accept(ls, NULL, NULL);
			/* macOS says so of one that has closed again already. */
			if (fd < 0 && (errno == ECONNABORTED || errno == EINTR)) continue;
			if (fd < 0) _exit(0);
			fake_host_serve(fd, host);
			close(fd);
		}
	}
	close(ls);
	setenv(KOSM_VDEC_ENV_DEV, path, 1);
	return child;
}

static void fake_host_end(pid_t child, const char *path) {
	kill(child, SIGKILL);
	(void)waitpid(child, NULL, 0);
	unlink(path);
}

static bool offered(VADriverContextP ctx, VAProfile profile) {
	VAProfile list[KOSM_VA_PROFILES];
	int n = 0;
	CHECK(kosm_QueryConfigProfiles(ctx, list, &n) == VA_STATUS_SUCCESS);
	bool listed = false;
	for (int i = 0; i < n; i++) listed |= list[i] == profile;
	VAConfigID id;
	const VAStatus made = kosm_CreateConfig(ctx, profile, VAEntrypointVLD, NULL, 0, &id);
	CHECK(made == (listed ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_UNSUPPORTED_PROFILE));
	if (made == VA_STATUS_SUCCESS) CHECK(kosm_DestroyConfig(ctx, id) == VA_STATUS_SUCCESS);
	return listed;
}

/* A codec is offered when the host says that it has it, and only then. */
static void only_what_the_host_decodes_is_offered(void) {
	const uint32_t old = 1u << VDEC_CODEC_H264 | 1u << VDEC_CODEC_HEVC, some = old | 1u << VDEC_CODEC_VP9;
	const uint32_t all = some | 1u << VDEC_CODEC_AV1;
	const struct {
		struct fake_host host;
		bool there, vp9, vp9_10, av1;
	} kinds[] = {
		{ { .codecs = old, .features = ~0u }, true, false, false, false },
		{ { .codecs = some, .features = ~0u }, true, true, true, false },
		{ { .codecs = all, .features = ~0u }, true, true, true, true },
		{ { .codecs = all, .features = ~VDEC_FEAT_10BIT }, true, true, false, false },
		{ { .codecs = all }, false, false, false, false },	/* the helper is not there */
	};
	for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		char path[80];
		pid_t child = fake_host_start(&kinds[i].host, path, sizeof(path));
		if (!kinds[i].there) unlink(path);
		struct VADriverVTable table;
		struct VADriverContext ctx;
		memset(&table, 0, sizeof(table));
		memset(&ctx, 0, sizeof(ctx));
		ctx.vtable = &table;
		CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
		struct timespec from, to;
		clock_gettime(CLOCK_MONOTONIC, &from);
		CHECK(offered(&ctx, VAProfileVP9Profile0) == kinds[i].vp9);
		CHECK(offered(&ctx, VAProfileVP9Profile2) == kinds[i].vp9_10);
		CHECK(offered(&ctx, VAProfileAV1Profile0) == kinds[i].av1);
		CHECK(offered(&ctx, VAProfileH264High) && offered(&ctx, VAProfileHEVCMain10));
		/* A no is an answer: nobody waits for the time it takes to give up. */
		clock_gettime(CLOCK_MONOTONIC, &to);
		CHECK(to.tv_sec - from.tv_sec < 2);
		/* The channel is free for the next program. */
		CHECK(drv_of(&ctx)->vdec_fd < 0);
		CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
		fake_host_end(child, path);
	}
}

/* A VP9 frame goes out as it came, and its picture of odd sides comes back whole. */
static void a_vp9_frame_goes_out_as_it_is(void) {
	const struct fake_host host = {
		.codecs = 1u << VDEC_CODEC_H264 | 1u << VDEC_CODEC_VP9, .features = ~0u, .w = 67, .h = 65,
	};
	char path[80];
	pid_t child = fake_host_start(&host, path, sizeof(path));
	struct VADriverVTable table;
	struct VADriverContext ctx;
	memset(&table, 0, sizeof(table));
	memset(&ctx, 0, sizeof(ctx));
	ctx.vtable = &table;
	CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
	VAConfigID config;
	VAContextID context;
	VASurfaceID surface;
	CHECK(kosm_CreateConfig(&ctx, VAProfileVP9Profile0, VAEntrypointVLD, NULL, 0, &config) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateSurfaces(&ctx, 67, 65, VA_RT_FORMAT_YUV420, 1, &surface) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateContext(&ctx, config, 67, 65, 0, &surface, 1, &context) == VA_STATUS_SUCCESS);

	VADecPictureParameterBufferVP9 pic;
	memset(&pic, 0, sizeof(pic));
	uint8_t data[4 + sizeof(kFrame)] = { 0xff, 0xff, 0xff, 0xff };
	memcpy(data + 4, kFrame, sizeof(kFrame));
	/* Right; two slices; more bytes than there are; an offset past the end; none. */
	const struct {
		uint32_t offset, size;
		unsigned count;
		bool good;
	} kinds[] = {
		{ 4, sizeof(kFrame), 1, true },
		{ 4, sizeof(kFrame), 2, false },
		{ 4, sizeof(kFrame) + 1, 1, false },
		{ 0xfffffff0u, 0x20, 1, false },
		{ 4, 0, 1, false },
		{ 4, sizeof(kFrame), 1, true },
	};
	for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		VASliceParameterBufferVP9 slice[2];
		memset(slice, 0, sizeof(slice));
		for (int k = 0; k < 2; k++) {
			slice[k].slice_data_offset = kinds[i].offset;
			slice[k].slice_data_size = kinds[i].size;
		}
		VABufferID b[3];
		CHECK(!kosm_CreateBuffer(&ctx, context, VAPictureParameterBufferType, sizeof(pic), 1, &pic, &b[0]));
		CHECK(!kosm_CreateBuffer(&ctx, context, VASliceParameterBufferType, sizeof(slice[0]), kinds[i].count,
					 slice, &b[1]));
		CHECK(!kosm_CreateBuffer(&ctx, context, VASliceDataBufferType, sizeof(data), 1, data, &b[2]));
		CHECK(kosm_BeginPicture(&ctx, context, surface) == VA_STATUS_SUCCESS);
		CHECK(kosm_RenderPicture(&ctx, context, b, 3) == VA_STATUS_SUCCESS);
		const VAStatus end = kosm_EndPicture(&ctx, context);
		CHECK(end == (kinds[i].good ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_DECODING_ERROR));
		for (int k = 0; k < 3; k++) CHECK(kosm_DestroyBuffer(&ctx, b[k]) == VA_STATUS_SUCCESS);
	}

	VAImage image;
	uint8_t *at = NULL;
	CHECK(kosm_DeriveImage(&ctx, surface, &image) == VA_STATUS_SUCCESS);
	CHECK(kosm_MapBuffer(&ctx, image.buf, (void **)&at) == VA_STATUS_SUCCESS);
	unsigned wrong = 0;
	for (uint32_t y = 0; at && y < 65 + 33; y++) {
		const uint8_t *row = y < 65 ? at + image.offsets[0] + (size_t)y * image.pitches[0]
					    : at + image.offsets[1] + (size_t)(y - 65) * image.pitches[1];
		for (uint32_t x = 0; x < (y < 65 ? 67u : 68u); x++) wrong += row[x] != fake_sample(y, x);
	}
	CHECK(at && wrong == 0);
	CHECK(kosm_DestroyImage(&ctx, image.image_id) == VA_STATUS_SUCCESS);
	CHECK(kosm_DestroySurfaces(&ctx, &surface, 1) == VA_STATUS_SUCCESS);
	CHECK(kosm_DestroyContext(&ctx, context) == VA_STATUS_SUCCESS);
	CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
	fake_host_end(child, path);
}

static VAStatus decode_vp9_frame(VADriverContextP ctx, VAContextID context, VASurfaceID surface) {
	VADecPictureParameterBufferVP9 pic;
	VASliceParameterBufferVP9 slice;
	uint8_t data[sizeof(kFrame)];
	memset(&pic, 0, sizeof(pic));
	memset(&slice, 0, sizeof(slice));
	slice.slice_data_size = sizeof(kFrame);
	memcpy(data, kFrame, sizeof(kFrame));
	VABufferID b[3];
	CHECK(!kosm_CreateBuffer(ctx, context, VAPictureParameterBufferType, sizeof(pic), 1, &pic, &b[0]));
	CHECK(!kosm_CreateBuffer(ctx, context, VASliceParameterBufferType, sizeof(slice), 1, &slice, &b[1]));
	CHECK(!kosm_CreateBuffer(ctx, context, VASliceDataBufferType, sizeof(data), 1, data, &b[2]));
	CHECK(kosm_BeginPicture(ctx, context, surface) == VA_STATUS_SUCCESS);
	CHECK(kosm_RenderPicture(ctx, context, b, 3) == VA_STATUS_SUCCESS);
	const VAStatus end = kosm_EndPicture(ctx, context);
	for (int k = 0; k < 3; k++) CHECK(kosm_DestroyBuffer(ctx, b[k]) == VA_STATUS_SUCCESS);
	return end;
}

/* As many videos as the host has decoders for, each with its surfaces, and no more. */
static void videos_beyond_the_budget_are_refused_at_once(void) {
	const struct fake_host host = { .codecs = 1u << VDEC_CODEC_H264, .features = ~0u };
	const struct {
		int w, h, most;
	} kinds[] = { { 7680, 4320, 2 }, { 3840, 2160, 8 }, { 1920, 1088, KOSM_VA_MAX_CONTEXTS } };
	char path[80];
	pid_t child = fake_host_start(&host, path, sizeof(path));
	struct VADriverVTable table;
	struct VADriverContext ctx;
	memset(&table, 0, sizeof(table));
	memset(&ctx, 0, sizeof(ctx));
	ctx.vtable = &table;
	CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
	VAConfigID config;
	CHECK(kosm_CreateConfig(&ctx, VAProfileH264High, VAEntrypointVLD, NULL, 0, &config) == VA_STATUS_SUCCESS);
	for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		VAContextID c[KOSM_VA_MAX_CONTEXTS], more;
		static VASurfaceID s[KOSM_VA_MAX_CONTEXTS][32];
		for (int k = 0; k < kinds[i].most; k++) {
			CHECK(!kosm_CreateContext(&ctx, config, kinds[i].w, kinds[i].h, 0, NULL, 0, &c[k]));
			CHECK(!kosm_CreateSurfaces(&ctx, kinds[i].w, kinds[i].h, VA_RT_FORMAT_YUV420, 32, s[k]));
		}
		CHECK(kosm_CreateContext(&ctx, config, kinds[i].w, kinds[i].h, 0, NULL, 0, &more) != VA_STATUS_SUCCESS);
		/* One ends, and there is room again. */
		CHECK(kosm_DestroyContext(&ctx, c[0]) == VA_STATUS_SUCCESS);
		CHECK(!kosm_CreateContext(&ctx, config, kinds[i].w, kinds[i].h, 0, NULL, 0, &c[0]));
		for (int k = 0; k < kinds[i].most; k++) {
			CHECK(kosm_DestroyContext(&ctx, c[k]) == VA_STATUS_SUCCESS);
			CHECK(kosm_DestroySurfaces(&ctx, s[k], 32) == VA_STATUS_SUCCESS);
		}
	}
	/* A program with a config for every video hears of it there: eight, and one
	 * of HEVC, however small they are now. Two of 8K leave room for none. */
	VAConfigID each[7], more;
	VAContextID small, large[2];
	for (int k = 0; k < 7; k++)
		CHECK(!kosm_CreateConfig(&ctx, VAProfileH264High, VAEntrypointVLD, NULL, 0, &each[k]));
	CHECK(!kosm_CreateContext(&ctx, each[0], 640, 360, 0, NULL, 0, &small));
	CHECK(kosm_CreateConfig(&ctx, VAProfileH264High, VAEntrypointVLD, NULL, 0, &more) == VA_STATUS_ERROR_HW_BUSY);
	CHECK(!kosm_CreateConfig(&ctx, VAProfileHEVCMain, VAEntrypointVLD, NULL, 0, &more));
	CHECK(!kosm_DestroyConfig(&ctx, more) && !kosm_DestroyContext(&ctx, small));
	for (int k = 1; k < 7; k++) CHECK(!kosm_DestroyConfig(&ctx, each[k]));
	CHECK(!kosm_CreateConfig(&ctx, VAProfileH264High, VAEntrypointVLD, NULL, 0, &more) && !kosm_DestroyConfig(&ctx, more));
	for (int k = 0; k < 2; k++) CHECK(!kosm_CreateContext(&ctx, k ? each[0] : config, 7680, 4320, 0, NULL, 0, &large[k]));
	CHECK(kosm_CreateConfig(&ctx, VAProfileH264High, VAEntrypointVLD, NULL, 0, &more) == VA_STATUS_ERROR_HW_BUSY);
	CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
	fake_host_end(child, path);
}

/* What the driver says is the largest picture has a buffer the kernel makes. */
static void the_largest_picture_has_a_surface(void) {
	struct kosm_va_driver *d = calloc(1, sizeof(*d));
	if (!d) abort();
	kosm_gpu_init(&d->gpu);
	d->gpu.tried = true;	/* no device is looked for: with memory, and without */
	for (size_t i = 0; i < 2 * KOSM_VA_PROFILES; i++) {
		const struct kosm_va_profile *p = &kProfiles[i / 2];
		uint32_t w, h;
		d->gpu.buffers = i & 1u;
		picture_limits(d, p, &w, &h);
		if (!d->gpu.buffers) {
			CHECK(w == VDEC_MAX_SIDE && h == VDEC_MAX_SIDE);
			continue;
		}
		const uint32_t cpp = p->ten_bit ? 2 : 1;
		struct kosm_frame_buffer fb;
		const uint32_t rows = kosm_gpu_frame_layout(&fb, w, h, cpp);
		CHECK(fb.pitch / 4u <= 8192 && rows <= 8192 && (uint64_t)fb.pitch * rows <= 64u << 20);
		CHECK(w >= 5120 && h >= 3840);	/* 5K, and 4K upright */
	}
	free(d);
}

/* The fake host's picture, from 0, that vaGetImage gives for the surface; -1 for an error. */
static int picture_of(VADriverContextP ctx, VASurfaceID surface) {
	VAImageFormat format = kImageFormats[0];
	VAImage image;
	uint8_t *at = NULL;
	CHECK(kosm_CreateImage(ctx, &format, 64, 64, &image) == VA_STATUS_SUCCESS);
	const VAStatus got = kosm_GetImage(ctx, surface, 0, 0, 64, 64, image.image_id);
	CHECK(kosm_MapBuffer(ctx, image.buf, (void **)&at) == VA_STATUS_SUCCESS);
	const int number = (uint8_t)(at[image.pitches[0] + 1] - fake_sample(1, 1));
	CHECK(kosm_DestroyImage(ctx, image.image_id) == VA_STATUS_SUCCESS);
	return got == VA_STATUS_SUCCESS ? number : -1;
}

/* The host keeps so many pictures and no more. What a surface shows is its own, or nothing. */
static void a_surface_has_its_own_picture_or_none(void) {
	const struct fake_host host = {
		.codecs = 1u << VDEC_CODEC_H264 | 1u << VDEC_CODEC_VP9, .features = ~0u, .w = 64, .h = 64, .places = 3,
	};
	char path[80];
	pid_t child = fake_host_start(&host, path, sizeof(path));
	struct VADriverVTable table;
	struct VADriverContext ctx;
	memset(&table, 0, sizeof(table));
	memset(&ctx, 0, sizeof(ctx));
	ctx.vtable = &table;
	CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
	/* With the pvg driver the surfaces have memory and lose nothing. */
	const bool own = kosm_gpu_open(&drv_of(&ctx)->gpu);
	VAConfigID config;
	VAContextID context;
	VASurfaceID s[5];
	CHECK(kosm_CreateConfig(&ctx, VAProfileVP9Profile0, VAEntrypointVLD, NULL, 0, &config) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateSurfaces(&ctx, 64, 64, VA_RT_FORMAT_YUV420, 5, s) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateContext(&ctx, config, 64, 64, 0, s, 5, &context) == VA_STATUS_SUCCESS);
	for (int i = 0; i < 5; i++) CHECK(decode_vp9_frame(&ctx, context, s[i]) == VA_STATUS_SUCCESS);
	/* The fourth took the first one's place, the fifth the second's. */
	for (int i = 0; i < 5; i++) CHECK(picture_of(&ctx, s[i]) == (own || i >= 2 ? i : -1));
	/* Nor does the first give that place back when it goes. */
	CHECK(kosm_DestroySurfaces(&ctx, &s[0], 1) == VA_STATUS_SUCCESS);
	CHECK(picture_of(&ctx, s[3]) == 3);
	/* Used again, it has a picture again. */
	CHECK(decode_vp9_frame(&ctx, context, s[1]) == VA_STATUS_SUCCESS);
	CHECK(own || picture_of(&ctx, s[1]) == 5);
	CHECK(picture_of(&ctx, s[4]) == 4);
	/* The host goes, and its pictures with it. */
	fake_host_end(child, path);
	CHECK(decode_vp9_frame(&ctx, context, s[2]) != VA_STATUS_SUCCESS);
	for (int i = 1; i < 5; i++) CHECK(own || picture_of(&ctx, s[i]) == -1);
	CHECK(kosm_DestroyContext(&ctx, context) == VA_STATUS_SUCCESS);
	CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
}

/* Whether the fake host's picture is in the surface: in its memory, or known
 * to be on the host where there is no such memory. */
static bool has_picture(struct kosm_va_driver *d, VASurfaceID id) {
	struct kosm_va_surface *s = get_surface(d, id);
	if (!s->frame.handle) return s->has_host_frame;
	const uint8_t *at = kosm_gpu_frame_map(&d->gpu, &s->frame);
	return at && at[s->frame.pitch + 1u] == fake_sample(1, 1) &&
	       at[s->frame.uv_offset + 5u] == fake_sample(s->height, 5);
}

static VAStatus surface_from(VADriverContextP ctx, VASurfaceAttribExternalBuffers *ext, unsigned attributes,
			     VASurfaceID *id) {
	VASurfaceAttrib how[2];
	memset(how, 0, sizeof(how));
	how[0].type = VASurfaceAttribMemoryType;
	how[0].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME;
	how[1].type = VASurfaceAttribExternalBufferDescriptor;
	how[1].value.value.p = ext;
	return kosm_CreateSurfaces2(ctx, VA_RT_FORMAT_YUV420, 128, 96, id, 1, how, attributes);
}

/* A surface's memory comes back from the application, and no other does. */
static void surfaces_come_back(VADriverContextP ctx, VASurfaceID *surface) {
	const VAStatus refused = VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;
	uintptr_t fd = 0;
	VASurfaceAttribExternalBuffers ext = { .pixel_format = VA_FOURCC_NV12, .width = 128, .height = 96,
					       .num_planes = 2, .buffers = &fd, .num_buffers = 1 };
	VASurfaceID id = 0;
	CHECK(surface_from(ctx, &ext, 1, &id) == refused && surface_from(ctx, &ext, 2, &id) == refused);
	if (!kosm_gpu_open(&drv_of(ctx)->gpu)) return;	/* needs the pvg driver */
	VADRMPRIMESurfaceDescriptor desc;
	CHECK(kosm_ExportSurfaceHandle(ctx, *surface, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, 0, &desc) ==
	      VA_STATUS_SUCCESS);
	fd = (uintptr_t)desc.objects[0].fd;
	ext.pitches[0] = desc.layers[0].pitch[0];
	ext.pitches[1] = desc.layers[1].pitch[0];
	ext.offsets[1] = desc.layers[1].offset[0];
	CHECK(surface_from(ctx, &ext, 2, &id) == refused);	/* the first is still there, */
	CHECK(kosm_gpu_frame_map(&drv_of(ctx)->gpu, &get_surface(drv_of(ctx), *surface)->frame) != NULL);
	CHECK(kosm_DestroySurfaces(ctx, surface, 1) == VA_STATUS_SUCCESS);
	ext.offsets[1] += 256;
	CHECK(surface_from(ctx, &ext, 2, &id) == refused);	/* not laid out like this, */
	ext.offsets[1] -= 256;
	CHECK(surface_from(ctx, &ext, 2, surface) == VA_STATUS_SUCCESS);
	close(desc.objects[0].fd);
}

/* AV1 as Chromium hands it over: the data first, then a buffer for every tile;
 * and with film grain, where the picture goes to the surface that is shown. */
static void an_av1_frame_finds_its_tiles_and_its_surface(void) {
	const struct fake_host host = {
		.codecs = 1u << VDEC_CODEC_H264 | 1u << VDEC_CODEC_AV1, .features = ~0u, .w = 128, .h = 96,
	};
	char path[80];
	pid_t child = fake_host_start(&host, path, sizeof(path));
	struct VADriverVTable table;
	struct VADriverContext ctx;
	memset(&table, 0, sizeof(table));
	memset(&ctx, 0, sizeof(ctx));
	ctx.vtable = &table;
	CHECK(kosm_driver_init(&ctx) == VA_STATUS_SUCCESS);
	VAConfigID config;
	VAContextID context;
	VASurfaceID surface[3];
	CHECK(kosm_CreateConfig(&ctx, VAProfileAV1Profile0, VAEntrypointVLD, NULL, 0, &config) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateSurfaces(&ctx, 128, 96, VA_RT_FORMAT_YUV420, 2, surface) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateSurfaces(&ctx, 127, 96, VA_RT_FORMAT_YUV420, 1, &surface[2]) == VA_STATUS_SUCCESS);
	CHECK(kosm_CreateContext(&ctx, config, 128, 96, 0, surface, 2, &context) == VA_STATUS_SUCCESS);
	surfaces_come_back(&ctx, &surface[0]);
	/* Right; with grain; the second tile twice; one past the end; a surface too small. */
	for (int kind = 0; kind < 5; kind++) {
		VADecPictureParameterBufferAV1 p;
		av1_plain(&p, AV1_KEY, true);
		p.current_frame = kind == 4 ? surface[2] : surface[0];
		p.current_display_picture = kind == 1 ? surface[1] : VA_INVALID_SURFACE;
		p.seq_info_fields.fields.film_grain_params_present = 1;
		p.film_grain_info.film_grain_info_fields.bits.apply_grain = kind == 1;
		p.tile_cols = 2;
		uint8_t data[16] = { 0 };
		VABufferID b[4];
		CHECK(!kosm_CreateBuffer(&ctx, context, VAPictureParameterBufferType, sizeof(p), 1, &p, &b[0]));
		CHECK(!kosm_CreateBuffer(&ctx, context, VASliceDataBufferType, sizeof(data), 1, data, &b[1]));
		for (uint16_t t = 0; t < 2; t++) {
			VASliceParameterBufferAV1 s;
			memset(&s, 0, sizeof(s));
			s.slice_data_offset = 3u + 6u * t;
			s.slice_data_size = kind == 3 && t ? 8 : 6;
			s.tile_column = kind == 2 ? 1 : t;
			CHECK(!kosm_CreateBuffer(&ctx, context, VASliceParameterBufferType, sizeof(s), 1, &s, &b[2 + t]));
		}
		CHECK(kosm_BeginPicture(&ctx, context, p.current_frame) == VA_STATUS_SUCCESS);
		CHECK(kosm_RenderPicture(&ctx, context, b, 4) == VA_STATUS_SUCCESS);
		CHECK(kosm_EndPicture(&ctx, context) == (kind < 2 ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_DECODING_ERROR));
		if (kind < 2) CHECK(has_picture(drv_of(&ctx), surface[kind]));
		if (kind == 0) CHECK(!has_picture(drv_of(&ctx), surface[1]));
		for (int k = 0; k < 4; k++) CHECK(kosm_DestroyBuffer(&ctx, b[k]) == VA_STATUS_SUCCESS);
	}
	CHECK(kosm_DestroyContext(&ctx, context) == VA_STATUS_SUCCESS);
	CHECK(kosm_Terminate(&ctx) == VA_STATUS_SUCCESS);
	fake_host_end(child, path);
}

#endif
