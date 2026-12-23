// SPDX-License-Identifier: GPL-2.0
/*
 * Kosmodrom, the way to the Mac's GPU (pvg_kosm.c): a file's context
 * and its regions. BYPASS_OPEN gives a file its context block, announced to
 * the helper on the kernel ring; BYPASS_REGION and BYPASS_REGION_FREE make
 * and let go of regions of guest memory (in pieces, pvg_kosm_pieces.c, or
 * for a helper that takes none contiguous, CMA through the DMA interface)
 * or of a pvg surface buffer; mmap gives a process the context
 * block, the regions, the device page and the doorbell page. What the helper
 * still holds after the guest let go waits in pvg_kosm.c's reaper.
 *
 * A context belongs to the address space that opened it, and ends when that
 * ends or the file is closed, whichever comes first. A program that forks
 * without exec (a crash handler cloned from a render thread, say) leaves
 * the file open in the child, and the child may outlive the program: its
 * regions, hundreds of MiB of CMA, would stay until the child ends. The
 * child has none of the mappings (VM_DONTCOPY) and may not use the context
 * (kosm_file_ctx), so ending it with the program takes nothing from anyone.
 */

#include <linux/dma-mapping.h>
#include <linux/io.h>
#include <linux/log2.h>
#include <linux/mm.h>
#include <linux/mmu_notifier.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/vmalloc.h>

#include <drm/drm_drv.h>
#include <drm/drm_gem.h>

#include "pvg_kosm.h"

/* ------------------------------------------------------------------------ */
/* Lifetimes. */

/* A context block's memory: pieces and the kernel's view of them, or contiguous. */
static void kosm_block_free(struct pvg_kosm *kosm, struct pvg_kosm_ctx *ctx)
{
	if (ctx->pieces.count) {
		vunmap(ctx->hdr);
		kosm_pieces_free(&ctx->pieces);
	} else {
		dma_free_pages(&kosm->pvg->pdev->dev, ctx->size, ctx->pages, ctx->dma,
			       DMA_BIDIRECTIONAL);
	}
}

void kosm_ctx_free(struct kref *ref)
{
	struct pvg_kosm_ctx *ctx = container_of(ref, struct pvg_kosm_ctx, ref);
	struct pvg_kosm *kosm = ctx->kosm;

	kosm_block_free(kosm, ctx);
	WRITE_ONCE(kosm->alloc_full, false);
	mutex_lock(&kosm->lock);
	clear_bit(ctx->index, kosm->used);
	mutex_unlock(&kosm->lock);
	kfree(ctx);
}

void kosm_region_free(struct kref *ref)
{
	struct pvg_kosm_region *region = container_of(ref, struct pvg_kosm_region, ref);
	struct pvg_kosm_ctx *ctx = region->ctx;
	struct pvg_kosm *kosm = ctx->kosm;

	if (region->obj) {
		drm_gem_object_put(region->obj);
	} else {
		if (region->hostmem_chunks) {
			pvg_kosm_hostmem_free(kosm, region->hostmem_chunk,
					      region->hostmem_chunks, true);
		} else if (region->pieces.count) {
			kosm_count(kosm, &kosm->counts.piece_bytes, -(s64)region->size);
			kosm_count(kosm, &kosm->counts.pieces, -(s64)region->pieces.count);
			kosm_pieces_free(&region->pieces);
		} else {
			dma_free_pages(&kosm->pvg->pdev->dev, region->size, region->pages,
				       region->dma, DMA_BIDIRECTIONAL);
		}
		WRITE_ONCE(kosm->alloc_full, false);
		kosm_count(kosm, &kosm->counts.region_bytes, -(s64)region->size);
	}
	kosm_count(kosm, &kosm->counts.regions_now, -1);
	kfree(region);
	kref_put(&ctx->ref, kosm_ctx_free);
}

/* ------------------------------------------------------------------------ */
/* Contiguous memory. */

/*
 * Contiguous pages for a region or a context block, from CMA through the DMA
 * interface. CMA refuses now and then for a moment although it has room:
 * every window it tries holds a page that cannot move just then (under
 * writeback, locked, a huge page being split), mostly under memory pressure
 * and while page cache fills CMA. cma_alloc tries each window once and gives
 * up. A driver has no call to make such pages movable (alloc_contig_range
 * drains the per-CPU lists and migrates already, and dropping caches is the
 * administrator's), so the refusal is tried again after a pause, for
 * KOSM_ALLOC_RETRY_MS at most, and not once a fatal signal is pending (the
 * pause is killable; other signals wait the two seconds). When a whole round
 * failed, CMA is most likely full for real: refusals then fail at once until
 * a region or context block is freed or KOSM_ALLOC_FULL_MS passed, so that a
 * program that has run out does not wait at each of its allocations.
 */
