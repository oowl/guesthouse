// SPDX-License-Identifier: MIT
//
// WDDM Direct3D 12 shaders, root signatures, input layouts, pipeline state
// objects (graphics and compute), and fixed-function state objects.

#include "umd12_trace.h"

static UMD12_DEVICE *dev_of(D3D12DDI_HDEVICE h)
{
	return h.pDrvPrivate;
}

static void copy_semantic(char *dst, SIZE_T cap, const char *src)
{
	SIZE_T i = 0;

	if (!cap)
		return;
	while (src && src[i] && i + 1 < cap) {
		dst[i] = src[i];
		i++;
	}
	dst[i] = 0;
}

static UINT read_u32(const BYTE *p)
{
	return (UINT)p[0] | ((UINT)p[1] << 8) | ((UINT)p[2] << 16) | ((UINT)p[3] << 24);
}

static BOOL lookup_vs_input_semantic(const void *dxbc, SIZE_T bytes, UINT reg,
				     char *name_out, SIZE_T name_cap, UINT *index_out)
{
	const BYTE *base = dxbc;
	UINT chunks, ci;

	if (!dxbc || bytes < 32 || base[0] != 'D' || base[1] != 'X' ||
	    base[2] != 'B' || base[3] != 'C')
		return FALSE;
	chunks = read_u32(base + 28);
	if (32 + (SIZE_T)chunks * 4 > bytes)
		return FALSE;
	for (ci = 0; ci < chunks; ci++) {
		UINT off = read_u32(base + 32 + (SIZE_T)ci * 4);
		UINT fourcc, chunk_bytes, params, param_off, pi;
		const BYTE *sig;
		BOOL isg1;

		if ((SIZE_T)off + 8 > bytes)
			continue;
		fourcc = read_u32(base + off);
		chunk_bytes = read_u32(base + off + 4);
		isg1 = (fourcc == 0x31475349u);
		if (!isg1 && fourcc != 0x4e475349u)
			continue;
		if ((SIZE_T)off + 8 + chunk_bytes > bytes || chunk_bytes < 8)
			continue;
		sig = base + off + 8;
		params = read_u32(sig);
		param_off = read_u32(sig + 4);
		for (pi = 0; pi < params; pi++) {
			UINT stride = isg1 ? 28 : 24;
			SIZE_T rec = (SIZE_T)param_off + (SIZE_T)pi * stride;
			UINT name_off, sem_idx, sys_val, param_reg;

			if (rec + stride > chunk_bytes)
				break;
			if (isg1) {
				name_off = read_u32(sig + rec + 4);
				sem_idx = read_u32(sig + rec + 8);
				sys_val = read_u32(sig + rec + 12);
				param_reg = read_u32(sig + rec + 20);
			} else {
				name_off = read_u32(sig + rec + 0);
				sem_idx = read_u32(sig + rec + 4);
				sys_val = read_u32(sig + rec + 8);
				param_reg = read_u32(sig + rec + 16);
			}
			if (sys_val == 0 && param_reg == reg && name_off < chunk_bytes) {
				copy_semantic(name_out, name_cap, (const char *)(sig + name_off));
				*index_out = sem_idx;
				return TRUE;
			}
		}
	}
	return FALSE;
}

// --- Element Layout ---

static SIZE_T APIENTRY calc_layout_size12(D3D12DDI_HDEVICE h,
					  const D3D12DDIARG_CREATEELEMENTLAYOUT_0010 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_ELEMENT_LAYOUT);
}

static void APIENTRY create_layout12(D3D12DDI_HDEVICE h,
				     const D3D12DDIARG_CREATEELEMENTLAYOUT_0010 *args,
				     D3D12DDI_HELEMENTLAYOUT hel)
{
	UMD12_ELEMENT_LAYOUT *el = hel.pDrvPrivate;
	UINT i;

	UNREFERENCED_PARAMETER(h);
	if (!el || !args)
		return;
	umd_zero(el, sizeof(*el));
	el->count = args->NumElements > UMD12_MOST_ELEMENTS ? UMD12_MOST_ELEMENTS : args->NumElements;
	for (i = 0; i < el->count; i++) {
		const D3D12DDIARG_INPUT_ELEMENT_DESC *s = &args->pVertexElements[i];
		D3D12_INPUT_ELEMENT_DESC *d = &el->elements[i];

		el->input_regs[i] = s->InputRegister;
		d->SemanticName = "TEXCOORD";
		d->SemanticIndex = s->InputRegister;
		d->Format = s->Format;
		d->InputSlot = s->InputSlot;
		d->AlignedByteOffset = s->AlignedByteOffset;
		d->InputSlotClass = (D3D12_INPUT_CLASSIFICATION)s->InputSlotClass;
		d->InstanceDataStepRate = s->InstanceDataStepRate;
	}
}

