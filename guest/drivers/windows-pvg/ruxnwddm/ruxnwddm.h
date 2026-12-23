// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// ruxnwddm: a WDDM render and display miniport for Kosmodrom's PCI device.
// Programs draw on the host's GPU through the Kosmodrom transport, and the
// driver has the device show the surfaces Windows flips to; no pixel of a
// frame is copied by the CPU, but for Windows' own standard primary
// (standard_primary.c).
//
// The graphics kernel owns the device and hands us its resources and
// interrupts.

#ifndef RUXNWDDM_H
#define RUXNWDDM_H

#include <ntddk.h>
#include <dispmprt.h>

#include "ruxnwddm_escape.h"

#define RUXNWDDM_DRIVER_VERSION		0x00040000u	// 0.4.0

// The device's PCI ids. The driver checks them before it maps anything.
#define RUXNWDDM_VENDOR_ID		0x1af4
#define RUXNWDDM_DEVICE_ID		0x10f1

// The device counts memory in 16 KiB pages.
#define RUXNWDDM_PAGE_SHIFT		14
#define RUXNWDDM_PAGE_SIZE		(1UL << RUXNWDDM_PAGE_SHIFT)

// One source, one target, one monitor.
#define RUXNWDDM_SOURCES		1
#define RUXNWDDM_CHILDREN		1
#define RUXNWDDM_SOURCE_ID		0
#define RUXNWDDM_TARGET_ID		0

// The adapter's own power state is reported for hardware id 0; the child's
// for its target id. Both happen to be 0 here, so the call says which.
#define RUXNWDDM_ADAPTER_UID		DISPLAY_ADAPTER_HW_ID

#define RUXNWDDM_BYTES_PER_PIXEL	4

// Guest GPU addresses assigned to the VidMm aperture and local VRAM segments.
#define RUXNWDDM_APERTURE_BASE		0xC0000000ULL
#define RUXNWDDM_APERTURE_BYTES		(8ULL << 30)
#define RUXNWDDM_VRAM_BASE		0x400000000ULL
#define RUXNWDDM_VRAM_DEFAULT_BYTES	(4ULL << 30)
#define RUXNWDDM_VRAM_MIN_BYTES		(256ULL << 20)

// The default refresh rate when none is offered, and the dynamic cap.
#define RUXNWDDM_REFRESH_HZ		60
#define RUXNWDDM_MAX_REFRESH_HZ		240
#define RUXNWDDM_MAX_MODES		16
#define RUXNWDDM_BITS_PER_PIXEL		32

typedef struct _RUXNWDDM_MODE {
	ULONG width;
	ULONG height;
	ULONG refresh_hz;
} RUXNWDDM_MODE;

static __forceinline ULONG ruxnwddm_clamp_refresh(ULONG hz)
{
	if (!hz)
		return RUXNWDDM_REFRESH_HZ;
	return hz > RUXNWDDM_MAX_REFRESH_HZ ? RUXNWDDM_MAX_REFRESH_HZ : hz;
}

// The device asks for four MSI messages. Kosmodrom raises message 2, and
// the graphics kernel's own notifications are synchronized with it.
#define RUXNWDDM_MSG_KOSM		2

// A block of device memory: zeroed, contiguous, aligned to 16 KiB.
typedef struct _RUXNWDDM_PAGES {
	PVOID allocation;
	PVOID va;
	PHYSICAL_ADDRESS phys;
	SIZE_T bytes;
} RUXNWDDM_PAGES;

// A lock for code that may wait while holding it, at PASSIVE_LEVEL.
typedef struct _RUXNWDDM_LOCK {
	KEVENT event;
} RUXNWDDM_LOCK;

static __forceinline void ruxnwddm_lock_init(RUXNWDDM_LOCK *lock)
{
	KeInitializeEvent(&lock->event, SynchronizationEvent, TRUE);
}

static __forceinline void ruxnwddm_lock(RUXNWDDM_LOCK *lock)
{
	KeWaitForSingleObject(&lock->event, Executive, KernelMode, FALSE, NULL);
}

static __forceinline void ruxnwddm_unlock(RUXNWDDM_LOCK *lock)
{
	KeSetEvent(&lock->event, IO_NO_INCREMENT, FALSE);
}

