/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * WaveRT stream buffer/state management, MSI-X DPCs, and
 * IMiniportWaveRTStreamNotification for kosmaudio.sys (included by kosm_audio_wave.c).
 */

#pragma once

/* ------------------------------------------------------------------------
 * WaveRT Stream Allocation, Format Configuration, State & Position
 * ------------------------------------------------------------------------ */

NTSTATUS KosmAudioAllocateWaveRtBuffer(
	_In_ PKOSM_AUDIO_STREAM Stream,
	_In_ ULONG RequestedBytes,
	_Out_ PMDL *OutMdl)
{
	PHYSICAL_ADDRESS highest;
	ULONG allocBytes;
	UCHAR *buf;
	PMDL mdl;

	if (!Stream || !OutMdl)
		return STATUS_INVALID_PARAMETER;

	allocBytes = (RequestedBytes >= PAGE_SIZE && RequestedBytes <= (128u * 1024u))
			     ? RequestedBytes : KOSM_AUDIO_WAVERT_BUF_BYTES;
	allocBytes = KosmAlignUp32(allocBytes, PAGE_SIZE);

	highest.QuadPart = (LONGLONG)0xFFFFFFFFFFFFFFFFULL;
	buf = (UCHAR *)MmAllocateContiguousMemory(allocBytes, highest);
	if (!buf)
		return STATUS_INSUFFICIENT_RESOURCES;
	RtlZeroMemory(buf, allocBytes);

	mdl = IoAllocateMdl(buf, allocBytes, FALSE, FALSE, NULL);
	if (!mdl) {
		MmFreeContiguousMemory(buf);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	MmBuildMdlForNonPagedPool(mdl);

	Stream->CyclicBuf = buf;
	Stream->CyclicMdl = mdl;
	Stream->BufferBytes = allocBytes;
	Stream->PortAllocated = FALSE;
	*OutMdl = mdl;
	return STATUS_SUCCESS;
}

VOID KosmAudioFreeWaveRtBuffer(_In_ PKOSM_AUDIO_STREAM Stream)
{
	if (!Stream || Stream->PortAllocated)
		return;
	if (Stream->CyclicMdl) {
		IoFreeMdl(Stream->CyclicMdl);
		Stream->CyclicMdl = NULL;
	}
	if (Stream->CyclicBuf) {
		MmFreeContiguousMemory(Stream->CyclicBuf);
		Stream->CyclicBuf = NULL;
	}
	Stream->BufferBytes = 0u;
}

static NTSTATUS KosmAudioExtractWaveFormat(
	_In_ PKSDATAFORMAT DataFormat,
	_Out_ WAVEFORMATEX *OutFmt)
{
	const KSDATAFORMAT_WAVEFORMATEX *wf;

	if (!DataFormat || !OutFmt)
		return STATUS_INVALID_PARAMETER;
	if (DataFormat->FormatSize < sizeof(KSDATAFORMAT_WAVEFORMATEX))
		return STATUS_INVALID_PARAMETER;

	wf = (const KSDATAFORMAT_WAVEFORMATEX *)DataFormat;
	*OutFmt = wf->WaveFormatEx;

	if (OutFmt->wFormatTag == WAVE_FORMAT_EXTENSIBLE) {
		const KSDATAFORMAT_WAVEFORMATEXTENSIBLE *wfe;

		if (DataFormat->FormatSize < sizeof(KSDATAFORMAT_WAVEFORMATEXTENSIBLE))
			return STATUS_INVALID_PARAMETER;
		wfe = (const KSDATAFORMAT_WAVEFORMATEXTENSIBLE *)DataFormat;
		if (IsEqualGUID(&wfe->WaveFormatExt.SubFormat, &KosmGuidSubFormatPcm))
			OutFmt->wFormatTag = WAVE_FORMAT_PCM;
		else if (IsEqualGUID(&wfe->WaveFormatExt.SubFormat, &KosmGuidSubFormatFloat))
			OutFmt->wFormatTag = WAVE_FORMAT_IEEE_FLOAT;
		else
			return STATUS_NOT_SUPPORTED;
	}

	return STATUS_SUCCESS;
}

NTSTATUS KosmAudioConfigureFormat(
	_In_ PKOSM_AUDIO_ADAPTER Adapter,
	_In_ PKOSM_AUDIO_STREAM Stream,
	_In_ const WAVEFORMATEX *Fmt)
{
	uint16_t wireFmt;
	ULONG frameBytes;
	KIRQL irql;

	if (!Adapter || !Stream || !Fmt)
		return STATUS_INVALID_PARAMETER;

	if (Fmt->nSamplesPerSec != KOSM_AUDIO_DEFAULT_RATE ||
	    Fmt->nChannels != KOSM_AUDIO_DEFAULT_CHANNELS) {
		return STATUS_NOT_SUPPORTED;
	}

	if (Fmt->wFormatTag == WAVE_FORMAT_PCM && Fmt->wBitsPerSample == 16u) {
		wireFmt = KOSM_AUDIO_FMT_S16_LE;
		frameBytes = 4u;
	} else if (Fmt->wFormatTag == WAVE_FORMAT_IEEE_FLOAT &&
		   Fmt->wBitsPerSample == 32u &&
		   (Adapter->Capabilities & KOSM_AUDIO_CAP_FMT_F32_LE) != 0u) {
		wireFmt = KOSM_AUDIO_FMT_F32_LE;
		frameBytes = 8u;
	} else {
		return STATUS_NOT_SUPPORTED;
	}

	KeAcquireSpinLock(&Stream->Lock, &irql);
	Stream->SampleRate = Fmt->nSamplesPerSec;
	Stream->Channels = Fmt->nChannels;
	Stream->WireFormat = wireFmt;
	Stream->FrameBytes = frameBytes;
	Stream->PeriodFrames = KOSM_AUDIO_DEFAULT_PERIOD_FRAMES;

	if (!Stream->IsCapture) {
		KosmWriteOnce32(&Adapter->Hdr->playback_rate, Stream->SampleRate);
		Adapter->Hdr->playback_channels = Stream->Channels;
		Adapter->Hdr->playback_format = wireFmt;
		KosmWriteOnce32(&Adapter->Hdr->playback_period_frames, Stream->PeriodFrames);
	} else {
		KosmWriteOnce32(&Adapter->Hdr->capture_rate, Stream->SampleRate);
		Adapter->Hdr->capture_channels = Stream->Channels;
		Adapter->Hdr->capture_format = wireFmt;
		KosmWriteOnce32(&Adapter->Hdr->capture_period_frames, Stream->PeriodFrames);
	}
	KosmMb();
	KeReleaseSpinLock(&Stream->Lock, irql);

	return STATUS_SUCCESS;
}

/*
 * A stream begins at the start of its buffer. Windows goes STOP, ACQUIRE, PAUSE,
 * RUN, so this is done on the way to STOP and with every new buffer, not at RUN,
 * which may also be the end of a pause.
 */
static VOID KosmAudioRewindLocked(PKOSM_AUDIO_STREAM Stream)
{
	Stream->PushedTotalFrames = 0ULL;
	Stream->CyclicCursorBytes = 0u;
	Stream->LastNotifiedSlot = 0ULL;
}

NTSTATUS KosmAudioSetStreamState(
	_In_ PKOSM_AUDIO_ADAPTER Adapter,
	_In_ PKOSM_AUDIO_STREAM Stream,
	_In_ KSSTATE NewState)
{
	KIRQL irql;

	if (!Adapter || !Stream || !Adapter->Hdr)
		return STATUS_INVALID_PARAMETER;
	if (InterlockedCompareExchange(&Adapter->Removing, 0, 0) != 0)
		return STATUS_DEVICE_REMOVED;

	KeAcquireSpinLock(&Stream->Lock, &irql);

	if (NewState == KSSTATE_RUN) {
		if (!Stream->IsCapture) {
			Stream->State = KSSTATE_RUN;
			KosmAudioPbStartHostLocked(Adapter);
			KosmAudioArmIdleTimerLocked(Adapter, KOSM_AUDIO_IDLE_POLL_MS);
		} else if (Adapter->HasCapture && Adapter->CapRing) {
			if (Stream->PushedTotalFrames == 0ULL) {
				uint64_t head = KosmLoadAcquire64(&Adapter->CapRing->head);
				KosmStoreRelease64(&Adapter->CapRing->tail, head);
			}
			Stream->State = KSSTATE_RUN;
			Stream->HostActive = TRUE;
			KosmStoreRelease32(&Adapter->CapRing->irq_state, KOSM_IRQ_ARMED);
			KosmStoreRelease32(&Adapter->Hdr->capture_active, 1u);
			KosmAudioRingDoorbell(Adapter, KOSM_AUDIO_QUEUE_CAPTURE, 1u);
		}
	} else {
		Stream->State = NewState;
		Stream->HostActive = FALSE;
		if (NewState == KSSTATE_STOP)
			KosmAudioRewindLocked(Stream);
		if (!Stream->IsCapture) {
			KosmStoreRelease32(&Adapter->Hdr->playback_active, 0u);
			KosmAudioRingDoorbell(Adapter, KOSM_AUDIO_QUEUE_PLAYBACK, 0u);
			if (Adapter->IdleTimerArmed) {
				KeCancelTimer(&Adapter->IdleTimer);
				Adapter->IdleTimerArmed = FALSE;
			}
		} else if (Adapter->HasCapture) {
			KosmStoreRelease32(&Adapter->Hdr->capture_active, 0u);
			KosmAudioRingDoorbell(Adapter, KOSM_AUDIO_QUEUE_CAPTURE, 0u);
		}
	}

	KeReleaseSpinLock(&Stream->Lock, irql);
	return STATUS_SUCCESS;
}

NTSTATUS KosmAudioGetStreamPosition(
	_In_ PKOSM_AUDIO_ADAPTER Adapter,
	_In_ PKOSM_AUDIO_STREAM Stream,
	_Out_ PKSAUDIO_POSITION Position)
{
	KIRQL irql;

	if (!Adapter || !Stream || !Position || Stream->BufferBytes == 0u)
		return STATUS_INVALID_PARAMETER;

	KeAcquireSpinLock(&Stream->Lock, &irql);
	if (!Stream->IsCapture) {
		if (Stream->State == KSSTATE_RUN)
			KosmAudioPbFeedLocked(Adapter);
		Position->PlayOffset = (ULONGLONG)Stream->CyclicCursorBytes;
		Position->WriteOffset = (ULONGLONG)Stream->CyclicCursorBytes;
	} else {
		if (Stream->State == KSSTATE_RUN)
			KosmAudioCapDrainLocked(Adapter);
		Position->PlayOffset = (ULONGLONG)Stream->CyclicCursorBytes;
		Position->WriteOffset = (ULONGLONG)Stream->CyclicCursorBytes;
	}
	KeReleaseSpinLock(&Stream->Lock, irql);

	return STATUS_SUCCESS;
}

/* ------------------------------------------------------------------------
 * MSI-X 24/25 DPCs & Host Epoch Reset Handler
 * ------------------------------------------------------------------------ */

static VOID NTAPI KosmAudioPbMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PKOSM_AUDIO_ADAPTER adapter = (PKOSM_AUDIO_ADAPTER)Context;
	PKEVENT notifyEv = NULL;
	KIRQL irql;

	UNREFERENCED_PARAMETER(Vector);

	KeAcquireSpinLock(&adapter->Playback.Lock, &irql);
	if (adapter->Playback.State == KSSTATE_RUN) {
		KosmAudioPbFeedLocked(adapter);
		KosmStoreRelease32(&adapter->PbRing->irq_state, KOSM_IRQ_ARMED);
		KosmMb();
		/* Dekker re-check: catch frames CoreAudio drained before irq_state was re-armed. */
		KosmAudioPbFeedLocked(adapter);

		notifyEv = KosmAudioPbNotifyLocked(&adapter->Playback);
		KosmAudioPbPaceTimerLocked(adapter);
	}
	KeReleaseSpinLock(&adapter->Playback.Lock, irql);

	if (notifyEv)
		KeSetEvent(notifyEv, IO_NO_INCREMENT, FALSE);
}

