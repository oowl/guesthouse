/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#pragma once

static void frame_write(struct vdec_session *s, int64_t pts, size_t w, size_t h,
			const uint8_t *nv12, size_t bytes) {
	if (s->send_err) return;
	uint32_t extra = ((uint32_t)w & 0xffffu) | (((uint32_t)chroma_row(w) & 0xffffu) << 16);
	/* The guest serial driver consumes each frame in thousands of small transfers.
	 * Limit temporary space to one block and skip compression unless it saves at least 1/8. */
	s->frame_count++;
	s->nv12_bytes += bytes;
	uint32_t cmd = VDEC_RSP_FRAME;
	size_t capacity = bytes - bytes / 8;
	uint8_t *block = s->lz4 && !s->prefer_raw ? malloc(capacity) : NULL;
	if (block) {
		size_t n = compression_encode_buffer(block, capacity, nv12, bytes, NULL, COMPRESSION_LZ4_RAW);
		if (n > 0) {
			cmd = VDEC_RSP_LZ4;
			nv12 = block;
			bytes = n;
		}
	}
	s->payload_bytes += bytes;
	if (!send_hdr(s->io, cmd, s->id, (uint32_t)bytes, (uint64_t)pts, (uint32_t)w, (uint32_t)h, extra) ||
	    !write_all(s->io, nv12, bytes))
		s->send_err = 1;
	free(block);
#ifdef VDEC_TIMING
	/* In display order held frames are written after the DECODE's slot was closed: they count
	 * for that DECODE (the last one written). */
	size_t slot = s->display_order && s->ntiming > 0 ? s->ntiming - 1 : s->ntiming;
	if (s->timing && slot < VDEC_TIMING_MAX) s->timing[slot].written = mach_absolute_time();
#endif
	s->last_out_pts = pts;
	s->any_out = true;
}

/* Writes the earliest held frames until at most `keep` wait. */
static void held_emit(struct vdec_session *s, size_t keep) {
	while (s->nheld > keep) {
		struct vdec_held f = s->held[0];
		s->nheld--;
		g_held_bytes -= f.bytes;
		memmove(&s->held[0], &s->held[1], sizeof(s->held[0]) * s->nheld);
		if (f.pb) {
			frame_emit_iosurface(s, f.pts, f.pb);
			CVPixelBufferRelease(f.pb);
		} else {
			frame_write(s, f.pts, f.w, f.h, f.nv12, f.bytes);
			free(f.nv12);
		}
	}
}

static void held_drop(struct vdec_session *s) {
	for (size_t i = 0; i < s->nheld; i++) {
		g_held_bytes -= s->held[i].bytes;
		if (s->held[i].pb)
			CVPixelBufferRelease(s->held[i].pb);
		else
			free(s->held[i].nv12);
	}
	s->nheld = 0;
	s->any_out = false;
	s->late = 0;
}

/* Keeps held[] sorted by presentation time, decode order among equal times. Takes nv12 or pb. */
static void held_insert(struct vdec_session *s, uint8_t *nv12, CVPixelBufferRef pb,
			size_t bytes, size_t w, size_t h, int64_t pts) {
	if (s->any_out && pts < s->last_out_pts && s->cur_idr) {
		/* Time starts again at an IDR or BLA (a loop, a splice): everything before it has
		 * left already, so nothing is late. */
		s->any_out = false;
	} else if (s->any_out && pts < s->last_out_pts) {
		/* The stream reorders deeper than its parameter sets said: this frame leaves late,
		 * and the next ones wait one frame longer. */
		if (s->late++ == 0 && log_line()) {
			fprintf(stderr, "guesthouse-vdec: session %u: a frame came after its turn\n", s->id);
		}
		if (s->reorder < MAX_HELD - 1) s->reorder++;
	}
	if (s->nheld == MAX_HELD) held_emit(s, MAX_HELD - 1);
	size_t i = s->nheld;
	while (i > 0 && s->held[i - 1].pts > pts) i--;
	memmove(&s->held[i + 1], &s->held[i], sizeof(s->held[0]) * (s->nheld - i));
	s->held[i] = (struct vdec_held){ .nv12 = nv12, .pb = pb, .bytes = bytes, .w = (uint32_t)w, .h = (uint32_t)h,
					 .pts = pts };
	s->nheld++;
	g_held_bytes += bytes;
	/* Over the connection's budget: this session's earliest frames leave now. Either that
	 * brings the total back under it or this session holds nothing, so the total stays
	 * bounded by the budget whatever the other sessions hold. */
	while (g_held_bytes > MAX_HELD_BYTES && s->nheld > 0) held_emit(s, s->nheld - 1);
}

