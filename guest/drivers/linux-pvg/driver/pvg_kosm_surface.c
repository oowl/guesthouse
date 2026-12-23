// SPDX-License-Identifier: GPL-2.0
/*
 * Surfaces the Mac's helper keeps (PROTOCOL.md section 7, protocol 1.9): a
 * surface is told to the helper as a record in Kosmodrom's kernel ring, with
 * a table of its pages. The helper shows the pages to Metal as one range and
 * lays its textures over that.
 *
 * The surface's id is the driver's own, 1 to KOSM_SURFACES_MOST - 1, and
 * with KOSM_SURFACE_OWN set it stands in struct pvg_surface's id: a SURFACE
 * region's record and K_SHOW carry it.
 *
 * A surface given up is told with K_SURFACE_FREE, and its pages, its table
 * and its id are kept until the helper has answered that record (free_done
 * in the line after the kernel block's contexts, with vector 2): the GPU may
 * read the pages until then. Every region over the surface was freed and
 * answered before, as a region holds its buffer. With the helper gone
 * nothing waits.
 *
 * A helper that takes the place of one that has gone knows no surface: each
 * that lives is told to it again, under its id (pvg_kosm_surfaces_again),
 * and one made while there is no helper is told then for the first time.
 *
 * What the kernel reads of what the helper writes: free_done, compared with
 * its own count only.
 */

#include <linux/bitmap.h>
#include <linux/delay.h>
#include <linux/io.h>
#include <linux/list.h>
#include <linux/mm.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/seq_file.h>
#include <linux/workqueue.h>

#include "pvg_kosm.h"

static bool kosm_fp16 = true;
module_param(kosm_fp16, bool, 0444);
MODULE_PARM_DESC(kosm_fp16,
		 "Offer FP16 framebuffers (DRM_FORMAT_[AX]BGR16161616F, linear scRGB) where the helper shows RGBA16Float surfaces (protocol 1.11, KOSM_FEATURE_SURFACE_FP16; default on, read at probe)");

/* How often the work looks for the helper's answers, beside vector 2. */
#define KOSM_SURFACE_REAP_MS	20

static struct kosm_kernel_surfaces *kosm_surfaces_line(struct pvg_kosm *kosm)
{
	return (void *)kosm->kb + KOSM_KERNEL_SURFACES_OFFSET;
}

/*
 * Whether the helper keeps surfaces. One made while the helper is gone is
 * told to the next.
 */
bool pvg_kosm_surfaces(struct pvg_device *pvg)
{
	struct pvg_kosm *kosm = pvg->kosm;

	return kosm && kosm->surfaces;
}

/* The row alignment of an RGBA16Float surface, or 0 where the helper shows none. */
u32 pvg_kosm_fp16_pitch_align(struct pvg_device *pvg)
{
	struct pvg_kosm *kosm = pvg->kosm;

	return kosm && kosm->surfaces ? kosm->fp16_align : 0;
}

/* The record that tells the helper of a surface with its id and its table. */
static struct kosm_k_surface_new kosm_surface_record(const struct pvg_surface *surface, u32 id)
{
	return (struct kosm_k_surface_new){
		.hdr = KOSM_HDR(KOSM_OP_K_SURFACE_NEW, KOSM_WORDS(struct kosm_k_surface_new), 0),
		.surface = id,
		.width = surface->width,
		.height = surface->height,
		.pitch = surface->pitch,
		.format = surface->format,
		.size = surface->bytes,
		.pieces = surface->table_count,
		.table = kosm_u64_make(page_to_phys(surface->table_pages)),
	};
}

/*
 * The table that names the surface's pages of 16 KiB in runs: pages that lie
 * one behind the other are one piece. Made once and kept with the surface.
 * Under surfaces_lock.
 */
