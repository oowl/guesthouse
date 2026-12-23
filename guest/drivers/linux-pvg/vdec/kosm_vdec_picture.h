/* SPDX-License-Identifier: MIT */
/*
 * A picture from vaBeginPicture to vaEndPicture: the stream put together
 * again from what VA-API split up, the host's decoder, and the way of the
 * result into the surface's own memory. Included by kosm_drv_video.c after
 * kosm_vdec_slice.h.
 */
#ifndef KOSM_VDEC_PICTURE_H
#define KOSM_VDEC_PICTURE_H

static uint32_t surface_cpp(const struct kosm_va_surface *s) {
	return s->fourcc == VA_FOURCC_P010 ? 2u : 1u;
}

/* The surface's memory, made at the first need. */
static bool surface_frame(struct kosm_va_driver *d, struct kosm_va_surface *s) {
	if (s->frame.handle) return true;
	return kosm_gpu_open(&d->gpu) &&
	       kosm_gpu_frame_new(&d->gpu, s->width, s->height, surface_cpp(s), &s->frame);
}

/* A packed picture (rows without gaps) into the surface's memory. */
static bool surface_store(struct kosm_va_driver *d, struct kosm_va_surface *s, const uint8_t *packed,
			  uint32_t w, uint32_t h, uint32_t bytes) {
	const uint32_t cpp = surface_cpp(s);
	uint8_t *dst = kosm_gpu_frame_map(&d->gpu, &s->frame);
	if (!dst || !w || !h || w > VDEC_MAX_SIDE || h > VDEC_MAX_SIDE ||
	    bytes != kosm_vdec_packed(w, h, cpp))
		return false;
	const uint32_t rows = h < s->height ? h : s->height;
	const uint32_t cols = w < s->width ? w : s->width;
	for (uint32_t y = 0; y < rows; y++)
		memcpy(dst + (size_t)y * s->frame.pitch, packed + (size_t)y * w * cpp, (size_t)cols * cpp);
	packed += (size_t)h * w * cpp;
	dst += s->frame.uv_offset;
	for (uint32_t y = 0; y < (rows + 1u) / 2u; y++)
		memcpy(dst + (size_t)y * s->frame.pitch, packed + (size_t)y * kosm_vdec_chroma_row(w) * cpp,
		       (size_t)kosm_vdec_chroma_row(cols) * cpp);
	return true;
}

/* The picture the helper has under the handle becomes the surface's. */
static VAStatus surface_take(struct kosm_va_driver *d, struct kosm_va_context *c, struct kosm_va_surface *s,
			     const struct vdec_surface_meta *meta) {
	if (meta->status != 0 || !meta->surface_handle || !meta->width || !meta->height)
		return VA_STATUS_ERROR_DECODING_ERROR;
	const uint32_t session = c->host_session;
	bool ok = (meta->fourcc == VDEC_FOURCC_P010) == (s->fourcc == VA_FOURCC_P010);
	if (ok && !surface_frame(d, s)) {
		/* Kept where it is, for vaGetImage and vaDeriveImage. The host has
		 * taken the place of whichever surface had this handle. */
		for (int i = 0; i < KOSM_VA_MAX_SURFACES; i++)
			if (d->surfaces[i].host_surface_handle == meta->surface_handle &&
			    d->surfaces[i].host_session_id == session)
				surface_lose(&d->surfaces[i]);
		s->has_host_frame = true;
		s->host_session_id = session;
		s->host_surface_handle = meta->surface_handle;
		return VA_STATUS_SUCCESS;
	}
	if (ok) {
		uint32_t w = meta->width < s->width ? meta->width : s->width;
		uint32_t h = meta->height < s->height ? meta->height : s->height;
		if (!kosm_gpu_copy(&d->gpu, meta->surface_handle, &s->frame, w, h)) {
			struct vdec_msg_hdr frame;
			ok = vdec_read_host_surface(d, session, meta->surface_handle, &frame) &&
			     surface_store(d, s, d->scratch, frame.w, frame.h, frame.payload_len);
		}
	}
	if (!ok) KOSM_VDEC_SAY("the picture %ux%u %#x did not get into the surface", meta->width, meta->height, meta->fourcc);
	vdec_host_surface_free(d, session, meta->surface_handle);
	return ok ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_DECODING_ERROR;
}