static struct page *kosm_alloc_pages(struct pvg_kosm *kosm, size_t size, dma_addr_t *dma)
{
	struct device *dev = &kosm->pvg->pdev->dev;
	unsigned long end = jiffies + msecs_to_jiffies(KOSM_ALLOC_RETRY_MS);
	unsigned int pause = KOSM_ALLOC_PAUSE_MS;
	bool retried = false;
	struct page *pages;

	for (;;) {
		pages = dma_alloc_pages(dev, size, dma, DMA_BIDIRECTIONAL,
					GFP_KERNEL | __GFP_NOWARN);
		if (pages)
			break;
		if (!retried && READ_ONCE(kosm->alloc_full) &&
		    time_before(jiffies, READ_ONCE(kosm->alloc_full_at) +
				msecs_to_jiffies(KOSM_ALLOC_FULL_MS))) {
			kosm_count(kosm, &kosm->counts.alloc_full, 1);
			return NULL;
		}
		if (fatal_signal_pending(current))
			return NULL;
		if (time_after(jiffies + msecs_to_jiffies(pause), end)) {
			WRITE_ONCE(kosm->alloc_full_at, jiffies);
			WRITE_ONCE(kosm->alloc_full, true);
			return NULL;
		}
		if (!retried)
			kosm_count(kosm, &kosm->counts.alloc_retried, 1);
		retried = true;
		schedule_timeout_killable(msecs_to_jiffies(pause));
		pause = min(pause * 2, (unsigned int)KOSM_ALLOC_PAUSE_MOST_MS);
	}
	if (retried)
		kosm_count(kosm, &kosm->counts.alloc_won, 1);
	return pages;
}

/* ------------------------------------------------------------------------ */
/* The owner: the address space that opened the context. */

static int kosm_region_let_go(struct pvg_kosm_ctx *ctx, struct pvg_kosm_region *region);

/*
 * Ends the file's context, from whichever comes first: the file's close or
 * the end of the address space that opened it. Either may find it ended.
 * Returns the device whose context it ended, or NULL.
 */
static struct pvg_kosm *kosm_ctx_end(struct pvg_file *priv)
{
	struct pvg_kosm_ctx *ctx;
	struct pvg_kosm *kosm;
	struct kosm_k_ctx_close record;
	unsigned long flags;
	unsigned int i;

	mutex_lock(&priv->lock);
	ctx = priv->kosm;
	WRITE_ONCE(priv->kosm, NULL);
	mutex_unlock(&priv->lock);
	if (!ctx)
		return NULL;
	kosm = ctx->kosm;
	spin_lock_irqsave(&kosm->ctx_lock, flags);
	kosm->ctx[ctx->index] = NULL;
	spin_unlock_irqrestore(&kosm->ctx_lock, flags);
	kosm_ctx_wake(ctx, -ECANCELED, true);

	/*
	 * Detach remaining regions without flooding the 16 KiB kernel ring with
	 * per-region K_REGION_FREE records: the single K_CTX_CLOSE below causes
	 * the host to release every region before answering closed.
	 */
	mutex_lock(&ctx->lock);
	ctx->closed = true;
	kosm_ctx_drop_gates(ctx);
	for (i = 1; i < KOSM_REGIONS; i++) {
		struct pvg_kosm_region *region = ctx->regions[i];

		if (!region)
			continue;
		ctx->regions[i] = NULL;
		region->free_seq = U32_MAX;
		spin_lock_irqsave(&ctx->wait_lock, flags);
		ctx->reaping++;
		spin_unlock_irqrestore(&ctx->wait_lock, flags);
		kref_get(&region->ref);				/* the helper's */
		kosm_reap_add(kosm, &region->reap);
		kref_put(&region->ref, kosm_region_free);	/* the table's */
	}
	mutex_unlock(&ctx->lock);
	WRITE_ONCE(ctx->hdr->state, KOSM_STATE_CLOSED);
	if (!kosm_ctx_gone(ctx))
		WRITE_ONCE(kosm->kb->ctx_wait[ctx->index], KOSM_WAIT_CLOSE);

	record.hdr = KOSM_HDR(KOSM_OP_K_CTX_CLOSE, KOSM_WORDS(record), ctx->index);
	record.open_serial = ctx->open_serial;
	kref_get(&ctx->ref);				/* the helper's hold */
	/* A helper that has gone holds nothing: the reaper lets go at once. */
	if (!kosm_kring_put_for(kosm, ctx->epoch, &record, sizeof(record), NULL) ||
	    kosm_ctx_gone(ctx)) {
		kosm_reap_add(kosm, &ctx->reap);
	} else {
		dev_warn_ratelimited(&kosm->pvg->pdev->dev,
				     "kosm: context %u close deferred: kernel ring busy\n",
				     ctx->index);
		kosm_close_retry_add(kosm, ctx);
	}
	kref_put(&ctx->ref, kosm_ctx_free);		/* the file's */
	return kosm;
}

