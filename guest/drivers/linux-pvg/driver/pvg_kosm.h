/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Kosmodrom, the way to the Mac's GPU: what the parts of the guest
 * kernel's side share (pvg_kosm.c the device, pvg_kosm_file.c contexts,
 * regions and mmap, pvg_kosm_wait.c waits, fences and gates). The bytes on
 * the wire are kosm_protocol.h, a copy of Mesa's; what programs call is
 * kosm_drm.h.
 */
#ifndef PVG_KOSM_H
#define PVG_KOSM_H

#include <linux/atomic.h>
#include <linux/bitmap.h>
#include <linux/dma-fence.h>
#include <linux/kref.h>
#include <linux/limits.h>
#include <linux/list.h>
#include <linux/mutex.h>
#include <linux/sizes.h>
#include <linux/spinlock.h>
#include <linux/wait.h>
#include <linux/workqueue.h>

#include <drm/drm_file.h>

#include "pvg.h"
#include "kosm_protocol.h"

/*
 * The device (QEMU's pvg-fwd): PCI 1af4:10f1, BAR 4 and four MSI vectors,
 * of which Kosmodrom's is 2. Page 0 of the BAR is the doorbell, page 1 these.
 */
#define KOSM_PCI_VENDOR		0x1af4
#define KOSM_PCI_DEVICE		0x10f1
#define KOSM_BAR		4
#define KOSM_HOSTMEM_BAR	2
#define KOSM_HOSTMEM_SHIFT	21
#define KOSM_HOSTMEM_CHUNK	(1ULL << KOSM_HOSTMEM_SHIFT)
#define KOSM_HOSTMEM_DISCARD_MAX SZ_64M
#define KOSM_BAR_PAGE		0x4000
#define KOSM_REG_ID		(KOSM_BAR_PAGE + 0x00)
#define KOSM_REG_KBLOCK		(KOSM_BAR_PAGE + 0x08)
#define KOSM_REG_KBLOCK_SIZE	(KOSM_BAR_PAGE + 0x10)
#define KOSM_REG_DEVPAGE	(KOSM_BAR_PAGE + 0x18)
#define KOSM_REG_SETUP		(KOSM_BAR_PAGE + 0x20)
#define KOSM_REG_STATUS		(KOSM_BAR_PAGE + 0x28)
#define PVG_KOSM_REG_HOSTMEM_SIZE	0x30
#define PVG_KOSM_REG_DISCARD_OFF	0x38
#define PVG_KOSM_REG_DISCARD_LEN	0x40
#define KOSM_REG_HOSTMEM_SIZE	(KOSM_BAR_PAGE + PVG_KOSM_REG_HOSTMEM_SIZE)
#define KOSM_REG_DISCARD_OFF	(KOSM_BAR_PAGE + PVG_KOSM_REG_DISCARD_OFF)
#define KOSM_REG_DISCARD_LEN	(KOSM_BAR_PAGE + PVG_KOSM_REG_DISCARD_LEN)
#define KOSM_ID_VALUE		0x424b4b52u
#define KOSM_STATUS_READY	1
#define KOSM_STATUS_SET		2
#define KOSM_STATUS_GONE	4
#define KOSM_VECTOR		2
/* The firmware's framebuffer has registers in page 1 too; the driver only turns it off. */
#define KOSM_REG_FB_ON		(KOSM_BAR_PAGE + 0x100)

/* The kernel block: the structure, then the kernel ring on a page of its own. */
#define KOSM_KRING_OFFSET	ALIGN(sizeof(struct kosm_kernel_block), KOSM_HOST_PAGE)
#define KOSM_KRING_SIZE		KOSM_HOST_PAGE
#define KOSM_KBLOCK_BYTES	(KOSM_KRING_OFFSET + KOSM_KRING_SIZE)

/*
 * Gates (BYPASS_GATE): the last KOSM_GATES event slots of a context are the
 * kernel's, the process's own event slots lie below them.
 */
