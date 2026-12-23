// SPDX-License-Identifier: MIT
//
// d3d12multi[-x64].exe [warp] [time [MAX] [LIVE] [PASSES]]
//
// ExecuteIndirect of many draws. The images of ExecuteIndirect are held
// against those of the same draws made one by one: with and without a count
// buffer and indices, a count above MaxCommandCount, arguments copied on the
// GPU just before, several calls in one pass, more commands than one record
// of the driver takes, commands further apart than it takes, and arguments
// and a count that a draw of the same pass writes. "time" prints how long PASSES passes of MAX
// commands with LIVE of them counted take. RUXN_MULTI_DRAW=0 in the
// environment is the driver's older way.
#include "d3d12util.h"
#include <d3dcompiler.h>

enum { SIDE = 256, PITCH = 1024, MOST = 300000, INDICES = 600, IDS = 1u << 21 };
enum { ARGS_BYTES = MOST * 32, STALE = ARGS_BYTES / 2, COUNT_AT = ARGS_BYTES - 16 };

struct draw { UINT words[5]; };

struct test {
	struct ctx c;
	ID3D12RootSignature *rs, *write_rs;
	ID3D12PipelineState *pso, *write_pso;
	ID3D12CommandSignature *sig[2];		// draw, indexed draw
	ID3D12Resource *args, *moved, *count, *index, *ids, *target, *back;
	ID3D12DescriptorHeap *heap;
	BYTE *args_cpu;
	UINT *count_cpu;
};

static UINT hash(UINT x)
{
	x = (x ^ 61) ^ (x >> 16);
	x *= 9;
	x ^= x >> 4;
	x *= 0x27d4eb2d;
	return x ^ x >> 15;
}

static int shader(const char *text, const char *profile, ID3DBlob **out)
{
	ID3DBlob *error = NULL;
	HRESULT hr = D3DCompile(text, strlen(text), NULL, NULL, NULL, "main", profile, 0, 0, out, &error);

	if (error) {
		printf("%s\n", (char *)ID3D10Blob_GetBufferPointer(error));
		ID3D10Blob_Release(error);
	}
	CHECK(profile, hr);
	return 0;
}

static struct draw make(UINT i, BOOL indexed, UINT seed)
{
	UINT h = hash(i * 31 + seed);
	struct draw d = { { h % 13 ? 3 * (1 + h % 5) : 0, h % 7 ? 1 + (h >> 8) % 3 : 0, (h >> 12) % 64, 0, 0 } };

	if (indexed) {
		d.words[3] = (h >> 20) % 16;
		d.words[4] = i * 4 + seed;
	} else {
		d.words[3] = i * 4 + seed;
	}
	return d;
}

static int root_signature(struct test *t, const D3D12_ROOT_SIGNATURE_DESC *desc, ID3D12RootSignature **out)
{
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC rd = { .Version = D3D_ROOT_SIGNATURE_VERSION_1_0, .Desc_1_0 = *desc };
	ID3DBlob *blob = NULL, *err = NULL;

	CHECK("SerializeRootSignature", util_serialize_rs(&rd, &blob, &err));
	CHECK("root signature", ID3D12Device_CreateRootSignature(t->c.dev, 0, ID3D10Blob_GetBufferPointer(blob),
		ID3D10Blob_GetBufferSize(blob), &IID_ID3D12RootSignature, (void **)out));
	return 0;
}

static int signature(struct test *t, BOOL indexed, UINT stride, ID3D12CommandSignature **out)
{
	D3D12_INDIRECT_ARGUMENT_DESC a = { .Type = indexed ? D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED :
							     D3D12_INDIRECT_ARGUMENT_TYPE_DRAW };
	D3D12_COMMAND_SIGNATURE_DESC sd = { stride, 1, &a, 0 };

	CHECK("command signature", ID3D12Device_CreateCommandSignature(t->c.dev, &sd, NULL,
		&IID_ID3D12CommandSignature, (void **)out));
	return 0;
}

