/* SPDX-License-Identifier: MIT */
/*
 * What a program asks of the pvg driver, the guest driver for the Mac host's
 * graphics device, through its DRM file: what the driver has, surfaces for
 * the display, and what a handle is. The calls that reach the Mac's GPU are
 * Kosmodrom's, in kosm_drm.h.
 *
 * Version 4. The calls' numbers and structures are those of the versions
 * before it; numbers 0x02 to 0x08 are not used.
 */
#ifndef _PVG_DRM_H_
#define _PVG_DRM_H_

#include "drm.h"

#if defined(__cplusplus)
extern "C" {
#endif

#define DRM_PVG_GET_PARAM		0x00
#define DRM_PVG_BO_CREATE		0x01
#define DRM_PVG_BO_INFO			0x09

/* The version of this interface that this file describes. */
#define PVG_UAPI_VERSION		4

/* The Mac counts memory in pages of this size, whatever the guest's is. */
#define PVG_DEVICE_PAGE_SIZE		0x4000

/* For struct drm_pvg_get_param. */
#define PVG_PARAM_UAPI_VERSION		0
/* What the driver has, as the bits PVG_FEATURE_*. */
#define PVG_PARAM_FEATURES		9
/* A surface's rows are width * 4 rounded up to this many bytes, 16. */
#define PVG_PARAM_PITCH_ALIGN		12

/* For PVG_PARAM_FEATURES. */
/* BO_INFO is there. */
#define PVG_FEATURE_BO_INFO		(1 << 5)
/* A surface's pitch is width * 4 rounded up to PVG_PARAM_PITCH_ALIGN bytes. */
#define PVG_FEATURE_PITCH_ALIGN		(1 << 7)
/*
 * The driver took the screen from the firmware when it started: it removed a
 * firmware framebuffer over the device (simpledrm's) and turned the device's
 * early framebuffer off.
 */
#define PVG_FEATURE_FIRMWARE_SCREEN	(1 << 8)
/*
 * DRM_PVG_BYPASS_REGION takes a surface's handle with KOSM_REGION_GUEST too:
 * the buffer's pages as plain memory (kosm_drm.h).
 */
#define PVG_FEATURE_BO_MEMORY		(1 << 9)

struct drm_pvg_get_param {
	__u32 param;
	__u32 pad;
	__u64 value;	/* out */
};

/*
 * A surface is a picture of width by height, four bytes a pixel as blue,
 * green, red, alpha, top row first, rows pitch bytes apart (width * 4 rounded
 * up to PVG_PARAM_PITCH_ALIGN), that the display can show and that a SURFACE
 * region of Kosmodrom's can be laid over (kosm_drm.h). Its memory is zeroed
 * and pinned, in the Mac's pages. It is a GEM object: the handle is closed
 * with DRM_IOCTL_GEM_CLOSE, and the memory is mapped with mmap() on the DRM
 * file at the offset that comes back.
 *
 * A dumb buffer of 32 bits a pixel is the same thing. Where the Mac's helper
 * shows RGBA16Float (Kosmodrom's protocol 1.11), a dumb buffer of 64 bits a
 * pixel is a surface of four half floats a pixel, red first, linear scRGB
 * (DRM_FORMAT_[AX]BGR16161616F); BO_CREATE makes none of those.
 *
 * flags has to be PVG_BO_SURFACE.
 */
#define PVG_BO_SURFACE			(1 << 0)

struct drm_pvg_bo_create {
	__u64 size;	/* out: bytes got */
	__u32 flags;
	__u32 width;	/* in */
	__u32 height;	/* in */
	__u32 handle;	/* out */
	__u32 pitch;	/* out: bytes from one row to the next */
	__u32 pad;
	__u64 address;	/* out: 0 */
	__u64 offset;	/* out: what to hand mmap() as its offset */
};

/*
 * What a handle of this file is: for a program that took it in through PRIME
 * and has to know what it got. flags comes back as PVG_BO_SURFACE for a
 * surface, with width, height and pitch, and offset as what to hand mmap()
 * on the DRM file; as PVG_BO_INFO_OTHER_DEVICE for a dma-buf of another
 * device or a dumb buffer that is no surface, which can only be a
 * framebuffer.
 */
#define PVG_BO_INFO_OTHER_DEVICE	(1 << 31)

struct drm_pvg_bo_info {
	__u32 handle;	/* in */
	__u32 flags;	/* out */
	__u32 width;	/* out, for a surface */
	__u32 height;	/* out, for a surface */
	__u32 pitch;	/* out, for a surface */
	__u32 pad;
	__u64 size;	/* out: bytes */
	__u64 offset;	/* out, for a surface: what to hand mmap() as its offset */
	__u64 address;	/* out: 0 */
};

#define DRM_IOCTL_PVG_GET_PARAM \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_GET_PARAM, struct drm_pvg_get_param)
#define DRM_IOCTL_PVG_BO_CREATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_BO_CREATE, struct drm_pvg_bo_create)
#define DRM_IOCTL_PVG_BO_INFO \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_PVG_BO_INFO, struct drm_pvg_bo_info)

#if defined(__cplusplus)
}
#endif

#endif
