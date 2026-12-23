/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Minimal Windows Driver Kit (WDK) kernel header stub for host C11
 * syntax-checking (-std=c11 -Wall -Wextra -Werror) of windows-kosm-bus.
 */

#ifndef KOSMBUS_WDK_STUB_NTDDK_H
#define KOSMBUS_WDK_STUB_NTDDK_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>

/* SAL / calling convention qualifiers */
#ifndef _In_
#define _In_
#endif
#ifndef _In_opt_
#define _In_opt_
#endif
#ifndef _Out_
#define _Out_
#endif
#ifndef _Out_opt_
#define _Out_opt_
#endif
#ifndef _Inout_
#define _Inout_
#endif
#ifndef _Inout_opt_
#define _Inout_opt_
#endif
#ifndef _IRQL_requires_max_
#define _IRQL_requires_max_(x)
#endif
#ifndef _IRQL_requires_same_
#define _IRQL_requires_same_
#endif
#ifndef _COM_Outptr_
#define _COM_Outptr_
#endif
#ifndef _Out_writes_bytes_to_opt_
#define _Out_writes_bytes_to_opt_(size, count)
#endif
#ifndef STDMETHODCALLTYPE
#define STDMETHODCALLTYPE
#endif
#ifndef NTAPI
#define NTAPI
#endif
#ifndef WINAPI
#define WINAPI
#endif
#ifndef FORCEINLINE
#define FORCEINLINE static inline
#endif
#ifndef DECLSPEC_ALIGN
#define DECLSPEC_ALIGN(x)
#endif
#ifndef UNREFERENCED_PARAMETER
#define UNREFERENCED_PARAMETER(P) ((void)(P))
#endif
#ifndef PAGED_CODE
#define PAGED_CODE() ((void)0)
#endif
#ifndef RTL_CONSTANT_STRING
#define RTL_CONSTANT_STRING(s) { sizeof(s) - sizeof((s)[0]), sizeof(s), (PWCH)(s) }
#endif
#ifndef ARRAYSIZE
#define ARRAYSIZE(a) (sizeof(a) / sizeof((a)[0]))
#endif
#ifndef CONTAINING_RECORD
#define CONTAINING_RECORD(address, type, field) \
	((type *)((UCHAR *)(address) - offsetof(type, field)))
#endif

/* Fundamental fixed-width Windows kernel types (LLP64-compatible widths) */
typedef void VOID, *PVOID;
typedef const void *PCVOID;
typedef uint8_t BOOLEAN, *PBOOLEAN;
typedef uint8_t UCHAR, *PUCHAR;
typedef int8_t SCHAR, *PSCHAR;
typedef char CHAR, *PCHAR;
typedef const char *PCSTR;
typedef uint16_t USHORT, *PUSHORT;
typedef int16_t SHORT, *PSHORT;
typedef wchar_t WCHAR, *PWCHAR, *PWCH, *PWSTR;
typedef const wchar_t *PCWSTR, *PCWCH;
typedef int32_t LONG, *PLONG;
typedef uint32_t ULONG, *PULONG;
typedef int32_t INT, *PINT;
typedef uint32_t UINT, *PUINT;
typedef int64_t LONGLONG, LONG64, *PLONGLONG, *PLONG64;
typedef uint64_t ULONGLONG, ULONG64, *PULONGLONG, *PULONG64;
typedef size_t SIZE_T, *PSIZE_T;
typedef uintptr_t ULONG_PTR, *PULONG_PTR;
typedef intptr_t LONG_PTR, *PLONG_PTR;
typedef int32_t NTSTATUS, *PNTSTATUS;
typedef UCHAR KIRQL, *PKIRQL;
typedef ULONG_PTR KSPIN_LOCK, *PKSPIN_LOCK;
typedef ULONG_PTR KAFFINITY;
typedef ULONG ACCESS_MASK;
typedef ULONG DEVICE_TYPE;
typedef PVOID HANDLE;
typedef ULONG BOOL;

#ifndef TRUE
#define TRUE  ((BOOLEAN)1)
#endif
#ifndef FALSE
#define FALSE ((BOOLEAN)0)
#endif

#define PASSIVE_LEVEL  0
#define APC_LEVEL      1
#define DISPATCH_LEVEL 2

/* NTSTATUS macros & standard status codes */
#define NT_SUCCESS(Status) (((NTSTATUS)(Status)) >= 0)

