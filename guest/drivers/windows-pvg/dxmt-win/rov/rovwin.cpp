// SPDX-License-Identifier: MIT
//
// rovwin: rov.hlsl's pixel shaders through Windows' Direct3D 11 and 12 on the default adapter. Each
// draws 48 layers over 128 by 128 pixels and prints how many pixels aren't what the layers give in
// order. The shaders that end in "plain" have unordered views: they are the control.
//
// Usage: rovwin [FOLDER [SAVE]]
//   FOLDER  has rov.hlsl, which Windows' compiler makes Direct3D 11's shaders from, and make.sh's DXIL
//           (default: the program's own folder)
//   SAVE    a folder that gets the compiled shaders of Direct3D 11, for check.sh on the Mac
// Exit status 0 when every ordered shader is right in both.
#include <windows.h>
#include <d3d11_3.h>
#include <d3d12.h>
#include <d3dcommon.h>
#include <d3dcompiler.h>
#include <stdint.h>
#include <stdio.h>
#include <string>
#include <vector>

enum { SIDE = 128, LAYERS = 48, LAYERS_OF_A_DRAW = 4, PIXELS = SIDE * SIDE };
static std::string folder, save;
static int failed;

static std::vector<char> load(const std::string &name)
{
	std::vector<char> data;
	FILE *f = fopen((folder + "\\" + name).c_str(), "rb");

	if (!f)
		return data;
	fseek(f, 0, SEEK_END);
	data.resize(ftell(f));
	rewind(f);
	if (fread(data.data(), 1, data.size(), f) != data.size())
		data.clear();
	fclose(f);
	return data;
}

static std::vector<char> compile11(int kind, bool plain, bool vertex)
{
	std::string number = std::to_string(kind);
	D3D_SHADER_MACRO defines[4] = {{"KIND", number.c_str()}};
	std::vector<char> source = load("rov.hlsl"), code;
	ID3DBlob *blob = NULL, *errors = NULL;
	int n = 1;

	if (plain)
		defines[n++] = {"PLAIN", "1"};
	if (vertex)
		defines[n++] = {"VERTEX", "1"};
	if (SUCCEEDED(D3DCompile(source.data(), source.size(), "rov.hlsl", defines, NULL, "main", vertex ? "vs_5_0" : "ps_5_0",
				 0, 0, &blob, &errors)))
		code.assign((char *)blob->GetBufferPointer(), (char *)blob->GetBufferPointer() + blob->GetBufferSize());
	else
		printf("  rov.hlsl: %s\n", errors ? (char *)errors->GetBufferPointer() : "doesn't compile");
	if (!save.empty() && !code.empty()) {
		std::string name = save + "\\" + (vertex ? "vertex" : "k" + number + (plain ? "plain" : "")) + ".dxbc";

		if (FILE *f = fopen(name.c_str(), "wb")) {
			fwrite(code.data(), 1, code.size(), f);
			fclose(f);
		}
	}
	return code;
}

static bool bad(HRESULT hr, const char *what)
{
	if (SUCCEEDED(hr))
		return false;
	printf("  %s failed: 0x%08lx\n", what, (unsigned long)hr);
	return true;
}

// first: the view at u1 (a texture's rows, or a buffer's words), second: the one at u2
static void report(const char *api, int kind, bool plain, bool heap, bool one, const uint32_t *first, const uint32_t *second)
{
	uint32_t want = 0;
	int wrong = 0;

	for (uint32_t i = 0; i < LAYERS; i++) {
		// every draw's vertices are numbered from 0
		uint32_t l = one ? i : i % LAYERS_OF_A_DRAW;

		if (kind != 11 || l % 3 != 2)
			want = want * 3 + l;
	}
	for (int i = 0; i < PIXELS; i++) {
		uint32_t got = kind == 6 || kind == 8 ? first[2 * i + 1] : first[i];

		if (kind == 9 && !((i % SIDE ^ i / SIDE) & 1))
			got = second[i];
		wrong += got != want;
	}
	printf("%s %s%d%-5s %-9s wrong pixels %5d of %d%s\n", api, heap ? "heap k" : "k", kind, plain ? "plain" : "",
	       one ? "one draw" : "12 draws", wrong, PIXELS, plain || !wrong ? "" : "  <-- FAILED");
	if (!plain && wrong)
		failed++;
}

