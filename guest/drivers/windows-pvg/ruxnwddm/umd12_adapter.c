// SPDX-License-Identifier: MIT
//
// Adapter entry point for WDDM Direct3D 12: OpenAdapter12, GetSupportedVersions,
// GetCaps, GetOptionalDDITables, and FillDDITable (D3D12DDI_SUPPORTED_0022).

#include "umd12.h"

#define GPU_VA_BITS 48

// Feature level 12_0: resource binding tier 2, tiled resources tier 2 (a
// stand-in over fully committed memory, umd12_tiled.c) and typed UAV loads
// of the additional formats (Metal's read-write texture tier 2 is exactly
// that set). The host advertises output-merger logic ops via winemetal.
//
// 12_1 also needs conservative rasterization and rasterizer-ordered views, as
// Microsoft's table of feature levels says. Metal does not have the first;
// DXMT draws it on the Mac's mesh stages (d3d12_pipeline_conservative.inc),
// tier 1, and it is reported together with 12_1. Ordered views are reported at
// either level.
//
// DEFAULT_LEVEL is the one place that decides what a program sees without a
// switch: 12_1 and conservative rasterization wherever the Mac has mesh
// stages, else 12_0. A program's environment overrides it:
// RUXNUMD_PIPELINE12=120 or 121.
#define DEFAULT_LEVEL		D3D12DDI_3DPIPELINELEVEL_12_1
#define SIMD_WIDTH		32	// Host GPU SIMD group

// Shader models, lowest first: DXBC up to 5.1, DXIL through airconv's DXIL
// front end, 6.6's resource handles and heap indexing by airconv-sm66.diff.
// A runtime that agreed on DDI 0022 knows nothing past 6.0 and ignores the
// rest. Not every operation of 6.1 to 6.6 converts yet (64-bit atomics among
// them): such a shader fails its pipeline's creation with a logged error.
static const D3D12DDI_SHADER_MODEL shader_models[] = {
	D3D12DDI_SHADER_MODEL_5_1_RELEASE_0011,
	D3D12DDI_SHADER_MODEL_6_0_RELEASE_0011,
	D3D12DDI_SHADER_MODEL_6_1_RELEASE_0033,
	D3D12DDI_SHADER_MODEL_6_2_RELEASE_0042,
	D3D12DDI_SHADER_MODEL_6_3_RELEASE_0054,
	D3D12DDI_SHADER_MODEL_6_4_RELEASE_0062,
	D3D12DDI_SHADER_MODEL_6_5_RELEASE_0071,
	D3D12DDI_SHADER_MODEL_6_6_RELEASE_0082,
};

static HRESULT APIENTRY close_adapter12(D3D12DDI_HADAPTER h)
{
	UMD12_ADAPTER *a = h.pDrvPrivate;

	umd_log("umd12 CloseAdapter", 0);
	umd_free(a);
	return S_OK;
}

// Newest first. 0094 adds release Enhanced Barriers; 0089/0082/0022 stay
// for older runtimes.
static UINT64 offered_versions12[] = {
	D3D12DDI_SUPPORTED_0094,
	D3D12DDI_SUPPORTED_0089,
	D3D12DDI_SUPPORTED_0082,
	D3D12DDI_SUPPORTED_0022,
};

static HRESULT APIENTRY get_supported_versions12(D3D12DDI_HADAPTER adapter, UINT32 *entries,
						 UINT64 *versions)
{
	const UINT32 count = ARRAYSIZE(offered_versions12);
	UINT32 i;

	UNREFERENCED_PARAMETER(adapter);
	umd_log("umd12 GetSupportedVersions entries", entries ? *entries : 0);
	if (!entries)
		return umd12_ret("GetSupportedVersions", E_INVALIDARG);
	if (!versions) {
		*entries = count;
		return S_OK;
	}
	for (i = 0; i < count && i < *entries; i++) {
		versions[i] = offered_versions12[i];
		umd_logf("umd12 DDI version offered %X", (ULONG64)versions[i]);
	}
	*entries = i;
	return S_OK;
}


