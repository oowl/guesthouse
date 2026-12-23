// SPDX-License-Identifier: MIT
//
// Conservative rasterization against a reference counted on the CPU: 64
// triangles (large, thin, smaller than a pixel, in perspective, cut by the
// near plane and on pixel corners), each in a tile of its own, drawn by
// DrawInstanced, DrawIndexedInstanced, ExecuteIndirect with a count buffer,
// ExecuteIndirect with a root constant per command, through a geometry
// shader and at four samples a pixel. Every pixel a triangle touches must be
// drawn, none more than half a pixel away, and the values must be the
// triangle's plane equation there. Two triangles of Microsoft's own tests
// come first. Then a shader with a rasterizer-ordered view, as programs use to
// fill a grid of voxels, a pipeline that can't be made (with tessellation),
// which must not cost the program its device, long indexed strips with cuts
// against the same triangles in a list, and a list with adjacency, whose draw
// this driver leaves out.
//
// d3d12conservative[-x64].exe [warp|dxmt]
#include "d3d12util.h"
#include <d3dcompiler.h>
#include <math.h>

enum { TILE = 32, TILES = 8, WHOLE = TILE * TILES, COUNT = TILES * TILES };
enum { DRAW, INDEXED, INDIRECT, INDIRECT_ROOT, GEOMETRY, SAMPLES4, WAYS };
static const char *const way_names[WAYS] = { "draw", "indexed", "indirect", "indirect+root", "geometry", "4 samples" };

struct vertex {
	float pos[4], a, f;
};
struct point {
	double x, y;
};

static struct vertex tri[COUNT * 3];

static const char hlsl[] =
	"cbuffer K : register(b0) { float k; };\n"
	"struct V { float4 p : SV_Position; float a : A; noperspective float b : B; nointerpolation float f : F; };\n"
	"V vs(float4 p : POSITION, float a : A, float f : F) { V o; o.p = p; o.a = a; o.b = a; o.f = f; return o; }\n"
	"[maxvertexcount(3)] void gs(triangle V v[3], inout TriangleStream<V> s) {\n"
	"  for (int i = 0; i < 3; i++) s.Append(v[i]); }\n"
	"float4 ps(V v, uint c : SV_Coverage, bool front : SV_IsFrontFace) : SV_Target {\n"
	"  return float4(v.a, v.b, v.p.z, c * 4 + (front ? 2 : 0) + (v.f == 1 ? 1 : 0) + 64 * k); }\n";

// Every layer covers the target and does v = v * 3 + layer, slowly and at a
// speed of its own. Any other order, or a pixel drawn twice, gives another
// result.
static const char ordered_hlsl[] =
	"RasterizerOrderedTexture2D<uint> grid : register(u1);\n"
	"void vs(uint id : SV_VertexID, out float4 p : SV_Position, out nointerpolation uint layer : LAYER) {\n"
	"  uint k = id % 3; p = float4(k == 2 ? 3 : -1, k == 1 ? 3 : -1, 0, 1); layer = id / 3; }\n"
	"float4 ps(float4 p : SV_Position, nointerpolation uint layer : LAYER) : SV_Target {\n"
	"  uint2 at = uint2(p.xy); uint v = grid[at], y = v, n = (layer * 13 + at.x * 5 + at.y) % 200;\n"
	"  for (uint k = 0; k < n; k++) y = y * 1664525 + 1013904223;\n"
	"  grid[at] = v * 3 + layer + (y == 12345 ? 1 : 0); return layer / 64.0; }\n";

static const char tessellation_hlsl[] =
	"struct C { float4 p : SV_Position; };\n"
	"struct F { float e[3] : SV_TessFactor; float i : SV_InsideTessFactor; };\n"
	"C vs(uint id : SV_VertexID) { C o; o.p = float4(id & 1, id >> 1, 0, 1); return o; }\n"
	"F fs() { F f; f.e[0] = f.e[1] = f.e[2] = f.i = 2; return f; }\n"
	"[domain(\"tri\")] [partitioning(\"integer\")] [outputtopology(\"triangle_cw\")] [outputcontrolpoints(3)]\n"
	"[patchconstantfunc(\"fs\")] C hs(InputPatch<C, 3> p, uint i : SV_OutputControlPointID) { return p[i]; }\n"
	"[domain(\"tri\")] C ds(F f, float3 u : SV_DomainLocation, const OutputPatch<C, 3> p) {\n"
	"  C o; o.p = p[0].p * u.x + p[1].p * u.y + p[2].p * u.z; return o; }\n"
	"float4 ps() : SV_Target { return 1; }\n";

// A vertex's place in the rows of strips() from its index alone. The number of
// a triangle and the side it shows are what a strip can get wrong.
static const char strip_hlsl[] =
	"float4 vs(uint id : SV_VertexID) : SV_Position {\n"
	"  float2 at = float2(3.37 + (id % 100) * 3.03, 3.41 + (id / 100) * 7.07 + (id & 1) * 5.13);\n"
	"  return float4(at.x / 128 - 1, 1 - at.y / 128, 0.5, 1); }\n"
	"float4 ps(float4 p : SV_Position, uint id : SV_PrimitiveID, bool front : SV_IsFrontFace) : SV_Target {\n"
	"  return float4(id, front ? 2 : 1, 0, 1); }\n";

static int shader_from(const char *text, const char *entry, const char *profile, ID3DBlob **out)
{
	ID3DBlob *error = NULL;
	HRESULT hr = D3DCompile(text, strlen(text), NULL, NULL, NULL, entry, profile, 0, 0, out, &error);

	if (error) {
		if (FAILED(hr))
			printf("%s\n", (char *)ID3D10Blob_GetBufferPointer(error));
		ID3D10Blob_Release(error);
	}
	CHECK(entry, hr);
	return 0;
}

