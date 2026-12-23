// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Kosmodrom protocol 1.9 surfaces: the helper learns the pages of a surface
// from a piece table when it is first shown or laid under a region, under
// an id this driver chooses, and forgets them with K_SURFACE_FREE.

#include "pvg_kosm.h"

C_ASSERT(KOSM_KRING_OFFSET >= KOSM_KERNEL_BLOCK_MOST);
C_ASSERT(KOSM_HOST_PAGE == RUXNWDDM_PAGE_SIZE);

static void reap_locked(RUXNWDDM_KOSM *kosm);

void kosm_surfaces_init(RUXNWDDM_KOSM *kosm)
{
	InitializeListHead(&kosm->registered_surfaces);
	RtlInitializeBitMap(&kosm->surface_bitmap, kosm->surface_ids, KOSM_SURFACES_MOST);
	RtlSetBits(&kosm->surface_bitmap, 0, 1);
	kosm->surfaces_enabled = kosm->helper_version >= ((1u << 16) | 9u) &&
		(kosm->dev->caps.features & KOSM_FEATURE_SURFACES) &&
		kosm->display_all;
	ruxnwddm_record_ulong(L"KosmSurfacesEnabled", kosm->surfaces_enabled);
}

BOOLEAN kosm_fp16_scanout(const RUXNWDDM_ADAPTER *a)
{
	RUXNWDDM_KOSM *kosm = a ? a->kosm : NULL;

	return a && kosm && !kosm->stopping &&
	       kosm->surfaces_enabled && kosm->helper_version >= ((1u << 16) | 11u) &&
	       !kosm_helper_gone(kosm) && kosm->dev->helper_state == KOSM_HELPER_READY &&
	       (kosm->dev->caps.features & KOSM_FEATURE_SURFACE_FP16) &&
	       kosm->dev->caps.linear_align_log2[KOSM_SURFACE_FORMAT_F16] < 32u;
}

BOOLEAN kosm_hdr10_scanout(const RUXNWDDM_ADAPTER *a)
{
	return kosm_fp16_scanout(a) && a->kosm->helper_version >= ((1u << 16) | 12u) &&
	       (a->kosm->dev->caps.features & KOSM_FEATURE_SURFACE_HDR10);
}

ULONG64 kosm_recommended_vram_bytes(const RUXNWDDM_ADAPTER *a)
{
	RUXNWDDM_KOSM *kosm = a ? a->kosm : NULL;

	if (!kosm || kosm->stopping || !kosm->dev || kosm->dev->magic != KOSM_MAGIC)
		return 0;
	return kosm->dev->caps.recommended_working_set >> 1;
}

// Both stay 0 without a helper.
void kosm_helper_caps(const RUXNWDDM_ADAPTER *a, unsigned int *version, unsigned int *features)
{
	RUXNWDDM_KOSM *kosm = a ? a->kosm : NULL;

	if (!kosm || kosm->stopping || !kosm->dev || kosm->dev->magic != KOSM_MAGIC || kosm_helper_gone(kosm))
		return;
	*version = kosm->helper_version;
	*features = kosm->dev->caps.features;
}

// The surface's visible width is independent of Metal's row alignment.
ULONG kosm_scanout_pitch(const RUXNWDDM_ADAPTER *a, ULONG width, ULONG height, ULONG format)
{
	ULONG64 pitch, size;
	UCHAR shift;

	ULONG bpp = format == KOSM_SURFACE_FORMAT_F16 ? 8u : 4u;

	if (!(bpp == 8 ? kosm_fp16_scanout(a) : kosm_hdr10_scanout(a)) || !width || width > RUXNPVG_SURFACE_MAX_SIDE ||
	    !height || height > RUXNPVG_SURFACE_MAX_SIDE)
		return 0;
	shift = a->kosm->dev->caps.linear_align_log2[format];
	if (shift >= 32u)
		return 0;
	pitch = KOSM_ALIGN_UP(width * bpp, 1ULL << shift);
	size = KOSM_ALIGN_UP(pitch * height, KOSM_HOST_PAGE);
	if (pitch > bpp * 16384u + 64u || size > RUXNPVG_SURFACE_MAX_BYTES ||
	    size > a->kosm->dev->caps.max_region_size)
		return 0;
	return (ULONG)pitch;
}

BOOLEAN kosm_fp16_mode(const RUXNWDDM_ADAPTER *a, ULONG width, ULONG height)
{
	return kosm_scanout_pitch(a, width, height, KOSM_SURFACE_FORMAT_F16) != 0;
}

