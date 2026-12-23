// SPDX-License-Identifier: MIT
//
// A frame cap, on by default at the display's rate. A program with vertical
// sync off presents as fast as it can draw, and the display shows at most its
// refresh rate: the rest is processor and GPU time spent on frames nobody
// sees. On an M5 Pro, CS:Source at its fps_max of 400 held QEMU at 122 % of
// one core in the menu and 246 % in a map; capped, at 31 % and 66 %, with the
// same frames shown on the Mac.
//
// FrameCap, a DWORD under the service's Parameters key, read once a
// process: absent or 1, the display's refresh rate; 0, off; 2 to 1000,
// that many frames a second. RUXNUMD_FRAME_CAP in a process's environment
// does the same and wins over the key (0 turns the cap off for that
// process, as for a benchmark of how fast a game can draw). Only presents at interval 0 (no vertical sync, tearing allowed
// or not) wait: one at interval 1 or more is paced by the display already.
// dwm.exe is never held. The wait is a high-resolution waitable timer, not
// a spin, so the time goes back to the host.
//
// A present that comes later than its turn waits for nothing, and the next
// turn counts from it: a slow frame is not made up for by a burst.

#include "umd.h"
#include "umd_framecap.h"

#define PARAMETERS_KEY		L"SYSTEM\\CurrentControlSet\\Services\\ruxnwddm\\Parameters"
#define CAP_OFF			0
#define CAP_DISPLAY		1
#define CAP_MOST		1000
#define CAP_DEFAULT		CAP_DISPLAY
// Windows reports 0 or 1 for "the hardware's default"; take the lowest
// rate a display has.
#define REFRESH_UNKNOWN		60
#define REFRESH_RECHECK_MS	2000

#ifndef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION	0x00000002
#endif

static INIT_ONCE setting_once = INIT_ONCE_STATIC_INIT;
static UINT setting;
// Unsigned: the 32-bit build has only the unsigned 64-bit division helper
// (umd_util.c).
static ULONGLONG ticks_a_second;
static LONG refresh;			// Hz of the display mode
static LONGLONG refresh_checked;	// QPC ticks; 0: never

static UINT clamp_setting(DWORD value)
{
	return value > CAP_MOST ? CAP_MOST : (UINT)value;
}

BOOL umd_is_compositor(void)
{
	WCHAR image[MAX_PATH];
	DWORD n = GetModuleFileNameW(NULL, image, MAX_PATH), i;

	if (!n || n >= MAX_PATH)
		return FALSE;
	i = n;
	while (i && image[i - 1] != L'\\' && image[i - 1] != L'/')
		--i;
	return lstrcmpiW(image + i, L"dwm.exe") == 0;
}

static BOOL CALLBACK read_setting(INIT_ONCE *once, void *arg, void **context)
{
	DWORD value = CAP_DEFAULT, bytes = sizeof(value);
	char text[8];
	DWORD n, i;
	LARGE_INTEGER frequency;

	UNREFERENCED_PARAMETER(once);
	UNREFERENCED_PARAMETER(arg);
	UNREFERENCED_PARAMETER(context);
	if (RegGetValueW(HKEY_LOCAL_MACHINE, PARAMETERS_KEY, L"FrameCap", RRF_RT_REG_DWORD, NULL, &value,
			 &bytes) != ERROR_SUCCESS)
		value = CAP_DEFAULT;
	n = GetEnvironmentVariableA("RUXNUMD_FRAME_CAP", text, sizeof(text));
	if (n && n < sizeof(text)) {
		value = 0;
		for (i = 0; i < n && text[i] >= '0' && text[i] <= '9'; i++)
			value = value * 10 + (DWORD)(text[i] - '0');
	}
	if (!QueryPerformanceFrequency(&frequency) || frequency.QuadPart <= 0 || umd_is_compositor())
		value = CAP_OFF;
	ticks_a_second = (ULONGLONG)frequency.QuadPart;
	setting = clamp_setting(value);
	if (setting)
		umd_log("frame cap: setting (1: the display's rate)", setting);
	return TRUE;
}

static LONGLONG now_ticks(void)
{
	LARGE_INTEGER now;

	QueryPerformanceCounter(&now);
	return now.QuadPart;
}

// The display mode's rate, asked again every two seconds so a change of
// mode (a game going fullscreen at another rate) is followed.
static UINT display_rate(LONGLONG now)
{
	LONGLONG checked = __atomic_load_n(&refresh_checked, __ATOMIC_RELAXED);
	LONG hz = __atomic_load_n(&refresh, __ATOMIC_RELAXED);

	if (!checked || (ULONGLONG)(now - checked) > ticks_a_second / 1000 * REFRESH_RECHECK_MS) {
		DEVMODEW mode;
		LONG reported;

		umd_zero(&mode, sizeof(mode));
		mode.dmSize = sizeof(mode);
		reported = EnumDisplaySettingsW(NULL, ENUM_CURRENT_SETTINGS, &mode) ? (LONG)mode.dmDisplayFrequency : 0;
		hz = reported <= 1 ? REFRESH_UNKNOWN : reported;
		if (hz != __atomic_load_n(&refresh, __ATOMIC_RELAXED))
			umd_log("frame cap: display rate, Windows' value", (ULONG64)hz << 32 | (ULONG)reported);
		__atomic_store_n(&refresh, hz, __ATOMIC_RELAXED);
		__atomic_store_n(&refresh_checked, now, __ATOMIC_RELAXED);
	}
	return (UINT)hz;
}

static void sleep_for(struct umd_frame_cap *cap, ULONGLONG ticks)
{
	LARGE_INTEGER due;

	if (!cap->timer)
		cap->timer = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
						    TIMER_ALL_ACCESS);
	if (!cap->timer)
		cap->timer = CreateWaitableTimerExW(NULL, NULL, 0, TIMER_ALL_ACCESS);
	// Relative, in units of 100 ns. A wait is shorter than a second.
	due.QuadPart = -(LONGLONG)(ticks * 10000000 / ticks_a_second);
	if (cap->timer && SetWaitableTimer(cap->timer, &due, 0, NULL, NULL, FALSE)) {
		WaitForSingleObject(cap->timer, 1000);
		return;
	}
	Sleep((DWORD)(ticks * 1000 / ticks_a_second));
}

void umd_frame_cap_wait(struct umd_frame_cap *cap, UINT flip_interval)
{
	LONGLONG now, period, due;
	UINT fps;

	if (!cap)
		return;
	InitOnceExecuteOnce(&setting_once, read_setting, NULL, NULL);
	if (!setting)
		return;
	if (flip_interval != DXGI_DDI_FLIP_INTERVAL_IMMEDIATE &&
	    flip_interval != DXGI_DDI_FLIP_INTERVAL_IMMEDIATE_ALLOW_TEARING) {
		cap->next = 0;
		return;
	}
	now = now_ticks();
	fps = setting == CAP_DISPLAY ? display_rate(now) : setting;
	period = (LONGLONG)(ticks_a_second / fps);
	due = cap->next;
	if (due && now < due) {
		sleep_for(cap, (ULONGLONG)(due - now));
		now = now_ticks();
	}
	cap->next = (!due || now - due >= period) ? now + period : due + period;
}

void umd_frame_cap_end(struct umd_frame_cap *cap)
{
	if (cap && cap->timer) {
		CloseHandle(cap->timer);
		cap->timer = NULL;
	}
}