static bool is_texture(int kind) { return kind == 0 || kind == 7 || kind == 9 || kind == 10 || kind == 11; }

// An ordered shader that runs once a pixel has no pipeline at 4 samples, and Direct3D 11 can't say so. Its
// draw must be left out: not drawn, and not drawn with the pipeline of the draw before it either.
static void left_out11(ID3D11Device *dev, ID3D11DeviceContext *ctx, ID3D11VertexShader *vs)
{
	static const char green[] = "float4 main() : SV_Target { return float4(0, 1, 0, 1); }";
	static const float black[4] = {};
	D3D11_TEXTURE2D_DESC d = {SIDE, SIDE, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, {4, 0}, D3D11_USAGE_DEFAULT,
				  D3D11_BIND_RENDER_TARGET, 0, 0};
	D3D11_RASTERIZER_DESC rd = {};
	D3D11_VIEWPORT vp = {0, 0, SIDE, SIDE, 0, 1};
	D3D11_RECT left = {0, 0, SIDE / 2, SIDE}, right = {SIDE / 2, 0, SIDE, SIDE};
	D3D11_MAPPED_SUBRESOURCE m;
	std::vector<char> code = compile11(0, false, false);
	ID3D11Texture2D *target = NULL, *resolved = NULL, *back = NULL, *grid = NULL;
	ID3D11RenderTargetView *rtv = NULL;
	ID3D11UnorderedAccessView *uav = NULL;
	ID3D11RasterizerState *rs = NULL;
	ID3D11PixelShader *plain = NULL, *ordered = NULL;
	ID3DBlob *blob = NULL;
	UINT keep = ~0u;
	int drawn = 0, wrong = 0;
	HRESULT hr = dev->CreateTexture2D(&d, NULL, &target);

	d.SampleDesc.Count = 1;
	if (SUCCEEDED(hr))
		hr = dev->CreateTexture2D(&d, NULL, &resolved);
	d.Usage = D3D11_USAGE_STAGING;
	d.BindFlags = 0;
	d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
	if (SUCCEEDED(hr))
		hr = dev->CreateTexture2D(&d, NULL, &back);
	d.Usage = D3D11_USAGE_DEFAULT;
	d.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
	d.CPUAccessFlags = 0;
	d.Format = DXGI_FORMAT_R32_UINT;
	if (SUCCEEDED(hr))
		hr = dev->CreateTexture2D(&d, NULL, &grid);
	if (SUCCEEDED(hr))
		hr = dev->CreateRenderTargetView(target, NULL, &rtv);
	if (SUCCEEDED(hr))
		hr = dev->CreateUnorderedAccessView(grid, NULL, &uav);
	rd.FillMode = D3D11_FILL_SOLID;
	rd.CullMode = D3D11_CULL_NONE;
	rd.ScissorEnable = rd.MultisampleEnable = TRUE;
	if (SUCCEEDED(hr))
		hr = dev->CreateRasterizerState(&rd, &rs);
	if (SUCCEEDED(hr))
		hr = D3DCompile(green, sizeof(green) - 1, NULL, NULL, NULL, "main", "ps_5_0", 0, 0, &blob, NULL);
	if (SUCCEEDED(hr))
		hr = dev->CreatePixelShader(blob->GetBufferPointer(), blob->GetBufferSize(), NULL, &plain);
	if (SUCCEEDED(hr))
		hr = dev->CreatePixelShader(code.data(), code.size(), NULL, &ordered);
	if (bad(hr, "the 4 sample test")) {
		failed++;
		return;
	}
	ctx->ClearRenderTargetView(rtv, black);
	ctx->RSSetViewports(1, &vp);
	ctx->RSSetState(rs);
	ctx->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ctx->VSSetShader(vs, NULL, 0);
	ctx->OMSetRenderTargetsAndUnorderedAccessViews(1, &rtv, NULL, 1, 1, &uav, &keep);
	ctx->PSSetShader(plain, NULL, 0);
	ctx->RSSetScissorRects(1, &left);
	ctx->Draw(3, 0);
	ctx->PSSetShader(ordered, NULL, 0);
	ctx->RSSetScissorRects(1, &right);
	ctx->Draw(3, 0);
	ctx->OMSetRenderTargets(0, NULL, NULL);
	ctx->ResolveSubresource(resolved, 0, target, 0, DXGI_FORMAT_R8G8B8A8_UNORM);
	ctx->CopyResource(back, resolved);
	if (bad(ctx->Map(back, 0, D3D11_MAP_READ, 0, &m), "Map")) {
		failed++;
		return;
	}
	for (int y = 0; y < SIDE; y++)
		for (int x = 0; x < SIDE; x++) {
			uint32_t texel = ((uint32_t *)((char *)m.pData + y * m.RowPitch))[x];

			if (x < SIDE / 2)
				drawn += texel == 0xff00ff00;
			else
				wrong += texel != 0;
		}
	ctx->Unmap(back, 0);
	hr = dev->GetDeviceRemovedReason();
	printf("d3d11 k0 with 4 samples: %d of %d pixels before it, %d of its own, device 0x%08lx%s\n", drawn, PIXELS / 2, wrong,
	       (unsigned long)hr, drawn == PIXELS / 2 && !wrong && SUCCEEDED(hr) ? ", left out as it should be" : "  <-- FAILED");
	failed += drawn != PIXELS / 2 || wrong || FAILED(hr);
}

