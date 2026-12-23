// SPDX-License-Identifier: MIT
//
// rovtest: runs rov.hlsl's pixel shaders, converted by airconv, on this Mac's GPU, bound as DXMT
// binds them, and counts the pixels that are not what the layers give in order.
//
// Usage: rovtest FILE.metallib ...
//   The file's name says the binding and the shader: table-, heap-, root- (Direct3D 12) or
//   slots- (Direct3D 11), then k<KIND> or h<KIND>, then "plain" for the unordered control.
//   Exit status 0 when every ordered shader is right and every control is wrong.
import Metal

let device = MTLCreateSystemDefaultDevice()!, queue = device.makeCommandQueue()!
// Direct3D numbers every draw's vertices from 0, so a draw repeats the numbers of the one before.
let side = 128, layers = 48, layersOfADraw = 4, pixels = side * side
let files = Array(CommandLine.arguments.dropFirst())

func texture(_ type: MTLTextureType, _ height: Int, _ depth: Int, _ slices: Int) -> MTLTexture {
  let t = MTLTextureDescriptor()
  t.textureType = type; t.pixelFormat = .r32Uint; t.width = side; t.height = height; t.depth = depth; t.arrayLength = slices
  t.usage = [.shaderRead, .shaderWrite]; t.storageMode = .shared
  return device.makeTexture(descriptor: t)!
}
func bits(_ t: MTLTexture) -> UInt64 { unsafeBitCast(t.gpuResourceID, to: UInt64.self) }

// The vertex shader, converted from the same kind of code, is beside the pixel shaders.
func vertex(for file: String) throws -> MTLFunction? {
  let form = file.contains("_dxil") ? "vertex_dxil" : "vertex_dxbc"
  let url = URL(fileURLWithPath: file).deletingLastPathComponent().appendingPathComponent(form + ".metallib")
  return try device.makeLibrary(URL: url).makeFunction(name: "vs_main")
}

// One run: wrong pixels. The shader that runs for each sample draws to four of them.
func run(_ state: MTLRenderPipelineState, binding: String, kind: Int, heap: Bool, oneDraw: Bool) -> Int {
  // the view's memory, 8 bytes an element at most, then the counter; the second view; the order anchor
  let first = device.makeBuffer(length: pixels * 8 + 4)!, second = device.makeBuffer(length: pixels * 4)!
  let anchor = device.makeBuffer(length: 16384)!, table = device.makeBuffer(length: 256)!, root = device.makeBuffer(length: 256)!
  memset(first.contents(), 0, first.length); memset(second.contents(), 0, second.length)
  let words = UInt64(pixels), counter = first.gpuAddress + words * 8
  var view: MTLTexture?, handle = first.gpuAddress, meta = words * 4
  switch kind {
  case 1: view = texture(.type2DArray, side, 1, 2); meta = 2 << 32
  case 12: view = texture(.type2DArray, side, 1, 4); meta = 4 << 32
  case 2: view = texture(.type3D, side, 2, 1); meta = 0
  case 3: view = texture(.type2DArray, 1, 1, side); meta = UInt64(side) << 32
  case 4:
    let t = MTLTextureDescriptor.textureBufferDescriptor(with: .r32Uint, width: pixels, resourceOptions: .storageModeShared, usage: [.shaderRead, .shaderWrite])
    view = first.makeTexture(descriptor: t, offset: 0, bytesPerRow: pixels * 4)!; meta = words << 32
  case 5: break
  case 6, 8: meta = words * 8
  default: view = texture(.type2D, side, 1, 1); meta = 1 << 32
  }
  let samples = kind == 12 ? 4 : 1
  let zero = [UInt32](repeating: 0, count: pixels)
  if let v = view, kind != 4 {
    for s in 0..<v.arrayLength { for z in 0..<v.depth {
      v.replace(region: MTLRegionMake3D(0, 0, z, side, v.height, 1), mipmapLevel: 0, slice: s, withBytes: zero, bytesPerRow: side * 4, bytesPerImage: pixels * 4)
    } }
  }
  if let v = view { handle = bits(v) }

  let q = root.contents().assumingMemoryBound(to: UInt64.self), d = table.contents().assumingMemoryBound(to: UInt64.self)
  let both = [handle, meta, counter, 0, second.gpuAddress, words * 4, 0, 0]
  for (i, v) in both.enumerated() { d[4 + i] = v }  // descriptors 1 and 2, 32 bytes each
  if heap && kind == 5 { d[8] = first.gpuAddress }
  switch binding {
  case "root": q[0] = first.gpuAddress; q[1] = second.gpuAddress; q[2] = anchor.gpuAddress
  case "slots": for (i, v) in (kind == 8 ? [handle, meta, counter] : [handle, meta, second.gpuAddress, words * 4]).enumerated() { q[i] = v }
  default: q[0] = table.gpuAddress; q[1] = anchor.gpuAddress
  }

  let target = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Unorm, width: side, height: side, mipmapped: false)
  target.usage = .renderTarget; target.storageMode = .private; target.textureType = samples > 1 ? .type2DMultisample : .type2D; target.sampleCount = samples
  let pass = MTLRenderPassDescriptor()
  pass.colorAttachments[0].texture = device.makeTexture(descriptor: target)!; pass.colorAttachments[0].loadAction = .clear
  let commands = queue.makeCommandBuffer()!, e = commands.makeRenderCommandEncoder(descriptor: pass)!
  e.setRenderPipelineState(state)
  e.setFragmentBuffer(root, offset: 0, index: binding == "slots" ? 1 : 0)
  for r in [first, second, anchor, table] + (view.map { [$0] } ?? []) as [MTLResource] { e.useResource(r, usage: [.read, .write], stages: .fragment) }
  if oneDraw { e.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3 * layers) }
  else { for _ in 0..<layers / layersOfADraw { e.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3 * layersOfADraw) } }
  e.endEncoding(); commands.commit(); commands.waitUntilCompleted()
  if let error = commands.error { print(error); return pixels }

  var want: UInt32 = 0
  for i in 0..<layers { let l = oneDraw ? i : i % layersOfADraw; if kind == 11 && l % 3 == 2 { continue }; want = want &* 3 &+ UInt32(l) }
  let a = first.contents().assumingMemoryBound(to: UInt32.self), b = second.contents().assumingMemoryBound(to: UInt32.self)
  var wrong = 0, planes = [[UInt32]]()
  if let v = view, kind != 4 {
    for s in 0..<v.arrayLength { for z in 0..<v.depth {
      var plane = zero
      v.getBytes(&plane, bytesPerRow: side * 4, bytesPerImage: pixels * 4, from: MTLRegionMake3D(0, 0, z, side, v.height, 1), mipmapLevel: 0, slice: s)
      planes.append(plane)
    } }
  }
  for i in 0..<pixels {
    let x = i % side, y = i / side, got: UInt32
    switch kind {
    case 1, 2: got = planes[x & 1][i]
    case 3: got = planes[y][x]
    case 12: got = planes.first { $0[i] != want }?[i] ?? want
    case 4, 5: got = a[i]
    case 6, 8: got = a[2 * i + 1]
    case 9: got = (x ^ y) & 1 == 1 ? planes[0][i] : b[i]
    default: got = planes[0][i]
    }
    if got != want { wrong += 1 }
  }
  if kind == 8 && a[2 * pixels] != UInt32(pixels * layers) { wrong = pixels }
  return wrong
}