static void APIENTRY destroy_layout12(D3D12DDI_HDEVICE h, D3D12DDI_HELEMENTLAYOUT hel)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hel);
}

// --- Fixed-function states ---

static SIZE_T APIENTRY calc_blend_size12(D3D12DDI_HDEVICE h, const D3D12DDI_BLEND_DESC_0010 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_BLEND_STATE);
}

static void APIENTRY create_blend12(D3D12DDI_HDEVICE h, const D3D12DDI_BLEND_DESC_0010 *args,
				    D3D12DDI_HBLENDSTATE hb)
{
	UMD12_BLEND_STATE *bs = hb.pDrvPrivate;
	UINT i;

	UNREFERENCED_PARAMETER(h);
	if (!bs || !args)
		return;
	umd_zero(bs, sizeof(*bs));
	bs->desc.AlphaToCoverageEnable = args->AlphaToCoverageEnable;
	bs->desc.IndependentBlendEnable = args->IndependentBlendEnable;
	for (i = 0; i < 8; i++) {
		bs->desc.RenderTarget[i].BlendEnable = args->RenderTarget[i].BlendEnable;
		bs->desc.RenderTarget[i].LogicOpEnable = args->RenderTarget[i].LogicOpEnable;
		bs->desc.RenderTarget[i].SrcBlend = (D3D12_BLEND)args->RenderTarget[i].SrcBlend;
		bs->desc.RenderTarget[i].DestBlend = (D3D12_BLEND)args->RenderTarget[i].DestBlend;
		bs->desc.RenderTarget[i].BlendOp = (D3D12_BLEND_OP)args->RenderTarget[i].BlendOp;
		bs->desc.RenderTarget[i].SrcBlendAlpha = (D3D12_BLEND)args->RenderTarget[i].SrcBlendAlpha;
		bs->desc.RenderTarget[i].DestBlendAlpha = (D3D12_BLEND)args->RenderTarget[i].DestBlendAlpha;
		bs->desc.RenderTarget[i].BlendOpAlpha = (D3D12_BLEND_OP)args->RenderTarget[i].BlendOpAlpha;
		bs->desc.RenderTarget[i].LogicOp = (D3D12_LOGIC_OP)args->RenderTarget[i].LogicOp;
		bs->desc.RenderTarget[i].RenderTargetWriteMask = args->RenderTarget[i].RenderTargetWriteMask;
	}
}

static void APIENTRY destroy_blend12(D3D12DDI_HDEVICE h, D3D12DDI_HBLENDSTATE hb)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hb);
}

static SIZE_T APIENTRY calc_ds_size12(D3D12DDI_HDEVICE h,
				      const D3D12DDI_DEPTH_STENCIL_DESC_0010 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_DEPTH_STENCIL_STATE);
}

static void APIENTRY create_ds12(D3D12DDI_HDEVICE h, const D3D12DDI_DEPTH_STENCIL_DESC_0010 *args,
				 D3D12DDI_HDEPTHSTENCILSTATE hds)
{
	UMD12_DEPTH_STENCIL_STATE *ds = hds.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	if (!ds || !args)
		return;
	umd_zero(ds, sizeof(*ds));
	ds->desc.DepthEnable = args->DepthEnable;
	ds->desc.DepthWriteMask = (D3D12_DEPTH_WRITE_MASK)args->DepthWriteMask;
	ds->desc.DepthFunc = (D3D12_COMPARISON_FUNC)args->DepthFunc;
	ds->desc.StencilEnable = args->StencilEnable;
	ds->desc.StencilReadMask = args->StencilReadMask;
	ds->desc.StencilWriteMask = args->StencilWriteMask;
	ds->desc.FrontFace.StencilFailOp = (D3D12_STENCIL_OP)args->FrontFace.StencilFailOp;
	ds->desc.FrontFace.StencilDepthFailOp = (D3D12_STENCIL_OP)args->FrontFace.StencilDepthFailOp;
	ds->desc.FrontFace.StencilPassOp = (D3D12_STENCIL_OP)args->FrontFace.StencilPassOp;
	ds->desc.FrontFace.StencilFunc = (D3D12_COMPARISON_FUNC)args->FrontFace.StencilFunc;
	ds->desc.BackFace.StencilFailOp = (D3D12_STENCIL_OP)args->BackFace.StencilFailOp;
	ds->desc.BackFace.StencilDepthFailOp = (D3D12_STENCIL_OP)args->BackFace.StencilDepthFailOp;
	ds->desc.BackFace.StencilPassOp = (D3D12_STENCIL_OP)args->BackFace.StencilPassOp;
	ds->desc.BackFace.StencilFunc = (D3D12_COMPARISON_FUNC)args->BackFace.StencilFunc;
}

