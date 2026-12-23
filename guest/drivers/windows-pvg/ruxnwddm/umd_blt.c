// SPDX-License-Identifier: MIT
//
// Blt presents, copied on the device. A windowed swap chain of the older
// model presents by a kernel blt from its back buffer into the compositor's
// surface for the window, which the user-mode driver is not told (run rn43).
// The kernel driver notes where each blt went (blt_present.c); this file
// asks it, then draws into an exported target with isolated context state.
// Sampling can convert RGBA to BGRA. A target only the CPU reads is written
// by the kernel driver, during the present, once the frame is finished
// (umd_blt_prepare; RUXNUMD_BLT_CPU=0 turns it off). The two bridges of
// umd_blt_window go other ways to such a window and are off by default.

#include "umd_inner.h"
#include "umd_compose.h"
#include "umd_monitor.h"
#include "umd_blt_shaders.h"
#include <dwmapi.h>

// How often the destination is asked again, in presents: a window that
// changes size gets a new surface.
#define ASK_EVERY	32

typedef BOOL(WINAPI *SURFACE_IMPORT_NEXT)(ULONG64 token, UINT width, UINT height);

static HMODULE winemetal_module(void)
{
	HMODULE wm = GetModuleHandleW(
#ifdef _WIN64
		L"winemetal.dll"
#else
		L"winemetal32.dll"
#endif
	);
	return wm ? wm : GetModuleHandleW(L"winemetal.dll");
}

#define UMD_BLT_CACHE	8

struct umd_blt_pair {
	ULONG64 src_token, dst_token;
	ID3D11Texture2D *src, *dst;
	ID3D11ShaderResourceView *srv;
	ID3D11RenderTargetView *rtv;
	UINT src_width, src_height, src_format;
	UINT width, height, dst_format;
	ULONG last_used, previous_trim;
};

struct umd_blt {
	ID3DDeviceContextState *state;
	ID3D11VertexShader *vs;
	ID3D11PixelShader *ps;
	ID3D11SamplerState *sampler;
	ID3D11Buffer *cb;
	BOOL broken;			// something could not be made: no more tries
	struct umd_blt_pair pairs[UMD_BLT_CACHE];
	struct umd_blt_pair *copy_pair;
	RECT last_src, last_dst;
	ULONG use_clock;
	ULONG presents, draws;
	BOOL cpu_window, gpu_window, attempted;
	BOOL fill_cpu;			// the kernel driver may write a CPU target
	struct umd_compose *composition;
	HWND target;
	ULONG64 game_token, tokens[2];
	ID3D11RenderTargetView *targets[2];
	ID3D11View *saved;
	UINT active, start_draws;
	ID3D11Texture2D *staging;
	UINT staging_width, staging_height, staging_format;
	UINT *pixels;
	ULONG window_frames;
};

static UINT concrete_format(UINT fmt)
{
	switch (fmt) {
	case DXGI_FORMAT_R8G8B8A8_TYPELESS:
		return DXGI_FORMAT_R8G8B8A8_UNORM;
	case DXGI_FORMAT_B8G8R8A8_TYPELESS:
		return DXGI_FORMAT_B8G8R8A8_UNORM;
	case DXGI_FORMAT_B8G8R8X8_TYPELESS:
		return DXGI_FORMAT_B8G8R8X8_UNORM;
	case DXGI_FORMAT_R10G10B10A2_TYPELESS:
		return DXGI_FORMAT_R10G10B10A2_UNORM;
	default:
		return fmt;
	}
}

static UINT primary_read_format(UINT fmt)
{
	switch (fmt) {
	case DXGI_FORMAT_R8G8B8A8_UNORM:
	case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB:
	case DXGI_FORMAT_R8G8B8A8_TYPELESS:
		return DXGI_FORMAT_R8G8B8A8_UNORM;
	case DXGI_FORMAT_R10G10B10A2_UNORM:
	case DXGI_FORMAT_R10G10B10A2_TYPELESS:
		return DXGI_FORMAT_R10G10B10A2_UNORM;
	default:
		return concrete_format(fmt);
	}
}

static ULONG64 inner_token_of(const UMD_RESOURCE *r)
{
	return r->inner_token ? r->inner_token : r->surface_token;
}

static void release(IUnknown **u)
{
	if (*u) {
		IUnknown_Release(*u);
		*u = NULL;
	}
}

static void drop_pair(struct umd_blt *b, struct umd_blt_pair *p)
{
	release((IUnknown **)&p->srv);
	release((IUnknown **)&p->rtv);
	release((IUnknown **)&p->src);
	release((IUnknown **)&p->dst);
	if (b->copy_pair == p)
		b->copy_pair = NULL;
	umd_zero(p, sizeof(*p));
}

static void drop_surfaces(struct umd_blt *b)
{
	UINT i;

	for (i = 0; i < UMD_BLT_CACHE; i++)
		drop_pair(b, &b->pairs[i]);
}

