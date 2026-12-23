/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#pragma once

static const char *g_vdec_service;
static mach_port_t g_mach_service = MACH_PORT_NULL;
static mach_port_t g_mach_alive = MACH_PORT_NULL;
static mach_port_t g_mach_reply = MACH_PORT_NULL;
static mach_timebase_info_data_t g_tb;

static uint64_t mono_ns(void) {
	if (g_tb.denom == 0) mach_timebase_info(&g_tb);
	return mach_absolute_time() * g_tb.numer / g_tb.denom;
}

static void mach_disconnect(void) {
	if (MACH_PORT_VALID(g_mach_service)) {
		mach_port_deallocate(mach_task_self(), g_mach_service);
		g_mach_service = MACH_PORT_NULL;
	}
}

static bool mach_ensure_ports(void) {
	mach_port_t self = mach_task_self();
	if (!MACH_PORT_VALID(g_mach_reply)) {
		if (mach_port_allocate(self, MACH_PORT_RIGHT_RECEIVE, &g_mach_reply) != KERN_SUCCESS)
			return false;
	}
	if (!MACH_PORT_VALID(g_mach_alive)) {
		if (mach_port_allocate(self, MACH_PORT_RIGHT_RECEIVE, &g_mach_alive) != KERN_SUCCESS)
			return false;
		if (mach_port_insert_right(self, g_mach_alive, g_mach_alive, MACH_MSG_TYPE_MAKE_SEND) != KERN_SUCCESS) {
			mach_port_mod_refs(self, g_mach_alive, MACH_PORT_RIGHT_RECEIVE, -1);
			g_mach_alive = MACH_PORT_NULL;
			return false;
		}
	}
	return true;
}

static bool mach_connect(bool force_reconnect) {
	if (!g_vdec_service || !g_vdec_service[0]) return false;
	if (force_reconnect) mach_disconnect();
	if (MACH_PORT_VALID(g_mach_service)) return true;
	if (!mach_ensure_ports()) return false;

	mach_port_t port = MACH_PORT_NULL;
	kern_return_t kr = bootstrap_look_up(bootstrap_port, g_vdec_service, &port);
	if (kr != KERN_SUCCESS || !MACH_PORT_VALID(port)) return false;

	union {
		vdec_mach_hello_msg req;
		struct {
			vdec_mach_hello_ack_msg ack;
			mach_msg_trailer_t trailer;
		} rsp;
	} msg;
	memset(&msg, 0, sizeof(msg));
	msg.req.header.msgh_bits = MACH_MSGH_BITS_SET(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE, 0,
						      MACH_MSGH_BITS_COMPLEX);
	msg.req.header.msgh_size = sizeof(msg.req);
	msg.req.header.msgh_remote_port = port;
	msg.req.header.msgh_local_port = g_mach_reply;
	msg.req.header.msgh_id = VDEC_MACH_MSG_HELLO;
	msg.req.body.msgh_descriptor_count = 1;
	msg.req.alive_port.name = g_mach_alive;
	msg.req.alive_port.disposition = MACH_MSG_TYPE_COPY_SEND;
	msg.req.alive_port.type = MACH_MSG_PORT_DESCRIPTOR;
	msg.req.version = VDEC_MACH_VERSION;
	msg.req.flags = 0;

	kr = mach_msg(&msg.req.header, MACH_SEND_MSG | MACH_RCV_MSG | MACH_SEND_TIMEOUT | MACH_RCV_TIMEOUT,
		      sizeof(msg.req), sizeof(msg.rsp), g_mach_reply, VDEC_MACH_TIMEOUT_MS, MACH_PORT_NULL);
	if (kr != MACH_MSG_SUCCESS || msg.rsp.ack.header.msgh_id != VDEC_MACH_MSG_HELLO_ACK ||
	    msg.rsp.ack.header.msgh_size < sizeof(vdec_mach_hello_ack_msg) ||
	    msg.rsp.ack.status != VDEC_MACH_STATUS_OK) {
		mach_port_deallocate(mach_task_self(), port);
		return false;
	}
	g_mach_service = port;
	return true;
}

