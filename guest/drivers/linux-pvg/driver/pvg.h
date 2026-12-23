/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Guest driver for Kosmodrom's device, the Mac host's graphics device
 * (PCI 1af4:10f1): what the driver's files share. Kosmodrom's own part is
 * pvg_kosm.h.
 */
#ifndef PVG_H
#define PVG_H

#include <linux/align.h>
#include <linux/bits.h>
#include <linux/build_bug.h>
#include <linux/hrtimer.h>
#include <linux/io.h>
#include <linux/ktime.h>
#include <linux/list.h>
#include <linux/mmu_notifier.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/ratelimit.h>
#include <linux/sched.h>
#include <linux/spinlock.h>
#include <linux/timer.h>
#include <linux/types.h>
#include <linux/wait.h>
#include <linux/workqueue.h>

#include <drm/drm_connector.h>
#include <drm/drm_crtc.h>
#include <drm/drm_device.h>
#include <drm/drm_encoder.h>
#include <drm/drm_gem.h>
#include <drm/drm_ioctl.h>
#include <drm/drm_plane.h>

#include "pvg_drm.h"
#include "kosm_drm.h"
#include "pvg_events.h"

/*
 * The Mac's page of 16 KiB, whatever the guest's is: memory the Mac's helper
 * is told of is whole pages of this size (kosm_protocol.h's KOSM_HOST_PAGE).
 * As an unsigned long, since max() and size arithmetic here want that type.
 */
#define PVG_PAGE_SHIFT		14
#define PVG_PAGE_SIZE		(1UL << PVG_PAGE_SHIFT)
/* Such a page as an order of the page allocator, and in the guest's pages. */
#define PVG_PAGE_ORDER		(PVG_PAGE_SHIFT - PAGE_SHIFT)
#define PVG_PAGE_PAGES		(1U << PVG_PAGE_ORDER)
static_assert(PAGE_SHIFT <= PVG_PAGE_SHIFT);

/* The widest and highest surface, and the largest in bytes: the driver's choice. */
#define PVG_MAX_SIDE		8192
#define PVG_SURFACE_MAX_BYTES	(64ULL << 20)
/* The widest and highest picture of the cursor (KOSM_CURSOR_MOST_SIDE). */
#define PVG_CURSOR_MAX_SIDE	256

/*
 * A surface's rows are four bytes a pixel, rounded up to 16 bytes. Metal
 * takes a texture over an IOSurface only with rows a multiple of 16 bytes
 * apart: the helper refuses every command buffer that names one with other
 * rows ("Invalid row byte alignment"), and a present of such a surface ends
 * the host's process. IOSurface rounds rows to 128 on its own on an M5 Mac
 * and takes any multiple of 16 it is given. 16 and not more, so that a width
 * that is a multiple of 4 pixels keeps rows of width * 4, which the Vulkan
 * driver's bridge counts on when it takes in a dma-buf.
 */
#define PVG_SURFACE_PITCH_ALIGN	16u

static inline u32 pvg_surface_pitch(u32 width)
{
	return ALIGN(width * 4, PVG_SURFACE_PITCH_ALIGN);
}

struct dentry;
struct dma_buf;
struct dma_fence;
struct drm_file;
struct drm_gem_object;
struct drm_mode_create_dumb;
struct drm_pending_vblank_event;
struct pvg_device;
struct pvg_surface;

/* How page flips came to their end, for debugfs. */
struct pvg_flip_counts {
	u64 by_irq;	/* the device's word, noticed by the interrupt handler */
	u64 timed_out;	/* no word from the device in time */
	u64 by_timer;	/* left to the vblank timer */
	u64 word_after_tick;	/* paced, the word came after the tick that followed the kick */
	u64 late_kick;		/* paced, kicked just after a tick no flip had used: taken there */
	u64 vrr;	/* with adaptive sync: ended at the device's word */
	u64 vrr_held;	/* the same, but held: faster than the mode */
	u64 vrr_floor;	/* of those, held to one frame time after the last, not to a tick */
};

