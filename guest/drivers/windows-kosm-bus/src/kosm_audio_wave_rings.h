/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * BAR 4 ring binding, atomic mixer synchronization, and PCM streaming helpers
 * for kosmaudio.sys (included by kosm_audio_wave.c).
 */

#pragma once

/* ------------------------------------------------------------------------
 * BAR 4 Ring Binding & Atomic Mixer Synchronization
 * ------------------------------------------------------------------------ */

static NTSTATUS KosmAudioBindRing(UCHAR *SliceBase,
				  ULONG64 SliceLen,
				  uint32_t RingOff,
				  uint32_t RingCap,
				  struct kosm_ring_hdr **OutHdr,
				  UCHAR **OutData,
				  uint32_t *OutCap,
				  uint32_t *OutMask)
{
	struct kosm_ring_hdr *ring;
	uint32_t dataOff = KOSM_AUDIO_RING_DATA_OFF;
	uint32_t magic;

	if (RingCap == 0u || !KosmIsPowerOfTwo(RingCap) ||
	    RingCap < KOSM_BUS_PAGE_SIZE ||
	    (RingOff & (KOSM_BUS_PAGE_SIZE - 1u)) != 0u) {
		return STATUS_DEVICE_DATA_ERROR;
	}

	if ((ULONG64)RingOff + (ULONG64)dataOff + (ULONG64)RingCap > SliceLen)
		return STATUS_DEVICE_DATA_ERROR;

	ring = (struct kosm_ring_hdr *)(SliceBase + RingOff);
	magic = KosmLoadAcquire32(&ring->magic);
	if (magic == KOSM_BUS_RING_MAGIC) {
		uint32_t hdrDataOff = KosmReadOnce32(&ring->data_offset);
		uint32_t hdrDataSize = KosmReadOnce32(&ring->data_size);

		if (hdrDataOff < sizeof(struct kosm_ring_hdr) ||
		    hdrDataSize != RingCap ||
		    (ULONG64)RingOff + (ULONG64)hdrDataOff + (ULONG64)hdrDataSize > SliceLen) {
			return STATUS_DEVICE_DATA_ERROR;
		}
		dataOff = hdrDataOff;
	} else if (magic != 0u) {
		return STATUS_DEVICE_DATA_ERROR;
	}

	*OutHdr = ring;
	*OutData = (UCHAR *)ring + dataOff;
	*OutCap = RingCap;
	*OutMask = RingCap - 1u;
	return STATUS_SUCCESS;
}

static LONG KosmAudioVolumeWireToDb(uint32_t WireVol)
{
	if (WireVol >= KOSM_AUDIO_MAX_VOLUME)
		return KOSM_AUDIO_DB_MAX;
	if (WireVol == 0u)
		return KOSM_AUDIO_DB_MIN;

	/* Linear map [0..255] -> [-96 dB .. 0 dB] in 16.16 fixed-point dB */
	return KOSM_AUDIO_DB_MIN +
	       (LONG)(((LONGLONG)WireVol * (LONGLONG)(-KOSM_AUDIO_DB_MIN)) /
		      (LONGLONG)KOSM_AUDIO_MAX_VOLUME);
}

static uint32_t KosmAudioVolumeDbToWire(LONG DbValue)
{
	LONGLONG scaled;

	if (DbValue >= KOSM_AUDIO_DB_MAX)
		return KOSM_AUDIO_MAX_VOLUME;
	if (DbValue <= KOSM_AUDIO_DB_MIN)
		return 0u;

	scaled = ((LONGLONG)(DbValue - KOSM_AUDIO_DB_MIN) *
		  (LONGLONG)KOSM_AUDIO_MAX_VOLUME) /
		 (LONGLONG)(-KOSM_AUDIO_DB_MIN);
	if (scaled < 0)
		return 0u;
	if (scaled > (LONGLONG)KOSM_AUDIO_MAX_VOLUME)
		return KOSM_AUDIO_MAX_VOLUME;
	return (uint32_t)scaled;
}