#define STATUS_SUCCESS                  ((NTSTATUS)0x00000000L)
#define STATUS_PENDING                  ((NTSTATUS)0x00000103L)
#define STATUS_BUFFER_OVERFLOW          ((NTSTATUS)0x80000005L)
#define STATUS_NO_MORE_ENTRIES          ((NTSTATUS)0x8000001AL)
#define STATUS_UNSUCCESSFUL             ((NTSTATUS)0xC0000001L)
#define STATUS_NOT_IMPLEMENTED          ((NTSTATUS)0xC0000002L)
#define STATUS_INVALID_PARAMETER        ((NTSTATUS)0xC000000DL)
#define STATUS_NO_SUCH_DEVICE           ((NTSTATUS)0xC000000EL)
#define STATUS_INVALID_DEVICE_REQUEST   ((NTSTATUS)0xC0000010L)
#define STATUS_END_OF_FILE              ((NTSTATUS)0xC0000011L)
#define STATUS_BUFFER_TOO_SMALL         ((NTSTATUS)0xC0000023L)
#define STATUS_INSUFFICIENT_RESOURCES   ((NTSTATUS)0xC000009AL)
#define STATUS_DEVICE_BUSY              ((NTSTATUS)0x80000011L)
#define STATUS_DEVICE_NOT_READY         ((NTSTATUS)0xC00000A3L)
#define STATUS_DEVICE_DATA_ERROR        ((NTSTATUS)0xC000009CL)
#define STATUS_DEVICE_REMOVED           ((NTSTATUS)0xC00002B6L)
#define STATUS_NOT_SUPPORTED            ((NTSTATUS)0xC00000BBL)
#define STATUS_CANCELLED                ((NTSTATUS)0xC0000120L)
#define STATUS_PIPE_BROKEN              ((NTSTATUS)0xC000014BL)
#define STATUS_PIPE_DISCONNECTED        ((NTSTATUS)0xC00000B0L)
#define STATUS_OBJECT_NAME_NOT_FOUND    ((NTSTATUS)0xC0000034L)
#define STATUS_OBJECT_NAME_COLLISION    ((NTSTATUS)0xC0000035L)
#define STATUS_IO_DEVICE_ERROR          ((NTSTATUS)0xC0000185L)
#define STATUS_REVISION_MISMATCH        ((NTSTATUS)0xC0000059L)
#define STATUS_NO_MATCH                 ((NTSTATUS)0xC0000272L)
#define STATUS_MORE_PROCESSING_REQUIRED ((NTSTATUS)0xC0000016L)
#define STATUS_TOO_MANY_OPENED_FILES    ((NTSTATUS)0xC000011FL)

/* Device types and IOCTL builder */
#define FILE_DEVICE_UNKNOWN             0x00000022u
#define FILE_DEVICE_BUS_EXTENDER        0x0000002Au
#define FILE_DEVICE_NETWORK             0x00000012u
#define FILE_DEVICE_SOUND               0x0000001Du
#define METHOD_BUFFERED                 0u
#define METHOD_NEITHER                  3u
#define FILE_ANY_ACCESS                 0u
#define FILE_READ_ACCESS                1u
#define FILE_WRITE_ACCESS               2u

#define CTL_CODE(DeviceType, Function, Method, Access) \
	(((ULONG)(DeviceType) << 16) | ((ULONG)(Access) << 14) | \
	 ((ULONG)(Function) << 2) | (ULONG)(Method))

/* Memory protection flags for MmMapIoSpaceEx */
#define PAGE_READWRITE                  0x04u
#define PAGE_NOCACHE                    0x200u
#define PAGE_SIZE                       4096u

/* Pool flags for ExAllocatePool2 */
#define POOL_FLAG_NON_PAGED             0x0000000000000040ULL
#define POOL_FLAG_PAGED                 0x0000000000000100ULL

typedef union _LARGE_INTEGER {
	struct {
		ULONG LowPart;
		LONG  HighPart;
	} u;
	LONGLONG QuadPart;
} LARGE_INTEGER, *PLARGE_INTEGER;

typedef LARGE_INTEGER PHYSICAL_ADDRESS, *PPHYSICAL_ADDRESS;