/* Sends one access unit and takes its picture. The host answers in decoding
 * order, one picture an access unit. */
static VAStatus host_decode(struct kosm_va_driver *d, struct kosm_va_context *c, struct kosm_va_surface *s,
			    const struct bs_writer *au) {
	if (!kosm_vdec_send_hdr(d->vdec_fd, VDEC_CMD_DECODE, c->host_session, (uint32_t)au->len, c->next_pts++,
				0, 0, 0) ||
	    !kosm_vdec_write_all(d->vdec_fd, au->buf, au->len)) {
		vdec_close_fd(d);
		return VA_STATUS_ERROR_DECODING_ERROR;
	}
	/* One picture is the rule. Of more the last is taken, and the others go
	 * back once the host has said its last word on this access unit. */
	struct vdec_surface_meta meta[4];
	uint32_t pictures = 0;
	bool stored = false;
	for (;;) {
		struct vdec_msg_hdr rsp;
		if (!kosm_vdec_read_all(d->vdec_fd, &rsp, sizeof(rsp)) || rsp.magic != VDEC_MAGIC) break;
		if (rsp.cmd == VDEC_RSP_SURFACE) {
			if (rsp.payload_len != sizeof(meta[0]) || pictures == 4 ||
			    !kosm_vdec_read_all(d->vdec_fd, &meta[pictures], sizeof(meta[0])))
				break;
			pictures++;
			continue;
		}
		/* A helper without the way to the GPU sends the pixels. */
		const bool pixels = rsp.cmd == VDEC_RSP_FRAME;
		if (!vdec_take_payload(d, rsp.payload_len, pixels)) break;
		if (pixels) {
			stored = surface_frame(d, s) &&
				 surface_store(d, s, d->scratch, rsp.w, rsp.h, rsp.payload_len);
			continue;
		}
		if (rsp.cmd != VDEC_RSP_DONE && rsp.cmd != VDEC_RSP_ERR) continue;
		const bool take = rsp.cmd == VDEC_RSP_DONE && pictures > 0;
		for (uint32_t i = 0; i + (take ? 1u : 0u) < pictures; i++)
			vdec_host_surface_free(d, c->host_session, meta[i].surface_handle);
		if (take) return surface_take(d, c, s, &meta[pictures - 1]);
		if (rsp.cmd == VDEC_RSP_ERR || !stored)
			KOSM_VDEC_SAY("no picture for %zu bytes: answer %#x, reason %u", au->len, rsp.cmd, rsp.extra);
		return rsp.cmd == VDEC_RSP_DONE && stored ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_DECODING_ERROR;
	}
	KOSM_VDEC_SAY("the channel failed or did not answer: %s", strerror(errno));
	vdec_close_fd(d);
	return VA_STATUS_ERROR_DECODING_ERROR;
}

/* A parameter set goes out when it is not the one sent last. */
static void au_put_set(struct bs_writer *au, struct bs_writer *sent, struct bs_writer *set) {
	if (!set->oom && set->len == sent->len && memcmp(set->buf, sent->buf, set->len) == 0) {
		bs_free(set);
		return;
	}
	bs_put_raw_bytes(au, set->buf, set->len);
	au->oom |= set->oom;
	bs_free(sent);
	*sent = *set;
}