/* Lock-free Topology Property Handler for KSPROPERTY_AUDIO_VOLUMELEVEL / MUTE */
NTSTATUS KosmAudioMixerPropertyHandler(
	_In_ PKOSM_AUDIO_ADAPTER Adapter,
	_In_ const KSPROPERTY *Property,
	_Inout_ PVOID ValueBuffer,
	_Inout_ PULONG ValueSize)
{
	if (!Adapter || !Adapter->Hdr || !Property || !ValueBuffer || !ValueSize)
		return STATUS_INVALID_PARAMETER;
	if (InterlockedCompareExchange(&Adapter->Removing, 0, 0) != 0)
		return STATUS_DEVICE_REMOVED;

	if (Property->Id == KSPROPERTY_AUDIO_VOLUMELEVEL) {
		if (*ValueSize < sizeof(LONG))
			return STATUS_BUFFER_TOO_SMALL;

		if ((Property->Flags & KSPROPERTY_TYPE_GET) != 0u) {
			uint32_t vol = KosmLoadAcquire32(&Adapter->Hdr->mixer_volume);

			*(PLONG)ValueBuffer = KosmAudioVolumeWireToDb(vol);
			*ValueSize = sizeof(LONG);
			return STATUS_SUCCESS;
		}
		if ((Property->Flags & KSPROPERTY_TYPE_SET) != 0u) {
			uint32_t wireVol = KosmAudioVolumeDbToWire(*(const LONG *)ValueBuffer);

			KosmStoreRelease32(&Adapter->Hdr->mixer_volume, wireVol);
			return STATUS_SUCCESS;
		}
		return STATUS_NOT_SUPPORTED;
	}

	if (Property->Id == KSPROPERTY_AUDIO_MUTE) {
		if (*ValueSize < sizeof(BOOL))
			return STATUS_BUFFER_TOO_SMALL;

		if ((Property->Flags & KSPROPERTY_TYPE_GET) != 0u) {
			uint32_t muted = KosmLoadAcquire32(&Adapter->Hdr->mixer_muted);

			*(BOOL *)ValueBuffer = (muted != 0u) ? 1u : 0u;
			*ValueSize = sizeof(BOOL);
			return STATUS_SUCCESS;
		}
		if ((Property->Flags & KSPROPERTY_TYPE_SET) != 0u) {
			uint32_t newMuted = (*(const BOOL *)ValueBuffer != 0u) ? 1u : 0u;

			KosmStoreRelease32(&Adapter->Hdr->mixer_muted, newMuted);
			return STATUS_SUCCESS;
		}
		return STATUS_NOT_SUPPORTED;
	}

	return STATUS_NOT_SUPPORTED;
}

/* ------------------------------------------------------------------------
 * Playback & Capture BAR 4 PCM Streaming (with 500 ms Idle Auto-Stop)
 * ------------------------------------------------------------------------ */

static BOOLEAN KosmAudioBufferIsSilent(const UCHAR *Buf, ULONG Bytes)
{
	ULONG i = 0u;

	while (i + sizeof(uint64_t) <= Bytes) {
		uint64_t word = 0ULL;

		RtlCopyMemory(&word, Buf + i, sizeof(word));
		if (word != 0ULL)
			return FALSE;
		i += (ULONG)sizeof(uint64_t);
	}
	for (; i < Bytes; i++) {
		if (Buf[i] != 0u)
			return FALSE;
	}
	return TRUE;
}

static VOID KosmAudioRingDoorbell(PKOSM_AUDIO_ADAPTER Adapter,
				  uint32_t QueueId,
				  ULONG Value)
{
	if (Adapter->BusIfAcquired) {
		Adapter->BusIf.RingDoorbell(Adapter->BusIf.InterfaceHeader.Context,
					    KOSM_BUS_SVC_AUDIO, QueueId, Value);
	}
}

/* Rings the host if its AudioUnit is stopped or waits for frames. */
static VOID KosmAudioPbWakeHostLocked(PKOSM_AUDIO_ADAPTER Adapter, BOOLEAN Force)
{
	KosmMb();
	if (Force ||
	    KosmReadOnce32(&Adapter->Hdr->host_playback_running) == 0u ||
	    KosmReadOnce32(&Adapter->PbRing->cons_sleeping) != 0u) {
		KosmAudioRingDoorbell(Adapter, KOSM_AUDIO_QUEUE_PLAYBACK, 1u);
	}
}

/*
 * Tops the ring up with silence to the cushion and ties the stream's position to
 * what the host plays from here on.
 */