// The same lock covers get_pair, drawing and resource destruction. Release
// just the cache's references, as on replacement. Commands retain their own.
UINT umd_blt_trim(UMD_DEVICE *dev, const DXGI_DDI_ARG_TRIMRESIDENCYSET *args)
{
	struct umd_blt *b;
	UINT i, dropped = 0;

	if (!dev->lock_ready || !TryEnterCriticalSection(&dev->lock))
		return 0;
	b = dev->blt;
	if (b) {
		for (i = 0; i < UMD_BLT_CACHE; i++) {
			struct umd_blt_pair *p = &b->pairs[i];

			if (p->dst && umd_trim_import(args, p->last_used, &p->previous_trim)) {
				drop_pair(b, p);
				dropped++;
			}
		}
	}
	LeaveCriticalSection(&dev->lock);
	return dropped;
}

// The kernel driver's note of where this surface was last blt to.
static HRESULT ask(UMD_DEVICE *dev, ULONG64 src_token, struct ruxnwddm_escape_blt_dest *q)
{
	D3DDDICB_ESCAPE esc;

	umd_zero(q, sizeof(*q));
	q->header.status = ~0u;
	if (!dev->kt || !dev->kt->pfnEscapeCb)
		return E_NOTIMPL;
	q->header.magic = RUXNWDDM_ESCAPE_MAGIC;
	q->header.version = RUXNWDDM_ESCAPE_VERSION;
	q->header.command = RUXNWDDM_ESCAPE_BLT_DEST;
	q->src_token = src_token;
	umd_zero(&esc, sizeof(esc));
	esc.pPrivateDriverData = q;
	esc.PrivateDriverDataSize = sizeof(*q);
	return dev->kt->pfnEscapeCb(dev->adapter->runtime.handle, &esc);
}

// The copier's isolated context state, shaders, constant buffer and sampler, once.
static HRESULT make_copier(UMD_DEVICE *dev, struct umd_blt *b)
{
	static const D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
	D3D11_BUFFER_DESC bd;
	D3D11_SAMPLER_DESC sd;
	HRESULT hr;

	hr = ID3D11Device1_CreateDeviceContextState(dev->inner, 0, &level, 1, D3D11_SDK_VERSION,
						    &IID_ID3D11Device1, NULL, &b->state);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateVertexShader(dev->inner, g_blt_vs_dxbc, sizeof(g_blt_vs_dxbc), NULL, &b->vs);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreatePixelShader(dev->inner, g_blt_ps_dxbc, sizeof(g_blt_ps_dxbc), NULL, &b->ps);
	if (SUCCEEDED(hr)) {
		umd_zero(&bd, sizeof(bd));
		bd.ByteWidth = 16;
		bd.Usage = D3D11_USAGE_DYNAMIC;
		bd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
		bd.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
		hr = ID3D11Device1_CreateBuffer(dev->inner, &bd, NULL, &b->cb);
	}
	if (SUCCEEDED(hr)) {
		umd_zero(&sd, sizeof(sd));
		sd.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
		sd.AddressU = sd.AddressV = sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
		sd.MaxLOD = D3D11_FLOAT32_MAX;
		hr = ID3D11Device1_CreateSamplerState(dev->inner, &sd, &b->sampler);
	}
	return hr;
}

static struct umd_blt *ensure_copier(UMD_DEVICE *dev)
{
	struct umd_blt *b = dev->blt;

	if (!b) {
		char value[2];

		b = dev->blt = umd_alloc(sizeof(*b));
		if (!b)
			return NULL;
		umd_zero(b, sizeof(*b));
		b->cpu_window = GetEnvironmentVariableA("RUXNUMD_BLT_WINDOW", value, sizeof(value)) == 1 &&
				value[0] == '1';
		b->gpu_window = !b->cpu_window && !umd_compose_worker() &&
				GetEnvironmentVariableA("RUXNUMD_GPU_WINDOW", value, sizeof(value)) == 1 &&
				value[0] == '1';
		b->fill_cpu = !b->cpu_window && !b->gpu_window &&
			      !(GetEnvironmentVariableA("RUXNUMD_BLT_CPU", value, sizeof(value)) == 1 &&
				value[0] == '0');
		if (FAILED(make_copier(dev, b))) {
			umd_log("blt: the copier could not be made", 0);
			b->broken = TRUE;
		}
	}
	return b;
}

// A texture of the device over a surface, by its token.
static HRESULT surface_texture(ID3D11Device1 *device, ULONG64 token, UINT width, UINT height, UINT format, UINT bind,
			       ID3D11Texture2D **out)
{
	SURFACE_IMPORT_NEXT import_next =
		(SURFACE_IMPORT_NEXT)(void *)GetProcAddress(winemetal_module(), "RuxnSurfaceImportNext");
	D3D11_TEXTURE2D_DESC d;

	if (!import_next || !import_next(token, width, height))
		return E_FAIL;
	umd_zero(&d, sizeof(d));
	d.Width = width;
	d.Height = height;
	d.MipLevels = d.ArraySize = d.SampleDesc.Count = 1;
	d.Format = (DXGI_FORMAT)format;
	d.Usage = D3D11_USAGE_DEFAULT;
	d.BindFlags = bind;
	return ID3D11Device1_CreateTexture2D(device, &d, NULL, out);
}