typedef struct _UNICODE_STRING {
	USHORT Length;
	USHORT MaximumLength;
	PWCH   Buffer;
} UNICODE_STRING, *PUNICODE_STRING;
typedef const UNICODE_STRING *PCUNICODE_STRING;

typedef struct _LIST_ENTRY {
	struct _LIST_ENTRY *Flink;
	struct _LIST_ENTRY *Blink;
} LIST_ENTRY, *PLIST_ENTRY;

typedef struct _GUID {
	ULONG  Data1;
	USHORT Data2;
	USHORT Data3;
	UCHAR  Data4[8];
} GUID, *PGUID;
typedef const GUID *LPCGUID, *PCGUID, *REFIID, *REFCLSID;

#ifndef DEFINE_GUID
#ifdef INITGUID
#define DEFINE_GUID(name, l, w1, w2, b1, b2, b3, b4, b5, b6, b7, b8) \
	const GUID name = { (l), (w1), (w2), { (b1), (b2), (b3), (b4), (b5), (b6), (b7), (b8) } }
#else
#define DEFINE_GUID(name, l, w1, w2, b1, b2, b3, b4, b5, b6, b7, b8) \
	extern const GUID name
#endif
#endif

static inline int IsEqualGUID(PCGUID a, PCGUID b)
{
	return memcmp(a, b, sizeof(GUID)) == 0;
}

/* Kernel synchronization and timer objects */
typedef enum _EVENT_TYPE {
	NotificationEvent = 0,
	SynchronizationEvent = 1
} EVENT_TYPE;

typedef struct _KEVENT {
	LONG SignalState;
} KEVENT, *PKEVENT;

struct _KDPC;
typedef VOID (NTAPI *PKDEFERRED_ROUTINE)(
	_In_ struct _KDPC *Dpc,
	_In_opt_ PVOID DeferredContext,
	_In_opt_ PVOID SystemArgument1,
	_In_opt_ PVOID SystemArgument2);

typedef struct _KDPC {
	PKDEFERRED_ROUTINE DeferredRoutine;
	PVOID DeferredContext;
} KDPC, *PKDPC;

typedef struct _KTIMER {
	LONGLONG DueTime;
	PKDPC Dpc;
} KTIMER, *PKTIMER;

typedef struct _MDL {
	struct _MDL *Next;
	USHORT Size;
	USHORT MdlFlags;
	PVOID MappedSystemVa;
	PVOID StartVa;
	ULONG ByteCount;
	ULONG ByteOffset;
} MDL, *PMDL;

typedef enum _MEMORY_CACHING_TYPE {
	MmNonCached = 0,
	MmCached = 1,
	MmWriteCombined = 2
} MEMORY_CACHING_TYPE;

/* Standard WDM interface header */
typedef VOID (NTAPI *PINTERFACE_REFERENCE)(PVOID Context);
typedef VOID (NTAPI *PINTERFACE_DEREFERENCE)(PVOID Context);

typedef struct _INTERFACE {
	USHORT Size;
	USHORT Version;
	PVOID Context;
	PINTERFACE_REFERENCE InterfaceReference;
	PINTERFACE_DEREFERENCE InterfaceDereference;
} INTERFACE, *PINTERFACE;

/* PnP / Power enums and CM resource descriptors */
typedef enum _DEVICE_POWER_STATE {
	PowerDeviceUnspecified = 0,
	PowerDeviceD0,
	PowerDeviceD1,
	PowerDeviceD2,
	PowerDeviceD3,
	PowerDeviceMaximum
} DEVICE_POWER_STATE;

#define CmResourceTypeNull              0
#define CmResourceTypePort              1
#define CmResourceTypeInterrupt         2
#define CmResourceTypeMemory            3
#define CmResourceTypeDma               4
#define CmResourceTypeMemoryLarge       7

#define CM_RESOURCE_MEMORY_PREFETCHABLE         0x0008
#define CM_RESOURCE_MEMORY_LARGE_40             0x0200
#define CM_RESOURCE_MEMORY_LARGE_48             0x0400
#define CM_RESOURCE_MEMORY_LARGE_64             0x0800
#define CM_RESOURCE_INTERRUPT_MESSAGE           0x0002