static void dec_callback(void *decompressionOutputRefCon, void *sourceFrameRefCon,
			 OSStatus status, VTDecodeInfoFlags infoFlags,
			 CVImageBufferRef imageBuffer, CMTime pts, CMTime dur) {
	struct vdec_session *s = decompressionOutputRefCon;
	(void)sourceFrameRefCon;
	(void)infoFlags;
	(void)dur;
	if (status != noErr || !imageBuffer) s->send_err = s->dec_err = 1;
	if (s->send_err || s->unseen) return;
#ifdef VDEC_TIMING
	struct vdec_timing *tm = s->timing && s->ntiming < VDEC_TIMING_MAX ? &s->timing[s->ntiming] : NULL;
	if (tm) tm->callback = mach_absolute_time();
#endif
	int64_t pts_val = CMTIME_IS_VALID(pts) ? pts.value : 0;
	if (s->iosurface) {
		CVPixelBufferRef pb = (CVPixelBufferRef)imageBuffer;
		size_t w = CVPixelBufferGetWidth(pb);
		size_t h = CVPixelBufferGetHeight(pb);
		if (!w || !h || w > VDEC_MAX_SIDE || h > VDEC_MAX_SIDE || !CVPixelBufferGetIOSurface(pb)) {
			s->send_err = 1;
			return;
		}
#ifdef VDEC_TIMING
		if (tm) tm->copied = mach_absolute_time();
#endif
		if (s->display_order) {
			size_t bpc = pb_fourcc(pb) == VDEC_FOURCC_P010 ? 2 : 1;
			size_t est = bpc * (w * h + chroma_row(w) * ((h + 1) / 2));
			held_insert(s, NULL, CVPixelBufferRetain(pb), est, w, h, pts_val);
			return;
		}
		frame_emit_iosurface(s, pts_val, pb);
		return;
	}
	size_t w = 0, h = 0, total = 0;
	uint8_t *packed = frame_pack((CVPixelBufferRef)imageBuffer, &w, &h, &total);
	if (!packed) { s->send_err = 1; return; }
#ifdef VDEC_TIMING
	if (tm) tm->copied = mach_absolute_time();
#endif
	if (s->display_order) {
		held_insert(s, packed, NULL, total, w, h, pts_val);
		return;
	}
	frame_write(s, pts_val, w, h, packed, total);
	free(packed);
}

static void session_destroy(struct vdec_session *s) {
	if (s->lz4 && s->frame_count && log_line()) {
		fprintf(stderr, "guesthouse-vdec: session %u: %llu frames, %llu NV12 bytes, %llu payload bytes\n",
			s->id, (unsigned long long)s->frame_count, (unsigned long long)s->nv12_bytes,
			(unsigned long long)s->payload_bytes);
	}
#ifdef VDEC_TIMING
	if (s->timing) {
		mach_timebase_info_data_t tb;
		mach_timebase_info(&tb);
		for (size_t i = 0; i < s->ntiming; i++) {
			const struct vdec_timing *t = &s->timing[i];
			if (!t->callback || !t->written || t->written < t->copied) continue;
			fprintf(stderr, "vdec-timing %zu decode_ns %llu copy_ns %llu write_ns %llu call_ns %llu\n", i,
				(unsigned long long)((t->callback - t->submit) * tb.numer / tb.denom),
				(unsigned long long)((t->copied - t->callback) * tb.numer / tb.denom),
				(unsigned long long)((t->written - t->copied) * tb.numer / tb.denom),
				(unsigned long long)((t->waited - t->submit) * tb.numer / tb.denom));
		}
		free(s->timing);
	}
#endif
	if (s->dec) {
		VTDecompressionSessionWaitForAsynchronousFrames(s->dec);
		VTDecompressionSessionInvalidate(s->dec);
		CFRelease(s->dec);
		s->dec = NULL;
	}
	if (s->fmt) {
		CFRelease(s->fmt);
		s->fmt = NULL;
	}
	g_area -= s->area;
	held_drop(s);
	exported_drop_all(s);
	if (s->iosurface) mach_close_session(s->id);
	memset(s, 0, sizeof(*s));
}