#define KOSM_GATES		64
/* MTLPixelFormatBGRA8Unorm: what a surface is unless it says otherwise
 * (struct pvg_surface's format), and the format of everything else shown. */
#define KOSM_SURFACE_FORMAT	PVG_SURFACE_BGRA8

/* Region ids of a context: 1 .. KOSM_REGIONS - 1. */
#define KOSM_REGIONS		512
#define KOSM_REGION_MOST	(SZ_4G - KOSM_HOST_PAGE)

/*
 * mmap offsets, above all of GEM's (which end below 2^40 on 64-bit): the
 * device page, the doorbell, the file's context block, and region id at
 * id << 32 (a region is below 4 GiB).
 */
#define KOSM_MMAP_BASE		(1ULL << 44)
#define KOSM_MMAP_DEVICE	KOSM_MMAP_BASE
#define KOSM_MMAP_DOORBELL	(KOSM_MMAP_BASE + SZ_16M)
#define KOSM_MMAP_CONTEXT	(KOSM_MMAP_BASE + SZ_32M)
#define KOSM_MMAP_REGION(id)	(KOSM_MMAP_BASE + ((u64)(id) << 32))

/* How long the probe waits for the helper's magic (W0), and the ring for room. */
#define KOSM_MAGIC_WAIT_MS	2000
#define KOSM_ROOM_WAIT_MS	1000
/* An exported fence still unsignalled after this is signalled with an error. */
#define KOSM_FENCE_LIMIT_MS	(KOSM_FENCE_TIMEOUT_NS / NSEC_PER_MSEC)
/*
 * A refused allocation of contiguous memory is tried again for this long
 * (kosm_alloc_pages), pausing from KOSM_ALLOC_PAUSE_MS up to
 * KOSM_ALLOC_PAUSE_MOST_MS between tries. After a round failed, refusals
 * fail at once for KOSM_ALLOC_FULL_MS or until a region is let go.
 */
#define KOSM_ALLOC_RETRY_MS	2000
#define KOSM_ALLOC_PAUSE_MS	10
#define KOSM_ALLOC_PAUSE_MOST_MS	250
#define KOSM_ALLOC_FULL_MS	10000
/* How often the reaper looks for what the helper has let go. */
#define KOSM_REAP_MS		20

/* The kinds of BYPASS_WAIT: kosm_wait_kinds[] (pvg_kosm_wait.c) in ctx->waiters[]. */
#define KOSM_WAIT_KINDS		5

/* What the helper still holds after the guest let go: a region or a context. */
struct kosm_reap {
	struct list_head link;
	u32 kind;			/* KOSM_REAP_* */
};
#define KOSM_REAP_REGION	0
#define KOSM_REAP_CONTEXT	1

struct pvg_kosm_counts {
	atomic64_t irqs;		/* vector 2 */
	atomic64_t woken;		/* contexts woken by it */
	atomic64_t doorbells;		/* the kernel's own, for the kernel ring */
	atomic64_t waits;		/* BYPASS_WAIT calls */
	atomic64_t slept;		/* of them, those that slept */
	atomic64_t timeouts;
	atomic64_t fences;
	atomic64_t fences_late;		/* signalled with an error after the limit */
	atomic64_t ctx_waits;		/* direct cross-context GPU waits via FENCE_INFO */
	atomic64_t regions;
	atomic64_t regions_now;		/* live regions, including reaping */
	atomic64_t region_bytes;	/* now */
	atomic64_t region_fails;
	atomic64_t reaping_regions;	/* regions currently queued on reap list */
	atomic64_t reaping_bytes;	/* bytes of regions currently on reap list */
	atomic64_t kring_records;
	atomic64_t kring_room_waits;
	atomic64_t alloc_retried;	/* allocations CMA refused at first and tried again */
	atomic64_t alloc_won;		/* of them, those a later try got */
	atomic64_t alloc_full;		/* refused at once: the last round of tries failed */
	atomic64_t owner_ends;		/* contexts ended by their address space's end */
	atomic64_t piece_regions;	/* regions made of pieces (pvg_kosm_pieces.c) */
	atomic64_t piece_bytes;		/* now */
	atomic64_t pieces;		/* now */
	atomic64_t piece_fails;		/* pieces not had: contiguous memory tried instead */
	atomic64_t hostmem_bytes;	/* BAR 2 bytes currently allocated */
	atomic64_t hostmem_chunks;	/* BAR 2 2 MiB chunks currently allocated */
	atomic64_t hostmem_fallbacks;	/* >=2 MiB requests that fell back from BAR 2 */
};

