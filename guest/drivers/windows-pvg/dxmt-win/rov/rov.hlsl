// SPDX-License-Identifier: MIT
//
// Pixel shaders whose picture depends on rasterizer ordered views: each layer does v = v * 3 + layer
// on its pixel's value, with a delay between the read and the write that differs between layers.
// KIND picks the view, HEAP reads it from ResourceDescriptorHeap (shader model 6.6), PLAIN leaves
// out the order (the control), VERTEX is the vertex shader. The views are 128 by 128 texels, or as many elements.

#define W 128
#ifdef PLAIN
#define ROV(T) RW##T
#else
#define ROV(T) RasterizerOrdered##T
#endif
#define TEX 0
#define ARRAY 1
#define VOLUME 2
#define LINE_ARRAY 3
#define TYPED 4
#define RAW 5
#define STRUCTURED 6
#define PAIR 7		// the value goes from a texture to a buffer and back
#define COUNTER 8	// a structured view's counter gives every layer its turn
#define BRANCH 9	// one of two views, in branches
#define LOOP 10		// the accesses spread over a loop
#define DISCARD 11	// a layer in three is discarded and must not count
#define SAMPLE 12	// at sample frequency, a slice for each sample

// vkd3d-compiler, which makes the DXBC, has no raw views to load from: structured there
#ifdef DXBC
#define BYTES ROV(StructuredBuffer)<uint>
#define LOAD(b, i) b[i]
#define STORE(b, i, v) b[i] = v
#else
#define BYTES ROV(ByteAddressBuffer)
#define LOAD(b, i) b.Load((i) * 4)
#define STORE(b, i, v) b.Store((i) * 4, v)
#endif

struct S { uint pad; uint v; };
#ifdef HEAP
static ROV(Texture2D)<uint> t2 = ResourceDescriptorHeap[1];
static BYTES raw = ResourceDescriptorHeap[2];
#elif KIND == ARRAY || KIND == SAMPLE
ROV(Texture2DArray)<uint> ta : register(u1);
#elif KIND == VOLUME
ROV(Texture3D)<uint> t3 : register(u1);
#elif KIND == LINE_ARRAY
ROV(Texture1DArray)<uint> tl : register(u1);
#elif KIND == TYPED
ROV(Buffer)<uint> typed : register(u1);
#elif KIND == RAW
BYTES raw : register(u1);
#elif KIND == STRUCTURED || KIND == COUNTER
ROV(StructuredBuffer)<S> st : register(u1);
#else
ROV(Texture2D)<uint> t2 : register(u1);
#if KIND == PAIR || KIND == BRANCH
BYTES raw : register(u2);
#endif
#endif

uint delay(uint v, uint layer, uint2 p)
{
	uint n = (layer * 13 + p.x * 5 + p.y) % 200, y = v;

	for (uint k = 0; k < n; k++)
		y = y * 1664525 + 1013904223;
	return y == 12345 ? 1 : 0;
}

#define STEP(T) { uint v = T; T = v * 3 + layer + delay(v, layer, p); }

#ifdef VERTEX
// a triangle over the whole target for each layer
void main(uint v : SV_VertexID, out float4 pos : SV_Position, out nointerpolation uint layer : LAYER)
{
	uint k = v % 3;

	pos = float4(k == 1 ? 3 : -1, k == 2 ? 3 : -1, 0, 1);
	layer = v / 3;
}
#else
float4 main(float4 pos : SV_Position, nointerpolation uint layer : LAYER
#if KIND == SAMPLE
	, uint s : SV_SampleIndex
#endif
	) : SV_Target
{
	uint2 p = uint2(pos.xy);
	uint i = p.y * W + p.x;

#if KIND == TEX
	STEP(t2[p])
#elif KIND == ARRAY
	STEP(ta[uint3(p, p.x & 1)])
#elif KIND == SAMPLE
	STEP(ta[uint3(p, s)])
#elif KIND == VOLUME
	STEP(t3[uint3(p, p.x & 1)])
#elif KIND == LINE_ARRAY
	STEP(tl[p])
#elif KIND == TYPED
	STEP(typed[i])
#elif KIND == RAW
	uint v = LOAD(raw, i);
	STORE(raw, i, v * 3 + layer + delay(v, layer, p));
#elif KIND == STRUCTURED
	STEP(st[i].v)
#elif KIND == PAIR
	uint v = t2[p];
	STORE(raw, i, v * 3 + delay(v, layer, p));
	uint w = LOAD(raw, i);
	t2[p] = w + layer + delay(w, layer + 3, p);
#elif KIND == COUNTER
	uint turn = st.IncrementCounter();
	uint v = st[i].v;
	st[i].v = v * 3 + layer + delay(v, layer, p) + (turn == 0xffffffff ? 1 : 0);
#elif KIND == BRANCH
	if ((p.x ^ p.y) & 1)
		STEP(t2[p])
	else {
		uint v = LOAD(raw, i);
		STORE(raw, i, v * 3 + layer + delay(v, layer, p));
	}
#elif KIND == LOOP
	// v * 3 + layer as three additions of v and one of layer, all through the view
	uint v = t2[p];
	[loop] for (uint k = 0; k < 2 + (layer & 0); k++)
		t2[p] = t2[p] + v + delay(v + k, layer, p);
	t2[p] = t2[p] + layer;
#elif KIND == DISCARD
	if (layer % 3 == 2)
		discard;
	STEP(t2[p])
#endif
	return float4(layer / 64.0, 0, 0, 1);
}
#endif
