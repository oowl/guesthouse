// SPDX-License-Identifier: MIT
//
// The shader compiler's functions that DXMT's Direct3D side takes from
// winemetal.dll (airconv_public.h): SM50Initialize, SM50Compile and their
// kin.
//
// By default they are DXMT's airconv itself, built for Windows on arm64
// with LLVM 15 from source and linked in (airconv-build.sh): DXBC in, a
// library for the device out, inside the guest, with no compiler of the
// host vendor's anywhere. airconv's own symbols are renamed airconv_SM50*
// at build time (build.sh), so these exports can stand in front of them.
//
// With RUXN_SHADERS=standin in the environment they are the first slice's
// stand-in instead: only the triangle's two DXBC shaders, matched byte for
// byte, answered with the libraries glslang and our airc made
// (libraries.h). It stays so that a run can draw exactly what run rk1 drew
// before trying airconv's libraries on the device.
//
// With RUXN_SHADER_DUMP set to a folder, every shader airconv compiles is
// written there, its DXBC and the library, named by the DXBC's hash, so a
// run's shaders can be looked at on the Mac afterwards.
//
// Persistent guest AIR shader cache: compiled .metallib bitcode blobs are
// keyed by a SHA-256 over the cache schema, entry point, DXBC hash(es),
// FunctionName, and every SM50_SHADER_* compilation argument struct, and
// stored under %LOCALAPPDATA%\ruxn\air-cache\<hex>.rxac (override directory
// with RUXN_AIR_CACHE_DIR; disable with RUXN_AIR_CACHE=0).

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define WIN_EXPORT
#include "airconv_public.h"
#include "winemetal_pvg.h"

void wm_aircache_note_store(const char *dir);
void wm_aircache_touch_if_old(const char *path);

#include "triangle_dxbc.h"
// Built without the stand-in (build.sh with RUXN_STANDIN=0), there are no
// libraries to answer the triangle with, and RUXN_SHADERS=standin refuses.
#ifndef RUXN_NO_STANDIN
#include "libraries.h"
#else
static const unsigned char tri_vert_metallib[1], tri_frag_metallib[1];
#endif

#define SHADER_API __declspec(dllexport)

#ifdef _WIN64
static inline sm50_ptr64_t to_sm50_ptr64(const void *p)
{
	return (sm50_ptr64_t)p;
}
static inline void *from_sm50_ptr64(sm50_ptr64_t p)
{
	return (void *)p;
}
#define SM50_PTR64_NULL NULL
#else
static inline sm50_ptr64_t to_sm50_ptr64(const void *p)
{
	sm50_ptr64_t v = { (uint64_t)(uintptr_t)p };
	return v;
}
static inline void *from_sm50_ptr64(sm50_ptr64_t p)
{
	return (void *)(uintptr_t)p.impl;
}
#define SM50_PTR64_NULL { 0 }
#endif

// airconv's functions, under the names build.sh gives them.
int airconv_SM50Initialize(const void *, size_t, sm50_shader_t *, struct MTL_SHADER_REFLECTION *,
			   sm50_error_t *);
static int standin_none(const char *what, sm50_error_t *error);
int airconv_SM50InitializeFoldedVertex(const void *, size_t, const void *, size_t, sm50_shader_t *,
				       struct MTL_SHADER_REFLECTION *, sm50_error_t *);
int airconv_SM50InitializeFoldedVertexEx(const void *, size_t, const void *, size_t, sm50_shader_t *,
					 struct MTL_SHADER_REFLECTION *, sm50_error_t *, uint32_t *);
void airconv_SM50Destroy(sm50_shader_t);
int airconv_SM50Compile(sm50_shader_t, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *, const char *,
			sm50_bitcode_t *, sm50_error_t *);