struct pvg_kosm {
	struct pvg_device *pvg;
	void __iomem *bar;
	phys_addr_t doorbell_phys;
	struct page *dev_pages;
	struct kosm_device_page *dev;
	struct page *kb_pages;
	struct kosm_kernel_block *kb;
	u8 *kring;
	u32 helper_version;
	/*
	 * The helper's epoch as the kernel ring is for: written under
	 * kring_lock, where a record of a context is compared with it.
	 */
	u32 helper_epoch;
	bool gone;
	bool irq_armed;			/* helper advertised KOSM_FEATURE_IRQ_ARMED */
	int irq;
	/*
	 * Another helper in the place of one that has gone (kosm_restart in
	 * pvg_kosm.c): the work, how often it has set up anew, and the tries
	 * of the last minute.
	 */
	struct work_struct restart_work;
	bool leaving;
	u64 restarts;
	unsigned long restart_window;
	unsigned int restart_tries;

	struct mutex kring_lock;	/* kernel ring writers */
	u64 kring_head;			/* the kernel's copy */
	u64 kring_tail;			/* last tail read, checked */

	struct mutex lock;		/* contexts' indices */
	DECLARE_BITMAP(used, KOSM_MAX_CONTEXTS);
	spinlock_t ctx_lock;		/* the table the handler reads */
	struct pvg_kosm_ctx *ctx[KOSM_MAX_CONTEXTS];
	u32 serial;			/* regions' serials, under lock */
	u32 open_serial;		/* contexts' K_CTX_OPEN serials, under lock */

	spinlock_t reap_lock;
	struct list_head reap;		/* regions and contexts the helper holds */
	struct list_head pending_close;	/* closed contexts whose K_CTX_CLOSE got -EBUSY */
	struct delayed_work reap_work;
	struct delayed_work fence_work;
	struct work_struct doorbell_work;

	/*
	 * Host-memory PCI BAR 2 window (pvg_kosm_hostmem.c): 2 MiB slabs mapped
	 * Normal WB Cacheable (MEMREMAP_WB), discarded via BAR 4 DISCARD_* on free.
	 */
	phys_addr_t hostmem_phys;
	void *hostmem_va;
	u64 hostmem_size;
	u32 hostmem_total_chunks;
	bool hostmem_on;
	spinlock_t hostmem_lock;	/* protects hostmem_used */
	unsigned long *hostmem_used;
	unsigned long *hostmem_dirty;
	struct mutex discard_lock;	/* serializes DISCARD_OFF + DISCARD_LEN MMIO */

	struct pvg_kosm_counts counts;

