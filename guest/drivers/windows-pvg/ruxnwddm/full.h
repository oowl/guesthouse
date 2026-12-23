// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// The state and the functions of the render and display sides:
// allocations, devices and contexts, the fence of the one engine, flips and
// the stand-in vertical blank, and the map of GPU virtual addresses that
// monitored fences need. Included by ruxnwddm.h, before the adapter, which
// holds the adapter-wide parts.

#ifndef RUXNWDDM_FULL_H
#define RUXNWDDM_FULL_H

#include "ruxnwddm_umd.h"

typedef struct _RUXNWDDM_ADAPTER RUXNWDDM_ADAPTER;
typedef struct _RUXNWDDM_DEVICE RUXNWDDM_DEVICE;
struct _RUXNWDDM_CLIENT;
struct _RUXNWDDM_KOSM;
struct _RUXNWDDM_KOSM_CTX;
struct pvg_surface;

// An allocation as created, or as one device opened it.
typedef struct _RUXNWDDM_ALLOCATION {
	struct ruxnwddm_alloc_info info;
	RUXNWDDM_DEVICE *opened_by;	// NULL for the created one
	// The surface it lies over, held by the display's client, for
	// allocations made with RUXNWDDM_ALLOC_SURFACE; NULL otherwise.
	struct pvg_surface *surface;
	BOOLEAN standard_primary;
	// A surface of Windows' own that the CPU reads: the target of a blt
	// present the desktop composes on the CPU (blt_present.c).
	BOOLEAN cpu_target;
	// Of either: the pages VidMm mapped into the aperture for it, and for
	// a CPU target a view of them, made when first written to.
	RUXNWDDM_LOCK aperture_lock;
	LIST_ENTRY aperture_ranges;
	PMDL view_mdl;
	PUCHAR view;
	EX_RUNDOWN_REF writers;		// a CPU target's, waited for before it goes
	volatile LONG64 present_id;
	volatile LONG address_flags;	// setup address or context-bearing flip
	volatile LONG64 primary_address;	// newest flip address for this allocation
	ULONG maker_process;		// who made it (or opened it), for the escapes
	LIST_ENTRY link;		// in the adapter's list of live ones (alloc_list.c)
} RUXNWDDM_ALLOCATION;

struct _RUXNWDDM_DEVICE {
	RUXNWDDM_ADAPTER *adapter;
	HANDLE runtime_handle;
	// Its client, made at its first surface control (pvg_client.c).
	struct _RUXNWDDM_CLIENT *volatile client;
	RUXNWDDM_LOCK kosm_ctx_lock;
	struct _RUXNWDDM_KOSM_CTX *kosm_ctx;
};

typedef struct _RUXNWDDM_CONTEXT {
	RUXNWDDM_DEVICE *device;
	UINT node;
	BOOLEAN system;
} RUXNWDDM_CONTEXT;

// The fence of the one engine. Read and written under the graphics
// kernel's interrupt lock (DxgkCbSynchronizeExecution).
typedef struct _RUXNWDDM_FENCE {
	volatile UINT pending;		// the newest fence submitted
	UINT completed;			// the newest reported done
	UINT preempt;
	volatile LONG preempt_pending;
	KDPC dpc;			// reports completion after the submit returns
} RUXNWDDM_FENCE;

#define RUXNWDDM_VSYNC_GAP_BUCKETS	4
#define RUXNWDDM_SWAP_TIME_BUCKETS	5