static int shader(const char *entry, const char *profile, ID3DBlob **out)
{
	return shader_from(hlsl, entry, profile, out);
}

// --- The reference ---

static unsigned seed = 1222;

static double rnd(double a, double b)
{
	seed = seed * 1664525u + 1013904223u;
	return a + (b - a) * ((seed >> 8) / 16777216.0);
}

static void put(struct vertex *v, double x, double y, double z, double w, int corner)
{
	v->pos[0] = (float)x;
	v->pos[1] = (float)y;
	v->pos[2] = (float)z;
	v->pos[3] = (float)w;
	v->a = (float)(1 << corner);
	v->f = (float)(corner + 1);
}

static void put_pixel(struct vertex *v, double x, double y, double z, double w, int corner)
{
	put(v, (x / TILE * 2 - 1) * w, (1 - y / TILE * 2) * w, z * w, w, corner);
}

static void make_triangles(void)
{
	int i, k;

	for (i = 0; i < COUNT; i++) {
		struct vertex *v = &tri[i * 3];
		double x = rnd(4, 28), y = rnd(4, 28), angle = rnd(0, 6.283), length = rnd(5, 24);

		for (k = 0; k < 3; k++) {
			switch (i % 6) {
			case 0:
				put_pixel(&v[k], rnd(-5, 37), rnd(-5, 37), rnd(0, 1), 1, k);
				break;
			case 1: // thin
				put_pixel(&v[k], x + (k == 1 ? length : k * length * .2) * cos(angle) - (k == 2) * .02 * sin(angle),
					  y + (k == 1 ? length : k * length * .2) * sin(angle) + (k == 2) * .02 * cos(angle),
					  .5, 1 + .1 * k, k);
				break;
			case 2: // smaller than a pixel
				put_pixel(&v[k], x + rnd(-.3, .3), y + rnd(-.3, .3), .5, 1, k);
				break;
			case 3:
				put_pixel(&v[k], rnd(-5, 37), rnd(-5, 37), rnd(.1, .9), exp(rnd(-1, 2)), k);
				break;
			case 4: { // from 1 to 3 in front of the near plane at .1, the third vertex behind the eye
				double z = k == 2 ? -rnd(.2, 1) : rnd(1, 3);

				put(&v[k], rnd(-1.5, 1.5), rnd(-1.5, 1.5), z * 1.001 - .1001, z, k);
				break;
			}
			default: // on pixel corners and centers
				put_pixel(&v[k], floor(rnd(1, 31)) + .5 * (k & 1), floor(rnd(1, 31)), .5, 1, k);
			}
		}
	}
}

static int cut(struct point *out, double (*in)[4], int n)
{
	double next[8][4];
	int plane, i, c, m;

	for (plane = 0; plane < 3; plane++) {
		for (i = m = 0; i < n; i++) {
			const double *a = in[i], *b = in[(i + 1) % n];
			double da = plane == 0 ? a[3] - 1e-6 : plane == 1 ? a[2] : a[3] - a[2];
			double db = plane == 0 ? b[3] - 1e-6 : plane == 1 ? b[2] : b[3] - b[2];

			if (da >= 0)
				memcpy(next[m++], a, sizeof(next[0]));
			if ((da >= 0) != (db >= 0)) {
				for (c = 0; c < 4; c++)
					next[m][c] = a[c] + (b[c] - a[c]) * (da / (da - db));
				m++;
			}
		}
		memcpy(in, next, sizeof(next[0]) * m);
		n = m;
	}
	for (i = 0; i < n; i++) {
		out[i].x = in[i][0];
		out[i].y = in[i][1];
		out[i].x = (in[i][0] / in[i][3] * .5 + .5);
		out[i].y = (.5 - in[i][1] / in[i][3] * .5);
	}
	return n;
}

// Whether the polygon touches the square of half size h around (x, y).
static BOOL touches(const struct point *p, int n, double x, double y, double h)
{
	double area = 0, low_x = 1e9, low_y = 1e9, high_x = -1e9, high_y = -1e9;
	int i;

	if (n < 3)
		return FALSE;
	for (i = 0; i < n; i++) {
		const struct point *a = &p[i], *b = &p[(i + 1) % n];

		area += (a->x - p[0].x) * (b->y - p[0].y) - (b->x - p[0].x) * (a->y - p[0].y);
		low_x = fmin(low_x, a->x);
		high_x = fmax(high_x, a->x);
		low_y = fmin(low_y, a->y);
		high_y = fmax(high_y, a->y);
	}
	if (x + h < low_x || x - h > high_x || y + h < low_y || y - h > high_y)
		return FALSE;
	for (i = 0; i < n; i++) {
		const struct point *a = &p[i], *b = &p[(i + 1) % n];
		double nx = area < 0 ? b->y - a->y : a->y - b->y, ny = area < 0 ? a->x - b->x : b->x - a->x;
		double size = fabs(nx) + fabs(ny);

		if (size > 1e-12 && ((x - a->x) * nx + (y - a->y) * ny) / size + h < 0)
			return FALSE;
	}
	return TRUE;
}