static void APIENTRY destroy_ds12(D3D12DDI_HDEVICE h, D3D12DDI_HDEPTHSTENCILSTATE hds)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hds);
}

static SIZE_T APIENTRY calc_rs_size12(D3D12DDI_HDEVICE h,
				      const D3D12DDI_RASTERIZER_DESC_0010 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_RASTERIZER_STATE);
}

static void APIENTRY create_rs12(D3D12DDI_HDEVICE h, const D3D12DDI_RASTERIZER_DESC_0010 *args,
				 D3D12DDI_HRASTERIZERSTATE hrs)
{
	UMD12_RASTERIZER_STATE *rs = hrs.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	if (!rs || !args)
		return;
	umd_zero(rs, sizeof(*rs));
	rs->desc.FillMode = (D3D12_FILL_MODE)args->FillMode;
	rs->desc.CullMode = (D3D12_CULL_MODE)args->CullMode;
	rs->desc.FrontCounterClockwise = args->FrontCounterClockwise;
	rs->desc.DepthBias = args->DepthBias;
	rs->desc.DepthBiasClamp = args->DepthBiasClamp;
	rs->desc.SlopeScaledDepthBias = args->SlopeScaledDepthBias;
	rs->desc.DepthClipEnable = args->DepthClipEnable;
	rs->desc.MultisampleEnable = args->MultisampleEnable;
	rs->desc.AntialiasedLineEnable = args->AntialiasedLineEnable;
	rs->desc.ForcedSampleCount = args->ForcedSampleCount;
	rs->desc.ConservativeRaster = (D3D12_CONSERVATIVE_RASTERIZATION_MODE)args->ConservativeRasterizationMode;
}

static void APIENTRY destroy_rs12(D3D12DDI_HDEVICE h, D3D12DDI_HRASTERIZERSTATE hrs)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hrs);
}

// --- Shaders ---

static SIZE_T APIENTRY calc_shader_size12(D3D12DDI_HDEVICE h,
					  const D3D12DDIARG_CREATE_SHADER_0010 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_SHADER);
}

static void convert_sig_entries(const D3D12DDIARG_SIGNATURE_ENTRY_0012 *src,
				D3D11_1DDIARG_SIGNATURE_ENTRY2 *dst, UINT n)
{
	UINT i;

	for (i = 0; i < n; i++) {
		dst[i].SystemValue = src[i].SystemValue;
		dst[i].Register = src[i].Register;
		dst[i].Mask = src[i].Mask;
		dst[i].RegisterComponentType = src[i].RegisterComponentType;
		dst[i].MinPrecision = src[i].MinPrecision;
	}
}

// A whole container (DXBC magic first) is passed on as it is; otherwise
// the code is DXBC tokens or a DXIL program, wrapped in a container with
// the runtime's signatures (umd_dxbc.c).
static void *copy_container(const UINT *code, SIZE_T *bytes)
{
	SIZE_T n = code[6];
	void *copy = umd_alloc(n);

	if (copy)
		umd_copy(copy, code, n);
	*bytes = n;
	return copy;
}