// The flip state and the timer that stands in for the vertical blank.
typedef struct _RUXNWDDM_FLIP {
	BOOLEAN running;
	volatile BOOLEAN stopping;
	volatile BOOLEAN vsync_enabled;
	KSPIN_LOCK vsync_lock;		// serializes arming, ControlInterrupt and teardown
	BOOLEAN vsync_armed;		// includes a callback in progress
	BOOLEAN vsync_after_idle;	// exclude the deliberate pause from frame gaps
	ULONG64 vsync_parked_since, vsync_parked_100ns;
	ULONG64 vsync_parks, vsync_reports;
	volatile LONG64 presented_address;	// Kosm K_SHOW acknowledged by the helper
	volatile LONG mpo_primary;
	volatile LONG64 presented_id;
	ULONG presented_mapping, submitted_mapping;
	volatile LONG64 resize_deadline;	// interrupt time, owned by the flip worker
	ULONG resize_width, resize_height, resize_hz;
	BOOLEAN deferred_modeset, waiting_for_frame;
	struct pvg_surface *resize_surface;	// protected by display_client->lock
	ULONG64 standard_shows, copied_count;
	volatile LONG monitor_pending;
	// Written at the interrupt's level, so with interlocked stores only.
	RUXNWDDM_ALLOCATION *volatile shown;
	RUXNWDDM_ALLOCATION *volatile copying;
	// The allocation whose surface the display was last told to show.
	RUXNWDDM_ALLOCATION *swapped;
	ULONG64 shown_count;		// flips the display was told to show
	ULONG64 failures;		// shows that failed; showing stops after one
	ULONG64 failures_before_power_up;	// of devices before the last power-up
	volatile BOOLEAN powered;	// the adapter is in D0
	ULONG shown_pid;
	KTIMER timer;
	KDPC dpc;
	PEX_TIMER high_res_timer;	// one-shot, re-armed against next_due (flip.c)
	volatile LONGLONG next_due;	// also the scanline phase while the timer is idle
	volatile LONG rate_reset;	// refresh rate changed; re-seed next_due on next tick
	ULONG64 vsyncs_late;		// callbacks a period or more late
	ULONG64 vsyncs_resynced;	// times the schedule was moved on
	KEVENT copy_wake;
	KEVENT show_wake;
	// Timing, all from KeQueryPerformanceCounter, for the frame rate's
	// questions (run rn16: 60 frames presented, about 47 swaps shown).
	LONGLONG first_vsync, last_vsync, first_swap, last_swap, qpc_frequency;
	ULONG64 vsync_gaps[RUXNWDDM_VSYNC_GAP_BUCKETS];	// <12, <20, <28, more ms
	ULONG64 swap_times[RUXNWDDM_SWAP_TIME_BUCKETS];	// <2, <4, <8, <16, more ms
	ULONG64 swap_most_us;
	ULONG64 superseded;		// flips replaced before the worker showed them
	volatile ULONG64 flips_seen;		// a->flip.flips when the worker last looked
	HANDLE thread;
	ULONG64 vsyncs;
	volatile LONG64 flips;
	volatile LONG immediate_pending;	// FlipImmediate asked for a show from DIRQL
	volatile LONG64 last_swap_done_it;	// KeQueryInterruptTime when the helper last answered a show
} RUXNWDDM_FLIP;

// GPU virtual page to guest page, for the few pages that hold fences.
#define RUXNWDDM_VA_MAP_SIZE	256

typedef struct _RUXNWDDM_VA_MAP {
	KSPIN_LOCK lock;
	ULONG next;
	struct {
		HANDLE process;
		ULONG64 va;
		ULONG64 phys;
	} entry[RUXNWDDM_VA_MAP_SIZE];
} RUXNWDDM_VA_MAP;

// What the full driver has done, for the INFO escape.
typedef struct _RUXNWDDM_FULL_COUNTS {
	volatile LONG64 devices;
	volatile LONG64 contexts;
	volatile LONG64 processes;
	volatile LONG64 allocations;
	volatile LONG64 allocations_freed;
	volatile LONG64 primaries;
	volatile LONG64 submits;
	volatile LONG64 paging_submits;
	volatile LONG64 paging_ops;
	volatile LONG64 paging_skipped;
	volatile LONG64 fences_written;
	volatile LONG64 fences_lost;
	volatile LONG64 presents;
	volatile LONG64 resources;
	volatile LONG64 present_flips;
	volatile LONG64 present_blts;
	volatile LONG64 present_to_primary;
	volatile LONG64 surface_allocations;
	volatile LONG64 surface_imports_failed;
	// The user-mode driver's notes, by event.
	volatile LONG umd_count[RUXNWDDM_UMD_NOTES];
	ULONG umd_value[RUXNWDDM_UMD_NOTES];
	ULONG umd_process[RUXNWDDM_UMD_NOTES];
} RUXNWDDM_FULL_COUNTS;