#include "full.h"

// The firmware's framebuffer, and its shape: the bugcheck screen is written
// there (present.c).
typedef struct _RUXNWDDM_SCANOUT {
	ULONG kind;			// RUXNWDDM_SCANOUT_*
	PHYSICAL_ADDRESS phys;
	SIZE_T bytes;			// mapped length
	PUCHAR va;			// mapped write-combined
	ULONG width, height, pitch;
	D3DDDIFORMAT format;
} RUXNWDDM_SCANOUT;

struct _RUXNWDDM_ADAPTER {
	PDEVICE_OBJECT pdo;
	ULONGLONG link_change_id;
	ULONG link_signature;
	volatile LONG output_pq;	// active WDDM 2.2 timing, zero after adapter initialization
	DXGKRNL_INTERFACE dxgk;
	DXGK_DEVICE_INFO device_info;
	BOOLEAN started;

	// BAR 4 as assigned: the doorbell's page, then the registers'.
	PHYSICAL_ADDRESS kosm_phys;
	ULONG kosm_length;
	ULONG interrupt_messages;

	// The early framebuffer's bank as read at start.
	ULONG efb_page, efb_bytes, efb_depth, efb_mode;

	// What Windows handed over at start, and its status.
	DXGK_DISPLAY_INFORMATION post;
	NTSTATUS post_status;

	RUXNWDDM_SCANOUT scanout;

	// The VidPN's modes and active state, synchronized with mode_lock.
	KSPIN_LOCK mode_lock;
	RUXNWDDM_MODE modes[RUXNWDDM_MAX_MODES];
	ULONG mode_count;
	RUXNWDDM_MODE active_mode;
	volatile LONG active_refresh_hz;
	volatile LONG hotplug_connected;
	volatile LONG modes_dirty;
	volatile LONG adopt_preferred;
	BOOLEAN source_visible;
	BOOLEAN mode_set;
	ULONG commits;
	DEVICE_POWER_STATE adapter_power;
	DEVICE_POWER_STATE monitor_power;

	volatile LONG64 irqs;		// message 2, bumped by the interrupt routine

	// The clients, surfaces and cursor (pvg.h) and the Kosmodrom transport
	// (pvg_kosm.h); pvg is allocated at add-device.
	struct _RUXNWDDM_PVG *pvg;
	struct _RUXNWDDM_KOSM *kosm;

	// The render side, the flips and their lists (full.h).
	RUXNWDDM_FENCE fence;
	RUXNWDDM_FLIP flip;
	RUXNWDDM_VA_MAP va_map;
	RUXNWDDM_FULL_COUNTS counts;
	RUXNWDDM_BLT_DESTS blt_dests;
	RUXNWDDM_ALLOC_LIST allocs;
};

// Negotiated scRGB scanout, modes, and host GPU memory budget.
BOOLEAN kosm_hdr10_scanout(const RUXNWDDM_ADAPTER *a);
BOOLEAN kosm_fp16_scanout(const RUXNWDDM_ADAPTER *a);
BOOLEAN kosm_fp16_mode(const RUXNWDDM_ADAPTER *a, ULONG width, ULONG height);
ULONG64 kosm_recommended_vram_bytes(const RUXNWDDM_ADAPTER *a);
void kosm_helper_caps(const RUXNWDDM_ADAPTER *a, unsigned int *version, unsigned int *features);