void umd12_create_shader(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_SHADER_0010 *args,
			    D3D12DDI_HSHADER hs, BOOL is_pixel, const char *ddi)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_SHADER *sh = hs.pDrvPrivate;
	D3D11_1DDIARG_STAGE_IO_SIGNATURES sig11;
	D3D11_1DDIARG_SIGNATURE_ENTRY2 *in_buf = NULL, *out_buf = NULL;
	const D3D12DDIARG_STAGE_IO_SIGNATURES *s = args ? args->IOSignatures.Standard : NULL;
	UINT ni = 0, no = 0;

	if (!sh || !args || !args->pShaderCode)
		return;
	LONG64 start = is_pixel && umd12_timeline_on ? umd12_now() : 0;
	umd_zero(sh, sizeof(*sh));
	if (args->pShaderCode[0] == UMD12_FOURCC_DXBC) {
		sh->dxbc = copy_container(args->pShaderCode, &sh->bytes);
		goto done;
	}
	umd_zero(&sig11, sizeof(sig11));
	if (s) {
		ni = s->NumInputSignatureEntries;
		no = s->NumOutputSignatureEntries;
		if (ni && s->pInputSignature) {
			in_buf = umd_alloc(ni * sizeof(*in_buf));
			if (in_buf)
				convert_sig_entries(s->pInputSignature, in_buf, ni);
		}
		if (no && s->pOutputSignature) {
			out_buf = umd_alloc(no * sizeof(*out_buf));
			if (out_buf)
				convert_sig_entries(s->pOutputSignature, out_buf, no);
		}
		sig11.pInputSignature = in_buf;
		sig11.NumInputSignatureEntries = in_buf ? ni : 0;
		sig11.pOutputSignature = out_buf;
		sig11.NumOutputSignatureEntries = out_buf ? no : 0;
	}
	sh->dxbc = umd_dxbc_build(args->pShaderCode, &sig11, is_pixel, &sh->bytes);
	umd_free(in_buf);
	umd_free(out_buf);
done:
	sh->hash = umd12_note_shader(ddi, args->pShaderCode, sh->dxbc, sh->bytes);
	if (start)
		umd_logf("umd12 pixel v=1 qpc=%u dur=%u ps=%X", start, umd12_now() - start, sh->hash);
	if (!sh->dxbc)
		umd12_error(dev, E_OUTOFMEMORY, args->pShaderCode[0] == UMD12_FOURCC_DXBC ?
			    "umd12 CreateShader copy failed" : "umd12 CreateShader dxbc_build failed");
}

static void APIENTRY create_vs12(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_SHADER_0010 *args,
				 D3D12DDI_HSHADER hs)
{
	umd12_create_shader(h, args, hs, FALSE, "CreateVertexShader");
}

static void APIENTRY create_ps12(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_SHADER_0010 *args,
				 D3D12DDI_HSHADER hs)
{
	umd12_create_shader(h, args, hs, TRUE, "CreatePixelShader");
}

static void APIENTRY create_gs12(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_SHADER_0010 *args,
				 D3D12DDI_HSHADER hs)
{
	umd12_create_shader(h, args, hs, FALSE, "CreateGeometryShader");
}

static void APIENTRY create_cs12(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_SHADER_0010 *args,
				 D3D12DDI_HSHADER hs)
{
	umd12_create_shader(h, args, hs, FALSE, "CreateComputeShader");
}

static void APIENTRY create_hull12(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_SHADER_0010 *args,
				 D3D12DDI_HSHADER hs)
{
	umd12_create_shader(h, args, hs, FALSE, "CreateHullShader");
}

static void APIENTRY create_domain12(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_SHADER_0010 *args,
				 D3D12DDI_HSHADER hs)
{
	umd12_create_shader(h, args, hs, FALSE, "CreateDomainShader");
}

static void APIENTRY destroy_shader12(D3D12DDI_HDEVICE h, D3D12DDI_HSHADER hs)
{
	UMD12_SHADER *sh = hs.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	if (sh && sh->dxbc) {
		umd_free(sh->dxbc);
		sh->dxbc = NULL;
		sh->bytes = 0;
	}
}

// --- Root Signatures ---

static SIZE_T APIENTRY calc_rootsig_size12(D3D12DDI_HDEVICE h,
					   const D3D12DDIARG_CREATE_ROOT_SIGNATURE_0013 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_ROOT_SIGNATURE);
}

