/* SPDX-License-Identifier: MIT */
/*
 * VA-API surface status/attributes, the DRM PRIME_2 export, VAImage
 * readback, and subpicture/display-attribute entrypoints.
 * Included by kosm_drv_video.c after buffer and picture entrypoints.
 */
#ifndef KOSM_VDEC_SURFACE_H
#define KOSM_VDEC_SURFACE_H

static VAStatus kosm_SyncSurface(VADriverContextP ctx, VASurfaceID render_target) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	bool valid = get_surface(d, render_target) != NULL;
	pthread_mutex_unlock(&d->lock);
	return valid ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_SURFACE;
}

static VAStatus kosm_QuerySurfaceStatus(VADriverContextP ctx, VASurfaceID render_target,
					VASurfaceStatus *status) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !status) return VA_STATUS_ERROR_INVALID_PARAMETER;
	pthread_mutex_lock(&d->lock);
	bool valid = get_surface(d, render_target) != NULL;
	pthread_mutex_unlock(&d->lock);
	if (!valid) return VA_STATUS_ERROR_INVALID_SURFACE;
	*status = VASurfaceReady;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_QuerySurfaceError(VADriverContextP ctx, VASurfaceID render_target,
				       VAStatus error_status, void **error_info) {
	(void)ctx;
	(void)render_target;
	(void)error_status;
	if (error_info) *error_info = NULL;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_PutSurface(VADriverContextP ctx, VASurfaceID surface, void *draw,
				short srcx, short srcy, unsigned short srcw, unsigned short srch,
				short destx, short desty, unsigned short destw, unsigned short desth,
				VARectangle *cliprects, unsigned int number_cliprects, unsigned int flags) {
	(void)ctx; (void)surface; (void)draw; (void)srcx; (void)srcy; (void)srcw; (void)srch;
	(void)destx; (void)desty; (void)destw; (void)desth; (void)cliprects;
	(void)number_cliprects; (void)flags;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static const VAImageFormat kImageFormats[] = {
	{ .fourcc = VA_FOURCC_NV12, .byte_order = VA_LSB_FIRST, .bits_per_pixel = 12, .depth = 8 },
	{ .fourcc = VA_FOURCC_P010, .byte_order = VA_LSB_FIRST, .bits_per_pixel = 24, .depth = 10 },
};

static VAStatus kosm_QueryImageFormats(VADriverContextP ctx, VAImageFormat *format_list, int *num_formats) {
	(void)ctx;
	if (!format_list || !num_formats) return VA_STATUS_ERROR_INVALID_PARAMETER;
	int n = (int)(sizeof(kImageFormats) / sizeof(kImageFormats[0]));
	for (int i = 0; i < n; i++) format_list[i] = kImageFormats[i];
	*num_formats = n;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_CreateImage(VADriverContextP ctx, VAImageFormat *format, int width, int height,
				 VAImage *image) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !format || !image || width <= 0 || height <= 0)
		return VA_STATUS_ERROR_INVALID_PARAMETER;
	if (format->fourcc != VA_FOURCC_NV12 && format->fourcc != VA_FOURCC_P010)
		return VA_STATUS_ERROR_INVALID_IMAGE_FORMAT;

	uint32_t bpc = (format->fourcc == VA_FOURCC_P010) ? 2u : 1u;
	uint32_t pitch = kosm_vdec_chroma_row((uint32_t)width) * bpc;
	uint32_t uv_h = ((uint32_t)height + 1u) / 2u;
	uint32_t y_bytes = pitch * (uint32_t)height;
	uint32_t total = y_bytes + pitch * uv_h;

	VABufferID buf_id = VA_INVALID_ID;
	VAStatus st = kosm_CreateBuffer(ctx, 0, VAImageBufferType, total, 1, NULL, &buf_id);
	if (st != VA_STATUS_SUCCESS) return st;

	pthread_mutex_lock(&d->lock);
	for (int i = 0; i < KOSM_VA_MAX_IMAGES; i++) {
		if (!d->images[i].used) {
			struct kosm_va_image *im = &d->images[i];
			im->used = true;
			im->format = *format;
			im->width = (uint16_t)width;
			im->height = (uint16_t)height;
			im->buf_id = buf_id;
			im->derived_surface = VA_INVALID_SURFACE;

			memset(image, 0, sizeof(*image));
			image->image_id = KOSM_VA_IMAGE_BASE + (uint32_t)i;
			image->format = *format;
			image->buf = buf_id;
			image->width = (uint16_t)width;
			image->height = (uint16_t)height;
			image->data_size = total;
			image->num_planes = 2;
			image->pitches[0] = pitch;
			image->pitches[1] = pitch;
			image->offsets[0] = 0;
			image->offsets[1] = y_bytes;
			pthread_mutex_unlock(&d->lock);
			return VA_STATUS_SUCCESS;
		}
	}
	pthread_mutex_unlock(&d->lock);
	kosm_DestroyBuffer(ctx, buf_id);
	return VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
}

/* Part of the surface's picture into the image's upper left corner. */
static bool surface_read(struct kosm_va_driver *d, struct kosm_va_surface *s, struct kosm_va_image *im,
			 uint32_t x, uint32_t y, uint32_t width, uint32_t height) {
	struct kosm_va_buffer *buf = get_buffer(d, im->buf_id);
	const uint32_t cpp = surface_cpp(s);
	if (!buf || im->format.fourcc != s->fourcc || (x & 1u) || (y & 1u) || x >= s->width || y >= s->height)
		return false;
	if (width > s->width - x) width = s->width - x;
	if (height > s->height - y) height = s->height - y;
	if (width > im->width) width = im->width;
	if (height > im->height) height = im->height;

	const uint8_t *luma, *chroma;
	uint32_t pitch, uv_pitch;
	if (s->has_host_frame) {
		struct vdec_msg_hdr frame;
		if (!vdec_read_host_surface(d, s->host_session_id, s->host_surface_handle, &frame) ||
		    frame.w > VDEC_MAX_SIDE || frame.h > VDEC_MAX_SIDE || frame.w < x + width ||
		    frame.h < y + height || frame.payload_len != kosm_vdec_packed(frame.w, frame.h, cpp))
			return false;
		pitch = frame.w * cpp;
		uv_pitch = kosm_vdec_chroma_row(frame.w) * cpp;
		luma = d->scratch;
		chroma = luma + (size_t)pitch * frame.h;
	} else {
		luma = s->frame.handle ? kosm_gpu_frame_map(&d->gpu, &s->frame) : NULL;
		/* Nothing decoded yet: the image stays as it is. */
		if (!luma) return !s->frame.handle && !s->lost;
		pitch = uv_pitch = s->frame.pitch;
		chroma = luma + s->frame.uv_offset;
	}
	const uint32_t im_pitch = kosm_vdec_chroma_row(im->width) * cpp;
	const uint64_t im_luma = (uint64_t)im_pitch * im->height;
	if (buf->alloc_bytes < im_luma + (uint64_t)im_pitch * ((im->height + 1u) / 2u)) return false;
	luma += (size_t)y * pitch + (size_t)x * cpp;
	chroma += (size_t)(y / 2u) * uv_pitch + (size_t)x * cpp;
	for (uint32_t row = 0; row < height; row++)
		memcpy(buf->data + (size_t)row * im_pitch, luma + (size_t)row * pitch, (size_t)width * cpp);
	for (uint32_t row = 0; row < (height + 1u) / 2u; row++)
		memcpy(buf->data + im_luma + (size_t)row * im_pitch, chroma + (size_t)row * uv_pitch,
		       (size_t)kosm_vdec_chroma_row(width) * cpp);
	return true;
}

static VAStatus kosm_DestroyImage(VADriverContextP ctx, VAImageID image) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_image *im = get_image(d, image);
	if (!im) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_IMAGE;
	}
	VABufferID buf_id = im->buf_id;
	memset(im, 0, sizeof(*im));
	pthread_mutex_unlock(&d->lock);
	if (buf_id != VA_INVALID_ID) (void)kosm_DestroyBuffer(ctx, buf_id);
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_DeriveImage(VADriverContextP ctx, VASurfaceID surface, VAImage *image) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !image) return VA_STATUS_ERROR_INVALID_PARAMETER;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_surface *s = get_surface(d, surface);
	if (!s) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_SURFACE;
	}
	VAImageFormat fmt = (s->fourcc == VA_FOURCC_P010) ? kImageFormats[1] : kImageFormats[0];
	int w = (int)s->width;
	int h = (int)s->height;
	pthread_mutex_unlock(&d->lock);

	VAStatus st = kosm_CreateImage(ctx, &fmt, w, h, image);
	if (st != VA_STATUS_SUCCESS) return st;

	pthread_mutex_lock(&d->lock);
	s = get_surface(d, surface);
	struct kosm_va_image *im = get_image(d, image->image_id);
	bool ok = s && im && surface_read(d, s, im, 0, 0, im->width, im->height);
	if (ok) im->derived_surface = surface;
	pthread_mutex_unlock(&d->lock);
	if (ok) return VA_STATUS_SUCCESS;
	(void)kosm_DestroyImage(ctx, image->image_id);
	return VA_STATUS_ERROR_OPERATION_FAILED;
}

