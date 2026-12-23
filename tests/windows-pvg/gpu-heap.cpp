// SPDX-License-Identifier: MIT
// Run with tests/windows-pvg/check-driver-sources.sh.
// A Direct3D 12 command allocator's GPU heap: growth, running out of memory
// in the middle of a list, and what a reset gives back.
#ifdef NDEBUG
#error Enable assertions for this test
#endif
#include <cassert>
#include <cstdio>
#include <cstring>
#include "d3d12_gpu_heap.hpp"

// Memory the GPU reads. A freed block is unmapped, so the sanitizers and
// the count of live blocks see one that goes too early or never.
struct Memory {
	std::unique_ptr<uint8_t[]> bytes;
	size_t length;
	explicit Memory(size_t n) : bytes(new uint8_t[n]), length(n) {}
};
struct Block {
	std::shared_ptr<Memory> memory;
	explicit operator bool() const { return memory != nullptr; }
};

struct Allocator : dxmt::GrowingGPUHeap<Block, Allocator> {
	unsigned made = 0, allowed = ~0u;
	std::vector<std::weak_ptr<Memory>> all;

	bool NewGPUHeapBlock(uint64_t size, Block &buffer, void *&mapped, uint64_t &address)
	{
		if (made >= allowed)
			return false;
		buffer.memory = std::make_shared<Memory>(size);
		mapped = buffer.memory->bytes.get();
		address = 0x100000000ull * ++made;
		all.push_back(buffer.memory);
		return true;
	}
	unsigned live() const
	{
		unsigned n = 0;
		for (auto &b : all)
			n += !b.expired();
		return n;
	}
};

// A command as recorded: the block and offset the GPU will read.
struct Command {
	std::weak_ptr<Memory> block;
	size_t offset, length;
	uint8_t value;
};

static Command record(Allocator &a, size_t length, uint8_t value)
{
	auto [ptr, offset] = a.AllocateGPUHeap(length, 64);
	memset(ptr, value, length);
	assert(offset % 64 == 0);
	return { a.gpu_heap_buffer_.memory, offset, length, value };
}

static void intact(const std::vector<Command> &list)
{
	for (auto &c : list) {
		auto block = c.block.lock();
		assert(block && c.offset + c.length <= block->length);
		for (size_t i = 0; i < c.length; i++)
			assert(block->bytes[c.offset + i] == c.value);
	}
}

static std::vector<Command> record_list(Allocator &a, unsigned count, size_t length, uint8_t value)
{
	std::vector<Command> list;
	for (unsigned i = 0; i < count; i++)
		list.push_back(record(a, length, (uint8_t)(value + i % 16)));
	return list;
}

int main()
{
	constexpr size_t MB = 1 << 20;
	{	// Growth: nothing recorded is written over, a request larger
		// than a block gets one of its size.
		Allocator a;
		assert(a.ResetGPUHeap());
		a.BeginGPUHeapRecording();
		auto list = record_list(a, 9, MB, 1);
		assert(a.made == 3 && a.live() == 3);
		list.push_back(record(a, 20 * MB, 99));
		assert(a.gpu_heap_size_ >= 20 * MB && a.EndGPUHeapRecording());
		intact(list);
		// A reservation keeps what follows in one block.
		assert(a.ReserveGPUHeap(3 * MB));
		uint64_t address = a.gpu_heap_buffer_address_;
		record_list(a, 2, MB, 1);
		assert(a.gpu_heap_buffer_address_ == address);
	}
	{	// Out of memory in the second list of an allocator: the first
		// stays as it was, the second fails once and says so, the third
		// records again.
		Allocator a;
		assert(a.ResetGPUHeap());
		a.BeginGPUHeapRecording();
		auto first = record_list(a, 3, MB, 1);
		assert(a.EndGPUHeapRecording());
		a.allowed = a.made;
		a.BeginGPUHeapRecording();
		auto second = record_list(a, 1, MB / 2, 60);
		auto [held, at] = a.AllocateGPUHeap(MB, 64);	// no room, no block
		record_list(a, 40, MB / 4, 200);
		auto [large, too] = a.AllocateGPUHeap(30 * MB, 64);
		memset(large, 0xee, 30 * MB);
		memset(held, 0xee, MB);		// given out before the larger one
		assert(!at && !too && !a.ReserveGPUHeap(1));
		intact(first);
		intact(second);
		assert(!a.EndGPUHeapRecording());
		a.allowed = ~0u;
		a.BeginGPUHeapRecording();
		auto third = record_list(a, 6, MB, 30);
		assert(a.EndGPUHeapRecording());
		intact(first);
		intact(third);
		assert(a.ResetGPUHeap() && a.live() == 1 && a.gpu_heap_discard_.empty());
	}
	{	// More at once than is ever made fails the list, not the program.
		Allocator a;
		assert(a.ResetGPUHeap());
		a.BeginGPUHeapRecording();
		assert(!a.ReserveGPUHeap(UINT64_MAX) && a.made == 1 && !a.EndGPUHeapRecording());
		a.BeginGPUHeapRecording();
		assert(a.EndGPUHeapRecording());
	}
	{	// Used again for long: no growth from frame to frame, and one
		// large frame's block goes back after a while of small ones.
		Allocator a;
		assert(a.ResetGPUHeap());
		for (unsigned frame = 0; frame < 40; frame++) {
			record_list(a, 10, MB, 1);
			assert(a.live() <= 4);
			assert(a.ResetGPUHeap() && a.live() == 1);
		}
		a.AllocateGPUHeap(100 * MB, 64);
		for (unsigned frame = 0; frame < dxmt::kGPUHeapIdleResets; frame++) {
			assert(a.ResetGPUHeap() && a.gpu_heap_size_ >= 100 * MB);
			a.AllocateGPUHeap(MB, 64);
		}
		// No smaller block to be had: the large one stays in use.
		unsigned made = a.made;
		a.allowed = made;
		assert(a.ResetGPUHeap() && a.gpu_heap_size_ >= 100 * MB);
		a.allowed = ~0u;
		assert(a.ResetGPUHeap() && a.gpu_heap_size_ == dxmt::kGPUHeapBlockSize && a.live() == 1);
		// Used to a quarter now and then, it stays.
		a.AllocateGPUHeap(100 * MB, 64);
		for (unsigned frame = 0; frame < 200; frame++) {
			assert(a.ResetGPUHeap());
			a.AllocateGPUHeap(frame % 50 ? MB : 30 * MB, 64);
		}
		assert(a.gpu_heap_size_ >= 100 * MB);
	}
	{	// The first block cannot be made.
		Allocator a;
		a.allowed = 0;
		assert(!a.ResetGPUHeap());
	}
	puts("command allocator heap tests passed");
}
