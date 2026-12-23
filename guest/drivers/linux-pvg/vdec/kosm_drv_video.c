/* SPDX-License-Identifier: MIT */
/*
 * kosm_drv_video.c — Linux VA-API hardware video decode driver for Kosmodrom
 * (kosm_drv_video.so).
 *
 *   VA-API app (Chromium, mpv, FFmpeg, GStreamer)
 *     -> picture, matrix and slice buffers
 *     -> the stream put together again (kosm_vdec_picture.h)
 *     -> /dev/virtio-ports/com.ruxn.guesthouse.vdec
 *     -> Mac guesthouse-vdec: VideoToolbox, the picture an IOSurface
 *     -> Mac guesthouse-pvg-host: known to Kosmodrom by a handle
 *     -> a blit of the Mac's GPU into the VA surface's own memory
 *        (kosm_vdec_gpu.h)
 *     -> vaExportSurfaceHandle (DRM_PRIME_2): that memory as a linear dma-buf,
 *        the same one for as long as the surface lives
 *     -> vaDeriveImage / vaGetImage: read from it.
 * With an older kernel driver there is no such memory: no export, and images
 * are read from the host.
 */
#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#ifdef KOSM_VDEC_USE_STUB_VA
#include "va_compat.h"
#else
#include <drm/drm.h>
#include <drm/drm_fourcc.h>
#include <va/va.h>
#include <va/va_backend.h>
#include <va/va_drmcommon.h>
#include <va/va_version.h>
#include "../uapi/pvg_drm.h"
#endif

#include "kosm_vdec_proto.h"

#ifndef VA_FOURCC_P010
#define VA_FOURCC_P010 0x30313050u
#endif
#ifndef DRM_FORMAT_GR1616
#define DRM_FORMAT_GR1616 0x32335247u
#endif
#ifndef DRM_FORMAT_R16
#define DRM_FORMAT_R16 0x20363152u
#endif

#define KOSM_VA_VENDOR "Kosmodrom VideoToolbox VA-API Driver 0.2"

#include "kosm_vdec_bitstream.h"
#include "kosm_vdec_slice.h"
#include "kosm_vdec_av1.h"
#include "kosm_vdec_gpu.h"
#include "kosm_vdec_io.h"

/* =========================================================================
 * VA-API VTable implementation
 * ========================================================================= */

/* The profile's entry when the host decodes it. */
static const struct kosm_va_profile *profile_find(struct kosm_va_driver *d, VAProfile profile) {
	const struct kosm_va_profile *p = profile_of(profile);
	if (!d) return NULL;
	pthread_mutex_lock(&d->lock);
	if (!profile_supported(d, p)) p = NULL;
	pthread_mutex_unlock(&d->lock);
	return p;
}

static VAStatus kosm_QueryConfigProfiles(VADriverContextP ctx, VAProfile *profile_list, int *num_profiles) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !profile_list || !num_profiles) return VA_STATUS_ERROR_INVALID_PARAMETER;
	int n = 0;
	for (size_t i = 0; i < KOSM_VA_PROFILES; i++)
		if (profile_find(d, kProfiles[i].profile)) profile_list[n++] = kProfiles[i].profile;
	*num_profiles = n;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_QueryConfigEntrypoints(VADriverContextP ctx, VAProfile profile,
					    VAEntrypoint *entrypoint_list, int *num_entrypoints) {
	if (!entrypoint_list || !num_entrypoints) return VA_STATUS_ERROR_INVALID_PARAMETER;
	if (!profile_find(drv_of(ctx), profile)) return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	entrypoint_list[0] = VAEntrypointVLD;
	*num_entrypoints = 1;
	return VA_STATUS_SUCCESS;
}

