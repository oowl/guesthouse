// SPDX-License-Identifier: MIT
//
// d3d12more's fence tests, for the driver's RUXNUMD_ASYNC_SUBMIT=1 (fences
// completed without a drain after every submit, ruxnwddm/umd12_async.c);
// they must pass with the switch off as well, and on warp and dxmt:
//   fenceorder   200 rounds over a compute and a copy queue: compute writes
//                round r's words (cs_base), signals; copy waits on that,
//                copies them to a readback buffer, signals; the CPU waits on
//                the copy's fence with an event, then reads. A fence that
//                completes early shows as a wrong word (the region is
//                poisoned first). The compute queue also waits on the copy
//                queue's previous round.
//   fencerefused a command buffer the driver refuses (a pass with no
//                attachment, as noattach), a fence after it, then a counting
//                dispatch and a fence: both fences complete, the count is
//                right, and under RUXNUMD_LOG the refusal is in the log
//   fencemany    3,000 executes of a counting dispatch, a fence signalled
//                after each, no wait between; then one wait: the count is
//                3,000 x 64 and the fence 3,000
//   listnomem    a list that asks for more root and draw arguments than a
//                command allocator's heap ever gives: Close returns
//                E_OUTOFMEMORY, the list recorded before it into the same
//                allocator still counts right, and so does one recorded
//                after it; the device stays

#include "d3d12more.h"
#include "sm6/sm6_shaders.h"
#include "sm6/sm6_draws.h"

#define ORDER_ROUNDS	200
#define ORDER_WORDS	4096	// a round's words, 64 groups
#define POISON		0xdeadbeefu
#define MANY_EXECUTES	3000
#define CODE(a) { a, sizeof(a) }

static int compute_pipeline(struct ctx *c, const void *code, SIZE_T size, ID3D12RootSignature **rs,
			    ID3D12PipelineState **pso)
{
	static const D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, 0 };
	D3D12_ROOT_PARAMETER params[2];
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;

	memset(params, 0, sizeof(params));
	params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	params[0].DescriptorTable.NumDescriptorRanges = 1;
	params[0].DescriptorTable.pDescriptorRanges = &range;
	params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
	params[1].Constants.Num32BitValues = 1;
	if (more_root_sig(c, params, 2, rs))
		return 1;
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = *rs;
	pd.CS.pShaderBytecode = code;
	pd.CS.BytecodeLength = size;
	CHECK("compute PSO", ID3D12Device_CreateComputePipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)pso));
	return 0;
}

// A shader-visible heap of one raw UAV over the first words of buf.
static int uav_heap(struct ctx *c, ID3D12Resource *buf, UINT words, ID3D12DescriptorHeap **heap)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_UNORDERED_ACCESS_VIEW_DESC uav;

	CHECK("UAV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)heap));
	memset(&uav, 0, sizeof(uav));
	uav.Format = DXGI_FORMAT_R32_TYPELESS;
	uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
	uav.Buffer.NumElements = words;
	uav.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
	ID3D12Device_CreateUnorderedAccessView(c->dev, buf, NULL, &uav, ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(*heap));
	return 0;
}

static void bind(ID3D12GraphicsCommandList *cl, ID3D12RootSignature *rs, ID3D12PipelineState *pso,
		 ID3D12DescriptorHeap *heap, UINT constant)
{
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, rs);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap));
	ID3D12GraphicsCommandList_SetComputeRoot32BitConstant(cl, 1, constant, 0);
}

static void execute(ID3D12CommandQueue *q, ID3D12GraphicsCommandList *cl)
{
	ID3D12CommandList *list = (ID3D12CommandList *)cl;

	ID3D12CommandQueue_ExecuteCommandLists(q, 1, &list);
}

// Runs a list that is closed already, and waits.
static int run_closed(struct ctx *c, ID3D12GraphicsCommandList *cl)
{
	static UINT64 value;
	static ID3D12Fence *f;

	if (!f)
		CHECK("fence", ID3D12Device_CreateFence(c->dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&f));
	execute(c->queue, cl);
	CHECK("Signal", ID3D12CommandQueue_Signal(c->queue, f, ++value));
	return util_wait(f, value, c->event);
}

