// SPDX-License-Identifier: GPL-2.0
/*
 * What an open file has, and the driver's ioctls in the order of
 * ../uapi/pvg_drm.h and ../uapi/kosm_drm.h: the driver's own, here, and
 * Kosmodrom's (pvg_kosm*.c).
 */

#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/string.h>

#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_gem.h>
#include <drm/drm_ioctl.h>
#include <drm/drm_vma_manager.h>

#include "pvg.h"

int pvg_file_open(struct drm_device *drm, struct drm_file *file)
{
	struct pvg_file *priv;

	priv = kzalloc(sizeof(*priv), GFP_KERNEL);
	if (!priv)
		return -ENOMEM;
	mutex_init(&priv->lock);
	file->driver_priv = priv;
	return 0;
}

void pvg_file_postclose(struct drm_device *drm, struct drm_file *file)
{
	struct pvg_file *priv = file->driver_priv;

	pvg_kosm_file_close(file);
	mutex_destroy(&priv->lock);
	kfree(priv);
	file->driver_priv = NULL;
}

static int pvg_get_param_ioctl(struct drm_device *drm, void *data,
			       struct drm_file *file)
{
	struct pvg_device *pvg = to_pvg(drm);
	struct drm_pvg_get_param *args = data;

	if (args->pad)
		return -EINVAL;
	switch (args->param) {
	case PVG_PARAM_UAPI_VERSION:
		args->value = PVG_UAPI_VERSION;
		break;
	case PVG_PARAM_FEATURES:
		args->value = PVG_FEATURE_BO_INFO | PVG_FEATURE_PITCH_ALIGN |
			      PVG_FEATURE_BO_MEMORY;
		if (READ_ONCE(pvg->firmware))
			args->value |= PVG_FEATURE_FIRMWARE_SCREEN;
		break;
	case PVG_PARAM_PITCH_ALIGN:
		args->value = PVG_SURFACE_PITCH_ALIGN;
		break;
	default:
		return -EINVAL;
	}
	return 0;
}

/* A surface for a program: a buffer the display can show as it is. */
static int pvg_bo_create_ioctl(struct drm_device *drm, void *data,
			       struct drm_file *file)
{
	struct drm_pvg_bo_create *args = data;

	if (args->pad || args->flags != PVG_BO_SURFACE)
		return -EINVAL;
	args->address = 0;
	return pvg_gem_surface_create(file, drm, args->width, args->height,
				      PVG_SURFACE_BGRA8, &args->handle, &args->pitch,
				      &args->size, &args->offset);
}

/*
 * What a handle of the file is, for a program that took it in through
 * PRIME. It tells the helper nothing.
 */
static int pvg_bo_info_ioctl(struct drm_device *drm, void *data,
			     struct drm_file *file)
{
	struct drm_pvg_bo_info *args = data;
	struct drm_gem_object *obj;
	struct pvg_surface *surface;
	u32 handle = args->handle;
	int ret = 0;

	if (args->pad)
		return -EINVAL;
	obj = drm_gem_object_lookup(file, handle);
	if (!obj)
		return -ENOENT;
	memset(args, 0, sizeof(*args));
	args->handle = handle;
	args->size = obj->size;

	surface = pvg_gem_surface(obj);
	if (!surface) {
		/*
		 * A dma-buf of another device, or a dumb buffer of ordinary
		 * pages: memory the display copies from.
		 */
		args->flags = PVG_BO_INFO_OTHER_DEVICE;
		goto out;
	}
	args->flags = PVG_BO_SURFACE;
	args->width = surface->width;
	args->height = surface->height;
	args->pitch = surface->pitch;
	ret = drm_gem_create_mmap_offset(obj);
	if (!ret)
		args->offset = drm_vma_node_offset_addr(&obj->vma_node);
out:
	drm_gem_object_put(obj);
	return ret;
}

const struct drm_ioctl_desc pvg_ioctls[PVG_IOCTL_COUNT] = {
	DRM_IOCTL_DEF_DRV(PVG_GET_PARAM, pvg_get_param_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BO_CREATE, pvg_bo_create_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BO_INFO, pvg_bo_info_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_OPEN, pvg_kosm_open_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_REGION, pvg_kosm_region_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_REGION_FREE, pvg_kosm_region_free_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_WAIT, pvg_kosm_wait_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_FENCE, pvg_kosm_fence_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_GATE, pvg_kosm_gate_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_KOSM_FENCE_INFO, pvg_kosm_fence_info_ioctl, DRM_RENDER_ALLOW),
};