/* The largest picture whose surface gets memory: the kernel driver makes
 * buffers of 8192 rows of both planes and 64 MiB at most (PVG_MAX_SIDE and
 * PVG_SURFACE_MAX_BYTES in ../driver/pvg.h). A browser asks once and decodes
 * larger videos itself. One that finds out in the middle of a video, when a
 * site goes over to 8K, shows an error instead. So a profile that may have 10
 * bits, as AV1's one does, ends where those do: with 5120x2880 and what is
 * upright up to 3840, and not with 7680x4320. Without such memory pictures
 * stay with the host, which has no such limit. */
static void picture_limits(struct kosm_va_driver *d, const struct kosm_va_profile *p, uint32_t *w, uint32_t *h) {
	*w = *h = VDEC_MAX_SIDE;
	if (!kosm_gpu_open(&d->gpu)) return;
	if (p->ten_bit) *w = 5120;
	*h = p->ten_bit ? 4368 : 5460;
}

static VAStatus kosm_GetConfigAttributes(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
					 VAConfigAttrib *attrib_list, int num_attribs) {
	const struct kosm_va_profile *p = profile_find(drv_of(ctx), profile);
	if (!p) return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	if (entrypoint != VAEntrypointVLD) return VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT;
	struct kosm_va_driver *d = drv_of(ctx);
	uint32_t max_w, max_h;
	pthread_mutex_lock(&d->lock);
	picture_limits(d, p, &max_w, &max_h);
	pthread_mutex_unlock(&d->lock);
	for (int i = 0; i < num_attribs; i++) {
		switch (attrib_list[i].type) {
		case VAConfigAttribRTFormat:
			attrib_list[i].value = p->ten_bit
				? (VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_YUV420_10)
				: VA_RT_FORMAT_YUV420;
			break;
		case VAConfigAttribDecSliceMode:
			attrib_list[i].value = VA_DEC_SLICE_MODE_NORMAL;
			break;
		case VAConfigAttribMaxPictureWidth:
			attrib_list[i].value = max_w;
			break;
		case VAConfigAttribMaxPictureHeight:
			attrib_list[i].value = max_h;
			break;
		default:
			attrib_list[i].value = VA_ATTRIB_NOT_SUPPORTED;
			break;
		}
	}
	return VA_STATUS_SUCCESS;
}

/* Whether the host has a decoder left for one more video, also when that one
 * and those there are go over to 4K. Chromium makes a config whenever a video
 * begins or a site changes its size, and takes its own decoder when it gets
 * none. Refused later, by vaCreateContext, a video that already played ends
 * with an error. */
static bool config_has_room(const struct kosm_va_driver *d) {
	uint64_t area = KOSM_VDEC_CONFIG_AREA;
	for (uint32_t i = 0; i < KOSM_VA_MAX_CONFIGS; i++) {
		uint64_t of_this = 0;
		if (!d->configs[i].used) continue;
		for (int k = 0; k < KOSM_VA_MAX_CONTEXTS; k++) {
			const struct kosm_va_context *c = &d->contexts[k];
			if (c->used && c->config_id == KOSM_VA_CONFIG_BASE + i) of_this += (uint64_t)c->width * c->height;
		}
		area += of_this > KOSM_VDEC_CONFIG_AREA ? of_this : KOSM_VDEC_CONFIG_AREA;
	}
	return area <= KOSM_VDEC_MAX_AREA;
}

static VAStatus kosm_CreateConfig(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
				  VAConfigAttrib *attrib_list, int num_attribs, VAConfigID *config_id) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !config_id) return VA_STATUS_ERROR_INVALID_PARAMETER;
	const struct kosm_va_profile *p = profile_find(d, profile);
	if (!p) return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
	if (entrypoint != VAEntrypointVLD) return VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT;

	uint32_t rt_format = p->ten_bit ? VA_RT_FORMAT_YUV420_10 : VA_RT_FORMAT_YUV420;
	for (int i = 0; i < num_attribs; i++) {
		if (attrib_list[i].type == VAConfigAttribRTFormat) {
			uint32_t v = attrib_list[i].value;
			if ((v & (VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_YUV420_10)) == 0)
				return VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT;
			rt_format = v;
		}
	}

	pthread_mutex_lock(&d->lock);
	/* Of HEVC browsers have no decoder of their own: it gets what is left. */
	if (p->codec != VDEC_CODEC_HEVC && !config_has_room(d)) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_HW_BUSY;
	}
	for (int i = 0; i < KOSM_VA_MAX_CONFIGS; i++) {
		if (!d->configs[i].used) {
			d->configs[i].used = true;
			d->configs[i].profile = profile;
			d->configs[i].entrypoint = entrypoint;
			d->configs[i].rt_format = rt_format;
			*config_id = KOSM_VA_CONFIG_BASE + (uint32_t)i;
			pthread_mutex_unlock(&d->lock);
			return VA_STATUS_SUCCESS;
		}
	}
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
}

