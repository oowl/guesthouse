// SPDX-License-Identifier: MIT
//
// bltwin: windows of the older (blt) model, each drawn a given number of
// times and then left alone, as a program does that paints on demand. All
// swap chains belong to one device and present in turn. After a second the
// middle of each window is read off the screen and held against the last
// colour drawn into it, so a window whose picture never arrived shows.
//
// Usage: bltwin WINDOWS ROUNDS SECONDS [hidden] [chain] [d3d10]
//   WINDOWS   1 to 40
//   ROUNDS    how often each window is drawn
//   SECONDS   how long the windows stay
//   hidden    the first round is drawn before the windows are shown
//   chain     three buffers, presented in sequence, instead of one
//   d3d10     through Direct3D 10.1 rather than 11
//
// Exit status 0 when every window shows its last colour, 1 when not or
// something failed, 2 for a usage error.

#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d10_1.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MOST	40
#define A_ROW	8
#define WIDTH	150
#define HEIGHT	100

struct pane {
	HWND window;
	IDXGISwapChain *chain;
	IUnknown *view;
};

static ID3D11Device *device11;
static ID3D11DeviceContext *context11;
static ID3D10Device1 *device10;

// d3d10_1.dll is not among llvm-mingw's import libraries.
static HRESULT make_device(BOOL ten)
{
	if (ten) {
		__typeof__(D3D10CreateDevice1) *create = (__typeof__(D3D10CreateDevice1) *)(void *)
			GetProcAddress(LoadLibraryW(L"d3d10_1.dll"), "D3D10CreateDevice1");

		return create ? create(NULL, D3D10_DRIVER_TYPE_HARDWARE, NULL, 0, D3D10_FEATURE_LEVEL_10_1,
				       D3D10_1_SDK_VERSION, &device10) : E_FAIL;
	}
	return D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0, D3D11_SDK_VERSION, &device11,
				 NULL, &context11);
}

static HRESULT make_pane(struct pane *p, int i, BOOL shown, BOOL chain)
{
	IUnknown *device = device10 ? (IUnknown *)device10 : (IUnknown *)device11;
	DXGI_SWAP_CHAIN_DESC desc = { 0 };
	IDXGIDevice *dxgi = NULL;
	IDXGIAdapter *adapter = NULL;
	IDXGIFactory *factory = NULL;
	HRESULT hr;

	p->window = CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE, L"ruxnbltwin", L"bltwin",
				    WS_POPUP | (shown ? WS_VISIBLE : 0), 20 + i % A_ROW * (WIDTH + 5),
				    20 + i / A_ROW * (HEIGHT + 5), WIDTH, HEIGHT, NULL, NULL,
				    GetModuleHandleW(NULL), NULL);
	if (!p->window)
		return E_FAIL;
	desc.BufferDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	desc.SampleDesc.Count = 1;
	desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
	desc.BufferCount = chain ? 3 : 1;
	desc.OutputWindow = p->window;
	desc.Windowed = TRUE;
	desc.SwapEffect = chain ? DXGI_SWAP_EFFECT_SEQUENTIAL : DXGI_SWAP_EFFECT_DISCARD;
	hr = IUnknown_QueryInterface(device, &IID_IDXGIDevice, (void **)&dxgi);
	if (SUCCEEDED(hr))
		hr = IDXGIDevice_GetAdapter(dxgi, &adapter);
	if (SUCCEEDED(hr))
		hr = IDXGIAdapter_GetParent(adapter, &IID_IDXGIFactory, (void **)&factory);
	if (SUCCEEDED(hr))
		hr = IDXGIFactory_CreateSwapChain(factory, device, &desc, &p->chain);
	if (SUCCEEDED(hr) && device10) {
		ID3D10Texture2D *back = NULL;

		hr = IDXGISwapChain_GetBuffer(p->chain, 0, &IID_ID3D10Texture2D, (void **)&back);
		if (SUCCEEDED(hr))
			hr = ID3D10Device1_CreateRenderTargetView(device10, (ID3D10Resource *)back, NULL,
								  (ID3D10RenderTargetView **)&p->view);
	} else if (SUCCEEDED(hr)) {
		ID3D11Texture2D *back = NULL;

		hr = IDXGISwapChain_GetBuffer(p->chain, 0, &IID_ID3D11Texture2D, (void **)&back);
		if (SUCCEEDED(hr))
			hr = ID3D11Device_CreateRenderTargetView(device11, (ID3D11Resource *)back, NULL,
								 (ID3D11RenderTargetView **)&p->view);
	}
	return hr;
}