#if IS_ENABLED(CONFIG_MMU_NOTIFIER)
/*
 * The owner's address space ends (its last task exited or exec'd), before
 * the file's close where a forked child still has the file. Runs at the
 * start of exit_mmap, without mmap_lock; the mappings go right after. Also
 * runs from kosm_owner_let_go's unregistering (kosm_mn_on false by then),
 * when the file is closed first.
 */
static void kosm_owner_release(struct mmu_notifier *mn, struct mm_struct *mm)
{
	struct pvg_file *priv = container_of(mn, struct pvg_file, kosm_mn);
	bool owner_end = READ_ONCE(priv->kosm_mn_on);
	struct pvg_kosm *kosm = kosm_ctx_end(priv);

	if (kosm && owner_end)
		kosm_count(kosm, &kosm->counts.owner_ends, 1);
}

static const struct mmu_notifier_ops kosm_owner_ops = {
	.release = kosm_owner_release,
};
#endif

/*
 * Makes the calling address space the file's owner, once in the file's
 * life: -EBUSY when it has one. Not under priv->lock: registering takes
 * mmap_lock, and mmap takes priv's context under it.
 */
static int kosm_owner_take(struct pvg_file *priv)
{
	struct mm_struct *mm = current->mm;

	if (!mm)
		return -EINVAL;
	if (cmpxchg(&priv->kosm_mm, NULL, mm))
		return -EBUSY;
	mmgrab(mm);
#if IS_ENABLED(CONFIG_MMU_NOTIFIER)
	priv->kosm_mn.ops = &kosm_owner_ops;
	if (mmu_notifier_register(&priv->kosm_mn, mm))
		pr_warn_ratelimited("pvg: kosm: a context will end with its file only\n");
	else
		priv->kosm_mn_on = true;
#endif
	return 0;
}

/*
 * Lets go of the owner: the notifier (which ends the context now, through
 * its release, if the address space still lives) and the hold on it. Not
 * under priv->lock or a context's lock: unregistering waits for a release
 * that may be running, and that takes them.
 */
static void kosm_owner_let_go(struct pvg_file *priv)
{
	struct mm_struct *mm = priv->kosm_mm;

	if (!mm)
		return;
#if IS_ENABLED(CONFIG_MMU_NOTIFIER)
	if (priv->kosm_mn_on) {
		WRITE_ONCE(priv->kosm_mn_on, false);
		mmu_notifier_unregister(&priv->kosm_mn, mm);
	}
#endif
	WRITE_ONCE(priv->kosm_mm, NULL);
	mmdrop(mm);
}

/* ------------------------------------------------------------------------ */
/* Contexts. */

static struct pvg_kosm *kosm_of(struct drm_device *drm)
{
	struct pvg_kosm *kosm = to_pvg(drm)->kosm;

	return kosm && !kosm_helper_gone(kosm) ? kosm : NULL;
}