static VAStatus kosm_DestroyConfig(VADriverContextP ctx, VAConfigID config_id) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_config *c = get_config(d, config_id);
	if (!c) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_CONFIG;
	}
	memset(c, 0, sizeof(*c));
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_QueryConfigAttributes(VADriverContextP ctx, VAConfigID config_id, VAProfile *profile,
					   VAEntrypoint *entrypoint, VAConfigAttrib *attrib_list,
					   int *num_attribs) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_config *c = get_config(d, config_id);
	if (!c) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_CONFIG;
	}
	if (profile) *profile = c->profile;
	if (entrypoint) *entrypoint = c->entrypoint;
	if (attrib_list && num_attribs) {
		attrib_list[0].type = VAConfigAttribRTFormat;
		attrib_list[0].value = c->rt_format;
		*num_attribs = 1;
	}
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

/* A surface for memory that one of this driver's had before: Chromium destroys
 * its surfaces when a sequence of the same size but with other tools begins or
 * is sought to, keeps the dma-bufs it has of them and wants surfaces for those
 * again. */
static bool surface_adopt(struct kosm_va_driver *d, struct kosm_va_surface *s,
			  const VASurfaceAttribExternalBuffers *ext) {
	if (ext->num_buffers != 1 || !ext->buffers || ext->num_planes != 2 || ext->flags ||
	    ext->pixel_format != s->fourcc || ext->width != s->width || ext->height != s->height ||
	    !kosm_gpu_open(&d->gpu))
		return false;
	bool ok = kosm_gpu_frame_adopt(&d->gpu, (int)ext->buffers[0], s->width, s->height,
				       s->fourcc == VA_FOURCC_P010 ? 2 : 1, ext->pitches, ext->offsets, &s->frame);
	/* The kernel gives the handle there is: with a surface still around, it is
	 * that one's to close. */
	for (int i = 0; s->frame.handle && i < KOSM_VA_MAX_SURFACES; i++) {
		if (&d->surfaces[i] != s && d->surfaces[i].used && d->surfaces[i].frame.handle == s->frame.handle) {
			s->frame.handle = 0;
			ok = false;
		}
	}
	if (ok) kosm_gpu_frame_region(&d->gpu, &s->frame);
	else kosm_gpu_frame_free(&d->gpu, &s->frame);
	return ok;
}

