/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Runs the playback feed of kosmaudio.sys against a WASAPI that writes just
 * ahead of the position it is told, and a host that takes frames once per
 * CoreAudio callback. What the host gets must be what WASAPI wrote, in order.
 * Built and run by build.sh --syntax-check.
 */
#include "../src/kosm_audio_wave.c"

#include <stdio.h>
#include <stdlib.h>

#define RING_BYTES (512u * 1024u)
#define US_PER_S   1000000ull

static uint64_t now_us;
static LONGLONG clock_step;
static uint64_t event_us; /* when the program that waits for the event runs */
static struct kosm_audio_header hdr;
static struct kosm_ring_hdr ring;
static UCHAR ring_data[RING_BYTES];
static KOSM_AUDIO_ADAPTER adapter;
static int failed;

/* The kernel calls that the feed makes, on the test's clock. */
LARGE_INTEGER NTAPI KeQueryPerformanceCounter(PLARGE_INTEGER freq)
{
	LARGE_INTEGER t;

	if (freq)
		freq->QuadPart = 24000000;
	t.QuadPart = (LONGLONG)(now_us * 24u) + clock_step;
	return t;
}
ULONGLONG NTAPI KeQueryInterruptTime(VOID) { return now_us * 10u; }

static void check(int ok, const char *what)
{
	printf("%s: %s\n", ok ? "ok" : "FAIL", what);
	if (!ok)
		failed = 1;
}

VOID NTAPI KeAcquireSpinLock(PKSPIN_LOCK lock, PKIRQL old) { (void)lock; *old = 0; }
VOID NTAPI KeReleaseSpinLock(PKSPIN_LOCK lock, KIRQL old) { (void)lock; (void)old; }

LONG NTAPI KeSetEvent(PKEVENT e, LONG inc, BOOLEAN wait)
{
	(void)e;
	(void)inc;
	(void)wait;
	if (!event_us)
		event_us = now_us + 20u + (uint64_t)(rand() % 500);
	return 0;
}

/* The one timer: the test calls the DPC when it is due. */
static uint64_t timer_us, timer_period_us;
BOOLEAN NTAPI KeSetTimerEx(PKTIMER timer, LARGE_INTEGER due, LONG period, PKDPC dpc)
{
	(void)timer;
	(void)dpc;
	timer_us = now_us + (uint64_t)(-due.QuadPart / 10);
	timer_period_us = (uint64_t)period * 1000u;
	return TRUE;
}
BOOLEAN NTAPI KeCancelTimer(PKTIMER timer) { (void)timer; timer_us = 0; return TRUE; }

/* The host: CoreAudio callbacks, what they got, and the interrupt after each. */
#define GOT_MAX (48000u * 40u)
static float got[GOT_MAX];
static uint32_t got_n, dry;
static uint64_t host_tail, host_consumed, callback_us, irq_us;
static uint32_t callback_frames = 512;
static BOOLEAN host_runs;

static VOID NTAPI doorbell(PVOID ctx, ULONG svc, ULONG queue, ULONG value)
{
	(void)ctx;
	(void)svc;
	(void)queue;
	(void)value;
	if (hdr.playback_active && !host_runs) {
		host_runs = TRUE;
		callback_us = now_us + 40000u; /* CoreAudio needs a while to start */
		KosmWriteOnce32(&hdr.host_playback_running, 1u);
	}
}

static void host_callback(void)
{
	uint64_t have = (KosmReadOnce64(&ring.head) - host_tail) / 8u;
	uint32_t n = have < callback_frames ? (uint32_t)have : callback_frames;

	if (n == 0u && !hdr.playback_active) {
		host_runs = FALSE; /* played out */
		KosmWriteOnce32(&hdr.host_playback_running, 0u);
		return;
	}
	dry += n < callback_frames && hdr.playback_active;
	for (uint32_t i = 0; i < n && got_n < GOT_MAX; i++) {
		memcpy(&got[got_n++], &ring_data[host_tail % RING_BYTES], 4);
		host_tail += 8u;
	}
	host_consumed += n;
	KosmStoreRelease64(&ring.tail, host_tail);
	KosmStoreRelease64(&hdr.playback_frames_consumed, host_consumed);
	callback_us += (uint64_t)callback_frames * US_PER_S / 48000u;
	irq_us = now_us + 50u + (uint64_t)(rand() % 3000);
}

/* WASAPI: each 10 ms it writes 10 ms periods up to about two periods past the position. */
static uint64_t wrote, stream_pos;
static ULONG last_offset;
static uint32_t silent_from, silent_to; /* in periods */
static float next_value;