static int kosm_surface_table(struct pvg_surface *surface)
{
	unsigned int device_pages = surface->bytes >> PVG_PAGE_SHIFT;
	struct kosm_region_piece *table;
	phys_addr_t phys, next = 0;
	unsigned int i, count = 0;
	struct page *pages;
	size_t bytes;

	if (surface->table_pages)
		return 0;
	/* As many entries as there could be runs: the table is the kernel's
	 * own contiguous memory, which the helper reads once. */
	bytes = ALIGN((size_t)device_pages * sizeof(*table), PVG_PAGE_SIZE);
	pages = pvg_alloc_pages(bytes);
	if (!pages)
		return -ENOMEM;
	table = page_address(pages);
	for (i = 0; i < device_pages; i++) {
		phys = page_to_phys(surface->pages[i * PVG_PAGE_PAGES]);
		if (count && phys == next) {
			table[count - 1].pages++;
		} else {
			table[count].gpa = kosm_u64_make(phys);
			table[count].pages = 1;
			table[count].pad = 0;
			count++;
		}
		next = phys + PVG_PAGE_SIZE;
	}
	surface->table_pages = pages;
	surface->table_bytes = bytes;
	surface->table_count = count;
	return 0;
}

/*
 * The surface's pages for a PAGES region (kosm_surface_region()), of a
 * surface the helper was not told of: one it knows as a picture may have its
 * content in memory of the helper's own by now.
 */
int pvg_kosm_surface_pieces(struct pvg_device *pvg, struct pvg_surface *surface)
{
	struct pvg_kosm *kosm = pvg->kosm;
	int ret;

	if (!kosm)
		return -ENODEV;
	mutex_lock(&kosm->surfaces_lock);
	ret = surface->id ? -EBUSY : kosm_surface_table(surface);
	mutex_unlock(&kosm->surfaces_lock);
	return ret;
}

/* Tells the helper of the surface and gives it its id. */
int pvg_kosm_surface_map(struct pvg_device *pvg, struct pvg_surface *surface)
{
	struct pvg_kosm *kosm = pvg->kosm;
	struct kosm_k_surface_new record;
	int ret = 0;
	u32 id;

	if (!kosm)
		return -ENODEV;
	mutex_lock(&kosm->surfaces_lock);
	if (surface->id)
		goto out;
	id = find_next_zero_bit(kosm->surface_ids, KOSM_SURFACES_MOST, 1);
	if (id >= KOSM_SURFACES_MOST) {
		ret = -ENOSPC;
		goto out;
	}
	ret = kosm_surface_table(surface);
	if (ret)
		goto out;
	record = kosm_surface_record(surface, id);
	ret = kosm_kring_put(kosm, &record, sizeof(record), NULL);
	/* Made while there is no helper: the next one is told of it. */
	if (ret == -ENODEV)
		ret = 0;
	if (ret)
		goto out;
	__set_bit(id, kosm->surface_ids);
	list_add_tail(&surface->link, &kosm->surfaces_live);
	kosm->surfaces_made++;
	kosm->surfaces_now++;
	kosm->surface_bytes += surface->bytes;
	WRITE_ONCE(surface->id, KOSM_SURFACE_OWN | id);
out:
	mutex_unlock(&kosm->surfaces_lock);
	return ret;
}

/* The helper has let go of it, or has gone. Under surfaces_lock. */
static void kosm_surface_end(struct pvg_kosm *kosm, struct pvg_surface *surface)
{
	list_del_init(&surface->link);
	__clear_bit(surface->id & ~KOSM_SURFACE_OWN, kosm->surface_ids);
	kosm->surfaces_now--;
	kosm->surface_bytes -= surface->bytes;
	surface->id = 0;
	pvg_surface_release(surface);
}

