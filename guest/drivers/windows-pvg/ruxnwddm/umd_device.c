// SPDX-License-Identifier: MIT
//
// The device side of ruxnumd.dll: CreateDevice and the Direct3D device
// tables. The counting device handles resources, mapping, format checks
// and queries. A drawing device replaces its rendering callbacks below.

#include "umd_inner.h"
#include "umd_monitor.h"

// The size of every private object but resources: they keep nothing yet.
#define PRIVATE_OBJECT_BYTES	64


static UMD_DEVICE *device_of(D3D10DDI_HDEVICE h)
{
	return h.pDrvPrivate;
}

// Even callbacks that ignore every argument must pop the right number of
// bytes on x86. Keep the table assignments checked against the WDK types.
#define SMALL_SIZE(name, desc)						\
	static SIZE_T APIENTRY name(D3D10DDI_HDEVICE h, const desc *args) \
	{								\
		(void)h;						\
		(void)args;						\
		return PRIVATE_OBJECT_BYTES;				\
	}

SMALL_SIZE(srv_size, D3D11DDIARG_CREATESHADERRESOURCEVIEW)
SMALL_SIZE(rtv_size, D3D10DDIARG_CREATERENDERTARGETVIEW)
SMALL_SIZE(uav_size, D3D11DDIARG_CREATEUNORDEREDACCESSVIEW)
SMALL_SIZE(query_size, D3D10DDIARG_CREATEQUERY)
SMALL_SIZE(srv_size_2_0, D3DWDDM2_0DDIARG_CREATESHADERRESOURCEVIEW)
SMALL_SIZE(rtv_size_2_0, D3DWDDM2_0DDIARG_CREATERENDERTARGETVIEW)
SMALL_SIZE(uav_size_2_0, D3DWDDM2_0DDIARG_CREATEUNORDEREDACCESSVIEW)
SMALL_SIZE(query_size_2_0, D3DWDDM2_0DDIARG_CREATEQUERY)
SMALL_SIZE(dsv_size, D3D11DDIARG_CREATEDEPTHSTENCILVIEW)
SMALL_SIZE(layout_size, D3D10DDIARG_CREATEELEMENTLAYOUT)
SMALL_SIZE(blend_size, D3D10_1_DDI_BLEND_DESC)
SMALL_SIZE(blend_size_11_1, D3D11_1_DDI_BLEND_DESC)
SMALL_SIZE(depth_size, D3D10_DDI_DEPTH_STENCIL_DESC)
SMALL_SIZE(raster_size, D3D10_DDI_RASTERIZER_DESC)
SMALL_SIZE(raster_size_11_1, D3D11_1_DDI_RASTERIZER_DESC)
SMALL_SIZE(raster_size_2_0, D3DWDDM2_0DDI_RASTERIZER_DESC)
SMALL_SIZE(sampler_size, D3D10_DDI_SAMPLER_DESC)
SMALL_SIZE(deferred_size, D3D11DDIARG_CALCPRIVATEDEFERREDCONTEXTSIZE)
SMALL_SIZE(command_list_size, D3D11DDIARG_CREATECOMMANDLIST)
#undef SMALL_SIZE

#define SHADER_SIZE(name, desc, signature)				\
	static SIZE_T APIENTRY name(D3D10DDI_HDEVICE h, const desc *args, const signature *io) \
	{								\
		(void)h;						\
		(void)args;						\
		(void)io;						\
		return PRIVATE_OBJECT_BYTES;				\
	}

SHADER_SIZE(shader_size, UINT, D3D10DDIARG_STAGE_IO_SIGNATURES)
SHADER_SIZE(tess_size, UINT, D3D11DDIARG_TESSELLATION_IO_SIGNATURES)
SHADER_SIZE(geometry_size, D3D11DDIARG_CREATEGEOMETRYSHADERWITHSTREAMOUTPUT, D3D10DDIARG_STAGE_IO_SIGNATURES)
SHADER_SIZE(shader_size_11_1, UINT, D3D11_1DDIARG_STAGE_IO_SIGNATURES)
SHADER_SIZE(tess_size_11_1, UINT, D3D11_1DDIARG_TESSELLATION_IO_SIGNATURES)
SHADER_SIZE(geometry_size_11_1, D3D11DDIARG_CREATEGEOMETRYSHADERWITHSTREAMOUTPUT, D3D11_1DDIARG_STAGE_IO_SIGNATURES)
#undef SHADER_SIZE

