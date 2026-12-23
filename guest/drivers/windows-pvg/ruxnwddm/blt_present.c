// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Blt presents: a windowed swap chain of the older model presents by a
// blt from the program's back buffer into the compositor's surface for the
// window. The graphics kernel names that surface only here, in the
// present's allocation list, and the user-mode driver is not told it (run
// rn43: "first present1: destination 0, flags Blt"). This driver notes, for
// the presenting process and its back buffer's surface, which surface the
// blt went to, and the user-mode driver asks for it
// (RUXNWDDM_ESCAPE_BLT_DEST). An exported destination permits a GPU copy
// before the next present. For a standard CPU target, report the target
// kind and dimensions without exporting a token.
//
// A CPU target is a surface Windows makes itself, as large as the window's
// client area. Once the present is done, Windows reads it with the CPU and
// draws it into the window, clipped as any other drawing. No user-mode
// driver can reach it, so its pixels are written here (Unigine Heaven, whose
// window stayed black, 2026-12-22).

#include "pvg.h"

void ruxnwddm_blt_init(RUXNWDDM_ADAPTER *a)
{
	KeInitializeSpinLock(&a->blt_dests.lock);
	ruxnwddm_lock_init(&a->blt_dests.map_lock);
}

// How a pixel becomes B8G8R8A8, by DXGI_FORMAT: red and blue change places,
// or ten bits a channel become eight. A target with red first swaps again,
// one with ten bits widens the result, or takes a source like it unchanged.
#define PIXEL_SWAP	1
#define PIXEL_TEN	2
#define PIXEL_WIDEN	4
#define PIXEL_KEEP_TEN	8
#define MOST_CLIPS	4096

static BOOLEAN pixel_kind(UINT format, UINT *kind)
{
	switch (format) {
	case 23: case 24:			// R10G10B10A2 typeless, unorm
		*kind = PIXEL_TEN;
		return TRUE;
	case 27: case 28: case 29:		// R8G8B8A8 typeless, unorm, sRGB
		*kind = PIXEL_SWAP;
		return TRUE;
	case 87: case 88: case 90: case 91: case 92: case 93:	// B8G8R8A8, B8G8R8X8
		*kind = 0;
		return TRUE;
	default:
		return FALSE;
	}
}

static BOOLEAN pixel_change(UINT from, UINT to, UINT *kind)
{
	UINT f, t;

	if (!pixel_kind(from, &f) || !pixel_kind(to, &t))
		return FALSE;
	if (t == PIXEL_TEN)
		*kind = f == PIXEL_TEN ? PIXEL_KEEP_TEN : f | PIXEL_WIDEN;
	else
		*kind = f ^ t;
	return TRUE;
}

static __forceinline ULONG widen(ULONG eight)
{
	return eight << 2 | eight >> 6;
}

static __forceinline ULONG convert(ULONG p, UINT kind)
{
	if (kind == PIXEL_KEEP_TEN)
		return p | 0xc0000000;
	if (kind & PIXEL_TEN)
		p = (p >> 22 & 255) | (p >> 12 & 255) << 8 | (p >> 2 & 255) << 16;
	if (kind & PIXEL_SWAP)
		p = (p & 0xff00) | (p & 255) << 16 | (p >> 16 & 255);
	if (kind & PIXEL_WIDEN)
		return 0xc0000000 | widen(p & 255) << 20 | widen(p >> 8 & 255) << 10 | widen(p >> 16 & 255);
	return p | 0xff000000;
}

// A row at its own size, two pixels at a time: the driver has no vector
// registers, and a window has millions of pixels.
static void convert_row(ULONG *out, const ULONG *in, LONG count, UINT kind)
{
	const ULONG64 alpha = 0xff000000ff000000, green = 0x0000ff000000ff00, blue = 0x000000ff000000ff;
	LONG i = 0;

	if (kind == PIXEL_SWAP) {
		for (; i + 1 < count; i += 2) {
			ULONG64 two = *(const UNALIGNED ULONG64 *)(in + i);

			*(UNALIGNED ULONG64 *)(out + i) = alpha | (two & green) | (two & blue) << 16 |
							  (two >> 16 & blue);
		}
	} else if (!kind) {
		for (; i + 1 < count; i += 2)
			*(UNALIGNED ULONG64 *)(out + i) = alpha | *(const UNALIGNED ULONG64 *)(in + i);
	}
	for (; i < count; i++)
		out[i] = convert(in[i], kind);
}