static bool picture_put_slice(struct bs_writer *au, struct kosm_va_context *c, const struct kosm_va_slice *sl,
			      const uint8_t *nal, size_t len) {
	struct bs_writer sps, pps;
	struct slice_fix fix;
	bs_init(&sps);
	bs_init(&pps);
	const bool h264 = c->codec == VDEC_CODEC_H264;
	if (h264 ? !h264_slice_look(nal, len, &c->pic.h264, sl->l0_minus1, sl->l1_minus1, &fix)
		 : !hevc_slice_look(nal, len, &c->pic.hevc, &fix))
		return false;
	if (h264)
		synth_h264_sps_pps(&sps, &pps, c->profile, &c->pic.h264, c->has_iq ? &c->iq.h264 : NULL, fix.pps_id);
	else
		synth_hevc_vps_sps_pps(&sps, &pps, c->profile, &c->pic.hevc, c->has_iq ? &c->iq.hevc : NULL,
				       fix.pps_id);
	au_put_set(au, &c->sent_sps, &sps);
	au_put_set(au, &c->sent_pps, &pps);
	if (!fix.rewrite) {
		static const uint8_t start_code[4] = { 0, 0, 0, 1 };
		bs_put_raw_bytes(au, start_code, sizeof(start_code));
		bs_put_raw_bytes(au, nal, len);
		return true;
	}
	if (h264)
		return h264_slice_rewrite(au, nal, len, c->pic.h264.pic_fields.bits.entropy_coding_mode_flag,
					  sl->l0_minus1, sl->l1_minus1, sl->data_at, &fix);
	return hevc_slice_rewrite(au, nal, len, &c->pic.hevc, sl->data_at, &fix);
}

/* What the made-up parameter sets have no words for. It is known
 * with the first picture, and not before. */
static bool picture_fits(const struct kosm_va_context *c, const struct kosm_va_surface *s) {
	if (!c->has_pic || c->bad_picture || !c->num_slices) return false;
	if (c->codec == VDEC_CODEC_HEVC) return true;
	/* FFmpeg keeps its surfaces when a sequence of larger pictures follows;
	 * a part of one is not what anybody wants to see. */
	if (c->codec == VDEC_CODEC_AV1)
		return av1_fits(&c->pic.av1, s->fourcc == VA_FOURCC_P010) &&
		       c->pic.av1.frame_width_minus1 < s->width && c->pic.av1.frame_height_minus1 < s->height;
	/* Its header says the rest, and the host reads that. */
	if (c->codec == VDEC_CODEC_VP9) return c->num_slices == 1;
	const VAPictureParameterBufferH264 *p = &c->pic.h264;
	/* The offsets of order count type 1 are in the stream's own SPS only.
	 * Interlaced pictures come back from VideoToolbox other than they are
	 * in the stream (macOS 27.3, macroblock pairs of either kind). */
	return p->seq_fields.bits.pic_order_cnt_type != 1 && p->seq_fields.bits.frame_mbs_only_flag;
}

static bool picture_build(struct kosm_va_driver *d, struct kosm_va_context *c, struct bs_writer *au) {
	struct av1_tile tiles[KOSM_VA_MAX_SLICES] = { { 0 } };
	for (uint32_t i = 0; i < c->num_slices; i++) {
		const struct kosm_va_slice *sl = &c->slices[i];
		const struct kosm_va_buffer *b = get_buffer(d, sl->data);
		if (!b || !b->data || !sl->size || sl->offset > b->alloc_bytes ||
		    sl->size > b->alloc_bytes - sl->offset)
			return false;
		size_t len = sl->size;
		if (c->codec == VDEC_CODEC_VP9) {
			/* The "slice" is the frame as it is in the stream. */
			bs_put_raw_bytes(au, b->data + sl->offset, len);
			continue;
		}
		if (c->codec == VDEC_CODEC_AV1) {
			/* As many tiles as the frame has, and none twice: all of them. */
			if (sl->tile >= c->num_slices || tiles[sl->tile].data) return false;
			tiles[sl->tile] = (struct av1_tile){ .data = b->data + sl->offset, .size = sl->size };
			continue;
		}
		const uint8_t *nal = nal_without_start_code(b->data + sl->offset, &len);
		if (!picture_put_slice(au, c, sl, nal, len)) return false;
	}
	if (c->codec == VDEC_CODEC_AV1 &&
	    !av1_build(au, &c->av1, &c->pic.av1, c->width, c->height, tiles, c->num_slices))
		return false;
	return !au->oom && au->len > 0 && au->len <= VDEC_MAX_AU;
}