ULONG kosm_surface_format(const struct pvg_surface *surface)
{
	if (surface->format == PVG_FORMAT_RGB10 && surface->pixel_bytes == 4u)
		return KOSM_SURFACE_FORMAT_RGB10;
	if (surface->format == PVG_FORMAT_BGR10 && surface->pixel_bytes == 4u)
		return KOSM_SURFACE_FORMAT_BGR10;
	if (surface->format == PVG_FORMAT_BGRA && surface->pixel_bytes == 4u)
		return KOSM_SURFACE_FORMAT;
	if (surface->format == PVG_FORMAT_RGHA && surface->pixel_bytes == 8u)
		return KOSM_SURFACE_FORMAT_F16;
	return 0;
}

static BOOLEAN pitch_fits(RUXNWDDM_KOSM *kosm, ULONG pitch, ULONG format)
{
	UCHAR shift = kosm->dev->caps.linear_align_log2[format];

	return shift < 32u && !(pitch & ((1u << shift) - 1u));
}

static BOOLEAN surface_fits(RUXNWDDM_KOSM *kosm, const struct pvg_surface *surface,
			    ULONG view_format)
{
	ULONG storage = kosm_surface_format(surface);

	if (storage == KOSM_SURFACE_FORMAT_F16 || storage == KOSM_SURFACE_FORMAT_RGB10 || storage == KOSM_SURFACE_FORMAT_BGR10)
		return view_format == storage &&
		       (storage == KOSM_SURFACE_FORMAT_F16 ? kosm_fp16_scanout(kosm->adapter) : kosm_hdr10_scanout(kosm->adapter)) &&
		       surface->bytes <= kosm->dev->caps.max_region_size &&
		       pitch_fits(kosm, surface->pitch, storage);
	// A8/R8 glyph masks and RGBA/BGRA views have BGRA8 storage.
	switch (view_format) {
	case 70u: case 71u:
		if (!(kosm->dev->caps.features & KOSM_FEATURE_SURFACE_RGBA8))
			return FALSE;
		break;
	case 1u: case 10u: case 80u: case 81u:
		break;
	default:
		return FALSE;
	}
	return storage == KOSM_SURFACE_FORMAT &&
	       surface->bytes <= kosm->dev->caps.max_region_size &&
	       pitch_fits(kosm, surface->pitch, KOSM_SURFACE_FORMAT) &&
	       pitch_fits(kosm, surface->pitch, view_format);
}

// The caller owns a surface reference. The surfaces' lock prevents a
// surviving allocation from being registered in two adapter starts at the
// same time.
NTSTATUS kosm_surface_mapping(RUXNWDDM_KOSM *kosm, struct pvg_surface *surface,
			      ULONG view_format, BOOLEAN for_region, ULONG *mapping)
{
	RUXNWDDM_PVG *pvg = kosm->adapter->pvg;
	struct kosm_k_surface_new rec = { 0 };
	ULONG id, pieces;
	NTSTATUS st;

	*mapping = 0;
	if (!kosm->surfaces_enabled || !surface_fits(kosm, surface, view_format))
		return STATUS_NOT_SUPPORTED;
	ruxnwddm_lock(&pvg->surfaces_lock);
	if (kosm->stopping || kosm_helper_gone(kosm))
		goto unlock;
	// A late free_done can arrive after the previous bounded stop drain.
	// Recheck its kernel block before falling back on a surviving surface.
	if (surface->kosm_owner && surface->kosm_owner != kosm && surface->kosm_owner->stopping)
		reap_locked(surface->kosm_owner);
	if (surface->kosm_owner) {
		if (surface->kosm_owner == kosm)
			*mapping = surface->kosm_id | KOSM_SURFACE_OWN;
		goto unlock;
	}
	id = RtlFindClearBitsAndSet(&kosm->surface_bitmap, 1, 1);
	if (id == MAXULONG)
		goto unlock;
	st = kosm_pages_table(surface->mdl, surface->bytes, &surface->kosm_table, &pieces);
	if (NT_SUCCESS(st)) {
		rec.hdr = KOSM_HDR(KOSM_OP_K_SURFACE_NEW, KOSM_WORDS(rec), 0);
		rec.surface = id;
		rec.pieces = pieces;
		rec.width = surface->width;
		rec.height = surface->height;
		rec.pitch = surface->pitch;
		rec.format = kosm_surface_format(surface);
		rec.size = (ULONG)surface->bytes;
		rec.table = kosm_u64_make((ULONG64)surface->kosm_table.phys.QuadPart);
		st = kosm_kring_put(kosm, &rec, sizeof(rec));
	}
	if (NT_SUCCESS(st)) {
		surface->kosm_owner = kosm;
		surface->kosm_id = id;
		*mapping = id | KOSM_SURFACE_OWN;
		InsertTailList(&kosm->registered_surfaces, &surface->kosm_link);
		InterlockedIncrement(&kosm->registered_count);
		kosm->surfaces_made++;
	} else {
		// kring_put only fails before publishing the record.
		ruxnwddm_free_pages(&surface->kosm_table);
		RtlClearBits(&kosm->surface_bitmap, id, 1);
	}
unlock:
	if (for_region && *mapping)
		InterlockedIncrement(&surface->kosm_regions);
	ruxnwddm_unlock(&pvg->surfaces_lock);
	return *mapping ? STATUS_SUCCESS : STATUS_NOT_SUPPORTED;
}