static VAStatus kosm_CreateSurfaces2(VADriverContextP ctx, unsigned int format, unsigned int width,
				     unsigned int height, VASurfaceID *surfaces, unsigned int num_surfaces,
				     VASurfaceAttrib *attrib_list, unsigned int num_attribs) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !surfaces || num_surfaces == 0) return VA_STATUS_ERROR_INVALID_PARAMETER;
	if (width == 0 || height == 0 || width > VDEC_MAX_SIDE || height > VDEC_MAX_SIDE)
		return VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED;
	if (format != VA_RT_FORMAT_YUV420 && format != VA_RT_FORMAT_YUV420_10)
		return VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT;

	uint32_t fourcc = (format == VA_RT_FORMAT_YUV420_10) ? VA_FOURCC_P010 : VA_FOURCC_NV12;
	uint32_t memory = VA_SURFACE_ATTRIB_MEM_TYPE_VA;
	const void *ext = NULL;
	for (unsigned i = 0; i < num_attribs; i++) {
		if (attrib_list[i].type == VASurfaceAttribExternalBufferDescriptor) ext = attrib_list[i].value.value.p;
		if (attrib_list[i].type == VASurfaceAttribMemoryType) memory = (uint32_t)attrib_list[i].value.value.i;
		if (attrib_list[i].type == VASurfaceAttribPixelFormat) {
			uint32_t pf = (uint32_t)attrib_list[i].value.value.i;
			if (pf == VA_FOURCC_NV12 || pf == VA_FOURCC_P010) fourcc = pf;
		}
	}
	/* Surfaces are this driver's own memory; it takes no other in. */
	const bool back = memory == VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME && ext && num_surfaces == 1;
	if (!back && (ext || memory != VA_SURFACE_ATTRIB_MEM_TYPE_VA)) return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;

	pthread_mutex_lock(&d->lock);
	unsigned allocated = 0;
	for (int i = 0; i < KOSM_VA_MAX_SURFACES && allocated < num_surfaces; i++) {
		if (!d->surfaces[i].used) {
			struct kosm_va_surface *s = &d->surfaces[i];
			memset(s, 0, sizeof(*s));
			s->used = true;
			s->width = width;
			s->height = height;
			s->rt_format = format;
			s->fourcc = fourcc;
			s->frame.dmabuf_fd = -1;
			surfaces[allocated++] = KOSM_VA_SURFACE_BASE + (uint32_t)i;
		}
	}
	if (allocated < num_surfaces) {
		for (unsigned j = 0; j < allocated; j++) {
			struct kosm_va_surface *s = get_surface(d, surfaces[j]);
			if (s) memset(s, 0, sizeof(*s));
		}
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_ALLOCATION_FAILED;
	}
	if (back) {
		struct kosm_va_surface *s = get_surface(d, surfaces[0]);
		if (!surface_adopt(d, s, ext)) {
			memset(s, 0, sizeof(*s));
			surfaces[0] = VA_INVALID_SURFACE;
			pthread_mutex_unlock(&d->lock);
			return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;
		}
	}
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_CreateSurfaces(VADriverContextP ctx, int width, int height, int format,
				    int num_surfaces, VASurfaceID *surfaces) {
	if (width <= 0 || height <= 0 || num_surfaces <= 0) return VA_STATUS_ERROR_INVALID_PARAMETER;
	return kosm_CreateSurfaces2(ctx, (unsigned int)format, (unsigned int)width, (unsigned int)height,
				    surfaces, (unsigned int)num_surfaces, NULL, 0);
}

static VAStatus kosm_DestroySurfaces(VADriverContextP ctx, VASurfaceID *surface_list, int num_surfaces) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !surface_list || num_surfaces < 0) return VA_STATUS_ERROR_INVALID_PARAMETER;
	pthread_mutex_lock(&d->lock);
	for (int i = 0; i < num_surfaces; i++) {
		struct kosm_va_surface *s = get_surface(d, surface_list[i]);
		if (!s) continue;
		vdec_surface_release_host(d, s);
		kosm_gpu_frame_free(&d->gpu, &s->frame);
		memset(s, 0, sizeof(*s));
	}
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_CreateContext(VADriverContextP ctx, VAConfigID config_id, int picture_width,
				   int picture_height, int flag, VASurfaceID *render_targets,
				   int num_render_targets, VAContextID *context) {
	(void)flag;
	(void)render_targets;
	(void)num_render_targets;
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !context || picture_width <= 0 || picture_height <= 0)
		return VA_STATUS_ERROR_INVALID_PARAMETER;

	pthread_mutex_lock(&d->lock);
	struct kosm_va_config *cfg = get_config(d, config_id);
	if (!cfg) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_CONFIG;
	}
	/* The host's decoders share a budget. A video beyond it is better heard
	 * of here than at the first picture: the program has not begun yet. */
	uint64_t area = (uint64_t)picture_width * (uint64_t)picture_height;
	for (int i = 0; i < KOSM_VA_MAX_CONTEXTS; i++)
		if (d->contexts[i].used) area += (uint64_t)d->contexts[i].width * d->contexts[i].height;
	if (area > KOSM_VDEC_MAX_AREA) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_HW_BUSY;
	}
	/* The channel has one owner at a time: another program that decodes
	 * now is better heard of here, too. */
	if (!vdec_ensure_fd(d)) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_HW_BUSY;
	}
	for (int i = 0; i < KOSM_VA_MAX_CONTEXTS; i++) {
		if (!d->contexts[i].used) {
			struct kosm_va_context *c = &d->contexts[i];
			memset(c, 0, sizeof(*c));
			c->used = true;
			c->config_id = config_id;
			c->profile = cfg->profile;
			c->width = (uint32_t)picture_width;
			c->height = (uint32_t)picture_height;
			c->codec = profile_of(cfg->profile)->codec;
			c->cur_target = VA_INVALID_SURFACE;
			c->early_data = VA_INVALID_ID;
			*context = KOSM_VA_CONTEXT_BASE + (uint32_t)i;
			pthread_mutex_unlock(&d->lock);
			return VA_STATUS_SUCCESS;
		}
	}
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
}