/* How frames reached the device, for debugfs. */
struct pvg_frame_counts {
	u64 copied;	/* pixels copied into the scanout's own memory */
	u64 direct;	/* a buffer's own memory shown as it is */
	u64 undrawn;	/* of those, with a write to it not yet done */
};

struct pvg_mode {
	u16 width;
	u16 height;
	u16 refresh;	/* in Hz; 0 where the host names none */
};

/*
 * One of the last notable things, for debugfs' events: see pvg_events.h and
 * pvg_events.c. The time is the kernel log's clock.
 */
struct pvg_event {
	u64 seq;
	u64 time;
	pid_t pid;			/* 0 from an interrupt */
	char comm[TASK_COMM_LEN];
	u16 code;
	s64 a, b, c;
};

/* How many events are kept: the last ones, the oldest go. A power of two. */
#define PVG_EVENTS	512

#define PVG_MAX_MODES	32

/* Optional producer GPU commit dependency carried on K_SHOW (KOSM_FEATURE_SHOW_WAIT). */
struct pvg_show_wait {
	u32 ctx_index;
	u32 open_serial;
	u32 epoch;
	u32 queue;
	u64 commit_no;
};

/*
 * How a picture gets to the device (pvg_kosm_scanout.c). The DRM side
 * either copies pixels into memory the scanout hands out, or has it show a
 * buffer's own surface. It calls nothing else.
 */
struct pvg_scanout_ops {
	/* Fills in the modes there are. */
	int (*init)(struct pvg_device *pvg);
	void (*fini)(struct pvg_device *pvg);
	/* Turns the display to a mode. */
	int (*enable)(struct pvg_device *pvg, const struct pvg_mode *mode);
	void (*disable)(struct pvg_device *pvg);
	/*
	 * Sees to it that the scanout's pixels are there for the mode. Called
	 * before pixels are copied.
	 */
	int (*pixels)(struct pvg_device *pvg);
	/*
	 * Has the device show a frame: the surface, or without one what was
	 * copied into the scanout's pixels. It passes the device's word that
	 * the frame is shown on with pvg_kms_frame_kicked() and
	 * pvg_kms_frame_shown().
	 */
	int (*flush)(struct pvg_device *pvg, struct pvg_surface *surface,
		     const struct pvg_show_wait *wait);
};

struct pvg_scanout {
	const struct pvg_scanout_ops *ops;
	void *backend;
	struct mutex modes_lock;	/* the two fields below */
	struct pvg_mode modes[PVG_MAX_MODES];
	unsigned int mode_count;
	/*
	 * Where copied pixels go, or NULL: the picture's first pixel, top
	 * row first, four bytes a pixel as blue, green, red, alpha.
	 */
	void *pixels;
	unsigned int pitch;
	/* The pixels are new memory that holds nothing of the picture yet. */
	bool pixels_fresh;
};

struct pvg_device {
	struct drm_device drm;
	struct drm_plane plane;
	struct drm_plane cursor;
	bool cursor_shown;
	/* The helper has the cursor's picture: a record with one went out. */
	bool cursor_told;
	struct drm_crtc crtc;
	struct drm_encoder encoder;
	struct drm_connector connector;
	struct pvg_scanout scanout;
	bool kms;
	/*
	 * The connector shown as gone for a moment after the host's preferred
	 * mode has changed, see pvg_kms_settled(). Under
	 * scanout.modes_lock: the preferred mode last told, whether the
	 * connector is gone and whether a probe has seen it gone. The work
	 * brings it back.
	 */
	struct pvg_mode preferred;
	bool gone;
	bool gone_seen;
	struct delayed_work back_work;
	struct delayed_work replug_work;
	unsigned long replug_after;
	/* A compositor can disable the CRTC while handling the fallback
	 * disconnect. Its picture stays until the new mode or this timeout. */
	struct mutex blank_lock;
	struct delayed_work blank_work;
	bool replug_hold;
	bool blank_pending;
	/*
	 * The host's mode list as last taken, once it had stayed the same for
	 * a while, see pvg_kms_modes_changed(). Under scanout.modes_lock. The
	 * work takes the list when it has settled.
	 */
	struct pvg_mode settled[PVG_MAX_MODES];
	unsigned int settled_count;
	struct delayed_work settle_work;