static int setup(struct test *t, const char *mode)
{
	static const char *vertex =
		"void main(uint v:SV_VertexID, uint id:ID, out float4 c:COLOR, out float4 p:SV_Position) {"
		" uint h=id*2654435761u, k=v*747796405u; float2 o=float2(h&1023,(h>>10)&1023)/512-1;"
		" p=float4(o+(float2(k&255,(k>>8)&255)/128-1)*0.05,0.5,1);"
		" c=float4(id&255,(id>>8)&255,(v&15)*16,255)/255; }";
	static const char *pixel = "float4 main(float4 c:COLOR):SV_Target0{return c;}";
	// Copies one command a pixel, and the count.
	static const char *whole =
		"float4 main(uint v:SV_VertexID):SV_Position{return float4(float(v&1)*4-1,float(v>>1)*4-1,0.5,1);}";
	static const char *writer =
		"cbuffer c:register(b0){uint most,stride,count_at,count;} ByteAddressBuffer from:register(t0);"
		" RWByteAddressBuffer to:register(u1);"
		" float4 main(float4 p:SV_Position):SV_Target0 { uint i=uint(p.y)*256+uint(p.x);"
		" if(i<most){ to.Store4(i*stride,from.Load4(i*stride));"
		" if(stride>=20) to.Store(i*stride+16,from.Load(i*stride+16)); }"
		" if(i==0) to.Store(count_at,count); return 0; }";
	D3D12_ROOT_PARAMETER params[3] = {
		{ .ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, .Constants = { 0, 0, 4 } },
		{ .ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV, .Descriptor = { 0, 0 } },
		{ .ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV, .Descriptor = { 1, 0 } } };
	D3D12_ROOT_SIGNATURE_DESC draws = { .Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };
	D3D12_ROOT_SIGNATURE_DESC writes = { .NumParameters = 3, .pParameters = params };
	D3D12_INPUT_ELEMENT_DESC in = { "ID", 0, DXGI_FORMAT_R32_UINT, 0, 0,
					D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA, 1 };
	D3D12_GRAPHICS_PIPELINE_STATE_DESC p = { 0 };
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	D3D12_RESOURCE_DESC td = { .Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D, .Width = SIDE, .Height = SIDE,
		.DepthOrArraySize = 1, .MipLevels = 1, .Format = DXGI_FORMAT_R8G8B8A8_UNORM, .SampleDesc = { 1, 0 },
		.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET };
	D3D12_RANGE none = { 0, 0 };
	ID3DBlob *vs, *ps, *write_vs, *write_ps;
	UINT *u;
	UINT i;

	if (util_open(mode, D3D_FEATURE_LEVEL_11_0, &t->c) || shader(vertex, "vs_5_0", &vs) ||
	    shader(pixel, "ps_5_0", &ps) || shader(whole, "vs_5_0", &write_vs) ||
	    shader(writer, "ps_5_0", &write_ps) || root_signature(t, &draws, &t->rs) ||
	    root_signature(t, &writes, &t->write_rs))
		return 1;
	p.pRootSignature = t->rs;
	p.VS = (D3D12_SHADER_BYTECODE){ ID3D10Blob_GetBufferPointer(vs), ID3D10Blob_GetBufferSize(vs) };
	p.PS = (D3D12_SHADER_BYTECODE){ ID3D10Blob_GetBufferPointer(ps), ID3D10Blob_GetBufferSize(ps) };
	p.InputLayout = (D3D12_INPUT_LAYOUT_DESC){ &in, 1 };
	p.SampleMask = UINT_MAX;
	p.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	p.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	p.RasterizerState.DepthClipEnable = TRUE;
	p.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	p.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	p.NumRenderTargets = 1;
	p.RTVFormats[0] = td.Format;
	p.SampleDesc.Count = 1;
	CHECK("pipeline", ID3D12Device_CreateGraphicsPipelineState(t->c.dev, &p, &IID_ID3D12PipelineState,
								   (void **)&t->pso));
	p.pRootSignature = t->write_rs;
	p.VS = (D3D12_SHADER_BYTECODE){ ID3D10Blob_GetBufferPointer(write_vs), ID3D10Blob_GetBufferSize(write_vs) };
	p.PS = (D3D12_SHADER_BYTECODE){ ID3D10Blob_GetBufferPointer(write_ps), ID3D10Blob_GetBufferSize(write_ps) };
	p.InputLayout = (D3D12_INPUT_LAYOUT_DESC){ 0 };
	p.BlendState.RenderTarget[0].RenderTargetWriteMask = 0;
	CHECK("writing pipeline", ID3D12Device_CreateGraphicsPipelineState(t->c.dev, &p, &IID_ID3D12PipelineState,
									   (void **)&t->write_pso));
	for (i = 0; i < 2; i++)
		if (signature(t, i, i ? 20 : 32, &t->sig[i]))
			return 1;
	if (util_buffer(&t->c, &util_upload_heap, ARGS_BYTES, 0, D3D12_RESOURCE_STATE_GENERIC_READ, &t->args) ||
	    util_buffer(&t->c, &util_default_heap, ARGS_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_COPY_DEST, &t->moved) ||
	    util_buffer(&t->c, &util_upload_heap, 256, 0, D3D12_RESOURCE_STATE_GENERIC_READ, &t->count) ||
	    util_buffer(&t->c, &util_upload_heap, INDICES * 2, 0, D3D12_RESOURCE_STATE_GENERIC_READ, &t->index) ||
	    util_buffer(&t->c, &util_upload_heap, IDS * 4ull, 0, D3D12_RESOURCE_STATE_GENERIC_READ, &t->ids) ||
	    util_buffer(&t->c, &util_readback_heap, PITCH * SIDE * 2, 0, D3D12_RESOURCE_STATE_COPY_DEST, &t->back))
		return 1;
	CHECK("map", ID3D12Resource_Map(t->args, 0, &none, (void **)&t->args_cpu));
	CHECK("map", ID3D12Resource_Map(t->count, 0, &none, (void **)&t->count_cpu));
	CHECK("map", ID3D12Resource_Map(t->ids, 0, &none, (void **)&u));
	for (i = 0; i < IDS; i++)
		u[i] = i;
	CHECK("map", ID3D12Resource_Map(t->index, 0, &none, (void **)&u));
	for (i = 0; i < INDICES; i++)
		((USHORT *)u)[i] = (USHORT)(hash(i) % 200);
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(t->c.dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&t->heap));
	CHECK("target", ID3D12Device_CreateCommittedResource(t->c.dev, &util_default_heap, 0, &td,
		D3D12_RESOURCE_STATE_RENDER_TARGET, NULL, &IID_ID3D12Resource, (void **)&t->target));
	ID3D12Device_CreateRenderTargetView(t->c.dev, t->target, NULL,
					    ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(t->heap));
	return 0;
}