	/*
	 * The display (pvg_kosm_display.c). The helper said at probe that it
	 * shows surfaces (KOSM_FEATURE_DISPLAY). show_seq is the last K_SHOW's
	 * seq, written under the scanout's lock and read by the handler;
	 * show_done the last seq a flip was ended for, the handler's alone;
	 * show_refused the helper's count as the sender last saw it.
	 */
	bool display;
	bool show_wait;		/* KOSM_FEATURE_SHOW_WAIT: K_SHOW carries GPU wait */
	bool queue_wait_ctx;	/* KOSM_FEATURE_QUEUE_WAIT_CTX: direct cross-ctx GPU wait */
	u64 show_seq;
	u64 show_done;
	u64 show_refused;
	u64 shows;		/* records sent */
	u64 shows_wait;		/* of them, pipelined with KOSM_SHOW_WAIT_COMMIT */
	u64 shown;		/* of them, answered while their flip waited */
	u64 shows_failed;	/* not sent: no room in the ring, or the helper gone */
	u64 shows_refused;	/* records the helper showed nothing for */
	/*
	 * The whole display (protocol 1.8). The helper said at probe that it
	 * can be all of it (KOSM_FEATURE_DISPLAY_ALL); display_up says the
	 * DRM side has a display, and taken that the helper was told so with
	 * K_DISPLAY, both under display_lock. The cursor's page holds its
	 * picture for the helper to read; cursor_lock is for it and the
	 * records' order. modes_seq is the kernel block's as the list was
	 * last read.
	 */
	bool display_all;
	struct mutex display_lock;
	bool display_up;
	bool taken;
	struct page *cursor_page;
	struct mutex cursor_lock;
	u64 cursor_glyphs;
	u64 cursor_records;
	struct work_struct modes_work;
	u32 modes_seq;
	u64 mode_lists;

	/*
	 * Surfaces the helper keeps itself (pvg_kosm_surface.c, protocol
	 * 1.9). The helper said at probe that it can (KOSM_FEATURE_SURFACES).
	 * surfaces_lock is for the ids, the order of the frees' records and
	 * the surfaces given up that wait for their answer.
	 */
	bool surfaces;
	/*
	 * Surfaces of RGBA16Float, eight bytes a pixel, linear scRGB, made,
	 * told and shown (KOSM_FEATURE_SURFACE_FP16, 1.11): the row alignment
	 * the helper takes for them (at least 16), or 0 where it cannot, or
	 * pvg.kosm_fp16=0 says no. Set at probe; a helper that comes later
	 * without them is not taken.
	 */
	u32 fp16_align;
	struct mutex surfaces_lock;
	DECLARE_BITMAP(surface_ids, KOSM_SURFACES_MOST);
	struct list_head surfaces_live;	/* told, or to be told to the next helper */
	struct list_head surfaces_dying;
	struct delayed_work surfaces_work;
	u64 surface_frees;		/* K_SURFACE_FREE records written: free_seq */
	u64 surface_free_done;		/* last free_done seen by vector 2 */
	u64 surfaces_made;
	u64 surfaces_freed;
	u64 surfaces_now;		/* with those that wait for their answer */
	u64 surface_bytes;

	/* A round of tries failed at alloc_full_at (kosm_alloc_pages). */
	bool alloc_full;
	unsigned long alloc_full_at;
};

/* Memory in runs of pages, and the table that tells the helper of them. */
struct kosm_pieces {
	struct kosm_region_piece *table;	/* count entries, the kernel's alone */
	struct page *table_pages;
	unsigned int table_order;
	u32 count;				/* 0: none */
};

struct pvg_kosm_region {
	struct kref ref;		/* the table, mappings, the helper */
	struct pvg_kosm_ctx *ctx;	/* holds a reference on ctx */
	struct drm_gem_object *obj;	/* a buffer's region: the buffer, held */
	struct page *pages;		/* GUEST */
	dma_addr_t dma;
	struct kosm_pieces pieces;	/* PAGES */
	u32 hostmem_chunk;		/* WINDOW: starting 2 MiB chunk */
	u32 hostmem_chunks;		/* WINDOW: count of 2 MiB chunks (0 = not hostmem) */
	u64 size;
	u32 id;
	u32 serial;
	u32 flags;
	u32 free_seq;			/* this region's K_REGION_FREE free_seq */
	struct kosm_reap reap;
};

/*
 * An exported fence has a lock of its own, not its context's wait_lock: a
 * sync_file may outlive the context, and dma_fence takes the lock after
 * signalling too (status, removing a callback).
 */