static SIZE_T APIENTRY deferred_handle_size(D3D10DDI_HDEVICE h, D3D11DDI_HANDLETYPE type, void *handle)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(type);
	UNREFERENCED_PARAMETER(handle);
	return PRIVATE_OBJECT_BYTES;
}

static void APIENTRY count_draw_auto(D3D10DDI_HDEVICE h)
{
	device_of(h)->draws++;
}

static void APIENTRY count_draw(D3D10DDI_HDEVICE h, UINT vertices, UINT start)
{
	UNREFERENCED_PARAMETER(vertices);
	UNREFERENCED_PARAMETER(start);
	count_draw_auto(h);
}

static void APIENTRY count_indexed(D3D10DDI_HDEVICE h, UINT indices, UINT start, INT base)
{
	UNREFERENCED_PARAMETER(base);
	count_draw(h, indices, start);
}

static void APIENTRY count_instanced(D3D10DDI_HDEVICE h, UINT vertices, UINT instances, UINT start, UINT first)
{
	UNREFERENCED_PARAMETER(instances);
	UNREFERENCED_PARAMETER(first);
	count_draw(h, vertices, start);
}

static void APIENTRY count_indexed_instanced(D3D10DDI_HDEVICE h, UINT indices, UINT instances,
					     UINT start, INT base, UINT first)
{
	UNREFERENCED_PARAMETER(instances);
	UNREFERENCED_PARAMETER(first);
	count_indexed(h, indices, start, base);
}

static void APIENTRY count_dispatch(D3D10DDI_HDEVICE h, UINT x, UINT y, UINT z)
{
	UNREFERENCED_PARAMETER(x);
	UNREFERENCED_PARAMETER(y);
	UNREFERENCED_PARAMETER(z);
	count_draw_auto(h);
}

static void APIENTRY count_clear_target(D3D10DDI_HDEVICE h, D3D10DDI_HRENDERTARGETVIEW target, FLOAT color[4])
{
	UNREFERENCED_PARAMETER(target);
	UNREFERENCED_PARAMETER(color);
	count_draw_auto(h);
}

static void APIENTRY count_clear_view(D3D10DDI_HDEVICE h, D3D11DDI_HANDLETYPE type, void *view,
				      const FLOAT color[4], const D3D10_DDI_RECT *rects, UINT count)
{
	UNREFERENCED_PARAMETER(type);
	UNREFERENCED_PARAMETER(view);
	UNREFERENCED_PARAMETER(color);
	UNREFERENCED_PARAMETER(rects);
	UNREFERENCED_PARAMETER(count);
	count_draw_auto(h);
}

static void APIENTRY check_multisample(D3D10DDI_HDEVICE h, DXGI_FORMAT format, UINT samples,
				       UINT flags, UINT *levels)
{
	static volatile LONG logged;

	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(flags);
	*levels = samples == 1 || umd_multisamples(format, samples) ? 1 : 0;
	// The first few questions of a process, as for formats (umd_format.c).
	if (InterlockedIncrement(&logged) <= 32)
		umd_log("CheckMultisampleQualityLevels format, samples, levels",
			(ULONG64)format << 32 | samples << 8 | *levels);
}

// The flags argument was added in WDDM 1.3.
static void APIENTRY check_multisample_11(D3D10DDI_HDEVICE h, DXGI_FORMAT format, UINT samples, UINT *levels)
{
	check_multisample(h, format, samples, 0, levels);
}

static void APIENTRY check_counter_info(D3D10DDI_HDEVICE h, D3D10DDI_COUNTER_INFO *info)
{
	UNREFERENCED_PARAMETER(h);
	umd_zero(info, sizeof(*info));
}

// Queries are answered at once, with zeroes: nothing is ever pending.
static void APIENTRY query_get_data(D3D10DDI_HDEVICE h, D3D10DDI_HQUERY query, void *data,
				    UINT bytes, UINT flags)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(query);
	UNREFERENCED_PARAMETER(flags);
	if (data)
		umd_zero(data, bytes);
}