static HRESULT APIENTRY create_rootsig12(D3D12DDI_HDEVICE h,
					 const D3D12DDIARG_CREATE_ROOT_SIGNATURE_0013 *args,
					 D3D12DDI_HROOTSIGNATURE hrs)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_ROOT_SIGNATURE *rs = hrs.pDrvPrivate;
	const D3D12DDI_ROOT_SIGNATURE_0013 *s;
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC vd;
	D3D12_ROOT_PARAMETER1 *params = NULL;
	D3D12_STATIC_SAMPLER_DESC *samplers = NULL;
	ID3DBlob *blob = NULL;
	UINT i, j, total_ranges = 0;
	D3D12_DESCRIPTOR_RANGE1 *ranges = NULL, *rcur;
	HRESULT hr;

	if (!rs || !args || !args->pRootSignature_1_1)
		return umd12_ret("CreateRootSignature", E_INVALIDARG);
	umd_zero(rs, sizeof(*rs));
	s = args->pRootSignature_1_1;

	for (i = 0; i < s->NumParameters; i++)
		if (s->pRootParameters[i].ParameterType == D3D12DDI_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE)
			total_ranges += s->pRootParameters[i].DescriptorTable.NumDescriptorRanges;

	if (s->NumParameters) {
		params = umd_alloc(s->NumParameters * sizeof(*params));
		if (!params)
			return umd12_ret("CreateRootSignature", E_OUTOFMEMORY);
	}
	if (total_ranges) {
		ranges = umd_alloc(total_ranges * sizeof(*ranges));
		if (!ranges) {
			umd_free(params);
			return umd12_ret("CreateRootSignature", E_OUTOFMEMORY);
		}
	}
	if (s->NumStaticSamplers) {
		samplers = umd_alloc(s->NumStaticSamplers * sizeof(*samplers));
		if (!samplers) {
			umd_free(ranges);
			umd_free(params);
			return umd12_ret("CreateRootSignature", E_OUTOFMEMORY);
		}
	}

	rcur = ranges;
	for (i = 0; i < s->NumParameters; i++) {
		const D3D12DDI_ROOT_PARAMETER_0013 *sp = &s->pRootParameters[i];
		D3D12_ROOT_PARAMETER1 *dp = &params[i];

		dp->ParameterType = (D3D12_ROOT_PARAMETER_TYPE)sp->ParameterType;
		dp->ShaderVisibility = (D3D12_SHADER_VISIBILITY)sp->ShaderVisibility;
		if (sp->ParameterType == D3D12DDI_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE) {
			UINT nr = sp->DescriptorTable.NumDescriptorRanges;

			dp->DescriptorTable.NumDescriptorRanges = nr;
			dp->DescriptorTable.pDescriptorRanges = rcur;
			for (j = 0; j < nr; j++) {
				const D3D12DDI_DESCRIPTOR_RANGE_0013 *sr =
					&sp->DescriptorTable.pDescriptorRanges[j];

				rcur[j].RangeType = (D3D12_DESCRIPTOR_RANGE_TYPE)sr->RangeType;
				rcur[j].NumDescriptors = sr->NumDescriptors;
				rcur[j].BaseShaderRegister = sr->BaseShaderRegister;
				rcur[j].RegisterSpace = sr->RegisterSpace;
				rcur[j].Flags = (D3D12_DESCRIPTOR_RANGE_FLAGS)sr->Flags;
				rcur[j].OffsetInDescriptorsFromTableStart =
					sr->OffsetInDescriptorsFromTableStart;
			}
			rcur += nr;
		} else if (sp->ParameterType == D3D12DDI_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS) {
			dp->Constants.ShaderRegister = sp->Constants.ShaderRegister;
			dp->Constants.RegisterSpace = sp->Constants.RegisterSpace;
			dp->Constants.Num32BitValues = sp->Constants.Num32BitValues;
		} else {
			dp->Descriptor.ShaderRegister = sp->Descriptor.ShaderRegister;
			dp->Descriptor.RegisterSpace = sp->Descriptor.RegisterSpace;
			dp->Descriptor.Flags = (D3D12_ROOT_DESCRIPTOR_FLAGS)sp->Descriptor.Flags;
		}
	}
	for (i = 0; i < s->NumStaticSamplers; i++) {
		const D3D12DDI_STATIC_SAMPLER *ss = &s->pStaticSamplers[i];
		D3D12_STATIC_SAMPLER_DESC *ds = &samplers[i];

		ds->Filter = (D3D12_FILTER)ss->Filter;
		ds->AddressU = (D3D12_TEXTURE_ADDRESS_MODE)ss->AddressU;
		ds->AddressV = (D3D12_TEXTURE_ADDRESS_MODE)ss->AddressV;
		ds->AddressW = (D3D12_TEXTURE_ADDRESS_MODE)ss->AddressW;
		ds->MipLODBias = ss->MipLODBias;
		ds->MaxAnisotropy = ss->MaxAnisotropy;
		ds->ComparisonFunc = (D3D12_COMPARISON_FUNC)ss->ComparisonFunc;
		ds->BorderColor = (D3D12_STATIC_BORDER_COLOR)ss->BorderColor;
		ds->MinLOD = ss->MinLOD;
		ds->MaxLOD = ss->MaxLOD;
		ds->ShaderRegister = ss->ShaderRegister;
		ds->RegisterSpace = ss->RegisterSpace;
		ds->ShaderVisibility = (D3D12_SHADER_VISIBILITY)ss->ShaderVisibility;
	}

	umd_zero(&vd, sizeof(vd));
	vd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
	vd.Desc_1_1.NumParameters = s->NumParameters;
	vd.Desc_1_1.pParameters = params;
	vd.Desc_1_1.NumStaticSamplers = s->NumStaticSamplers;
	vd.Desc_1_1.pStaticSamplers = samplers;
	vd.Desc_1_1.Flags = (D3D12_ROOT_SIGNATURE_FLAGS)s->Flags;

	hr = umd12_inner_serialize_rootsig(&vd, &blob);
	if (SUCCEEDED(hr) && blob) {
		rs->hash = umd12_note_rootsig(ID3D10Blob_GetBufferPointer(blob),
					      ID3D10Blob_GetBufferSize(blob));
		hr = ID3D12Device_CreateRootSignature(
			dev->inner, args->NodeMask ? args->NodeMask : 1,
			ID3D10Blob_GetBufferPointer(blob), ID3D10Blob_GetBufferSize(blob),
			&IID_ID3D12RootSignature, (void **)&rs->inner);
		ID3D10Blob_Release(blob);
		if (SUCCEEDED(hr))
			umd12_tr_rs_made(rs, &vd.Desc_1_1);
	}
	umd_free(samplers);
	umd_free(ranges);
	umd_free(params);
	if (FAILED(hr))
		umd_logf("umd12 FAIL CreateRootSignature hr=%x rootsig %X parameters %u ranges %u "
			 "samplers %u flags %x",
			 (ULONG64)(ULONG)hr, rs->hash, (ULONG64)s->NumParameters, (ULONG64)total_ranges,
			 (ULONG64)s->NumStaticSamplers, (ULONG64)s->Flags);
	return umd12_ret("CreateRootSignature", hr);
}