static bool mach_import_surface(uint32_t session_id, uint64_t frame_id, int64_t pts,
				uint32_t w, uint32_t h, uint32_t fourcc, IOSurfaceRef surf,
				vdec_mach_import_ack_msg *ack_out) {
	for (int attempt = 0; attempt < 2; attempt++) {
		if (!mach_connect(attempt > 0)) return false;
		mach_port_t surf_port = IOSurfaceCreateMachPort(surf);
		if (!MACH_PORT_VALID(surf_port)) return false;

		union {
			vdec_mach_import_msg req;
			struct {
				vdec_mach_import_ack_msg ack;
				mach_msg_trailer_t trailer;
			} rsp;
		} msg;
		memset(&msg, 0, sizeof(msg));
		msg.req.header.msgh_bits = MACH_MSGH_BITS_SET(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE,
							      0, MACH_MSGH_BITS_COMPLEX);
		msg.req.header.msgh_size = sizeof(msg.req);
		msg.req.header.msgh_remote_port = g_mach_service;
		msg.req.header.msgh_local_port = g_mach_reply;
		msg.req.header.msgh_id = VDEC_MACH_MSG_IMPORT;
		msg.req.body.msgh_descriptor_count = 1;
		msg.req.surface.name = surf_port;
		msg.req.surface.disposition = MACH_MSG_TYPE_MOVE_SEND;
		msg.req.surface.type = MACH_MSG_PORT_DESCRIPTOR;
		msg.req.version = VDEC_MACH_VERSION;
		msg.req.session_id = session_id;
		msg.req.width = w;
		msg.req.height = h;
		msg.req.fourcc = fourcc;
		msg.req.flags = 0;
		msg.req.frame_id = frame_id;
		msg.req.pts = (uint64_t)pts;
		msg.req.send_ts_ns = mono_ns();

		kern_return_t kr = mach_msg(&msg.req.header,
					    MACH_SEND_MSG | MACH_RCV_MSG | MACH_SEND_TIMEOUT | MACH_RCV_TIMEOUT,
					    sizeof(msg.req), sizeof(msg.rsp), g_mach_reply, VDEC_MACH_TIMEOUT_MS,
					    MACH_PORT_NULL);
		if (kr == MACH_SEND_TIMED_OUT || kr == MACH_SEND_INTERRUPTED) {
			mach_msg_destroy(&msg.req.header);
			return false;
		}
		if ((kr & MACH_MSG_MASK) == MACH_SEND_INVALID_DEST) {
			mach_port_deallocate(mach_task_self(), surf_port);
			mach_disconnect();
			continue;
		}
		if (kr != MACH_MSG_SUCCESS) {
			if (kr < MACH_RCV_IN_PROGRESS)
				mach_port_deallocate(mach_task_self(), surf_port);
			return false;
		}
		if (msg.rsp.ack.header.msgh_id != VDEC_MACH_MSG_IMPORT_ACK ||
		    msg.rsp.ack.header.msgh_size < sizeof(vdec_mach_import_ack_msg))
			return false;
		*ack_out = msg.rsp.ack;
		return true;
	}
	return false;
}

static bool mach_release_surface(uint32_t session_id, uint32_t handle) {
	if (!MACH_PORT_VALID(g_mach_service) || !handle) return false;
	union {
		vdec_mach_release_msg req;
		struct {
			vdec_mach_release_ack_msg ack;
			mach_msg_trailer_t trailer;
		} rsp;
	} msg;
	memset(&msg, 0, sizeof(msg));
	msg.req.header.msgh_bits = MACH_MSGH_BITS_SET(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE, 0, 0);
	msg.req.header.msgh_size = sizeof(msg.req);
	msg.req.header.msgh_remote_port = g_mach_service;
	msg.req.header.msgh_local_port = g_mach_reply;
	msg.req.header.msgh_id = VDEC_MACH_MSG_RELEASE;
	msg.req.version = VDEC_MACH_VERSION;
	msg.req.session_id = session_id;
	msg.req.surface_handle = handle;
	kern_return_t kr = mach_msg(&msg.req.header,
				    MACH_SEND_MSG | MACH_RCV_MSG | MACH_SEND_TIMEOUT | MACH_RCV_TIMEOUT,
				    sizeof(msg.req), sizeof(msg.rsp), g_mach_reply, VDEC_MACH_TIMEOUT_MS,
				    MACH_PORT_NULL);
	if (kr == MACH_SEND_INVALID_DEST) mach_disconnect();
	return kr == MACH_MSG_SUCCESS && msg.rsp.ack.header.msgh_id == VDEC_MACH_MSG_RELEASE_ACK;
}