// Whether the Mac has the mesh stages that conservative rasterization is drawn
// on (Kosmodrom 1.10). The kernel driver knows; loading winemetal and
// connecting this process to the Mac would cost every program that only asks
// what Direct3D 12 can do about 60 ms and 140 MB.
static BOOL mac_has_mesh(const UMD12_ADAPTER *a)
{
	struct ruxnwddm_umd_adapter_info info;
	D3DDDICB_QUERYADAPTERINFO query;

	if (!a || !a->callbacks.pfnQueryAdapterInfoCb)
		return FALSE;
	umd_zero(&info, sizeof(info));
	query.pPrivateDriverData = &info;
	query.PrivateDriverDataSize = sizeof(info);
	return SUCCEEDED(a->callbacks.pfnQueryAdapterInfoCb(a->runtime.handle, &query)) &&
	       info.magic == RUXNWDDM_UMD_MAGIC && info.kosm_version >= RUXNWDDM_UMD_KOSM_MESH_VERSION &&
	       (info.kosm_features & RUXNWDDM_UMD_KOSM_MESH);
}

static D3D12DDI_3DPIPELINELEVEL feature_level(const UMD12_ADAPTER *a)
{
	static int level;

	if (!level) {
		char value[8];
		DWORD n = GetEnvironmentVariableA("RUXNUMD_PIPELINE12", value, sizeof(value));
		BOOL named = n == 3 && value[0] == '1' && value[1] == '2' && (value[2] == '0' || value[2] == '1');
		int offered = named ? (value[2] == '1' ? D3D12DDI_3DPIPELINELEVEL_12_1 : D3D12DDI_3DPIPELINELEVEL_12_0) :
				      DEFAULT_LEVEL;

		// An older Mac app: every pipeline with conservative rasterization
		// would fail. Offered only to a program that was told to ask.
		if (!named && offered > D3D12DDI_3DPIPELINELEVEL_12_0 && !mac_has_mesh(a))
			offered = D3D12DDI_3DPIPELINELEVEL_12_0;
		umd_logf("umd12 feature level offered %u", (ULONG64)offered);
		level = offered;
	}
	return (D3D12DDI_3DPIPELINELEVEL)level;
}

// 64-bit atomics on typed resources and groupshared memory are reported
// unless RUXN_ATOMIC64=0 is in the process's environment. Unreal Engine 5
// turns Nanite on when a driver reports them, and Nanite here draws its
// meshes torn into loose triangles and keeps the GPU's tiler at 100 % (Black
// Myth Wukong, 2026-12-02: 0 to 1 frames a second with it, about 10 and a
// right picture with r.Nanite=0 in the game's Engine.ini). Not reporting them
// is no cure: that game ends at its start without them (0.3.173.0).
// Wave operations are reported unless RUXN_WAVEOPS=0: a switch to find out
// whether an engine's faults are in their conversion (Unreal 5 picks shader
// variants without them when a driver does not report them).
static BOOL wave_ops_reported(void)
{
	static int on = -1;

	if (on < 0) {
		char value[4];

		on = !(GetEnvironmentVariableA("RUXN_WAVEOPS", value, sizeof(value)) == 1 && value[0] == '0');
	}
	return on;
}

static BOOL atomic64_reported(void)
{
	static int on = -1;

	if (on < 0) {
		char value[4];

		on = !(GetEnvironmentVariableA("RUXN_ATOMIC64", value, sizeof(value)) == 1 && value[0] == '0');
	}
	return on;
}

