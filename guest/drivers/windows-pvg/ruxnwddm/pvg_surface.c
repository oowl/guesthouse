// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Surfaces: the memory programs and the compositor draw into on the GPU
// and Windows flips to.
//
// A surface is built of separate 16 KiB device pages via
// MmAllocatePagesForMdlEx, so it needs no multi-megabyte contiguous RAM. It
// is mapped into the process that made it with that MDL and unmapped there.
// The device learns of its pages when Kosmodrom first shows it or lays a
// region over it (pvg_kosm_surface.c), and forgets them before they go.
//
// A surface may be shared: its maker exports it for a token, which is a
// random number of 64 bits, and other clients import it by the token. The
// token is a capability rather than a name, so that a program cannot reach
// a surface it was not given by counting. Each client that holds the
// surface counts once in its holders; the memory goes when the last holder
// lets go, and not before. Only the maker has it mapped, so only the
// maker's process can write its pixels from the CPU; importers reach it
// through the GPU alone.

#include "pvg_kosm.h"

// After the kernel's headers, which it needs.
#include <bcrypt.h>

#define POOL_TAG_SURFACE	'sxur'

// Windows pages in one device page.
#define WINDOWS_PAGES_A_PAGE	(RUXNWDDM_PAGE_SIZE / PAGE_SIZE)
// Kosmodrom's piece tables name pages below this (pvg_kosm_pages.c).
#define HIGHEST_SURFACE_ADDRESS	((1ULL << 44) - 1)

static BOOLEAN pages_fit(PMDL mdl, ULONG64 bytes)
{
	const PFN_NUMBER *pfns = MmGetMdlPfnArray(mdl);
	SIZE_T count = (SIZE_T)(bytes / PAGE_SIZE), i;

	if (MmGetMdlByteCount(mdl) != bytes)
		return FALSE;
	for (i = 0; i < count; i++) {
		if (i % WINDOWS_PAGES_A_PAGE == 0 ? pfns[i] % WINDOWS_PAGES_A_PAGE != 0
						  : pfns[i] != pfns[i - 1] + 1)
			return FALSE;
		if (((ULONG64)pfns[i] << PAGE_SHIFT) > HIGHEST_SURFACE_ADDRESS)
			return FALSE;
	}
	return TRUE;
}

static void free_surface_pages(PMDL mdl)
{
	// A blt into a CPU target read the pages at a system address.
	if (mdl->MdlFlags & MDL_MAPPED_TO_SYSTEM_VA)
		MmUnmapLockedPages(mdl->MappedSystemVa, mdl);
	MmFreePagesFromMdl(mdl);
	ExFreePool(mdl);
}

void pvg_surface_dispose(RUXNWDDM_PVG *pvg, struct pvg_surface *surface)
{
	if (surface->forget_pages) {
		ExFreePoolWithTag(surface, POOL_TAG_SURFACE);
		return;
	}
	if (surface->mdl)
		free_surface_pages(surface->mdl);
	InterlockedAdd64(&pvg->counts.surface_bytes, -(LONG64)surface->bytes);
	InterlockedIncrement64(&pvg->counts.surfaces_freed);
	ruxnwddm_klog_event("surface-free", surface->width, surface->height, surface->bytes, 0);
	ExFreePoolWithTag(surface, POOL_TAG_SURFACE);
}

static void surface_free(RUXNWDDM_PVG *pvg, struct pvg_surface *surface)
{
	if (surface->kosm_owner)
		kosm_surface_retire(surface);
	else
		pvg_surface_dispose(pvg, surface);
}

// Gives up the bookkeeping of a surface a process still has mapped, and
// leaves its memory allocated for good.
void pvg_surface_forget(RUXNWDDM_PVG *pvg, struct pvg_surface *surface)
{
	InterlockedIncrement64(&pvg->counts.surfaces_kept);
	surface->forget_pages = TRUE;
	surface_free(pvg, surface);
}