static BOOLEAN sane(const RECT *r)
{
	return r->left >= -65536 && r->top >= -65536 && r->right <= 65536 && r->bottom <= 65536 &&
	       r->right > r->left && r->bottom > r->top;
}

// The part of dr inside clip, from the source's part sr, stretched to dr by
// taking the nearest pixel. sr lies in the source and clip in the target.
static void fill_rect(PUCHAR to, UINT to_pitch, const UCHAR *from, UINT from_pitch, const RECT *sr, const RECT *dr,
		      const RECT *clip, UINT kind)
{
	LONG left = max(dr->left, clip->left), right = min(dr->right, clip->right);
	LONG bottom = min(dr->bottom, clip->bottom), x, y;
	ULONG64 sw = sr->right - sr->left, sh = sr->bottom - sr->top;
	ULONG64 dw = dr->right - dr->left, dh = dr->bottom - dr->top;

	for (y = max(dr->top, clip->top); y < bottom; y++) {
		ULONG64 row = sr->top + (2 * (ULONG64)(y - dr->top) + 1) * sh / (2 * dh);
		const ULONG *in = (const ULONG *)(from + row * from_pitch) + sr->left;
		ULONG *out = (ULONG *)(to + (SIZE_T)y * to_pitch);

		if (sw == dw) {
			if (left < right)
				convert_row(out + left, in + (left - dr->left), right - left, kind);
		} else {
			// Pixel at / (2 * dw), kept as quotient and remainder.
			ULONG64 at = (2 * (ULONG64)(left - dr->left) + 1) * sw;
			ULONG64 column = at / (2 * dw), rest = at % (2 * dw);

			for (x = left; x < right; x++) {
				out[x] = convert(in[column], kind);
				column += sw / dw;
				rest += 2 * (sw % dw);
				if (rest >= 2 * dw) {
					rest -= 2 * dw;
					column++;
				}
			}
		}
	}
}

// The present's arrays are copied under a guard, in case they are the
// program's own memory.
static BOOLEAN take(void *out, const void *in, SIZE_T bytes)
{
	__try {
		RtlCopyMemory(out, in, bytes);
	} __except (EXCEPTION_EXECUTE_HANDLER) {
		return FALSE;
	}
	return TRUE;
}