void airconv_SM50GetCompiledBitcode(sm50_bitcode_t, struct SM50_COMPILED_BITCODE *);
void airconv_SM50DestroyBitcode(sm50_bitcode_t);
size_t airconv_SM50GetErrorMessage(sm50_error_t, char *, size_t);
void airconv_SM50FreeError(sm50_error_t);
int airconv_SM50CompileTessellationPipelineHull(sm50_shader_t, sm50_shader_t,
						struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
						const char *, sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileTessellationPipelineDomain(sm50_shader_t, sm50_shader_t,
						  struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
						  const char *, sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileGeometryPipelineVertex(sm50_shader_t, sm50_shader_t,
					      struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
					      const char *, sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileGeometryPipelineGeometry(sm50_shader_t, sm50_shader_t,
						struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
						const char *, sm50_bitcode_t *, sm50_error_t *);
void airconv_SM50GetArgumentsInfo(sm50_shader_t, struct MTL_SM50_SHADER_ARGUMENT *,
				  struct MTL_SM50_SHADER_ARGUMENT *);

static INIT_ONCE mode_once = INIT_ONCE_STATIC_INIT;
static bool standin;
static char dump_dir[MAX_PATH];
static bool cache_enabled;
static char cache_dir[MAX_PATH];
static volatile LONG cache_hits;
static volatile LONG cache_misses;

#define AIR_CACHE_MAGIC		0x43415852u	// "RXAC"
// Raise this and the key schema whenever translation changes. Version 5
// orders Direct3D 12's rasterizer ordered views.
#define AIR_CACHE_VERSION	6u
#define AIR_CACHE_MAX_BYTES	(64u * 1024u * 1024u)

static void ensure_cache_dir(void)
{
	char val[16];
	char base[MAX_PATH];
	DWORD n;

	if (GetEnvironmentVariableA("RUXN_AIR_CACHE", val, sizeof(val)) && !strcmp(val, "0"))
		return;
	n = GetEnvironmentVariableA("RUXN_AIR_CACHE_DIR", cache_dir, sizeof(cache_dir) - 48);
	if (n > 0 && n < sizeof(cache_dir) - 48) {
		if (!CreateDirectoryA(cache_dir, NULL) && GetLastError() != ERROR_ALREADY_EXISTS) {
			cache_dir[0] = 0;
			return;
		}
		cache_enabled = true;
		return;
	}
	cache_dir[0] = 0;
	n = GetEnvironmentVariableA("LOCALAPPDATA", base, sizeof(base));
	if (!n || n + 32 >= MAX_PATH)
		return;
	snprintf(cache_dir, sizeof(cache_dir), "%s\\ruxn", base);
	if (!CreateDirectoryA(cache_dir, NULL) && GetLastError() != ERROR_ALREADY_EXISTS) {
		cache_dir[0] = 0;
		return;
	}
	snprintf(cache_dir, sizeof(cache_dir), "%s\\ruxn\\air-cache", base);
	if (!CreateDirectoryA(cache_dir, NULL) && GetLastError() != ERROR_ALREADY_EXISTS) {
		cache_dir[0] = 0;
		return;
	}
	cache_enabled = true;
}

static BOOL CALLBACK read_mode(PINIT_ONCE once, PVOID param, PVOID *context)
{
	char value[16];

	(void)once, (void)param, (void)context;
	standin = GetEnvironmentVariableA("RUXN_SHADERS", value, sizeof(value)) &&
		  !strcmp(value, "standin");
	if (!GetEnvironmentVariableA("RUXN_SHADER_DUMP", dump_dir, sizeof(dump_dir) - 40))
		dump_dir[0] = 0;
	if (!standin)
		ensure_cache_dir();
	pvg_log("shaders: %s (air cache %s)",
		standin ? "the triangle's stand-in" : "airconv, in the guest",
		cache_enabled ? cache_dir : "off");
	return TRUE;
}

bool wm_shader_standin(void)
{
	InitOnceExecuteOnce(&mode_once, read_mode, NULL, NULL);
	return standin;
}

static uint64_t fnv1a(const void *data, size_t length)
{
	const unsigned char *p = data;
	uint64_t h = 0xcbf29ce484222325ull;

	while (length--)
		h = (h ^ *p++) * 0x100000001b3ull;
	return h;
}

static void dump(uint64_t hash, const char *suffix, const void *data, size_t size)
{
	char path[MAX_PATH];
	FILE *f;

	if (!dump_dir[0])
		return;
	snprintf(path, sizeof(path), "%s\\%016llx%s", dump_dir, (unsigned long long)hash, suffix);
	f = fopen(path, "wb");
	if (!f)
		return;
	fwrite(data, 1, size, f);
	fclose(f);
}

// ---------------------------------------------------------------------
// The stand-in: the triangle's two shaders, and errors as plain strings.

struct standin_shader {
	int which;	// 0 vertex, 1 pixel
	struct SM50_COMPILED_BITCODE bitcode;
};

static struct standin_shader standin_shaders[2] = {
	{ 0, { SM50_PTR64_NULL, sizeof(tri_vert_metallib) } },
	{ 1, { SM50_PTR64_NULL, sizeof(tri_frag_metallib) } },
};

static bool same_bytes(const void *a, uint64_t a_length, const void *b, uint64_t b_length)
{
	return a_length == b_length && !memcmp(a, b, a_length);
}

static sm50_error_t standin_error(const char *text)
{
	pvg_log("FAILED: %s", text);
	return to_sm50_ptr64(_strdup(text));
}

static int standin_initialize(const void *code, size_t size, sm50_shader_t *shader,
			      struct MTL_SHADER_REFLECTION *refl, sm50_error_t *error)
{
	int which = -1;
	char text[128];

#ifdef RUXN_NO_STANDIN
	(void)standin_shaders;
	if (error)
		*error = standin_error("SM50Initialize: this winemetal.dll was built without the stand-in");
	return 1;
#endif
	if (same_bytes(code, size, triangle_vs_dxbc, sizeof(triangle_vs_dxbc)))
		which = 0;
	else if (same_bytes(code, size, triangle_ps_dxbc, sizeof(triangle_ps_dxbc)))
		which = 1;
	if (which < 0) {
		snprintf(text, sizeof(text), "SM50Initialize: a shader of %zu bytes (FNV-1a %016llx) that is "
			 "not one of the triangle's", size, (unsigned long long)fnv1a(code, size));
		if (error)
			*error = standin_error(text);
		return 1;
	}
	standin_shaders[0].bitcode.Data = to_sm50_ptr64(tri_vert_metallib);
	standin_shaders[1].bitcode.Data = to_sm50_ptr64(tri_frag_metallib);
	// As airconv reflects these two: no constant buffers, samplers or
	// views, two output (or input) registers, one render target.
	if (refl) {
		memset(refl, 0, sizeof(*refl));
		refl->ConstanttBufferTableBindIndex = ~0u;
		refl->ArgumentBufferBindIndex = ~0u;
		refl->NumOutputElement = 2;
		if (which == 1)
			refl->PixelShader.ValidRenderTargets = 1;
	}
	*shader = to_sm50_ptr64(&standin_shaders[which]);
	pvg_log("SM50Initialize: the triangle's %s shader (stand-in)", which ? "pixel" : "vertex");
	return 0;
}

// ---------------------------------------------------------------------
// SHA-256 + persistent AIR bitcode cache.

struct wm_sha256 {
	uint32_t state[8];
	uint64_t total;
	uint8_t buf[64];
	size_t used;
};

static const uint32_t sha256_k[64] = {
	0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u, 0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
	0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u, 0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
	0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu, 0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
	0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u, 0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
	0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u, 0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
	0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u, 0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
	0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u, 0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
	0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u, 0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u,
};

static inline uint32_t rotr32(uint32_t v, unsigned n)
{
	return (v >> n) | (v << (32 - n));
}

static void sha256_transform(struct wm_sha256 *ctx, const uint8_t block[64])
{
	uint32_t w[64], a, b, c, d, e, f, g, h, s0, s1, ch, maj, t1, t2;
	int i;

	for (i = 0; i < 16; i++) {
		w[i] = ((uint32_t)block[i * 4] << 24) | ((uint32_t)block[i * 4 + 1] << 16) |
		       ((uint32_t)block[i * 4 + 2] << 8) | (uint32_t)block[i * 4 + 3];
	}
	for (i = 16; i < 64; i++) {
		s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
		s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
		w[i] = w[i - 16] + s0 + w[i - 7] + s1;
	}
	a = ctx->state[0];
	b = ctx->state[1];
	c = ctx->state[2];
	d = ctx->state[3];
	e = ctx->state[4];
	f = ctx->state[5];
	g = ctx->state[6];
	h = ctx->state[7];
	for (i = 0; i < 64; i++) {
		s1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
		ch = (e & f) ^ ((~e) & g);
		t1 = h + s1 + ch + sha256_k[i] + w[i];
		s0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
		maj = (a & b) ^ (a & c) ^ (b & c);
		t2 = s0 + maj;
		h = g;
		g = f;
		f = e;
		e = d + t1;
		d = c;
		c = b;
		b = a;
		a = t1 + t2;
	}
	ctx->state[0] += a;
	ctx->state[1] += b;
	ctx->state[2] += c;
	ctx->state[3] += d;
	ctx->state[4] += e;
	ctx->state[5] += f;
	ctx->state[6] += g;
	ctx->state[7] += h;
}

static void sha256_init(struct wm_sha256 *ctx)
{
	static const uint32_t iv[8] = {
		0x6a09e667u, 0xbb67ae85u, 0x3c6ef372u, 0xa54ff53au,
		0x510e527fu, 0x9b05688cu, 0x1f83d9abu, 0x5be0cd19u,
	};
	memcpy(ctx->state, iv, sizeof(iv));
	ctx->total = 0;
	ctx->used = 0;
}

static void sha256_update(struct wm_sha256 *ctx, const void *data, size_t len)
{
	const uint8_t *p = data;

	if (!len)
		return;
	ctx->total += len;
	while (len > 0) {
		size_t take = 64 - ctx->used;
		if (take > len)
			take = len;
		memcpy(ctx->buf + ctx->used, p, take);
		ctx->used += take;
		p += take;
		len -= take;
		if (ctx->used == 64) {
			sha256_transform(ctx, ctx->buf);
			ctx->used = 0;
		}
	}
}

static void sha256_final(struct wm_sha256 *ctx, uint8_t out[32])
{
	uint64_t bits = ctx->total * 8;
	uint8_t pad[64] = { 0x80 };
	uint8_t len_be[8];
	size_t pad_len;
	int i;

	pad_len = (ctx->used < 56) ? (56 - ctx->used) : (120 - ctx->used);
	sha256_update(ctx, pad, pad_len);
	for (i = 0; i < 8; i++)
		len_be[i] = (uint8_t)(bits >> (56 - 8 * i));
	sha256_update(ctx, len_be, 8);
	for (i = 0; i < 8; i++) {
		out[i * 4] = (uint8_t)(ctx->state[i] >> 24);
		out[i * 4 + 1] = (uint8_t)(ctx->state[i] >> 16);
		out[i * 4 + 2] = (uint8_t)(ctx->state[i] >> 8);
		out[i * 4 + 3] = (uint8_t)ctx->state[i];
	}
}

static void sha256_bytes(const void *data, size_t len, uint8_t out[32])
{
	struct wm_sha256 ctx;

	sha256_init(&ctx);
	sha256_update(&ctx, data, len);
	sha256_final(&ctx, out);
}

#define HASH_U8(c, v)  do { uint8_t _x = (uint8_t)(v); sha256_update((c), &_x, 1); } while (0)
#define HASH_U32(c, v) do { uint32_t _x = (uint32_t)(v); sha256_update((c), &_x, 4); } while (0)
#define HASH_U64(c, v) do { uint64_t _x = (uint64_t)(v); sha256_update((c), &_x, 8); } while (0)

struct wm_shader_wrap {
	sm50_shader_t inner;
	uint8_t dxbc_sha[32];
	size_t dxbc_size;
};

struct wm_bitcode_wrap {
	bool from_cache;
	sm50_bitcode_t inner;
	void *data;
	size_t size;
};

struct wm_cache_hdr {
	uint32_t magic;
	uint32_t version;
	uint32_t data_size;
	uint32_t reserved;
	uint64_t data_fnv1a;
};

static bool hash_compile_args(struct wm_sha256 *ctx, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args)
{
	struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *cur;

	for (cur = args; cur; cur = cur->next) {
		HASH_U32(ctx, cur->type);
		switch (cur->type) {
		case SM50_SHADER_EMULATE_VERTEX_STREAM_OUTPUT: {
			const struct SM50_SHADER_EMULATE_VERTEX_STREAM_OUTPUT_DATA *d =
				(const struct SM50_SHADER_EMULATE_VERTEX_STREAM_OUTPUT_DATA *)cur;
			uint32_t i;

			if (d->num_elements && !d->elements)
				return false;
			HASH_U32(ctx, d->num_output_slots);
			HASH_U32(ctx, d->num_elements);
			for (i = 0; i < 4; i++)
				HASH_U32(ctx, d->strides[i]);
			for (i = 0; i < d->num_elements; i++) {
				HASH_U32(ctx, d->elements[i].reg_id);
				HASH_U32(ctx, d->elements[i].component);
				HASH_U32(ctx, d->elements[i].output_slot);
				HASH_U32(ctx, d->elements[i].offset);
			}
			break;
		}
		case SM50_SHADER_COMMON: {
			const struct SM50_SHADER_COMMON_DATA *d =
				(const struct SM50_SHADER_COMMON_DATA *)cur;
			HASH_U32(ctx, d->metal_version);
			HASH_U32(ctx, d->flags);
			break;
		}
		case SM50_SHADER_PSO_PIXEL_SHADER: {
			const struct SM50_SHADER_PSO_PIXEL_SHADER_DATA *d =
				(const struct SM50_SHADER_PSO_PIXEL_SHADER_DATA *)cur;
			int i;

			HASH_U32(ctx, d->sample_mask);
			HASH_U8(ctx, d->dual_source_blending ? 1 : 0);
			HASH_U8(ctx, d->disable_depth_output ? 1 : 0);
			HASH_U32(ctx, d->unorm_output_reg_mask);
			for (i = 0; i < 8; i++)
				HASH_U32(ctx, d->pixel_formats[i]);
			break;
		}
		case SM50_SHADER_IA_INPUT_LAYOUT: {
			const struct SM50_SHADER_IA_INPUT_LAYOUT_DATA *d =
				(const struct SM50_SHADER_IA_INPUT_LAYOUT_DATA *)cur;
			uint32_t i;

			if (d->num_elements && !d->elements)
				return false;
			HASH_U32(ctx, d->index_buffer_format);
			HASH_U32(ctx, d->slot_mask);
			HASH_U32(ctx, d->num_elements);
			for (i = 0; i < d->num_elements; i++) {
				HASH_U32(ctx, d->elements[i].reg);
				HASH_U32(ctx, d->elements[i].slot);
				HASH_U32(ctx, d->elements[i].aligned_byte_offset);
				HASH_U32(ctx, d->elements[i].format);
				HASH_U32(ctx, d->elements[i].step_function);
				HASH_U32(ctx, d->elements[i].step_rate);
			}
			break;
		}
		case SM50_SHADER_GS_PASS_THROUGH: {
			const struct SM50_SHADER_GS_PASS_THROUGH_DATA *d =
				(const struct SM50_SHADER_GS_PASS_THROUGH_DATA *)cur;
			HASH_U32(ctx, d->DataEncoded);
			HASH_U8(ctx, d->RasterizationDisabled ? 1 : 0);
			break;
		}
		case SM50_SHADER_PSO_GEOMETRY_SHADER: {
			const struct SM50_SHADER_PSO_GEOMETRY_SHADER_DATA *d =
				(const struct SM50_SHADER_PSO_GEOMETRY_SHADER_DATA *)cur;
			HASH_U8(ctx, d->strip_topology ? 1 : 0);
			break;
		}
		case SM50_SHADER_PSO_TESSELLATOR: {
			const struct SM50_SHADER_PSO_TESSELLATOR_DATA *d =
				(const struct SM50_SHADER_PSO_TESSELLATOR_DATA *)cur;
			HASH_U32(ctx, d->max_potential_tess_factor);
			break;
		}
		case SM50_SHADER_CONSERVATIVE_RASTER: {
			const struct SM50_SHADER_CONSERVATIVE_RASTER_DATA *d =
				(const struct SM50_SHADER_CONSERVATIVE_RASTER_DATA *)cur;
			const struct wm_shader_wrap *stages[2] = { from_sm50_ptr64(d->geometry_shader),
								   from_sm50_ptr64(d->pixel_shader) };
			int i;

			HASH_U32(ctx, d->sample_count);
			HASH_U8(ctx, d->depth_clip ? 1 : 0);
			for (i = 0; i < 2; i++) {
				HASH_U8(ctx, stages[i] ? 1 : 0);
				if (!stages[i])
					continue;
				sha256_update(ctx, stages[i]->dxbc_sha, sizeof(stages[i]->dxbc_sha));
				HASH_U64(ctx, stages[i]->dxbc_size);
			}
			break;
		}
		case SM50_SHADER_ROOT_SIGNATURE:
		case SM50_SHADER_ROOT_SIGNATURE2: {
			const struct SM50_SHADER_ROOT_SIGNATURE_DATA *d =
				(const struct SM50_SHADER_ROOT_SIGNATURE_DATA *)cur;
			if (d->bytecode_length && !d->bytecode)
				return false;
			HASH_U64(ctx, d->bytecode_length);
			if (d->bytecode_length)
				sha256_update(ctx, d->bytecode, d->bytecode_length);
			break;
		}
		default:
			return false;
		}
	}
	HASH_U8(ctx, 0xff);
	return true;
}

static bool hash_compile_key(const char *tag, const struct wm_shader_wrap *s1,
			     const struct wm_shader_wrap *s2,
			     struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args,
			     const char *fn, char key_hex[33])
{
	static const char schema[] = "ruxn-air-cache-v6";	// with AIR_CACHE_VERSION
	struct wm_sha256 ctx;
	uint8_t digest[32];
	uint32_t fn_len;
	int i;

	sha256_init(&ctx);
	sha256_update(&ctx, schema, sizeof(schema));
	sha256_update(&ctx, tag, strlen(tag) + 1);
	sha256_update(&ctx, s1->dxbc_sha, sizeof(s1->dxbc_sha));
	HASH_U64(&ctx, s1->dxbc_size);
	if (s2) {
		HASH_U8(&ctx, 1);
		sha256_update(&ctx, s2->dxbc_sha, sizeof(s2->dxbc_sha));
		HASH_U64(&ctx, s2->dxbc_size);
	} else {
		HASH_U8(&ctx, 0);
	}
	fn_len = fn ? (uint32_t)strlen(fn) : 0;
	HASH_U32(&ctx, fn_len);
	if (fn_len)
		sha256_update(&ctx, fn, fn_len);
	if (!hash_compile_args(&ctx, args))
		return false;
	sha256_final(&ctx, digest);
	for (i = 0; i < 16; i++)
		snprintf(key_hex + i * 2, 3, "%02x", digest[i]);
	return true;
}

static void *cache_load(const char *key_hex, size_t *size_out)
{
	char path[MAX_PATH];
	HANDLE f;
	LARGE_INTEGER file_size;
	struct wm_cache_hdr hdr;
	DWORD got = 0;
	void *buf;

	*size_out = 0;
	snprintf(path, sizeof(path), "%s\\%s.rxac", cache_dir, key_hex);
	f = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL,
			OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return NULL;
	if (!GetFileSizeEx(f, &file_size) || file_size.QuadPart < (LONGLONG)sizeof(hdr) ||
	    file_size.QuadPart > (LONGLONG)(sizeof(hdr) + AIR_CACHE_MAX_BYTES)) {
		CloseHandle(f);
		return NULL;
	}
	if (!ReadFile(f, &hdr, sizeof(hdr), &got, NULL) || got != sizeof(hdr) ||
	    hdr.magic != AIR_CACHE_MAGIC || hdr.version != AIR_CACHE_VERSION ||
	    hdr.data_size == 0 ||
	    (LONGLONG)(sizeof(hdr) + hdr.data_size) != file_size.QuadPart) {
		CloseHandle(f);
		return NULL;
	}
	buf = malloc(hdr.data_size);
	if (!buf) {
		CloseHandle(f);
		return NULL;
	}
	if (!ReadFile(f, buf, hdr.data_size, &got, NULL) || got != hdr.data_size ||
	    fnv1a(buf, hdr.data_size) != hdr.data_fnv1a) {
		free(buf);
		CloseHandle(f);
		return NULL;
	}
	CloseHandle(f);
	wm_aircache_touch_if_old(path);
	*size_out = hdr.data_size;
	return buf;
}

static void cache_store(const char *key_hex, const void *data, size_t size)
{
	char final_path[MAX_PATH], tmp_path[MAX_PATH];
	struct wm_cache_hdr hdr;
	HANDLE f;
	DWORD wrote = 0;
	BOOL ok;

	if (!data || size == 0 || size > AIR_CACHE_MAX_BYTES)
		return;
	snprintf(final_path, sizeof(final_path), "%s\\%s.rxac", cache_dir, key_hex);
	snprintf(tmp_path, sizeof(tmp_path), "%s\\%s.tmp.%lu.%lu", cache_dir, key_hex,
		 (unsigned long)GetCurrentProcessId(), (unsigned long)GetCurrentThreadId());
	f = CreateFileA(tmp_path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return;
	hdr.magic = AIR_CACHE_MAGIC;
	hdr.version = AIR_CACHE_VERSION;
	hdr.data_size = (uint32_t)size;
	hdr.reserved = 0;
	hdr.data_fnv1a = fnv1a(data, size);
	ok = WriteFile(f, &hdr, sizeof(hdr), &wrote, NULL) && wrote == sizeof(hdr) &&
	     WriteFile(f, data, (DWORD)size, &wrote, NULL) && wrote == (DWORD)size;
	CloseHandle(f);
	if (!ok || !MoveFileExA(tmp_path, final_path, MOVEFILE_REPLACE_EXISTING))
		DeleteFileA(tmp_path);
	else
		wm_aircache_note_store(cache_dir);
}

// ---------------------------------------------------------------------
// The exports.

SHADER_API int SM50Initialize(const void *pBytecode, size_t BytecodeSize, sm50_shader_t *ppShader,
			      struct MTL_SHADER_REFLECTION *pRefl, sm50_error_t *ppError)
{
	uint64_t hash = fnv1a(pBytecode, BytecodeSize);
	sm50_shader_t inner = SM50_PTR64_NULL;
	struct wm_shader_wrap *w;
	int failed;

	if (wm_shader_standin())
		return standin_initialize(pBytecode, BytecodeSize, ppShader, pRefl, ppError);
	failed = airconv_SM50Initialize(pBytecode, BytecodeSize, &inner, pRefl, ppError);
	pvg_log("SM50Initialize: %zu bytes of DXBC, FNV-1a %016llx: %s", BytecodeSize,
		(unsigned long long)hash, failed ? "refused" : "taken");
	if (failed)
		return failed;
	w = malloc(sizeof(*w));
	if (!w) {
		airconv_SM50Destroy(inner);
		return 1;
	}
	w->inner = inner;
	w->dxbc_size = BytecodeSize;
	sha256_bytes(pBytecode, BytecodeSize, w->dxbc_sha);
	*ppShader = to_sm50_ptr64(w);
	dump(hash, ".dxbc", pBytecode, BytecodeSize);
	return 0;
}

// A vertex shader with a pass-through geometry shader folded in (airconv;
// the device has no mesh stage). Cached by the pair: the key is the SHA-256
// of the two shaders' own SHA-256s.
// The N-layer kind too (SM50InitializeFoldedVertexEx: *pMultiplier = N).
SHADER_API int SM50InitializeFoldedVertexEx(const void *pVertex, size_t VertexSize, const void *pGeometry,
					    size_t GeometrySize, sm50_shader_t *ppShader,
					    struct MTL_SHADER_REFLECTION *pRefl, sm50_error_t *ppError,
					    uint32_t *pMultiplier)
{
	sm50_shader_t inner = SM50_PTR64_NULL;
	struct wm_shader_wrap *w;
	uint8_t pair[64];
	uint32_t n = 1;
	int failed;

	if (wm_shader_standin())
		return standin_none("SM50InitializeFoldedVertex", ppError);
	failed = airconv_SM50InitializeFoldedVertexEx(pVertex, VertexSize, pGeometry, GeometrySize, &inner, pRefl,
						      ppError, &n);
	if (pMultiplier)
		*pMultiplier = n;
	pvg_log("SM50InitializeFoldedVertex: vs FNV-1a %016llx, gs FNV-1a %016llx: %s, %u layers",
		(unsigned long long)fnv1a(pVertex, VertexSize), (unsigned long long)fnv1a(pGeometry, GeometrySize),
		failed ? "refused" : "folded", n);
	if (failed)
		return failed;
	w = malloc(sizeof(*w));
	if (!w) {
		airconv_SM50Destroy(inner);
		return 1;
	}
	w->inner = inner;
	w->dxbc_size = VertexSize + GeometrySize;
	sha256_bytes(pVertex, VertexSize, pair);
	sha256_bytes(pGeometry, GeometrySize, pair + 32);
	sha256_bytes(pair, sizeof(pair), w->dxbc_sha);
	*ppShader = to_sm50_ptr64(w);
	return 0;
}

SHADER_API int SM50InitializeFoldedVertex(const void *pVertex, size_t VertexSize, const void *pGeometry,
					  size_t GeometrySize, sm50_shader_t *ppShader,
					  struct MTL_SHADER_REFLECTION *pRefl, sm50_error_t *ppError)
{
	sm50_shader_t inner = SM50_PTR64_NULL;
	int failed;

	if (wm_shader_standin())
		return standin_none("SM50InitializeFoldedVertex", ppError);
	// The pass-through kind only: fold, and refuse an N-layer result.
	failed = airconv_SM50InitializeFoldedVertex(pVertex, VertexSize, pGeometry, GeometrySize, &inner, pRefl,
						    ppError);
	if (failed)
		return failed;
	airconv_SM50Destroy(inner);
	return SM50InitializeFoldedVertexEx(pVertex, VertexSize, pGeometry, GeometrySize, ppShader, pRefl, ppError,
					    NULL);
}

SHADER_API void SM50Destroy(sm50_shader_t pShader)
{
	struct wm_shader_wrap *w = (struct wm_shader_wrap *)from_sm50_ptr64(pShader);

	if (!wm_shader_standin() && w) {
		airconv_SM50Destroy(w->inner);
		free(w);
	}
}

static int compile_with_cache(const char *tag, sm50_shader_t s1, sm50_shader_t s2,
			      struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *pArgs,
			      const char *FunctionName, sm50_bitcode_t *ppBitcode,
			      sm50_error_t *ppError,
			      int (*compile1)(sm50_shader_t, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
					      const char *, sm50_bitcode_t *, sm50_error_t *),
			      int (*compile2)(sm50_shader_t, sm50_shader_t,
					      struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
					      const char *, sm50_bitcode_t *, sm50_error_t *))
{
	struct wm_shader_wrap *w1 = (struct wm_shader_wrap *)from_sm50_ptr64(s1);
	struct wm_shader_wrap *w2 = (struct wm_shader_wrap *)from_sm50_ptr64(s2);
	struct wm_bitcode_wrap *bw;
	sm50_bitcode_t inner = SM50_PTR64_NULL;
	struct SM50_COMPILED_BITCODE out;
	const void *out_data;
	char key_hex[33];
	bool key_ok = false;
	int failed;

	if (!w1 || (compile2 && !w2))
		return 1;
	if (cache_enabled)
		key_ok = hash_compile_key(tag, w1, w2, pArgs, FunctionName, key_hex);
	if (key_ok) {
		size_t cached_size = 0;
		void *cached = cache_load(key_hex, &cached_size);

		if (cached) {
			bw = malloc(sizeof(*bw));
			if (bw) {
				LONG hits = InterlockedIncrement(&cache_hits);

				bw->from_cache = true;
				bw->inner = (sm50_bitcode_t)SM50_PTR64_NULL;
				bw->data = cached;
				bw->size = cached_size;
				*ppBitcode = to_sm50_ptr64(bw);
				pvg_log("%s %s: cache HIT (%zu bytes, hits=%ld misses=%ld)", tag,
					FunctionName ? FunctionName : "", cached_size, (long)hits,
					(long)cache_misses);
				dump(fnv1a(cached, cached_size), ".metallib", cached, cached_size);
				return 0;
			}
			free(cached);
		}
	}

	failed = compile2 ? compile2(w1->inner, w2->inner, pArgs, FunctionName, &inner, ppError)
			  : compile1(w1->inner, pArgs, FunctionName, &inner, ppError);
	if (failed) {
		pvg_log("FAILED: %s %s", tag, FunctionName ? FunctionName : "");
		return failed;
	}
	bw = malloc(sizeof(*bw));
	if (!bw) {
		airconv_SM50DestroyBitcode(inner);
		return 1;
	}
	bw->from_cache = false;
	bw->inner = inner;
	bw->data = NULL;
	bw->size = 0;
	*ppBitcode = to_sm50_ptr64(bw);

	airconv_SM50GetCompiledBitcode(inner, &out);
	out_data = from_sm50_ptr64(out.Data);
	if (key_ok) {
		LONG misses = InterlockedIncrement(&cache_misses);

		cache_store(key_hex, out_data, (size_t)out.Size);
		pvg_log("%s %s: cache MISS -> %llu bytes (hits=%ld misses=%ld)", tag,
			FunctionName ? FunctionName : "", (unsigned long long)out.Size,
			(long)cache_hits, (long)misses);
	} else {
		pvg_log("%s %s: a library of %llu bytes, FNV-1a %016llx", tag,
			FunctionName ? FunctionName : "", (unsigned long long)out.Size,
			(unsigned long long)fnv1a(out_data, (size_t)out.Size));
	}
	dump(fnv1a(out_data, (size_t)out.Size), ".metallib", out_data, (size_t)out.Size);
	return 0;
}

SHADER_API int SM50Compile(sm50_shader_t pShader, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *pArgs,
			   const char *FunctionName, sm50_bitcode_t *ppBitcode, sm50_error_t *ppError)
{
	if (wm_shader_standin()) {
		struct standin_shader *s = (struct standin_shader *)from_sm50_ptr64(pShader);
		*ppBitcode = to_sm50_ptr64(&s->bitcode);
		return 0;
	}
	return compile_with_cache("SM50Compile", pShader, (sm50_shader_t)SM50_PTR64_NULL, pArgs,
				  FunctionName, ppBitcode, ppError, airconv_SM50Compile, NULL);
}

SHADER_API void SM50GetCompiledBitcode(sm50_bitcode_t pBitcode, struct SM50_COMPILED_BITCODE *pData)
{
	if (wm_shader_standin()) {
		*pData = *(struct SM50_COMPILED_BITCODE *)from_sm50_ptr64(pBitcode);
	} else {
		struct wm_bitcode_wrap *bw = (struct wm_bitcode_wrap *)from_sm50_ptr64(pBitcode);

		if (bw->from_cache) {
			pData->Data = to_sm50_ptr64(bw->data);
			pData->Size = bw->size;
		} else {
			airconv_SM50GetCompiledBitcode(bw->inner, pData);
		}
	}
}

SHADER_API void SM50DestroyBitcode(sm50_bitcode_t pBitcode)
{
	struct wm_bitcode_wrap *bw = (struct wm_bitcode_wrap *)from_sm50_ptr64(pBitcode);

	if (!wm_shader_standin() && bw) {
		if (bw->from_cache)
			free(bw->data);
		else
			airconv_SM50DestroyBitcode(bw->inner);
		free(bw);
	}
}

SHADER_API size_t SM50GetErrorMessage(sm50_error_t pError, char *pBuffer, size_t BufferSize)
{
	const char *msg;
	size_t n;

	if (!wm_shader_standin())
		return airconv_SM50GetErrorMessage(pError, pBuffer, BufferSize);
	msg = (const char *)from_sm50_ptr64(pError);
	if (!msg || !BufferSize)
		return 0;
	n = strlen(msg);
	if (n > BufferSize)
		n = BufferSize;
	memcpy(pBuffer, msg, n);
	return n;
}

SHADER_API void SM50FreeError(sm50_error_t pError)
{
	if (wm_shader_standin())
		free(from_sm50_ptr64(pError));
	else
		airconv_SM50FreeError(pError);
}

// Geometry and tessellation go to airconv (and the AIR cache); the device
// has no mesh stage, so a pipeline that needs one fails when it is made.
static int standin_none(const char *what, sm50_error_t *error)
{
	char text[96];

	snprintf(text, sizeof(text), "%s: not in the stand-in", what);
	if (error)
		*error = standin_error(text);
	return 1;
}

#define PIPELINE_SHADER(name, tag)                                                                \
	SHADER_API int name(sm50_shader_t a, sm50_shader_t b,                                       \
			    struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args, const char *fn,     \
			    sm50_bitcode_t *out, sm50_error_t *error)                               \
	{                                                                                           \
		if (wm_shader_standin())                                                            \
			return standin_none(#name, error);                                          \
		return compile_with_cache(tag, a, b, args, fn, out, error, NULL, airconv_##name);   \
	}

PIPELINE_SHADER(SM50CompileTessellationPipelineHull, "Hull")
PIPELINE_SHADER(SM50CompileTessellationPipelineDomain, "Domain")
PIPELINE_SHADER(SM50CompileGeometryPipelineVertex, "GSVert")
PIPELINE_SHADER(SM50CompileGeometryPipelineGeometry, "GSGeom")

SHADER_API void SM50GetArgumentsInfo(sm50_shader_t pShader, struct MTL_SM50_SHADER_ARGUMENT *pConstantBuffers,
				     struct MTL_SM50_SHADER_ARGUMENT *pArguments)
{
	struct wm_shader_wrap *w = (struct wm_shader_wrap *)from_sm50_ptr64(pShader);

	// The stand-in's two shaders have no arguments: nothing to write.
	if (!wm_shader_standin() && w)
		airconv_SM50GetArgumentsInfo(w->inner, pConstantBuffers, pArguments);
}

#include "wm_shader_stages.inc"