static VOID KosmAudioPbPrimeLocked(PKOSM_AUDIO_ADAPTER Adapter)
{
	static const UCHAR silence[512];
	PKOSM_AUDIO_STREAM pb = &Adapter->Playback;
	uint64_t head = KosmReadOnce64(&Adapter->PbRing->head);
	uint64_t used = head - KosmLoadAcquire64(&Adapter->PbRing->tail);
	uint64_t cushion = (uint64_t)KOSM_AUDIO_TARGET_INFLIGHT_FRAMES * pb->FrameBytes;

	pb->HwBaseFrames = KosmLoadAcquire64(&Adapter->Hdr->playback_frames_consumed) -
			   pb->PushedTotalFrames;
	pb->HostFrames = pb->PushedTotalFrames;
	pb->HostStepFrames = 0ULL;
	pb->ClockTrim = 0;

	if (used > (uint64_t)Adapter->PbCap || used >= cushion)
		return;
	for (cushion -= used; cushion > 0ULL;) {
		SIZE_T n = (cushion < sizeof(silence)) ? (SIZE_T)cushion : sizeof(silence);

		KosmRingByteWrite(Adapter->PbData, Adapter->PbCap, Adapter->PbMask,
				  &head, silence, n);
		cushion -= n;
	}
	KosmStoreRelease64(&Adapter->PbRing->head, head);
}

/* Starts the host with silence. The position waits for the first callback. */
static VOID KosmAudioPbStartHostLocked(PKOSM_AUDIO_ADAPTER Adapter)
{
	PKOSM_AUDIO_STREAM pb = &Adapter->Playback;

	pb->HostActive = TRUE;
	pb->ClockRuns = FALSE;
	pb->LastAudioTick100ns = KeQueryInterruptTime();
	KosmStoreRelease32(&Adapter->PbRing->irq_state, KOSM_IRQ_ARMED);
	KosmStoreRelease32(&Adapter->Hdr->playback_active, 1u);
	KosmAudioPbPrimeLocked(Adapter);
	KosmAudioPbWakeHostLocked(Adapter, TRUE);
}

/*
 * Where the stream is now, in frames since it started. WASAPI counts on a
 * position that moves evenly, but the host tells what it has played only once
 * per CoreAudio callback, and the interrupt for it comes sooner or later. So the
 * position goes by the clock, up to 1 % faster or slower to stay with the host,
 * and waits for a host that has stopped. While the host is parked in silence the
 * clock alone moves it.
 */
static uint64_t KosmAudioPbPositionLocked(PKOSM_AUDIO_ADAPTER Adapter)
{
	PKOSM_AUDIO_STREAM pb = &Adapter->Playback;
	LARGE_INTEGER freq;
	ULONGLONG now = (ULONGLONG)KeQueryPerformanceCounter(&freq).QuadPart;
	ULONGLONG ticks;
	uint64_t played;
	uint64_t position;
	uint64_t rate = (uint64_t)pb->SampleRate * (uint64_t)(1024 + pb->ClockTrim);
	LONGLONG behind;

	if (freq.QuadPart <= 0)
		return pb->PushedTotalFrames;
	if (now < pb->AnchorQpc) {
		/* The clock can step back a little when the machine was held. */
		pb->AnchorFrames = pb->PushedTotalFrames;
		pb->AnchorQpc = now;
	}
	ticks = now - pb->AnchorQpc;
	position = pb->AnchorFrames +
		   ((ticks / (ULONGLONG)freq.QuadPart) * rate +
		    (ticks % (ULONGLONG)freq.QuadPart) * rate / (ULONGLONG)freq.QuadPart) / 1024u;
	if (!pb->HostActive)
		return position;

	played = KosmLoadAcquire64(&Adapter->Hdr->playback_frames_consumed) - pb->HwBaseFrames;
	if (pb->ClockRuns) {
		uint64_t most = pb->HostFrames + pb->HostStepFrames +
				KOSM_AUDIO_TARGET_INFLIGHT_FRAMES;

		if (position > most)
			position = most;
	}
	if (played == pb->HostFrames) {
		if (pb->ClockRuns)
			return position;
		/* A host that came anew may have dropped the cushion it is to start with. */
		if (KosmReadOnce64(&Adapter->PbRing->head) ==
		    KosmLoadAcquire64(&Adapter->PbRing->tail))
			KosmAudioPbPrimeLocked(Adapter);
		return pb->PushedTotalFrames;
	}

	if (!pb->ClockRuns || played - pb->HostFrames > (uint64_t)Adapter->PbCap) {
		/* The host's first callback, or its count began anew. */
		KosmAudioPbPrimeLocked(Adapter);
		pb->ClockRuns = TRUE;
		pb->AnchorFrames = pb->PushedTotalFrames;
		pb->AnchorQpc = now;
		return pb->PushedTotalFrames;
	}

	behind = (LONGLONG)(played - position) / 4;
	pb->ClockTrim = (behind > 10) ? 10 : (behind < -10) ? -10 : (LONG)behind;
	pb->HostStepFrames = played - pb->HostFrames;
	pb->HostFrames = played;
	pb->AnchorFrames = position;
	pb->AnchorQpc = now;
	return position;
}