/* Sends what could not be sent, in order, and frees what was answered. */
static bool kosm_surfaces_reap(struct pvg_kosm *kosm)
{
	bool gone = kosm_helper_gone(kosm);
	u64 done = READ_ONCE(kosm_surfaces_line(kosm)->free_done);
	struct pvg_surface *surface, *next;

	lockdep_assert_held(&kosm->surfaces_lock);
	list_for_each_entry_safe(surface, next, &kosm->surfaces_dying, link) {
		if (!gone && !surface->kosm_free_seq) {
			struct kosm_k_surface_free record = {
				.hdr = KOSM_HDR(KOSM_OP_K_SURFACE_FREE,
						KOSM_WORDS(struct kosm_k_surface_free), 0),
				.surface = surface->id & ~KOSM_SURFACE_OWN,
				.free_seq = kosm_u64_make(kosm->surface_frees + 1),
			};

			/* No room: this one and those behind it wait their turn. */
			if (kosm_kring_put(kosm, &record, sizeof(record), NULL))
				break;
			surface->kosm_free_seq = ++kosm->surface_frees;
			continue;
		}
		/* An answer beyond what was sent is none. */
		if (gone || (done <= kosm->surface_frees && done >= surface->kosm_free_seq)) {
			kosm_surface_end(kosm, surface);
			kosm->surfaces_freed++;
		}
	}
	return !list_empty(&kosm->surfaces_dying);
}

static void kosm_surfaces_work(struct work_struct *work)
{
	struct pvg_kosm *kosm = container_of(to_delayed_work(work), struct pvg_kosm,
					     surfaces_work);
	bool left;

	mutex_lock(&kosm->surfaces_lock);
	left = kosm_surfaces_reap(kosm);
	mutex_unlock(&kosm->surfaces_lock);
	if (left)
		schedule_delayed_work(&kosm->surfaces_work,
				      msecs_to_jiffies(KOSM_SURFACE_REAP_MS));
}

/*
 * Gives the surface up: the helper is told, and the memory goes back once
 * it has answered. Without Kosmodrom any more (the driver is on its way
 * out) the helper may still read the pages: they are left to it.
 */
void pvg_kosm_surface_destroy(struct pvg_device *pvg, struct pvg_surface *surface)
{
	struct pvg_kosm *kosm = pvg->kosm;

	if (!kosm) {
		dev_warn(&pvg->pdev->dev,
			 "kosm: surface %#x given up after Kosmodrom ended: %zu bytes are left to the helper\n",
			 surface->id, surface->bytes);
		return;
	}
	mutex_lock(&kosm->surfaces_lock);
	surface->kosm_free_seq = 0;
	list_move_tail(&surface->link, &kosm->surfaces_dying);
	kosm_surfaces_reap(kosm);
	mutex_unlock(&kosm->surfaces_lock);
	mod_delayed_work(PVG_SYSTEM_WQ, &kosm->surfaces_work,
			 msecs_to_jiffies(KOSM_SURFACE_REAP_MS));
}

/*
 * Another helper has taken the place of the one that kept the surfaces
 * (kosm_restart, which holds surfaces_lock and the kernel ring): what waited
 * for that one's answer is nobody's any more, and every surface that lives
 * is told to the new one, before any record that could name it.
 */
int pvg_kosm_surfaces_again(struct pvg_kosm *kosm)
{
	struct pvg_surface *surface, *next;
	int ret;

	lockdep_assert_held(&kosm->surfaces_lock);
	list_for_each_entry_safe(surface, next, &kosm->surfaces_dying, link) {
		kosm_surface_end(kosm, surface);
		kosm->surfaces_freed++;
	}
	kosm->surface_frees = 0;
	WRITE_ONCE(kosm->surface_free_done, 0);
	list_for_each_entry(surface, &kosm->surfaces_live, link) {
		struct kosm_k_surface_new record =
			kosm_surface_record(surface, surface->id & ~KOSM_SURFACE_OWN);

		ret = kosm_kring_put_locked(kosm, &record, sizeof(record));
		if (ret)
			return ret;
	}
	return 0;
}

/* The frame that was shown last, to a helper that has not seen it. The
 * caller holds the scanout's lock, as for every show. */
void pvg_kosm_surface_show_again(struct pvg_device *pvg)
{
	struct pvg_kosm *kosm = pvg->kosm;
	u32 id = READ_ONCE(pvg->kosm_shown);
	struct pvg_surface *surface;

	if (!kosm || !(id & KOSM_SURFACE_OWN))
		return;
	mutex_lock(&kosm->surfaces_lock);
	list_for_each_entry(surface, &kosm->surfaces_live, link) {
		if (surface->id == id) {
			pvg_kosm_display_show(pvg, surface, NULL);
			break;
		}
	}
	mutex_unlock(&kosm->surfaces_lock);
}