int pvg_kosm_open_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_pvg_bypass_open *args = data;
	struct pvg_file *priv = file->driver_priv;
	struct pvg_kosm *kosm = kosm_of(drm);
	struct kosm_k_ctx_open record = {};
	struct pvg_kosm_ctx *ctx;
	struct kosm_ctx_header *hdr;
	u32 off, queues, ring, values, events, compl, minor;
	unsigned long flags;
	int index, ret;

	if (!kosm)
		return -ENODEV;
	if (args->flags)
		return -EINVAL;
	if (args->version >> 16 != KOSM_VERSION_MAJOR)
		return -EPROTO;
	queues = args->queues ?: 1;
	ring = args->ring_size ?: SZ_64K;
	values = args->values_count ?: KOSM_VALUES_DEFAULT;
	events = args->events_count ?: 4096;
	compl = args->compl_count ?: 1024;
	if (queues > KOSM_MAX_QUEUES || !is_power_of_2(ring) || ring < SZ_4K || ring > SZ_4M ||
	    !values || values > SZ_1M || events <= KOSM_GATES || events > SZ_1M ||
	    !is_power_of_2(compl) || compl > SZ_64K)
		return -EINVAL;
	minor = min(args->version & 0xffff, kosm->helper_version & 0xffff);
	minor = min(minor, KOSM_VERSION_MINOR);

	ret = kosm_owner_take(priv);
	if (ret)
		return ret;
	ctx = kzalloc(sizeof(*ctx), GFP_KERNEL);
	if (!ctx) {
		kosm_owner_let_go(priv);
		return -ENOMEM;
	}
	kref_init(&ctx->ref);
	ctx->kosm = kosm;
	mutex_init(&ctx->lock);
	init_waitqueue_head(&ctx->wq);
	spin_lock_init(&ctx->wait_lock);
	INIT_LIST_HEAD(&ctx->fences);
	INIT_LIST_HEAD(&ctx->reap.link);
	INIT_LIST_HEAD(&ctx->close_link);
	ctx->reap.kind = KOSM_REAP_CONTEXT;
	spin_lock_init(&ctx->gate_lock);
	INIT_LIST_HEAD(&ctx->gates);
	ctx->queues = queues;
	ctx->events_count = events;

	/* The block: header, completions, regions, events, values, then the ring. */
	off = sizeof(struct kosm_ctx_header);
	hdr = NULL;
	{
		u32 compl_off = ALIGN(off, KOSM_LINE);
		u32 regions_off = ALIGN(compl_off + compl * (u32)sizeof(struct kosm_completion), KOSM_LINE);
		u32 events_off = ALIGN(regions_off + KOSM_REGIONS * (u32)sizeof(struct kosm_region_slot), KOSM_LINE);
		u32 values_off = ALIGN(events_off + events * 8, KOSM_LINE);
		u32 ring_off = ALIGN(values_off + values * (u32)sizeof(struct kosm_value_slot), KOSM_HOST_PAGE);

		ctx->size = ALIGN(ring_off + ring, KOSM_HOST_PAGE);
		/* In pieces (4 MiB and more in one stretch only CMA has), seen
		 * by the kernel in a row; else contiguous as before. */
		if (kosm_pieces_wanted(kosm) >= 2 && !kosm_pieces_alloc(ctx->size, &ctx->pieces)) {
			hdr = kosm_pieces_vmap(&ctx->pieces, ctx->size);
			if (!hdr)
				kosm_pieces_free(&ctx->pieces);
		}
		if (!ctx->pieces.count) {
			ctx->pages = kosm_alloc_pages(kosm, ctx->size, &ctx->dma);
			if (!ctx->pages) {
				kfree(ctx);
				kosm_owner_let_go(priv);
				return -ENOMEM;
			}
			if (page_to_phys(ctx->pages) & (KOSM_HOST_PAGE - 1)) {
				ret = -ENOMEM;
				goto err_pages;
			}
			hdr = page_address(ctx->pages);
		}
		hdr->ring_offset = ring_off;
		hdr->ring_size = ring;
		hdr->compl_offset = compl_off;
		hdr->compl_count = compl;
		hdr->values_offset = values_off;
		hdr->values_count = values;
		hdr->events_offset = events_off;
		hdr->events_count = events;
		hdr->regions_offset = regions_off;
		hdr->regions_count = KOSM_REGIONS;
		hdr->block_size = ctx->size;
		hdr->queues = queues;
		ctx->events_offset = events_off;
	}
	ctx->hdr = hdr;

	mutex_lock(&priv->lock);
	if (priv->kosm) {
		ret = -EBUSY;
		goto err_unlock;
	}
	mutex_lock(&kosm->lock);
	index = find_first_zero_bit(kosm->used, KOSM_MAX_CONTEXTS);
	if (index >= KOSM_MAX_CONTEXTS) {
		mutex_unlock(&kosm->lock);
		ret = -EMFILE;
		goto err_unlock;
	}
	set_bit(index, kosm->used);
	mutex_unlock(&kosm->lock);
	ctx->index = index;
	ctx->kctx = &kosm->kb->ctx[index];
	ctx->fence_context = dma_fence_context_alloc(KOSM_MAX_QUEUES);
	mutex_lock(&kosm->lock);
	ctx->open_serial = ++kosm->open_serial ?: ++kosm->open_serial;
	mutex_unlock(&kosm->lock);
	hdr->ctx_index = index;
	hdr->version = (KOSM_VERSION_MAJOR << 16) | minor;
	hdr->state = KOSM_STATE_OK;
	/* The line the helper writes for this index starts clean. */
	memset(ctx->kctx, 0, sizeof(*ctx->kctx));
	WRITE_ONCE(kosm->kb->ctx_wait[index], 0);
	smp_store_release(&hdr->magic, KOSM_MAGIC);

	/* Before it is in the table: a helper that goes now takes it along. */
	ctx->epoch = READ_ONCE(kosm->helper_epoch);
	spin_lock_irqsave(&kosm->ctx_lock, flags);
	kosm->ctx[index] = ctx;
	spin_unlock_irqrestore(&kosm->ctx_lock, flags);

	record.hdr = KOSM_HDR(KOSM_OP_K_CTX_OPEN, KOSM_WORDS(record), index);
	record.version = hdr->version;
	if (ctx->pieces.count) {
		record.kind = KOSM_REGION_PAGES;
		record.gpa = kosm_u64_make(page_to_phys(ctx->pieces.table_pages));
		record.pad = ctx->pieces.count;
	} else {
		record.kind = KOSM_REGION_GUEST;
		record.gpa = kosm_u64_make(page_to_phys(ctx->pages));
	}
	record.size = ctx->size;
	ctx->pid = task_tgid_nr(current);
	record.pid = ctx->pid;
	record.open_serial = ctx->open_serial;
	record.queues = queues;
	record.ring_offset = hdr->ring_offset;
	record.ring_size = hdr->ring_size;
	record.compl_offset = hdr->compl_offset;
	record.compl_count = hdr->compl_count;
	record.values_offset = hdr->values_offset;
	record.values_count = hdr->values_count;
	record.events_offset = hdr->events_offset;
	record.events_count = hdr->events_count;
	record.regions_offset = hdr->regions_offset;
	record.regions_count = hdr->regions_count;
	ret = kosm_kring_put_for(kosm, ctx->epoch, &record, sizeof(record), NULL);
	if (ret) {
		spin_lock_irqsave(&kosm->ctx_lock, flags);
		kosm->ctx[index] = NULL;
		spin_unlock_irqrestore(&kosm->ctx_lock, flags);
		mutex_unlock(&priv->lock);
		/* kosm_kring_put_at() fails before writing the ring: safe to unwind. */
		kref_put(&ctx->ref, kosm_ctx_free);
		kosm_owner_let_go(priv);
		return ret;
	}
	priv->kosm = ctx;
	mutex_unlock(&priv->lock);

	args->version = hdr->version;
	args->queues = queues;
	args->ring_size = ring;
	args->values_count = values;
	args->events_count = events;
	args->compl_count = compl;
	args->regions_count = KOSM_REGIONS;
	args->ctx_index = index;
	args->block_size = ctx->size;
	args->block_offset = KOSM_MMAP_CONTEXT;
	args->device_offset = KOSM_MMAP_DEVICE;
	args->device_size = KOSM_HOST_PAGE;
	args->doorbell_offset = KOSM_MMAP_DOORBELL;
	return 0;