static VAStatus kosm_SetImagePalette(VADriverContextP ctx, VAImageID image, unsigned char *palette) {
	(void)ctx; (void)image; (void)palette;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_GetImage(VADriverContextP ctx, VASurfaceID surface, int x, int y,
			      unsigned int width, unsigned int height, VAImageID image) {
	if (x < 0 || y < 0) return VA_STATUS_ERROR_INVALID_PARAMETER;
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_surface *s = get_surface(d, surface);
	struct kosm_va_image *im = get_image(d, image);
	if (!s || !im) {
		pthread_mutex_unlock(&d->lock);
		return !s ? VA_STATUS_ERROR_INVALID_SURFACE : VA_STATUS_ERROR_INVALID_IMAGE;
	}
	bool ok = surface_read(d, s, im, (uint32_t)x, (uint32_t)y, width, height);
	if (!ok) KOSM_VDEC_SAY("image %ux%u of surface %ux%u: not read (%s)", im->width, im->height, s->width,
			       s->height, s->has_host_frame ? "host" : s->frame.handle ? "own" : s->lost ? "lost" : "none");
	pthread_mutex_unlock(&d->lock);
	return ok ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_OPERATION_FAILED;
}

static VAStatus kosm_PutImage(VADriverContextP ctx, VASurfaceID surface, VAImageID image,
			      int src_x, int src_y, unsigned int src_width, unsigned int src_height,
			      int dest_x, int dest_y, unsigned int dest_width, unsigned int dest_height) {
	(void)ctx; (void)surface; (void)image; (void)src_x; (void)src_y; (void)src_width;
	(void)src_height; (void)dest_x; (void)dest_y; (void)dest_width; (void)dest_height;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_QuerySubpictureFormats(VADriverContextP ctx, VAImageFormat *format_list,
					    unsigned int *flags, unsigned int *num_formats) {
	(void)ctx; (void)format_list; (void)flags;
	if (num_formats) *num_formats = 0;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_CreateSubpicture(VADriverContextP ctx, VAImageID image, VASubpictureID *subpicture) {
	(void)ctx; (void)image; (void)subpicture;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_DestroySubpicture(VADriverContextP ctx, VASubpictureID subpicture) {
	(void)ctx; (void)subpicture;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_SetSubpictureImage(VADriverContextP ctx, VASubpictureID subpicture, VAImageID image) {
	(void)ctx; (void)subpicture; (void)image;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_SetSubpictureChromakey(VADriverContextP ctx, VASubpictureID subpicture,
					    unsigned int cmin, unsigned int cmax, unsigned int cmask) {
	(void)ctx; (void)subpicture; (void)cmin; (void)cmax; (void)cmask;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_SetSubpictureGlobalAlpha(VADriverContextP ctx, VASubpictureID subpicture, float alpha) {
	(void)ctx; (void)subpicture; (void)alpha;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_AssociateSubpicture(VADriverContextP ctx, VASubpictureID subpicture,
					 VASurfaceID *target_surfaces, int num_surfaces,
					 short src_x, short src_y, unsigned short src_w, unsigned short src_h,
					 short dst_x, short dst_y, unsigned short dst_w, unsigned short dst_h,
					 unsigned int flags) {
	(void)ctx; (void)subpicture; (void)target_surfaces; (void)num_surfaces;
	(void)src_x; (void)src_y; (void)src_w; (void)src_h;
	(void)dst_x; (void)dst_y; (void)dst_w; (void)dst_h; (void)flags;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_DeassociateSubpicture(VADriverContextP ctx, VASubpictureID subpicture,
					   VASurfaceID *target_surfaces, int num_surfaces) {
	(void)ctx; (void)subpicture; (void)target_surfaces; (void)num_surfaces;
	return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VAStatus kosm_QueryDisplayAttributes(VADriverContextP ctx, VADisplayAttribute *attr_list,
					    int *num_attributes) {
	(void)ctx; (void)attr_list;
	if (num_attributes) *num_attributes = 0;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_GetDisplayAttributes(VADriverContextP ctx, VADisplayAttribute *attr_list, int num_attributes) {
	(void)ctx; (void)attr_list; (void)num_attributes;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_SetDisplayAttributes(VADriverContextP ctx, VADisplayAttribute *attr_list, int num_attributes) {
	(void)ctx; (void)attr_list; (void)num_attributes;
	return VA_STATUS_SUCCESS;
}

static VAStatus kosm_QuerySurfaceAttributes(VADriverContextP ctx, VAConfigID config,
					    VASurfaceAttrib *attrib_list, unsigned int *num_attribs) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !num_attribs) return VA_STATUS_ERROR_INVALID_PARAMETER;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_config *cfg = get_config(d, config);
	if (!cfg) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_INVALID_CONFIG;
	}
	const struct kosm_va_profile *p = profile_of(cfg->profile);
	const bool is_10bit = p->ten_bit;
	const int32_t least = codec_is_asked_for(p->codec) ? KOSM_VDEC_MIN_SIDE : 16;
	bool exports = kosm_gpu_open(&d->gpu);
	uint32_t max_w, max_h;
	picture_limits(d, p, &max_w, &max_h);
	pthread_mutex_unlock(&d->lock);

	VASurfaceAttrib attrs[7];
	unsigned n = 0;
	attrs[n++] = (VASurfaceAttrib){
		.type = VASurfaceAttribPixelFormat,
		.flags = VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
		.value = { .type = VAGenericValueTypeInteger, .value = { .i = (int32_t)VA_FOURCC_NV12 } },
	};
	if (is_10bit) {
		attrs[n++] = (VASurfaceAttrib){
			.type = VASurfaceAttribPixelFormat,
			.flags = VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
			.value = { .type = VAGenericValueTypeInteger, .value = { .i = (int32_t)VA_FOURCC_P010 } },
		};
	}
	attrs[n++] = (VASurfaceAttrib){
		.type = VASurfaceAttribMinWidth,
		.flags = VA_SURFACE_ATTRIB_GETTABLE,
		.value = { .type = VAGenericValueTypeInteger, .value = { .i = least } },
	};
	attrs[n++] = (VASurfaceAttrib){
		.type = VASurfaceAttribMaxWidth,
		.flags = VA_SURFACE_ATTRIB_GETTABLE,
		.value = { .type = VAGenericValueTypeInteger, .value = { .i = (int32_t)max_w } },
	};
	attrs[n++] = (VASurfaceAttrib){
		.type = VASurfaceAttribMinHeight,
		.flags = VA_SURFACE_ATTRIB_GETTABLE,
		.value = { .type = VAGenericValueTypeInteger, .value = { .i = least } },
	};
	attrs[n++] = (VASurfaceAttrib){
		.type = VASurfaceAttribMaxHeight,
		.flags = VA_SURFACE_ATTRIB_GETTABLE,
		.value = { .type = VAGenericValueTypeInteger, .value = { .i = (int32_t)max_h } },
	};
	attrs[n++] = (VASurfaceAttrib){
		.type = VASurfaceAttribMemoryType,
		.flags = VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
		.value = { .type = VAGenericValueTypeInteger,
			   .value = { .i = (int32_t)(VA_SURFACE_ATTRIB_MEM_TYPE_VA |
						     (exports ? VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 : 0u)) } },
	};

	if (!attrib_list) {
		*num_attribs = n;
		return VA_STATUS_SUCCESS;
	}
	unsigned copy = *num_attribs < n ? *num_attribs : n;
	memcpy(attrib_list, attrs, copy * sizeof(attrs[0]));
	*num_attribs = n;
	return VA_STATUS_SUCCESS;
}

/* The surface's memory as a dma-buf: the same one at every call, laid out in
 * rows (DRM_FORMAT_MOD_LINEAR), with every later picture in it. Every program
 * that knows NV12 or P010 can take it in, the pvg display driver's GL and
 * Vulkan do so plane by plane. A picture is whole when vaEndPicture returns,
 * so nothing has to be waited for. */
static VAStatus kosm_ExportSurfaceHandle(VADriverContextP ctx, VASurfaceID surface_id,
					 uint32_t mem_type, uint32_t flags, void *descriptor) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !descriptor) return VA_STATUS_ERROR_INVALID_PARAMETER;
	if (mem_type != VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2)
		return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;

	pthread_mutex_lock(&d->lock);
	struct kosm_va_surface *s = get_surface(d, surface_id);
	/* A picture that stayed on the host has no way into memory made now. */
	if (!s || s->has_host_frame || !surface_frame(d, s)) {
		pthread_mutex_unlock(&d->lock);
		return s ? VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE : VA_STATUS_ERROR_INVALID_SURFACE;
	}
	int export_fd = fcntl(s->frame.dmabuf_fd, F_DUPFD_CLOEXEC, 0);
	if (export_fd < 0) {
		pthread_mutex_unlock(&d->lock);
		return VA_STATUS_ERROR_ALLOCATION_FAILED;
	}

	VADRMPRIMESurfaceDescriptor *desc = (VADRMPRIMESurfaceDescriptor *)descriptor;
	memset(desc, 0, sizeof(*desc));
	bool is_p010 = (s->fourcc == VA_FOURCC_P010);
	desc->fourcc = is_p010 ? DRM_FORMAT_P010 : DRM_FORMAT_NV12;
	desc->width = s->width;
	desc->height = s->height;
	desc->num_objects = 1;
	desc->objects[0].fd = export_fd;
	desc->objects[0].size = (uint32_t)s->frame.size;
	desc->objects[0].drm_format_modifier = DRM_FORMAT_MOD_LINEAR;

	if (flags & VA_EXPORT_SURFACE_COMPOSED_LAYERS) {
		desc->num_layers = 1;
		desc->layers[0].drm_format = desc->fourcc;
		desc->layers[0].num_planes = 2;
		desc->layers[0].object_index[0] = 0;
		desc->layers[0].offset[0] = 0;
		desc->layers[0].pitch[0] = s->frame.pitch;
		desc->layers[0].object_index[1] = 0;
		desc->layers[0].offset[1] = s->frame.uv_offset;
		desc->layers[0].pitch[1] = s->frame.pitch;
	} else {
		/* Default: VA_EXPORT_SURFACE_SEPARATE_LAYERS */
		desc->num_layers = 2;
		desc->layers[0].drm_format = is_p010 ? DRM_FORMAT_R16 : DRM_FORMAT_R8;
		desc->layers[0].num_planes = 1;
		desc->layers[0].object_index[0] = 0;
		desc->layers[0].offset[0] = 0;
		desc->layers[0].pitch[0] = s->frame.pitch;

		desc->layers[1].drm_format = is_p010 ? DRM_FORMAT_GR1616 : DRM_FORMAT_GR88;
		desc->layers[1].num_planes = 1;
		desc->layers[1].object_index[0] = 0;
		desc->layers[1].offset[0] = s->frame.uv_offset;
		desc->layers[1].pitch[0] = s->frame.pitch;
	}

	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

#endif /* KOSM_VDEC_SURFACE_H */