static void wasapi_pass(void)
{
	KOSM_AUDIO_STREAM *pb = &adapter.Playback;
	KSAUDIO_POSITION pos;

	KosmAudioGetStreamPosition(&adapter, pb, &pos);
	stream_pos += ((ULONG)pos.PlayOffset + pb->BufferBytes - last_offset) % pb->BufferBytes / 8u;
	last_offset = (ULONG)pos.PlayOffset;
	while (wrote + 480u <= stream_pos + 1020u) {
		uint32_t period = (uint32_t)(wrote / 480u);
		BOOLEAN silent = period >= silent_from && period < silent_to;

		for (uint32_t i = 0; i < 480u; i++, wrote++) {
			float f[2] = { 0.0f, 0.0f };

			if (!silent)
				f[0] = f[1] = ++next_value;
			memcpy(pb->CyclicBuf + wrote * 8u % pb->BufferBytes, f, 8);
		}
	}
}

/* A program that waits for events writes the next half of its buffer at each. */
static BOOLEAN by_event;

static void write_half(void)
{
	KOSM_AUDIO_STREAM *pb = &adapter.Playback;
	uint32_t half = pb->BufferBytes / 16u;
	BOOLEAN silent = wrote >= silent_from * 480ull && wrote < silent_to * 480ull;

	for (uint32_t i = 0; i < half; i++, wrote++) {
		float f[2] = { 0.0f, 0.0f };

		if (!silent)
			f[0] = f[1] = ++next_value;
		memcpy(pb->CyclicBuf + wrote * 8u % pb->BufferBytes, f, 8);
	}
}

static uint64_t held_until; /* the guest's processors stand still, the host goes on */

static void run(uint64_t us)
{
	uint64_t end = now_us + us, pass = now_us + 10000u;

	for (; now_us < end; now_us += 50u) {
		if (host_runs && now_us >= callback_us)
			host_callback();
		if (now_us < held_until)
			continue;
		if (event_us && now_us >= event_us) {
			event_us = 0;
			if (by_event)
				write_half();
		}
		if (irq_us && now_us >= irq_us) {
			irq_us = 0;
			KosmAudioPbMsixDpc(&adapter, 0);
		}
		if (timer_us && now_us >= timer_us) {
			timer_us = now_us + timer_period_us;
			KosmAudioIdleTimerDpc(NULL, &adapter, NULL, NULL);
		}
		if (!by_event && now_us >= pass) {
			pass += 10000u + (uint64_t)(rand() % 1000) - 500u;
			wasapi_pass();
		}
	}
}

/* A stream as Windows opens one: format, buffer, ACQUIRE, PAUSE, first data, RUN. */
static void open_stream(ULONG bytes)
{
	static UCHAR *buf;
	static KEVENT event;
	KOSM_AUDIO_STREAM *pb = &adapter.Playback;

	free(buf);
	buf = calloc(1, bytes);
	pb->CyclicBuf = buf;
	pb->BufferBytes = bytes;
	pb->FrameBytes = 8u;
	pb->SampleRate = 48000u;
	wrote = stream_pos = 0;
	last_offset = 0;
	got_n = dry = 0;
	next_value = 0.0f;
	KosmAudioSetStreamState(&adapter, pb, KSSTATE_ACQUIRE);
	KosmAudioSetStreamState(&adapter, pb, KSSTATE_PAUSE);
	pb->NotifyEvent = by_event ? &event : NULL;
	pb->NotificationCount = by_event ? 2u : 0u;
	event_us = 0;
	if (by_event) {
		write_half();
		write_half();
	} else
		wasapi_pass();
	KosmAudioSetStreamState(&adapter, pb, KSSTATE_RUN);
}

static void close_stream(void)
{
	KosmAudioSetStreamState(&adapter, &adapter.Playback, KSSTATE_PAUSE);
	KosmAudioSetStreamState(&adapter, &adapter.Playback, KSSTATE_STOP);
	run(100000u);
}

/* What the host got but for silence: 1, 2, 3, ... and at least this many. */
static int in_order(uint32_t least)
{
	float want = 0.0f;

	for (uint32_t i = 0; i < got_n; i++) {
		if (got[i] == 0.0f)
			continue;
		if (got[i] != ++want) {
			printf("frame %u: %.0f, wants %.0f\n", i, got[i], want);
			return 0;
		}
	}
	return want >= (float)least;
}

/* The silence before the first sound, and all silence between sounds. */
static uint32_t lead(void)
{
	uint32_t n = 0;

	while (n < got_n && got[n] == 0.0f)
		n++;
	return n;
}

static uint32_t gaps(void)
{
	uint32_t n = 0, end = got_n;

	while (end > 0 && got[end - 1] == 0.0f)
		end--;
	for (uint32_t i = lead(); i < end; i++)
		n += got[i] == 0.0f;
	return n;
}