static void APIENTRY check_handle_sizes(D3D10DDI_HDEVICE h, UINT *count, D3D11DDI_HANDLESIZE *sizes)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(sizes);
	*count = 0;
}

// A managed primary may flip straight to the host only when the allocation
// actually names the exported surface. Companion textures need a blit.
static BOOL hdr_flip_surface(const UMD_RESOURCE *r)
{
	if (!r || !r->allocation || !r->surface_token || r->display || r->samples > 1)
		return FALSE;
	return r->format == DXGI_FORMAT_R16G16B16A16_FLOAT || r->format == DXGI_FORMAT_R16G16B16A16_TYPELESS ||
	       r->format == DXGI_FORMAT_R10G10B10A2_UNORM || r->format == DXGI_FORMAT_R10G10B10A2_TYPELESS;
}

static void APIENTRY check_direct_flip(D3D10DDI_HDEVICE h, D3D10DDI_HRESOURCE a,
				       D3D10DDI_HRESOURCE b, UINT flags, BOOL *supported)
{
	const UMD_RESOURCE *app = a.pDrvPrivate, *desktop = b.pDrvPrivate;
	UNREFERENCED_PARAMETER(h);
	*supported = !flags && umd_inner_hdr10() && hdr_flip_surface(app) && hdr_flip_surface(desktop) &&
		app->width == desktop->width && app->height == desktop->height;
}

// Take snapshots so that a process which exits without destroying its
// devices still leaves a useful trace. The counting path only maintains
// the original counters, with clears and dispatches folded into draws.
void umd11_stats_log(UMD_DEVICE *dev, const char *phase)
{
	UMD11_STATS *s = &dev->stats;

	umd_logf("umd11 stats v=1 pid=%u device=%u phase=%s mode=%s presents=%u blts=%u draws=%u resources=%u "
		 "maps=%u unmaps=%u copies=%u updates=%u resolves=%u dispatches=%u indirect=%u queries=%u left_out=%u",
		 GetCurrentProcessId(), s->id, UMD_S(phase), UMD_S(dev->inner ? "drawing" : "counting"),
		 dev->presents, dev->blt_presents, dev->draws, dev->resources,
		 (ULONG)s->maps, (ULONG)s->unmaps, (ULONG)s->copies, (ULONG)s->updates, (ULONG)s->resolves,
		 (ULONG)s->dispatches, (ULONG)s->indirect, (ULONG)s->queries,
		 umd_inner_draws_left_out());
}

static void stats_start(UMD_DEVICE *dev, D3D10DDIARG_CREATEDEVICE *args)
{
	static volatile LONG next_id;
	char value[4];

	if (!umd_log_on() || GetEnvironmentVariableA("RUXNUMD_FRAME_STATS", value, sizeof(value)) != 1 ||
	    value[0] != '1')
		return;
	dev->stats.id = (ULONG)InterlockedIncrement(&next_id);
	if (dev->inner && args->Interface == D3DWDDM2_0_DDI_INTERFACE_VERSION)
		umd11_profile_maps(args->pWDDM2_0DeviceFuncs);
	umd11_stats_log(dev, "start");
}

static void APIENTRY destroy_device(D3D10DDI_HDEVICE h)
{
	UMD_DEVICE *dev = device_of(h);

	if (dev->stats.id)
		umd11_stats_log(dev, "end");
	if (dev->inner)
		umd_inner_destroy(dev);
	umd_log("DestroyDevice draws", dev->draws);
	umd_frame_cap_end(&dev->frame_cap);
	umd_note(dev, UMD_NOTE_DRAW, dev->draws);
	if (dev->context && dev->kt->pfnDestroyContextCb) {
		D3DDDICB_DESTROYCONTEXT destroy = { 0 };

		destroy.hContext = dev->context;
		dev->kt->pfnDestroyContextCb(dev->runtime.handle, &destroy);
	}
}