// The weights of the three vertices over w at a pixel, and how much they and
// their sum, 1 / w, change from one pixel to the next.
static void plane_at(const struct vertex *v, double x, double y, double q[3], double *slope, double *fall)
{
	double m[3][3], e[3][3], det, dx = 0, dy = 0;
	int i, k;

	for (i = 0; i < 3; i++) {
		m[i][0] = (v[i].pos[0] * .5 + .5 * v[i].pos[3]) * TILE;
		m[i][1] = (.5 * v[i].pos[3] - v[i].pos[1] * .5) * TILE;
		m[i][2] = v[i].pos[3];
	}
	for (i = 0; i < 3; i++)
		for (k = 0; k < 3; k++) {
			const double *a = m[(i + 1) % 3], *b = m[(i + 2) % 3];

			e[i][k] = a[(k + 1) % 3] * b[(k + 2) % 3] - a[(k + 2) % 3] * b[(k + 1) % 3];
		}
	det = e[0][0] * m[0][0] + e[0][1] * m[0][1] + e[0][2] * m[0][2];
	*slope = 0;
	for (i = 0; i < 3; i++) {
		q[i] = (e[i][0] * x + e[i][1] * y + e[i][2]) / det;
		*slope += (fabs(e[i][0]) + fabs(e[i][1])) / fabs(det) * 4 * fmax(1, fabs(v[i].pos[3]));
		dx += e[i][0] / det;
		dy += e[i][1] / det;
	}
	*fall = fabs(dx) + fabs(dy);
}

static int judge(const float *pixels, int way)
{
	int i, x, y, k, missing = 0, far_off = 0, value = 0, flags = 0, touched = 0;

	for (i = 0; i < COUNT; i++) {
		const struct vertex *v = &tri[i * 3];
		struct point p[8];
		double in[8][4], area = 0, least = 1e9;
		int n, tile_missing = missing;

		for (k = 0; k < 12; k++)
			in[k / 4][k % 4] = v[k / 4].pos[k % 4];
		n = cut(p, in, 3);
		for (k = 0; k < n; k++) {
			double q[3], slope, fall;

			p[k].x *= TILE;
			p[k].y *= TILE;
			plane_at(v, p[k].x, p[k].y, q, &slope, &fall);
			least = fmin(least, q[0] + q[1] + q[2]);
		}
		for (k = 0; k < n; k++)
			area += (p[k].x - p[0].x) * (p[(k + 1) % n].y - p[0].y) - (p[(k + 1) % n].x - p[0].x) * (p[k].y - p[0].y);
		if (n < 3 || fabs(area) < 1. / 256)
			continue; // may be left out
		for (y = 0; y < TILE; y++)
			for (x = 0; x < TILE; x++) {
				const float *o = &pixels[(((i / TILES) * TILE + y) * WHOLE + (i % TILES) * TILE + x) * 4];
				BOOL drawn = o[3] != 0;
				double q[3], slope, fall, r, want[3], tolerance;
				int flag = (way == SAMPLES4 ? 15 : 1) * 4 + (area > 0 ? 2 : 0) + 1 + 64 * (i % 8);

				touched += touches(p, n, x + .5, y + .5, .5 - 1e-5);
				missing += !drawn && touches(p, n, x + .5, y + .5, .5 - 1e-5);
				far_off += drawn && !touches(p, n, x + .5, y + .5, 1);
				if (!drawn)
					continue;
				flags += o[3] != flag;
				plane_at(v, x + .5, y + .5, q, &slope, &fall);
				r = q[0] + q[1] + q[2];
				// Not at the plane's horizon, and with more samples not where
				// it is less than a pixel away.
				if (r - (way == SAMPLES4 ? fall : 0) < least / 8)
					continue;
				want[0] = (q[0] + 2 * q[1] + 4 * q[2]) / r;
				want[1] = q[0] * v[0].pos[3] + 2 * q[1] * v[1].pos[3] + 4 * q[2] * v[2].pos[3];
				want[2] = q[0] * v[0].pos[2] + q[1] * v[1].pos[2] + q[2] * v[2].pos[2];
				tolerance = .01 * (1 + slope) * fmax(1, 1 / r) * (1 + fabs(want[0]) + fabs(want[1]));
				for (k = 0; k < 3; k++)
					value += !(fabs(o[k] - want[k]) < tolerance);
			}
		if (missing > tile_missing)
			printf("  %s: triangle %d (kind %d): %d pixels missing\n", way_names[way], i, i % 6, missing - tile_missing);
	}
	printf("%-14s touched %d, missing %d, too far %d, values off %d, flags off %d: %s\n", way_names[way], touched, missing,
	       far_off, value, flags, missing || far_off || value || flags ? "FAIL" : "ok");
	return missing || far_off || value || flags;
}

// --- Drawing ---

struct scene {
	struct ctx *c;
	ID3D12RootSignature *rs;
	ID3DBlob *vs, *gs, *ps;
	ID3D12Resource *vertices, *indices, *commands;
	ID3D12CommandSignature *draw_signature, *root_signature;
};

static D3D12_SHADER_BYTECODE code(ID3DBlob *b)
{
	return (D3D12_SHADER_BYTECODE){ ID3D10Blob_GetBufferPointer(b), ID3D10Blob_GetBufferSize(b) };
}