	/*
	 * A page flip whose frame the device has not yet said it has shown
	 * (pvg_flip.c). Under drm.event_lock.
	 */
	struct drm_pending_vblank_event *flip_event;
	bool flip_kicked;
	/* The vblank count when the device was told of the flip's frame. */
	u64 flip_kick_seq;
	/* The vblank count the last flip's event went out with (or will, when armed). */
	u64 flip_end_seq;
	struct timer_list flip_timer;
	/*
	 * Adaptive sync (pvg_flip.c): whether the waiting flip ends at the
	 * device's word, the mode's frame time in ns, and when the last such
	 * flip ended or is to end. Under drm.event_lock.
	 */
	bool flip_vrr;
	bool flip_async;
	s64 vrr_period_ns;
	ktime_t vrr_last_end;
	/*
	 * With pvg.vrr_floor=1: a flip whose word came sooner than one frame
	 * time after the last waits for vrr_timer, set to that time, and its
	 * event goes out stamped with it. vrr_holding is under drm.event_lock.
	 */
	struct hrtimer vrr_timer;
	bool vrr_holding;
	/* What this commit's frame is, between the plane's update and the flush. */
	bool frame_dirty;
	struct pvg_surface *frame_surface;
	struct pvg_show_wait frame_wait;
	struct pvg_flip_counts flips;
	struct pvg_frame_counts frames;

	struct pci_dev *pdev;
	unsigned int vectors;		/* MSI vectors granted */
	/* Kosmodrom (pvg_kosm.c): there while the driver has the device. */
	struct pvg_kosm *kosm;
	/*
	 * The id of the surface the display shows, or 0. Here, not in the
	 * scanout's own state, since a surface that is freed takes its id out
	 * (pvg_surface.c), which may be after the scanout ended.
	 */
	u32 kosm_shown;

	/* The last notable things, see pvg_events.c. NULL if there was no memory. */
	spinlock_t events_lock;
	u64 events_seq;			/* how many there were */
	struct pvg_event *events;

	/* The mode last set, for debugfs' info. */
	struct pvg_mode shown;

	/*
	 * The driver took the screen from the firmware at probe (the module's
	 * firmware knob): PVG_FEATURE_FIRMWARE_SCREEN.
	 */
	bool firmware;

	struct dentry *debugfs;
};

static inline struct pvg_device *to_pvg(struct drm_device *drm)
{
	return container_of(drm, struct pvg_device, drm);
}

/* A block of the Mac's pages: zeroed, contiguous, aligned to 16 KiB. */
struct page *pvg_alloc_pages(size_t bytes);
void pvg_free_pages(struct page *pages, size_t bytes);
void pvg_take_over_firmware(struct pvg_device *pvg);

extern const struct drm_driver pvg_drm_driver;
extern const struct pvg_scanout_ops pvg_kosm_scanout_ops;
int pvg_kms_init(struct pvg_device *pvg);
void pvg_kms_exit(struct pvg_device *pvg);
void pvg_kms_frame_kicked(struct pvg_device *pvg);
void pvg_kms_frame_shown(struct pvg_device *pvg);
void pvg_kms_modes_changed(struct pvg_device *pvg);
void pvg_hotplug_init(struct pvg_device *pvg);
void pvg_hotplug_fini(struct pvg_device *pvg);
enum drm_connector_status pvg_hotplug_detect(struct drm_connector *connector, bool force);
bool pvg_hotplug_defer_blank(struct pvg_device *pvg, bool enabled);
int pvg_hotplug_enable(struct pvg_device *pvg, const struct pvg_mode *mode);
void pvg_flip_init(struct pvg_device *pvg);
void pvg_flip_exit(struct pvg_device *pvg);
void pvg_flip_take(struct pvg_device *pvg, struct drm_crtc_state *state);
void pvg_flip_cancel(struct pvg_device *pvg);
int pvg_flip_offer_vrr(struct pvg_device *pvg);
bool pvg_flip_commit_waits(struct pvg_device *pvg, const struct drm_crtc_state *state);