static HRESULT take_surfaces_direct(ID3D11Device1 *device, struct umd_blt *b, struct umd_blt_pair *p,
				    ULONG64 src_tok, UINT sw, UINT sh, UINT sf, ULONG64 dst_tok, UINT dw, UINT dh,
				    UINT df)
{
	HRESULT hr;

	drop_pair(b, p);
	hr = surface_texture(device, src_tok, sw, sh, sf, D3D11_BIND_SHADER_RESOURCE, &p->src);
	if (SUCCEEDED(hr))
		hr = surface_texture(device, dst_tok, dw, dh, df, D3D11_BIND_RENDER_TARGET, &p->dst);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateShaderResourceView(device, (ID3D11Resource *)p->src, NULL, &p->srv);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateRenderTargetView(device, (ID3D11Resource *)p->dst, NULL, &p->rtv);
	if (FAILED(hr)) {
		drop_pair(b, p);
		return hr;
	}
	p->src_token = src_tok;
	p->dst_token = dst_tok;
	p->src_width = sw;
	p->src_height = sh;
	p->src_format = sf;
	p->width = dw;
	p->height = dh;
	p->dst_format = df;
	return S_OK;
}

static struct umd_blt_pair *get_pair(ID3D11Device1 *device, struct umd_blt *b, ULONG64 src_tok, UINT sw, UINT sh,
				     UINT sf, ULONG64 dst_tok, UINT dw, UINT dh, UINT df)
{
	struct umd_blt_pair *slot = NULL;
	HRESULT hr;
	UINT i;

	for (i = 0; i < UMD_BLT_CACHE; i++) {
		struct umd_blt_pair *p = &b->pairs[i];

		if (p->src_token == src_tok && p->dst_token == dst_tok && p->src_width == sw && p->src_height == sh &&
		    p->src_format == sf && p->width == dw && p->height == dh && p->dst_format == df) {
			p->last_used = ++b->use_clock;
			return p;
		}
		if (!p->dst && !slot)
			slot = p;
	}
	if (!slot) {
		slot = &b->pairs[0];
		for (i = 1; i < UMD_BLT_CACHE; i++) {
			if (b->pairs[i].last_used < slot->last_used)
				slot = &b->pairs[i];
		}
	}
	hr = take_surfaces_direct(device, b, slot, src_tok, sw, sh, sf, dst_tok, dw, dh, df);
	if (FAILED(hr)) {
		umd_log("blt: the surfaces could not be taken", (ULONG)hr);
		return NULL;
	}
	slot->last_used = ++b->use_clock;
	return slot;
}