static VOID NTAPI KosmAudioCapMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PKOSM_AUDIO_ADAPTER adapter = (PKOSM_AUDIO_ADAPTER)Context;
	PKEVENT notifyEv = NULL;
	KIRQL irql;

	UNREFERENCED_PARAMETER(Vector);

	KeAcquireSpinLock(&adapter->Capture.Lock, &irql);
	if (adapter->Capture.State == KSSTATE_RUN) {
		KosmAudioCapDrainLocked(adapter);
		KosmStoreRelease32(&adapter->CapRing->irq_state, KOSM_IRQ_ARMED);
		KosmMb();
		/* Dekker re-check: catch frames produced before irq_state was re-armed. */
		KosmAudioCapDrainLocked(adapter);

		if (KosmAudioShouldNotifyLocked(&adapter->Capture,
						adapter->Capture.PushedTotalFrames)) {
			notifyEv = adapter->Capture.NotifyEvent;
		}
	}
	KeReleaseSpinLock(&adapter->Capture.Lock, irql);

	if (notifyEv)
		KeSetEvent(notifyEv, IO_NO_INCREMENT, FALSE);
}

static VOID NTAPI KosmAudioOnEpoch(_In_ PVOID Context, _In_ ULONG NewEpoch)
{
	PKOSM_AUDIO_ADAPTER adapter = (PKOSM_AUDIO_ADAPTER)Context;

	InterlockedExchange(&adapter->Epoch, (LONG)NewEpoch);
	if (InterlockedCompareExchange(&adapter->Removing, 0, 0) != 0)
		return;

	(void)KosmAudioSetStreamState(adapter, &adapter->Playback, KSSTATE_STOP);
	if (adapter->HasCapture)
		(void)KosmAudioSetStreamState(adapter, &adapter->Capture, KSSTATE_STOP);
}