/*
 * A program that waits for events writes one part of the buffer for each, so the
 * position enters no second part before the event for the first is set. The timer
 * brings it on then.
 */
static uint64_t KosmAudioPbHoldBackLocked(PKOSM_AUDIO_STREAM Pb, uint64_t Position)
{
	uint64_t part;
	uint64_t last;

	Pb->HeldBack = FALSE;
	if (!Pb->NotifyEvent || Pb->NotificationCount == 0u)
		return Position;
	part = Pb->BufferBytes / Pb->NotificationCount / Pb->FrameBytes;
	if (part == 0ULL)
		return Position;
	last = (Pb->LastNotifiedSlot + 2ULL) * part - 1ULL;
	if (Position <= last)
		return Position;
	Pb->HeldBack = TRUE;
	if (!Pb->HostActive && Position - last > Pb->BufferBytes / Pb->FrameBytes) {
		/* The machine was held for long. In silence there is nothing to catch up with. */
		Pb->AnchorFrames = last;
		Pb->AnchorQpc = (ULONGLONG)KeQueryPerformanceCounter(NULL).QuadPart;
	}
	return last;
}

/*
 * Brings the stream to its position now and hands the frames passed on the way
 * to the host. Nothing from the position on is read: WASAPI may still write it.
 */
static VOID KosmAudioPbFeedLocked(PKOSM_AUDIO_ADAPTER Adapter)
{
	PKOSM_AUDIO_STREAM pb = &Adapter->Playback;
	uint64_t position;
	uint64_t frames;
	uint64_t bufferFrames;
	uint64_t head;
	uint64_t used;
	ULONG copyBytes;
	ULONG firstBytes;
	ULONG secondBytes;

	if (pb->State != KSSTATE_RUN || !pb->CyclicBuf ||
	    pb->FrameBytes == 0u || pb->BufferBytes < pb->FrameBytes)
		return;

	position = KosmAudioPbHoldBackLocked(pb, KosmAudioPbPositionLocked(Adapter));
	if (position <= pb->PushedTotalFrames) {
		if (pb->HostActive)
			KosmAudioPbWakeHostLocked(Adapter, FALSE);
		return;
	}

	/* More than a whole buffer behind, the oldest frames are written over. */
	frames = position - pb->PushedTotalFrames;
	bufferFrames = pb->BufferBytes / pb->FrameBytes;
	if (frames > bufferFrames) {
		uint64_t lost = frames - bufferFrames;

		pb->PushedTotalFrames += lost;
		pb->CyclicCursorBytes = (ULONG)((pb->CyclicCursorBytes +
						 lost * pb->FrameBytes) % pb->BufferBytes);
		frames = bufferFrames;
	}

	copyBytes = (ULONG)frames * pb->FrameBytes;
	firstBytes = pb->BufferBytes - pb->CyclicCursorBytes;
	if (firstBytes > copyBytes)
		firstBytes = copyBytes;
	secondBytes = copyBytes - firstBytes;

	if (!KosmAudioBufferIsSilent(pb->CyclicBuf + pb->CyclicCursorBytes, firstBytes) ||
	    !KosmAudioBufferIsSilent(pb->CyclicBuf, secondBytes)) {
		pb->LastAudioTick100ns = KeQueryInterruptTime();
		if (!pb->HostActive) {
			/* These frames follow once the host plays. */
			KosmAudioPbStartHostLocked(Adapter);
			return;
		}
	}

	if (pb->HostActive) {
		head = KosmReadOnce64(&Adapter->PbRing->head);
		used = head - KosmLoadAcquire64(&Adapter->PbRing->tail);
		if (used <= (uint64_t)Adapter->PbCap &&
		    (uint64_t)Adapter->PbCap - used >= copyBytes) {
			KosmRingByteWrite(Adapter->PbData, Adapter->PbCap, Adapter->PbMask, &head,
					  pb->CyclicBuf + pb->CyclicCursorBytes, firstBytes);
			KosmRingByteWrite(Adapter->PbData, Adapter->PbCap, Adapter->PbMask, &head,
					  pb->CyclicBuf, secondBytes);
			KosmStoreRelease64(&Adapter->PbRing->head, head);
		}
	} else {
		used = 1ULL;
	}

	pb->CyclicCursorBytes = (pb->CyclicCursorBytes + copyBytes) % pb->BufferBytes;
	pb->PushedTotalFrames += frames;

	if (used == 0ULL) {
		/* The ring ran dry: one gap, and the cushion is back. */
		KosmAudioPbPrimeLocked(Adapter);
	}
	if (pb->HostActive)
		KosmAudioPbWakeHostLocked(Adapter, FALSE);
}