// Zeroed memory for width by height pixels, held by the creating client.
// The rows of the HDR formats are as long as the host's GPU wants them.
NTSTATUS pvg_surface_create(RUXNWDDM_CLIENT *client, ULONG width, ULONG height,
			    ULONG format, ULONG pixel_bytes, struct pvg_surface **out)
{
	RUXNWDDM_PVG *pvg = client->pvg;
	struct pvg_surface *surface;
	PHYSICAL_ADDRESS lowest, highest, chunk;
	PMDL mdl;
	ULONG64 bytes;
	ULONG pitch;

	*out = NULL;
	if (!width || !height || width > RUXNPVG_SURFACE_MAX_SIDE ||
	    height > RUXNPVG_SURFACE_MAX_SIDE ||
	    !(((format == PVG_FORMAT_BGRA || format == PVG_FORMAT_RGB10 ||
		format == PVG_FORMAT_BGR10) && pixel_bytes == 4u) ||
	      (format == PVG_FORMAT_RGHA && pixel_bytes == 8u)))
		return STATUS_INVALID_PARAMETER;
	pitch = width * pixel_bytes;
	if (format != PVG_FORMAT_BGRA) {
		ULONG metal = format == PVG_FORMAT_RGB10 ? KOSM_SURFACE_FORMAT_RGB10 :
			(format == PVG_FORMAT_BGR10 ? KOSM_SURFACE_FORMAT_BGR10 : KOSM_SURFACE_FORMAT_F16);
		pitch = kosm_scanout_pitch(pvg->adapter, width, height, metal);
		if (!pitch)
			return STATUS_NOT_SUPPORTED;
	}
	bytes = ((ULONG64)pitch * height + RUXNWDDM_PAGE_SIZE - 1) &
		~((ULONG64)RUXNWDDM_PAGE_SIZE - 1);
	if (bytes > RUXNPVG_SURFACE_MAX_BYTES)
		return STATUS_INVALID_PARAMETER;

	surface = ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(*surface), POOL_TAG_SURFACE);
	if (!surface)
		return STATUS_INSUFFICIENT_RESOURCES;
	surface->width = width;
	surface->height = height;
	surface->pitch = pitch;
	surface->format = format;
	surface->pixel_bytes = pixel_bytes;
	surface->bytes = bytes;
	surface->maker = client;
	surface->holders = 1;
	InitializeListHead(&surface->exported);

	lowest.QuadPart = 0;
	highest.QuadPart = (LONGLONG)HIGHEST_SURFACE_ADDRESS;
	chunk.QuadPart = RUXNWDDM_PAGE_SIZE;
	mdl = MmAllocatePagesForMdlEx(lowest, highest, chunk, (SIZE_T)bytes, MmCached,
				      MM_ALLOCATE_REQUIRE_CONTIGUOUS_CHUNKS |
				      MM_ALLOCATE_FULLY_REQUIRED);
	if (mdl && !pages_fit(mdl, bytes)) {
		free_surface_pages(mdl);
		mdl = NULL;
	}
	if (!mdl) {
		ExFreePoolWithTag(surface, POOL_TAG_SURFACE);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	surface->mdl = mdl;

	InterlockedIncrement64(&pvg->counts.surfaces);
	InterlockedAdd64(&pvg->counts.surface_bytes, (LONG64)bytes);
	InterlockedIncrement64(&pvg->counts.holders_now);
	*out = surface;
	return STATUS_SUCCESS;
}

// Maps the memory into the current process, which must be the opener.
NTSTATUS pvg_surface_map_user(struct pvg_surface *surface)
{
	PVOID user = NULL;

	// A user mapping that fails raises an exception rather than return.
	__try {
		user = MmMapLockedPagesSpecifyCache(surface->mdl, UserMode, MmCached, NULL, FALSE,
						    NormalPagePriority | MdlMappingNoExecute);
	} __except (EXCEPTION_EXECUTE_HANDLER) {
		user = NULL;
	}
	if (!user)
		return STATUS_INSUFFICIENT_RESOURCES;
	surface->user = user;
	return STATUS_SUCCESS;
}

// A token no exported surface has, and never 0. The caller holds the
// surfaces' lock.
static NTSTATUS new_token(RUXNWDDM_PVG *pvg, ULONG64 *token)
{
	PLIST_ENTRY link;
	NTSTATUS status;

	for (;;) {
		status = BCryptGenRandom(NULL, (PUCHAR)token, sizeof(*token),
					 BCRYPT_USE_SYSTEM_PREFERRED_RNG);
		if (!NT_SUCCESS(status))
			return status;
		if (!*token)
			continue;
		for (link = pvg->exported.Flink; link != &pvg->exported; link = link->Flink) {
			if (CONTAINING_RECORD(link, struct pvg_surface, exported)->token == *token)
				break;
		}
		if (link == &pvg->exported)
			return STATUS_SUCCESS;
	}
}

// The maker hands out a token for the surface, the same one each time.
NTSTATUS pvg_surface_export(RUXNWDDM_CLIENT *client, struct pvg_surface *surface,
				ULONG64 *token)
{
	RUXNWDDM_PVG *pvg = client->pvg;
	NTSTATUS status = STATUS_SUCCESS;

	*token = 0;
	if (surface->maker != client)
		return STATUS_ACCESS_DENIED;
	ruxnwddm_lock(&pvg->surfaces_lock);
	if (!surface->token) {
		status = new_token(pvg, &surface->token);
		if (NT_SUCCESS(status)) {
			InsertTailList(&pvg->exported, &surface->exported);
			InterlockedIncrement64(&pvg->counts.exports);
			InterlockedIncrement64(&pvg->counts.exported_now);
		} else {
			surface->token = 0;
		}
	}
	*token = surface->token;
	ruxnwddm_unlock(&pvg->surfaces_lock);
	return status;
}