VOID KosmAudioCleanupAdapter(_In_ PKOSM_AUDIO_ADAPTER Adapter)
{
	if (!Adapter)
		return;

	InterlockedExchange(&Adapter->Removing, 1);

	if (Adapter->IdleTimerArmed) {
		KeCancelTimer(&Adapter->IdleTimer);
		Adapter->IdleTimerArmed = FALSE;
	}

	if (Adapter->Hdr) {
		KosmStoreRelease32(&Adapter->Hdr->playback_active, 0u);
		KosmStoreRelease32(&Adapter->Hdr->capture_active, 0u);
	}
	if (Adapter->PbRing)
		KosmWriteOnce32(&Adapter->PbRing->irq_state, KOSM_IRQ_FIRED);
	if (Adapter->CapRing)
		KosmWriteOnce32(&Adapter->CapRing->irq_state, KOSM_IRQ_FIRED);
	KosmMb();

	KosmAudioRingDoorbell(Adapter, KOSM_AUDIO_QUEUE_PLAYBACK, 0u);
	if (Adapter->HasCapture)
		KosmAudioRingDoorbell(Adapter, KOSM_AUDIO_QUEUE_CAPTURE, 0u);

	if (Adapter->BusIfAcquired) {
		if (Adapter->EpochRegistered) {
			Adapter->BusIf.UnregisterEpochCallback(
				Adapter->BusIf.InterfaceHeader.Context,
				KOSM_BUS_SVC_AUDIO);
			Adapter->EpochRegistered = FALSE;
		}
		if (Adapter->CapMsixRegistered) {
			Adapter->BusIf.UnregisterMsixHandler(
				Adapter->BusIf.InterfaceHeader.Context,
				Adapter->CapMsix);
			Adapter->CapMsixRegistered = FALSE;
		}
		if (Adapter->PbMsixRegistered) {
			Adapter->BusIf.UnregisterMsixHandler(
				Adapter->BusIf.InterfaceHeader.Context,
				Adapter->PbMsix);
			Adapter->PbMsixRegistered = FALSE;
		}
		KeFlushQueuedDpcs();

		Adapter->BusIf.InterfaceHeader.InterfaceDereference(
			Adapter->BusIf.InterfaceHeader.Context);
		Adapter->BusIfAcquired = FALSE;
	}

	KosmAudioFreeWaveRtBuffer(&Adapter->Playback);
	KosmAudioFreeWaveRtBuffer(&Adapter->Capture);
	ExFreePoolWithTag(Adapter, KOSMBUS_POOL_TAG_AUDIO);
}