typedef struct _CM_PARTIAL_RESOURCE_DESCRIPTOR {
	UCHAR  Type;
	UCHAR  ShareDisposition;
	USHORT Flags;
	union {
		struct {
			PHYSICAL_ADDRESS Start;
			ULONG Length;
		} Memory;
		struct {
			PHYSICAL_ADDRESS Start;
			ULONG Length40;
		} Memory40;
		struct {
			PHYSICAL_ADDRESS Start;
			ULONG Length48;
		} Memory48;
		struct {
			PHYSICAL_ADDRESS Start;
			ULONG Length64;
		} Memory64;
		struct {
			ULONG Level;
			ULONG Vector;
			KAFFINITY Affinity;
		} Interrupt;
		struct {
			struct {
				USHORT Reserved;
				USHORT MessageCount;
				ULONG  Vector;
				KAFFINITY Affinity;
			} Raw;
			struct {
				ULONG Level;
				ULONG Vector;
				KAFFINITY Affinity;
			} Translated;
		} MessageInterrupt;
	} u;
} CM_PARTIAL_RESOURCE_DESCRIPTOR, *PCM_PARTIAL_RESOURCE_DESCRIPTOR;

typedef struct _CM_RESOURCE_LIST {
	ULONG Count;
	CM_PARTIAL_RESOURCE_DESCRIPTOR List[1];
} CM_RESOURCE_LIST, *PCM_RESOURCE_LIST;

/* Driver/Device/IRP objects for WDM/PortCls */
typedef struct _DRIVER_OBJECT DRIVER_OBJECT, *PDRIVER_OBJECT;
typedef struct _DEVICE_OBJECT DEVICE_OBJECT, *PDEVICE_OBJECT;
typedef struct _IRP IRP, *PIRP;

typedef struct _IO_STATUS_BLOCK {
	union {
		NTSTATUS Status;
		PVOID Pointer;
	};
	ULONG_PTR Information;
} IO_STATUS_BLOCK, *PIO_STATUS_BLOCK;

typedef struct _IO_STACK_LOCATION {
	UCHAR MajorFunction;
	UCHAR MinorFunction;
	UCHAR Flags;
	UCHAR Control;
	union {
		struct {
			PCGUID InterfaceType;
			USHORT Size;
			USHORT Version;
			PINTERFACE Interface;
			PVOID InterfaceSpecificData;
		} QueryInterface;
	} Parameters;
} IO_STACK_LOCATION, *PIO_STACK_LOCATION;

struct _IRP {
	IO_STATUS_BLOCK IoStatus;
	IO_STACK_LOCATION CurrentStack;
};

struct _DEVICE_OBJECT {
	PDRIVER_OBJECT DriverObject;
	PVOID DeviceExtension;
	ULONG Flags;
	SCHAR StackSize;
};

typedef NTSTATUS (NTAPI *PIO_COMPLETION_ROUTINE)(
	PDEVICE_OBJECT DeviceObject,
	PIRP Irp,
	PVOID Context);

typedef enum _INTERFACE_TYPE {
	InterfaceTypeUndefined = -1,
	Internal = 0,
	PCIBus = 5,
	PNPBus = 15
} INTERFACE_TYPE;

#define DEVICE_DESCRIPTION_VERSION 0

typedef struct _DEVICE_DESCRIPTION {
	ULONG Version;
	BOOLEAN Master;
	BOOLEAN ScatterGather;
	BOOLEAN DemandMode;
	BOOLEAN AutoInitialize;
	BOOLEAN Dma32BitAddresses;
	BOOLEAN IgnoreCount;
	BOOLEAN Reserved1;
	BOOLEAN Dma64BitAddresses;
	ULONG BusNumber;
	ULONG DmaChannel;
	INTERFACE_TYPE InterfaceType;
	ULONG DmaWidth;
	ULONG DmaSpeed;
	ULONG MaximumLength;
	ULONG DmaPort;
} DEVICE_DESCRIPTION, *PDEVICE_DESCRIPTION;

typedef NTSTATUS (NTAPI *PDRIVER_DISPATCH)(PDEVICE_OBJECT, PIRP);
typedef VOID (NTAPI *PDRIVER_UNLOAD)(PDRIVER_OBJECT);

struct _DRIVER_OBJECT {
	PDRIVER_UNLOAD DriverUnload;
	PDRIVER_DISPATCH MajorFunction[28];
};

#define IRP_MJ_PNP                  0x1B
#define IRP_MN_QUERY_INTERFACE      0x08
#define IO_NO_INCREMENT             0