static void context_end(struct kosm_va_driver *d, struct kosm_va_context *c) {
	/* The host's session takes its pictures along. */
	for (int i = 0; i < KOSM_VA_MAX_SURFACES; i++)
		if (d->surfaces[i].host_session_id == c->host_session) surface_lose(&d->surfaces[i]);
	(void)vdec_session_close(d, c);
	memset(c, 0, sizeof(*c));
}

static VAStatus kosm_DestroyContext(VADriverContextP ctx, VAContextID context) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_context *c = get_context(d, context);
	if (!c) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_CONTEXT;
	}
	context_end(d, c);
	/* Another program may decode now. */
	vdec_close_fd_unused(d);
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_CreateBuffer(VADriverContextP ctx, VAContextID context, VABufferType type,
				  unsigned int size, unsigned int num_elements, void *data,
				  VABufferID *buf_id) {
	(void)context;
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !buf_id || size == 0 || num_elements == 0) return VA_STATUS_ERROR_INVALID_PARAMETER;
	size_t total = (size_t)size * (size_t)num_elements;
	if (total > VDEC_MAX_AU) return VA_STATUS_ERROR_ALLOCATION_FAILED;

	uint8_t *mem = calloc(1, total);
	if (!mem) return VA_STATUS_ERROR_ALLOCATION_FAILED;
	if (data) memcpy(mem, data, total);

	pthread_mutex_lock(&d->lock);
	for (int i = 0; i < KOSM_VA_MAX_BUFFERS; i++) {
		if (!d->buffers[i].used) {
			struct kosm_va_buffer *b = &d->buffers[i];
			b->used = true;
			b->type = type;
			b->size = size;
			b->num_elements = num_elements;
			b->data = mem;
			b->alloc_bytes = total;
			b->mapped = false;
			*buf_id = KOSM_VA_BUFFER_BASE + (uint32_t)i;
			pthread_mutex_unlock(&d->lock);
			return VA_STATUS_SUCCESS;
		}
	}
	pthread_mutex_unlock(&d->lock);
	free(mem);
	return VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
}