/* ------------------------------------------------------------------------
 * COM IMiniportWaveRTStreamNotification Implementation
 * ------------------------------------------------------------------------ */

static VOID KosmWaveStreamReleaseBuffer(PKOSM_WAVERT_STREAM Ws,
					PMDL AudioBufferMdl)
{
	PKOSM_AUDIO_STREAM stream = Ws->Stream;
	UCHAR *buf = NULL;
	PMDL mdl = NULL;
	BOOLEAN portAlloc = FALSE;
	KIRQL irql;

	KeAcquireSpinLock(&stream->Lock, &irql);
	buf = stream->CyclicBuf;
	mdl = stream->CyclicMdl;
	portAlloc = stream->PortAllocated;
	stream->CyclicBuf = NULL;
	stream->CyclicMdl = NULL;
	stream->BufferBytes = 0u;
	stream->PortAllocated = FALSE;
	KeReleaseSpinLock(&stream->Lock, irql);

	if (!mdl)
		mdl = AudioBufferMdl;

	if (portAlloc && Ws->PortStream) {
		if (buf && mdl) {
			Ws->PortStream->lpVtbl->UnmapAllocatedPages(
				(KOSM_COM_THIS)Ws->PortStream, buf, mdl);
		}
		if (mdl) {
			Ws->PortStream->lpVtbl->FreePagesFromMdl(
				(KOSM_COM_THIS)Ws->PortStream, mdl);
		}
	} else {
		if (mdl)
			IoFreeMdl(mdl);
		if (buf)
			MmFreeContiguousMemory(buf);
	}
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_QueryInterface(
	_In_ KOSM_COM_THIS This,
	_In_ REFIID InterfaceId,
	_COM_Outptr_ PVOID *Object)
{
	IMiniportWaveRTStreamNotification *iface =
		(IMiniportWaveRTStreamNotification *)This;

	if (!Object)
		return STATUS_INVALID_PARAMETER;

	if (IsEqualGUID(InterfaceId, &IID_IUnknown) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniportWaveRTStream) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniportWaveRTStreamNotification)) {
		iface->lpVtbl->AddRef(This);
		*Object = iface;
		return STATUS_SUCCESS;
	}

	*Object = NULL;
	return STATUS_INVALID_PARAMETER;
}