static HRESULT answer_caps12(const UMD12_ADAPTER *adapter, const D3D12DDIARG_GETCAPS *args)
{
	if (!args->pData || !args->DataSize)
		return S_OK;

	// D3D12DDICAPS_TYPE_0011_SHADER_MODELS passes input pointers inside pData.
	if (args->Type == D3D12DDICAPS_TYPE_0011_SHADER_MODELS) {
		D3D12DDI_D3D12_SHADER_MODELS_DATA_0011 *sm = args->pData;
		UINT i, n = ARRAYSIZE(shader_models);

		if (args->DataSize < sizeof(*sm) || !sm->pNumShaderModelsSupported)
			return E_INVALIDARG;
		if (!sm->pShaderModelsSupported) {
			*sm->pNumShaderModelsSupported = n;
			umd_logf("umd12 GetCaps SHADER_MODELS count asked, gave %u", (ULONG64)n);
			return S_OK;
		}
		if (n > *sm->pNumShaderModelsSupported)
			n = *sm->pNumShaderModelsSupported;
		for (i = 0; i < n; i++) {
			sm->pShaderModelsSupported[i] = shader_models[i];
			umd_logf("umd12 GetCaps SHADER_MODELS gave %x", (ULONG64)shader_models[i]);
		}
		*sm->pNumShaderModelsSupported = n;
		return S_OK;
	}

	// D3D12DDICAPS_TYPE_0081_3DPIPELINESUPPORT1 passes HighestRuntimeSupportedFeatureLevel in.
	if (args->Type == D3D12DDICAPS_TYPE_0081_3DPIPELINESUPPORT1) {
		D3D12DDI_3DPIPELINESUPPORT1_DATA_0081 *p = args->pData;

		if (args->DataSize < sizeof(*p))
			return E_INVALIDARG;
		p->MaximumDriverSupportedFeatureLevel = feature_level(adapter);
		if (p->HighestRuntimeSupportedFeatureLevel &&
		    p->HighestRuntimeSupportedFeatureLevel < feature_level(adapter))
			p->MaximumDriverSupportedFeatureLevel = p->HighestRuntimeSupportedFeatureLevel;
		umd_logf("umd12 feature level: runtime's highest %u, ours %u",
			 (ULONG64)p->HighestRuntimeSupportedFeatureLevel,
			 (ULONG64)p->MaximumDriverSupportedFeatureLevel);
		return S_OK;
	}

	umd_zero(args->pData, args->DataSize);
	switch (args->Type) {
	case D3D12DDICAPS_TYPE_MEMORY_ARCHITECTURE: {
		if (args->DataSize >= sizeof(D3D12DDI_MEMORY_ARCHITECTURE_CAPS)) {
			D3D12DDI_MEMORY_ARCHITECTURE_CAPS *c = args->pData;

			c->UMA = TRUE;
			c->IOCoherent = TRUE;
			c->CacheCoherent = TRUE;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_TEXTURE_LAYOUT:
	case D3D12DDICAPS_TYPE_TEXTURE_LAYOUT1:
	case D3D12DDICAPS_TYPE_0022_TEXTURE_LAYOUT:
		// Zeroed: no device-dependent layouts or swizzle patterns.
		break;
	case D3D12DDICAPS_TYPE_TEXTURE_LAYOUT_SETS: {
		const UINT *info = args->pInfo;
		UINT layout = info ? info[0] : D3D12DDI_TL_ROW_MAJOR;
		UINT unit = info ? info[1] : D3D12DDI_FUNCUNIT_COMBINED;

		umd_log("umd12 GetCaps TEXTURE_LAYOUT_SETS",
			((ULONG64)layout << 32) | (ULONG64)unit);
		if (layout != D3D12DDI_TL_ROW_MAJOR || unit != D3D12DDI_FUNCUNIT_COMBINED)
			return DXGI_ERROR_UNSUPPORTED;
		if (args->DataSize >= sizeof(D3D12DDI_ROW_MAJOR_LAYOUT_CAPS)) {
			D3D12DDI_ROW_MAJOR_LAYOUT_CAPS *c = args->pData;

			c->SubCaps[0].MaxElementSize = 65535;
			c->SubCaps[0].BaseOffsetAlignment = 512;
			c->SubCaps[0].PitchAlignment = 256;
			c->SubCaps[0].DepthPitchAlignment = 256;
			c->SubCaps[1].MaxElementSize = 65535;
			c->Flags = D3D12DDI_ROW_MAJOR_LAYOUT_FLAG_FLEXIBLE_DEPTH_PITCH;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_SHADER: {
		if (args->DataSize >= sizeof(D3D12DDI_SHADER_CAPS_0082)) {
			D3D12DDI_SHADER_CAPS_0082 *c = args->pData;

			// 16-bit types convert (the corpus). 64-bit atomics: airconv's
			// native min/max, split halves and lock table, measured in the
			// guest (d3d12sm6 test 6, the host device takes the atomic
			// texture usage on the RG32Uint backing of R64 UAVs).
			c->Native16BitOps = TRUE;
			c->AtomicInt64OnTypedResource = atomic64_reported();
			c->AtomicInt64OnGroupShared = atomic64_reported();
		}
		if (args->DataSize >= sizeof(D3D12DDI_SHADER_CAPS_0015)) {
			D3D12DDI_SHADER_CAPS_0015 *c = args->pData;

			c->MinPrecision = D3D12DDI_SHADER_MIN_PRECISION_16_BIT;
			c->DoubleOps = FALSE;
			c->ShaderSpecifiedStencilRef = TRUE;
			c->TypedUAVLoadAdditionalFormats = TRUE;
			c->ROVs = TRUE;
			c->WaveOps = wave_ops_reported();
			c->WaveLaneCountMin = SIMD_WIDTH;
			c->WaveLaneCountMax = SIMD_WIDTH;
			c->TotalLaneCount = SIMD_WIDTH;
			c->Int64Ops = TRUE;	// 64-bit integers, as 64-bit atomics need
		} else if (args->DataSize >= sizeof(D3D12DDI_SHADER_CAPS_0003)) {
			D3D12DDI_SHADER_CAPS_0003 *c = args->pData;

			c->MinPrecision = D3D12DDI_SHADER_MIN_PRECISION_16_BIT;
			c->Doubles = FALSE;
			c->ShaderSpecifiedStencilRef = TRUE;
			c->TypedUAVLoadAdditionalFormats = TRUE;
			c->ROVs = TRUE;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_ARCHITECTURE_INFO:
		// TileBasedDeferredRenderer = FALSE (zeroed).
		break;
	case D3D12DDICAPS_TYPE_D3D12_OPTIONS: {
		if (args->DataSize >= sizeof(D3D12DDI_D3D12_OPTIONS_DATA_0003)) {
			D3D12DDI_D3D12_OPTIONS_DATA_0003 *c = args->pData;

			// Tier 3: whole heaps bindable and directly indexed (SM 6.6),
			// the heap's base in the root arguments (dxmt-faa73e4.diff).
			c->ResourceBindingTier = D3D12DDI_RESOURCE_BINDING_TIER_3;
			c->ConservativeRasterizationTier = feature_level(adapter) >= D3D12DDI_3DPIPELINELEVEL_12_1 ?
				D3D12DDI_CONSERVATIVE_RASTERIZATION_TIER_1 :
				D3D12DDI_CONSERVATIVE_RASTERIZATION_TIER_NOT_SUPPORTED;
			c->TiledResourcesTier = D3D12DDI_TILED_RESOURCES_TIER_2;
			c->CrossNodeSharingTier = D3D12DDI_CROSS_NODE_SHARING_TIER_NOT_SUPPORTED;
			c->VPAndRTArrayIndexFromAnyShaderFeedingRasterizerSupportedWithoutGSEmulation = TRUE;
			c->OutputMergerLogicOp = umd12_inner_logic_op();
			c->ResourceHeapTier = D3D12DDI_RESOURCE_HEAP_TIER_2;
		}
		// WriteBufferImmediate, on every queue (DDI 0032 and later).
		if (args->DataSize >= sizeof(D3D12DDI_D3D12_OPTIONS_DATA_0032)) {
			D3D12DDI_D3D12_OPTIONS_DATA_0032 *c = args->pData;

			c->WriteBufferImmediateQueueFlags = D3D12DDI_COMMAND_QUEUE_FLAG_3D |
							    D3D12DDI_COMMAND_QUEUE_FLAG_COMPUTE |
							    D3D12DDI_COMMAND_QUEUE_FLAG_COPY;
		}
		if (args->DataSize >= sizeof(D3D12DDI_D3D12_OPTIONS_DATA_0089)) {
			D3D12DDI_D3D12_OPTIONS_DATA_0089 *c = args->pData;

			c->EnhancedBarriersSupported = TRUE;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_3DPIPELINESUPPORT: {
		if (args->DataSize >= sizeof(D3D12DDI_3DPIPELINELEVEL))
			*(D3D12DDI_3DPIPELINELEVEL *)args->pData = feature_level(adapter);
		break;
	}
	case D3D12DDICAPS_TYPE_GPUVA_CAPS: {
		if (args->DataSize >= sizeof(D3D12DDI_GPUVA_CAPS_0004)) {
			D3D12DDI_GPUVA_CAPS_0004 *c = args->pData;

			c->MaxGPUVirtualAddressBitsPerResource = GPU_VA_BITS;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_0022_CPU_PAGE_TABLE_FALSE_POSITIVES:
	// Asked under DDI 0082; zero says "none" or "not supported" for each.
	case D3D12DDICAPS_TYPE_0023_UMD_BASED_COMMAND_QUEUE_PRIORITY:
	case D3D12DDICAPS_TYPE_0030_PROTECTED_RESOURCE_SESSION_SUPPORT:
	case D3D12DDICAPS_TYPE_0033_ADAPTER_COMPUTE_ONLY:
	case D3D12DDICAPS_TYPE_0050_HARDWARE_SCHEDULING_CAPS:
	case D3D12DDICAPS_TYPE_EXECUTECOMMANDLISTS_PARALLELISM:
	case D3D12DDICAPS_TYPE_SAMPLER_FEEDBACK_0073:
	case D3D12DDICAPS_TYPE_0073_SUPPORT_BATCHED_MARKERS:
	case D3D12DDICAPS_TYPE_0074_PROTECTED_RESOURCE_SESSION_TYPE_COUNT:
	case D3D12DDICAPS_TYPE_OPTIONS_0090:
	case D3D12DDICAPS_TYPE_OPTIONS_0091:
	case D3D12DDICAPS_TYPE_OPTIONS_0093:
		break;
	default:
		return DXGI_ERROR_UNSUPPORTED;
	}
	return S_OK;
}

static HRESULT APIENTRY get_caps12(D3D12DDI_HADAPTER adapter, const D3D12DDIARG_GETCAPS *args)
{
	HRESULT hr;

	if (!args)
		return umd12_ret("GetCaps", E_INVALIDARG);
	hr = answer_caps12(adapter.pDrvPrivate, args);
	umd12_log_caps(args, hr);
	return hr;
}

static HRESULT APIENTRY get_optional_ddi_tables12(D3D12DDI_HADAPTER adapter, UINT32 *entries,
						  D3D12DDI_TABLE_REQUEST *requests)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(requests);
	umd_log("umd12 GetOptionalDDITables entries", entries ? *entries : 0);
	if (!entries)
		return umd12_ret("GetOptionalDDITables", E_INVALIDARG);
	*entries = 0;
	return S_OK;
}

static HRESULT APIENTRY get_ext_features12(D3D12DDI_HDEVICE h, UINT32 *count,
					     D3D12DDI_FEATURE_0020 *features)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(features);
	if (!count)
		return E_INVALIDARG;
	*count = 0;
	return S_OK;
}

static HRESULT APIENTRY get_ext_feature_versions12(D3D12DDI_HDEVICE h,
						     D3D12DDI_FEATURE_0020 feature,
						     UINT32 *count, UINT32 *versions)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(feature);
	UNREFERENCED_PARAMETER(versions);
	if (!count)
		return E_INVALIDARG;
	*count = 0;
	return S_OK;
}

static HRESULT APIENTRY enable_ext_feature12(D3D12DDI_HDEVICE h, D3D12DDI_FEATURE_0020 feature,
					       UINT32 version)
{
	UNREFERENCED_PARAMETER(h);
	umd_logf("umd12 EnableExtendedFeature %u version %u refused", (ULONG64)feature,
		 (ULONG64)version);
	return DXGI_ERROR_UNSUPPORTED;
}

static HRESULT APIENTRY set_ext_feature_callbacks12(D3D12DDI_HDEVICE h, D3D12DDI_TABLE_TYPE table,
						    const void *funcs, SIZE_T size)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(table);
	UNREFERENCED_PARAMETER(funcs);
	UNREFERENCED_PARAMETER(size);
	return S_OK;
}

static HRESULT APIENTRY fill_ddi_table12(D3D12DDI_HADAPTER adapter, D3D12DDI_TABLE_TYPE type,
					 void *table, SIZE_T size, UINT version,
					 D3D12DDI_HRTTABLE rt_table)
{
	UMD12_ADAPTER *a = adapter.pDrvPrivate;

	umd_logf("umd12 FillDDITable type %u version %x bytes %u", (ULONG64)type, (ULONG64)version,
		 (ULONG64)size);
	if (!table || !size)
		return S_OK;

	switch (type) {
	// The version agreed is told by the table's size: 0022 or 0082's.
	case D3D12DDI_TABLE_TYPE_DEVICE_CORE:
		umd12_fill_stubs(table, size, UMD12_STUBS_CORE);
		if (a && a->ddi_version >= D3D12DDI_SUPPORTED_0088 &&
		    size >= sizeof(D3D12DDI_DEVICE_FUNCS_CORE_0088)) {
			umd12_fill_device_core_0088(table);
			umd_logf("umd12 device table: 0088 layout (DDI 0089/0094)");
		} else if (size >= sizeof(D3D12DDI_DEVICE_FUNCS_CORE_0080)) {
			umd12_fill_device_core_0080(table);
			umd_logf("umd12 device table: 0080 layout (DDI 0082)");
		} else if (size >= sizeof(D3D12DDI_DEVICE_FUNCS_CORE_0022)) {
			umd12_fill_device_core((D3D12DDI_DEVICE_FUNCS_CORE_0022 *)table);
			umd_logf("umd12 device table: 0022 layout");
		} else {
			umd_log("umd12 FillDDITable CORE size smaller than 0022", (ULONG64)size);
		}
		return S_OK;
	case D3D12DDI_TABLE_TYPE_COMMAND_LIST_3D:
		umd12_fill_stubs(table, size, UMD12_STUBS_CL3D);
		if (a && a->ddi_version >= D3D12DDI_SUPPORTED_0094 &&
		    size >= sizeof(D3D12DDI_COMMAND_LIST_FUNCS_3D_0094))
			umd12_fill_cmdlist_3d_0094(table);
		else if (a && a->ddi_version >= D3D12DDI_SUPPORTED_0088 &&
			 size >= sizeof(D3D12DDI_COMMAND_LIST_FUNCS_3D_0088))
			umd12_fill_cmdlist_3d_0088(table);
		else if (size >= sizeof(D3D12DDI_COMMAND_LIST_FUNCS_3D_0074))
			umd12_fill_cmdlist_3d_0074(table);
		else if (size >= sizeof(D3D12DDI_COMMAND_LIST_FUNCS_3D_0022))
			umd12_fill_cmdlist_3d((D3D12DDI_COMMAND_LIST_FUNCS_3D_0022 *)table);
		else
			umd_log("umd12 FillDDITable CL3D size smaller than 0022", (ULONG64)size);
		if (a && (version == 0 || !a->cl_table.handle))
			a->cl_table = rt_table;
		umd_log("umd12 FillDDITable CL3D rt_table",
			((ULONG64)version << 48) | ((ULONG_PTR)rt_table.handle & 0xffffffffffffULL));
		return S_OK;
	case D3D12DDI_TABLE_TYPE_COMMAND_QUEUE_3D:
		umd12_fill_stubs(table, size, UMD12_STUBS_QUEUE);
		if (size >= sizeof(D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001))
			umd12_fill_cmdqueue_core((D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001 *)table);
		return S_OK;
	case D3D12DDI_TABLE_TYPE_DXGI:
		umd12_fill_dxgi(table, size);
		return S_OK;
	case D3D12DDI_TABLE_TYPE_0020_EXTENDED_FEATURES: {
		if (size >= sizeof(D3D12DDI_EXTENDED_FEATURES_FUNCS_0020)) {
			D3D12DDI_EXTENDED_FEATURES_FUNCS_0020 *f = table;

			f->pfnGetSupportedExtendedFeatures = get_ext_features12;
			f->pfnGetSupportedExtendedFeatureVersions = get_ext_feature_versions12;
			f->pfnEnableExtendedFeature = enable_ext_feature12;
		}
		if (size >= sizeof(D3D12DDI_EXTENDED_FEATURES_FUNCS_0021)) {
			D3D12DDI_EXTENDED_FEATURES_FUNCS_0021 *f = table;

			f->pfnSetExtendedFeatureCallbacks = set_ext_feature_callbacks12;
		}
		return S_OK;
	}
	default:
		umd_logf("umd12 FillDDITable unhandled type %u", (ULONG64)type);
		return umd12_ret("FillDDITable", E_NOTIMPL);
	}
}

__declspec(dllexport) HRESULT APIENTRY OpenAdapter12(D3D12DDIARG_OPENADAPTER *args)
{
	UMD12_ADAPTER *a;

	if (!args || !args->pAdapterFuncs)
		return umd12_ret("OpenAdapter12", E_INVALIDARG);
	umd_logf("umd12 OpenAdapter12, ruxnumd %s", UMD_S(RUXNUMD_VERSION));
	a = umd_alloc(sizeof(*a));
	if (!a)
		return umd12_ret("OpenAdapter12", E_OUTOFMEMORY);
	a->runtime = args->hRTAdapter;
	if (args->pAdapterCallbacks)
		a->callbacks = *args->pAdapterCallbacks;

	args->hAdapter.pDrvPrivate = a;
	args->pAdapterFuncs->pfnCalcPrivateDeviceSize = umd12_calc_private_device_size;
	args->pAdapterFuncs->pfnCreateDevice = umd12_create_device;
	args->pAdapterFuncs->pfnCloseAdapter = close_adapter12;
	args->pAdapterFuncs->pfnGetSupportedVersions = get_supported_versions12;
	args->pAdapterFuncs->pfnGetCaps = get_caps12;
	args->pAdapterFuncs->pfnGetOptionalDDITables = get_optional_ddi_tables12;
	args->pAdapterFuncs->pfnFillDDITable = fill_ddi_table12;
	args->pAdapterFuncs->pfnDestroyDevice = umd12_destroy_device;
	return S_OK;
}