/*
 * A picture in guest memory that the Mac's helper keeps a surface over
 * (pvg_kosm_surface.c): pages of 16 KiB that need not lie together.
 */
struct pvg_surface {
	u32 width;
	u32 height;
	u32 pitch;
	/*
	 * What a pixel is, as the helper is told (MTLPixelFormat): BGRA8Unorm
	 * of four bytes, or with Kosmodrom's KOSM_FEATURE_SURFACE_FP16 (1.11)
	 * RGBA16Float of eight, linear scRGB (DRM's [AX]BGR16161616F).
	 */
	u32 format;
	u8 cpp;
	size_t bytes;		/* a whole number of the Mac's pages */
	unsigned int page_count;	/* of the guest's pages */
	struct page **pages;
	void *vaddr;		/* lazy vmap, when the kernel needs a CPU pointer */
	/*
	 * The id the helper knows it by, with KOSM_SURFACE_OWN (bit 31) set,
	 * or 0 while the helper was not told of it.
	 */
	u32 id;
	/*
	 * The table that names its pages for the helper, and once it is given
	 * up its K_SURFACE_FREE's free_seq (0 while that record waits for
	 * room). link is among the helper's surfaces until then, and then
	 * among those that wait for the helper's answer.
	 */
	struct list_head link;
	struct page *table_pages;
	size_t table_bytes;
	u32 table_count;	/* its entries, for a helper that is told again */
	u64 kosm_free_seq;
};

/* MTLPixelFormat of a surface's pixels: the only two a surface is made in. */
#define PVG_SURFACE_BGRA8	80u
#define PVG_SURFACE_RGBA16F	115u

struct pvg_surface *pvg_surface_create(struct pvg_device *pvg, u32 width,
				       u32 height, u32 format);
void *pvg_surface_vmap(struct pvg_surface *surface);
void pvg_surface_destroy(struct pvg_device *pvg, struct pvg_surface *surface);
void pvg_surface_release(struct pvg_surface *surface);
int pvg_surface_map(struct pvg_device *pvg, struct pvg_surface *surface);

/* Buffers whose memory is a surface. */
int pvg_gem_dumb_create(struct drm_file *file, struct drm_device *drm,
			struct drm_mode_create_dumb *args);
int pvg_gem_surface_create(struct drm_file *file, struct drm_device *drm,
			   u32 width, u32 height, u32 format, u32 *handle,
			   u32 *pitch, u64 *size, u64 *offset);
struct pvg_surface *pvg_gem_surface(struct drm_gem_object *obj);
struct drm_gem_object *pvg_prime_import(struct drm_device *drm,
					struct dma_buf *dma_buf);

/* What an open file has: its Kosmodrom context, once it has opened one. */
struct pvg_file {
	struct mutex lock;		/* the context's making and its end */
	struct pvg_kosm_ctx *kosm;
	/*
	 * The address space that opened the context (held by mmgrab), the only
	 * one that may use it. The context ends with it, not only with the
	 * file: a child forked without exec keeps the file (pvg_kosm_file.c).
	 */
	struct mm_struct *kosm_mm;
#if IS_ENABLED(CONFIG_MMU_NOTIFIER)
	struct mmu_notifier kosm_mn;
	bool kosm_mn_on;
#endif
};

#define PVG_IOCTL_COUNT	(DRM_PVG_KOSM_FENCE_INFO + 1)
extern const struct drm_ioctl_desc pvg_ioctls[PVG_IOCTL_COUNT];
int pvg_file_open(struct drm_device *drm, struct drm_file *file);
void pvg_file_postclose(struct drm_device *drm, struct drm_file *file);