static ULONG STDMETHODCALLTYPE KosmWaveStream_AddRef(_In_ KOSM_COM_THIS This)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);

	return (ULONG)InterlockedIncrement(&ws->RefCount);
}

static ULONG STDMETHODCALLTYPE KosmWaveStream_Release(_In_ KOSM_COM_THIS This)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);
	LONG count = InterlockedDecrement(&ws->RefCount);

	if (count == 0) {
		KIRQL irql;

		if (ws->Adapter && ws->Stream) {
			(void)KosmAudioSetStreamState(ws->Adapter, ws->Stream, KSSTATE_STOP);
			KeAcquireSpinLock(&ws->Stream->Lock, &irql);
			ws->Stream->NotifyEvent = NULL;
			KeReleaseSpinLock(&ws->Stream->Lock, irql);
			KosmWaveStreamReleaseBuffer(ws, NULL);
		}
		if (ws->PortStream) {
			ws->PortStream->lpVtbl->Release((KOSM_COM_THIS)ws->PortStream);
			ws->PortStream = NULL;
		}
		if (ws->Adapter) {
			KosmAudioAdapterRelease(ws->Adapter);
			ws->Adapter = NULL;
		}
		ExFreePoolWithTag(ws, KOSMBUS_POOL_TAG_AUDIO);
	}
	return (ULONG)count;
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_SetFormat(
	_In_ KOSM_COM_THIS This,
	_In_ PKSDATAFORMAT DataFormat)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);
	WAVEFORMATEX fmt;
	NTSTATUS status;

	status = KosmAudioExtractWaveFormat(DataFormat, &fmt);
	if (!NT_SUCCESS(status))
		return status;
	return KosmAudioConfigureFormat(ws->Adapter, ws->Stream, &fmt);
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_SetState(
	_In_ KOSM_COM_THIS This,
	_In_ KSSTATE State)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);

	return KosmAudioSetStreamState(ws->Adapter, ws->Stream, State);
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_GetPosition(
	_In_ KOSM_COM_THIS This,
	_Out_ PKSAUDIO_POSITION Position)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);

	return KosmAudioGetStreamPosition(ws->Adapter, ws->Stream, Position);
}