err_unlock:
	mutex_unlock(&priv->lock);
err_pages:
	ctx->hdr = hdr;
	kosm_block_free(kosm, ctx);
	kfree(ctx);
	kosm_owner_let_go(priv);
	return ret;
}

/* Writes K_REGION_FREE and hands the helper's hold to the reaper. */
static int kosm_region_let_go(struct pvg_kosm_ctx *ctx, struct pvg_kosm_region *region)
{
	struct kosm_k_region_free record = {
		.hdr = KOSM_HDR(KOSM_OP_K_REGION_FREE, KOSM_WORDS(record), ctx->index),
		.region = region->id,
		.serial = region->serial,
	};
	unsigned long flags;
	int ret;

	lockdep_assert_held(&ctx->lock);
	record.free_seq = ctx->frees + 1;
	ret = kosm_kring_put_for(ctx->kosm, ctx->epoch, &record, sizeof(record), NULL);
	if (ret && !kosm_ctx_gone(ctx)) {
		dev_warn_ratelimited(&ctx->kosm->pvg->pdev->dev,
				     "kosm: region %u of context %u not freed (%d): kernel ring busy\n",
				     region->id, ctx->index, ret);
		return ret;
	}
	ctx->regions[region->id] = NULL;
	region->free_seq = ++ctx->frees;
	spin_lock_irqsave(&ctx->wait_lock, flags);
	ctx->reaping++;
	kosm_ctx_wait_bits(ctx);
	spin_unlock_irqrestore(&ctx->wait_lock, flags);
	kref_get(&region->ref);					/* the helper's */
	kosm_reap_add(ctx->kosm, &region->reap);
	kref_put(&region->ref, kosm_region_free);		/* the table's */
	return 0;
}

/*
 * The file's close (twice: DRM's release, then postclose). The notifier's
 * unregistering ends a context whose owner still lives; one whose owner
 * ended, or that had no notifier, ends here.
 */
void pvg_kosm_file_close(struct drm_file *file)
{
	struct pvg_file *priv = file->driver_priv;

	kosm_owner_let_go(priv);
	kosm_ctx_end(priv);
}

/* ------------------------------------------------------------------------ */
/* Regions. */

/*
 * A region over a pvg surface buffer of this file. SURFACE: the picture, told
 * to the helper now (not at its first show) and announced by its id. GUEST:
 * the buffer's pages as plain memory, a PAGES region to the helper, for what
 * is no BGRA8 picture (a video frame's planes). The region holds the buffer,
 * and with it the mapping or the pages, until the helper has let go of it.
 */
static int kosm_surface_region(struct drm_device *drm, struct pvg_kosm_ctx *ctx,
			      struct drm_pvg_bypass_region *args, struct drm_file *file)
{
	struct pvg_kosm *kosm = ctx->kosm;
	struct kosm_k_region_new record = {};
	struct pvg_kosm_region *region;
	struct pvg_surface *surface;
	const bool memory = args->kind == KOSM_REGION_GUEST;
	struct drm_gem_object *obj;
	int idx, ret;
	u32 id;

