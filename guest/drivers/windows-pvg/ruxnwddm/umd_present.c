// SPDX-License-Identifier: MIT
//
// Presents of ruxnumd.dll: the device's kernel context, which presents are
// submitted on, and the DXGI entries. A present hands the presented
// resource's kernel allocation to the runtime's PresentCb, which reaches
// the kernel driver as a present and, for a flip, as SetVidPnSourceAddress
// (flip.c). Rotating resource identities swaps the kernel allocations
// behind a swap chain's buffers, as a flip-model swap chain needs.
//
// A drawing device (umd_inner.h) first waits until the inner device has
// done all the work handed to it, so that what is shown is finished: the
// kernel driver shows a presented surface as it is, with no copy, so an
// unfinished frame would be shown unfinished.
//
// The DXGI tiers and the kernel context's creation follow Triton's
// tritonDxgi.c (MIT, Copyright Turing Software LLC); the code is ours.

#include "umd_inner.h"
#include "umd_compose.h"
#include "umd_monitor.h"

static UMD_DEVICE *device_of(DXGI_DDI_HDEVICE h)
{
	return (UMD_DEVICE *)h;
}

void umd_sync_read(UMD_DEVICE *dev, ULONG64 token)
{
	UINT i;

	if (!dev || !token)
		return;
	umd_lock(dev);
	for (i = 0; i < dev->sync_read_count; i++) {
		if (dev->sync_reads[i] == token) {
			umd_unlock(dev);
			return;
		}
	}
	if (dev->sync_read_count >= UMD_SURFSYNC_FRAME_MAX) {
		umd_unlock(dev);
		return;
	}
	umd_unlock(dev);
	umd_surfsync_read_begin(token);
	umd_lock(dev);
	for (i = 0; i < dev->sync_read_count; i++) {
		if (dev->sync_reads[i] == token) {
			umd_unlock(dev);
			umd_surfsync_read_end(token);
			return;
		}
	}
	if (dev->sync_read_count < UMD_SURFSYNC_FRAME_MAX) {
		dev->sync_reads[dev->sync_read_count++] = token;
		umd_unlock(dev);
	} else {
		umd_unlock(dev);
		umd_surfsync_read_end(token);
	}
}

void umd_sync_write(UMD_DEVICE *dev, ULONG64 token)
{
	UINT i;

	if (!dev || !token)
		return;
	umd_lock(dev);
	for (i = 0; i < dev->sync_write_count; i++) {
		if (dev->sync_writes[i] == token) {
			umd_unlock(dev);
			return;
		}
	}
	if (dev->sync_write_count >= UMD_SURFSYNC_FRAME_MAX) {
		umd_unlock(dev);
		return;
	}
	umd_unlock(dev);
	umd_surfsync_write_begin(token);
	umd_lock(dev);
	for (i = 0; i < dev->sync_write_count; i++) {
		if (dev->sync_writes[i] == token) {
			umd_unlock(dev);
			umd_surfsync_write_end(token);
			return;
		}
	}
	if (dev->sync_write_count < UMD_SURFSYNC_FRAME_MAX) {
		dev->sync_writes[dev->sync_write_count++] = token;
		umd_unlock(dev);
	} else {
		umd_unlock(dev);
		umd_surfsync_write_end(token);
	}
}

void umd_sync_rebind_opened(UMD_DEVICE *dev)
{
	ULONG64 toks[16];
	UINT n = 0, i;

	if (!dev)
		return;
	umd_lock(dev);
	for (i = 0; i < 16; i++)
		if (dev->bound_opened_ps[i])
			toks[n++] = dev->bound_opened_ps[i];
	umd_unlock(dev);
	for (i = 0; i < n; i++)
		umd_sync_read(dev, toks[i]);
}