// A colour of its own for each window and round, never black.
static COLORREF colour_of(unsigned window, unsigned round)
{
	return RGB(60 + window * 37 % 190, 60 + round * 53 % 190, 60 + (window + round) * 71 % 190);
}

static HRESULT draw(struct pane *p, COLORREF c)
{
	float rgba[4] = { GetRValue(c) / 255.0f, GetGValue(c) / 255.0f, GetBValue(c) / 255.0f, 1.0f };

	if (device10)
		ID3D10Device1_ClearRenderTargetView(device10, (ID3D10RenderTargetView *)p->view, rgba);
	else
		ID3D11DeviceContext_ClearRenderTargetView(context11, (ID3D11RenderTargetView *)p->view, rgba);
	return IDXGISwapChain_Present(p->chain, 0, 0);
}

static void pump(DWORD ms)
{
	DWORD start = GetTickCount();
	MSG m;

	do {
		while (PeekMessageW(&m, NULL, 0, 0, PM_REMOVE))
			DispatchMessageW(&m);
		Sleep(5);
	} while (GetTickCount() - start < ms);
}

static BOOL word(int argc, char **argv, const char *name)
{
	for (int i = 4; i < argc; i++)
		if (!strcmp(argv[i], name))
			return TRUE;
	return FALSE;
}

int main(int argc, char **argv)
{
	static struct pane panes[MOST];
	int windows = argc > 3 ? atoi(argv[1]) : 0, rounds = argc > 3 ? atoi(argv[2]) : 0, wrong = 0;
	BOOL hidden = word(argc, argv, "hidden"), chain = word(argc, argv, "chain");
	WNDCLASSW c = { 0 };
	HDC screen;
	HRESULT hr;

	if (windows < 1 || windows > MOST || rounds < 1) {
		fprintf(stderr, "usage: bltwin WINDOWS ROUNDS SECONDS [hidden] [chain] [d3d10]\n");
		return 2;
	}
	SetProcessDPIAware();
	c.lpfnWndProc = DefWindowProcW;
	c.hInstance = GetModuleHandleW(NULL);
	c.lpszClassName = L"ruxnbltwin";
	RegisterClassW(&c);
	hr = make_device(word(argc, argv, "d3d10"));
	for (int i = 0; SUCCEEDED(hr) && i < windows; i++)
		hr = make_pane(&panes[i], i, !hidden, chain);
	if (FAILED(hr)) {
		printf("bltwin: set-up failed 0x%08lx\n", (unsigned long)hr);
		return 1;
	}
	pump(300);
	for (int r = 0; r < rounds; r++) {
		for (int i = 0; i < windows; i++) {
			hr = draw(&panes[i], colour_of(i, r));
			if (hr != S_OK)
				printf("window %d round %d: Present 0x%08lx\n", i, r, (unsigned long)hr);
		}
		if (hidden && !r) {
			for (int i = 0; i < windows; i++)
				ShowWindow(panes[i].window, SW_SHOWNOACTIVATE);
			pump(300);
		}
	}
	pump(1000);
	screen = GetDC(NULL);
	for (int i = 0; i < windows; i++) {
		RECT at;
		COLORREF want = colour_of(i, rounds - 1), saw;

		GetWindowRect(panes[i].window, &at);
		saw = GetPixel(screen, (at.left + at.right) / 2, (at.top + at.bottom) / 2);
		if (saw != want) {
			wrong++;
			printf("window %d: drew %06lx, shows %06lx\n", i, (unsigned long)want, (unsigned long)saw);
		}
	}
	ReleaseDC(NULL, screen);
	printf("bltwin: %d of %d windows wrong, %s\n", wrong, windows, wrong ? "FAIL" : "PASS");
	fflush(stdout);
	pump(atoi(argv[3]) * 1000);
	return wrong != 0;
}