struct pvg_kosm_fence {
	struct dma_fence base;
	spinlock_t lock;		/* base's */
	struct list_head link;		/* among ctx->fences, under wait_lock */
	u32 ctx_index;
	u32 open_serial;
	u32 epoch;
	u32 queue;
	unsigned long made;		/* jiffies */
};

struct pvg_kosm_ctx {
	struct kref ref;		/* the file, mappings, regions, the helper */
	struct pvg_kosm *kosm;
	u32 index;
	u32 epoch;			/* the helper's it was opened with */
	struct page *pages;		/* the block, contiguous */
	dma_addr_t dma;
	struct kosm_pieces pieces;	/* or in pieces, hdr then a vmap of them */
	u32 size;
	struct kosm_ctx_header *hdr;
	struct kosm_kernel_ctx *kctx;
	u32 queues, events_count, events_offset;
	u32 open_serial;
	pid_t pid;			/* who opened it, for debugfs */

	struct mutex lock;		/* regions */
	struct pvg_kosm_region *regions[KOSM_REGIONS];
	u32 frees;			/* K_REGION_FREE records written: free_seq */
	bool closed;
	unsigned int reaping;		/* frees and the close the helper still holds */

	wait_queue_head_t wq;
	spinlock_t wait_lock;		/* waiters, fences, ctx_wait, last_* */
	unsigned int waiters[KOSM_WAIT_KINDS];
	u64 last_completed[KOSM_MAX_QUEUES];
	u64 last_events_seq;
	u64 last_values_seq;
	u64 last_consumed;
	u64 last_compl_head;
	u32 last_state;
	struct list_head fences;
	unsigned int fence_count;
	u64 fence_context;
	struct kosm_reap reap;		/* when closed: waits for the helper */
	struct list_head close_link;	/* on kosm->pending_close when K_CTX_CLOSE got -EBUSY */

	/*
	 * Gates: event slots the kernel writes when a sync_file signals. Their
	 * own lock, not wait_lock: a gate opens inside its fence's signalling,
	 * and when that fence is a context's own, wait_lock is held there.
	 */
	spinlock_t gate_lock;		/* gates_used, gate_values, gates */
	DECLARE_BITMAP(gates_used, KOSM_GATES);
	u64 gate_values[KOSM_GATES];
	struct list_head gates;		/* pending */
};

struct pvg_kosm_gate {
	struct kref ref;
	struct dma_fence_cb cb;
	struct dma_fence *fence;
	struct pvg_kosm_ctx *ctx;	/* holds a reference */
	struct list_head link;		/* among ctx->gates while pending */
	struct work_struct put;
	u32 slot;			/* event slot */
	u64 value;
};

static inline void kosm_count(struct pvg_kosm *kosm, atomic64_t *field, s64 n)
{
	atomic64_add(n, field);
}

/*
 * The file's context, for the address space that opened it only: another
 * process with the same file (a child forked without exec) gets none. While
 * a task of that address space calls, the context cannot end under it.
 */
static inline struct pvg_kosm_ctx *kosm_file_ctx(struct drm_file *file)
{
	struct pvg_file *priv = file->driver_priv;

	if (!current->mm || READ_ONCE(priv->kosm_mm) != current->mm)
		return NULL;
	return READ_ONCE(priv->kosm);
}

/* pvg_kosm.c: the device, the kernel ring and the reaper. */
bool kosm_helper_gone(struct pvg_kosm *kosm);
void kosm_ring_doorbell(struct pvg_kosm *kosm);
int kosm_kring_put_for(struct pvg_kosm *kosm, u32 epoch, const void *record, u32 bytes,
		       u64 *end);
int kosm_kring_put_locked(struct pvg_kosm *kosm, const void *record, u32 bytes);

/* A record of the device's own: for whichever helper is there. */
static inline int kosm_kring_put(struct pvg_kosm *kosm, const void *record, u32 bytes,
				 u64 *end)
{
	return kosm_kring_put_for(kosm, 0, record, bytes, end);
}