/* Vector 2: poke the reaper only when free_done actually advanced. */
void pvg_kosm_surfaces_irq(struct pvg_kosm *kosm)
{
	u64 done;

	if (!kosm->surfaces)
		return;
	done = READ_ONCE(kosm_surfaces_line(kosm)->free_done);
	if (done == READ_ONCE(kosm->surface_free_done))
		return;
	WRITE_ONCE(kosm->surface_free_done, done);
	if (!list_empty(&kosm->surfaces_dying))
		mod_delayed_work(PVG_SYSTEM_WQ, &kosm->surfaces_work, 0);
}

/* At probe, once the helper has said what it can. */
void pvg_kosm_surfaces_init(struct pvg_kosm *kosm)
{
	BUILD_BUG_ON(KOSM_KRING_OFFSET < KOSM_KERNEL_BLOCK_MOST);
	BUILD_BUG_ON(PVG_PAGE_SIZE != KOSM_HOST_PAGE);

	mutex_init(&kosm->surfaces_lock);
	INIT_LIST_HEAD(&kosm->surfaces_live);
	INIT_LIST_HEAD(&kosm->surfaces_dying);
	INIT_DELAYED_WORK(&kosm->surfaces_work, kosm_surfaces_work);
	kosm->surfaces = READ_ONCE(kosm->dev->caps.features) & KOSM_FEATURE_SURFACES;
	kosm->fp16_align = 0;
	if (kosm->surfaces && kosm_fp16 &&
	    (READ_ONCE(kosm->dev->caps.features) & KOSM_FEATURE_SURFACE_FP16)) {
		u8 log2 = READ_ONCE(kosm->dev->caps.linear_align_log2[PVG_SURFACE_RGBA16F]);

		/* The helper checked RGBA16Float rows of 2^log2 bytes; a
		 * number no row could be is no answer. */
		if (log2 <= 17)
			kosm->fp16_align = max_t(u32, BIT(log2), PVG_SURFACE_PITCH_ALIGN);
	}
}

/*
 * At the driver's end, after the display's: what the helper has answered by
 * now is freed, and what it has not is left to it, as the blocks are.
 */
void pvg_kosm_surfaces_exit(struct pvg_kosm *kosm)
{
	unsigned int tries;
	bool left = true;

	for (tries = 0; left && tries < 25; tries++) {
		mutex_lock(&kosm->surfaces_lock);
		left = kosm_surfaces_reap(kosm);
		mutex_unlock(&kosm->surfaces_lock);
		if (left)
			msleep(KOSM_SURFACE_REAP_MS);
	}
	cancel_delayed_work_sync(&kosm->surfaces_work);
	if (left)
		dev_warn(&kosm->pvg->pdev->dev,
			 "kosm: surfaces the helper has not let go of are left to it\n");
}

/* debugfs' line (the file kosm). */
void pvg_kosm_surfaces_debug(struct seq_file *m, struct pvg_kosm *kosm)
{
	unsigned int dying;

	mutex_lock(&kosm->surfaces_lock);
	dying = list_count_nodes(&kosm->surfaces_dying);
	seq_printf(m, "kosm: surfaces of the helper's keeping: %s (fp16 rows %u), %llu now in %llu bytes, %llu made, %llu freed, %u given up and waiting, frees sent %llu answered to %llu\n",
		   kosm->surfaces ? "on" : "off", pvg_kosm_fp16_pitch_align(kosm->pvg),
		   kosm->surfaces_now, kosm->surface_bytes, kosm->surfaces_made,
		   kosm->surfaces_freed, dying, kosm->surface_frees,
		   kosm->surfaces ? READ_ONCE(kosm_surfaces_line(kosm)->free_done) : 0);
	mutex_unlock(&kosm->surfaces_lock);
}