static void draw_state(struct test *t, ID3D12GraphicsCommandList *cl)
{
	D3D12_VERTEX_BUFFER_VIEW vb = { ID3D12Resource_GetGPUVirtualAddress(t->ids), IDS * 4, 4 };
	D3D12_INDEX_BUFFER_VIEW ib = { ID3D12Resource_GetGPUVirtualAddress(t->index), INDICES * 2, DXGI_FORMAT_R16_UINT };

	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, t->rs);
	ID3D12GraphicsCommandList_SetPipelineState(cl, t->pso);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_IASetVertexBuffers(cl, 0, 1, &vb);
	ID3D12GraphicsCommandList_IASetIndexBuffer(cl, &ib);
}

static void begin(struct test *t, ID3D12GraphicsCommandList *cl)
{
	static const float clear[4] = { 0.25f, 0.5f, 0.75f, 1 };
	D3D12_CPU_DESCRIPTOR_HANDLE rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(t->heap);
	D3D12_VIEWPORT vp = { 0, 0, SIDE, SIDE, 0, 1 };
	D3D12_RECT all = { 0, 0, SIDE, SIDE };

	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &all);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, clear, 0, NULL);
	draw_state(t, cl);
}

// In the pass begin() began: a draw whose pixels write the commands and the
// count into moved, which has others until then.
static void write_args(struct test *t, ID3D12GraphicsCommandList *cl, UINT most, UINT stride, UINT count)
{
	UINT constants[4] = { most, stride, COUNT_AT, count };

	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, t->write_rs);
	ID3D12GraphicsCommandList_SetPipelineState(cl, t->write_pso);
	ID3D12GraphicsCommandList_SetGraphicsRoot32BitConstants(cl, 0, 4, constants, 0);
	ID3D12GraphicsCommandList_SetGraphicsRootShaderResourceView(cl, 1, ID3D12Resource_GetGPUVirtualAddress(t->args));
	ID3D12GraphicsCommandList_SetGraphicsRootUnorderedAccessView(cl, 2,
								     ID3D12Resource_GetGPUVirtualAddress(t->moved));
	ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
	util_transition(cl, t->moved, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
	draw_state(t, cl);
}