static VAStatus kosm_BeginPicture(VADriverContextP ctx, VAContextID context, VASurfaceID render_target) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_context *c = get_context(d, context);
	struct kosm_va_surface *s = get_surface(d, render_target);
	if (!c || !s) {
		pthread_mutex_unlock(&d->lock);
		return !c ? VA_STATUS_ERROR_INVALID_CONTEXT : VA_STATUS_ERROR_INVALID_SURFACE;
	}
	c->cur_target = render_target;
	c->has_pic = false;
	c->has_iq = false;
	c->num_slices = 0;
	c->early_data = VA_INVALID_ID;
	c->bad_picture = false;
	pthread_mutex_unlock(&d->lock);
	return VA_STATUS_SUCCESS;
}

/* What a codec's buffers have to hold, at least. No matrix: it has none, and
 * one that comes is not looked at. */
struct codec_buffers {
	size_t picture, matrix, slice;
};

static struct codec_buffers codec_buffers(uint32_t codec) {
	switch (codec) {
	case VDEC_CODEC_H264:
		return (struct codec_buffers){ sizeof(VAPictureParameterBufferH264), sizeof(VAIQMatrixBufferH264),
					       sizeof(VASliceParameterBufferH264) };
	case VDEC_CODEC_HEVC:
		return (struct codec_buffers){ sizeof(VAPictureParameterBufferHEVC), sizeof(VAIQMatrixBufferHEVC),
					       sizeof(VASliceParameterBufferHEVC) };
	case VDEC_CODEC_AV1:
		return (struct codec_buffers){ sizeof(VADecPictureParameterBufferAV1), 0,
					       sizeof(VASliceParameterBufferAV1) };
	default:
		return (struct codec_buffers){ sizeof(VADecPictureParameterBufferVP9), 0,
					       sizeof(VASliceParameterBufferVP9) };
	}
}

static void picture_add_slices(struct kosm_va_context *c, const struct kosm_va_buffer *b) {
	if (b->size < codec_buffers(c->codec).slice ||
	    c->num_slices + (uint64_t)b->num_elements > KOSM_VA_MAX_SLICES) {
		c->bad_picture = true;
		return;
	}
	for (uint32_t i = 0; i < b->num_elements; i++) {
		struct kosm_va_slice *sl = &c->slices[c->num_slices++];
		const uint8_t *at = b->data + (size_t)i * b->size;
		*sl = (struct kosm_va_slice){ .data = c->early_data };
		if (c->codec == VDEC_CODEC_H264) {
			const VASliceParameterBufferH264 *p = (const void *)at;
			sl->offset = p->slice_data_offset;
			sl->size = p->slice_data_size;
			sl->data_at = p->slice_data_bit_offset;
			sl->l0_minus1 = p->num_ref_idx_l0_active_minus1;
			sl->l1_minus1 = p->num_ref_idx_l1_active_minus1;
		} else if (c->codec == VDEC_CODEC_VP9) {
			const VASliceParameterBufferVP9 *p = (const void *)at;
			sl->offset = p->slice_data_offset;
			sl->size = p->slice_data_size;
		} else if (c->codec == VDEC_CODEC_AV1) {
			const VASliceParameterBufferAV1 *p = (const void *)at;
			sl->offset = p->slice_data_offset;
			sl->size = p->slice_data_size;
			sl->tile = (uint32_t)p->tile_row * c->pic.av1.tile_cols + p->tile_column;
			if (!c->has_pic || p->tile_column >= c->pic.av1.tile_cols) c->bad_picture = true;
		} else {
			const VASliceParameterBufferHEVC *p = (const void *)at;
			sl->offset = p->slice_data_offset;
			sl->size = p->slice_data_size;
			sl->data_at = p->slice_data_byte_offset;
		}
	}
}