static NTSTATUS fill(RUXNWDDM_ADAPTER *a, const RUXNWDDM_ALLOCATION *src, RUXNWDDM_ALLOCATION *dst,
		     const DXGKARG_PRESENT *args)
{
	const struct ruxnwddm_alloc_info *d = &dst->info;
	struct pvg_surface *surface;
	const UCHAR *from;
	PUCHAR to;
	UINT kind, i;
	NTSTATUS status;

	if (!pixel_change(src->info.format, d->format, &kind))
		return STATUS_NOT_SUPPORTED;
	if (!sane(&args->SrcRect) || !sane(&args->DstRect) || args->SrcRect.left < 0 || args->SrcRect.top < 0 ||
	    d->width > RUXNPVG_SURFACE_MAX_SIDE || d->height > RUXNPVG_SURFACE_MAX_SIDE ||
	    args->SubRectCnt > MOST_CLIPS || d->pitch < d->width * 4 || (ULONG64)d->pitch * d->height > d->size)
		return STATUS_INVALID_PARAMETER;
	status = pvg_surface_hold_token(a->pvg, src->info.surface_token, &surface);
	if (!NT_SUCCESS(status))
		return status;
	if (surface->pixel_bytes != 4 || args->SrcRect.right > (LONG)surface->width ||
	    args->SrcRect.bottom > (LONG)surface->height) {
		pvg_surface_drop(a->pvg, surface);
		return STATUS_INVALID_PARAMETER;
	}
	KeEnterCriticalRegion();
	ruxnwddm_lock(&a->blt_dests.map_lock);
	from = MmGetSystemAddressForMdlSafe(surface->mdl, NormalPagePriority | MdlMappingNoExecute);
	ruxnwddm_unlock(&a->blt_dests.map_lock);
	KeLeaveCriticalRegion();
	to = from ? ruxnwddm_cpu_target_lock(dst) : NULL;
	if (!to) {
		pvg_surface_drop(a->pvg, surface);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	for (i = 0; i < max(args->SubRectCnt, 1u); i++) {
		RECT clip = { 0, 0, (LONG)d->width, (LONG)d->height }, r;

		if (args->SubRectCnt && args->pDstSubRects) {
			if (!take(&r, &args->pDstSubRects[i], sizeof(r))) {
				status = STATUS_ACCESS_VIOLATION;
				break;
			}
			clip.left = max(clip.left, r.left);
			clip.top = max(clip.top, r.top);
			clip.right = min(clip.right, r.right);
			clip.bottom = min(clip.bottom, r.bottom);
		}
		fill_rect(to, d->pitch, from, surface->pitch, &args->SrcRect, &args->DstRect, &clip, kind);
	}
	ruxnwddm_cpu_target_unlock(dst);
	pvg_surface_drop(a->pvg, surface);
	return status;
}

// From the present DDI, in the presenting process: writes the frame into a
// CPU target, when the user-mode driver says the frame is finished.
void ruxnwddm_blt_fill(RUXNWDDM_ADAPTER *a, const RUXNWDDM_ALLOCATION *src, const RUXNWDDM_ALLOCATION *dst,
		       const DXGKARG_PRESENT *args)
{
	struct ruxnwddm_present_info info;
	RUXNWDDM_ALLOCATION *target;
	NTSTATUS status = STATUS_NOT_FOUND;

	if (!src || !dst || dst->info.flags != RUXNWDDM_ALLOC_CPU_READ || !(src->info.flags & RUXNWDDM_ALLOC_SURFACE) ||
	    !args->pPrivateDriverData || args->PrivateDriverDataSize < sizeof(info) ||
	    !take(&info, args->pPrivateDriverData, sizeof(info)) || info.magic != RUXNWDDM_UMD_MAGIC ||
	    !(info.flags & RUXNWDDM_PRESENT_FILL_CPU))
		return;
	target = ruxnwddm_cpu_target_hold(a, dst->info.surface_token);
	if (target) {
		status = fill(a, src, target, args);
		ruxnwddm_cpu_target_drop(target);
	}
	if (NT_SUCCESS(status)) {
		if (InterlockedIncrement(&a->blt_dests.filled) == 1)
			ruxnwddm_record_ulong64(L"BltCpuFilled", (ULONG64)dst->info.width << 32 | dst->info.height);
	} else if (InterlockedIncrement(&a->blt_dests.unfilled) <= 4) {
		ruxnwddm_record_ulong(L"BltCpuUnfilled", (ULONG)status);
	}
}

// From the present DDI, in the presenting process.
void ruxnwddm_blt_note(RUXNWDDM_ADAPTER *a, const RUXNWDDM_ALLOCATION *src, const RUXNWDDM_ALLOCATION *dst,
		       const RECT *src_rect, const RECT *dst_rect)
{
	RUXNWDDM_BLT_DESTS *t = &a->blt_dests;
	ULONG process = HandleToULong(PsGetCurrentProcessId());
	RUXNWDDM_BLT_DEST *d = NULL;
	KIRQL irql;
	UINT i;

	if (!src || !dst)
		return;
	// What a blt's two ends are, the first few times (run rn48: no
	// destination reached the user-mode driver, so one end has no surface).
	if (InterlockedIncrement(&t->noted) <= 4) {
		ruxnwddm_record_ulong64(L"BltSrcInfo", (ULONG64)src->info.kind << 48 | (ULONG64)src->info.flags << 32 |
							      src->info.format);
		ruxnwddm_record_ulong64(L"BltDstInfo", (ULONG64)dst->info.kind << 48 | (ULONG64)dst->info.flags << 32 |
							      dst->info.format);
		ruxnwddm_record_ulong64(L"BltDstSize", (ULONG64)dst->info.width << 32 | dst->info.height);
		ruxnwddm_record_ulong(L"BltDstMagic", dst->info.magic);
	}
	if (src->info.flags & RUXNWDDM_ALLOC_SURFACE) {
		static volatile LONG app_noted;

		if (InterlockedIncrement(&app_noted) <= 4) {
			ruxnwddm_record_ulong(L"BltAppProcess", process);
			ruxnwddm_record_ulong(L"BltAppSrcProcess", src->maker_process);
			ruxnwddm_record_ulong(L"BltAppSrcFlags", src->info.flags);
			ruxnwddm_record_ulong(L"BltAppDstFlags", dst->info.flags);
			ruxnwddm_record_ulong64(L"BltAppDstSize",
						(ULONG64)dst->info.width << 32 | dst->info.height);
			ruxnwddm_record_ulong64(L"BltAppSrcToken", src->info.surface_token);
			ruxnwddm_record_ulong64(L"BltAppDstToken", dst->info.surface_token);
		}
	}
	if (!(src->info.flags & RUXNWDDM_ALLOC_SURFACE) ||
	    (!(dst->info.flags & RUXNWDDM_ALLOC_SURFACE) && dst->info.flags != RUXNWDDM_ALLOC_CPU_READ))
		return;
	KeAcquireSpinLock(&t->lock, &irql);
	for (i = 0; i < RUXNWDDM_BLT_DEST_COUNT; i++)
		if (t->dest[i].process == process && t->dest[i].src_token == src->info.surface_token)
			d = &t->dest[i];
	if (!d) {
		d = &t->dest[t->next];
		t->next = (t->next + 1) % RUXNWDDM_BLT_DEST_COUNT;
		RtlZeroMemory(d, sizeof(*d));
		d->process = process;
		d->src_token = src->info.surface_token;
	}
	d->cpu_read = dst->info.flags == RUXNWDDM_ALLOC_CPU_READ;
	d->dst_token = d->cpu_read ? 0 : dst->info.surface_token;
	d->width = dst->info.width;
	d->height = dst->info.height;
	d->format = dst->info.format;
	if (src_rect) {
		d->src_left = src_rect->left;
		d->src_top = src_rect->top;
		d->src_right = src_rect->right;
		d->src_bottom = src_rect->bottom;
	} else {
		d->src_left = d->src_top = d->src_right = d->src_bottom = 0;
	}
	if (dst_rect) {
		d->dst_left = dst_rect->left;
		d->dst_top = dst_rect->top;
		d->dst_right = dst_rect->right;
		d->dst_bottom = dst_rect->bottom;
	} else {
		d->dst_left = d->dst_top = d->dst_right = d->dst_bottom = 0;
	}
	d->presents++;
	KeReleaseSpinLock(&t->lock, irql);
}

// The escape: only the asking process's own entries are answered.
NTSTATUS ruxnwddm_blt_dest(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_blt_dest *q)
{
	RUXNWDDM_BLT_DESTS *t = &a->blt_dests;
	ULONG process = HandleToULong(PsGetCurrentProcessId());
	KIRQL irql;
	UINT i;

	q->cpu_read = 0;
	q->dst_token = 0;
	q->width = q->height = q->format = 0;
	q->src_left = q->src_top = q->src_right = q->src_bottom = 0;
	q->dst_left = q->dst_top = q->dst_right = q->dst_bottom = 0;
	KeAcquireSpinLock(&t->lock, &irql);
	for (i = 0; i < RUXNWDDM_BLT_DEST_COUNT; i++) {
		const RUXNWDDM_BLT_DEST *d = &t->dest[i];

		if (d->process == process && d->src_token == q->src_token && q->src_token) {
			q->cpu_read = d->cpu_read;
			q->dst_token = d->dst_token;
			q->width = d->width;
			q->height = d->height;
			q->format = d->format;
			q->src_left = d->src_left;
			q->src_top = d->src_top;
			q->src_right = d->src_right;
			q->src_bottom = d->src_bottom;
			q->dst_left = d->dst_left;
			q->dst_top = d->dst_top;
			q->dst_right = d->dst_right;
			q->dst_bottom = d->dst_bottom;
		}
	}
	KeReleaseSpinLock(&t->lock, irql);
	return STATUS_SUCCESS;
}