int main(void)
{
	static const uint32_t callbacks[] = { 256, 279, 512, 940 };

	setvbuf(stdout, NULL, _IOLBF, 0);
	adapter.Hdr = &hdr;
	adapter.PbRing = &ring;
	adapter.PbData = ring_data;
	adapter.PbCap = RING_BYTES;
	adapter.PbMask = RING_BYTES - 1u;
	adapter.BusIfAcquired = TRUE;
	adapter.BusIf.RingDoorbell = doorbell;

	for (size_t i = 0; i < sizeof(callbacks) / sizeof(callbacks[0]); i++) {
		callback_frames = callbacks[i];
		open_stream(16384u);
		run(10u * US_PER_S);
		printf("callback of %u frames: %u frames, sound after %u, gaps of %u, %u times dry\n",
		       callback_frames, got_n, lead(), gaps(), dry);
		check(in_order(9u * 48000u), "ten seconds arrive whole and in order");
		check(gaps() == 0 && dry == 0, "without a gap");
		check(lead() <= KOSM_AUDIO_TARGET_INFLIGHT_FRAMES + callback_frames,
		      "after no more than the cushion and one callback");
		close_stream();
	}

	/* 3 s of sound, 3 s of silence in which the host parks, sound again */
	callback_frames = 512;
	silent_from = 300;
	silent_to = 600;
	open_stream(16384u);
	run(5u * US_PER_S);
	check(!host_runs, "the host is parked in silence");
	run(5u * US_PER_S);
	check(host_runs && in_order(6u * 48000u), "sound after silence arrives whole");
	close_stream();
	silent_from = silent_to = 0;

	/* A smaller buffer after a stream that ended in the upper half of its own */
	open_stream(16384u);
	run(US_PER_S);
	for (int i = 0; i < 100 && adapter.Playback.CyclicCursorBytes <= 8192u; i++)
		run(1000u);
	close_stream();
	open_stream(8192u);
	check(adapter.Playback.CyclicCursorBytes < 8192u, "a new stream starts inside its buffer");
	run(2u * US_PER_S);
	check(in_order(48000u), "and with its first frame");

	/* A pause goes on where it stopped */
	KosmAudioSetStreamState(&adapter, &adapter.Playback, KSSTATE_PAUSE);
	run(300000u);
	KosmAudioSetStreamState(&adapter, &adapter.Playback, KSSTATE_RUN);
	run(2u * US_PER_S);
	check(in_order(3u * 48000u), "a pause loses nothing");
	close_stream();

	/* One half for each event: no event may stand for two halves, also after the guest was held */
	by_event = TRUE;
	for (size_t i = 0; i < sizeof(callbacks) / sizeof(callbacks[0]); i++) {
		callback_frames = callbacks[i];
		open_stream(16384u);
		for (int k = 0; k < 20; k++) {
			run(200000u + (uint64_t)(rand() % 20000));
			if (k % 5 == 4)
				held_until = now_us + 25000u;
		}
		printf("by event, callback of %u frames: %u frames, gaps of %u, %u times dry\n",
		       callback_frames, got_n, gaps(), dry);
		check(in_order(3u * 48000u), "a half for each event arrives in order");
		close_stream();
	}
	callback_frames = 512;
	silent_from = 100;
	silent_to = 300;
	open_stream(16384u);
	run(2u * US_PER_S);
	check(!host_runs && adapter.IdleTimerMs == KOSM_AUDIO_SILENT_POLL_MS, "parked, by event");
	clock_step = 24000000ll * 3600 * 8; /* and the machine sleeps for eight hours */
	run(3u * US_PER_S);
	check(host_runs && in_order(48000u), "sound comes back after it");
	check(adapter.IdleTimerMs == KOSM_AUDIO_IDLE_POLL_MS, "and the timer is slow again");
	close_stream();
	by_event = FALSE;

	/* The clock steps back, playing and parked */
	silent_from = 100;
	silent_to = 300;
	open_stream(16384u);
	run(500000u);
	clock_step -= 24000;
	run(1500000u);
	check(!host_runs, "parked before the clock steps back");
	clock_step -= 24000ll * 1000;
	run(3u * US_PER_S);
	check(host_runs && in_order(3u * 48000u - 24000u), "sound goes on after the clock stepped back");
	close_stream();
	silent_from = silent_to = 0;

	/* A host that comes anew drops what is in the ring without counting it */
	open_stream(16384u);
	host_tail = ring.head;
	KosmStoreRelease64(&ring.tail, host_tail);
	run(2u * US_PER_S);
	check(in_order(48000u), "a host that dropped the cushion plays too");
	close_stream();

	if (!failed)
		printf("kosmaudio feed test PASSED\n");
	return failed;
}