static double ms_since(LARGE_INTEGER start)
{
	LARGE_INTEGER now, f;

	QueryPerformanceCounter(&now);
	QueryPerformanceFrequency(&f);
	return (double)(now.QuadPart - start.QuadPart) * 1000.0 / (double)f.QuadPart;
}

static int fence_order(struct ctx *c)
{
	D3D12_COMMAND_QUEUE_DESC cqd = { D3D12_COMMAND_LIST_TYPE_COMPUTE, 0, 0, 0 };
	D3D12_COMMAND_QUEUE_DESC xqd = { D3D12_COMMAND_LIST_TYPE_COPY, 0, 0, 0 };
	const UINT bytes = ORDER_WORDS * 4;
	ID3D12CommandQueue *cq, *xq;
	ID3D12Fence *fc, *fx;
	ID3D12Resource *buf, *rb;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12CommandAllocator *ca, *xa;
	ID3D12GraphicsCommandList *ccl, *xcl;
	UINT *mapped, r, i, bad_rounds = 0, first_bad = 0, first_seen = 0;
	LARGE_INTEGER start;

	CHECK("compute queue", ID3D12Device_CreateCommandQueue(c->dev, &cqd, &IID_ID3D12CommandQueue, (void **)&cq));
	CHECK("copy queue", ID3D12Device_CreateCommandQueue(c->dev, &xqd, &IID_ID3D12CommandQueue, (void **)&xq));
	CHECK("fence", ID3D12Device_CreateFence(c->dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&fc));
	CHECK("fence", ID3D12Device_CreateFence(c->dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&fx));
	// Buffers start in COMMON and are promoted on each queue (no barriers
	// across queue types).
	if (util_buffer(c, &util_default_heap, (UINT64)bytes * ORDER_ROUNDS, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_COMMON, &buf) ||
	    util_buffer(c, &util_readback_heap, (UINT64)bytes * ORDER_ROUNDS, D3D12_RESOURCE_FLAG_NONE,
			D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    compute_pipeline(c, sm6_cs_base, sizeof(sm6_cs_base), &rs, &pso) ||
	    uav_heap(c, buf, ORDER_WORDS * ORDER_ROUNDS, &heap) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_COMPUTE, &ca, &ccl) || util_list(c, D3D12_COMMAND_LIST_TYPE_COPY, &xa, &xcl))
		return 1;
	CHECK("Close", ID3D12GraphicsCommandList_Close(ccl));
	CHECK("Close", ID3D12GraphicsCommandList_Close(xcl));
	CHECK("map readback", ID3D12Resource_Map(rb, 0, NULL, (void **)&mapped));
	QueryPerformanceCounter(&start);
	for (r = 1; r <= ORDER_ROUNDS; r++) {
		UINT base = (r - 1) * ORDER_WORDS, wrong = 0, seen = 0;

		for (i = 0; i < ORDER_WORDS; i++)
			mapped[base + i] = POISON;
		CHECK("compute allocator Reset", ID3D12CommandAllocator_Reset(ca));
		CHECK("compute Reset", ID3D12GraphicsCommandList_Reset(ccl, ca, NULL));
		bind(ccl, rs, pso, heap, base);
		ID3D12GraphicsCommandList_Dispatch(ccl, ORDER_WORDS / 64, 1, 1);
		CHECK("compute Close", ID3D12GraphicsCommandList_Close(ccl));
		CHECK("copy allocator Reset", ID3D12CommandAllocator_Reset(xa));
		CHECK("copy Reset", ID3D12GraphicsCommandList_Reset(xcl, xa, NULL));
		ID3D12GraphicsCommandList_CopyBufferRegion(xcl, rb, (UINT64)base * 4, buf, (UINT64)base * 4, bytes);
		CHECK("copy Close", ID3D12GraphicsCommandList_Close(xcl));

		CHECK("compute Wait", ID3D12CommandQueue_Wait(cq, fx, r - 1));
		execute(cq, ccl);
		CHECK("compute Signal", ID3D12CommandQueue_Signal(cq, fc, r));
		CHECK("copy Wait", ID3D12CommandQueue_Wait(xq, fc, r));
		execute(xq, xcl);
		CHECK("copy Signal", ID3D12CommandQueue_Signal(xq, fx, r));
		if (util_wait(fx, r, c->event)) {
			printf("fenceorder: round %u: the copy's fence did not complete in 10 s\n", r);
			return 1;
		}
		if (ID3D12Fence_GetCompletedValue(fc) < r) {
			printf("fenceorder: round %u: the copy's fence completed before the compute fence it waited on\n", r);
			return 1;
		}
		for (i = 0; i < ORDER_WORDS; i++) {
			if (mapped[base + i] != base + i) {
				if (!wrong++)
					seen = mapped[base + i];
			}
		}
		if (wrong && !bad_rounds++) {
			first_bad = r;
			first_seen = seen;
		}
	}
	printf("fenceorder: %u rounds of compute then copy across fences in %.0f ms; %u rounds read wrong", ORDER_ROUNDS,
	       ms_since(start), bad_rounds);
	if (bad_rounds)
		printf(" (first round %u, a word read %08x: %s)", first_bad, first_seen,
		       first_seen == POISON ? "not copied yet when the fence said done" : "wrong value");
	printf("\n");
	ID3D12Resource_Unmap(rb, 0, NULL);
	ID3D12GraphicsCommandList_Release(ccl);
	ID3D12GraphicsCommandList_Release(xcl);
	ID3D12CommandAllocator_Release(ca);
	ID3D12CommandAllocator_Release(xa);
	ID3D12CommandQueue_Release(cq);
	ID3D12CommandQueue_Release(xq);
	return bad_rounds != 0;
}

