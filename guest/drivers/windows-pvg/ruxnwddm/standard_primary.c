// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// The desktop's standard primary is allocated by VidMm. Unlike a DWM flip
// surface it has no UMD export. Mirror its resident aperture pages into a
// Kosm surface on the flip worker. Only the VidMm paging DDI installs these
// ranges; unmap and destruction revoke them under the same lock as the read.
//
// The same ranges are kept for the surfaces Windows blts a window's frame
// into and reads with the CPU. Those are written through a system view of
// their pages, which goes as soon as one of the pages does.

#include "pvg.h"

#define PRIMARY_TAG 'PrxR'

typedef struct {
	LIST_ENTRY link;
	SIZE_T first, count;
	PFN_NUMBER pages[ANYSIZE_ARRAY];
} PRIMARY_RANGE;

static void drop_view(RUXNWDDM_ALLOCATION *al)
{
	if (al->view)
		MmUnmapLockedPages(al->view, al->view_mdl);
	if (al->view_mdl)
		IoFreeMdl(al->view_mdl);
	al->view = NULL;
	al->view_mdl = NULL;
}

static void revoke(RUXNWDDM_ALLOCATION *al, SIZE_T first, SIZE_T end)
{
	PLIST_ENTRY entry, next;

	drop_view(al);
	for (entry = al->aperture_ranges.Flink; entry != &al->aperture_ranges; entry = next) {
		PRIMARY_RANGE *r = CONTAINING_RECORD(entry, PRIMARY_RANGE, link);
		SIZE_T lo = max(first, r->first), hi = min(end, r->first + r->count);
		next = entry->Flink;
		if (lo >= hi)
			continue;
		if (lo == r->first && hi == r->first + r->count) {
			RemoveEntryList(entry);
			ExFreePoolWithTag(r, PRIMARY_TAG);
		} else {
			RtlFillMemory(r->pages + (lo - r->first), (hi - lo) * sizeof(PFN_NUMBER), 0xff);
		}
	}
}

void ruxnwddm_primary_unmap(RUXNWDDM_ALLOCATION *al, SIZE_T first, SIZE_T count)
{
	if (!al || !(al->standard_primary || al->cpu_target) || count > MAXULONG_PTR - first)
		return;
	ruxnwddm_lock(&al->aperture_lock);
	revoke(al, first, first + count);
	ruxnwddm_unlock(&al->aperture_lock);
}

static NTSTATUS keep_range(RUXNWDDM_ALLOCATION *al, SIZE_T first, SIZE_T count,
			   PMDL mdl, ULONG offset)
{
	PRIMARY_RANGE *r;
	SIZE_T pages;

	if (!mdl || !count || count > BYTES_TO_PAGES(al->info.size) ||
	    first >= RUXNWDDM_APERTURE_BYTES / PAGE_SIZE ||
	    count > RUXNWDDM_APERTURE_BYTES / PAGE_SIZE - first || MmGetMdlByteOffset(mdl) != 0)
		return STATUS_INVALID_PARAMETER;
	pages = BYTES_TO_PAGES((SIZE_T)MmGetMdlByteCount(mdl));
	if (offset > pages || count > pages - offset)
		return STATUS_INVALID_PARAMETER;
	r = ExAllocatePool2(POOL_FLAG_NON_PAGED, FIELD_OFFSET(PRIMARY_RANGE, pages) +
				    count * sizeof(PFN_NUMBER), PRIMARY_TAG);
	if (!r)
		return STATUS_INSUFFICIENT_RESOURCES;
	r->first = first;
	r->count = count;
	RtlCopyMemory(r->pages, MmGetMdlPfnArray(mdl) + offset, count * sizeof(PFN_NUMBER));
	ruxnwddm_lock(&al->aperture_lock);
	revoke(al, first, first + count);
	InsertHeadList(&al->aperture_ranges, &r->link);
	ruxnwddm_unlock(&al->aperture_lock);
	return STATUS_SUCCESS;
}

// A primary that cannot be read fails its paging, as it could never be
// shown. A CPU target only stays unwritten.
NTSTATUS ruxnwddm_primary_map(RUXNWDDM_ALLOCATION *al, SIZE_T first, SIZE_T count,
			      PMDL mdl, ULONG offset)
{
	NTSTATUS status;

	if (!al || !(al->standard_primary || al->cpu_target))
		return STATUS_SUCCESS;
	status = keep_range(al, first, count, mdl, offset);
	if (NT_SUCCESS(status) || al->standard_primary)
		return status;
	ruxnwddm_primary_unmap(al, 0, MAXULONG_PTR);
	return STATUS_SUCCESS;
}

static PRIMARY_RANGE *find_range(RUXNWDDM_ALLOCATION *al, SIZE_T page)
{
	PLIST_ENTRY entry;
	for (entry = al->aperture_ranges.Flink; entry != &al->aperture_ranges; entry = entry->Flink) {
		PRIMARY_RANGE *r = CONTAINING_RECORD(entry, PRIMARY_RANGE, link);
		if (page >= r->first && page - r->first < r->count &&
		    r->pages[page - r->first] != (PFN_NUMBER)-1)
			return r;
	}
	return NULL;
}