void umd_sync_release_all(UMD_DEVICE *dev)
{
	ULONG64 reads[UMD_SURFSYNC_FRAME_MAX], writes[UMD_SURFSYNC_FRAME_MAX];
	UINT rn = 0, wn = 0, i;

	if (!dev)
		return;
	umd_lock(dev);
	rn = dev->sync_read_count;
	wn = dev->sync_write_count;
	if (rn)
		umd_copy(reads, dev->sync_reads, rn * sizeof(reads[0]));
	if (wn)
		umd_copy(writes, dev->sync_writes, wn * sizeof(writes[0]));
	dev->sync_read_count = 0;
	dev->sync_write_count = 0;
	umd_unlock(dev);
	for (i = 0; i < rn; i++)
		umd_surfsync_read_end(reads[i]);
	for (i = 0; i < wn; i++)
		umd_surfsync_write_end(writes[i]);
}

// Waits until the inner device has finished everything handed to it: an
// event query, ended after it, is done only then. Also at every flush
// (umd_draw.c).
void umd_inner_wait(UMD_DEVICE *dev)
{
	D3D11_QUERY_DESC desc = { D3D11_QUERY_EVENT, 0 };
	ID3D11Query *query;
	BOOL done = FALSE;

	if (umd_async_wait_idle(dev))
		return;
	umd_lock(dev);
	if (SUCCEEDED(ID3D11Device1_CreateQuery(dev->inner, &desc, &query))) {
		ID3D11DeviceContext1_End(dev->context_inner, (ID3D11Asynchronous *)query);
		while (ID3D11DeviceContext1_GetData(dev->context_inner, (ID3D11Asynchronous *)query, &done,
						    sizeof(done), 0) == S_FALSE)
			SwitchToThread();
		ID3D11Query_Release(query);
	} else {
		ID3D11DeviceContext1_Flush(dev->context_inner);
	}
	umd_unlock(dev);
}

// A blt-model present is ordered behind the frame on the CPU, not by a GPU
// wait on the async fence (umd_async.c): the runtime's PresentCb for such a
// present waits for the kernel context to reach it while it holds the device,
// so the completer could never signal the fence it waits behind (run of
// outprobe, 2026-12-12: PresentCb and the completer's signal both stood still).
// Unless the completer signals from a second device (umd_async_blt). A frame
// whose target may be one only the CPU reads (umd_blt_prepare) is waited for
// in any case: the kernel driver copies it during the present, and Windows
// waits in that present until it is done. Ended by force there, a process lost its completer first
// and stayed for good, one thread waiting for a signal nobody was left to
// give (Unigine Heaven, 2026-12-22).
//
// Every present of a swap chain, of either DXGI entry, passes here once:
// the picture is counted for the monitor (umd_monitor.c) when PresentCb
// took it. Blt and Blt1 are not presents (copies and resolves the runtime
// asks for, none or several a frame) and are not counted.
static HRESULT submit_present(UMD_DEVICE *dev, UMD_RESOURCE *src, UMD_RESOURCE *dst, void *dxgi_context, BOOL blt,
			      UINT flip_interval)
{
	struct ruxnwddm_present_info info = { RUXNWDDM_UMD_MAGIC, RUXNWDDM_PRESENT_FILL_CPU };
	DXGIDDICB_PRESENT cb;
	BOOL fill_cpu = FALSE, to_window, wait;
	HRESULT hr;

	if (umd_inner_work_lost(dev))
		return D3DDDIERR_DEVICEREMOVED;

	if (!dev->dxgi || !dev->dxgi->pfnPresentCb)
		return E_FAIL;
	// A blt with no destination given: the kernel's.
	to_window = blt && !dst && !umd_compose_worker();
	wait = to_window && umd_blt_prepare(dev, src, &fill_cpu);
	if (dev->inner) {
		UMD_RESOURCE *shown = (dst && dst->display) ? dst : src;

		if (shown && shown->display && shown->inner_token && shown->surface_token)
			umd_blt_convert_primary(dev, shown);
		if (blt && !dev->presents)
			umd_log("first blt: before inner wait, draws", dev->draws);
		if (wait || (blt && !umd_async_blt(dev)) || !umd_async_order_present(dev)) {
			umd_inner_wait(dev);
			umd_sync_release_all(dev);
		}
	}
	umd_zero(&cb, sizeof(cb));
	cb.hSrcAllocation = src ? src->allocation : 0;
	cb.hDstAllocation = dst ? dst->allocation : 0;
	cb.pDXGIContext = dxgi_context;
	cb.hContext = dev->context;
	if (fill_cpu) {
		cb.PrivateDriverDataSize = sizeof(info);
		cb.pPrivateDriverData = &info;
	}
	if (blt && dev->inner && !dev->presents)
		umd_log("first blt: entering PresentCb, draws", dev->draws);
	ULONG64 source_token = src ? src->surface_token : 0;
	hr = dev->dxgi->pfnPresentCb(dev->runtime.handle, &cb);
	if (blt && dev->inner && !dev->presents)
		umd_log("first blt: PresentCb returned", (UINT)hr);
	if (SUCCEEDED(hr)) {
		const UMD_RESOURCE *sized = src ? src : dst;

		umd_monitor_shown(KOSM_FEED_API_D3D11, sized ? sized->width : 0, sized ? sized->height : 0,
				  flip_interval);
		// After the kernel took the picture: the frame is shown as
		// soon as it is done, and the next one starts on its turn.
		umd_frame_cap_wait(&dev->frame_cap, flip_interval);
	}
	if (hr == S_OK && src && !dst)
		umd_compose_presented(source_token);
	if (hr == S_OK && to_window && dev->inner && src && src->surface_token) {
		umd_blt_presented(dev, src);
		umd_blt_window(dev, src);
	}
	dev->presents++;
	if (dev->stats.id && (dev->presents == 1 || dev->presents % 120 == 0))
		umd11_stats_log(dev, "present");
	// The first present and every sixty-fourth are reported, with the
	// draws counted so far on this device; a failed one is reported as a
	// failure.
	if (FAILED(hr))
		umd_note(dev, UMD_NOTE_FAILED, (unsigned int)hr);
	else if (dev->presents == 1 || (dev->presents & 63) == 0)
		umd_note(dev, UMD_NOTE_PRESENT, dev->draws);
	return hr;
}