// The surfaces' lock also protects a WDDM allocation surviving D3. While
// quiescing we give up its Kosm registration but keep the caller's backing.
static void reap_locked(RUXNWDDM_KOSM *kosm)
{
	volatile struct kosm_kernel_surfaces *line =
		(volatile struct kosm_kernel_surfaces *)((PUCHAR)kosm->kb + KOSM_KERNEL_SURFACES_OFFSET);
	PLIST_ENTRY entry, next;
	ULONG64 done;
	BOOLEAN lost, can_send = TRUE;

	// A local stop or ring error can set kosm->gone while the helper still
	// uses the pages. Only its actual departure or a valid ack releases them.
	lost = kosm_helper_departed(kosm);
	done = line->free_done;
	KeMemoryBarrier();
	if (done > kosm->surface_frees)
		done = 0;
	for (entry = kosm->registered_surfaces.Flink; entry != &kosm->registered_surfaces;
	     entry = next) {
		struct pvg_surface *surface = CONTAINING_RECORD(entry, struct pvg_surface, kosm_link);

		next = entry->Flink;
		if (!lost && !surface->dispose_pending && !kosm->stopping)
			continue;
		if (!lost && surface->kosm_regions)
			continue;
		if (!lost && !surface->kosm_free_seq) {
			struct kosm_k_surface_free rec = { 0 };

			if (!can_send)
				continue;
			rec.hdr = KOSM_HDR(KOSM_OP_K_SURFACE_FREE, KOSM_WORDS(rec), 0);
			rec.surface = surface->kosm_id;
			rec.free_seq = kosm_u64_make(kosm->surface_frees + 1);
			if (!NT_SUCCESS(kosm_kring_try_put(kosm, &rec, sizeof(rec)))) {
				can_send = FALSE;
				continue;	// Still collect confirmations for older FREEs.
			}
			surface->kosm_free_seq = ++kosm->surface_frees;
		}
		if (!lost && surface->kosm_free_seq > done)
			continue;
		if (surface->kosm_free_seq && surface->kosm_free_seq <= done)
			kosm->surface_acks++;
		RemoveEntryList(entry);
		InterlockedDecrement(&kosm->registered_count);
		RtlClearBits(&kosm->surface_bitmap, surface->kosm_id, 1);
		ruxnwddm_free_pages(&surface->kosm_table);
		surface->kosm_owner = NULL;
		surface->kosm_free_seq = 0;
		surface->kosm_id = 0;
		if (surface->dispose_pending) {
			InterlockedDecrement(&kosm->dying_count);
			pvg_surface_dispose(kosm->adapter->pvg, surface);
		}
	}
}

// The last holder and region have let go. Caller holds the surfaces' lock.
void kosm_surface_retire(struct pvg_surface *surface)
{
	RUXNWDDM_KOSM *kosm = surface->kosm_owner;

	surface->dispose_pending = TRUE;
	InterlockedIncrement(&kosm->dying_count);
	if (kosm->stopping)
		reap_locked(kosm);
	else
		kosm_reap_schedule(kosm);
}

BOOLEAN kosm_surfaces_reap(RUXNWDDM_KOSM *kosm)
{
	if (!kosm->dying_count && !(kosm->stopping && kosm->registered_count))
		return FALSE;
	ruxnwddm_lock(&kosm->adapter->pvg->surfaces_lock);
	reap_locked(kosm);
	ruxnwddm_unlock(&kosm->adapter->pvg->surfaces_lock);
	return kosm->dying_count != 0;
}