NTSTATUS ruxnwddm_primary_snapshot(RUXNWDDM_ALLOCATION *al, ULONG64 address)
{
	PUCHAR dst;
	SIZE_T page, left = (SIZE_T)al->info.size;
	NTSTATUS status = STATUS_SUCCESS;

	if (!al->standard_primary)
		return STATUS_SUCCESS;
	if (address < RUXNWDDM_APERTURE_BASE || (address & (PAGE_SIZE - 1)))
		return STATUS_INVALID_PARAMETER;
	// Source addresses include the segment base; map/unmap use page offsets.
	address -= RUXNWDDM_APERTURE_BASE;
	if (address >= RUXNWDDM_APERTURE_BYTES || left > RUXNWDDM_APERTURE_BYTES - address)
		return STATUS_INVALID_PARAMETER;
	page = (SIZE_T)(address >> PAGE_SHIFT);
	dst = MmGetSystemAddressForMdlSafe(al->surface->mdl, NormalPagePriority | MdlMappingNoExecute);
	if (!dst)
		return STATUS_INSUFFICIENT_RESOURCES;
	ruxnwddm_lock(&al->aperture_lock);
	while (left) {
		PRIMARY_RANGE *r = find_range(al, page);
		MM_COPY_ADDRESS from;
		SIZE_T i, run, bytes, copied = 0;
		if (!r) {
			status = STATUS_DEVICE_NOT_READY;
			break;
		}
		i = page - r->first;
		for (run = 1; i + run < r->count && r->pages[i + run] == r->pages[i] + run; run++)
			;
		from.PhysicalAddress.QuadPart = (LONGLONG)r->pages[i] << PAGE_SHIFT;
		bytes = min(left, run * PAGE_SIZE);
		status = MmCopyMemory(dst, from, bytes, MM_COPY_MEMORY_PHYSICAL, &copied);
		if (!NT_SUCCESS(status) || copied != bytes) {
			status = STATUS_DEVICE_DATA_ERROR;
			break;
		}
		dst += bytes;
		left -= bytes;
		page += run;
	}
	ruxnwddm_unlock(&al->aperture_lock);
	if (NT_SUCCESS(status) && al->surface->pitch != al->info.pitch) {
		// VidMm supplies tight FP16 rows. Move them from the bottom up
		// into Metal's padded rows, preserving all four half-float channels.
		PUCHAR base = dst - (SIZE_T)al->info.size;
		for (SIZE_T row = al->info.height - 1; row; row--)
			RtlMoveMemory(base + row * al->surface->pitch, base + row * al->info.pitch,
				      al->info.pitch);
	}
	if (NT_SUCCESS(status) && al->info.format == 28) {
		// The host scans BGRA8 even when Windows selected an RGBA8 primary.
		dst -= (SIZE_T)al->info.size;
		for (SIZE_T n = 0; n < (SIZE_T)al->info.size; n += 4) {
			UCHAR red = dst[n];
			dst[n] = dst[n + 2];
			dst[n + 2] = red;
		}
	}
	return status;
}

// The whole of a CPU target's pages at one system address, or NULL when not
// all of them are in the aperture.
static PUCHAR make_view(RUXNWDDM_ALLOCATION *al)
{
	SIZE_T pages = BYTES_TO_PAGES((SIZE_T)al->info.size), first = MAXULONG_PTR, i;
	PLIST_ENTRY entry;
	PFN_NUMBER *pfns;

	for (entry = al->aperture_ranges.Flink; entry != &al->aperture_ranges; entry = entry->Flink)
		first = min(first, CONTAINING_RECORD(entry, PRIMARY_RANGE, link)->first);
	if (first == MAXULONG_PTR)
		return NULL;
	al->view_mdl = IoAllocateMdl(NULL, (ULONG)(pages << PAGE_SHIFT), FALSE, FALSE, NULL);
	if (!al->view_mdl)
		return NULL;
	pfns = MmGetMdlPfnArray(al->view_mdl);
	for (i = 0; i < pages; i++) {
		PRIMARY_RANGE *r = find_range(al, first + i);

		if (!r)
			break;
		pfns[i] = r->pages[first + i - r->first];
	}
	if (i == pages) {
		// VidMm keeps the pages locked until it unmaps them here.
		al->view_mdl->MdlFlags |= MDL_PAGES_LOCKED;
		al->view = MmMapLockedPagesSpecifyCache(al->view_mdl, KernelMode, MmCached, NULL, FALSE,
							NormalPagePriority | MdlMappingNoExecute);
	}
	if (!al->view)
		drop_view(al);
	return al->view;
}

// The pixels of a CPU target, info.size bytes, until the unlock. NULL, and
// nothing locked, when they cannot be reached now. The thread is a
// program's: it must not be suspended while VidMm may want the lock.
PUCHAR ruxnwddm_cpu_target_lock(RUXNWDDM_ALLOCATION *al)
{
	PUCHAR view;

	KeEnterCriticalRegion();
	ruxnwddm_lock(&al->aperture_lock);
	view = al->view ? al->view : make_view(al);
	if (!view)
		ruxnwddm_cpu_target_unlock(al);
	return view;
}

void ruxnwddm_cpu_target_unlock(RUXNWDDM_ALLOCATION *al)
{
	ruxnwddm_unlock(&al->aperture_lock);
	KeLeaveCriticalRegion();
}