static void copy_out(struct test *t, ID3D12GraphicsCommandList *cl, UINT image)
{
	D3D12_TEXTURE_COPY_LOCATION dst = { .pResource = t->back, .Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
		.PlacedFootprint = { image * PITCH * SIDE, { DXGI_FORMAT_R8G8B8A8_UNORM, SIDE, SIDE, 1, PITCH } } };
	D3D12_TEXTURE_COPY_LOCATION src = { .pResource = t->target, .Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX };

	util_transition(cl, t->target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	util_transition(cl, t->target, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

enum source { UPLOADED, COPIED, WRITTEN };

struct shape {
	const char *name;
	BOOL indexed, counted;
	enum source source;
	UINT max, count, calls, stride;		// stride 0: the usual one
};

static int check(struct test *t, const struct shape *s)
{
	UINT stride = s->stride ? s->stride : s->indexed ? 20 : 32;
	UINT live = s->counted && s->count < s->max ? s->count : s->max;
	UINT i, k, x, bad = 0, drawn = 0;
	ID3D12CommandSignature *sig = t->sig[s->indexed];
	ID3D12Resource *args = s->source == UPLOADED ? t->args : t->moved;
	ID3D12Resource *count = s->source == WRITTEN ? t->moved : t->count;
	const BYTE *back;

	if (s->stride && signature(t, s->indexed, stride, &sig))
		return 1;
	for (i = 0; i < s->max * s->calls; i++) {
		struct draw d = make(i, s->indexed, 7);

		memcpy(t->args_cpu + (SIZE_T)i * stride, &d, s->indexed ? 20 : 16);
		if (s->source == WRITTEN) {
			d = make(i, s->indexed, 99);
			memcpy(t->args_cpu + STALE + (SIZE_T)i * stride, &d, s->indexed ? 20 : 16);
		}
	}
	t->count_cpu[3] = s->count;
	t->count_cpu[4] = s->count / 3;		// what a written count is before
	for (i = 0; i < 2; i++) {
		ID3D12CommandAllocator *alloc;
		ID3D12GraphicsCommandList *cl;

		if (util_list(&t->c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
			return 1;
		if (i && s->source != UPLOADED) {
			ID3D12GraphicsCommandList_CopyBufferRegion(cl, t->moved, 0, t->args,
								   s->source == WRITTEN ? STALE : 0,
								   (UINT64)s->max * s->calls * stride);
			ID3D12GraphicsCommandList_CopyBufferRegion(cl, t->moved, COUNT_AT, t->count, 16, 4);
			util_transition(cl, t->moved, D3D12_RESOURCE_STATE_COPY_DEST,
					s->source == WRITTEN ? D3D12_RESOURCE_STATE_UNORDERED_ACCESS :
							       D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
		}
		begin(t, cl);
		if (i && s->source == WRITTEN)
			write_args(t, cl, s->max * s->calls, stride, s->count);
		for (k = 0; k < s->calls; k++) {
			if (i) {
				ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, s->max, args,
					(UINT64)k * s->max * stride, s->counted ? count : NULL,
					!s->counted ? 0 : s->source == WRITTEN ? COUNT_AT : 12);
				continue;
			}
			for (x = 0; x < live; x++) {
				struct draw d = make(k * s->max + x, s->indexed, 7);
				const UINT *w = d.words;

				if (!w[0] || !w[1])
					continue;
				if (s->indexed)
					ID3D12GraphicsCommandList_DrawIndexedInstanced(cl, w[0], w[1], w[2],
										       (INT)w[3], w[4]);
				else
					ID3D12GraphicsCommandList_DrawInstanced(cl, w[0], w[1], w[2], w[3]);
			}
		}
		copy_out(t, cl, i);
		if (i && s->source != UPLOADED)
			util_transition(cl, t->moved, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
					D3D12_RESOURCE_STATE_COPY_DEST);
		if (util_run(&t->c, cl))
			return 1;
		ID3D12GraphicsCommandList_Release(cl);
		ID3D12CommandAllocator_Release(alloc);
	}
	CHECK("device after the draws", ID3D12Device_GetDeviceRemovedReason(t->c.dev));
	CHECK("map", ID3D12Resource_Map(t->back, 0, NULL, (void **)&back));
	for (i = 0; i < SIDE * SIDE; i++) {
		UINT a = ((const UINT *)back)[i], b = ((const UINT *)(back + PITCH * SIDE))[i];

		bad += a != b;
		drawn += a != 0xffbf8040u;
	}
	ID3D12Resource_Unmap(t->back, 0, NULL);
	if (s->stride)
		ID3D12CommandSignature_Release(sig);
	printf("%-36s %u of %u pixels differ, %u drawn: %s\n", s->name, bad, SIDE * SIDE, drawn,
	       bad || (live && !drawn) ? "FAIL" : "ok");
	return bad || (live && !drawn);
}

static int timing(struct test *t, UINT max, UINT live, UINT passes)
{
	LARGE_INTEGER f, a, b, r;
	UINT i, k;

	if (max > MOST || !passes)
		return 2;
	for (i = 0; i < max; i++) {
		struct draw d = make(i, TRUE, 7);

		memcpy(t->args_cpu + (SIZE_T)i * 20, &d, 20);
	}
	t->count_cpu[3] = live;
	QueryPerformanceFrequency(&f);
	for (k = 0; k < 8; k++) {
		ID3D12CommandAllocator *alloc;
		ID3D12GraphicsCommandList *cl;

		if (util_list(&t->c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
			return 1;
		QueryPerformanceCounter(&a);
		for (i = 0; i < passes; i++) {
			begin(t, cl);
			ID3D12GraphicsCommandList_ExecuteIndirect(cl, t->sig[1], max, t->args, 0, t->count, 12);
			copy_out(t, cl, 0);
		}
		QueryPerformanceCounter(&r);
		if (util_run(&t->c, cl))
			return 1;
		QueryPerformanceCounter(&b);
		printf("%u passes of %u commands, %u counted: recording %.2f ms, to the fence %.2f ms\n", passes, max,
		       live, (r.QuadPart - a.QuadPart) * 1e3 / f.QuadPart, (b.QuadPart - a.QuadPart) * 1e3 / f.QuadPart);
		ID3D12GraphicsCommandList_Release(cl);
		ID3D12CommandAllocator_Release(alloc);
	}
	return 0;
}

int main(int argc, char **argv)
{
	static const struct shape shapes[] = {
		{ "a few draws", FALSE, FALSE, UPLOADED, 8, 0, 1, 0 },
		{ "draws, no count", FALSE, FALSE, UPLOADED, 3000, 0, 1, 0 },
		{ "indexed draws, no count", TRUE, FALSE, UPLOADED, 3000, 0, 1, 0 },
		{ "draws, counted", FALSE, TRUE, UPLOADED, 5000, 1700, 1, 0 },
		{ "indexed draws, counted", TRUE, TRUE, UPLOADED, 5000, 1700, 1, 0 },
		{ "a count above the most", TRUE, TRUE, UPLOADED, 2000, 9000, 1, 0 },
		{ "a count of none", TRUE, TRUE, UPLOADED, 2000, 0, 1, 0 },
		{ "arguments copied before", TRUE, TRUE, COPIED, 5000, 1700, 1, 0 },
		{ "twelve calls in a pass", TRUE, TRUE, UPLOADED, 2500, 900, 12, 0 },
		{ "more than one record takes", TRUE, TRUE, UPLOADED, 280000, 266000, 1, 0 },
		{ "4096 bytes apart", FALSE, FALSE, UPLOADED, 1000, 0, 1, 4096 },
		{ "8192 bytes apart", FALSE, FALSE, UPLOADED, 32, 0, 1, 8192 },
		{ "8192 bytes apart, indexed, counted", TRUE, TRUE, UPLOADED, 1000, 700, 1, 8192 },
		{ "written in the pass, a few", FALSE, FALSE, WRITTEN, 8, 0, 1, 0 },
		{ "written in the pass, no count", FALSE, FALSE, WRITTEN, 3000, 0, 1, 0 },
		{ "written in the pass, counted", TRUE, TRUE, WRITTEN, 5000, 1700, 1, 0 },
		{ "written in the pass, six calls", TRUE, TRUE, WRITTEN, 2500, 900, 6, 0 },
	};
	static struct test t;
	int at = 1, bad = 0;
	const char *mode = "system";
	UINT i;

	setvbuf(stdout, NULL, _IONBF, 0);
	if (argc > at && !strcmp(argv[at], "warp")) {
		mode = "warp";
		at++;
	}
	if (setup(&t, mode))
		return 1;
	if (argc > at && !strcmp(argv[at], "time"))
		return timing(&t, argc > at + 1 ? (UINT)atoi(argv[at + 1]) : 240000,
			      argc > at + 2 ? (UINT)atoi(argv[at + 2]) : 100000,
			      argc > at + 3 ? (UINT)atoi(argv[at + 3]) : 7);
	for (i = 0; i < ARRAYSIZE(shapes); i++)
		bad |= check(&t, &shapes[i]);
	util_debug_print(&t.c);
	printf("d3d12multi %s\n", bad ? "FAIL" : "PASS");
	return bad;
}