static NTSTATUS KosmWaveStreamAllocateBufferImpl(
	_In_ KOSM_COM_THIS This,
	_In_ ULONG NotificationCount,
	_In_ ULONG RequestedSize,
	_Out_ PMDL *AudioBufferMdl,
	_Out_ ULONG *ActualSize,
	_Out_ ULONG *OffsetFromFirstPage,
	_Out_ MEMORY_CACHING_TYPE *CacheType)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);
	PKOSM_AUDIO_STREAM stream = ws->Stream;
	PHYSICAL_ADDRESS highest;
	ULONG frameBytes;
	ULONG minBytes;
	ULONG alignUnit;
	ULONG allocBytes;
	PMDL mdl = NULL;
	UCHAR *buf = NULL;
	KIRQL irql;

	if (!AudioBufferMdl || !ActualSize || !OffsetFromFirstPage || !CacheType)
		return STATUS_INVALID_PARAMETER;

	KosmWaveStreamReleaseBuffer(ws, NULL);

	frameBytes = (stream->FrameBytes > 0u) ? stream->FrameBytes : 4u;
	minBytes = KOSM_AUDIO_TARGET_INFLIGHT_FRAMES * 2u * frameBytes;
	allocBytes = (RequestedSize >= PAGE_SIZE && RequestedSize <= (128u * 1024u))
			     ? RequestedSize : KOSM_AUDIO_WAVERT_BUF_BYTES;
	if (allocBytes < minBytes)
		allocBytes = minBytes;
	alignUnit = (NotificationCount == 3u) ? (3u * PAGE_SIZE) : PAGE_SIZE;
	allocBytes = KosmAlignUp32(allocBytes, alignUnit);

	if (ws->PortStream) {
		highest.QuadPart = (LONGLONG)0xFFFFFFFFFFFFFFFFULL;
		mdl = ws->PortStream->lpVtbl->AllocatePagesForMdl(
			(KOSM_COM_THIS)ws->PortStream, highest, allocBytes);
		if (!mdl)
			return STATUS_INSUFFICIENT_RESOURCES;

		buf = (UCHAR *)ws->PortStream->lpVtbl->MapAllocatedPages(
			(KOSM_COM_THIS)ws->PortStream, mdl, MmCached);
		if (!buf) {
			ws->PortStream->lpVtbl->FreePagesFromMdl(
				(KOSM_COM_THIS)ws->PortStream, mdl);
			return STATUS_INSUFFICIENT_RESOURCES;
		}
		RtlZeroMemory(buf, allocBytes);

		KeAcquireSpinLock(&stream->Lock, &irql);
		stream->CyclicBuf = buf;
		stream->CyclicMdl = mdl;
		stream->BufferBytes = allocBytes;
		stream->NotificationCount = NotificationCount;
		KosmAudioRewindLocked(stream);
		stream->PortAllocated = TRUE;
		KeReleaseSpinLock(&stream->Lock, irql);
	} else {
		NTSTATUS status = KosmAudioAllocateWaveRtBuffer(stream, allocBytes, &mdl);

		if (!NT_SUCCESS(status))
			return status;
		KeAcquireSpinLock(&stream->Lock, &irql);
		stream->NotificationCount = NotificationCount;
		KosmAudioRewindLocked(stream);
		KeReleaseSpinLock(&stream->Lock, irql);
	}

	*AudioBufferMdl = mdl;
	*ActualSize = allocBytes;
	*OffsetFromFirstPage = 0u;
	*CacheType = MmCached;
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_AllocateAudioBuffer(
	_In_ KOSM_COM_THIS This,
	_In_ ULONG RequestedSize,
	_Out_ PMDL *AudioBufferMdl,
	_Out_ ULONG *ActualSize,
	_Out_ ULONG *OffsetFromFirstPage,
	_Out_ MEMORY_CACHING_TYPE *CacheType)
{
	return KosmWaveStreamAllocateBufferImpl(
		This, 0u, RequestedSize, AudioBufferMdl, ActualSize,
		OffsetFromFirstPage, CacheType);
}

static VOID STDMETHODCALLTYPE KosmWaveStream_FreeAudioBuffer(
	_In_ KOSM_COM_THIS This,
	_In_opt_ PMDL AudioBufferMdl,
	_In_ ULONG BufferSize)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);

	UNREFERENCED_PARAMETER(BufferSize);
	KosmWaveStreamReleaseBuffer(ws, AudioBufferMdl);
}