// Another client takes a hold on the surface that has the token. The
// caller puts it in the client's table.
NTSTATUS pvg_surface_import(RUXNWDDM_CLIENT *client, ULONG64 token, struct pvg_surface **out)
{
	RUXNWDDM_PVG *pvg = client->pvg;
	struct pvg_surface *found = NULL;
	PLIST_ENTRY link;

	*out = NULL;
	if (!token)
		return STATUS_INVALID_PARAMETER;
	ruxnwddm_lock(&pvg->surfaces_lock);
	for (link = pvg->exported.Flink; link != &pvg->exported; link = link->Flink) {
		struct pvg_surface *surface = CONTAINING_RECORD(link, struct pvg_surface,
								    exported);

		if (surface->token == token) {
			found = surface;
			break;
		}
	}
	if (!found) {
		ruxnwddm_unlock(&pvg->surfaces_lock);
		InterlockedIncrement64(&pvg->counts.imports_refused);
		return STATUS_NOT_FOUND;
	}
	// The maker has it already, and a second entry of its own would undo
	// its mapping when given up.
	if (found->maker == client) {
		ruxnwddm_unlock(&pvg->surfaces_lock);
		return STATUS_INVALID_PARAMETER;
	}
	found->holders++;
	ruxnwddm_unlock(&pvg->surfaces_lock);
	InterlockedIncrement64(&pvg->counts.imports);
	InterlockedIncrement64(&pvg->counts.holders_now);
	*out = found;
	return STATUS_SUCCESS;
}

// Kernel hold on an exported surface token without requiring a client or
// rejecting the token's own maker process (used by Kosmodrom SURFACE regions).
NTSTATUS pvg_surface_hold_token(RUXNWDDM_PVG *pvg, ULONG64 token, struct pvg_surface **out)
{
	struct pvg_surface *found = NULL;
	PLIST_ENTRY link;

	*out = NULL;
	if (!token || !pvg)
		return STATUS_INVALID_PARAMETER;
	ruxnwddm_lock(&pvg->surfaces_lock);
	for (link = pvg->exported.Flink; link != &pvg->exported; link = link->Flink) {
		struct pvg_surface *surface = CONTAINING_RECORD(link, struct pvg_surface,
								    exported);

		if (surface->token == token) {
			found = surface;
			break;
		}
	}
	if (!found) {
		ruxnwddm_unlock(&pvg->surfaces_lock);
		InterlockedIncrement64(&pvg->counts.imports_refused);
		return STATUS_NOT_FOUND;
	}
	found->holders++;
	ruxnwddm_unlock(&pvg->surfaces_lock);
	InterlockedIncrement64(&pvg->counts.imports);
	InterlockedIncrement64(&pvg->counts.holders_now);
	*out = found;
	return STATUS_SUCCESS;
}

// The client lets its hold on the surface go. If it is the maker, the
// mapping into its process is undone, which must happen in that process.
// When the last holder lets go, the token stops working and the memory
// goes; a surface whose user mapping could not be undone keeps its memory
// for good.
static void surface_release_common(RUXNWDDM_PVG *pvg, RUXNWDDM_CLIENT *client,
				   struct pvg_surface *surface)
{
	BOOLEAN maker = client != NULL && surface->maker == client;

	if (maker && surface->user) {
		if (PsGetCurrentProcess() == client->process) {
			MmUnmapLockedPages(surface->user, surface->mdl);
			surface->user = NULL;
		} else {
			surface->kept = TRUE;
		}
	}

	ruxnwddm_lock(&pvg->surfaces_lock);
	if (maker) {
		surface->maker = NULL;
		if (surface->holders > 1)
			InterlockedIncrement64(&pvg->counts.outlived_maker);
	} else {
		InterlockedIncrement64(&pvg->counts.import_releases);
	}
	InterlockedDecrement64(&pvg->counts.holders_now);
	if (--surface->holders) {
		ruxnwddm_unlock(&pvg->surfaces_lock);
		return;
	}
	// The token works as long as anyone holds the surface, the maker or
	// not: the compositor often opens a window's surface after the
	// program has let its own handle go, while the allocation over it
	// still holds it (runs rn40 to rn55: such imports failed with
	// STATUS_NOT_FOUND and dwm drew nothing for them).
	if (surface->token) {
		RemoveEntryList(&surface->exported);
		InitializeListHead(&surface->exported);
		surface->token = 0;
		InterlockedDecrement64(&pvg->counts.exported_now);
	}
	if (surface->kept)
		pvg_surface_forget(pvg, surface);
	else
		surface_free(pvg, surface);
	ruxnwddm_unlock(&pvg->surfaces_lock);
}

void pvg_surface_release(RUXNWDDM_CLIENT *client, struct pvg_surface *surface)
{
	surface_release_common(client->pvg, client, surface);
}

void pvg_surface_hold(RUXNWDDM_PVG *pvg, struct pvg_surface *surface)
{
	ruxnwddm_lock(&pvg->surfaces_lock);
	surface->holders++;
	InterlockedIncrement64(&pvg->counts.holders_now);
	ruxnwddm_unlock(&pvg->surfaces_lock);
}

void pvg_surface_drop(RUXNWDDM_PVG *pvg, struct pvg_surface *surface)
{
	surface_release_common(pvg, NULL, surface);
}

// Its holders, for the allocation list (alloc_list.c); read without the lock.
ULONG pvg_surface_holders(const struct pvg_surface *surface)
{
	return surface->holders;
}
