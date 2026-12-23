// SPDX-License-Identifier: MIT
//
// Included at the end of wm_shader.c (it uses that file's statics): the
// shader compiler's entry points for geometry shaders and tessellation
// without a mesh stage (translator part 9): compute kernels, a draw vertex
// function and a post-tessellation domain function, compiled through the
// AIR cache like the others, the two layout queries, and the Direct3D 11
// geometry-shader folds (SM50CompileFoldedVertexDXBC).

int airconv_SM50CompileGeometryPipelineComputeVertex(sm50_shader_t, sm50_shader_t,
						     struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *, const char *,
						     sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileGeometryPipelineComputeGeometry(sm50_shader_t, sm50_shader_t,
						       struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *, const char *,
						       sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileGeometryPipelineDrawVertex(sm50_shader_t, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
						  const char *, sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50GetGeometryComputeLayout(sm50_shader_t, sm50_shader_t, struct SM50_GEOMETRY_COMPUTE_LAYOUT *);
int airconv_SM50CompileTessellationPipelineHullKernel(sm50_shader_t, sm50_shader_t,
						      struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *, const char *,
						      sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileTessellationPipelineDomainPostTessellation(sm50_shader_t, sm50_shader_t,
								  struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
								  const char *, sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50GetTessellationKernelLayout(sm50_shader_t, struct SM50_TESSELLATION_KERNEL_LAYOUT *);
int airconv_SM50CompileFoldedVertexDXBC(sm50_shader_t, sm50_shader_t, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
					const char *, sm50_bitcode_t *, sm50_error_t *, uint32_t *);

PIPELINE_SHADER(SM50CompileGeometryPipelineComputeVertex, "GSCVert")
PIPELINE_SHADER(SM50CompileGeometryPipelineComputeGeometry, "GSCGeom")
PIPELINE_SHADER(SM50CompileTessellationPipelineHullKernel, "TSHull")
PIPELINE_SHADER(SM50CompileTessellationPipelineDomainPostTessellation, "TSDomain")

SHADER_API int SM50CompileGeometryPipelineDrawVertex(sm50_shader_t gs, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args,
						     const char *fn, sm50_bitcode_t *out, sm50_error_t *error)
{
	sm50_shader_t none = SM50_PTR64_NULL;

	if (wm_shader_standin())
		return standin_none("SM50CompileGeometryPipelineDrawVertex", error);
	return compile_with_cache("GSCDraw", gs, none, args, fn, out, error,
				  airconv_SM50CompileGeometryPipelineDrawVertex, NULL);
}

SHADER_API int SM50GetGeometryComputeLayout(sm50_shader_t vs, sm50_shader_t gs, struct SM50_GEOMETRY_COMPUTE_LAYOUT *layout)
{
	struct wm_shader_wrap *v = (struct wm_shader_wrap *)from_sm50_ptr64(vs);
	struct wm_shader_wrap *g = (struct wm_shader_wrap *)from_sm50_ptr64(gs);

	if (wm_shader_standin() || !v || !g)
		return 1;
	return airconv_SM50GetGeometryComputeLayout(v->inner, g->inner, layout);
}

SHADER_API int SM50GetTessellationKernelLayout(sm50_shader_t hs, struct SM50_TESSELLATION_KERNEL_LAYOUT *layout)
{
	struct wm_shader_wrap *h = (struct wm_shader_wrap *)from_sm50_ptr64(hs);

	if (wm_shader_standin() || !h)
		return 1;
	return airconv_SM50GetTessellationKernelLayout(h->inner, layout);
}

// Conservative rasterization on mesh stages. The arguments, whose first is
// SM50_SHADER_CONSERVATIVE_RASTER_DATA, name two more shaders: ours for the
// cache's key, airconv's for airconv.
int airconv_SM50CompileConservativeRasterObject(sm50_shader_t, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
						const char *, sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileConservativeRasterMesh(sm50_shader_t, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
					      const char *, sm50_bitcode_t *, sm50_error_t *);
int airconv_SM50CompileConservativeRasterFragment(sm50_shader_t, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *,
						  const char *, sm50_bitcode_t *, sm50_error_t *);

static sm50_shader_t inner_shader(sm50_shader_t shader)
{
	struct wm_shader_wrap *w = (struct wm_shader_wrap *)from_sm50_ptr64(shader);

	return w ? w->inner : (sm50_shader_t)SM50_PTR64_NULL;
}

#define CONSERVATIVE_SHADER(name, tag)                                                              \
	static int name##_inner(sm50_shader_t vs, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args, \
				const char *fn, sm50_bitcode_t *out, sm50_error_t *error)           \
	{                                                                                           \
		struct SM50_SHADER_CONSERVATIVE_RASTER_DATA data;                                   \
                                                                                                    \
		data = *(struct SM50_SHADER_CONSERVATIVE_RASTER_DATA *)args;                        \
		data.geometry_shader = inner_shader(data.geometry_shader);                          \
		data.pixel_shader = inner_shader(data.pixel_shader);                                \
		return airconv_##name(vs, (struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *)&data, fn, out, error); \
	}                                                                                           \
	SHADER_API int name(sm50_shader_t vs, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args,   \
			    const char *fn, sm50_bitcode_t *out, sm50_error_t *error)               \
	{                                                                                           \
		sm50_shader_t none = SM50_PTR64_NULL;                                               \
                                                                                                    \
		if (wm_shader_standin())                                                            \
			return standin_none(#name, error);                                          \
		if (!args || args->type != SM50_SHADER_CONSERVATIVE_RASTER)                         \
			return 1;                                                                   \
		return compile_with_cache(tag, vs, none, args, fn, out, error, name##_inner, NULL); \
	}

CONSERVATIVE_SHADER(SM50CompileConservativeRasterObject, "CRObject")
CONSERVATIVE_SHADER(SM50CompileConservativeRasterMesh, "CRMesh")
CONSERVATIVE_SHADER(SM50CompileConservativeRasterFragment, "CRFragment")

// The DXBC folds. Not through the AIR cache: its key has no room for the
// instance multiplier the fold answers, and a D3D11 pipeline is made once.
SHADER_API int SM50CompileFoldedVertexDXBC(sm50_shader_t vs, sm50_shader_t gs, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args,
					   const char *fn, sm50_bitcode_t *out, sm50_error_t *error, uint32_t *multiplier)
{
	struct wm_shader_wrap *v = (struct wm_shader_wrap *)from_sm50_ptr64(vs);
	struct wm_shader_wrap *g = (struct wm_shader_wrap *)from_sm50_ptr64(gs);
	struct wm_bitcode_wrap *bw;
	sm50_bitcode_t inner = SM50_PTR64_NULL;
	uint32_t n = 1;
	int failed;

	if (wm_shader_standin())
		return standin_none("SM50CompileFoldedVertexDXBC", error);
	if (!v || !g)
		return 1;
	failed = airconv_SM50CompileFoldedVertexDXBC(v->inner, g->inner, args, fn, &inner, error, &n);
	pvg_log("SM50CompileFoldedVertexDXBC: %s, %u layers", failed ? "refused" : "folded", n);
	if (multiplier)
		*multiplier = n;
	if (failed)
		return failed;
	bw = calloc(1, sizeof(*bw));
	if (!bw) {
		airconv_SM50DestroyBitcode(inner);
		return 1;
	}
	bw->inner = inner;
	*out = to_sm50_ptr64(bw);
	return 0;
}