/*
 * Whether the context's helper has gone: the helper, or the one the context
 * was opened with while another has taken its place since. Such a context
 * stays what it is, HELPER_GONE, until its program closes it, and nothing of
 * it is told to the helper that is there now.
 */
static inline bool kosm_ctx_gone(struct pvg_kosm_ctx *ctx)
{
	return kosm_helper_gone(ctx->kosm) || ctx->epoch != READ_ONCE(ctx->kosm->helper_epoch);
}
void kosm_reap_add(struct pvg_kosm *kosm, struct kosm_reap *entry);
void kosm_close_retry_add(struct pvg_kosm *kosm, struct pvg_kosm_ctx *ctx);

/* pvg_kosm_hostmem.c: host-memory PCI BAR 2 allocator. */
void pvg_kosm_hostmem_init(struct pvg_kosm *kosm);
void pvg_kosm_hostmem_refresh(struct pvg_kosm *kosm, u32 features);
bool pvg_kosm_hostmem_enabled(struct pvg_kosm *kosm);
int pvg_kosm_hostmem_alloc(struct pvg_kosm *kosm, u64 size,
			   u32 *chunk_out, u32 *chunks_out);
void pvg_kosm_hostmem_free(struct pvg_kosm *kosm, u32 chunk, u32 chunks,
			   bool discard);
int pvg_kosm_hostmem_mmap(struct pvg_kosm *kosm,
			  const struct pvg_kosm_region *region,
			  struct vm_area_struct *vma,
			  unsigned long bytes);

/* pvg_kosm_display.c: the display over the kernel ring. */
void pvg_kosm_display_init(struct pvg_kosm *kosm);
void pvg_kosm_display_exit(struct pvg_kosm *kosm);
void pvg_kosm_display_irq(struct pvg_kosm *kosm);
void pvg_kosm_display_reset(struct pvg_kosm *kosm);
void pvg_kosm_display_again(struct pvg_kosm *kosm);
void pvg_kosm_display_debug(struct seq_file *m, struct pvg_kosm *kosm);

/* pvg_kosm_surface.c: surfaces the helper keeps. */
void pvg_kosm_surfaces_init(struct pvg_kosm *kosm);
void pvg_kosm_surfaces_exit(struct pvg_kosm *kosm);
void pvg_kosm_surfaces_irq(struct pvg_kosm *kosm);
int pvg_kosm_surfaces_again(struct pvg_kosm *kosm);
void pvg_kosm_surface_show_again(struct pvg_device *pvg);

void pvg_kosm_surfaces_debug(struct seq_file *m, struct pvg_kosm *kosm);

/* pvg_kosm_scanout.c: how a picture gets to the device. */
void pvg_kosm_scanout_again(struct pvg_device *pvg);

/* pvg_kosm_file.c: the lifetimes of contexts and regions. */
void kosm_ctx_free(struct kref *ref);
void kosm_region_free(struct kref *ref);

/* pvg_kosm_pieces.c: a region's memory in runs of pages. */
unsigned int kosm_pieces_wanted(struct pvg_kosm *kosm);
int kosm_pieces_alloc(u64 size, struct kosm_pieces *out);
void kosm_pieces_free(struct kosm_pieces *pieces);
int kosm_pieces_mmap(const struct kosm_pieces *pieces, struct vm_area_struct *vma,
		     unsigned long bytes, pgprot_t prot);
void *kosm_pieces_vmap(const struct kosm_pieces *pieces, u64 size);

/* pvg_kosm_wait.c: who waits, fences and gates. */
void kosm_ctx_wait_bits(struct pvg_kosm_ctx *ctx);
void kosm_ctx_signal_locked(struct pvg_kosm_ctx *ctx, int error);
bool kosm_ctx_wake(struct pvg_kosm_ctx *ctx, int error, bool force);
void kosm_ctx_drop_gates(struct pvg_kosm_ctx *ctx);

#endif /* PVG_KOSM_H */