static void mach_close_session(uint32_t session_id) {
	if (!MACH_PORT_VALID(g_mach_service)) return;
	union {
		vdec_mach_close_msg req;
		struct {
			vdec_mach_close_ack_msg ack;
			mach_msg_trailer_t trailer;
		} rsp;
	} msg;
	memset(&msg, 0, sizeof(msg));
	msg.req.header.msgh_bits = MACH_MSGH_BITS_SET(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE, 0, 0);
	msg.req.header.msgh_size = sizeof(msg.req);
	msg.req.header.msgh_remote_port = g_mach_service;
	msg.req.header.msgh_local_port = g_mach_reply;
	msg.req.header.msgh_id = VDEC_MACH_MSG_CLOSE_SESSION;
	msg.req.version = VDEC_MACH_VERSION;
	msg.req.session_id = session_id;
	kern_return_t kr = mach_msg(&msg.req.header,
				    MACH_SEND_MSG | MACH_RCV_MSG | MACH_SEND_TIMEOUT | MACH_RCV_TIMEOUT,
				    sizeof(msg.req), sizeof(msg.rsp), g_mach_reply, VDEC_MACH_TIMEOUT_MS,
				    MACH_PORT_NULL);
	if (kr == MACH_SEND_INVALID_DEST) mach_disconnect();
}

static void exported_drop_handle(struct vdec_session *s, uint32_t handle) {
	if (!handle) return;
	for (size_t i = 0; i < VDEC_MACH_MAX_SLOTS; i++) {
		if (s->exported[i].pb && s->exported[i].handle == handle) {
			CVPixelBufferRelease(s->exported[i].pb);
			memset(&s->exported[i], 0, sizeof(s->exported[i]));
		}
	}
}

static void exported_store(struct vdec_session *s, uint32_t handle, uint32_t fourcc,
			   int64_t pts, CVPixelBufferRef pb) {
	exported_drop_handle(s, handle);
	size_t slot = VDEC_MACH_MAX_SLOTS;
	for (size_t i = 0; i < VDEC_MACH_MAX_SLOTS; i++) {
		if (!s->exported[i].pb) { slot = i; break; }
	}
	if (slot == VDEC_MACH_MAX_SLOTS) {
		slot = 0;
		CVPixelBufferRelease(s->exported[0].pb);
	}
	s->exported[slot] = (struct vdec_exported){
		.handle = handle,
		.fourcc = fourcc,
		.pts = pts,
		.pb = CVPixelBufferRetain(pb),
	};
}

static void exported_drop_all(struct vdec_session *s) {
	for (size_t i = 0; i < VDEC_MACH_MAX_SLOTS; i++) {
		if (s->exported[i].pb) {
			CVPixelBufferRelease(s->exported[i].pb);
			memset(&s->exported[i], 0, sizeof(s->exported[i]));
		}
	}
}

static uint32_t pb_fourcc(CVPixelBufferRef pb) {
	OSType fmt = CVPixelBufferGetPixelFormatType(pb);
	if (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
	    fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange)
		return VDEC_FOURCC_P010;
	return VDEC_FOURCC_NV12;
}

/* The decoder waits in read() for the guest's next message, in write() for QEMU to take a frame,
 * or inside VideoToolbox, and none of them returns for a signal: a flag set here was only seen
 * once the guest sent something more. Nothing needs to be put in order before the end. */

/* Samples in a packed row of chroma: pairs, so one more than the luma of an odd width (VP9 has such
 * pictures; H.264 and HEVC in 4:2:0 do not). */
static size_t chroma_row(size_t w) {
	return (w + 1) & ~(size_t)1;
}