// Where blt presents go (blt_present.c): for each program's presented
// surface, the surface of the compositor's window it was blt to.
#define RUXNWDDM_BLT_DEST_COUNT	64

typedef struct _RUXNWDDM_BLT_DEST {
	ULONG process;
	ULONG64 src_token, dst_token;
	UINT width, height, format, cpu_read;
	int src_left, src_top, src_right, src_bottom;
	int dst_left, dst_top, dst_right, dst_bottom;
	ULONG64 presents;
} RUXNWDDM_BLT_DEST;

// Every live allocation, made or opened, for the ALLOCATIONS escape: which
// ones outlive the programs that made them (run rn64).
typedef struct _RUXNWDDM_ALLOC_LIST {
	KSPIN_LOCK lock;
	LIST_ENTRY live;
	ULONG count;
} RUXNWDDM_ALLOC_LIST;

typedef struct _RUXNWDDM_BLT_DESTS {
	KSPIN_LOCK lock;
	RUXNWDDM_BLT_DEST dest[RUXNWDDM_BLT_DEST_COUNT];
	struct ruxnwddm_mapping_sample mappings[RUXNWDDM_MAPPING_SAMPLES];
	UINT mapping_count;
	UINT next;			// the entry taken next when none matches
	volatile LONG noted;		// blts noted, for the first few records
	volatile LONG seen;		// blt presents seen, likewise
	RUXNWDDM_LOCK map_lock;		// a presented surface gets one system address
	volatile LONG filled, unfilled;	// CPU targets written, and not
} RUXNWDDM_BLT_DESTS;

// caps.c
NTSTATUS ruxnwddm_query_adapter_info_full(RUXNWDDM_ADAPTER *a, const DXGKARG_QUERYADAPTERINFO *args);

// alloc_list.c
void ruxnwddm_alloc_list_init(RUXNWDDM_ADAPTER *a);
ULONG pvg_surface_holders(const struct pvg_surface *surface);	// pvg_surface.c
void ruxnwddm_alloc_listed(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al);
void ruxnwddm_alloc_unlisted(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al);
struct ruxnwddm_escape_allocations;
RUXNWDDM_ALLOCATION *ruxnwddm_cpu_target_hold(RUXNWDDM_ADAPTER *a, ULONG64 number);
void ruxnwddm_cpu_target_drop(RUXNWDDM_ALLOCATION *al);
void ruxnwddm_alloc_list_fill(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_allocations *out);
struct ruxnwddm_escape_my_surfaces;
void ruxnwddm_my_surfaces_fill(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_my_surfaces *out);

// allocation.c
NTSTATUS ruxnwddm_create_allocation(RUXNWDDM_ADAPTER *a, DXGKARG_CREATEALLOCATION *args);
NTSTATUS ruxnwddm_destroy_allocation(RUXNWDDM_ADAPTER *a, const DXGKARG_DESTROYALLOCATION *args);
NTSTATUS ruxnwddm_describe_allocation(RUXNWDDM_ADAPTER *a, DXGKARG_DESCRIBEALLOCATION *args);
NTSTATUS ruxnwddm_standard_allocation(RUXNWDDM_ADAPTER *a,
				      DXGKARG_GETSTANDARDALLOCATIONDRIVERDATA *args);
NTSTATUS ruxnwddm_open_allocation(RUXNWDDM_DEVICE *dev, const DXGKARG_OPENALLOCATION *args);
NTSTATUS ruxnwddm_close_allocation(RUXNWDDM_ADAPTER *a, const DXGKARG_CLOSEALLOCATION *args);

