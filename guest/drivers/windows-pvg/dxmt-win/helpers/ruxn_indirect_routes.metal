// SPDX-License-Identifier: MIT
//
// ExecuteIndirect with a pipeline that is not drawn as it stands: a
// geometry shader folded to N layers, a geometry shader in compute, or hull
// and domain shaders on Metal's tessellator (DXMT's d3d12 command list,
// d3d12_command_list_indirect_routes.inc). The draw arguments are on the
// GPU, so these kernels read them there and write what the routes need
// before they run: one thread per command of the ExecuteIndirect. A command
// at or past the count buffer's count, or one whose scratch would not fit
// its share, gets zeros everywhere (a draw of nothing, dispatches of no
// groups). Built with xcrun metal by build.sh, one library per kernel.
//
// Every kernel takes: args (the application's argument buffer at its
// offset), count (the count buffer at its offset, or anything when
// params.use_count is 0), params (below, one copy for all commands) and
// out (a record of RECORD_WORDS words per command).

#include <metal_stdlib>
using namespace metal;

constant uint RECORD_WORDS = 32;

struct RouteParams {
  uint stride_words;  // words from one command to the next in args
  uint max_count;     // MaxCommandCount
  uint use_count;     // 1: count[0] limits the commands
  uint draw_src;      // word of the draw arguments in a command
  uint indexed;       // 1: D3D12_DRAW_INDEXED_ARGUMENTS, else D3D12_DRAW_ARGUMENTS
  uint index_format;  // DXGI_FORMAT of the index buffer, 0 for a draw
  uint index_buffer_lo, index_buffer_hi;  // its GPU address
  // fold: the layer count N
  // geometry: bytes per vertex of the vertex kernel's output, per slot of
  //   the geometry kernel's vertices and indices, the geometry shader's
  //   instances, the input primitive rule (list: vertices per primitive;
  //   strip: vertices before the first primitive, strip_rule 1), and the
  //   share of each scratch buffer a command may use
  // tessellation: control points, patches per group, bytes of patch data
  //   per group and of factors per patch, the patches an instance's factors
  //   have room for (the factor buffer's instance stride), and the shares
  uint a0, a1, a2, a3, a4, a5, a6, a7, a8, a9;
};

struct DrawCommand {
  uint count, instances, start, start_instance;
  int base_vertex;
  bool live;
};

// The command's draw, or no draw for one past the count.
static DrawCommand read_command(device const uint *args, device const uint *count, constant RouteParams &p, uint i) {
  DrawCommand d = {0, 0, 0, 0, 0, false};
  uint limit = p.max_count;
  if (p.use_count)
    limit = min(limit, count[0]);
  if (i >= limit)
    return d;
  device const uint *w = args + i * p.stride_words + p.draw_src;
  d.count = w[0];
  d.instances = w[1];
  d.start = w[2];
  if (p.indexed) {
    d.base_vertex = as_type<int>(w[3]);
    d.start_instance = w[4];
  } else {
    d.start_instance = w[3];
  }
  d.live = true;
  return d;
}

// DXMT's DXMT_DRAW_DYNAMIC_IB_ARGUMENTS, the kernels' draw arguments.
static void write_draw_arguments(device uint *r, DrawCommand d, constant RouteParams &p) {
  r[0] = d.count;
  r[1] = d.instances;
  r[2] = d.start;
  r[3] = as_type<uint>(d.base_vertex);
  r[4] = d.start_instance;
  r[5] = p.indexed ? p.index_format : 0;
  r[6] = p.indexed ? p.index_buffer_lo : 0;
  r[7] = p.indexed ? p.index_buffer_hi : 0;
}

// A folded geometry shader: N times the instances and the start instance.
// Record: Metal's draw (4 words) or indexed draw (5 words) arguments.
[[kernel]] void ruxn_indirect_fold(device const uint *args [[buffer(0)]], device const uint *count [[buffer(1)]],
                                   constant RouteParams &p [[buffer(2)]], device uint *out [[buffer(3)]],
                                   uint i [[thread_position_in_grid]]) {
  if (i >= p.max_count)
    return;
  DrawCommand d = read_command(args, count, p, i);
  device uint *r = out + i * RECORD_WORDS;
  uint n = p.a0;
  r[0] = d.count;
  r[1] = d.instances * n;
  r[2] = d.start;
  if (p.indexed) {
    r[3] = as_type<uint>(d.base_vertex);
    r[4] = d.start_instance * n;
  } else {
    r[3] = d.start_instance * n;
  }
}