// The entries every device table (Direct3D 11.0 through WDDM 2.0) has under
// the same names; the rest of each table stays "nothing".
#define FILL_COMMON(f)							\
	do {								\
		(f)->pfnCalcPrivateResourceSize = umd_calc_resource_size; \
		(f)->pfnCreateResource = umd_create_resource;		\
		(f)->pfnCalcPrivateOpenedResourceSize = umd_calc_open_resource_size; \
		(f)->pfnOpenResource = umd_open_resource;		\
		(f)->pfnDestroyResource = umd_destroy_resource;		\
		(f)->pfnResourceMap = umd_map;				\
		(f)->pfnStagingResourceMap = umd_map;			\
		(f)->pfnDynamicResourceMapDiscard = umd_map;		\
		(f)->pfnDynamicIABufferMapDiscard = umd_map;		\
		(f)->pfnDynamicIABufferMapNoOverwrite = umd_map;	\
		(f)->pfnDynamicConstantBufferMapDiscard = umd_map;	\
		(f)->pfnResourceUnmap = umd_unmap;			\
		(f)->pfnStagingResourceUnmap = umd_unmap;		\
		(f)->pfnDynamicResourceUnmap = umd_unmap;		\
		(f)->pfnDynamicIABufferUnmap = umd_unmap;		\
		(f)->pfnDynamicConstantBufferUnmap = umd_unmap;		\
		(f)->pfnCalcPrivateDepthStencilViewSize = dsv_size;	\
		(f)->pfnCalcPrivateElementLayoutSize = layout_size;	\
		(f)->pfnCalcPrivateDepthStencilStateSize = depth_size;	\
		(f)->pfnCalcPrivateSamplerSize = sampler_size;		\
		(f)->pfnCalcDeferredContextHandleSize = deferred_handle_size; \
		(f)->pfnCalcPrivateDeferredContextSize = deferred_size;	\
		(f)->pfnCalcPrivateCommandListSize = command_list_size;	\
		(f)->pfnCheckFormatSupport = umd_check_format_support;	\
		(f)->pfnCheckCounterInfo = check_counter_info;		\
		(f)->pfnQueryGetData = query_get_data;			\
		(f)->pfnCheckDeferredContextHandleSizes = check_handle_sizes; \
		(f)->pfnDestroyDevice = destroy_device;			\
		(f)->pfnDraw = count_draw;				\
		(f)->pfnDrawIndexed = count_indexed;			\
		(f)->pfnDrawInstanced = count_instanced;			\
		(f)->pfnDrawIndexedInstanced = count_indexed_instanced;	\
		(f)->pfnDrawAuto = count_draw_auto;			\
		(f)->pfnDispatch = count_dispatch;			\
		(f)->pfnClearRenderTargetView = count_clear_target;	\
	} while (0)

// These four descriptors changed in WDDM 2.0.
#define FILL_PRE_WDDM2(f)						\
	do {								\
		(f)->pfnCalcPrivateShaderResourceViewSize = srv_size;	\
		(f)->pfnCalcPrivateRenderTargetViewSize = rtv_size;	\
		(f)->pfnCalcPrivateUnorderedAccessViewSize = uav_size;	\
		(f)->pfnCalcPrivateQuerySize = query_size;		\
	} while (0)

#define FILL_11_1_AND_LATER(f)						\
	do {								\
		(f)->pfnDynamicConstantBufferMapNoOverwrite = umd_map;	\
		(f)->pfnCalcPrivateBlendStateSize = blend_size_11_1;	\
		(f)->pfnCalcPrivateShaderSize = shader_size_11_1;	\
		(f)->pfnCalcPrivateGeometryShaderWithStreamOutput = geometry_size_11_1; \
		(f)->pfnCalcPrivateTessellationShaderSize = tess_size_11_1; \
		(f)->pfnCheckDirectFlipSupport = check_direct_flip;	\
		(f)->pfnClearView = count_clear_view;			\
		FILL_CAPTURE(f);					\
	} while (0)

#ifdef RUXN_LAB_LOG
#define FILL_CAPTURE(f)							\
	do {								\
		(f)->pfnCreateVertexShader = umd_capture_vertex; \
		(f)->pfnCreateGeometryShader = umd_capture_geometry; \
		(f)->pfnCreatePixelShader = umd_capture_pixel;	\
	} while (0)
#else
#define FILL_CAPTURE(f) do { } while (0)
#endif

// Every entry a stub that does nothing first (umd_stubs.c): the tables
// are nothing but function pointers.
static void fill_nothing(void *table, SIZE_T bytes)
{
	umd_fill_stubs(table, bytes, 0);
}