// adapter.c: start, stop, power, adapter and child queries.
BOOLEAN ruxnwddm_show_boot_frame(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_start(RUXNWDDM_ADAPTER *a, DXGK_START_INFO *start_info,
			DXGKRNL_INTERFACE *dxgk, ULONG *views, ULONG *children);
NTSTATUS ruxnwddm_stop(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_set_power(RUXNWDDM_ADAPTER *a, ULONG uid, DEVICE_POWER_STATE state,
			    POWER_ACTION action);
NTSTATUS ruxnwddm_query_child_relations(RUXNWDDM_ADAPTER *a, DXGK_CHILD_DESCRIPTOR *children,
					ULONG size);
NTSTATUS ruxnwddm_query_child_status(RUXNWDDM_ADAPTER *a, DXGK_CHILD_STATUS *status);
NTSTATUS ruxnwddm_release_post_display(RUXNWDDM_ADAPTER *a, D3DDDI_VIDEO_PRESENT_TARGET_ID target,
				       DXGK_DISPLAY_INFORMATION *info);

// scanout.c: finding and mapping the framebuffer the desktop is copied to.
NTSTATUS ruxnwddm_scanout_open(RUXNWDDM_ADAPTER *a);
void ruxnwddm_scanout_close(RUXNWDDM_ADAPTER *a);

// vidpn.c: one source, one target, and the host-advertised mode list.
void ruxnwddm_modes_update(RUXNWDDM_ADAPTER *a, const RUXNWDDM_MODE *modes, ULONG count);
NTSTATUS ruxnwddm_is_supported_vidpn(RUXNWDDM_ADAPTER *a, DXGKARG_ISSUPPORTEDVIDPN *args);
NTSTATUS ruxnwddm_enum_cofunc_modality(RUXNWDDM_ADAPTER *a,
				       const DXGKARG_ENUMVIDPNCOFUNCMODALITY *args);
NTSTATUS ruxnwddm_commit_vidpn(RUXNWDDM_ADAPTER *a, const DXGKARG_COMMITVIDPN *args);
NTSTATUS ruxnwddm_recommend_monitor_modes(RUXNWDDM_ADAPTER *a,
					  const DXGKARG_RECOMMENDMONITORMODES *args);

// present.c: the bugcheck screen.
void ruxnwddm_blank(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_system_display_enable(RUXNWDDM_ADAPTER *a, UINT *width, UINT *height,
					D3DDDIFORMAT *format);
void ruxnwddm_system_display_write(RUXNWDDM_ADAPTER *a, const VOID *source, UINT width,
				   UINT height, UINT stride, UINT x, UINT y);

// interrupt.c
BOOLEAN ruxnwddm_interrupt(RUXNWDDM_ADAPTER *a, ULONG message);
void ruxnwddm_dpc(RUXNWDDM_ADAPTER *a);

// escape.c
NTSTATUS ruxnwddm_escape(RUXNWDDM_ADAPTER *a, const DXGKARG_ESCAPE *args);

// pages.c
NTSTATUS ruxnwddm_alloc_pages(RUXNWDDM_PAGES *block, SIZE_T bytes);
void ruxnwddm_free_pages(RUXNWDDM_PAGES *block);

// record.c
void ruxnwddm_record_mode(const RUXNWDDM_MODE *mode);
void ruxnwddm_record_ulong(PCWSTR name, ULONG value);
void ruxnwddm_record_ulong64(PCWSTR name, ULONG64 value);
ULONG ruxnwddm_record_count(PCWSTR name);
ULONG ruxnwddm_record_read(PCWSTR name);
ULONG ruxnwddm_record_read_default(PCWSTR name, ULONG fallback);
NTSTATUS ruxnwddm_note(PCWSTR name, NTSTATUS status);
NTSTATUS ruxnwddm_record_init(PUNICODE_STRING registry_path);
void ruxnwddm_record_free(void);

// blt_present.c
void ruxnwddm_blt_init(RUXNWDDM_ADAPTER *a);
void ruxnwddm_blt_note(RUXNWDDM_ADAPTER *a, const RUXNWDDM_ALLOCATION *src, const RUXNWDDM_ALLOCATION *dst,
		       const RECT *src_rect, const RECT *dst_rect);
void ruxnwddm_blt_fill(RUXNWDDM_ADAPTER *a, const RUXNWDDM_ALLOCATION *src, const RUXNWDDM_ALLOCATION *dst,
		       const DXGKARG_PRESENT *args);
NTSTATUS ruxnwddm_blt_dest(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_blt_dest *q);
// klog.c: lines of processes that cannot write a log of their own.
NTSTATUS ruxnwddm_klog_line(struct ruxnwddm_escape_log *line);
NTSTATUS ruxnwddm_klog_read(struct ruxnwddm_escape_log_read *read);
void ruxnwddm_klog_event(const char *what, ULONG64 a, ULONG64 b, ULONG64 c, LONG status);

#endif