// A windowed swap chain of the older (blt) model presents into a
// destination: the compositor's surface for the window, opened in this
// process. The kernel driver copies nothing (driver_full.c), so the copy is
// the device's, a GPU copy on the inner device (run rn41: Tutorial 7 drew
// about 1,200 frames a second into a window that stayed black). Formats are
// logged at the first such present of a device.
static void copy_to_destination(UMD_DEVICE *dev, UMD_RESOURCE *src, UINT src_sub, UMD_RESOURCE *dst, UINT dst_sub)
{
	if (!dev->inner || !src || !dst || !src->inner || !dst->inner || src == dst)
		return;
	if (!dev->blt_presents++)
		umd_log("blt present: source and destination formats", (ULONG64)src->format << 32 | dst->format);
	if (src->opened && src->surface_token)
		umd_sync_read(dev, src->surface_token);
	if (dst->surface_token)
		umd_sync_write(dev, dst->surface_token);
	umd_lock(dev);
	ID3D11DeviceContext1_CopySubresourceRegion(dev->context_inner, dst->inner, dst_sub, 0, 0, 0, src->inner,
						   src_sub, NULL);
	umd_unlock(dev);
}

static HRESULT APIENTRY present(DXGI_DDI_ARG_PRESENT *args)
{
	UMD_DEVICE *dev = device_of(args->hDevice);

	if (!dev->presents)
		umd_log("first present: a destination given", args->hDstResource != 0);
	if (umd_monitor_active(KOSM_FEED_API_D3D11))
		umd_blt_overlay(dev, (UMD_RESOURCE *)args->hSurfaceToPresent, args->SrcSubResourceIndex);
	copy_to_destination(dev, (UMD_RESOURCE *)args->hSurfaceToPresent, args->SrcSubResourceIndex,
			    (UMD_RESOURCE *)args->hDstResource, args->DstSubResourceIndex);
	return submit_present(dev, (UMD_RESOURCE *)args->hSurfaceToPresent, (UMD_RESOURCE *)args->hDstResource,
			      args->pDXGIContext, args->Flags.Blt, args->FlipInterval);
}