	if (args->size || args->pad || (args->flags & ~KOSM_REGION_IMPORTED))
		return -EINVAL;
	/* A helper from before PAGES regions (protocol 1.5) cannot take one. */
	if (memory && (kosm->helper_version & 0xffff) < 5)
		return -EOPNOTSUPP;
	obj = drm_gem_object_lookup(file, args->handle);
	if (!obj)
		return -ENOENT;
	surface = pvg_gem_surface(obj);
	if (!surface) {
		ret = -EINVAL;
		goto err_put;
	}
	if (!drm_dev_enter(drm, &idx)) {
		ret = -ENODEV;
		goto err_put;
	}
	ret = memory ? pvg_kosm_surface_pieces(kosm->pvg, surface) :
		       pvg_surface_map(kosm->pvg, surface);
	drm_dev_exit(idx);
	if (ret)
		goto err_put;

	region = kzalloc(sizeof(*region), GFP_KERNEL);
	if (!region) {
		ret = -ENOMEM;
		goto err_put;
	}
	kref_init(&region->ref);
	INIT_LIST_HEAD(&region->reap.link);
	region->reap.kind = KOSM_REAP_REGION;
	region->obj = obj;
	region->size = surface->bytes;
	region->flags = args->flags;

	mutex_lock(&ctx->lock);
	for (id = 1; id < KOSM_REGIONS && ctx->regions[id]; id++)
		;
	if (ctx->closed || id >= KOSM_REGIONS) {
		mutex_unlock(&ctx->lock);
		kfree(region);
		ret = ctx->closed ? -ENODEV : -ENOSPC;
		goto err_put;
	}
	mutex_lock(&kosm->lock);
	region->serial = ++kosm->serial ?: ++kosm->serial;
	mutex_unlock(&kosm->lock);
	region->id = id;
	region->ctx = ctx;
	kref_get(&ctx->ref);

	record.hdr = KOSM_HDR(KOSM_OP_K_REGION_NEW, KOSM_WORDS(record), ctx->index);
	record.region = id;
	record.serial = region->serial;
	record.flags = region->flags;
	record.size = surface->bytes;
	if (memory) {
		record.kind = KOSM_REGION_PAGES;
		record.where = kosm_u64_make(page_to_phys(surface->table_pages));
		record.mapping_id = surface->table_count;
	} else {
		record.kind = KOSM_REGION_SURFACE;
		record.mapping_id = surface->id;
		record.width = surface->width;
		record.height = surface->height;
		record.pitch = surface->pitch;
		record.format = surface->format;
	}
	ret = kosm_kring_put_for(kosm, ctx->epoch, &record, sizeof(record), NULL);
	if (ret) {
		mutex_unlock(&ctx->lock);
		kfree(region);
		kref_put(&ctx->ref, kosm_ctx_free);
		goto err_put;
	}
	ctx->regions[id] = region;
	mutex_unlock(&ctx->lock);
	kosm_count(kosm, &kosm->counts.regions, 1);
	kosm_count(kosm, &kosm->counts.regions_now, 1);
	args->region = id;
	args->serial = region->serial;
	args->size = surface->bytes;
	args->mmap_offset = 0;
	return 0;

err_put:
	drm_gem_object_put(obj);
	return ret;
}

