// SPDX-License-Identifier: MIT
//
// RUXNUMD_PSO_STANDIN=1, a diagnostic switch, off by default: when the
// inner device cannot make a pipeline (a shader the translator does not
// convert), the runtime is given a pipeline made from stand-in shaders
// (standin/standin.hlsl) that draws or dispatches nothing, instead of the
// failure, which few games go on after. So a game lives on and one run
// lists every shader that fails rather than the first. The FAIL line is
// written as without the switch; the stand-ins are counted in the frame
// stats ("stand-in pipelines", since the start).
//
// The graphics stand-in keeps the pipeline's targets, formats, sample
// count, blend, rasterizer and depth state, so it fits the passes it is
// used in; it drops the input layout and the geometry, hull and domain
// stages, and a patch topology becomes points (the draws of patches then
// meet a pipeline without tessellation, and the clipped points draw
// nothing). The shaders use no resource, so any root signature suits them.

#include "umd12.h"
#include "umd12_standin_shaders.h"

static volatile LONG standin_state;	// 0 not read, 1 off, 2 on
volatile LONG umd12_standin_count;

BOOL umd12_standin_on(void)
{
	if (!standin_state) {
		char value[4];
		BOOL on = GetEnvironmentVariableA("RUXNUMD_PSO_STANDIN", value, sizeof(value)) == 1 &&
			  value[0] == '1';

		InterlockedExchange(&standin_state, on ? 2 : 1);
	}
	return standin_state == 2;
}

static HRESULT made(HRESULT hr, const char *kind)
{
	if (SUCCEEDED(hr)) {
		LONG n = InterlockedIncrement(&umd12_standin_count);

		umd_logf("umd12 stand-in %s pipeline for the one that failed above (%u so far)", UMD_S(kind),
			 (ULONG64)n);
	} else {
		umd_logf("umd12 FAIL stand-in %s pipeline hr=%x", UMD_S(kind), (ULONG64)(ULONG)hr);
	}
	return hr;
}

HRESULT umd12_standin_compute(UMD12_DEVICE *dev, const D3D12_COMPUTE_PIPELINE_STATE_DESC *failed,
			      ID3D12PipelineState **out)
{
	D3D12_COMPUTE_PIPELINE_STATE_DESC cd = *failed;

	cd.CS.pShaderBytecode = standin_cs;
	cd.CS.BytecodeLength = sizeof(standin_cs);
	cd.CachedPSO.pCachedBlob = NULL;
	cd.CachedPSO.CachedBlobSizeInBytes = 0;
	return made(ID3D12Device_CreateComputePipelineState(dev->inner, &cd, &IID_ID3D12PipelineState,
							    (void **)out),
		    "compute");
}

HRESULT umd12_standin_graphics(UMD12_DEVICE *dev, const D3D12_GRAPHICS_PIPELINE_STATE_DESC *failed,
			       ID3D12PipelineState **out)
{
	D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = *failed;

	gd.VS.pShaderBytecode = standin_vs;
	gd.VS.BytecodeLength = sizeof(standin_vs);
	gd.PS.pShaderBytecode = standin_ps;
	gd.PS.BytecodeLength = sizeof(standin_ps);
	umd_zero(&gd.GS, sizeof(gd.GS));
	umd_zero(&gd.HS, sizeof(gd.HS));
	umd_zero(&gd.DS, sizeof(gd.DS));
	umd_zero(&gd.StreamOutput, sizeof(gd.StreamOutput));
	umd_zero(&gd.InputLayout, sizeof(gd.InputLayout));
	umd_zero(&gd.CachedPSO, sizeof(gd.CachedPSO));
	if (gd.PrimitiveTopologyType == D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH ||
	    gd.PrimitiveTopologyType == D3D12_PRIMITIVE_TOPOLOGY_TYPE_UNDEFINED)
		gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT;
	return made(ID3D12Device_CreateGraphicsPipelineState(dev->inner, &gd, &IID_ID3D12PipelineState,
							     (void **)out),
		    "graphics");
}