// The newer present: several surfaces, of which the first is shown.
static HRESULT APIENTRY present1(DXGI_DDI_ARG_PRESENT1 *args)
{
	UMD_DEVICE *dev = device_of(args->hDevice);
	UMD_RESOURCE *src = NULL;
	UMD_RESOURCE *dst = (UMD_RESOURCE *)args->hDstResource;

	if (!dev->presents) {
		const UMD_RESOURCE *d = dst;

		// Whether there is a destination, and whether it has an inner
		// resource (bit 1) and a surface (bit 2); the flags at bit 8.
		umd_log("first present1: destination, inner, surface; flags",
			(ULONG64)(d != NULL) | (ULONG64)(d && d->inner) << 1 | (ULONG64)(d && d->surface_token) << 2 |
				(ULONG64)args->Flags.Value << 8);
	}
	if (args->SurfacesToPresent && args->phSurfacesToPresent) {
		src = (UMD_RESOURCE *)args->phSurfacesToPresent[0].hSurface;
		if (umd_monitor_active(KOSM_FEED_API_D3D11))
			umd_blt_overlay(dev, src, args->phSurfacesToPresent[0].SubResourceIndex);
		copy_to_destination(dev, src, args->phSurfacesToPresent[0].SubResourceIndex,
				    dst, args->DstSubResourceIndex);
	}
	if ((dev->presents < 3 || (dev->presents + 1) % 120 == 0) && umd_log_on()) {
		UINT token_low = src ? (UINT)src->surface_token : 0;
		UINT flags = args->Flags.Value;
		HRESULT hr = submit_present(dev, src, dst, args->pDXGIContext, args->Flags.Blt, args->FlipInterval);

		umd_log("present1: flags, source token low", (ULONG64)flags << 32 | token_low);
		umd_log("present1: count, callback result", (ULONG64)dev->presents << 32 | (UINT)hr);
		return hr;
	}
	return submit_present(dev, src, dst, args->pDXGIContext, args->Flags.Blt, args->FlipInterval);
}

// Keep the runtime handle and the list of views with their resource.
// Both NV12 planes and any pending readback belong to the backing.
static void copy_identity(UMD_RESOURCE *to, const UMD_RESOURCE *from)
{
	to->allocation = from->allocation;
	to->kernel_resource = from->kernel_resource;
	to->cpu = from->cpu;
	to->inner = from->inner;
	to->inner_uv = from->inner_uv;
	to->readback = from->readback;
	to->display = from->display;
	to->surface_token = from->surface_token;
	to->inner_token = from->inner_token;
	to->blt_goes = from->blt_goes;
	to->blt_count = from->blt_count;
}

// Resource i takes the identity of resource i + 1, the last that of the
// first. Serialize both the backing change and the view update with make().
static HRESULT APIENTRY rotate_identities(DXGI_DDI_ARG_ROTATE_RESOURCE_IDENTITIES *args)
{
	UMD_DEVICE *dev = device_of(args->hDevice);
	UMD_RESOURCE first, *to;
	UINT i;

	if (args->Resources < 2)
		return S_OK;
	to = (UMD_RESOURCE *)args->pResources[0];
	if (dev->inner)
		umd_lock(dev);
	copy_identity(&first, to);
	for (i = 1; i < args->Resources; i++) {
		UMD_RESOURCE *from = (UMD_RESOURCE *)args->pResources[i];

		copy_identity(to, from);
		to = from;
	}
	copy_identity(to, &first);
	for (i = 0; i < args->Resources; i++)
		((UMD_RESOURCE *)args->pResources[i])->rotated = TRUE;
	if (dev->inner) {
		for (i = 0; i < args->Resources; i++) {
			UMD_VIEW *v;

			for (v = ((UMD_RESOURCE *)args->pResources[i])->views; v; v = v->next)
				umd_view_remake(dev, v);
		}
		umd_view_rebind(dev);
		umd_unlock(dev);
	}
	return S_OK;
}