static void APIENTRY destroy_rootsig12(D3D12DDI_HDEVICE h, D3D12DDI_HROOTSIGNATURE hrs)
{
	UMD12_ROOT_SIGNATURE *rs = hrs.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	umd12_tr_rs_gone(rs);
	if (rs && rs->inner) {
		ID3D12RootSignature_Release(rs->inner);
		rs->inner = NULL;
	}
}

// --- Pipeline States ---

static SIZE_T APIENTRY calc_pso_size12(D3D12DDI_HDEVICE h,
				       const D3D12DDIARG_CREATE_PIPELINE_STATE_0010 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_PIPELINE_STATE);
}

// The runtime takes one failure from this call, E_OUTOFMEMORY, and hands it to
// the program. For any other it removes the device, as a test program saw, and
// a program loses everything over one pipeline. So a pipeline that can't be
// made is reported that way, and the log has the real error.
static HRESULT pso_ret(HRESULT hr)
{
	umd12_ret("CreatePipelineState", hr);
	return FAILED(hr) && hr != DXGI_ERROR_DEVICE_REMOVED ? E_OUTOFMEMORY : hr;
}

HRESULT APIENTRY umd12_create_pso(D3D12DDI_HDEVICE h,
				     const D3D12DDIARG_CREATE_PIPELINE_STATE_0010 *args,
				     D3D12DDI_HPIPELINESTATE hpso, D3D12DDI_HRTPIPELINESTATE hrt)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_PIPELINE_STATE *pso = hpso.pDrvPrivate;
	UMD12_ROOT_SIGNATURE *rs;
	UMD12_SHADER *cs, *vs, *ps, *gs, *hs, *ds;
	HRESULT hr;

	UNREFERENCED_PARAMETER(hrt);
	if (!pso || !args)
		return umd12_ret("CreatePipelineState", E_INVALIDARG);
	umd_zero(pso, sizeof(*pso));
	{
		// An inner error line left from an earlier call is not this one's.
		char stale[4];

		umd_inner_error_take(stale, sizeof(stale));
	}
	rs = args->hRootSignature.pDrvPrivate;
	cs = args->hComputeShader.pDrvPrivate;

	if (cs) {
		D3D12_COMPUTE_PIPELINE_STATE_DESC cd;

		umd_zero(&cd, sizeof(cd));
		cd.pRootSignature = rs ? rs->inner : NULL;
		cd.CS.pShaderBytecode = cs->dxbc;
		cd.CS.BytecodeLength = cs->bytes;
		cd.NodeMask = args->NodeMask;
		hr = ID3D12Device_CreateComputePipelineState(
			dev->inner, &cd, &IID_ID3D12PipelineState, (void **)&pso->inner);
		if (FAILED(hr)) {
			umd12_log_compute_fail(hr, rs, cs);
			if (umd12_standin_on())
				hr = umd12_standin_compute(dev, &cd, &pso->inner);
		} else
			umd12_log_compute_made(rs, cs);
		if (SUCCEEDED(hr))
			umd12_tr_pso_made(pso, rs, cs, NULL, NULL);
		return pso_ret(hr);
	}

	{
		D3D12_GRAPHICS_PIPELINE_STATE_DESC gd;
		D3D12_INPUT_ELEMENT_DESC elems[UMD12_MOST_ELEMENTS];
		char elem_names[UMD12_MOST_ELEMENTS][32];
		UMD12_BLEND_STATE *bs = args->hBlendState.pDrvPrivate;
		UMD12_RASTERIZER_STATE *rast = args->hRasterizerState.pDrvPrivate;
		UMD12_DEPTH_STENCIL_STATE *dss = args->hDepthStencilState.pDrvPrivate;
		UMD12_ELEMENT_LAYOUT *el = args->hElementLayout.pDrvPrivate;
		UINT i;

		umd_zero(&gd, sizeof(gd));
		vs = args->hVertexShader.pDrvPrivate;
		ps = args->hPixelShader.pDrvPrivate;
		gs = args->hGeometryShader.pDrvPrivate;
		hs = args->hHullShader.pDrvPrivate;
		ds = args->hDomainShader.pDrvPrivate;

		gd.pRootSignature = rs ? rs->inner : NULL;
		if (vs && vs->dxbc) {
			gd.VS.pShaderBytecode = vs->dxbc;
			gd.VS.BytecodeLength = vs->bytes;
		}
		if (ps && ps->dxbc) {
			gd.PS.pShaderBytecode = ps->dxbc;
			gd.PS.BytecodeLength = ps->bytes;
		}
		if (gs && gs->dxbc) {
			gd.GS.pShaderBytecode = gs->dxbc;
			gd.GS.BytecodeLength = gs->bytes;
		}
		if (hs && hs->dxbc) {
			gd.HS.pShaderBytecode = hs->dxbc;
			gd.HS.BytecodeLength = hs->bytes;
		}
		if (ds && ds->dxbc) {
			gd.DS.pShaderBytecode = ds->dxbc;
			gd.DS.BytecodeLength = ds->bytes;
		}
		if (bs)
			gd.BlendState = bs->desc;
		gd.SampleMask = args->SampleMask;
		if (rast)
			gd.RasterizerState = rast->desc;
		if (dss)
			gd.DepthStencilState = dss->desc;
		if (el && el->count) {
			for (i = 0; i < el->count && i < UMD12_MOST_ELEMENTS; i++) {
				elems[i] = el->elements[i];
				if (vs && vs->dxbc &&
				    lookup_vs_input_semantic(vs->dxbc, vs->bytes,
							     el->input_regs[i], elem_names[i],
							     sizeof(elem_names[i]),
							     &elems[i].SemanticIndex))
					elems[i].SemanticName = elem_names[i];
			}
			gd.InputLayout.NumElements = el->count;
			gd.InputLayout.pInputElementDescs = elems;
		}
		gd.IBStripCutValue = (D3D12_INDEX_BUFFER_STRIP_CUT_VALUE)args->IBStripCutValue;
		gd.PrimitiveTopologyType = (D3D12_PRIMITIVE_TOPOLOGY_TYPE)args->PrimitiveTopologyType;
		gd.NumRenderTargets = args->NumRenderTargets;
		for (i = 0; i < 8; i++)
			gd.RTVFormats[i] = args->RTVFormats[i];
		gd.DSVFormat = args->DSVFormat;
		gd.SampleDesc = args->SampleDesc;
		if (!gd.SampleDesc.Count)
			gd.SampleDesc.Count = 1;
		gd.NodeMask = args->NodeMask;

		LONG64 start = umd12_timeline_on ? umd12_now() : 0;
		hr = ID3D12Device_CreateGraphicsPipelineState(
			dev->inner, &gd, &IID_ID3D12PipelineState, (void **)&pso->inner);
		if (start)
			umd_logf("umd12 pipeline v=1 qpc=%u dur=%u ps=%X vs=%X hr=%x",
				 start, umd12_now() - start, ps ? ps->hash : 0, vs ? vs->hash : 0, (ULONG)hr);
		{
			const UMD12_SHADER *const stages[5] = { vs, ps, gs, hs, ds };

			if (FAILED(hr)) {
				umd12_log_graphics_fail(hr, &gd, rs, stages);
				// (no stand-in for conservative rasterization: it
				// would leave pixels out unseen)
				if (umd12_standin_on() && !gd.RasterizerState.ConservativeRaster)
					hr = umd12_standin_graphics(dev, &gd, &pso->inner);
			} else
				umd12_log_graphics_made(rs, stages);
			if (SUCCEEDED(hr))
				umd12_tr_pso_made(pso, rs, NULL, &gd, stages);
		}
		return pso_ret(hr);
	}
}