static HRESULT pipeline(struct scene *s, BOOL conservative, BOOL gs, UINT samples, ID3D12PipelineState **out)
{
	static const D3D12_INPUT_ELEMENT_DESC elements[3] = {
		{ "POSITION", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
		{ "A", 0, DXGI_FORMAT_R32_FLOAT, 0, 16, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
		{ "F", 0, DXGI_FORMAT_R32_FLOAT, 0, 20, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
	};
	D3D12_GRAPHICS_PIPELINE_STATE_DESC p;

	memset(&p, 0, sizeof(p));
	p.pRootSignature = s->rs;
	p.VS = code(s->vs);
	if (gs)
		p.GS = code(s->gs);
	p.PS = code(s->ps);
	p.InputLayout.pInputElementDescs = elements;
	p.InputLayout.NumElements = 3;
	p.SampleMask = UINT_MAX;
	p.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	p.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	p.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	p.RasterizerState.DepthClipEnable = TRUE;
	p.RasterizerState.ConservativeRaster = conservative ? D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON :
							      D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF;
	p.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	p.NumRenderTargets = 1;
	p.RTVFormats[0] = samples > 1 ? DXGI_FORMAT_R16G16B16A16_FLOAT : DXGI_FORMAT_R32G32B32A32_FLOAT;
	p.SampleDesc.Count = samples;
	return ID3D12Device_CreateGraphicsPipelineState(s->c->dev, &p, &IID_ID3D12PipelineState, (void **)out);
}

static float from_half(UINT16 h)
{
	int e = h >> 10 & 31;
	double m = (h & 1023) / 1024.;

	return (float)((h & 0x8000 ? -1 : 1) * (e == 31 ? INFINITY : e ? ldexp(1 + m, e - 15) : ldexp(m, -14)));
}

static int target(struct scene *s, UINT width, UINT samples, DXGI_FORMAT format, ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC rd;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = rd.Height = width;
	rd.DepthOrArraySize = rd.MipLevels = 1;
	rd.Format = format;
	rd.SampleDesc.Count = samples;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	CHECK("target", ID3D12Device_CreateCommittedResource(s->c->dev, &util_default_heap, 0, &rd,
							     D3D12_RESOURCE_STATE_RENDER_TARGET, NULL, &IID_ID3D12Resource,
							     (void **)out));
	return 0;
}

// Draws triangles first .. first + count - 1 into tiles, or one over the
// whole target, and reads the target back as four floats a pixel.
static int render(struct scene *s, ID3D12PipelineState *state, int way, UINT width, UINT count, float *pixels)
{
	static const float clear[4];
	UINT samples = way == SAMPLES4 ? 4 : 1, texel = samples > 1 ? 8 : 16, pitch = (width * texel + 255) & ~255u, i, x, y;
	DXGI_FORMAT format = samples > 1 ? DXGI_FORMAT_R16G16B16A16_FLOAT : DXGI_FORMAT_R32G32B32A32_FLOAT;
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	ID3D12Resource *color, *resolved = NULL, *from, *back;
	ID3D12DescriptorHeap *heap;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	D3D12_VERTEX_BUFFER_VIEW vb = { ID3D12Resource_GetGPUVirtualAddress(s->vertices), sizeof(tri), sizeof(tri[0]) };
	D3D12_INDEX_BUFFER_VIEW ib = { ID3D12Resource_GetGPUVirtualAddress(s->indices), COUNT * 3 * 2, DXGI_FORMAT_R16_UINT };
	D3D12_TEXTURE_COPY_LOCATION dst, src;
	BYTE *data;

	if (target(s, width, samples, format, &color) || (samples > 1 && target(s, width, 1, format, &resolved)) ||
	    util_buffer(s->c, &util_readback_heap, pitch * width, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(s->c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(s->c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateRenderTargetView(s->c->dev, color, NULL, rtv);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, clear, 0, NULL);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, s->rs);
	ID3D12GraphicsCommandList_SetPipelineState(cl, state);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_IASetVertexBuffers(cl, 0, 1, &vb);
	ID3D12GraphicsCommandList_IASetIndexBuffer(cl, &ib);
	for (i = 0; i < count; i++) {
		UINT tile = count > 1 ? TILE : width;
		D3D12_VIEWPORT vp = { (float)(i % TILES * tile), (float)(i / TILES * tile), (float)tile, (float)tile, 0, 1 };
		D3D12_RECT rect = { i % TILES * tile, i / TILES * tile, (i % TILES + 1) * tile, (i / TILES + 1) * tile };
		float k = (float)(i % 8);

		ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
		ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &rect);
		ID3D12GraphicsCommandList_SetGraphicsRoot32BitConstants(cl, 0, 1, &k, 0);
		// commands: per triangle a draw, one past the count, and a count of 1;
		// then an indexed draw behind a root constant (main)
		if (way == INDEXED)
			ID3D12GraphicsCommandList_DrawIndexedInstanced(cl, 3, 1, (COUNT - 1 - i) * 3, 0, 0);
		else if (way == INDIRECT)
			ID3D12GraphicsCommandList_ExecuteIndirect(cl, s->draw_signature, 2, s->commands, i * 64, s->commands,
								  i * 64 + 32);
		else if (way == INDIRECT_ROOT)
			ID3D12GraphicsCommandList_ExecuteIndirect(cl, s->root_signature, 1, s->commands, i * 64 + 36, NULL, 0);
		else
			ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, i * 3, 0);
	}
	from = color;
	if (samples > 1) {
		util_transition(cl, color, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RESOLVE_SOURCE);
		util_transition(cl, resolved, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RESOLVE_DEST);
		ID3D12GraphicsCommandList_ResolveSubresource(cl, resolved, 0, color, 0, format);
		util_transition(cl, resolved, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		from = resolved;
	} else {
		util_transition(cl, color, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	}
	memset(&dst, 0, sizeof(dst));
	memset(&src, 0, sizeof(src));
	dst.pResource = back;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Footprint.Format = format;
	dst.PlacedFootprint.Footprint.Width = dst.PlacedFootprint.Footprint.Height = width;
	dst.PlacedFootprint.Footprint.Depth = 1;
	dst.PlacedFootprint.Footprint.RowPitch = pitch;
	src.pResource = from;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	if (util_run(s->c, cl))
		return 1;
	CHECK("device after the draws", ID3D12Device_GetDeviceRemovedReason(s->c->dev));
	CHECK("Map", ID3D12Resource_Map(back, 0, NULL, (void **)&data));
	for (y = 0; y < width; y++)
		for (x = 0; x < width * 4; x++)
			pixels[y * width * 4 + x] = samples > 1 ? from_half(((UINT16 *)(data + y * pitch))[x]) :
								  ((float *)(data + y * pitch))[x];
	ID3D12Resource_Unmap(back, 0, NULL);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12DescriptorHeap_Release(heap);
	ID3D12Resource_Release(back);
	ID3D12Resource_Release(color);
	if (resolved)
		ID3D12Resource_Release(resolved);
	return 0;
}

static int upload(struct ctx *c, const void *data, UINT bytes, ID3D12Resource **out)
{
	D3D12_RANGE none = { 0, 0 };
	void *mapped;

	if (util_buffer(c, &util_upload_heap, bytes, 0, D3D12_RESOURCE_STATE_GENERIC_READ, out))
		return 1;
	CHECK("Map", ID3D12Resource_Map(*out, 0, &none, &mapped));
	memcpy(mapped, data, bytes);
	ID3D12Resource_Unmap(*out, 0, NULL);
	return 0;
}

// The specification's tests: a triangle between the pixel centers of a 2 x 2
// target, and one whose half pixel around it ends just short of a 4 x 4
// target's outer pixels.
static int microsoft(struct scene *s, ID3D12PipelineState *on, ID3D12PipelineState *off)
{
	static const float d = .01f;
	static float pixels[16 * 4];
	struct vertex keep[3];
	void *mapped;
	int i, with = 0, without = 0, inner = 0, outer = 0;

	memcpy(keep, tri, sizeof(keep));
	for (i = 0; i < 2; i++) {
		if (i == 0) {
			put(&tri[0], -1, 0, .5, 1, 0);
			put(&tri[1], 0, .5, .5, 1, 1);
			put(&tri[2], 1, 0, .5, 1, 2);
		} else {
			put(&tri[0], -.25 + d, .25 - d, .5, 1, 0);
			put(&tri[1], .25 - d, .25 - d, .5, 1, 1);
			put(&tri[2], -.25 + d, -.25 + d, .5, 1, 2);
		}
		CHECK("Map", ID3D12Resource_Map(s->vertices, 0, NULL, &mapped));
		memcpy(mapped, tri, sizeof(keep));
		ID3D12Resource_Unmap(s->vertices, 0, NULL);
		if (render(s, on, DRAW, i ? 4 : 2, 1, pixels))
			return 1;
		if (i == 0) {
			with = (pixels[3] != 0) + (pixels[7] != 0) + (pixels[11] != 0) + (pixels[15] != 0);
			if (render(s, off, DRAW, 2, 1, pixels))
				return 1;
			without = (pixels[3] != 0) + (pixels[7] != 0) + (pixels[11] != 0) + (pixels[15] != 0);
		} else {
			int p;

			for (p = 0; p < 16; p++) {
				BOOL in = (p % 4 == 1 || p % 4 == 2) && (p / 4 == 1 || p / 4 == 2);

				*(in ? &inner : &outer) += pixels[p * 4 + 3] != 0;
			}
		}
	}
	memcpy(tri, keep, sizeof(keep));
	CHECK("Map", ID3D12Resource_Map(s->vertices, 0, NULL, &mapped));
	memcpy(mapped, tri, sizeof(keep));
	ID3D12Resource_Unmap(s->vertices, 0, NULL);
	// 3 of the center pixels are touched for certain; the fourth only at its corner's edge
	printf("2 x 2: %d pixels with, %d without; 4 x 4: %d inner, %d outer: %s\n", with, without, inner, outer,
	       with >= 2 && !without && inner >= 3 && !outer ? "ok" : "FAIL");
	return !(with >= 2 && !without && inner >= 3 && !outer);
}

static void plain_state(D3D12_GRAPHICS_PIPELINE_STATE_DESC *p, ID3D12RootSignature *rs, ID3DBlob *vs, ID3DBlob *ps)
{
	memset(p, 0, sizeof(*p));
	p->pRootSignature = rs;
	p->VS = code(vs);
	p->PS = code(ps);
	p->SampleMask = UINT_MAX;
	p->BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	p->RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	p->RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	p->RasterizerState.DepthClipEnable = TRUE;
	p->RasterizerState.ConservativeRaster = D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON;
	p->PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	p->NumRenderTargets = 1;
	p->RTVFormats[0] = DXGI_FORMAT_R32G32B32A32_FLOAT;
	p->SampleDesc.Count = 1;
}

static int ordered(struct scene *s)
{
	enum { SIDE = 64, LAYERS = 24 };
	static const UINT zero[4];
	D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 1, 0, 0 };
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_VIEWPORT vp = { 0, 0, SIDE, SIDE, 0, 1 };
	D3D12_RECT rect = { 0, 0, SIDE, SIDE };
	D3D12_GRAPHICS_PIPELINE_STATE_DESC p;
	D3D12_TEXTURE_COPY_LOCATION dst, src;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv, uav;
	D3D12_ROOT_PARAMETER table;
	D3D12_RESOURCE_DESC rd;
	ID3D12DescriptorHeap *visible, *hidden, *targets;
	ID3D12Resource *grid, *color, *back;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	ID3D12PipelineState *state;
	ID3D12RootSignature *rs;
	ID3DBlob *vs, *ps;
	UINT i, want = 0, wrong = 0, first = 0, *data;

	memset(&table, 0, sizeof(table));
	table.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	table.DescriptorTable.NumDescriptorRanges = 1;
	table.DescriptorTable.pDescriptorRanges = &range;
	table.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
	if (util_root_sig(s->c, &table, 1, &rs) || shader_from(ordered_hlsl, "vs", "vs_5_0", &vs) ||
	    shader_from(ordered_hlsl, "ps", "ps_5_0", &ps))
		return 1;
	plain_state(&p, rs, vs, ps);
	CHECK("ordered pipeline", ID3D12Device_CreateGraphicsPipelineState(s->c->dev, &p, &IID_ID3D12PipelineState, (void **)&state));
	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = rd.Height = SIDE;
	rd.DepthOrArraySize = rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R32_UINT;
	rd.SampleDesc.Count = 1;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
	CHECK("grid", ID3D12Device_CreateCommittedResource(s->c->dev, &util_default_heap, 0, &rd,
							   D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL, &IID_ID3D12Resource,
							   (void **)&grid));
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(s->c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&visible));
	hd.Flags = 0;
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(s->c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&hidden));
	hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(s->c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&targets));
	uav = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(hidden);
	ID3D12Device_CreateUnorderedAccessView(s->c->dev, grid, NULL, NULL, uav);
	ID3D12Device_CreateUnorderedAccessView(s->c->dev, grid, NULL, NULL,
					       ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(visible));
	if (target(s, SIDE, 1, DXGI_FORMAT_R32G32B32A32_FLOAT, &color) ||
	    util_buffer(s->c, &util_readback_heap, SIDE * 256, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(s->c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(targets);
	ID3D12Device_CreateRenderTargetView(s->c->dev, color, NULL, rtv);
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &visible);
	ID3D12GraphicsCommandList_ClearUnorderedAccessViewUint(
		cl, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(visible), uav, grid, zero, 0, NULL);
	{
		D3D12_RESOURCE_BARRIER b;

		memset(&b, 0, sizeof(b));
		b.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
		b.UAV.pResource = grid;
		ID3D12GraphicsCommandList_ResourceBarrier(cl, 1, &b);
	}
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &rect);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_SetPipelineState(cl, state);
	ID3D12GraphicsCommandList_SetGraphicsRootDescriptorTable(
		cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(visible));
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_DrawInstanced(cl, LAYERS * 3, 1, 0, 0);
	util_transition(cl, grid, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	memset(&dst, 0, sizeof(dst));
	memset(&src, 0, sizeof(src));
	dst.pResource = back;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Footprint = (D3D12_SUBRESOURCE_FOOTPRINT){ DXGI_FORMAT_R32_UINT, SIDE, SIDE, 1, 256 };
	src.pResource = grid;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	if (util_run(s->c, cl))
		return 1;
	CHECK("Map", ID3D12Resource_Map(back, 0, NULL, (void **)&data));
	for (i = 0; i < LAYERS; i++)
		want = want * 3 + i;
	for (i = 0; i < SIDE * SIDE; i++)
		if (data[i] != want && wrong++ == 0)
			first = data[i];
	ID3D12Resource_Unmap(back, 0, NULL);
	printf("ordered view   %d layers, %u of %u pixels wrong (want %08x, first wrong %08x): %s\n", LAYERS, wrong, SIDE * SIDE, want,
	       first, wrong ? "FAIL" : "ok");
	return wrong != 0;
}

// Refused by this driver, taken by WARP. Either way the device goes on.
static int refused(struct scene *s, BOOL warp)
{
	D3D12_GRAPHICS_PIPELINE_STATE_DESC p;
	ID3D12PipelineState *state = NULL;
	ID3DBlob *vs, *hs, *ds, *ps;
	HRESULT hr, removed;

	if (shader_from(tessellation_hlsl, "vs", "vs_5_0", &vs) || shader_from(tessellation_hlsl, "hs", "hs_5_0", &hs) ||
	    shader_from(tessellation_hlsl, "ds", "ds_5_0", &ds) || shader_from(tessellation_hlsl, "ps", "ps_5_0", &ps))
		return 1;
	plain_state(&p, s->rs, vs, ps);
	p.HS = code(hs);
	p.DS = code(ds);
	p.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH;
	hr = ID3D12Device_CreateGraphicsPipelineState(s->c->dev, &p, &IID_ID3D12PipelineState, (void **)&state);
	removed = ID3D12Device_GetDeviceRemovedReason(s->c->dev);
	if (state)
		ID3D12PipelineState_Release(state);
	printf("tessellation   pipeline 0x%08lx, device 0x%08lx: %s\n", (unsigned long)hr, (unsigned long)removed,
	       removed == S_OK && (warp || hr == E_OUTOFMEMORY) ? "ok" : "FAIL");
	return !(removed == S_OK && (warp || hr == E_OUTOFMEMORY));
}

enum { STRIP_ROWS = 35, STRIP_ROW = 77, STRIP_INDICES = STRIP_ROWS * (STRIP_ROW + 1), STRIP_PASSES = 5 };

// 35 strips of 77 vertices in one draw of 2730 indices, more than the driver's
// object groups search through by themselves.
static int strips(struct scene *s, BOOL warp)
{
	enum { SIDE = 256, PITCH = SIDE * 16 };
	static const char *const names[STRIP_PASSES] = { "list", "strip", "strip indirect", "strip 32 bit", "adjacency" };
	static UINT16 strip[STRIP_INDICES], list[STRIP_ROWS * (STRIP_ROW - 2) * 3];
	static UINT wide[STRIP_INDICES];
	static float pictures[STRIP_PASSES][SIDE * SIDE * 4];
	static const float clear[4];
	// two commands and the count, which leaves the second out
	const UINT commands[] = { STRIP_INDICES, 1, 0, 0, 0, STRIP_INDICES, 1, 0, 0, 0, 1 };
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	D3D12_INDIRECT_ARGUMENT_DESC arg;
	D3D12_COMMAND_SIGNATURE_DESC sd = { 20, 1, &arg, 0 };
	D3D12_VIEWPORT vp = { 0, 0, SIDE, SIDE, 0, 1 };
	D3D12_RECT rect = { 0, 0, SIDE, SIDE };
	D3D12_GRAPHICS_PIPELINE_STATE_DESC p;
	D3D12_TEXTURE_COPY_LOCATION dst, src;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	ID3D12Resource *strip_buffer, *list_buffer, *wide_buffer, *command_buffer, *color, *back;
	ID3D12PipelineState *states[3];
	ID3D12CommandSignature *signature;
	ID3D12DescriptorHeap *heap;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	ID3DBlob *vs, *ps;
	int row, i, n = 0, m = 0, pass, bad = 0;
	void *mapped;

	for (row = 0; row < STRIP_ROWS; row++) {
		for (i = 0; i < STRIP_ROW; i++) {
			UINT16 v = (UINT16)(row * 100 + i);

			if (i < STRIP_ROW - 2) {
				list[m++] = v;
				list[m++] = v + (i & 1 ? 2 : 1);
				list[m++] = v + (i & 1 ? 1 : 2);
			}
			strip[n] = v;
			wide[n++] = v;
		}
		strip[n] = 0xffff;
		wide[n++] = 0xffffffff;
	}
	memset(&arg, 0, sizeof(arg));
	arg.Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED;
	CHECK("command signature", ID3D12Device_CreateCommandSignature(s->c->dev, &sd, NULL, &IID_ID3D12CommandSignature,
								       (void **)&signature));
	if (shader_from(strip_hlsl, "vs", "vs_5_0", &vs) || shader_from(strip_hlsl, "ps", "ps_5_0", &ps) ||
	    upload(s->c, strip, sizeof(strip), &strip_buffer) || upload(s->c, list, sizeof(list), &list_buffer) ||
	    upload(s->c, wide, sizeof(wide), &wide_buffer) || upload(s->c, commands, sizeof(commands), &command_buffer) ||
	    target(s, SIDE, 1, DXGI_FORMAT_R32G32B32A32_FLOAT, &color))
		return 1;
	plain_state(&p, s->rs, vs, ps);
	for (i = 0; i < 3; i++) {
		p.IBStripCutValue = (D3D12_INDEX_BUFFER_STRIP_CUT_VALUE)i; // none, 0xffff, 0xffffffff
		CHECK("strip pipeline", ID3D12Device_CreateGraphicsPipelineState(s->c->dev, &p, &IID_ID3D12PipelineState,
										 (void **)&states[i]));
	}
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(s->c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateRenderTargetView(s->c->dev, color, NULL, rtv);
	if (util_buffer(s->c, &util_readback_heap, PITCH * SIDE * STRIP_PASSES, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(s->c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, s->rs);
	for (pass = 0; pass < STRIP_PASSES; pass++) {
		BOOL of_list = pass == 0 || pass == 4;
		D3D12_INDEX_BUFFER_VIEW ib = { ID3D12Resource_GetGPUVirtualAddress(of_list ? list_buffer : pass == 3 ? wide_buffer : strip_buffer),
					       of_list ? sizeof(list) : pass == 3 ? sizeof(wide) : sizeof(strip),
					       pass == 3 ? DXGI_FORMAT_R32_UINT : DXGI_FORMAT_R16_UINT };

		ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
		ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, clear, 0, NULL);
		ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
		ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &rect);
		ID3D12GraphicsCommandList_SetPipelineState(cl, states[of_list ? 0 : pass == 3 ? 2 : 1]);
		ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, pass == 0 ? D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST :
								     pass == 4 ? D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST_ADJ :
										 D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
		ID3D12GraphicsCommandList_IASetIndexBuffer(cl, &ib);
		if (pass == 2)
			ID3D12GraphicsCommandList_ExecuteIndirect(cl, signature, 2, command_buffer, 0, command_buffer, 40);
		else
			ID3D12GraphicsCommandList_DrawIndexedInstanced(cl, of_list ? ARRAYSIZE(list) : STRIP_INDICES, 1, 0, 0, 0);
		util_transition(cl, color, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
		memset(&dst, 0, sizeof(dst));
		memset(&src, 0, sizeof(src));
		dst.pResource = back;
		dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
		dst.PlacedFootprint.Offset = (UINT64)PITCH * SIDE * pass;
		dst.PlacedFootprint.Footprint =
			(D3D12_SUBRESOURCE_FOOTPRINT){ DXGI_FORMAT_R32G32B32A32_FLOAT, SIDE, SIDE, 1, PITCH };
		src.pResource = color;
		src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
		util_transition(cl, color, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
	}
	if (util_run(s->c, cl))
		return 1;
	CHECK("device after the strips", ID3D12Device_GetDeviceRemovedReason(s->c->dev));
	CHECK("Map", ID3D12Resource_Map(back, 0, NULL, &mapped));
	memcpy(pictures, mapped, sizeof(pictures));
	ID3D12Resource_Unmap(back, 0, NULL);
	for (pass = 0; pass < STRIP_PASSES; pass++) {
		int drawn = 0, other = 0, fail;

		for (i = 0; i < SIDE * SIDE; i++) {
			drawn += pictures[pass][i * 4 + 3] != 0;
			other += memcmp(&pictures[pass][i * 4], &pictures[0][i * 4], 16) != 0;
		}
		fail = pass == 0 ? !drawn : pass == 4 ? !warp && drawn : other;
		printf("%-14s drawn %d, unlike the list %d: %s\n", names[pass], drawn, other, fail ? "FAIL" : "ok");
		bad |= fail;
	}
	return bad;
}

int main(int argc, char **argv)
{
	const char *mode = argc > 1 ? argv[1] : "system";
	D3D12_FEATURE_DATA_D3D12_OPTIONS options;
	D3D12_ROOT_PARAMETER constant;
	D3D12_INDIRECT_ARGUMENT_DESC args[2];
	D3D12_COMMAND_SIGNATURE_DESC sd;
	ID3D12PipelineState *off, *states[WAYS];
	static UINT16 index[COUNT * 3];
	static UINT command[COUNT * 16];
	static float pixels[WHOLE * WHOLE * 4];
	struct scene s;
	struct ctx c;
	int i, way, bad = 0;

	setvbuf(stdout, NULL, _IONBF, 0);
	if (util_open(mode, D3D_FEATURE_LEVEL_12_0, &c))
		return 1;
	memset(&s, 0, sizeof(s));
	s.c = &c;
	CHECK("options", ID3D12Device_CheckFeatureSupport(c.dev, D3D12_FEATURE_D3D12_OPTIONS, &options, sizeof(options)));
	printf("%s: conservative rasterization tier %d\n", mode, options.ConservativeRasterizationTier);
	if (!options.ConservativeRasterizationTier) {
		printf("not offered (RUXNUMD_PIPELINE12=121 offers it)\n");
		return 1;
	}
	make_triangles();
	for (i = 0; i < COUNT; i++) {
		float k = (float)(i % 8);
		int n;

		for (n = 0; n < 3; n++)
			index[i * 3 + n] = (UINT16)((COUNT - 1 - i) * 3 + n);
		// a draw, one that must not be drawn, and their count
		command[i * 16] = command[i * 16 + 4] = 3;
		command[i * 16 + 1] = command[i * 16 + 5] = 1;
		command[i * 16 + 2] = i * 3;
		command[i * 16 + 6] = (i + 1) % COUNT * 3;
		command[i * 16 + 8] = 1;
		// a root constant and an indexed draw
		memcpy(&command[i * 16 + 9], &k, 4);
		command[i * 16 + 10] = 3;
		command[i * 16 + 11] = 1;
		command[i * 16 + 12] = (COUNT - 1 - i) * 3;
	}
	memset(&constant, 0, sizeof(constant));
	constant.ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
	constant.Constants.Num32BitValues = 1;
	constant.ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
	{
		D3D12_VERSIONED_ROOT_SIGNATURE_DESC desc;
		ID3DBlob *blob = NULL, *error = NULL;

		memset(&desc, 0, sizeof(desc));
		desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
		desc.Desc_1_0.NumParameters = 1;
		desc.Desc_1_0.pParameters = &constant;
		desc.Desc_1_0.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
		CHECK("root signature", util_serialize_rs(&desc, &blob, &error));
		CHECK("root signature", ID3D12Device_CreateRootSignature(c.dev, 0, ID3D10Blob_GetBufferPointer(blob),
									 ID3D10Blob_GetBufferSize(blob),
									 &IID_ID3D12RootSignature, (void **)&s.rs));
		ID3D10Blob_Release(blob);
	}
	memset(args, 0, sizeof(args));
	memset(&sd, 0, sizeof(sd));
	args[0].Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW;
	sd.ByteStride = 16;
	sd.NumArgumentDescs = 1;
	sd.pArgumentDescs = args;
	CHECK("command signature", ID3D12Device_CreateCommandSignature(c.dev, &sd, NULL, &IID_ID3D12CommandSignature,
								       (void **)&s.draw_signature));
	args[0].Type = D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT;
	args[0].Constant.Num32BitValuesToSet = 1;
	args[1].Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED;
	sd.ByteStride = 24;
	sd.NumArgumentDescs = 2;
	CHECK("command signature", ID3D12Device_CreateCommandSignature(c.dev, &sd, s.rs, &IID_ID3D12CommandSignature,
								       (void **)&s.root_signature));
	if (shader("vs", "vs_5_0", &s.vs) || shader("gs", "gs_5_0", &s.gs) || shader("ps", "ps_5_0", &s.ps) ||
	    upload(&c, tri, sizeof(tri), &s.vertices) || upload(&c, index, sizeof(index), &s.indices) ||
	    upload(&c, command, sizeof(command), &s.commands))
		return 1;

	// first, so that everything after it runs on the device that saw it
	bad |= refused(&s, !strcmp(mode, "warp"));
	CHECK("pipeline without", pipeline(&s, FALSE, FALSE, 1, &off));
	for (way = 0; way < WAYS; way++) {
		HRESULT hr = pipeline(&s, TRUE, way == GEOMETRY, way == SAMPLES4 ? 4 : 1, &states[way]);

		if (FAILED(hr)) {
			printf("%-14s pipeline failed: 0x%08lx: FAIL\n", way_names[way], (unsigned long)hr);
			states[way] = NULL;
			bad = 1;
		}
	}
	if (states[DRAW])
		bad |= microsoft(&s, states[DRAW], off);
	for (way = 0; way < WAYS; way++) {
		if (!states[way])
			continue;
		if (render(&s, states[way], way, WHOLE, COUNT, pixels))
			return 1;
		bad |= judge(pixels, way);
	}
	if (options.ROVsSupported)
		bad |= ordered(&s);
	bad |= strips(&s, !strcmp(mode, "warp"));
	util_debug_print(&c);
	printf("conservative rasterization %s\n", bad ? "FAIL" : "PASS");
	return bad;
}