// Hands the new primary to the graphics kernel. Without it the kernel never
// takes the resource's allocation as the source's primary, and every flip
// to it comes back STATUS_GRAPHICS_PRESENT_MODE_CHANGED (runs rn3 to rn5),
// as Triton's notes say of theirs (tritonDxgi.c).
static HRESULT APIENTRY set_display_mode(DXGI_DDI_ARG_SETDISPLAYMODE *args)
{
	UMD_DEVICE *dev = device_of(args->hDevice);
	UMD_RESOURCE *r = (UMD_RESOURCE *)args->hResource;
	D3DDDICB_SETDISPLAYMODE cb;
	HRESULT hr;

	if (!r || !r->allocation || !dev->kt->pfnSetDisplayModeCb)
		return E_INVALIDARG;
	umd_zero(&cb, sizeof(cb));
	cb.hPrimaryAllocation = r->allocation;
	hr = dev->kt->pfnSetDisplayModeCb(dev->runtime.handle, &cb);
	umd_log("SetDisplayMode", (ULONG)hr);
	return hr;
}

// Every allocation of ours is resident for as long as it lives
// (umd_residency.c).
static HRESULT APIENTRY query_residency(DXGI_DDI_ARG_QUERYRESOURCERESIDENCY *args)
{
	UINT i;

	for (i = 0; i < args->Resources; i++)
		args->pStatus[i] = DXGI_DDI_RESIDENCY_FULLY_RESIDENT;
	return S_OK;
}

// No gamma ramp: the identity.
static HRESULT APIENTRY gamma_caps(DXGI_DDI_ARG_GET_GAMMA_CONTROL_CAPS *args)
{
	DXGI_GAMMA_CONTROL_CAPABILITIES *c = args->pGammaCapabilities;

	umd_zero(c, sizeof(*c));
	c->MaxConvertedValue = 1.0f;
	return S_OK;
}

// No overlays: the display has its primary plane alone. MaxPlanes counts
// the primary ("including the DWM's primary", dxgiddi.h), so one plane in
// one group, plain RGB, neither stretched nor shrunk. A zero here (the
// stub's answer until 0.3.67) says the display has no plane at all.
static HRESULT APIENTRY overlay_caps(DXGI_DDI_ARG_GETMULTIPLANEOVERLAYCAPS *args)
{
	args->MultiplaneOverlayCaps.MaxPlanes = 1;
	args->MultiplaneOverlayCaps.NumCapabilityGroups = 1;
	return S_OK;
}

static HRESULT APIENTRY overlay_group_caps(DXGI_DDI_ARG_GETMULTIPLANEOVERLAYGROUPCAPS *args)
{
	DXGI_DDI_MULTIPLANE_OVERLAY_GROUP_CAPS *c = &args->MultiplaneOverlayGroupCaps;

	if (args->GroupIndex != 0)
		return E_INVALIDARG;
	umd_zero(c, sizeof(*c));
	c->NumPlanes = 1;
	c->MaxStretchFactor = 1.0f;
	c->MaxShrinkFactor = 1.0f;
	c->OverlayCaps = DXGI_DDI_MULTIPLANE_OVERLAY_FEATURE_CAPS_RGB;
	return S_OK;
}

static HRESULT APIENTRY overlay_color_space(DXGI_DDI_ARG_CHECKMULTIPLANEOVERLAYCOLORSPACESUPPORT *args)
{
	args->Supported = umd_inner_hdr10() &&
		((args->Format == DXGI_FORMAT_R16G16B16A16_FLOAT &&
		  args->ColorSpace == D3DDDI_COLOR_SPACE_RGB_FULL_G10_NONE_P709) ||
		 (args->Format == DXGI_FORMAT_R10G10B10A2_UNORM &&
		  args->ColorSpace == D3DDDI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020));
	return S_OK;
}

static HRESULT APIENTRY blt(DXGI_DDI_ARG_BLT *args)
{
	RECT dr = { (LONG)args->DstLeft, (LONG)args->DstTop, (LONG)args->DstRight, (LONG)args->DstBottom };

	return umd_blt_resources(device_of(args->hDevice), (UMD_RESOURCE *)args->hSrcResource, args->SrcSubresource,
				 NULL, (UMD_RESOURCE *)args->hDstResource, args->DstSubresource, &dr,
				 args->Flags.Resolve);
}