// The driver's log (RUXNUMD_LOG) from byte from on: whether it names a
// refused command buffer. -1 when there is no log to read.
static int log_names_refusal(LONGLONG from)
{
	char path[MAX_PATH], text[8192];
	LARGE_INTEGER at;
	HANDLE f;
	DWORD n;
	int found = 0;

	if (!GetEnvironmentVariableA("RUXNUMD_LOG", path, sizeof(path)))
		return -1;
	f = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return -1;
	at.QuadPart = from;
	SetFilePointerEx(f, at, NULL, FILE_BEGIN);
	while (!found && ReadFile(f, text, sizeof(text) - 1, &n, NULL) && n) {
		text[n] = 0;
		found = strstr(text, "NOT SUBMITTED") || strstr(text, "no attachment") || strstr(text, "refused");
	}
	CloseHandle(f);
	return found;
}

static LONGLONG log_size(void)
{
	char path[MAX_PATH];
	WIN32_FILE_ATTRIBUTE_DATA a;

	if (!GetEnvironmentVariableA("RUXNUMD_LOG", path, sizeof(path)) ||
	    !GetFileAttributesExA(path, GetFileExInfoStandard, &a))
		return 0;
	return ((LONGLONG)a.nFileSizeHigh << 32) | a.nFileSizeLow;
}