static void run11(void)
{
	// not 8: Windows' compiler leaves the ordered flag out of a view whose counter the shader uses
	static const int kinds[] = {0, 4, 5, 6, 7, 9, 10, 11};
	// below 11_1 the runtime reports no ordered views, whatever the driver says
	D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_1;
	D3D11_FEATURE_DATA_D3D11_OPTIONS2 opt = {};
	ID3D11Device *dev;
	ID3D11DeviceContext *ctx;
	ID3D11VertexShader *vs;
	ID3D11RasterizerState *rs;
	D3D11_RASTERIZER_DESC rd = {};
	std::vector<char> code = compile11(0, false, true);

	if (bad(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, &level, 1, D3D11_SDK_VERSION, &dev, NULL, &ctx),
		"D3D11CreateDevice")) {
		failed++;
		return;
	}
	dev->CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS2, &opt, sizeof(opt));
	printf("Direct3D 11: ROVs %d\n", opt.ROVsSupported);
	rd.FillMode = D3D11_FILL_SOLID;
	rd.CullMode = D3D11_CULL_NONE;
	dev->CreateRasterizerState(&rd, &rs);
	if (bad(dev->CreateVertexShader(code.data(), code.size(), NULL, &vs), "CreateVertexShader")) {
		failed++;
		return;
	}
	for (int kind : kinds) for (int plain = 0; plain < 2; plain++) for (int one = 0; one < 2; one++) {
		std::string name = "k" + std::to_string(kind) + (plain ? "plain" : "") + ".dxbc";
		ID3D11PixelShader *ps;
		ID3D11Resource *res[2], *back[2];
		ID3D11UnorderedAccessView *uav[2];
		ID3D11Texture2D *target;
		ID3D11RenderTargetView *rtv;
		std::vector<uint32_t> got[2];
		UINT keep[2] = {~0u, ~0u}, zero[4] = {};

		code = compile11(kind, plain, false);
		if (bad(dev->CreatePixelShader(code.data(), code.size(), NULL, &ps), name.c_str())) {
			failed += !plain;
			continue;
		}
		for (int v = 0; v < 2; v++) {
			HRESULT hr;

			if (!v && is_texture(kind)) {
				D3D11_TEXTURE2D_DESC d = {SIDE, SIDE, 1, 1, DXGI_FORMAT_R32_UINT, {1, 0}, D3D11_USAGE_DEFAULT,
							  D3D11_BIND_UNORDERED_ACCESS, 0, 0};
				ID3D11Texture2D *t = NULL, *b = NULL;

				hr = dev->CreateTexture2D(&d, NULL, &t);
				d.Usage = D3D11_USAGE_STAGING;
				d.BindFlags = 0;
				d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
				dev->CreateTexture2D(&d, NULL, &b);
				res[v] = t;
				back[v] = b;
				if (SUCCEEDED(hr))
					hr = dev->CreateUnorderedAccessView(t, NULL, &uav[v]);
			} else {
				bool structured = !v && kind == 6, typed = !v && kind == 4;
				UINT stride = structured ? 8 : 4;
				D3D11_BUFFER_DESC d = {PIXELS * stride, D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS, 0,
						       typed ? 0u : (UINT)(structured ? D3D11_RESOURCE_MISC_BUFFER_STRUCTURED :
									   D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS),
						       structured ? stride : 0u};
				D3D11_UNORDERED_ACCESS_VIEW_DESC u = {};
				ID3D11Buffer *t = NULL, *b = NULL;

				hr = dev->CreateBuffer(&d, NULL, &t);
				d.Usage = D3D11_USAGE_STAGING;
				d.BindFlags = d.MiscFlags = d.StructureByteStride = 0;
				d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
				dev->CreateBuffer(&d, NULL, &b);
				u.Format = typed ? DXGI_FORMAT_R32_UINT : structured ? DXGI_FORMAT_UNKNOWN : DXGI_FORMAT_R32_TYPELESS;
				u.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
				u.Buffer.NumElements = PIXELS;
				u.Buffer.Flags = typed || structured ? 0 : D3D11_BUFFER_UAV_FLAG_RAW;
				res[v] = t;
				back[v] = b;
				if (SUCCEEDED(hr))
					hr = dev->CreateUnorderedAccessView(t, &u, &uav[v]);
			}
			if (bad(hr, "view")) {
				failed++;
				return;
			}
			ctx->ClearUnorderedAccessViewUint(uav[v], zero);
		}
		{
			D3D11_TEXTURE2D_DESC d = {SIDE, SIDE, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, {1, 0}, D3D11_USAGE_DEFAULT,
						  D3D11_BIND_RENDER_TARGET, 0, 0};
			D3D11_VIEWPORT vp = {0, 0, SIDE, SIDE, 0, 1};

			dev->CreateTexture2D(&d, NULL, &target);
			dev->CreateRenderTargetView(target, NULL, &rtv);
			ctx->RSSetViewports(1, &vp);
		}
		ctx->RSSetState(rs);
		ctx->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
		ctx->VSSetShader(vs, NULL, 0);
		ctx->PSSetShader(ps, NULL, 0);
		ctx->OMSetRenderTargetsAndUnorderedAccessViews(1, &rtv, NULL, 1, 2, uav, keep);
		if (one)
			ctx->Draw(3 * LAYERS, 0);
		else
			for (int l = 0; l < LAYERS; l += LAYERS_OF_A_DRAW)
				ctx->Draw(3 * LAYERS_OF_A_DRAW, 0);
		ctx->OMSetRenderTargets(0, NULL, NULL);
		for (int v = 0; v < 2; v++) {
			D3D11_MAPPED_SUBRESOURCE m;

			got[v].resize(2 * PIXELS);
			ctx->CopyResource(back[v], res[v]);
			if (bad(ctx->Map(back[v], 0, D3D11_MAP_READ, 0, &m), "Map")) {
				failed++;
				return;
			}
			if (!v && is_texture(kind))
				for (int y = 0; y < SIDE; y++)
					memcpy(&got[v][y * SIDE], (char *)m.pData + y * m.RowPitch, SIDE * 4);
			else
				memcpy(got[v].data(), m.pData, PIXELS * (!v && kind == 6 ? 8 : 4));
			ctx->Unmap(back[v], 0);
			uav[v]->Release();
			res[v]->Release();
			back[v]->Release();
		}
		rtv->Release();
		target->Release();
		ps->Release();
		report("d3d11", kind, plain, false, one, got[0].data(), got[1].data());
	}
	left_out11(dev, ctx, vs);
}

