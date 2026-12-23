// SPDX-License-Identifier: MIT
//
// winemetal's samplers and depth states, libraries, functions, pipelines
// and events, which are Kosmodrom's (wm_kosm_state.c, wm_kosm_res.c).

#include "wm_internal.h"

// ---------------------------------------------------------------------
// States.

obj_handle_t MTLDevice_newSamplerState(obj_handle_t dev, struct WMTSamplerInfo *info)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_sampler(info);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newDepthStencilState(obj_handle_t dev, const struct WMTDepthStencilInfo *info)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_depth_stencil(info);
	LeaveCriticalSection(&lock);
	return h;
}

// ---------------------------------------------------------------------
// Libraries, functions and pipelines.

obj_handle_t DispatchData_alloc_init(uint64_t native_ptr, uint64_t length)
{
	obj_handle_t h;
	void *copy = length ? malloc(length) : NULL;

	CALLED();
	if (length && !copy)
		return 0;
	if (length)
		memcpy(copy, (const void *)(ULONG_PTR)native_ptr, length);
	EnterCriticalSection(&lock);
	h = new_object(K_DATA);
	if (h) {
		objects[h].u.data.data = copy;
		objects[h].u.data.length = length;
	}
	LeaveCriticalSection(&lock);
	if (!h)
		free(copy);
	return h;
}

uint32_t wm_persistent_max_groups(void)
{
	static int max_groups = -1;

	if (max_groups < 0) {
		char value[16];
		DWORD n = GetEnvironmentVariableA("RUXN_PERSISTENT_GROUPS", value, sizeof(value));

		if (n && n < sizeof(value)) {
			if (n == 1 && value[0] == '0') {
				max_groups = 0;
			} else {
				int v = atoi(value);

				if (v < 1)
					v = 1;
				if (v > 65535)
					v = 65535;
				max_groups = v;
			}
		} else {
			max_groups = 128;
		}
	}
	return (uint32_t)max_groups;
}

obj_handle_t MTLDevice_newLibrary(obj_handle_t dev, obj_handle_t data, obj_handle_t *err_out)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_library(data, err_out);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLLibrary_newFunction(obj_handle_t library, const char *name)
{
	obj_handle_t h;

	CALLED();
	EnterCriticalSection(&lock);
	h = wm_kosm_new_function(library, name);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newComputePipelineState(obj_handle_t dev, const struct WMTComputePipelineInfo *info,
					       obj_handle_t *err_out)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_compute_pipeline(info, err_out);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newRenderPipelineState(obj_handle_t dev, const struct WMTRenderPipelineInfo *info,
					      obj_handle_t *err_out)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_render_pipeline(info, err_out);
	LeaveCriticalSection(&lock);
	return h;
}

// ---------------------------------------------------------------------
// Events.

obj_handle_t MTLDevice_newSharedEvent(obj_handle_t dev)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_shared_event();
	LeaveCriticalSection(&lock);
	return h;
}

uint64_t MTLSharedEvent_signaledValue(obj_handle_t event)
{
	uint64_t v;

	CALLED();
	wm_gaps_lock(0);
	v = wm_kosm_shared_event_value(event);
	LeaveCriticalSection(&lock);
	return v;
}

void MTLSharedEvent_signalValue(obj_handle_t event, uint64_t value)
{
	CALLED();
	EnterCriticalSection(&lock);
	wm_kosm_shared_event_signal(event, value);
	LeaveCriticalSection(&lock);
}

bool MTLSharedEvent_waitUntilSignaledValue(obj_handle_t event, uint64_t value, uint64_t timeout)
{
	uint32_t slot = 0;
	uint64_t cur = 0;
	bool valid;

	CALLED();
	EnterCriticalSection(&lock);
	valid = wm_kosm_shared_event_lookup(event, &slot, &cur);
	LeaveCriticalSection(&lock);
	if (!valid)
		return false;
	if (cur >= value)
		return true;
	if (timeout == 0)
		return false;
	return wm_kosm_wait_event(slot, value, timeout);
}

void MTLSharedEvent_setWin32EventAtValue(obj_handle_t event, obj_handle_t listener, void *nt_event_handle,
					 uint64_t at_value)
{
	CALLED();
	(void)listener;
	wm_gaps_lock(1);
	wm_kosm_shared_event_bind_win32(event, nt_event_handle, at_value);
	LeaveCriticalSection(&lock);
}

obj_handle_t SharedEventListener_create(void)
{
	obj_handle_t h;

	CALLED();
	EnterCriticalSection(&lock);
	h = new_object(K_LISTENER);
	LeaveCriticalSection(&lock);
	return h;
}

void SharedEventListener_start(obj_handle_t listener)
{
	CALLED();
	(void)listener;
}

void SharedEventListener_destroy(obj_handle_t listener)
{
	CALLED();
	(void)listener;
}

obj_handle_t MTLDevice_newEvent(obj_handle_t dev)
{
	CALLED();
	return MTLDevice_newSharedEvent(dev);
}

obj_handle_t MTLDevice_newFence(obj_handle_t dev)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_fence();
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newMeshRenderPipelineState(obj_handle_t dev, const struct WMTMeshRenderPipelineInfo *info,
						  obj_handle_t *err_out)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_mesh_render_pipeline(info, err_out);
	LeaveCriticalSection(&lock);
	return h;
}

bool RuxnKosmHasLogicOp(void)
{
	return wm_kosm_has_logic_op();
}

bool RuxnKosmHasMesh(void)
{
	return wm_kosm_has_mesh();
}

uint32_t RuxnKosmMultiDraw(void)
{
	return wm_kosm_multi_draw();
}

bool RuxnKosmHasTimestamps(void)
{
	return wm_kosm_has_timestamps();
}

uint64_t RuxnKosmTimestampFrequency(void)
{
	return wm_kosm_timestamp_frequency();
}

bool RuxnKosmClockCalibration(uint64_t *gpu_ts, uint64_t *cpu_qpc)
{
	return wm_kosm_clock_calibration(gpu_ts, cpu_qpc);
}

obj_handle_t RuxnNewCounterHeap(uint32_t count)
{
	obj_handle_t h;

	if (!wm_kosm_device_page())
		return 0;
	EnterCriticalSection(&lock);
	h = wm_kosm_new_counter_heap(count);
	LeaveCriticalSection(&lock);
	return h;
}