/* The depth of the newest SPS; the deepest any stream may need if it cannot be read. */
static void session_reorder(struct vdec_session *s) {
	if (!s->nsps) return;
	const struct vdec_ps *sps = &s->sps[s->nsps - 1];
	int n = s->codec == VDEC_CODEC_H264 ? sps_reorder_h264(sps->data, sps->len, &s->order)
					    : sps_reorder_hevc(sps->data, sps->len);
	uint32_t want = n < 0 ? MAX_HELD - 1 : (uint32_t)n;
	if (want != s->logged_reorder && log_line()) {
		s->logged_reorder = want;
		fprintf(stderr, "guesthouse-vdec: session %u: %s, frames wait for %u later one(s)%s\n", s->id,
			s->codec == VDEC_CODEC_H264 ? "H.264" : "HEVC", want, n < 0 ? " (SPS not read)" : "");
	}
	s->reorder = want;
}

static bool decoder_for(struct vdec_session *s, CMVideoFormatDescriptionRef fmt);

/* The decoder for the parameter sets the session has (H.264 and HEVC). */
static bool ensure_decoder(struct vdec_session *s) {
	if (s->dec && !s->params_dirty) return true;
	s->too_large = false;
	if (!s->nsps || !s->npps) return false;
	if (s->codec == VDEC_CODEC_HEVC && !s->nvps) return false;

	CMVideoFormatDescriptionRef fmt = NULL;
	OSStatus st = noErr;
	if (s->codec == VDEC_CODEC_H264) {
		const uint8_t *ptrs[MAX_PS_COUNT * 2];
		size_t sizes[MAX_PS_COUNT * 2];
		size_t cnt = 0;
		for (size_t i = 0; i < s->nsps; i++) { ptrs[cnt] = s->sps[i].data; sizes[cnt++] = s->sps[i].len; }
		for (size_t i = 0; i < s->npps; i++) { ptrs[cnt] = s->pps[i].data; sizes[cnt++] = s->pps[i].len; }
		st = CMVideoFormatDescriptionCreateFromH264ParameterSets(kCFAllocatorDefault, cnt, ptrs, sizes, 4, &fmt);
	} else {
		const uint8_t *ptrs[MAX_PS_COUNT * 3];
		size_t sizes[MAX_PS_COUNT * 3];
		size_t cnt = 0;
		for (size_t i = 0; i < s->nvps; i++) { ptrs[cnt] = s->vps[i].data; sizes[cnt++] = s->vps[i].len; }
		for (size_t i = 0; i < s->nsps; i++) { ptrs[cnt] = s->sps[i].data; sizes[cnt++] = s->sps[i].len; }
		for (size_t i = 0; i < s->npps; i++) { ptrs[cnt] = s->pps[i].data; sizes[cnt++] = s->pps[i].len; }
		st = CMVideoFormatDescriptionCreateFromHEVCParameterSets(kCFAllocatorDefault, cnt, ptrs, sizes, 4, NULL, &fmt);
	}
	return st == noErr && fmt && decoder_for(s, fmt);
}