static VOID KosmAudioCapDrainLocked(PKOSM_AUDIO_ADAPTER Adapter)
{
	PKOSM_AUDIO_STREAM cap = &Adapter->Capture;
	uint64_t head;
	uint64_t tail;
	uint64_t availBytes;
	ULONG copyBytes;
	ULONG firstBytes;
	ULONG secondBytes;

	if (cap->State != KSSTATE_RUN || !cap->CyclicBuf ||
	    cap->FrameBytes == 0u || cap->BufferBytes == 0u) {
		return;
	}

	head = KosmLoadAcquire64(&Adapter->CapRing->head);
	tail = KosmReadOnce64(&Adapter->CapRing->tail);
	availBytes = head - tail;
	if (availBytes > (uint64_t)Adapter->CapCap) {
		KosmStoreRelease64(&Adapter->CapRing->tail, head);
		return;
	}

	availBytes -= (availBytes % cap->FrameBytes);
	if (availBytes == 0ULL)
		return;

	copyBytes = (availBytes > (uint64_t)cap->BufferBytes)
			    ? cap->BufferBytes : (ULONG)availBytes;
	if (availBytes > (uint64_t)copyBytes)
		tail += (availBytes - (uint64_t)copyBytes);

	firstBytes = cap->BufferBytes - cap->CyclicCursorBytes;
	if (firstBytes > copyBytes)
		firstBytes = copyBytes;
	secondBytes = copyBytes - firstBytes;

	KosmRingByteRead(Adapter->CapData, Adapter->CapCap, Adapter->CapMask,
			 &tail, cap->CyclicBuf + cap->CyclicCursorBytes, firstBytes);
	if (secondBytes > 0u) {
		KosmRingByteRead(Adapter->CapData, Adapter->CapCap, Adapter->CapMask,
				 &tail, cap->CyclicBuf, secondBytes);
	}

	KosmStoreRelease64(&Adapter->CapRing->tail, tail);
	cap->CyclicCursorBytes = (cap->CyclicCursorBytes + copyBytes) % cap->BufferBytes;
	cap->PushedTotalFrames += (uint64_t)(copyBytes / cap->FrameBytes);
}

static VOID KosmAudioArmIdleTimerLocked(PKOSM_AUDIO_ADAPTER Adapter, ULONG PeriodMs)
{
	LARGE_INTEGER due;

	due.QuadPart = -(LONGLONG)PeriodMs * 10000LL;
	KeSetTimerEx(&Adapter->IdleTimer, due, (LONG)PeriodMs, &Adapter->IdleDpc);
	Adapter->IdleTimerArmed = TRUE;
	Adapter->IdleTimerMs = PeriodMs;
}

/* Sets the timer to what the running stream needs now. */
static VOID KosmAudioPbPaceTimerLocked(PKOSM_AUDIO_ADAPTER Adapter)
{
	PKOSM_AUDIO_STREAM pb = &Adapter->Playback;
	ULONG ms = pb->HeldBack ? KOSM_AUDIO_HELD_POLL_MS :
		   pb->HostActive ? KOSM_AUDIO_IDLE_POLL_MS : KOSM_AUDIO_SILENT_POLL_MS;

	if (!Adapter->IdleTimerArmed || Adapter->IdleTimerMs != ms)
		KosmAudioArmIdleTimerLocked(Adapter, ms);
}