static ID3D12Resource *buffer12(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size)
{
	D3D12_HEAP_PROPERTIES hp = {};
	D3D12_RESOURCE_DESC d = {};
	ID3D12Resource *r = NULL;

	hp.Type = type;
	d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
	d.Width = size;
	d.Height = d.DepthOrArraySize = d.MipLevels = 1;
	d.SampleDesc.Count = 1;
	d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
	d.Flags = type == D3D12_HEAP_TYPE_DEFAULT ? D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS : D3D12_RESOURCE_FLAG_NONE;
	bad(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d,
					 type == D3D12_HEAP_TYPE_READBACK ? D3D12_RESOURCE_STATE_COPY_DEST : D3D12_RESOURCE_STATE_COMMON,
					 NULL, IID_PPV_ARGS(&r)), "buffer");
	return r;
}

static ID3D12Resource *texture12(ID3D12Device *dev, DXGI_FORMAT format, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
	D3D12_HEAP_PROPERTIES hp = {};
	D3D12_RESOURCE_DESC d = {};
	ID3D12Resource *r = NULL;

	hp.Type = D3D12_HEAP_TYPE_DEFAULT;
	d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	d.Width = d.Height = SIDE;
	d.DepthOrArraySize = d.MipLevels = 1;
	d.Format = format;
	d.SampleDesc.Count = 1;
	d.Flags = flags;
	bad(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, state, NULL, IID_PPV_ARGS(&r)), "texture");
	return r;
}