int pvg_kosm_region_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_pvg_bypass_region *args = data;
	struct pvg_kosm_ctx *ctx = kosm_file_ctx(file);
	struct pvg_kosm *kosm = kosm_of(drm);
	struct kosm_k_region_new record = {};
	struct pvg_kosm_region *region;
	u32 id;
	int ret;

	if (!kosm || !ctx || kosm_ctx_gone(ctx))
		return -ENODEV;
	/* A buffer's region comes with size 0 (the buffer's bytes go out). */
	if (args->kind == KOSM_REGION_SURFACE ||
	    (args->kind == KOSM_REGION_GUEST && args->handle))
		return kosm_surface_region(drm, ctx, args, file);
	if (!args->size || args->size % KOSM_HOST_PAGE || args->size > KOSM_REGION_MOST)
		return -EINVAL;
	if (args->kind != KOSM_REGION_GUEST || args->pad)
		return -EINVAL;
	if (args->flags & ~(KOSM_REGION_WRITE_COMBINED | KOSM_REGION_STREAMS))
		return -EINVAL;

	region = kzalloc(sizeof(*region), GFP_KERNEL);
	if (!region)
		return -ENOMEM;
	kref_init(&region->ref);
	INIT_LIST_HEAD(&region->reap.link);
	region->reap.kind = KOSM_REAP_REGION;
	region->size = args->size;
	region->flags = args->flags;
	/*
	 * Tier 1: >=2 MiB regions from the host-memory PCI BAR 2 window
	 * (KOSM_REGION_WINDOW), keeping guest RAM free.
	 * Tier 2: scattered guest RAM pieces (KOSM_REGION_PAGES).
	 * Tier 3: contiguous guest RAM / CMA (KOSM_REGION_GUEST).
	 */
	if (pvg_kosm_hostmem_enabled(kosm) && region->size >= KOSM_HOSTMEM_CHUNK) {
		if (pvg_kosm_hostmem_alloc(kosm, region->size,
					   &region->hostmem_chunk,
					   &region->hostmem_chunks))
			kosm_count(kosm, &kosm->counts.hostmem_fallbacks, 1);
	}
	if (!region->hostmem_chunks && kosm_pieces_wanted(kosm) &&
	    kosm_pieces_alloc(region->size, &region->pieces))
		kosm_count(kosm, &kosm->counts.piece_fails, 1);
	if (!region->hostmem_chunks && !region->pieces.count)
		region->pages = kosm_alloc_pages(kosm, region->size, &region->dma);
	if (!region->hostmem_chunks && !region->pieces.count &&
	    (!region->pages || (page_to_phys(region->pages) & (KOSM_HOST_PAGE - 1)))) {
		if (region->pages)
			dma_free_pages(&kosm->pvg->pdev->dev, region->size, region->pages,
				       region->dma, DMA_BIDIRECTIONAL);
		kfree(region);
		kosm_count(kosm, &kosm->counts.region_fails, 1);
		return -ENOMEM;
	}

	mutex_lock(&ctx->lock);
	for (id = 1; id < KOSM_REGIONS && ctx->regions[id]; id++)
		;
	if (ctx->closed || id >= KOSM_REGIONS) {
		mutex_unlock(&ctx->lock);
		ret = ctx->closed ? -ENODEV : -ENOSPC;
		goto err;
	}
	mutex_lock(&kosm->lock);
	region->serial = ++kosm->serial ?: ++kosm->serial;
	mutex_unlock(&kosm->lock);
	region->id = id;
	region->ctx = ctx;
	kref_get(&ctx->ref);

	record.hdr = KOSM_HDR(KOSM_OP_K_REGION_NEW, KOSM_WORDS(record), ctx->index);
	record.region = id;
	record.serial = region->serial;
	record.flags = region->flags;
	record.size = region->size;
	if (region->hostmem_chunks) {
		record.kind = KOSM_REGION_WINDOW;
		record.where = kosm_u64_make((u64)region->hostmem_chunk << KOSM_HOSTMEM_SHIFT);
	} else if (region->pieces.count) {
		record.kind = KOSM_REGION_PAGES;
		record.where = kosm_u64_make(page_to_phys(region->pieces.table_pages));
		record.mapping_id = region->pieces.count;
	} else {
		record.kind = KOSM_REGION_GUEST;
		record.where = kosm_u64_make(page_to_phys(region->pages));
	}
	ret = kosm_kring_put_for(kosm, ctx->epoch, &record, sizeof(record), NULL);
	if (ret) {
		mutex_unlock(&ctx->lock);
		kref_put(&ctx->ref, kosm_ctx_free);
		goto err;
	}
	ctx->regions[id] = region;
	mutex_unlock(&ctx->lock);

	kosm_count(kosm, &kosm->counts.regions, 1);
	kosm_count(kosm, &kosm->counts.regions_now, 1);
	kosm_count(kosm, &kosm->counts.region_bytes, region->size);
	if (region->pieces.count) {
		kosm_count(kosm, &kosm->counts.piece_regions, 1);
		kosm_count(kosm, &kosm->counts.piece_bytes, region->size);
		kosm_count(kosm, &kosm->counts.pieces, region->pieces.count);
	}
	args->region = id;
	args->serial = region->serial;
	args->mmap_offset = KOSM_MMAP_REGION(id);
	return 0;

err:
	if (region->hostmem_chunks)
		pvg_kosm_hostmem_free(kosm, region->hostmem_chunk,
				      region->hostmem_chunks, false);
	else if (region->pieces.count)
		kosm_pieces_free(&region->pieces);
	else
		dma_free_pages(&kosm->pvg->pdev->dev, region->size, region->pages, region->dma,
			       DMA_BIDIRECTIONAL);
	kfree(region);
	return ret;
}

int pvg_kosm_region_free_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_pvg_bypass_region_free *args = data;
	struct pvg_kosm_ctx *ctx = kosm_file_ctx(file);
	struct pvg_kosm_region *region;
	int ret;

	if (!ctx)
		return -ENODEV;
	if (!args->region || args->region >= KOSM_REGIONS)
		return -EINVAL;
	mutex_lock(&ctx->lock);
	region = ctx->regions[args->region];
	if (!region || region->serial != args->serial) {
		mutex_unlock(&ctx->lock);
		return -ENOENT;
	}
	ret = kosm_region_let_go(ctx, region);
	mutex_unlock(&ctx->lock);
	return ret;
}