/* Makes the session's decoder one for `fmt`, which it takes. */
static bool decoder_for(struct vdec_session *s, CMVideoFormatDescriptionRef fmt) {
	/* The picture size is the guest's word (its stream's headers). A decoder is made only for one
	 * that a frame may have (frame_pack takes no larger one), and only while all decoders of the
	 * connection stay within MAX_PICTURE_AREA; the decoder there was stays as it is. */
	CMVideoDimensions dim = CMVideoFormatDescriptionGetDimensions(fmt);
	uint64_t area = dim.width > 0 && dim.height > 0 ? (uint64_t)dim.width * (uint64_t)dim.height : 0;
	s->too_large = !area || (uint32_t)dim.width > VDEC_MAX_SIDE || (uint32_t)dim.height > VDEC_MAX_SIDE ||
		       g_area - s->area + area > MAX_PICTURE_AREA;
	if (s->too_large) {
		CFRelease(fmt);
		return false;
	}
	if (s->display_order) session_reorder(s);

	if (s->dec) {
		if (VTDecompressionSessionCanAcceptFormatDescription(s->dec, fmt)) {
			if (s->fmt) CFRelease(s->fmt);
			s->fmt = fmt;
			s->params_dirty = false;
			g_area += area - s->area;
			s->area = area;
			return true;
		}
		VTDecompressionSessionWaitForAsynchronousFrames(s->dec);
		VTDecompressionSessionInvalidate(s->dec);
		CFRelease(s->dec);
		s->dec = NULL;
	}
	g_area -= s->area;
	s->area = 0;
	if (s->fmt) CFRelease(s->fmt);
	s->fmt = fmt;

	NSDictionary *spec = @{
		(__bridge NSString *)kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder : @YES,
	};
	OSType pix_fmt = (s->iosurface && s->ten_bit)
		? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
		: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
	NSDictionary *attrs = s->iosurface ? @{
		(__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(pix_fmt),
		(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
		(__bridge NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
	} : @{
		(__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(pix_fmt),
		(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
	};
	VTDecompressionOutputCallbackRecord cb = { .decompressionOutputCallback = dec_callback, .decompressionOutputRefCon = s };
	OSStatus st = VTDecompressionSessionCreate(kCFAllocatorDefault, s->fmt,
						   (__bridge CFDictionaryRef)spec,
						   (__bridge CFDictionaryRef)attrs,
						   &cb, &s->dec);
	s->params_dirty = false;
	if (st == noErr && s->dec && s->display_order && log_line()) {
		CFTypeRef hardware = NULL;
		VTSessionCopyProperty(s->dec, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
				      kCFAllocatorDefault, &hardware);
		fprintf(stderr, "guesthouse-vdec: session %u: hardware %s\n", s->id,
			hardware == kCFBooleanTrue ? "yes" : hardware == kCFBooleanFalse ? "no" : "unknown");
		if (hardware) CFRelease(hardware);
	}
	if (st != noErr || !s->dec) return false;
	s->area = area;
	g_area += area;
	return true;
}

static size_t find_start_code(const uint8_t *buf, size_t len, size_t off, size_t *sc_len) {
	for (size_t i = off; i + 2 < len; i++) {
		if (buf[i] == 0 && buf[i + 1] == 0) {
			if (buf[i + 2] == 1) { *sc_len = 3; return i; }
			if (i + 3 < len && buf[i + 2] == 0 && buf[i + 3] == 1) { *sc_len = 4; return i; }
		}
	}
	*sc_len = 0;
	return len;
}

/* With no declared depth, a progressive stream can still prove that there
 * is no gap for a B picture. Follow consecutive picture order counts from
 * IDR, never sample durations or the number of reference frames. A gap
 * (including encoders counting by twos) restores the full DPB until IDR. */
static bool h264_consecutive(struct vdec_session *s, const uint8_t *slice, size_t len, bool idr) {
	struct h264_order *o = &s->order;
	if (!o->poc_bits || s->nsps != 1 || s->npps != 1 || !slice || (!idr && !o->consecutive))
		return false;
	struct rbsp r;
	rbsp_init(&r, s->pps->data + 1, s->pps->len - 1);
	uint32_t pps = rb_ue(&r), sps = rb_ue(&r);
	rb_u(&r, 1);
	if (rb_u(&r, 1) || r.bad || sps != (uint32_t)s->sps->id) return false; /* bottom field offset */
	rbsp_init(&r, slice + 1, len > 33 ? 32 : len - 1);
	if (rb_ue(&r) != 0) return false;
	uint32_t type = rb_ue(&r);
	if (type > 9 || type % 5 != (idr ? 2u : 0u) || rb_ue(&r) != pps) return false;
	rb_u(&r, o->frame_bits);
	if (idr) rb_ue(&r);
	uint32_t poc = rb_u(&r, o->poc_bits);
	if (r.bad || poc != (idr ? 0 : o->next_poc)) return false;
	o->next_poc = (poc + 1) & ((1u << o->poc_bits) - 1);
	return true;
}

/* One unit into the session's decoder. The callback has run when it returns. */
static bool submit_unit(struct vdec_session *s, const uint8_t *unit, size_t len, uint64_t pts) {
	bool ok = true;
	CMBlockBufferRef bb = NULL;
	OSStatus st = CMBlockBufferCreateWithMemoryBlock(kCFAllocatorDefault, (void *)unit, len,
							 kCFAllocatorNull, NULL, 0, len, 0, &bb);
	if (st == noErr && bb) {
		CMSampleBufferRef sb = NULL;
		CMSampleTimingInfo ti = {
			.duration = kCMTimeInvalid,
			.presentationTimeStamp = CMTimeMake((int64_t)pts, 10000000),
			.decodeTimeStamp = kCMTimeInvalid,
		};
		st = CMSampleBufferCreateReady(kCFAllocatorDefault, bb, s->fmt, 1, 1, &ti, 1, &len, &sb);
		if (st == noErr && sb) {
#ifdef VDEC_TIMING
			if (!s->timing) s->timing = calloc(VDEC_TIMING_MAX, sizeof(*s->timing));
			if (s->timing && s->ntiming < VDEC_TIMING_MAX) s->timing[s->ntiming].submit = mach_absolute_time();
#endif
			/* With neither asynchronous nor temporal processing enabled,
			 * VideoToolbox completes the callback before returning. */
			st = VTDecompressionSessionDecodeFrame(s->dec, sb, 0, NULL, NULL);
#ifdef VDEC_TIMING
			if (s->timing && s->ntiming < VDEC_TIMING_MAX) s->timing[s->ntiming++].waited = mach_absolute_time();
#endif
			CFRelease(sb);
		}
		CFRelease(bb);
		if (st != noErr) ok = false;
	} else {
		if (bb) CFRelease(bb);
		ok = false;
	}
	return ok;
}

/* H.264 and HEVC: an Annex B access unit. */
static bool parse_and_decode(struct vdec_session *s, const uint8_t *buf, size_t len, uint64_t pts, bool decode_vcl) {
	/* A unit behind a 3-byte start code grows by one byte (its 4-byte length), and every unit
	 * takes at least 4 bytes of the input, so the AVCC copy is at most len + len / 4. */
	uint8_t *avcc = decode_vcl ? malloc(len + len / 4 + 4) : NULL;
	if (decode_vcl && !avcc) return false;
	size_t avcc_len = 0;
	size_t pos = 0, sc_len = 0;
	bool idr = false, no_leading = false;
	const uint8_t *slice = NULL;
	size_t slice_len = 0;

	pos = find_start_code(buf, len, 0, &sc_len);
	while (pos < len) {
		size_t nal_start = pos + sc_len;
		size_t next_sc = 0;
		size_t nal_end = find_start_code(buf, len, nal_start, &next_sc);
		size_t nal_len = nal_end - nal_start;
		if (nal_len > 0) {
			const uint8_t *nal = buf + nal_start;
			bool is_ps = false;
			if (s->codec == VDEC_CODEC_H264) {
				uint8_t t = nal[0] & 0x1f;
				if (!slice && (t == 1 || t == 5)) {
					slice = nal;
					slice_len = nal_len;
				}
				if (t == 7) { s->params_dirty |= ps_store(s->sps, &s->nsps, nal, nal_len, ps_id(s->codec, t, nal, nal_len)); is_ps = true; }
				else if (t == 8) { s->params_dirty |= ps_store(s->pps, &s->npps, nal, nal_len, ps_id(s->codec, t, nal, nal_len)); is_ps = true; }
				else if (t == 9) is_ps = true;
				else if (t == 5) idr = no_leading = true;
			} else {
				uint8_t t = (nal[0] >> 1) & 0x3f;
				if (t == 32) { s->params_dirty |= ps_store(s->vps, &s->nvps, nal, nal_len, ps_id(s->codec, t, nal, nal_len)); is_ps = true; }
				else if (t == 33) { s->params_dirty |= ps_store(s->sps, &s->nsps, nal, nal_len, ps_id(s->codec, t, nal, nal_len)); is_ps = true; }
				else if (t == 34) { s->params_dirty |= ps_store(s->pps, &s->npps, nal, nal_len, ps_id(s->codec, t, nal, nal_len)); is_ps = true; }
				else if (t == 35) is_ps = true;
				else if (t >= 16 && t <= 20) {
					idr = true;
					no_leading = t == 18 || t == 20; /* BLA_N_LP, IDR_N_LP */
				}
			}
			if (!is_ps && decode_vcl && avcc) {
				uint32_t be_len = CFSwapInt32HostToBig((uint32_t)nal_len);
				memcpy(avcc + avcc_len, &be_len, 4);
				memcpy(avcc + avcc_len + 4, nal, nal_len);
				avcc_len += 4 + nal_len;
			}
		}
		pos = nal_end;
		sc_len = next_sc;
	}

	bool ok = true;
	if (decode_vcl && avcc_len > 0) {
		/* In continuous playback an IDR without leading pictures can
		 * stay behind the queued frames. Emptying the queue here would
		 * stall one DECODE on several full serial transfers every GOP. */
		bool continuous = no_leading && !s->params_dirty && s->nheld &&
				  s->held[s->nheld - 1].pts <= (int64_t)pts;
		if (!ensure_decoder(s)) {
			free(avcc);
			return false;
		}
		/* Every frame decoded before an IDR or BLA is shown before it. */
		if (s->display_order && idr && !continuous) held_emit(s, 0);
		s->cur_idr = idr;
		s->order.consecutive = s->display_order && !s->nheld && s->codec == VDEC_CODEC_H264 &&
				       h264_consecutive(s, slice, slice_len, idr);
		ok = submit_unit(s, avcc, avcc_len, pts);
		/* H.264 IDRs and HEVC random access pictures without leading
		 * pictures are first in display order. Don't wait for the DPB
		 * to fill before a player can paint a seek preview. */
		if (s->display_order) {
			bool immediate = (no_leading && !continuous) || (s->order.consecutive && !s->late);
			held_emit(s, immediate ? 0 : s->reorder);
		}
	}
	free(avcc);
	return ok;
}

/* A VP9 format description: no parameter sets, but a vpcC atom. The range is written as limited
 * whatever the stream says: VideoToolbox then hands the samples out as they are in the stream, and
 * the guest, which reads the stream's headers itself, knows what they mean. */
static CMVideoFormatDescriptionRef vp9_format_description(const struct vp9_format *f) {
	const uint8_t atom[12] = {
		1, 0, 0, 0,                                /* version 1 */
		(uint8_t)f->profile,
		62,                                        /* level 6.2: the most there is */
		(uint8_t)(f->bits << 4 | 1u << 1),         /* 4:2:0, limited range */
		1, 1, 1,                                   /* BT.709 */
		0, 0,
	};
	NSDictionary *extensions = @{
		(__bridge NSString *)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms : @{
			@"vpcC" : [NSData dataWithBytes:atom length:sizeof(atom)],
		},
	};
	CMVideoFormatDescriptionRef fmt = NULL;
	OSStatus st = CMVideoFormatDescriptionCreate(kCFAllocatorDefault, kCMVideoCodecType_VP9, (int32_t)f->w,
						     (int32_t)f->h, (__bridge CFDictionaryRef)extensions, &fmt);
	return st == noErr ? fmt : NULL;
}

/* VP9: a frame or a superframe. One picture comes out of it, that of its last frame, whether the
 * frame is to be shown or not: a program that is handed frames one by one keeps a hidden one for
 * the show_existing_frame that may follow. */
static bool decode_vp9(struct vdec_session *s, const uint8_t *buf, size_t len, uint64_t pts) {
	struct vp9_format fmt = s->vp9;
	uint8_t have = s->vp9_have;
	s->vp9_have = 0; /* until this unit is decoded: only a whole frame helps after one that was not */
	s->too_large = false;
	if (!vp9_unit_read(buf, len, &fmt, &have)) return false;
	if (!s->dec || memcmp(&fmt, &s->vp9, sizeof(fmt)) != 0) {
		CMVideoFormatDescriptionRef desc = vp9_format_description(&fmt);
		if (!desc || !decoder_for(s, desc)) return false;
		s->vp9 = fmt;
	}
	/* Pictures come in the order they are shown in, and time may start again at any of them. */
	s->cur_idr = true;
	s->dec_err = 0;
	if (!submit_unit(s, buf, len, pts) || s->dec_err) return false;
	s->vp9_have = have;
	if (s->display_order) held_emit(s, 0);
	return true;
}

/* An AV1 format description: an av1C atom, which has the sequence header in it. */
static CMVideoFormatDescriptionRef av1_format_description(const struct av1_sequence *q, const struct av1_obu *obu) {
	NSMutableData *atom = [NSMutableData dataWithBytes:(const uint8_t[4]){
		0x81,                                      /* version 1 */
		(uint8_t)q->level,                         /* profile 0 */
		(uint8_t)(q->tier << 7 | (q->bits == 10 ? 0x40u : 0u) | 0x0cu), /* 4:2:0 */
		0,
	} length:4];
	[atom appendBytes:obu->whole length:obu->whole_len];
	NSDictionary *extensions = @{
		(__bridge NSString *)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms : @{@"av1C" : atom},
	};
	CMVideoFormatDescriptionRef fmt = NULL;
	OSStatus st = CMVideoFormatDescriptionCreate(kCFAllocatorDefault, kCMVideoCodecType_AV1, (int32_t)q->max_w,
						     (int32_t)q->max_h, (__bridge CFDictionaryRef)extensions, &fmt);
	return st == noErr ? fmt : NULL;
}

/* AV1: a sequence header and one frame or more. As with VP9 the picture of the last one comes out,
 * hidden or not, and after a frame that was not decoded only one that needs no other helps.
 *
 * VideoToolbox makes pictures of the size the stream says, whatever the format description does, so
 * the sizes in the stream are the ones to look at. */
static bool decode_av1(struct vdec_session *s, const uint8_t *buf, size_t len, uint64_t pts) {
	struct av1_obu sequence, frames[AV1_MAX_FRAMES];
	struct av1_sequence q;
	uint8_t have = s->av1_have;
	s->av1_have = 0;
	s->too_large = false;
	const size_t n = av1_unit_read(buf, len, &sequence, frames);
	if (!n || !av1_sequence_read(sequence.payload, sequence.payload_len, &q)) return false;
	const bool same = s->dec && s->av1_sequence_len == sequence.whole_len &&
			  memcmp(s->av1_sequence, sequence.whole, sequence.whole_len) == 0;
	if (!same) have = 0;
	for (size_t i = 0; i < n; i++)
		if (!av1_frame_read(frames[i].payload, frames[i].payload_len, &q, &have)) return false;
	if (!same) {
		s->av1_sequence_len = 0;
		CMVideoFormatDescriptionRef desc = av1_format_description(&q, &sequence);
		if (!desc || !decoder_for(s, desc)) return false;
		memcpy(s->av1_sequence, sequence.whole, sequence.whole_len);
		s->av1_sequence_len = sequence.whole_len;
	}
	s->cur_idr = true; /* as with VP9: pictures come in the order they are shown in */
	s->dec_err = 0;
	for (size_t i = 0; i < n; i++) {
		s->unseen = i + 1 < n;
		const bool ok = submit_unit(s, frames[i].whole, frames[i].whole_len, pts);
		s->unseen = false;
		if (!ok || s->dec_err) return false;
	}
	s->av1_have = have;
	if (s->display_order) held_emit(s, 0);
	return true;
}

/* Whether this Mac decodes the codec. Its answer to an OPEN is how a guest learns that. */
static bool codec_known(uint32_t codec) {
	static int vp9 = -1, av1 = -1;
	switch (codec) {
	case VDEC_CODEC_H264:
	case VDEC_CODEC_HEVC:
		return true;
	case VDEC_CODEC_VP9:
		if (vp9 < 0) {
			VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_VP9);
			vp9 = VTIsHardwareDecodeSupported(kCMVideoCodecType_VP9);
		}
		return vp9 > 0;
	case VDEC_CODEC_AV1: /* from M3 on */
		if (av1 < 0) av1 = VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1);
		return av1 > 0;
	default:
		return false;
	}
}

static bool codec_has_parameter_sets(uint32_t codec) {
	return codec == VDEC_CODEC_H264 || codec == VDEC_CODEC_HEVC;
}

/* What a DECODE brings. */
static bool decode_unit(struct vdec_session *s, const uint8_t *buf, size_t len, uint64_t pts) {
	switch (s->codec) {
	case VDEC_CODEC_VP9:
		return decode_vp9(s, buf, len, pts);
	case VDEC_CODEC_AV1:
		return decode_av1(s, buf, len, pts);
	default:
		return parse_and_decode(s, buf, len, pts, true);
	}
}