static VAStatus kosm_BufferSetNumElements(VADriverContextP ctx, VABufferID buf_id, unsigned int num_elements) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || num_elements == 0) return VA_STATUS_ERROR_INVALID_PARAMETER;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_buffer *b = get_buffer(d, buf_id);
	if (!b) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_BUFFER;
	}
	if ((size_t)b->size * (size_t)num_elements > b->alloc_bytes) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_PARAMETER;
	}
	b->num_elements = num_elements;
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_MapBuffer(VADriverContextP ctx, VABufferID buf_id, void **pbuf) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !pbuf) return VA_STATUS_ERROR_INVALID_PARAMETER;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_buffer *b = get_buffer(d, buf_id);
	if (!b) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_BUFFER;
	}
	b->mapped = true;
	*pbuf = b->data;
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_UnmapBuffer(VADriverContextP ctx, VABufferID buf_id) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_buffer *b = get_buffer(d, buf_id);
	if (!b) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_BUFFER;
	}
	b->mapped = false;
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_DestroyBuffer(VADriverContextP ctx, VABufferID buffer_id) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_buffer *b = get_buffer(d, buffer_id);
	if (!b) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_BUFFER;
	}
	free(b->data);
	memset(b, 0, sizeof(*b));
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_BufferInfo(VADriverContextP ctx, VABufferID buf_id, VABufferType *type,
				unsigned int *size, unsigned int *num_elements) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_buffer *b = get_buffer(d, buf_id);
	if (!b) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_BUFFER;
	}
	if (type) *type = b->type;
	if (size) *size = b->size;
	if (num_elements) *num_elements = b->num_elements;
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_AcquireBufferHandle(VADriverContextP ctx, VABufferID buf_id, VABufferInfo *buf_info) {
	(void)ctx; (void)buf_id; (void)buf_info;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_ReleaseBufferHandle(VADriverContextP ctx, VABufferID buf_id) {
	(void)ctx; (void)buf_id;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

#include "kosm_vdec_picture.h"
#include "kosm_vdec_surface.h"

static VAStatus kosm_Terminate(VADriverContextP ctx) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_SUCCESS;

	pthread_mutex_lock(&d->lock);
	for (int i = 0; i < KOSM_VA_MAX_SURFACES; i++) {
		if (d->surfaces[i].used) {
			vdec_surface_release_host(d, &d->surfaces[i]);
			kosm_gpu_frame_free(&d->gpu, &d->surfaces[i].frame);
		}
	}
	for (int i = 0; i < KOSM_VA_MAX_CONTEXTS; i++)
		if (d->contexts[i].used) context_end(d, &d->contexts[i]);
	for (int i = 0; i < KOSM_VA_MAX_BUFFERS; i++) {
		if (d->buffers[i].used) free(d->buffers[i].data);
	}
	vdec_close_fd(d);
	kosm_gpu_close(&d->gpu);
	free(d->scratch);
	pthread_mutex_unlock(&d->lock);
	pthread_mutex_destroy(&d->lock);
	free(d);
	ctx->pDriverData = NULL;
	return VA_STATUS_SUCCESS;
}

/* =========================================================================
 * Driver entry point (exported for libva loader)
 * ========================================================================= */

static VAStatus kosm_driver_init(VADriverContextP ctx) {
	if (!ctx || !ctx->vtable) return VA_STATUS_ERROR_INVALID_DISPLAY;

	struct kosm_va_driver *d = calloc(1, sizeof(*d));
	if (!d) return VA_STATUS_ERROR_ALLOCATION_FAILED;
	pthread_mutex_init(&d->lock, NULL);
	d->vdec_fd = -1;
	kosm_gpu_init(&d->gpu);
	/* Now, not at the first surface: a browser shuts its GPU process off
	 * from the device nodes later. */
	(void)kosm_gpu_open(&d->gpu);

	ctx->version_major = VA_MAJOR_VERSION;
	ctx->version_minor = VA_MINOR_VERSION;
	ctx->max_profiles = (int)KOSM_VA_PROFILES;
	ctx->max_entrypoints = 1;
	ctx->max_attributes = 4;
	ctx->max_image_formats = (int)(sizeof(kImageFormats) / sizeof(kImageFormats[0]));
	ctx->max_subpic_formats = 1;	/* libva refuses a driver that says 0 */
	ctx->max_display_attributes = 0;
	ctx->str_vendor = KOSM_VA_VENDOR;
	ctx->pDriverData = d;

	struct VADriverVTable *v = ctx->vtable;
	v->vaTerminate = kosm_Terminate;
	v->vaQueryConfigProfiles = kosm_QueryConfigProfiles;
	v->vaQueryConfigEntrypoints = kosm_QueryConfigEntrypoints;
	v->vaGetConfigAttributes = kosm_GetConfigAttributes;
	v->vaCreateConfig = kosm_CreateConfig;
	v->vaDestroyConfig = kosm_DestroyConfig;
	v->vaQueryConfigAttributes = kosm_QueryConfigAttributes;
	v->vaCreateSurfaces = kosm_CreateSurfaces;
	v->vaCreateSurfaces2 = kosm_CreateSurfaces2;
	v->vaDestroySurfaces = kosm_DestroySurfaces;
	v->vaCreateContext = kosm_CreateContext;
	v->vaDestroyContext = kosm_DestroyContext;
	v->vaCreateBuffer = kosm_CreateBuffer;
	v->vaBufferSetNumElements = kosm_BufferSetNumElements;
	v->vaMapBuffer = kosm_MapBuffer;
	v->vaUnmapBuffer = kosm_UnmapBuffer;
	v->vaDestroyBuffer = kosm_DestroyBuffer;
	v->vaBeginPicture = kosm_BeginPicture;
	v->vaRenderPicture = kosm_RenderPicture;
	v->vaEndPicture = kosm_EndPicture;
	v->vaSyncSurface = kosm_SyncSurface;
	v->vaQuerySurfaceStatus = kosm_QuerySurfaceStatus;
	v->vaQuerySurfaceError = kosm_QuerySurfaceError;
	v->vaPutSurface = kosm_PutSurface;
	v->vaQueryImageFormats = kosm_QueryImageFormats;
	v->vaCreateImage = kosm_CreateImage;
	v->vaDeriveImage = kosm_DeriveImage;
	v->vaDestroyImage = kosm_DestroyImage;
	v->vaSetImagePalette = kosm_SetImagePalette;
	v->vaGetImage = kosm_GetImage;
	v->vaPutImage = kosm_PutImage;
	v->vaQuerySubpictureFormats = kosm_QuerySubpictureFormats;
	v->vaCreateSubpicture = kosm_CreateSubpicture;
	v->vaDestroySubpicture = kosm_DestroySubpicture;
	v->vaSetSubpictureImage = kosm_SetSubpictureImage;
	v->vaSetSubpictureChromakey = kosm_SetSubpictureChromakey;
	v->vaSetSubpictureGlobalAlpha = kosm_SetSubpictureGlobalAlpha;
	v->vaAssociateSubpicture = kosm_AssociateSubpicture;
	v->vaDeassociateSubpicture = kosm_DeassociateSubpicture;
	v->vaQueryDisplayAttributes = kosm_QueryDisplayAttributes;
	v->vaGetDisplayAttributes = kosm_GetDisplayAttributes;
	v->vaSetDisplayAttributes = kosm_SetDisplayAttributes;
	v->vaQuerySurfaceAttributes = kosm_QuerySurfaceAttributes;
	v->vaBufferInfo = kosm_BufferInfo;
	v->vaAcquireBufferHandle = kosm_AcquireBufferHandle;
	v->vaReleaseBufferHandle = kosm_ReleaseBufferHandle;
	v->vaExportSurfaceHandle = kosm_ExportSurfaceHandle;
	return VA_STATUS_SUCCESS;
}

#define KOSM_PASTE2(a, b)    a##b
#define KOSM_PASTE(a, b)     KOSM_PASTE2(a, b)
#define KOSM_VA_INIT_SYM     KOSM_PASTE(KOSM_PASTE(KOSM_PASTE(__vaDriverInit_, VA_MAJOR_VERSION), _), VA_MINOR_VERSION)

__attribute__((visibility("default"))) VAStatus KOSM_VA_INIT_SYM(VADriverContextP ctx) {
	return kosm_driver_init(ctx);
}

#if VA_MINOR_VERSION != 0
__attribute__((visibility("default"))) VAStatus __vaDriverInit_1_0(VADriverContextP ctx) {
	return kosm_driver_init(ctx);
}
#endif