// noattach's pass: no render target, a pixel shader that counts.
static int refused_list(struct ctx *c, ID3D12Resource *uav, ID3D12GraphicsCommandList **out)
{
	static const D3D12_VIEWPORT vp = { 0, 0, 16, 16, 0, 1 };
	static const D3D12_RECT sc = { 0, 0, 16, 16 };
	D3D12_ROOT_PARAMETER param;
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;

	memset(&param, 0, sizeof(param));
	param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
	param.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
	if (more_root_sig(c, &param, 1, &rs))
		return 1;
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_vs_half);
	pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_count);
	pd.SampleMask = UINT_MAX;
	pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pd.RasterizerState.DepthClipEnable = TRUE;
	pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	pd.SampleDesc.Count = 1;
	CHECK("no-attachment PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
									    (void **)&pso));
	if (util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, out))
		return 1;
	ID3D12GraphicsCommandList_SetPipelineState(*out, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(*out, rs);
	ID3D12GraphicsCommandList_SetGraphicsRootUnorderedAccessView(*out, 0, ID3D12Resource_GetGPUVirtualAddress(uav));
	ID3D12GraphicsCommandList_RSSetViewports(*out, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(*out, 1, &sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(*out, 0, NULL, FALSE, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(*out, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_DrawInstanced(*out, 6, 2, 0, 0);
	CHECK("Close", ID3D12GraphicsCommandList_Close(*out));
	return 0;
}

// A counting dispatch of groups groups into word 0 of counter.
static int count_list(struct ctx *c, ID3D12Resource *counter, UINT groups, ID3D12GraphicsCommandList **out)
{
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12CommandAllocator *alloc;

	if (compute_pipeline(c, sm6_cs_count, sizeof(sm6_cs_count), &rs, &pso) || uav_heap(c, counter, 64, &heap) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, out))
		return 1;
	bind(*out, rs, pso, heap, 0);
	ID3D12GraphicsCommandList_Dispatch(*out, groups, 1, 1);
	CHECK("Close", ID3D12GraphicsCommandList_Close(*out));
	return 0;
}

// The counter's word 0, copied to a readback buffer on the direct queue.
static int read_counter(struct ctx *c, ID3D12Resource *counter, UINT *out)
{
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	ID3D12Resource *rb;
	void *p;

	if (util_buffer(c, &util_readback_heap, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	util_transition(cl, counter, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, counter, 0, 4);
	util_transition(cl, counter, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
	if (util_run(c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, &p));
	memcpy(out, p, 4);
	ID3D12Resource_Unmap(rb, 0, NULL);
	return 0;
}

static int fence_refused(struct ctx *c, const char *mode)
{
	ID3D12Resource *draw_counter, *counter;
	ID3D12GraphicsCommandList *refused, *counting;
	ID3D12Fence *f;
	LONGLONG log_from = log_size();
	UINT count = 0;
	int logged;

	CHECK("fence", ID3D12Device_CreateFence(c->dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&f));
	if (util_buffer(c, &util_default_heap, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &draw_counter) ||
	    util_buffer(c, &util_default_heap, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &counter) ||
	    refused_list(c, draw_counter, &refused) || count_list(c, counter, 1, &counting))
		return 1;
	execute(c->queue, refused);
	CHECK("Signal 1", ID3D12CommandQueue_Signal(c->queue, f, 1));
	execute(c->queue, counting);
	CHECK("Signal 2", ID3D12CommandQueue_Signal(c->queue, f, 2));
	if (util_wait(f, 1, c->event) || util_wait(f, 2, c->event)) {
		printf("fencerefused: a fence after the refused command buffer did not complete in 10 s\n");
		return 1;
	}
	if (read_counter(c, counter, &count))
		return 1;
	logged = strcmp(mode, "system") ? -1 : log_names_refusal(log_from);
	// A pass with no attachment is drawn, not refused, so the log has no refusal to show:
	// said, and not what the test fails on.
	printf("fencerefused: both fences completed; the dispatch after the pass with no attachment counted %u "
	       "(want 64); a refusal in the driver's log: %s\n", count,
	       logged < 0 ? "not looked for (no RUXNUMD_LOG, or not the driver)" : logged ? "yes" : "none (the pass is drawn)");
	return count != 64;
}

static int fence_many(struct ctx *c)
{
	ID3D12Resource *counter;
	ID3D12GraphicsCommandList *counting;
	ID3D12Fence *f;
	LARGE_INTEGER start;
	double submit_ms;
	UINT i, count = 0;
	UINT64 reached;

	CHECK("fence", ID3D12Device_CreateFence(c->dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&f));
	if (util_buffer(c, &util_default_heap, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &counter) ||
	    count_list(c, counter, 1, &counting))
		return 1;
	QueryPerformanceCounter(&start);
	for (i = 1; i <= MANY_EXECUTES; i++) {
		execute(c->queue, counting);
		CHECK("Signal", ID3D12CommandQueue_Signal(c->queue, f, i));
	}
	submit_ms = ms_since(start);
	if (ID3D12Fence_GetCompletedValue(f) < MANY_EXECUTES) {
		CHECK("SetEventOnCompletion", ID3D12Fence_SetEventOnCompletion(f, MANY_EXECUTES, c->event));
		if (WaitForSingleObject(c->event, 60000) != WAIT_OBJECT_0) {
			printf("fencemany: the last fence did not complete in 60 s (at %llu)\n",
			       (unsigned long long)ID3D12Fence_GetCompletedValue(f));
			return 1;
		}
	}
	reached = ID3D12Fence_GetCompletedValue(f);
	if (read_counter(c, counter, &count))
		return 1;
	printf("fencemany: %u executes submitted in %.0f ms, all done after %.0f ms; fence %llu (want %u), count %u "
	       "(want %u)\n", MANY_EXECUTES, submit_ms, ms_since(start), (unsigned long long)reached, MANY_EXECUTES, count,
	       MANY_EXECUTES * 64);
	return reached != MANY_EXECUTES || count != MANY_EXECUTES * 64;
}

#define NOMEM_COMMANDS	22500000u	// 12 bytes each for a dispatch, past the 256 MB at once

static int list_no_memory(struct ctx *c)
{
	const UINT count = 1;
	D3D12_INDIRECT_ARGUMENT_DESC arg = { .Type = D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH };
	D3D12_COMMAND_SIGNATURE_DESC sd = { 12, 1, &arg, 0 };
	ID3D12Resource *counter, *args, *counted;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12CommandAllocator *alloc, *unused;
	ID3D12GraphicsCommandList *first, *second;
	ID3D12CommandSignature *sig;
	UINT before = 0, after = 0;
	HRESULT failed;

	CHECK("CreateCommandSignature", ID3D12Device_CreateCommandSignature(c->dev, &sd, NULL, &IID_ID3D12CommandSignature,
									    (void **)&sig));
	if (util_buffer(c, &util_default_heap, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &counter) ||
	    // as large as the commands, or the runtime refuses the call; never read
	    util_buffer(c, &util_default_heap, NOMEM_COMMANDS * 12ull, 0, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, &args) ||
	    upload(c, &count, sizeof(count), &counted) ||
	    compute_pipeline(c, sm6_cs_count, sizeof(sm6_cs_count), &rs, &pso) || uav_heap(c, counter, 64, &heap) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &first) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &unused, &second))
		return 1;
	bind(first, rs, pso, heap, 0);
	ID3D12GraphicsCommandList_Dispatch(first, 2, 1, 1);
	CHECK("Close, first list", ID3D12GraphicsCommandList_Close(first));
	CHECK("Close, unused", ID3D12GraphicsCommandList_Close(second));

	CHECK("Reset", ID3D12GraphicsCommandList_Reset(second, alloc, NULL));
	bind(second, rs, pso, heap, 0);
	ID3D12GraphicsCommandList_Dispatch(second, 4, 1, 1);
	ID3D12GraphicsCommandList_ExecuteIndirect(second, sig, NOMEM_COMMANDS, args, 0, counted, 0);
	bind(second, rs, pso, heap, 0);
	ID3D12GraphicsCommandList_Dispatch(second, 4, 1, 1);
	failed = ID3D12GraphicsCommandList_Close(second);

	if (run_closed(c, first) || read_counter(c, counter, &before))
		return 1;
	// The runtime keeps a list's error, so a new list records into the allocator.
	ID3D12GraphicsCommandList_Release(second);
	CHECK("a list after the failure", ID3D12Device_CreateCommandList(c->dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc,
		NULL, &IID_ID3D12GraphicsCommandList, (void **)&second));
	bind(second, rs, pso, heap, 0);
	ID3D12GraphicsCommandList_Dispatch(second, 1, 1, 1);
	CHECK("Close, recorded after", ID3D12GraphicsCommandList_Close(second));
	if (run_closed(c, second) || read_counter(c, counter, &after))
		return 1;
	printf("listnomem: Close 0x%08lx (want 0x8007000e); the list before it counted %u (want 128), one after it "
	       "%u (want 192); device 0x%08lx\n", (unsigned long)failed, before, after,
	       (unsigned long)ID3D12Device_GetDeviceRemovedReason(c->dev));
	return failed != E_OUTOFMEMORY || before != 128 || after != 192 ||
	       ID3D12Device_GetDeviceRemovedReason(c->dev) != S_OK;
}

int test_fences(struct ctx *c, const char *mode, const char *name)
{
	if (!strcmp(name, "listnomem"))
		return list_no_memory(c);
	if (!strcmp(name, "fenceorder"))
		return fence_order(c);
	if (!strcmp(name, "fencerefused"))
		return fence_refused(c, mode);
	return fence_many(c);
}