// A geometry shader in compute. Record: [0, 8) the kernels' draw arguments,
// [8, 11) the vertex kernel's threadgroups, [12, 15) the geometry kernel's,
// [16, 24) the indexed indirect draw the geometry kernel fills (zeroed).
// params: a0 vertex output bytes per vertex, a1 geometry vertex bytes per
// slot, a2 index bytes per slot, a3 geometry shader instances, a4
// vertices per primitive (list) or before the first (strip), a5 1 for a
// strip, a6 a7 a8 the shares of the three scratch buffers.
[[kernel]] void ruxn_indirect_gs(device const uint *args [[buffer(0)]], device const uint *count [[buffer(1)]],
                                 constant RouteParams &p [[buffer(2)]], device uint *out [[buffer(3)]],
                                 uint i [[thread_position_in_grid]]) {
  if (i >= p.max_count)
    return;
  DrawCommand d = read_command(args, count, p, i);
  uint primitives = p.a5 ? (d.count > p.a4 ? d.count - p.a4 : 0) : d.count / max(p.a4, 1u);
  ulong slots = ulong(primitives) * p.a3 * d.instances;
  bool fits = ulong(d.count) * d.instances * p.a0 <= p.a6 && slots * p.a1 <= p.a7 && slots * p.a2 <= p.a8;
  if (!fits || !primitives)
    d.count = d.instances = primitives = 0;
  device uint *r = out + i * RECORD_WORDS;
  write_draw_arguments(r, d, p);
  r[8] = (d.count + 31) / 32;
  r[9] = d.instances;
  r[10] = 1;
  r[12] = (primitives + 31) / 32;
  r[13] = d.instances ? p.a3 : 0;
  r[14] = d.instances;
  for (uint k = 16; k < 24; k++)
    r[k] = 0;
}

// Tessellation. Record: [0, 8) the kernels' draw arguments, [8, 11) the
// hull kernel's threadgroups, [11] the patches per instance (the domain
// function's count), [12, 16) Metal's patch draw (patches, instances,
// start, base instance), [16, 19) the factor spreading's threadgroups.
// params: a0 control points, a1 patches per group, a2 patch data bytes per
// group, a3 factor bytes per patch, a4 the patches of an instance's factor
// stride, a5 a6 the shares of patch data and of spread factors.
[[kernel]] void ruxn_indirect_ts(device const uint *args [[buffer(0)]], device const uint *count [[buffer(1)]],
                                 constant RouteParams &p [[buffer(2)]], device uint *out [[buffer(3)]],
                                 uint i [[thread_position_in_grid]]) {
  if (i >= p.max_count)
    return;
  DrawCommand d = read_command(args, count, p, i);
  uint patches = d.count / max(p.a0, 1u);
  uint groups = (patches + p.a1 - 1) / max(p.a1, 1u);
  bool fits = patches <= p.a4 && ulong(groups) * d.instances * p.a2 <= p.a5 &&
              ulong(d.instances) * p.a4 * p.a3 <= p.a6;
  if (!fits || !patches)
    d.count = d.instances = patches = groups = 0;
  device uint *r = out + i * RECORD_WORDS;
  write_draw_arguments(r, d, p);
  r[8] = groups;
  r[9] = d.instances;
  r[10] = 1;
  r[11] = patches;
  r[12] = patches;
  r[13] = d.instances;
  r[14] = 0;
  r[15] = 0;
  r[16] = (patches + 31) / 32;
  r[17] = d.instances;
  r[18] = 1;
}

// The hull kernel writes an instance's factors right after the previous
// instance's (instance * patches + patch); Metal's tessellator reads them
// an instance stride apart, which is set when the commands are recorded,
// before the patch count is known. This moves each patch's factors to
// instance * stride_patches + patch, a word at a time. record: the
// command's ruxn_indirect_ts record; p.a0 factor words per patch, p.a1 the
// stride in patches. Grid: (patches, instances) from the record.
struct SpreadParams {
  uint words, stride_patches;
};

[[kernel]] void ruxn_tess_factor_spread(device const uint *packed [[buffer(0)]], device uint *spread [[buffer(1)]],
                                        device const uint *record [[buffer(2)]],
                                        constant SpreadParams &p [[buffer(3)]],
                                        uint2 at [[thread_position_in_grid]]) {
  uint patches = record[11], instances = record[13];
  if (at.x >= patches || at.y >= instances)
    return;
  device const uint *from = packed + (at.y * patches + at.x) * p.words;
  device uint *to = spread + (at.y * p.stride_patches + at.x) * p.words;
  for (uint k = 0; k < p.words; k++)
    to[k] = from[k];
}