/* Kosmodrom, the way to the Mac's GPU (pvg_kosm*.c). */
struct pvg_kosm;
struct pvg_kosm_ctx;
struct attribute_group;
struct seq_file;
struct vm_area_struct;
int pvg_kosm_probe(struct pvg_device *pvg);
void pvg_kosm_leave(struct pvg_device *pvg);
void pvg_kosm_remove(struct pvg_device *pvg);
void pvg_kosm_file_close(struct drm_file *file);
bool pvg_kosm_owns_mmap(struct vm_area_struct *vma);
int pvg_kosm_mmap(struct file *filp, struct vm_area_struct *vma);
void pvg_kosm_show(struct seq_file *m, struct pvg_device *pvg);
/* The display over Kosmodrom's kernel ring (pvg_kosm_display.c). */
void pvg_kosm_display_attach(struct pvg_device *pvg);
void pvg_kosm_display_detach(struct pvg_device *pvg);
bool pvg_kosm_display_all(struct pvg_device *pvg);
int pvg_kosm_display_show(struct pvg_device *pvg, struct pvg_surface *surface,
			  const struct pvg_show_wait *wait);
bool pvg_kosm_fence_extract(struct pvg_device *pvg, struct dma_fence *fence,
			    struct pvg_show_wait *out);
int pvg_kosm_display_cursor(struct pvg_device *pvg, bool shown, s32 x, s32 y,
			    const void *pixels, unsigned int pitch, u32 width,
			    u32 height, u32 hot_x, u32 hot_y);
/* Surfaces the helper keeps (pvg_kosm_surface.c). */
bool pvg_kosm_surfaces(struct pvg_device *pvg);
u32 pvg_kosm_fp16_pitch_align(struct pvg_device *pvg);
int pvg_kosm_surface_map(struct pvg_device *pvg, struct pvg_surface *surface);
int pvg_kosm_surface_pieces(struct pvg_device *pvg, struct pvg_surface *surface);
void pvg_kosm_surface_destroy(struct pvg_device *pvg, struct pvg_surface *surface);
extern const struct attribute_group *pvg_kosm_groups[];
int pvg_kosm_open_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int pvg_kosm_region_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int pvg_kosm_region_free_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int pvg_kosm_wait_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int pvg_kosm_fence_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int pvg_kosm_gate_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int pvg_kosm_fence_info_ioctl(struct drm_device *drm, void *data, struct drm_file *file);

/*
 * Notes an event, see pvg_events.h: in the ring, and for a fault in the
 * kernel's log with the code before FMT.
 */
void pvg_event(struct pvg_device *pvg, enum pvg_code code, s64 a, s64 b, s64 c);
int pvg_events_init(struct pvg_device *pvg);
void pvg_events_show(struct seq_file *m, struct pvg_device *pvg);

#define pvg_report(pvg, code, a, b, c, fmt, ...)				\
do {										\
	static DEFINE_RATELIMIT_STATE(_pvg_rs, DEFAULT_RATELIMIT_INTERVAL,	\
				      DEFAULT_RATELIMIT_BURST);			\
	struct pvg_device *_pvg = (pvg);					\
	const int _log = pvg_code_log(code);					\
										\
	if (!(_log & PVG_LOG_RL) || __ratelimit(&_pvg_rs)) {			\
		pvg_event(_pvg, (code), (a), (b), (c));				\
		if (_log & PVG_LOG_ERR)						\
			dev_err(&_pvg->pdev->dev, "E%02u %s: " fmt,		\
				(unsigned int)(code), pvg_code_name(code),	\
				##__VA_ARGS__);					\
		else if (_log & PVG_LOG_WARN)					\
			dev_warn(&_pvg->pdev->dev, "E%02u %s: " fmt,		\
				 (unsigned int)(code), pvg_code_name(code),	\
				 ##__VA_ARGS__);				\
	}									\
} while (0)

void pvg_debugfs_init(struct pvg_device *pvg);
void pvg_debugfs_exit(struct pvg_device *pvg);
void pvg_debugfs_register(void);
void pvg_debugfs_unregister(void);

#endif