static void APIENTRY destroy_pso12(D3D12DDI_HDEVICE h, D3D12DDI_HPIPELINESTATE hpso)
{
	UMD12_PIPELINE_STATE *pso = hpso.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	umd12_tr_pso_gone(pso);
	if (pso && pso->inner) {
		ID3D12PipelineState_Release(pso->inner);
		pso->inner = NULL;
	}
}

void umd12_fill_state_funcs(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f)
{
	f->pfnCalcPrivateElementLayoutSize = calc_layout_size12;
	f->pfnCreateElementLayout = create_layout12;
	f->pfnDestroyElementLayout = destroy_layout12;

	f->pfnCalcPrivateBlendStateSize = calc_blend_size12;
	f->pfnCreateBlendState = create_blend12;
	f->pfnDestroyBlendState = destroy_blend12;

	f->pfnCalcPrivateDepthStencilStateSize = calc_ds_size12;
	f->pfnCreateDepthStencilState = create_ds12;
	f->pfnDestroyDepthStencilState = destroy_ds12;

	f->pfnCalcPrivateRasterizerStateSize = calc_rs_size12;
	f->pfnCreateRasterizerState = create_rs12;
	f->pfnDestroyRasterizerState = destroy_rs12;

	f->pfnCalcPrivateShaderSize = calc_shader_size12;
	f->pfnCreateVertexShader = create_vs12;
	f->pfnCreatePixelShader = create_ps12;
	f->pfnCreateGeometryShader = create_gs12;
	f->pfnCreateComputeShader = create_cs12;
	f->pfnCalcPrivateTessellationShaderSize = calc_shader_size12;
	f->pfnCreateHullShader = create_hull12;
	f->pfnCreateDomainShader = create_domain12;
	f->pfnDestroyShader = destroy_shader12;

	f->pfnCalcPrivateRootSignatureSize = calc_rootsig_size12;
	f->pfnCreateRootSignature = create_rootsig12;
	f->pfnDestroyRootSignature = destroy_rootsig12;

	f->pfnCalcPrivatePipelineStateSize = calc_pso_size12;
	f->pfnCreatePipelineState = umd12_create_pso;
	f->pfnDestroyPipelineState = destroy_pso12;
}