let names = ["Texture2D", "Texture2DArray", "Texture3D", "Texture1DArray", "Buffer", "ByteAddressBuffer", "StructuredBuffer",
             "texture and buffer", "structured with counter", "branches", "loop", "discard", "for each sample"]
var failed = 0
for file in files {
  let name = URL(fileURLWithPath: file).deletingPathExtension().lastPathComponent, parts = name.split(separator: "-").map(String.init)
  let plain = name.contains("plain"), kind = Int(parts[1].filter(\.isNumber))!
  var line = name.padding(toLength: 20, withPad: " ", startingAt: 0) + names[kind].padding(toLength: 25, withPad: " ", startingAt: 0)
  do {
    let library = try device.makeLibrary(URL: URL(fileURLWithPath: file)), p = MTLRenderPipelineDescriptor()
    p.vertexFunction = try vertex(for: file); p.fragmentFunction = library.makeFunction(name: "ps_main")
    p.colorAttachments[0].pixelFormat = .rgba8Unorm; p.rasterSampleCount = kind == 12 ? 4 : 1
    let state = try device.makeRenderPipelineState(descriptor: p)
    var worst = [0, 0]
    for draw in 0..<2 { for _ in 0..<3 {
      worst[draw] = max(worst[draw], run(state, binding: parts[0], kind: kind, heap: parts[1].hasPrefix("h"), oneDraw: draw == 0))
    } }
    // four samples' runs follow each other closely enough that their control may come out right
    let ok = (worst == [0, 0]) != plain || (plain && kind == 12)
    if !ok { failed += 1 }
    line += "wrong pixels \(worst[0]) in one draw, \(worst[1]) in \(layers / layersOfADraw) draws, of \(pixels)" + (ok ? "" : "  <-- FAILED")
  } catch { failed += 1; line += "FAILED: \("\(error)".prefix(300))" }
  print(line)
}
print(failed == 0 ? "all as expected" : "\(failed) failed")
exit(failed == 0 ? 0 : 1)