static VOID STDMETHODCALLTYPE KosmWaveStream_GetHWLatency(
	_In_ KOSM_COM_THIS This,
	_Out_ KSRTAUDIO_HWLATENCY *HwLatency)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);

	if (HwLatency) {
		/* No frame from the position on is read; the ring holds the delay (100 ns). */
		HwLatency->FifoSize = 0u;
		HwLatency->ChipsetDelay = 0u;
		HwLatency->CodecDelay = (ws->Stream && !ws->Stream->IsCapture)
						? (KOSM_AUDIO_TARGET_INFLIGHT_FRAMES * 10000u /
						   (KOSM_AUDIO_DEFAULT_RATE / 1000u))
						: 0u;
	}
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_GetPositionRegister(
	_In_ KOSM_COM_THIS This,
	_Out_ KSRTAUDIO_HWREGISTER *Register)
{
	UNREFERENCED_PARAMETER(This);
	UNREFERENCED_PARAMETER(Register);

	return STATUS_NOT_SUPPORTED;
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_GetClockRegister(
	_In_ KOSM_COM_THIS This,
	_Out_ KSRTAUDIO_HWREGISTER *Register)
{
	UNREFERENCED_PARAMETER(This);
	UNREFERENCED_PARAMETER(Register);

	return STATUS_NOT_SUPPORTED;
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_AllocateBufferWithNotification(
	_In_ KOSM_COM_THIS This,
	_In_ ULONG NotificationCount,
	_In_ ULONG RequestedSize,
	_Out_ PMDL *AudioBufferMdl,
	_Out_ ULONG *ActualSize,
	_Out_ ULONG *OffsetFromFirstPage,
	_Out_ MEMORY_CACHING_TYPE *CacheType)
{
	if (NotificationCount == 0u || NotificationCount > 4u)
		return STATUS_INVALID_PARAMETER;

	return KosmWaveStreamAllocateBufferImpl(
		This, NotificationCount, RequestedSize, AudioBufferMdl, ActualSize,
		OffsetFromFirstPage, CacheType);
}

static VOID STDMETHODCALLTYPE KosmWaveStream_FreeBufferWithNotification(
	_In_ KOSM_COM_THIS This,
	_In_ PMDL AudioBufferMdl,
	_In_ ULONG BufferSize)
{
	KosmWaveStream_FreeAudioBuffer(This, AudioBufferMdl, BufferSize);
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_RegisterNotificationEvent(
	_In_ KOSM_COM_THIS This,
	_In_ PKEVENT NotificationEvent)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);
	KIRQL irql;

	if (!NotificationEvent)
		return STATUS_INVALID_PARAMETER;

	KeAcquireSpinLock(&ws->Stream->Lock, &irql);
	ws->Stream->NotifyEvent = NotificationEvent;
	KeReleaseSpinLock(&ws->Stream->Lock, irql);
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE KosmWaveStream_UnregisterNotificationEvent(
	_In_ KOSM_COM_THIS This,
	_In_ PKEVENT NotificationEvent)
{
	PKOSM_WAVERT_STREAM ws = CONTAINING_RECORD(This, KOSM_WAVERT_STREAM, Iface);
	KIRQL irql;

	KeAcquireSpinLock(&ws->Stream->Lock, &irql);
	if (ws->Stream->NotifyEvent == NotificationEvent)
		ws->Stream->NotifyEvent = NULL;
	KeReleaseSpinLock(&ws->Stream->Lock, irql);
	return STATUS_SUCCESS;
}

static IMiniportWaveRTStreamNotificationVtbl KosmWaveStreamVtbl = {
	KosmWaveStream_QueryInterface,
	KosmWaveStream_AddRef,
	KosmWaveStream_Release,
	KosmWaveStream_SetFormat,
	KosmWaveStream_SetState,
	KosmWaveStream_GetPosition,
	KosmWaveStream_AllocateAudioBuffer,
	KosmWaveStream_FreeAudioBuffer,
	KosmWaveStream_GetHWLatency,
	KosmWaveStream_GetPositionRegister,
	KosmWaveStream_GetClockRegister,
	KosmWaveStream_AllocateBufferWithNotification,
	KosmWaveStream_FreeBufferWithNotification,
	KosmWaveStream_RegisterNotificationEvent,
	KosmWaveStream_UnregisterNotificationEvent,
};