typedef enum _KWAIT_REASON {
	Executive = 0
} KWAIT_REASON;

typedef enum _MODE {
	KernelMode = 0,
	UserMode = 1
} MODE;

/* MMIO register accessors */
static inline ULONG READ_REGISTER_ULONG(volatile ULONG *Register)
{
	return *Register;
}

static inline VOID WRITE_REGISTER_ULONG(volatile ULONG *Register, ULONG Value)
{
	*Register = Value;
}

static inline ULONG64 READ_REGISTER_ULONG64(volatile ULONG64 *Register)
{
	return *Register;
}

static inline VOID WRITE_REGISTER_ULONG64(volatile ULONG64 *Register, ULONG64 Value)
{
	*Register = Value;
}

/* Memory barriers & Interlocked primitives */
static inline VOID KeMemoryBarrier(VOID)
{
	__sync_synchronize();
}

static inline LONG InterlockedExchange(volatile LONG *Target, LONG Value)
{
	return __sync_lock_test_and_set(Target, Value);
}

static inline LONG InterlockedCompareExchange(volatile LONG *Destination,
					      LONG Exchange, LONG Comperand)
{
	return __sync_val_compare_and_swap(Destination, Comperand, Exchange);
}

static inline LONG InterlockedIncrement(volatile LONG *Addend)
{
	return __sync_add_and_fetch(Addend, 1);
}

static inline LONG InterlockedDecrement(volatile LONG *Addend)
{
	return __sync_sub_and_fetch(Addend, 1);
}

static inline LONG InterlockedOr(volatile LONG *Destination, LONG Value)
{
	return __sync_fetch_and_or(Destination, Value);
}

static inline LONG64 InterlockedIncrement64(volatile LONG64 *Addend)
{
	return __sync_add_and_fetch(Addend, 1);
}

static inline LONG64 InterlockedAdd64(volatile LONG64 *Addend, LONG64 Value)
{
	return __sync_add_and_fetch(Addend, Value);
}

/* Kernel API declarations */
extern PVOID NTAPI MmMapIoSpaceEx(PHYSICAL_ADDRESS PhysicalAddress,
				  SIZE_T NumberOfBytes, ULONG Protect);
extern VOID NTAPI MmUnmapIoSpace(PVOID BaseAddress, SIZE_T NumberOfBytes);
extern PVOID NTAPI MmAllocateContiguousMemory(SIZE_T NumberOfBytes,
					      PHYSICAL_ADDRESS HighestAcceptableAddress);
extern VOID NTAPI MmFreeContiguousMemory(PVOID BaseAddress);
extern PMDL NTAPI IoAllocateMdl(PVOID VirtualAddress, ULONG Length,
				BOOLEAN SecondaryBuffer, BOOLEAN ChargeQuota,
				PIRP Irp);
extern VOID NTAPI MmBuildMdlForNonPagedPool(PMDL MemoryDescriptorList);
extern VOID NTAPI IoFreeMdl(PMDL Mdl);
extern PVOID NTAPI ExAllocatePool2(ULONG64 Flags, SIZE_T NumberOfBytes, ULONG Tag);
extern VOID NTAPI ExFreePoolWithTag(PVOID P, ULONG Tag);
extern VOID NTAPI KeInitializeSpinLock(PKSPIN_LOCK SpinLock);
extern VOID NTAPI KeAcquireSpinLock(PKSPIN_LOCK SpinLock, PKIRQL OldIrql);
extern VOID NTAPI KeReleaseSpinLock(PKSPIN_LOCK SpinLock, KIRQL NewIrql);
extern VOID NTAPI KeInitializeEvent(PKEVENT Event, EVENT_TYPE Type, BOOLEAN State);
extern LONG NTAPI KeSetEvent(PKEVENT Event, LONG Increment, BOOLEAN Wait);
extern VOID NTAPI KeClearEvent(PKEVENT Event);
extern NTSTATUS NTAPI KeWaitForSingleObject(PVOID Object, KWAIT_REASON WaitReason,
					    MODE WaitMode, BOOLEAN Alertable,
					    PLARGE_INTEGER Timeout);
extern VOID NTAPI KeInitializeDpc(PKDPC Dpc, PKDEFERRED_ROUTINE DeferredRoutine,
				  PVOID DeferredContext);