static void picture_take_buffer(struct kosm_va_context *c, const struct kosm_va_buffer *b, VABufferID id) {
	const struct codec_buffers least = codec_buffers(c->codec);
	switch (b->type) {
	case VAPictureParameterBufferType:
		if (b->alloc_bytes < least.picture) {
			c->bad_picture = true;
			break;
		}
		memcpy(&c->pic, b->data, least.picture);
		c->has_pic = true;
		break;
	case VAIQMatrixBufferType:
		if (b->alloc_bytes < least.matrix) {
			c->bad_picture = true;
			break;
		}
		memcpy(&c->iq, b->data, least.matrix);
		c->has_iq = true;
		break;
	case VASliceParameterBufferType:
		picture_add_slices(c, b);
		break;
	case VASliceDataBufferType:
		/* It belongs to the slices described since the last one, or
		 * else to those that follow. */
		if (!c->num_slices || c->slices[c->num_slices - 1].data != VA_INVALID_ID) c->early_data = id;
		for (uint32_t i = c->num_slices; i > 0 && c->slices[i - 1].data == VA_INVALID_ID; i--)
			c->slices[i - 1].data = id;
		break;
	default:
		break;
	}
}

static VAStatus kosm_RenderPicture(VADriverContextP ctx, VAContextID context, VABufferID *buffers,
				   int num_buffers) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d || !buffers || num_buffers < 0) return VA_STATUS_ERROR_INVALID_PARAMETER;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_context *c = get_context(d, context);
	VAStatus st = c ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_INVALID_CONTEXT;
	for (int i = 0; st == VA_STATUS_SUCCESS && i < num_buffers; i++) {
		struct kosm_va_buffer *b = get_buffer(d, buffers[i]);
		if (b) picture_take_buffer(c, b, buffers[i]);
		else st = VA_STATUS_ERROR_INVALID_BUFFER;
	}
	pthread_mutex_unlock(&d->lock);
	return st;
}

/* Where the picture goes. AV1 with film grain names two surfaces: one for the
 * picture with it, which is the one that is shown, and one for the picture
 * without it, which later ones are made from. The host's decoder keeps that one
 * itself and gives the other. */
static struct kosm_va_surface *picture_target(struct kosm_va_driver *d, const struct kosm_va_context *c) {
	VASurfaceID id = c->cur_target;
	if (c->codec == VDEC_CODEC_AV1 && c->has_pic &&
	    c->pic.av1.film_grain_info.film_grain_info_fields.bits.apply_grain)
		id = c->pic.av1.current_display_picture;
	return get_surface(d, id);
}

static VAStatus kosm_EndPicture(VADriverContextP ctx, VAContextID context) {
	struct kosm_va_driver *d = drv_of(ctx);
	if (!d) return VA_STATUS_ERROR_INVALID_DISPLAY;
	pthread_mutex_lock(&d->lock);
	struct kosm_va_context *c = get_context(d, context);
	struct kosm_va_surface *s = c ? picture_target(d, c) : NULL;
	VAStatus st = !c ? VA_STATUS_ERROR_INVALID_CONTEXT
		      : !s ? VA_STATUS_ERROR_INVALID_SURFACE
			   : VA_STATUS_SUCCESS;
	if (st == VA_STATUS_SUCCESS) {
		struct bs_writer au;
		bs_init(&au);
		vdec_surface_release_host(d, s);
		s->lost = false;
		/* The session first: a new one is sent every parameter set. */
		st = VA_STATUS_ERROR_DECODING_ERROR;
		if (!picture_fits(c, s)) {
			KOSM_VDEC_SAY("not a picture this driver can put together: %u slices", c->num_slices);
		} else if (!vdec_session_open(d, c, s->fourcc == VA_FOURCC_P010)) {
			KOSM_VDEC_SAY("no session on the host: %s", strerror(errno));
			st = VA_STATUS_ERROR_HW_BUSY;
		} else if (!picture_build(d, c, &au)) {
			KOSM_VDEC_SAY("a slice could not be put together");
		} else {
			st = host_decode(d, c, s, &au);
		}
		/* What was put together and did not go out was not sent. */
		if (st != VA_STATUS_SUCCESS) {
			s->lost = true;
			bs_free(&c->sent_sps);
			bs_free(&c->sent_pps);
			av1_forget(&c->av1);
		}
		bs_free(&au);
		c->cur_target = VA_INVALID_SURFACE;
	}
	pthread_mutex_unlock(&d->lock);
	return st;
}

#endif /* KOSM_VDEC_PICTURE_H */