// GPU draw on dev->context_inner with isolated state: executes after the frame's
// draws and before async present completion, with no CPU wait.
static void draw_rect(UMD_DEVICE *dev, struct umd_blt *b, struct umd_blt_pair *p, float u0, float v0, float u1,
		      float v1, float dx, float dy, float dw, float dh)
{
	D3D11_VIEWPORT vp = { dx, dy, dw, dh, 0, 1 };
	ID3DDeviceContextState *prev = NULL;
	ID3D11ShaderResourceView *null_srv = NULL;
	ID3D11RenderTargetView *null_rtv = NULL;
	D3D11_MAPPED_SUBRESOURCE m;

	ID3D11DeviceContext1_SwapDeviceContextState(dev->context_inner, b->state, &prev);
	if (SUCCEEDED(ID3D11DeviceContext1_Map(dev->context_inner, (ID3D11Resource *)b->cb, 0,
					       D3D11_MAP_WRITE_DISCARD, 0, &m))) {
		float rect[4] = { u0, v0, u1 - u0, v1 - v0 };

		umd_copy(m.pData, rect, sizeof(rect));
		ID3D11DeviceContext1_Unmap(dev->context_inner, (ID3D11Resource *)b->cb, 0);
	}
	ID3D11DeviceContext1_OMSetRenderTargets(dev->context_inner, 1, &p->rtv, NULL);
	ID3D11DeviceContext1_RSSetViewports(dev->context_inner, 1, &vp);
	ID3D11DeviceContext1_IASetPrimitiveTopology(dev->context_inner, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D11DeviceContext1_VSSetShader(dev->context_inner, b->vs, NULL, 0);
	ID3D11DeviceContext1_VSSetConstantBuffers(dev->context_inner, 0, 1, &b->cb);
	ID3D11DeviceContext1_PSSetShader(dev->context_inner, b->ps, NULL, 0);
	ID3D11DeviceContext1_PSSetShaderResources(dev->context_inner, 0, 1, &p->srv);
	ID3D11DeviceContext1_PSSetSamplers(dev->context_inner, 0, 1, &b->sampler);
	ID3D11DeviceContext1_Draw(dev->context_inner, 3, 0);
	ID3D11DeviceContext1_PSSetShaderResources(dev->context_inner, 0, 1, &null_srv);
	ID3D11DeviceContext1_OMSetRenderTargets(dev->context_inner, 1, &null_rtv, NULL);
	if (prev) {
		ID3D11DeviceContext1_SwapDeviceContextState(dev->context_inner, prev, NULL);
		ID3DDeviceContextState_Release(prev);
	}
}

// Before any copy or conversion, while the frame is still in the game's
// target. bind_frame may have redirected the render target to a BGRA8
// composition buffer for this frame. UpdateSubresource consumes the CPU
// data before returning and leaves the pipeline bindings alone.
void umd_blt_overlay(UMD_DEVICE *dev, UMD_RESOURCE *src, UINT sub)
{
	struct umd_overlay overlay;
	struct umd_blt *b;
	ID3D11Resource *redirect = NULL;
	DXGI_FORMAT format;

	if (!dev->context_inner || !src || !src->inner || sub || src->type != D3D10DDIRESOURCE_TEXTURE2D ||
	    src->samples != 1 || src->mip_levels != 1 || src->array_size != 1)
		return;
	umd_lock(dev);
	b = dev->blt;
	if (b && b->saved && b->game_token == src->surface_token)
		ID3D11RenderTargetView_GetResource(b->targets[b->active], &redirect);
	format = redirect ? DXGI_FORMAT_B8G8R8A8_UNORM : (DXGI_FORMAT)src->format;
	if (umd_monitor_read(KOSM_FEED_API_D3D11, src->width, src->height, format, &overlay)) {
		const struct kosm_overlay_picture *p = overlay.picture;
		D3D11_BOX box = { p->x, p->y, 0, p->x + p->width, p->y + p->height, 1 };

		ID3D11DeviceContext1_UpdateSubresource(dev->context_inner, redirect ? redirect : src->inner,
						      0, &box, overlay.data, overlay.stride, 0);
		umd_monitor_drop(&overlay);
	}
	if (redirect)
		ID3D11Resource_Release(redirect);
	umd_unlock(dev);
}

// What the kernel driver answered of src's last blt. Its table is small and
// shared by all programs, so that it no longer knows a source takes back
// nothing learned before.
static void learn(UMD_RESOURCE *src, HRESULT hr, const struct ruxnwddm_escape_blt_dest *q)
{
	enum umd_blt_goes before = src->blt_goes;

	if (SUCCEEDED(hr) && q->dst_token)
		src->blt_goes = UMD_BLT_DEVICE;
	else if (SUCCEEDED(hr) && q->cpu_read)
		src->blt_goes = UMD_BLT_CPU;
	else if (before == UMD_BLT_UNSEEN)
		src->blt_goes = UMD_BLT_NOWHERE;
	if (src->blt_goes == before)
		return;
	if (src->blt_goes == UMD_BLT_CPU) {
		umd_log("blt: CPU target format, width, height",
			(ULONG64)q->format << 32 | q->width << 16 | q->height);
	} else if (src->blt_goes == UMD_BLT_NOWHERE) {
		umd_log("blt: missing destination for source", src->surface_token);
		umd_log("blt: escape HRESULT, status", (ULONG64)(UINT)hr << 32 | q->header.status);
	}
}

// The frame of src into the compositor's surface, once the kernel has named
// one on the device. Under the device's lock.
static void copy_on_device(UMD_DEVICE *dev, struct umd_blt *b, UMD_RESOURCE *src)
{
	struct ruxnwddm_escape_blt_dest q;
	ULONG64 src_tok = inner_token_of(src);
	BOOL asked = ++src->blt_count % ASK_EVERY == 0;

	b->presents++;
	if (src->blt_goes == UMD_BLT_DEVICE)
		asked |= !b->copy_pair || b->copy_pair->src_token != src_tok;
	if (asked) {
		HRESULT hr = ask(dev, src->surface_token, &q);

		learn(src, hr, &q);
		if (SUCCEEDED(hr) && q.dst_token) {
			if (!b->copy_pair || b->copy_pair->dst_token != q.dst_token) {
				umd_log("blt: destination token", q.dst_token);
				umd_log("blt: destination format, width, height",
					(ULONG64)q.format << 32 | q.width << 16 | q.height);
			}
			if (!b->copy_pair || q.dst_token != b->copy_pair->dst_token ||
			    src_tok != b->copy_pair->src_token || q.width != b->copy_pair->width ||
			    q.height != b->copy_pair->height) {
				b->copy_pair = get_pair(dev->inner, b, src_tok, src->width, src->height,
							concrete_format(src->format), q.dst_token, q.width, q.height,
							concrete_format(q.format));
			}
			b->last_src = (RECT){ q.src_left, q.src_top, q.src_right, q.src_bottom };
			b->last_dst = (RECT){ q.dst_left, q.dst_top, q.dst_right, q.dst_bottom };
		} else {
			// A lookup for a different back buffer must never draw the previous pair.
			b->copy_pair = NULL;
		}
	} else if (src->blt_goes != UMD_BLT_DEVICE) {
		b->copy_pair = NULL;
	}
	if (b->copy_pair) {
		float u0 = 0.0f, v0 = 0.0f, u1 = 1.0f, v1 = 1.0f;
		float dx = 0.0f, dy = 0.0f, dw = (float)b->copy_pair->width, dh = (float)b->copy_pair->height;

		if (b->last_src.right > b->last_src.left && b->last_src.bottom > b->last_src.top &&
		    src->width && src->height) {
			u0 = (float)b->last_src.left / (float)src->width;
			v0 = (float)b->last_src.top / (float)src->height;
			u1 = (float)b->last_src.right / (float)src->width;
			v1 = (float)b->last_src.bottom / (float)src->height;
		}
		if (b->last_dst.right > b->last_dst.left && b->last_dst.bottom > b->last_dst.top) {
			LONG dl = b->last_dst.left < 0 ? 0 : b->last_dst.left;
			LONG dt = b->last_dst.top < 0 ? 0 : b->last_dst.top;
			LONG dr = b->last_dst.right > (LONG)b->copy_pair->width ? (LONG)b->copy_pair->width : b->last_dst.right;
			LONG db = b->last_dst.bottom > (LONG)b->copy_pair->height ? (LONG)b->copy_pair->height : b->last_dst.bottom;

			if (dr > dl && db > dt) {
				dx = (float)dl;
				dy = (float)dt;
				dw = (float)(dr - dl);
				dh = (float)(db - dt);
			}
		}
		b->copy_pair->last_used = ++b->use_clock;
		draw_rect(dev, b, b->copy_pair, u0, v0, u1, v1, dx, dy, dw, dh);
		b->draws++;
		if (b->draws == 1 || b->presents % 120 == 0)
			umd_log("blt: presents, window draws", (ULONG64)b->presents << 32 | b->draws);
	}
}

// Before a blt present of src, by either DXGI entry: copies the frame if its
// target is on the device, and answers whether the present must find the
// frame finished, and whether the kernel driver is to write it should the
// target be one only the CPU reads.
//
// The kernel names a target only in the present itself, so a source's first
// present is made as if for the CPU: the window may never draw another. The
// kernel driver writes nothing but such targets. A flip-model window looks
// the same at first, as DXGI calls its presents blts too and the kernel sees
// none. DXGI rotates its buffers after each present, though, so from the
// second present of each it waits no more. For a CPU target waiting costs
// nothing: Windows waits in that present until it is done.
BOOL umd_blt_prepare(UMD_DEVICE *dev, UMD_RESOURCE *src, BOOL *fill_cpu)
{
	struct umd_blt *b;
	BOOL wait;

	*fill_cpu = FALSE;
	if (!dev->inner || !src || !src->surface_token)
		return FALSE;
	umd_lock(dev);
	b = ensure_copier(dev);
	if (b && !b->broken)
		copy_on_device(dev, b, src);
	wait = src->blt_goes == UMD_BLT_UNSEEN || src->blt_goes == UMD_BLT_CPU ||
	       (src->blt_goes == UMD_BLT_NOWHERE && !src->rotated);
	*fill_cpu = wait && b && b->fill_cpu;
	umd_unlock(dev);
	return wait;
}

// After such a present was taken: where it went, while the kernel driver
// still knows.
void umd_blt_presented(UMD_DEVICE *dev, UMD_RESOURCE *src)
{
	struct ruxnwddm_escape_blt_dest q;

	if (!dev->inner || !src || !src->surface_token ||
	    (src->blt_goes != UMD_BLT_UNSEEN && src->blt_goes != UMD_BLT_NOWHERE))
		return;
	HRESULT hr = ask(dev, src->surface_token, &q);

	learn(src, hr, &q);
}

// Optional bridge for legacy Blt windows on a CPU-composited desktop.
// Query the just-submitted present. There is no shared texture to import.
// Only a foreground client of this process with the exact source dimensions
// is eligible. DXGI does not give the UMD an HWND. Never borrow a screen DC.
static HRESULT read_window(UMD_DEVICE *dev, struct umd_blt *b, UMD_RESOURCE *src)
{
	UINT w = src->width, h = src->height, fmt = concrete_format(src->format);
	D3D11_MAPPED_SUBRESOURCE map;
	HRESULT hr;
	UINT x, y;

	if (!b->staging || w != b->staging_width || h != b->staging_height || fmt != b->staging_format) {
		D3D11_TEXTURE2D_DESC desc = { w, h, 1, 1, (DXGI_FORMAT)fmt, { 1, 0 },
					     D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ, 0 };

		release((IUnknown **)&b->staging);
		umd_free(b->pixels);
		b->pixels = umd_alloc((SIZE_T)w * h * sizeof(UINT));
		if (!b->pixels)
			return E_OUTOFMEMORY;
		hr = ID3D11Device1_CreateTexture2D(dev->inner, &desc, NULL, &b->staging);
		if (FAILED(hr) || !b->staging)
			return FAILED(hr) ? hr : E_FAIL;
		b->staging_width = w;
		b->staging_height = h;
		b->staging_format = fmt;
	}
	ID3D11DeviceContext1_CopyResource(dev->context_inner, (ID3D11Resource *)b->staging, src->inner);
	hr = ID3D11DeviceContext1_Map(dev->context_inner, (ID3D11Resource *)b->staging, 0, D3D11_MAP_READ, 0, &map);
	if (FAILED(hr))
		return hr;
	if (!map.pData || map.RowPitch < w * sizeof(UINT))
		hr = E_FAIL;
	else for (y = 0; y < h; y++) {
		const UINT *row = (const UINT *)((const BYTE *)map.pData + (SIZE_T)y * map.RowPitch);
		UINT *out = b->pixels + y * w;

		for (x = 0; x < w; x++) {
			UINT p = row[x];

			out[x] = fmt == DXGI_FORMAT_R8G8B8A8_UNORM ?
				0xff000000u | ((p & 255) << 16) | (p & 0xff00) | ((p >> 16) & 255) : p | 0xff000000u;
		}
	}
	ID3D11DeviceContext1_Unmap(dev->context_inner, (ID3D11Resource *)b->staging, 0);
	return hr;
}

static void stop_window(struct umd_blt *b)
{
	umd_compose_stop(b->composition);
	b->composition = NULL;
	release((IUnknown **)&b->saved);
	for (UINT i = 0; i < 2; i++) {
		release((IUnknown **)&b->targets[i]);
		b->tokens[i] = 0;
	}
	b->game_token = 0;
	b->attempted = FALSE;
}

// The original PresentCb has completed and the game's GPU writes are done.
// Look up the view again because the runtime can destroy views between frames.
static void finish_frame(UMD_DEVICE *dev, struct umd_blt *b, UMD_RESOURCE *src)
{
	UINT draws = 0;

	umd_lock(dev);
	for (UMD_VIEW *v = src->views; v; v = v->next) {
		if (v->inner != (ID3D11View *)b->targets[b->active])
			continue;
		ID3D11View_Release(v->inner);
		v->inner = b->saved;
		b->saved = NULL;
		umd_view_rebind(dev);
		draws = dev->draws - b->start_draws;
		break;
	}
	release((IUnknown **)&b->saved);
	umd_unlock(dev);
	if (draws)
		umd_log("compose: draws, token low", (ULONG64)draws << 32 | (UINT)b->tokens[b->active]);
	umd_compose_submit(b->composition, draws != 0);
}

// A single, non-preserving legacy render target. Bind the available
// composition buffer for the next frame, keeping the game's depth view.
static HRESULT bind_frame(UMD_DEVICE *dev, struct umd_blt *b, UMD_RESOURCE *src, ULONG64 token)
{
	UMD_VIEW *rt = NULL;
	UINT i;

	for (UMD_VIEW *v = src->views; v; v = v->next) {
		if (v->kind != UMD_VIEW_RENDER_TARGET)
			continue;
		if (rt || !v->inner || v->desc.rtv.Format != DXGI_FORMAT_R8G8B8A8_UNORM)
			return E_FAIL;
		rt = v;
	}
	if (!rt)
		return S_FALSE;
	for (i = 0; i < 2 && b->tokens[i] && b->tokens[i] != token; i++)
		;
	if (i == 2)
		return E_FAIL;
	if (!b->targets[i]) {
		ID3D11Texture2D *tex = NULL;
		HRESULT hr = surface_texture(dev->inner, token, src->width, src->height,
					     DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET, &tex);

		if (SUCCEEDED(hr) && tex)
			hr = ID3D11Device1_CreateRenderTargetView(dev->inner, (ID3D11Resource *)tex, NULL,
								  &b->targets[i]);
		release((IUnknown **)&tex);
		if (FAILED(hr) || !b->targets[i]) {
			umd_log("compose: import failed", (UINT)hr);
			return E_FAIL;
		}
		b->tokens[i] = token;
		umd_log("compose: imported surface", token);
	}
	b->active = i;
	b->start_draws = dev->draws;
	b->saved = rt->inner;
	rt->inner = (ID3D11View *)b->targets[i];
	ID3D11View_AddRef(rt->inner);
	umd_view_rebind(dev);
	return S_OK;
}

static void prepare_frame(UMD_DEVICE *dev, struct umd_blt *b, UMD_RESOURCE *src, HWND hwnd)
{
	ULONG64 token;
	HRESULT bound;

	if (!b->attempted) {
		BOOL busy;
		b->composition = umd_compose_start(hwnd, src->width, src->height, &busy);
		if (busy)
			return;
		b->attempted = TRUE;
		b->game_token = src->surface_token;
		b->target = hwnd;
		umd_log("compose: started, game source", b->composition ? b->game_token : 0);
	}
	if (hwnd != b->target || b->game_token != src->surface_token)
		return;
	token = umd_compose_acquire(b->composition);
	if (!token)
		return;
	umd_lock(dev);
	bound = bind_frame(dev, b, src, token);
	umd_unlock(dev);
	// A ResizeBuffers client can create its RTV lazily on the next frame.
	if (bound != S_OK)
		umd_compose_submit(b->composition, FALSE);
	if (FAILED(bound)) {
		umd_log("compose: no matching render target", token);
		stop_window(b);
		b->gpu_window = FALSE;
	}
}

void umd_blt_window(UMD_DEVICE *dev, UMD_RESOURCE *src)
{
	struct umd_blt *b = dev->blt;
	struct ruxnwddm_escape_blt_dest q;
	UINT fmt = concrete_format(src->format);
	BITMAPINFO info = { 0 };
	HWND hwnd;
	DWORD owner = 0;
	RECT client;
	HDC dc;
	HRESULT hr;
	int lines;
	BOOL report;

	if (b && b->saved && b->game_token == src->surface_token)
		finish_frame(dev, b, src);
	if (!b || (!b->cpu_window && !b->gpu_window) || !src->inner || !src->width || !src->height ||
	    src->width > 8192 || src->height > 8192 || src->samples > 1 || src->mip_levels != 1 ||
	    src->array_size != 1 || (fmt != DXGI_FORMAT_R8G8B8A8_UNORM && fmt != DXGI_FORMAT_B8G8R8A8_UNORM))
		return;
	if (FAILED(ask(dev, src->surface_token, &q)) || q.header.status || !q.cpu_read ||
	    q.dst_token || !q.width || !q.height)
		return;
	report = dev->presents == 1 || dev->presents == 119;
	hwnd = GetForegroundWindow();
	if (!hwnd || !GetWindowThreadProcessId(hwnd, &owner) || owner != GetCurrentProcessId() ||
	    !IsWindowVisible(hwnd) || IsIconic(hwnd) || !GetClientRect(hwnd, &client) ||
	    client.right <= 0 || client.bottom <= 0) {
		if (report)
			umd_log("blt: no matching foreground client, owner", owner);
		return;
	}
	if (b->gpu_window) {
		// Redirection surfaces can include row padding. Match the actual
		// destination rectangle or the visible client, never its pitch.
		BOOL covers = q.dst_left == 0 && q.dst_top == 0 && q.dst_right == client.right &&
			      q.dst_bottom == client.bottom;
		if (fmt == DXGI_FORMAT_R8G8B8A8_UNORM &&
		    (covers || (q.width == (UINT)client.right && q.height == (UINT)client.bottom) ||
		     (src->width == (UINT)client.right && src->height == (UINT)client.bottom &&
		      q.width >= src->width && q.width - src->width < 64 && q.height == src->height)))
			prepare_frame(dev, b, src, hwnd);
		return;
	}
	if (q.width != src->width || q.height != src->height ||
	    client.right != (LONG)src->width || client.bottom != (LONG)src->height)
		return;
	umd_lock(dev);
	hr = read_window(dev, b, src);
	umd_unlock(dev);
	if (FAILED(hr)) {
		if (report)
			umd_log("blt: window readback failed", (UINT)hr);
		return;
	}
	info.bmiHeader.biSize = sizeof(info.bmiHeader);
	info.bmiHeader.biWidth = (LONG)src->width;
	info.bmiHeader.biHeight = -(LONG)src->height;
	info.bmiHeader.biPlanes = 1;
	info.bmiHeader.biBitCount = 32;
	info.bmiHeader.biCompression = BI_RGB;
	if (hwnd != GetForegroundWindow() || !GetWindowThreadProcessId(hwnd, &owner) ||
	    owner != GetCurrentProcessId() || !(dc = GetDC(hwnd)))
		return;
	lines = SetDIBitsToDevice(dc, 0, 0, src->width, src->height, 0, 0, 0, src->height,
				  b->pixels, &info, DIB_RGB_COLORS);
	GdiFlush();
	ReleaseDC(hwnd, dc);
	if (lines == (int)src->height) {
		// Let the compositor consume the GDI update before DXGI resumes.
		hr = DwmFlush();
		if (report && FAILED(hr))
			umd_log("blt: window composition flush failed", (UINT)hr);
		b->window_frames++;
	}
	if (report)
		umd_log("blt: window frames, DIB lines", (ULONG64)b->window_frames << 32 | (UINT)lines);
}

// Before flipping a non-BGRA primary: GPU-only format conversion into its BGRA8 display surface.
void umd_blt_convert_primary(UMD_DEVICE *dev, UMD_RESOURCE *src)
{
	struct umd_blt *b;
	struct umd_blt_pair *p;

	if (!dev || !dev->inner || !src || !src->inner_token || !src->surface_token || !src->width || !src->height)
		return;
	umd_lock(dev);
	b = ensure_copier(dev);
	if (b && !b->broken) {
		p = get_pair(dev->inner, b, src->inner_token, src->width, src->height, primary_read_format(src->format),
			     src->surface_token, src->width, src->height, DXGI_FORMAT_B8G8R8A8_UNORM);
		if (p)
			draw_rect(dev, b, p, 0.0f, 0.0f, 1.0f, 1.0f, 0.0f, 0.0f, (float)src->width, (float)src->height);
	}
	umd_unlock(dev);
}

void umd_blt_forget(UMD_DEVICE *dev, ULONG64 tok1, ULONG64 tok2)
{
	struct umd_blt *b;
	UINT i;

	if (!dev || (!tok1 && !tok2))
		return;
	umd_lock(dev);
	b = dev->blt;
	if (b) {
		if (b->game_token && (tok1 == b->game_token || tok2 == b->game_token))
			stop_window(b);
		for (i = 0; i < UMD_BLT_CACHE; i++) {
			struct umd_blt_pair *p = &b->pairs[i];

			if (!p->dst && !p->src)
				continue;
			if ((tok1 && (p->src_token == tok1 || p->dst_token == tok1)) ||
			    (tok2 && (p->src_token == tok2 || p->dst_token == tok2)))
				drop_pair(b, p);
		}
	}
	umd_unlock(dev);
}

// GPU-only DXGI Blt/Blt1 between two resources (format conversion and sub-rect scaling).
HRESULT umd_blt_resources(UMD_DEVICE *dev, UMD_RESOURCE *src, UINT src_sub, const RECT *src_rect,
			  UMD_RESOURCE *dst, UINT dst_sub, const RECT *dst_rect, BOOL resolve)
{
	static BOOL logged_skip;
	RECT sr, dr;
	LONG sw, sh, dw, dh;
	UINT sf, df;

	if (umd_inner_work_lost(dev))
		return D3DDDIERR_DEVICEREMOVED;
	if (!dev->inner || !src || !dst || !src->inner || !dst->inner || !src->width || !src->height ||
	    !dst->width || !dst->height)
		return S_OK;
	sr.left = 0;
	sr.top = 0;
	sr.right = (LONG)src->width;
	sr.bottom = (LONG)src->height;
	if (src_rect && src_rect->right > src_rect->left && src_rect->bottom > src_rect->top)
		sr = *src_rect;
	dr.left = 0;
	dr.top = 0;
	dr.right = (LONG)dst->width;
	dr.bottom = (LONG)dst->height;
	if (dst_rect && dst_rect->right > dst_rect->left && dst_rect->bottom > dst_rect->top)
		dr = *dst_rect;
	sw = sr.right - sr.left;
	sh = sr.bottom - sr.top;
	dw = dr.right - dr.left;
	dh = dr.bottom - dr.top;
	if (sw <= 0 || sh <= 0 || dw <= 0 || dh <= 0)
		return S_OK;
	if (!dev->blt_presents++) {
		umd_log("dxgi blt: src/dst format", (ULONG64)src->format << 32 | dst->format);
		umd_log("dxgi blt: src/dst tokens",
			(ULONG64)(src->surface_token != 0) << 32 | (dst->surface_token != 0));
	}
	sf = concrete_format(src->format);
	df = concrete_format(dst->format);
	if (!resolve && sf == df && sw == dw && sh == dh && src->samples <= 1 && dst->samples <= 1 &&
	    sr.left >= 0 && sr.top >= 0 && dr.left >= 0 && dr.top >= 0) {
		D3D11_BOX box = { (UINT)sr.left, (UINT)sr.top, 0, (UINT)sr.right, (UINT)sr.bottom, 1 };

		umd_lock(dev);
		ID3D11DeviceContext1_CopySubresourceRegion(dev->context_inner, dst->inner, dst_sub, (UINT)dr.left,
							   (UINT)dr.top, 0, src->inner, src_sub, &box);
		umd_unlock(dev);
		return S_OK;
	}
	if (resolve && src->samples > 1 && dst->samples <= 1 && sf == df) {
		umd_lock(dev);
		ID3D11DeviceContext1_ResolveSubresource(dev->context_inner, dst->inner, dst_sub, src->inner, src_sub,
							(DXGI_FORMAT)df);
		umd_unlock(dev);
		return S_OK;
	}
	if (inner_token_of(src) && inner_token_of(dst) && src_sub == 0 && dst_sub == 0) {
		ULONG64 src_tok = inner_token_of(src);
		ULONG64 dst_tok = inner_token_of(dst);
		struct umd_blt_pair *p;
		struct umd_blt *b;

		umd_lock(dev);
		b = ensure_copier(dev);
		if (b && !b->broken) {
			p = get_pair(dev->inner, b, src_tok, src->width, src->height, sf, dst_tok, dst->width,
				     dst->height, df);
			if (p)
				draw_rect(dev, b, p, (float)sr.left / src->width, (float)sr.top / src->height,
					  (float)sr.right / src->width, (float)sr.bottom / src->height, (float)dr.left,
					  (float)dr.top, (float)dw, (float)dh);
		}
		umd_unlock(dev);
		return S_OK;
	}
	if (!logged_skip) {
		logged_skip = TRUE;
		umd_log("dxgi blt: skipped (no surface)", (ULONG64)src->format << 32 | dst->format);
	}
	return S_OK;
}

void umd_blt_destroy(UMD_DEVICE *dev)
{
	struct umd_blt *b = dev->blt;

	if (!b)
		return;
	stop_window(b);
	drop_surfaces(b);
	release((IUnknown **)&b->staging);
	umd_free(b->pixels);
	release((IUnknown **)&b->cb);
	release((IUnknown **)&b->sampler);
	release((IUnknown **)&b->vs);
	release((IUnknown **)&b->ps);
	release((IUnknown **)&b->state);
	umd_free(b);
	dev->blt = NULL;
}