static uint8_t *frame_pack_planar(CVPixelBufferRef pb, size_t *w_out, size_t *h_out, size_t *bytes_out,
				  size_t *row_bytes_out) {
	if (CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
		return NULL;
	size_t w = CVPixelBufferGetWidth(pb);
	size_t h = CVPixelBufferGetHeight(pb);
	size_t uv_h = (h + 1) / 2;
	size_t bpc = pb_fourcc(pb) == VDEC_FOURCC_P010 ? 2 : 1;
	size_t row_bytes = w * bpc;
	size_t y_bytes = row_bytes * h;
	size_t uv_row = chroma_row(w) * bpc;
	size_t uv_bytes = uv_row * uv_h;
	size_t total = y_bytes + uv_bytes;
	const uint8_t *y_src = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
	size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
	const uint8_t *uv_src = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
	size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
	bool fits = w && h && w <= VDEC_MAX_SIDE && h <= VDEC_MAX_SIDE &&
		    CVPixelBufferGetPlaneCount(pb) == 2 && y_src && uv_src && y_stride >= row_bytes &&
		    uv_stride >= uv_row && CVPixelBufferGetHeightOfPlane(pb, 0) >= h &&
		    CVPixelBufferGetHeightOfPlane(pb, 1) >= uv_h;
	uint8_t *packed = fits ? malloc(total) : NULL;
	if (packed) {
		for (size_t row = 0; row < h; row++)
			memcpy(packed + row * row_bytes, y_src + row * y_stride, row_bytes);
		for (size_t row = 0; row < uv_h; row++)
			memcpy(packed + y_bytes + row * uv_row, uv_src + row * uv_stride, uv_row);
	}
	CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
	*w_out = w;
	*h_out = h;
	*bytes_out = total;
	if (row_bytes_out) *row_bytes_out = row_bytes;
	return packed;
}

/* The frame as packed NV12 (strides dropped), as the guest takes it; NULL if it cannot be read. */
static uint8_t *frame_pack(CVPixelBufferRef pb, size_t *w_out, size_t *h_out, size_t *bytes_out) {
	return frame_pack_planar(pb, w_out, h_out, bytes_out, NULL);
}

/* Zero-copy output: transfers the hardware IOSurface via Mach port to pvg-host and sends only the
 * 64-byte vdec_surface_meta reply over vdec.sock (0 bytes of raw YUV cross QEMU or guest RAM). */
static void frame_emit_iosurface(struct vdec_session *s, int64_t pts, CVPixelBufferRef pb) {
	if (s->send_err) return;
	IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
	if (!surf) { s->send_err = 1; return; }
	size_t w = CVPixelBufferGetWidth(pb);
	size_t h = CVPixelBufferGetHeight(pb);
	uint32_t fourcc = pb_fourcc(pb);
	uint64_t fid = ++s->frame_count;

	vdec_mach_import_ack_msg ack;
	memset(&ack, 0, sizeof(ack));
	if (!mach_import_surface(s->id, fid, pts, (uint32_t)w, (uint32_t)h, fourcc, surf, &ack)) {
		s->send_err = 1;
		return;
	}
	if (ack.status == VDEC_MACH_STATUS_FULL) {
		s->backpressure = true;
		s->send_err = 1;
		return;
	}
	if (ack.status != VDEC_MACH_STATUS_OK || !ack.surface_handle) {
		s->send_err = 1;
		return;
	}
	if (ack.evicted_handle) exported_drop_handle(s, ack.evicted_handle);
	exported_store(s, ack.surface_handle, fourcc, pts, pb);

	struct vdec_surface_meta meta = {
		.frame_id = fid,
		.pts = (uint64_t)pts,
		.surface_handle = ack.surface_handle,
		.width = (uint32_t)w,
		.height = (uint32_t)h,
		.fourcc = fourcc,
		.status = 0,
		.flags = (fourcc == VDEC_FOURCC_P010 ? 2u : 0u),
		.y_stride = ack.y_stride,
		.uv_stride = ack.uv_stride,
		.crop_w = (uint32_t)w,
		.crop_h = (uint32_t)h,
		.iosurface_id = ack.iosurface_id,
		.reserved = 0,
	};
	s->payload_bytes += sizeof(meta);
	if (!send_hdr(s->io, VDEC_RSP_SURFACE, s->id, (uint32_t)sizeof(meta), (uint64_t)pts,
		      (uint32_t)w, (uint32_t)h, ack.surface_handle) ||
	    !write_all(s->io, &meta, sizeof(meta))) {
		s->send_err = 1;
	}
#ifdef VDEC_TIMING
	size_t slot = s->display_order && s->ntiming > 0 ? s->ntiming - 1 : s->ntiming;
	if (s->timing && slot < VDEC_TIMING_MAX) s->timing[slot].written = mach_absolute_time();
#endif
	s->last_out_pts = pts;
	s->any_out = true;
}