static BOOLEAN KosmAudioShouldNotifyLocked(PKOSM_AUDIO_STREAM Stream,
					     uint64_t TotalFrames)
{
	uint64_t periodBytes;
	uint64_t totalBytes;
	uint64_t slot;

	if (!Stream->NotifyEvent)
		return FALSE;
	if (Stream->NotificationCount == 0u || Stream->BufferBytes == 0u ||
	    Stream->FrameBytes == 0u) {
		return TRUE;
	}
	periodBytes = (uint64_t)(Stream->BufferBytes / Stream->NotificationCount);
	if (periodBytes == 0ULL)
		return TRUE;
	totalBytes = TotalFrames * (uint64_t)Stream->FrameBytes;
	slot = totalBytes / periodBytes;
	if (slot != Stream->LastNotifiedSlot) {
		Stream->LastNotifiedSlot = slot;
		return TRUE;
	}
	return FALSE;
}

/* The event to set if the playback position has come into another part of the buffer. */
static PKEVENT KosmAudioPbNotifyLocked(PKOSM_AUDIO_STREAM Stream)
{
	return KosmAudioShouldNotifyLocked(Stream, Stream->PushedTotalFrames)
		       ? Stream->NotifyEvent : NULL;
}

/*
 * 500 ms idle auto-stop DPC matching mac/kosm-bus-host/src/audio.rs.
 * Parks CoreAudio cleanly when guest playback outputs continuous silence.
 */
static VOID NTAPI KosmAudioIdleTimerDpc(
	_In_ PKDPC Dpc,
	_In_opt_ PVOID DeferredContext,
	_In_opt_ PVOID SystemArgument1,
	_In_opt_ PVOID SystemArgument2)
{
	PKOSM_AUDIO_ADAPTER adapter = (PKOSM_AUDIO_ADAPTER)DeferredContext;
	PKOSM_AUDIO_STREAM pb;
	PKEVENT notifyEv = NULL;
	KIRQL irql;
	ULONGLONG now100ns;
	ULONGLONG idleMs;

	UNREFERENCED_PARAMETER(Dpc);
	UNREFERENCED_PARAMETER(SystemArgument1);
	UNREFERENCED_PARAMETER(SystemArgument2);

	if (!adapter || InterlockedCompareExchange(&adapter->Removing, 0, 0) != 0)
		return;

	pb = &adapter->Playback;

	KeAcquireSpinLock(&pb->Lock, &irql);
	if (pb->State == KSSTATE_RUN && pb->HostActive) {
		KosmAudioPbFeedLocked(adapter);
		now100ns = KeQueryInterruptTime();
		idleMs = (now100ns >= pb->LastAudioTick100ns)
				 ? ((now100ns - pb->LastAudioTick100ns) / 10000ULL)
				 : 0ULL;
		if (pb->ClockRuns && idleMs >= KOSM_AUDIO_IDLE_STOP_MS) {
			/* From here the clock alone moves the position. */
			pb->HostActive = FALSE;
			pb->ClockTrim = 0;
			pb->AnchorFrames = pb->PushedTotalFrames;
			pb->AnchorQpc = (ULONGLONG)KeQueryPerformanceCounter(NULL).QuadPart;
			KosmStoreRelease32(&adapter->Hdr->playback_active, 0u);
			KosmAudioRingDoorbell(adapter, KOSM_AUDIO_QUEUE_PLAYBACK, 0u);
		}
	} else if (pb->State == KSSTATE_RUN) {
		/* On-demand resume when WASAPI writes fresh non-silent audio */
		KosmAudioPbFeedLocked(adapter);
	}
	if (pb->State == KSSTATE_RUN) {
		notifyEv = KosmAudioPbNotifyLocked(pb);
		KosmAudioPbPaceTimerLocked(adapter);
	}
	KeReleaseSpinLock(&pb->Lock, irql);

	if (notifyEv)
		KeSetEvent(notifyEv, IO_NO_INCREMENT, FALSE);
}