static void barrier12(ID3D12GraphicsCommandList *cl, ID3D12Resource *r, D3D12_RESOURCE_STATES from, D3D12_RESOURCE_STATES to)
{
	D3D12_RESOURCE_BARRIER b = {};

	b.Transition.pResource = r;
	b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
	b.Transition.StateBefore = from;
	b.Transition.StateAfter = to;
	cl->ResourceBarrier(1, &b);
}

static D3D12_GRAPHICS_PIPELINE_STATE_DESC pipeline12(ID3D12RootSignature *rs, const std::vector<char> &vs,
						     const std::vector<char> &ps, UINT samples)
{
	D3D12_GRAPHICS_PIPELINE_STATE_DESC d = {};

	d.pRootSignature = rs;
	d.VS = {vs.data(), vs.size()};
	d.PS = {ps.data(), ps.size()};
	d.BlendState.RenderTarget[0].RenderTargetWriteMask = 15;
	d.SampleMask = ~0u;
	d.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	d.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	d.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	d.NumRenderTargets = 1;
	d.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
	d.SampleDesc.Count = samples;
	return d;
}

static void run12(void)
{
	static const struct { int kind; bool heap; } tests[] = {{0, false}, {4, false}, {5, false}, {6, false}, {7, false}, {8, false},
								{9, false}, {10, false}, {11, false}, {0, true}, {5, true}, {7, true}};
	D3D12_FEATURE_DATA_D3D12_OPTIONS opt = {};
	D3D12_FEATURE_DATA_SHADER_MODEL sm = {D3D_SHADER_MODEL_6_6};
	ID3D12Device *dev;
	ID3D12CommandQueue *queue;
	ID3D12CommandAllocator *alloc;
	ID3D12Fence *fence;
	ID3D12RootSignature *rs[2] = {};
	D3D12_COMMAND_QUEUE_DESC qd = {};
	UINT64 value = 0;
	std::vector<char> vs = load("vertex.dxil");

	if (bad(D3D12CreateDevice(NULL, D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&dev)), "D3D12CreateDevice")) {
		failed++;
		return;
	}
	dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, &opt, sizeof(opt));
	if (FAILED(dev->CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, &sm, sizeof(sm))))
		sm.HighestShaderModel = D3D_SHADER_MODEL_6_0;
	printf("Direct3D 12: ROVs %d, shader model 0x%x\n", opt.ROVsSupported, sm.HighestShaderModel);
	dev->CreateCommandQueue(&qd, IID_PPV_ARGS(&queue));
	dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&alloc));
	dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence));
	for (int h = 0; h < 2; h++) {
		D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 8, 0, 0, 0};
		D3D12_ROOT_PARAMETER p = {};
		D3D12_ROOT_SIGNATURE_DESC d = {};
		ID3DBlob *blob = NULL, *err = NULL;

		p.DescriptorTable.NumDescriptorRanges = 1;
		p.DescriptorTable.pDescriptorRanges = &range;
		d.NumParameters = h ? 0 : 1;
		d.pParameters = h ? NULL : &p;
		d.Flags = h ? D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED : D3D12_ROOT_SIGNATURE_FLAG_NONE;
		if (bad(D3D12SerializeRootSignature(&d, D3D_ROOT_SIGNATURE_VERSION_1, &blob, &err), "root signature") ||
		    bad(dev->CreateRootSignature(0, blob->GetBufferPointer(), blob->GetBufferSize(), IID_PPV_ARGS(&rs[h])),
			"CreateRootSignature"))
			failed++;
	}
	for (auto &t : tests) for (int plain = 0; plain < 2; plain++) for (int one = 0; one < 2; one++) {
		int kind = t.kind;
		std::string name = (t.heap ? "h" : "k") + std::to_string(kind) + (plain ? "plain" : "") + ".dxil";
		std::vector<char> ps = load(name);
		D3D12_GRAPHICS_PIPELINE_STATE_DESC d;
		D3D12_DESCRIPTOR_HEAP_DESC hd = {D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 8, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0};
		D3D12_DESCRIPTOR_HEAP_DESC rhd = {D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0};
		D3D12_VIEWPORT vp = {0, 0, SIDE, SIDE, 0, 1};
		D3D12_RECT sc = {0, 0, SIDE, SIDE};
		D3D12_CPU_DESCRIPTOR_HANDLE cpu, rtv;
		ID3D12DescriptorHeap *heap, *rtvs;
		ID3D12GraphicsCommandList *cl;
		ID3D12PipelineState *pso;
		ID3D12Resource *first, *second, *target, *counter, *back;
		UINT step = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
		std::vector<uint32_t> got[2];
		bool tex = is_texture(kind);
		uint32_t *m;

		if (t.heap && sm.HighestShaderModel < D3D_SHADER_MODEL_6_6)
			continue;
		d = pipeline12(rs[t.heap], vs, ps, 1);
		if (bad(dev->CreateGraphicsPipelineState(&d, IID_PPV_ARGS(&pso)), name.c_str())) {
			failed += !plain;
			continue;
		}
		// committed resources start as zeros
		first = tex ? texture12(dev, DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)
			    : buffer12(dev, D3D12_HEAP_TYPE_DEFAULT, PIXELS * 8);
		second = buffer12(dev, D3D12_HEAP_TYPE_DEFAULT, PIXELS * 8);
		counter = buffer12(dev, D3D12_HEAP_TYPE_DEFAULT, 4096);
		back = buffer12(dev, D3D12_HEAP_TYPE_READBACK, 2 * SIDE * 1024);
		target = texture12(dev, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);
		dev->CreateDescriptorHeap(&hd, IID_PPV_ARGS(&heap));
		dev->CreateDescriptorHeap(&rhd, IID_PPV_ARGS(&rtvs));
		rtv = rtvs->GetCPUDescriptorHandleForHeapStart();
		dev->CreateRenderTargetView(target, NULL, rtv);
		cpu = heap->GetCPUDescriptorHandleForHeapStart();
		for (int v = 1; v < 3; v++) {
			D3D12_UNORDERED_ACCESS_VIEW_DESC u = {};
			bool raw = kind != 4 && kind != 6 && kind != 8;

			cpu.ptr += step;
			if (v == 1 && tex) {
				dev->CreateUnorderedAccessView(first, NULL, NULL, cpu);
				continue;
			}
			u.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
			u.Buffer.NumElements = PIXELS;
			u.Format = raw || v == 2 ? DXGI_FORMAT_R32_TYPELESS : kind == 4 ? DXGI_FORMAT_R32_UINT : DXGI_FORMAT_UNKNOWN;
			u.Buffer.Flags = raw || v == 2 ? D3D12_BUFFER_UAV_FLAG_RAW : D3D12_BUFFER_UAV_FLAG_NONE;
			u.Buffer.StructureByteStride = v == 1 && (kind == 6 || kind == 8) ? 8 : 0;
			dev->CreateUnorderedAccessView(v == 1 || (t.heap && kind == 5) ? first : second,
						       v == 1 && kind == 8 ? counter : NULL, &u, cpu);
		}
		if (bad(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, IID_PPV_ARGS(&cl)), "CreateCommandList")) {
			failed++;
			return;
		}
		cl->SetDescriptorHeaps(1, &heap);
		cl->SetGraphicsRootSignature(rs[t.heap]);
		if (!t.heap)
			cl->SetGraphicsRootDescriptorTable(0, heap->GetGPUDescriptorHandleForHeapStart());
		cl->RSSetViewports(1, &vp);
		cl->RSSetScissorRects(1, &sc);
		cl->OMSetRenderTargets(1, &rtv, FALSE, NULL);
		cl->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
		if (one)
			cl->DrawInstanced(3 * LAYERS, 1, 0, 0);
		else
			for (int l = 0; l < LAYERS; l += LAYERS_OF_A_DRAW)
				cl->DrawInstanced(3 * LAYERS_OF_A_DRAW, 1, 0, 0);
		barrier12(cl, first, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
		barrier12(cl, second, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
		if (tex) {
			D3D12_TEXTURE_COPY_LOCATION from = {}, to = {};

			from.pResource = first;
			from.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
			to.pResource = back;
			to.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
			to.PlacedFootprint.Footprint = {DXGI_FORMAT_R32_UINT, SIDE, SIDE, 1, SIDE * 4};
			cl->CopyTextureRegion(&to, 0, 0, 0, &from, NULL);
		} else
			cl->CopyBufferRegion(back, 0, first, 0, PIXELS * 8);
		cl->CopyBufferRegion(back, SIDE * 1024, second, 0, PIXELS * 4);
		cl->Close();
		queue->ExecuteCommandLists(1, (ID3D12CommandList **)&cl);
		queue->Signal(fence, ++value);
		while (fence->GetCompletedValue() < value && SUCCEEDED(dev->GetDeviceRemovedReason()))
			Sleep(1);
		if (bad(dev->GetDeviceRemovedReason(), name.c_str()) || bad(back->Map(0, NULL, (void **)&m), "Map")) {
			failed++;
			return;
		}
		report("d3d12", kind, plain, t.heap, one, m, m + SIDE * 256);
		back->Unmap(0, NULL);
		cl->Release();
		alloc->Reset();
		for (IUnknown *x : {(IUnknown *)first, (IUnknown *)second, (IUnknown *)target, (IUnknown *)counter, (IUnknown *)back,
				    (IUnknown *)heap, (IUnknown *)rtvs, (IUnknown *)pso})
			x->Release();
	}
	{
		// a shader that runs for each pixel, on four samples: refused, never drawn wrong, and the device lives on
		std::vector<char> ps = load("k0.dxil");
		D3D12_GRAPHICS_PIPELINE_STATE_DESC d = pipeline12(rs[0], vs, ps, 4);
		ID3D12PipelineState *pso = NULL;
		HRESULT hr = dev->CreateGraphicsPipelineState(&d, IID_PPV_ARGS(&pso)), removed = dev->GetDeviceRemovedReason();

		printf("d3d12 k0 with 4 samples: 0x%08lx, device 0x%08lx%s\n", (unsigned long)hr, (unsigned long)removed,
		       FAILED(hr) && SUCCEEDED(removed) ? ", refused as it should be" : "  <-- FAILED");
		failed += SUCCEEDED(hr) || FAILED(removed);
	}
}

int main(int argc, char **argv)
{
	char self[MAX_PATH] = {};

	setvbuf(stdout, NULL, _IONBF, 0);
	GetModuleFileNameA(NULL, self, sizeof(self));
	folder = argc > 1 ? argv[1] : std::string(self).substr(0, std::string(self).find_last_of('\\'));
	save = argc > 2 ? argv[2] : "";
	run11();
	run12();
	printf("%s\n", failed ? "FAILED" : "all ordered shaders are right");
	return failed != 0;
}