/* ------------------------------------------------------------------------ */
/* mmap. */

static void kosm_ctx_vm_open(struct vm_area_struct *vma)
{
	struct pvg_kosm_ctx *ctx = vma->vm_private_data;

	kref_get(&ctx->ref);
}

static void kosm_ctx_vm_close(struct vm_area_struct *vma)
{
	struct pvg_kosm_ctx *ctx = vma->vm_private_data;

	kref_put(&ctx->ref, kosm_ctx_free);
}

static const struct vm_operations_struct kosm_ctx_vm_ops = {
	.open = kosm_ctx_vm_open,
	.close = kosm_ctx_vm_close,
};

static void kosm_region_vm_open(struct vm_area_struct *vma)
{
	struct pvg_kosm_region *region = vma->vm_private_data;

	kref_get(&region->ref);
}

static void kosm_region_vm_close(struct vm_area_struct *vma)
{
	struct pvg_kosm_region *region = vma->vm_private_data;

	kref_put(&region->ref, kosm_region_free);
}

static const struct vm_operations_struct kosm_region_vm_ops = {
	.open = kosm_region_vm_open,
	.close = kosm_region_vm_close,
};

bool pvg_kosm_owns_mmap(struct vm_area_struct *vma)
{
	return vma->vm_pgoff >= KOSM_MMAP_BASE >> PAGE_SHIFT;
}

int pvg_kosm_mmap(struct file *filp, struct vm_area_struct *vma)
{
	struct drm_file *file = filp->private_data;
	struct pvg_kosm *kosm = to_pvg(file->minor->dev)->kosm;
	struct pvg_kosm_ctx *ctx = kosm_file_ctx(file);
	u64 offset = (u64)vma->vm_pgoff << PAGE_SHIFT;
	unsigned long bytes = vma->vm_end - vma->vm_start;
	int ret;

	if (!kosm)
		return -ENODEV;
	vm_flags_set(vma, VM_DONTEXPAND | VM_DONTDUMP | VM_DONTCOPY);
	if (offset == KOSM_MMAP_DEVICE) {
		if (bytes > KOSM_HOST_PAGE || (vma->vm_flags & VM_WRITE))
			return -EINVAL;
		vm_flags_clear(vma, VM_MAYWRITE);
		return remap_pfn_range(vma, vma->vm_start, page_to_pfn(kosm->dev_pages), bytes,
				       vma->vm_page_prot);
	}
	if (offset == KOSM_MMAP_DOORBELL) {
		if (bytes != PAGE_SIZE)
			return -EINVAL;
		return io_remap_pfn_range(vma, vma->vm_start, kosm->doorbell_phys >> PAGE_SHIFT,
					  PAGE_SIZE, pgprot_noncached(vma->vm_page_prot));
	}
	if (!ctx)
		return -ENODEV;
	if (offset == KOSM_MMAP_CONTEXT) {
		if (bytes > ctx->size)
			return -EINVAL;
		if (ctx->pieces.count)
			ret = kosm_pieces_mmap(&ctx->pieces, vma, bytes, vma->vm_page_prot);
		else
			ret = remap_pfn_range(vma, vma->vm_start, page_to_pfn(ctx->pages), bytes,
					      vma->vm_page_prot);
		if (ret)
			return ret;
		vma->vm_private_data = ctx;
		vma->vm_ops = &kosm_ctx_vm_ops;
		kref_get(&ctx->ref);
		return 0;
	}
	if (!(offset & 0xffffffffULL) && offset >= KOSM_MMAP_REGION(1) &&
	    offset < KOSM_MMAP_REGION(KOSM_REGIONS)) {
		u32 id = (offset - KOSM_MMAP_BASE) >> 32;
		struct pvg_kosm_region *region;
		pgprot_t prot = vma->vm_page_prot;

		mutex_lock(&ctx->lock);
		region = ctx->regions[id];
		if (!region || (!region->pages && !region->pieces.count && !region->hostmem_chunks) ||
		    bytes > region->size) {
			mutex_unlock(&ctx->lock);
			return -EINVAL;
		}
		if (region->hostmem_chunks) {
			ret = pvg_kosm_hostmem_mmap(kosm, region, vma, bytes);
		} else {
			if (region->flags & KOSM_REGION_WRITE_COMBINED)
				prot = pgprot_writecombine(prot);
			if (region->pieces.count)
				ret = kosm_pieces_mmap(&region->pieces, vma, bytes, prot);
			else
				ret = remap_pfn_range(vma, vma->vm_start, page_to_pfn(region->pages),
						      bytes, prot);
		}
		if (!ret) {
			vma->vm_private_data = region;
			vma->vm_ops = &kosm_region_vm_ops;
			kref_get(&region->ref);
		}
		mutex_unlock(&ctx->lock);
		return ret;
	}
	return -EINVAL;
}