extern VOID NTAPI KeInitializeTimer(PKTIMER Timer);
extern BOOLEAN NTAPI KeSetTimer(PKTIMER Timer, LARGE_INTEGER DueTime, PKDPC Dpc);
extern BOOLEAN NTAPI KeSetTimerEx(PKTIMER Timer, LARGE_INTEGER DueTime,
				  LONG Period, PKDPC Dpc);
extern BOOLEAN NTAPI KeCancelTimer(PKTIMER Timer);
extern VOID NTAPI KeFlushQueuedDpcs(VOID);
extern ULONGLONG NTAPI KeQueryInterruptTime(VOID);
extern LARGE_INTEGER NTAPI KeQueryPerformanceCounter(_Out_opt_ PLARGE_INTEGER PerformanceFrequency);
extern PDEVICE_OBJECT NTAPI IoGetAttachedDeviceReference(PDEVICE_OBJECT DeviceObject);
extern VOID NTAPI ObDereferenceObject(PVOID Object);
extern PIRP NTAPI IoAllocateIrp(SCHAR StackSize, BOOLEAN ChargeQuota);
extern VOID NTAPI IoFreeIrp(PIRP Irp);
extern VOID NTAPI IoSetCompletionRoutine(PIRP Irp,
					 PIO_COMPLETION_ROUTINE CompletionRoutine,
					 PVOID Context,
					 BOOLEAN InvokeOnSuccess,
					 BOOLEAN InvokeOnError,
					 BOOLEAN InvokeOnCancel);
extern PIRP NTAPI IoBuildSynchronousFsdRequest(ULONG MajorFunction,
					       PDEVICE_OBJECT DeviceObject,
					       PVOID Buffer, ULONG Length,
					       PLARGE_INTEGER StartingOffset,
					       PKEVENT Event,
					       PIO_STATUS_BLOCK IoStatusBlock);
extern PIO_STACK_LOCATION NTAPI IoGetNextIrpStackLocation(PIRP Irp);
extern NTSTATUS NTAPI IoCallDriver(PDEVICE_OBJECT DeviceObject, PIRP Irp);
extern NTSTATUS NTAPI IoCreateSymbolicLink(PUNICODE_STRING SymbolicLinkName,
					   PUNICODE_STRING DeviceName);
extern NTSTATUS NTAPI IoDeleteSymbolicLink(PUNICODE_STRING SymbolicLinkName);
extern VOID NTAPI RtlInitUnicodeString(PUNICODE_STRING DestinationString,
				       PCWSTR SourceString);
extern ULONG DbgPrint(PCSTR Format, ...);

static inline ULONG64 RtlCmDecodeMemIoResource(
	const CM_PARTIAL_RESOURCE_DESCRIPTOR *Descriptor,
	PULONG64 Start)
{
	if (Start)
		*Start = (ULONG64)Descriptor->u.Memory.Start.QuadPart;
	if (Descriptor->Type == CmResourceTypeMemory)
		return (ULONG64)Descriptor->u.Memory.Length;
	if (Descriptor->Type == CmResourceTypeMemoryLarge) {
		if (Descriptor->Flags & CM_RESOURCE_MEMORY_LARGE_40)
			return (ULONG64)Descriptor->u.Memory40.Length40 << 8;
		if (Descriptor->Flags & CM_RESOURCE_MEMORY_LARGE_48)
			return (ULONG64)Descriptor->u.Memory48.Length48 << 16;
		if (Descriptor->Flags & CM_RESOURCE_MEMORY_LARGE_64)
			return (ULONG64)Descriptor->u.Memory64.Length64 << 32;
	}
	return 0;
}

static inline VOID RtlCopyMemory(PVOID Dst, PCVOID Src, SIZE_T Len)
{
	if (Len > 0)
		memcpy(Dst, Src, Len);
}

static inline VOID RtlZeroMemory(PVOID Dst, SIZE_T Len)
{
	if (Len > 0)
		memset(Dst, 0, Len);
}

static inline VOID RtlFillMemory(PVOID Dst, SIZE_T Len, UCHAR Fill)
{
	if (Len > 0)
		memset(Dst, Fill, Len);
}

static inline VOID InitializeListHead(PLIST_ENTRY Head)
{
	Head->Flink = Head;
	Head->Blink = Head;
}

#endif /* KOSMBUS_WDK_STUB_NTDDK_H */