static HRESULT APIENTRY blt1(DXGI_DDI_ARG_BLT1 *args)
{
	RECT sr = { (LONG)args->SrcLeft, (LONG)args->SrcTop, (LONG)args->SrcRight, (LONG)args->SrcBottom };
	RECT dr = { (LONG)args->DstLeft, (LONG)args->DstTop, (LONG)args->DstRight, (LONG)args->DstBottom };

	return umd_blt_resources(device_of(args->hDevice), (UMD_RESOURCE *)args->hSrcResource, args->SrcSubresource,
				 &sr, (UMD_RESOURCE *)args->hDstResource, args->DstSubresource, &dr,
				 args->Flags.Resolve);
}

// The first entries of every DXGI tier are the same; later tiers only add.
void umd_fill_dxgi(void *table, SIZE_T bytes)
{
	DXGI_DDI_BASE_FUNCTIONS *f = table;

	if (!table)
		return;
	umd_fill_dxgi_stubs(table, bytes);
	f->pfnPresent = present;
	f->pfnRotateResourceIdentities = rotate_identities;
	f->pfnSetDisplayMode = set_display_mode;
	f->pfnQueryResourceResidency = query_residency;
	f->pfnGetGammaCaps = gamma_caps;
	f->pfnBlt = blt;
	if (bytes >= RTL_SIZEOF_THROUGH_FIELD(DXGI1_2_DDI_BASE_FUNCTIONS, pfnBlt1))
		((DXGI1_2_DDI_BASE_FUNCTIONS *)table)->pfnBlt1 = blt1;
	// Present1 came with DXGI 1.3, at the same place in every later tier.
	if (bytes >= RTL_SIZEOF_THROUGH_FIELD(DXGI1_3_DDI_BASE_FUNCTIONS, pfnPresent1))
		((DXGI1_3_DDI_BASE_FUNCTIONS *)table)->pfnPresent1 = present1;
	umd_install_trim(table, bytes, umd_trim_residency);
	if (bytes >= RTL_SIZEOF_THROUGH_FIELD(DXGI1_4_DDI_BASE_FUNCTIONS, pfnCheckMultiplaneOverlayColorSpaceSupport))
		((DXGI1_4_DDI_BASE_FUNCTIONS *)table)->pfnCheckMultiplaneOverlayColorSpaceSupport = overlay_color_space;
	// The overlay entries came with DXGI 1.2 and 1.3, at the same places after.
	if (bytes >= RTL_SIZEOF_THROUGH_FIELD(DXGI1_3_DDI_BASE_FUNCTIONS, pfnGetMultiplaneOverlayGroupCaps)) {
		((DXGI1_3_DDI_BASE_FUNCTIONS *)table)->pfnGetMultiplaneOverlayCaps = overlay_caps;
		((DXGI1_3_DDI_BASE_FUNCTIONS *)table)->pfnGetMultiplaneOverlayGroupCaps = overlay_group_caps;
	}
}

// One kernel context for the device, on the one engine, made the way the
// kernel driver's memory model asks for (virtual addressing).
HRESULT umd_create_kernel_context(UMD_DEVICE *dev)
{
	HRESULT hr;

	if (dev->kt->pfnCreateContextVirtualCb) {
		D3DDDICB_CREATECONTEXTVIRTUAL cb;

		umd_zero(&cb, sizeof(cb));
		cb.NodeOrdinal = 0;
		cb.EngineAffinity = 1;
		hr = dev->kt->pfnCreateContextVirtualCb(dev->runtime.handle, &cb);
		if (SUCCEEDED(hr))
			dev->context = cb.hContext;
	} else {
		D3DDDICB_CREATECONTEXT cb;

		umd_zero(&cb, sizeof(cb));
		cb.NodeOrdinal = 0;
		cb.EngineAffinity = 1;
		hr = dev->kt->pfnCreateContextCb(dev->runtime.handle, &cb);
		if (SUCCEEDED(hr))
			dev->context = cb.hContext;
	}
	return hr;
}