// paging.c
NTSTATUS ruxnwddm_build_paging_buffer(RUXNWDDM_ADAPTER *a, DXGKARG_BUILDPAGINGBUFFER *args);
SIZE_T ruxnwddm_root_page_table_size(DXGKARG_GETROOTPAGETABLESIZE *args);
NTSTATUS ruxnwddm_primary_map(RUXNWDDM_ALLOCATION *al, SIZE_T first, SIZE_T count, PMDL mdl, ULONG offset);
void ruxnwddm_primary_unmap(RUXNWDDM_ALLOCATION *al, SIZE_T first, SIZE_T count);
NTSTATUS ruxnwddm_primary_snapshot(RUXNWDDM_ALLOCATION *al, ULONG64 address);
PUCHAR ruxnwddm_cpu_target_lock(RUXNWDDM_ALLOCATION *al);
void ruxnwddm_cpu_target_unlock(RUXNWDDM_ALLOCATION *al);

// render.c
NTSTATUS ruxnwddm_create_device(RUXNWDDM_ADAPTER *a, DXGKARG_CREATEDEVICE *args);
NTSTATUS ruxnwddm_destroy_device(RUXNWDDM_DEVICE *dev);
NTSTATUS ruxnwddm_create_context(RUXNWDDM_DEVICE *dev, DXGKARG_CREATECONTEXT *args);
NTSTATUS ruxnwddm_destroy_context(RUXNWDDM_CONTEXT *ctx);
NTSTATUS ruxnwddm_create_process(RUXNWDDM_ADAPTER *a, DXGKARG_CREATEPROCESS *args);
void ruxnwddm_fence_init(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_submit_virtual(RUXNWDDM_ADAPTER *a, const DXGKARG_SUBMITCOMMANDVIRTUAL *args);
NTSTATUS ruxnwddm_submit(RUXNWDDM_ADAPTER *a, const DXGKARG_SUBMITCOMMAND *args);
NTSTATUS ruxnwddm_preempt(RUXNWDDM_ADAPTER *a, const DXGKARG_PREEMPTCOMMAND *args);
NTSTATUS ruxnwddm_query_current_fence(RUXNWDDM_ADAPTER *a, DXGKARG_QUERYCURRENTFENCE *args);
NTSTATUS ruxnwddm_query_engine_status(RUXNWDDM_ADAPTER *a, DXGKARG_QUERYENGINESTATUS *args);
NTSTATUS ruxnwddm_reset_engine(RUXNWDDM_ADAPTER *a, DXGKARG_RESETENGINE *args);
NTSTATUS ruxnwddm_node_metadata(UINT node, DXGKARG_GETNODEMETADATA *args);
NTSTATUS ruxnwddm_calibrate_clock(RUXNWDDM_ADAPTER *a, DXGKARG_CALIBRATEGPUCLOCK *args);

// flip.c
NTSTATUS ruxnwddm_flip_start(RUXNWDDM_ADAPTER *a);
void ruxnwddm_flip_arm_resize(RUXNWDDM_ADAPTER *a);
void ruxnwddm_flip_rate_changed(RUXNWDDM_ADAPTER *a);
void ruxnwddm_flip_power(RUXNWDDM_ADAPTER *a, BOOLEAN on);
void ruxnwddm_flip_stop(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_set_source_address(RUXNWDDM_ADAPTER *a, const DXGKARG_SETVIDPNSOURCEADDRESS *args);
void ruxnwddm_keep_resize_surface(RUXNWDDM_ADAPTER *a, struct pvg_surface *surface);
void ruxnwddm_flip_forget(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al);
NTSTATUS ruxnwddm_control_interrupt(RUXNWDDM_ADAPTER *a, DXGK_INTERRUPT_TYPE type, BOOLEAN enable);
NTSTATUS ruxnwddm_get_scan_line(RUXNWDDM_ADAPTER *a, DXGKARG_GETSCANLINE *args);

// driver_full.c
NTSTATUS ruxnwddm_check_primary_plane(const HANDLE adapter, DXGKARG_CHECKMULTIPLANEOVERLAYSUPPORT3 *args);
NTSTATUS ruxnwddm_set_mpo_primary(const HANDLE adapter, DXGKARG_SETVIDPNSOURCEADDRESSWITHMULTIPLANEOVERLAY3 *args);
extern BOOLEAN ruxnwddm_hdr_timings;
void ruxnwddm_fill_full(DRIVER_INITIALIZATION_DATA *init);

#endif