static void fill_device_funcs_11_0(D3D11DDI_DEVICEFUNCS *f)
{
	fill_nothing(f, sizeof(*f));
	FILL_COMMON(f);
	FILL_PRE_WDDM2(f);
	f->pfnCalcPrivateBlendStateSize = blend_size;
	f->pfnCalcPrivateRasterizerStateSize = raster_size;
	f->pfnCalcPrivateShaderSize = shader_size;
	f->pfnCalcPrivateGeometryShaderWithStreamOutput = geometry_size;
	f->pfnCalcPrivateTessellationShaderSize = tess_size;
	f->pfnCheckMultisampleQualityLevels = check_multisample_11;
}

static void fill_device_funcs_11_1(D3D11_1DDI_DEVICEFUNCS *f)
{
	fill_nothing(f, sizeof(*f));
	FILL_COMMON(f);
	FILL_PRE_WDDM2(f);
	FILL_11_1_AND_LATER(f);
	f->pfnCalcPrivateRasterizerStateSize = raster_size_11_1;
	f->pfnCheckMultisampleQualityLevels = check_multisample_11;
}

static void fill_device_funcs_wddm1_3(D3DWDDM1_3DDI_DEVICEFUNCS *f)
{
	fill_nothing(f, sizeof(*f));
	FILL_COMMON(f);
	FILL_PRE_WDDM2(f);
	FILL_11_1_AND_LATER(f);
	f->pfnCalcPrivateRasterizerStateSize = raster_size_11_1;
	f->pfnCheckMultisampleQualityLevels = check_multisample;
}

static void fill_device_funcs_wddm2_0(D3DWDDM2_0DDI_DEVICEFUNCS *f, BOOL drawing)
{
	fill_nothing(f, sizeof(*f));
	FILL_COMMON(f);
	FILL_11_1_AND_LATER(f);
	f->pfnCalcPrivateShaderResourceViewSize = srv_size_2_0;
	f->pfnCalcPrivateRenderTargetViewSize = rtv_size_2_0;
	f->pfnCalcPrivateUnorderedAccessViewSize = uav_size_2_0;
	f->pfnCalcPrivateQuerySize = query_size_2_0;
	f->pfnCalcPrivateRasterizerStateSize = raster_size_2_0;
	f->pfnCheckMultisampleQualityLevels = check_multisample;
	if (drawing)
		umd_fill_drawing(f);
}

// Tells the kernel driver what happened, for wddmtool and the registry.
void umd_note(UMD_DEVICE *dev, unsigned int what, unsigned int value)
{
	struct ruxnwddm_escape_note note;
	D3DDDICB_ESCAPE esc;

	if (!dev || !dev->kt || !dev->kt->pfnEscapeCb)
		return;
	umd_zero(&note, sizeof(note));
	note.header.magic = RUXNWDDM_ESCAPE_MAGIC;
	note.header.version = RUXNWDDM_ESCAPE_VERSION;
	note.header.command = RUXNWDDM_ESCAPE_UMD_NOTE;
	note.what = what;
	note.value = value;
	note.process = GetCurrentProcessId();
	umd_zero(&esc, sizeof(esc));
	esc.pPrivateDriverData = &note;
	esc.PrivateDriverDataSize = sizeof(note);
	dev->kt->pfnEscapeCb(dev->adapter->runtime.handle, &esc);
}

