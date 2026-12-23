// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// The live allocations, for the lab: every allocation a device made or
// opened is on the adapter's list from its making to its end, and the
// ALLOCATIONS escape (wddmtool allocs) copies the list out. Run rn64 found
// allocations over surfaces outliving the programs that made them, each
// holding its surface's memory, until new ones could not be made; this
// shows which ones stay and who still has them open.

#include "ruxnwddm.h"
#include "ruxnwddm_escape.h"

void ruxnwddm_alloc_list_init(RUXNWDDM_ADAPTER *a)
{
	KeInitializeSpinLock(&a->allocs.lock);
	InitializeListHead(&a->allocs.live);
	a->allocs.count = 0;
}

void ruxnwddm_alloc_listed(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al)
{
	KIRQL irql;

	al->maker_process = (ULONG)(ULONG_PTR)PsGetCurrentProcessId();
	KeAcquireSpinLock(&a->allocs.lock, &irql);
	InsertTailList(&a->allocs.live, &al->link);
	a->allocs.count++;
	KeReleaseSpinLock(&a->allocs.lock, irql);
}

void ruxnwddm_alloc_unlisted(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al)
{
	KIRQL irql;

	if (!al->link.Flink)
		return;
	KeAcquireSpinLock(&a->allocs.lock, &irql);
	RemoveEntryList(&al->link);
	a->allocs.count--;
	KeReleaseSpinLock(&a->allocs.lock, irql);
	al->link.Flink = al->link.Blink = NULL;
}

// The CPU target with this number (allocation.c), which cannot go until it is
// dropped. A program that makes up a number finds nothing or its own.
RUXNWDDM_ALLOCATION *ruxnwddm_cpu_target_hold(RUXNWDDM_ADAPTER *a, ULONG64 number)
{
	RUXNWDDM_ALLOCATION *found = NULL;
	LIST_ENTRY *link;
	KIRQL irql;

	if (!number)
		return NULL;
	KeAcquireSpinLock(&a->allocs.lock, &irql);
	for (link = a->allocs.live.Blink; link != &a->allocs.live; link = link->Blink) {
		RUXNWDDM_ALLOCATION *al = CONTAINING_RECORD(link, RUXNWDDM_ALLOCATION, link);

		if (al->cpu_target && al->info.surface_token == number) {
			if (ExAcquireRundownProtection(&al->writers))
				found = al;
			break;
		}
	}
	KeReleaseSpinLock(&a->allocs.lock, irql);
	return found;
}

void ruxnwddm_cpu_target_drop(RUXNWDDM_ALLOCATION *al)
{
	ExReleaseRundownProtection(&al->writers);
}

// The surface's holder count is read without the surfaces' lock: a number
// for a person to read, which may be a moment old. The surface itself
// cannot go while the allocation is listed, as the allocation holds it.
void ruxnwddm_alloc_list_fill(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_allocations *out)
{
	LIST_ENTRY *link;
	KIRQL irql;
	ULONG n = 0;

	KeAcquireSpinLock(&a->allocs.lock, &irql);
	out->live = a->allocs.count;
	for (link = a->allocs.live.Flink; link != &a->allocs.live && n < RUXNWDDM_ALLOCATIONS_MOST;
	     link = link->Flink) {
		RUXNWDDM_ALLOCATION *al = CONTAINING_RECORD(link, RUXNWDDM_ALLOCATION, link);
		struct ruxnwddm_escape_allocation *e = &out->list[n++];

		e->process = al->maker_process;
		e->opened = al->opened_by != NULL;
		e->flags = al->info.flags;
		e->format = al->info.format;
		e->width = al->info.width;
		e->height = al->info.height;
		e->surface_token = (al->info.flags & RUXNWDDM_ALLOC_SURFACE) ? al->info.surface_token : 0;
		e->surface_holders = al->surface ? (unsigned int)pvg_surface_holders(al->surface) : 0;
		e->reserved = 0;
	}
	KeReleaseSpinLock(&a->allocs.lock, irql);
	out->returned = n;
}

// Live surface-backed allocations created by the calling process itself, in
// creation order (keeping the newest RUXNWDDM_MY_SURFACES_MOST if more exist).
void ruxnwddm_my_surfaces_fill(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_my_surfaces *out)
{
	ULONG self = (ULONG)(ULONG_PTR)PsGetCurrentProcessId();
	LIST_ENTRY *link;
	KIRQL irql;
	ULONG total = 0, n = 0;

	KeAcquireSpinLock(&a->allocs.lock, &irql);
	for (link = a->allocs.live.Flink; link != &a->allocs.live; link = link->Flink) {
		RUXNWDDM_ALLOCATION *al = CONTAINING_RECORD(link, RUXNWDDM_ALLOCATION, link);

		if (al->opened_by || al->maker_process != self ||
		    !(al->info.flags & RUXNWDDM_ALLOC_SURFACE) || !al->info.surface_token)
			continue;
		if (n < RUXNWDDM_MY_SURFACES_MOST) {
			out->entries[n].surface_token = al->info.surface_token;
			out->entries[n].width = al->info.width;
			out->entries[n].height = al->info.height;
			out->entries[n].format = al->info.format;
			out->entries[n].flags = al->info.flags;
			n++;
		} else {
			RtlMoveMemory(&out->entries[0], &out->entries[1],
				      (RUXNWDDM_MY_SURFACES_MOST - 1) * sizeof(out->entries[0]));
			out->entries[RUXNWDDM_MY_SURFACES_MOST - 1].surface_token =
				al->info.surface_token;
			out->entries[RUXNWDDM_MY_SURFACES_MOST - 1].width = al->info.width;
			out->entries[RUXNWDDM_MY_SURFACES_MOST - 1].height = al->info.height;
			out->entries[RUXNWDDM_MY_SURFACES_MOST - 1].format = al->info.format;
			out->entries[RUXNWDDM_MY_SURFACES_MOST - 1].flags = al->info.flags;
		}
		total++;
	}
	KeReleaseSpinLock(&a->allocs.lock, irql);
	out->total = total;
	out->count = n;
}