// Tessellation on Metal 4 Object+Mesh pipelines (route 4). Record: [0, 8) the
// object shader's DXMT_DRAW_DYNAMIC_IB_ARGUMENTS, [8, 11) the
// MTLDispatchThreadgroupsIndirectArguments for drawMeshThreadgroupsWithIndirectBuffer.
// params: a0 control points, a1 patches per object threadgroup, a2 a word for
// [11], which conservative rasterization has a use for (STRIP_WORD below).
[[kernel]] void ruxn_indirect_ts_mesh(device const uint *args [[buffer(0)]], device const uint *count [[buffer(1)]],
                                        constant RouteParams &p [[buffer(2)]], device uint *out [[buffer(3)]],
                                        uint i [[thread_position_in_grid]]) {
  if (i >= p.max_count)
    return;
  DrawCommand d = read_command(args, count, p, i);
  uint patches = d.count / max(p.a0, 1u);
  uint groups = patches ? (patches + p.a1 - 1) / max(p.a1, 1u) : 0;
  if (!patches || !d.instances)
    d.count = d.instances = patches = groups = 0;
  device uint *r = out + i * RECORD_WORDS;
  write_draw_arguments(r, d, p);
  r[8] = groups;
  r[9] = d.instances;
  r[10] = groups ? 1 : 0;
  r[11] = p.a2;
}

// Conservative rasterization of indexed triangle strips with cuts. An
// object group has 30 indices and the two after them. It needs the number of
// triangles before it in the draw, and whether an odd number of indices since
// the last cut are. This writes both for every group, so that no group has to
// read all the indices before its own.
//
// One threadgroup per draw. It goes through the indices once, a group per
// thread at a time. draws: a record per draw that begins with the draw
// arguments (write_draw_arguments). Its word STRIP_WORD gets where the draw's
// entries begin in table, plus one. A draw of at most params.scan indices
// keeps 0 there and is left to the object function's own search. One whose
// entries don't fit params.share draws nothing.
constant uint STRIP_GROUP = 30;
constant uint STRIP_WORD = 11;

struct StripParams {
  uint record_words;  // words from one draw to the next in draws, or 0: one draw, which is only read
  uint share;         // entries of table for each draw
  uint scan;
  uint wide;          // 1: 32 bit indices, else 16 bit
};

static bool strip_cut(device const ushort *indices, uint wide, uint i) {
  return wide ? as_type<uint>(ushort2(indices[2 * i], indices[2 * i + 1])) == 0xffffffff : indices[i] == 0xffff;
}

[[kernel]] void ruxn_strip_table(device uint *draws [[buffer(0)]], device uint *table [[buffer(1)]],
                                 constant StripParams &p [[buffer(2)]], device const ushort *indices [[buffer(3)]],
                                 uint draw [[threadgroup_position_in_grid]],
                                 uint simd [[simdgroup_index_in_threadgroup]],
                                 uint lane [[thread_index_in_simdgroup]], uint lanes [[threads_per_simdgroup]]) {
  if (simd)
    return;
  device uint *r = draws + draw * p.record_words;
  uint count = r[0], start = r[2];
  uint groups = count / STRIP_GROUP + (count % STRIP_GROUP ? 1 : 0);
  if (count <= p.scan)
    return;
  if (groups > p.share) {
    if (lane == 0 && p.record_words)
      r[0] = r[1] = r[8] = r[9] = r[10] = 0;
    return;
  }
  device uint *out = table + draw * p.share;
  uint run_start = 0;  // the index after the last cut before this step's groups
  uint triangles = 0;  // that end before them
  for (uint base = 0; base < groups; base += lanes) {
    uint group = base + lane;
    uint first = group * STRIP_GROUP;
    uint here = group < groups ? min(count - first, STRIP_GROUP) : 0;
    uint cuts = 0;
    for (uint i = 0; i < here; i++)
      cuts |= uint(strip_cut(indices, p.wide, start + first + i)) << i;
    // where the strip begins that this group's first index is in
    uint after = first + 32 - clz(cuts);
    uint with_cuts = uint(simd_vote::vote_t(simd_ballot(cuts != 0)));
    uint before = with_cuts & ((1u << lane) - 1);
    uint from = simd_shuffle(after, before ? 31 - clz(before) : 0);
    uint begin = before ? from : run_start;
    // every index from the third of a strip on ends a triangle
    uint length = first - begin, ends = 0, early = 0;
    for (uint i = 0; i < here; i++) {
      length = (cuts >> i & 1) ? 0 : length + 1;
      ends += length >= 3;
      if (i == 1)
        early = ends;
    }
    if (here == 1)
      early = ends;
    uint number = triangles + simd_prefix_exclusive_sum(ends) + early;
    if (here)
      out[group] = (number & 0x7fffffff) | (first - begin) << 31;
    triangles += simd_sum(ends);
    if (with_cuts)
      run_start = simd_shuffle(after, 31 - clz(with_cuts));
  }
  if (lane == 0 && p.record_words)
    r[STRIP_WORD] = draw * p.share + 1;
}