HRESULT umd_create_device(UMD_ADAPTER *adapter, D3D10DDIARG_CREATEDEVICE *args)
{
	UMD_DEVICE *dev = args->hDrvDevice.pDrvPrivate;
	HRESULT hr;

	umd_log("CreateDevice interface", args->Interface);
	umd_log("CreateDevice version", args->Version);
	umd_log("CreateDevice flags", args->Flags);
	if (!dev)
		return E_INVALIDARG;
	umd_zero(dev, sizeof(*dev));
	dev->adapter = adapter;
	dev->runtime = args->hRTDevice;
	dev->core_layer = args->hRTCoreLayer;
	dev->kt = args->pKTCallbacks;
	dev->core = args->p11UMCallbacks;
	dev->interface_version = args->Interface;
	if (args->DXGIBaseDDI.pDXGIBaseCallbacks)
		dev->dxgi = args->DXGIBaseDDI.pDXGIBaseCallbacks;

	switch (args->Interface) {
	case D3D11_0_DDI_INTERFACE_VERSION:
		fill_device_funcs_11_0(args->p11DeviceFuncs);
		break;
	case D3D11_1_DDI_INTERFACE_VERSION:
		fill_device_funcs_11_1(args->p11_1DeviceFuncs);
		break;
	case D3DWDDM1_3_DDI_INTERFACE_VERSION:
		fill_device_funcs_wddm1_3(args->pWDDM1_3DeviceFuncs);
		break;
	case D3DWDDM2_0_DDI_INTERFACE_VERSION:
		// Only the WDDM 2.0 table, which the runtime asks for on this
		// build, has the drawing way; a process that does not get it,
		// or whose inner device cannot be made, counts.
		if (umd_inner_wanted()) {
			hr = umd_inner_create(dev);
			if (SUCCEEDED(hr))
				umd_log("CreateDevice drawing", 1);
			else if (umd_log_on())
				umd_logf("CreateDevice pid=%u counting after inner creation failed hr=%x",
					 GetCurrentProcessId(), (ULONG)hr);
		} else if (umd_log_on()) {
			umd_logf("CreateDevice pid=%u counting with drawing disabled", GetCurrentProcessId());
		}
		fill_device_funcs_wddm2_0(args->pWDDM2_0DeviceFuncs, dev->inner != NULL);
		break;
	default:
		umd_log("CreateDevice refused interface", args->Interface);
		umd_note(dev, UMD_NOTE_FAILED, args->Interface);
		return E_FAIL;
	}
	// The video tables, asked for later through the sub-object entry.
	umd_video_init(args);
	// The DXGI table's tier follows the interface asked for.
	if (IS_DXGI1_4_BASE_FUNCTIONS(args->Interface, args->Version))
		umd_fill_dxgi(args->DXGIBaseDDI.pDXGIDDIBaseFunctions5,
			      sizeof(*args->DXGIBaseDDI.pDXGIDDIBaseFunctions5));
	else if (IS_DXGI1_3_BASE_FUNCTIONS(args->Interface, args->Version))
		umd_fill_dxgi(args->DXGIBaseDDI.pDXGIDDIBaseFunctions4,
			      sizeof(*args->DXGIBaseDDI.pDXGIDDIBaseFunctions4));
	else if (IS_DXGI1_2_BASE_FUNCTIONS(args->Interface, args->Version))
		umd_fill_dxgi(args->DXGIBaseDDI.pDXGIDDIBaseFunctions3,
			      sizeof(*args->DXGIBaseDDI.pDXGIDDIBaseFunctions3));
	else if (IS_DXGI1_1_BASE_FUNCTIONS(args->Interface, args->Version))
		umd_fill_dxgi(args->DXGIBaseDDI.pDXGIDDIBaseFunctions2,
			      sizeof(*args->DXGIBaseDDI.pDXGIDDIBaseFunctions2));
	else
		umd_fill_dxgi(args->DXGIBaseDDI.pDXGIDDIBaseFunctions,
			      sizeof(*args->DXGIBaseDDI.pDXGIDDIBaseFunctions));

	hr = umd_create_kernel_context(dev);
	if (SUCCEEDED(hr)) {
		stats_start(dev, args);
		umd_monitor_device(KOSM_FEED_API_D3D11, args->Interface);
	}
	if (SUCCEEDED(hr) && dev->inner && dev->context)
		umd_async_start(dev);
	umd_log("CreateDevice kernel context", (ULONG)hr);
	umd_note(dev, UMD_NOTE_CREATE_DEVICE, (unsigned int)hr);
	return hr;
}

// The drawing device: every entry the inner device answers, over the
// counting device's table, whose other answers (format checks and the like)
// stay.
void umd_fill_drawing(D3DWDDM2_0DDI_DEVICEFUNCS *f)
{
	umd_fill_resources(f);
	umd_fill_views(f);
	umd_fill_states(f);
	umd_fill_shaders(f);
	umd_fill_draws(f);
	umd_fill_compute(f);
}
