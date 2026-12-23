// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! How much of the guest's RAM is in the Mac's memory, each page counted once.
//!
//! The process's own counters can't say it: macOS adds a page to them for every mapping it was
//! touched through, and the guest's RAM has two here, this process's and the guest's Stage-2 one.
//! So the kernel is asked about the memory object behind the mapping instead.

use super::GuestMemory;

/// A page of an Apple silicon Mac.
const HOST_PAGE_SIZE: usize = 16 * 1024;

/// `VM_REGION_TOP_INFO` in `<mach/vm_region.h>`: a mapping's object and how many of its pages are
/// resident.
const VM_REGION_TOP_INFO: libc::c_int = 12;
/// The size of [`VmRegionTopInfo`] as the call counts it, in `natural_t`s, the padding included.
const VM_REGION_TOP_INFO_COUNT: libc::mach_msg_type_number_t =
    (size_of::<VmRegionTopInfo>() / size_of::<libc::natural_t>()) as libc::mach_msg_type_number_t;

/// `struct vm_region_top_info` in `<mach/vm_region.h>`.
#[repr(C)]
#[derive(Default)]
struct VmRegionTopInfo {
    object_id: u32,
    ref_count: u32,
    private_pages_resident: u32,
    shared_pages_resident: u32,
    share_mode: u8,
}

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_region(
        task: libc::mach_port_t,
        address: *mut u64,
        size: *mut u64,
        flavor: libc::c_int,
        info: *mut VmRegionTopInfo,
        count: *mut libc::mach_msg_type_number_t,
        object: *mut libc::mach_port_t,
    ) -> libc::kern_return_t;
    fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> libc::kern_return_t;
}

impl GuestMemory {
    /// The bytes of guest RAM that are resident, whoever touched them. It reads the kernel's
    /// counters and touches no page. `None` if the mapping is not one region of this size: parts of
    /// one object would each report the whole object's pages.
    pub(crate) fn resident_bytes(&self) -> Option<u64> {
        let base = self.host_ptr() as u64;
        let (mut address, mut size) = (base, 0);
        let mut info = VmRegionTopInfo::default();
        let mut count = VM_REGION_TOP_INFO_COUNT;
        let mut object = 0;
        // SAFETY: `mach_task_self_` is this task's own port, set before `main`. The other pointers
        // are to locals that live through the call, and `count` tells the kernel how much room
        // `info` has. The call only reads the task's map.
        let kr = unsafe {
            mach_vm_region(
                mach_task_self_,
                &mut address,
                &mut size,
                VM_REGION_TOP_INFO,
                &mut info,
                &mut count,
                &mut object,
            )
        };
        if kr != libc::KERN_SUCCESS {
            return None;
        }
        if object != 0 {
            // SAFETY: the call above gave this task the right to `object`, and nothing else has it.
            unsafe { mach_port_deallocate(mach_task_self_, object) };
        }
        // An address in no region is answered with the next region.
        if address != base || size != self.size() as u64 || count != VM_REGION_TOP_INFO_COUNT {
            return None;
        }
        let pages = u64::from(info.private_pages_resident) + u64::from(info.shared_pages_resident);
        let resident = pages * HOST_PAGE_SIZE as u64;
        (resident <= size).then_some(resident)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::RAM_BASE;

    const PAGE: u64 = HOST_PAGE_SIZE as u64;

    fn touch(mem: &GuestMemory, page: u64) {
        mem.write_u64_le(RAM_BASE + page * PAGE, 1).unwrap();
    }

    #[test]
    fn a_page_touched_through_two_mappings_counts_once() {
        let size = 4 * HOST_PAGE_SIZE;
        let mem = GuestMemory::new(size).unwrap();
        // SAFETY: a new mapping, at an address of the kernel's choice, of the `size` bytes behind
        // `mem`'s descriptor.
        let peer = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                mem.as_raw_fd(),
                0,
            )
        };
        assert_ne!(peer, libc::MAP_FAILED);
        assert_eq!(mem.resident_bytes(), Some(0));
        touch(&mem, 0);
        // SAFETY: page 0 is inside the peer mapping, which is writable.
        unsafe { peer.cast::<u8>().write_volatile(1) };
        assert_eq!(mem.resident_bytes(), Some(PAGE));
        // SAFETY: so is page 2, which `mem`'s own mapping never touched.
        unsafe { peer.cast::<u8>().add(2 * HOST_PAGE_SIZE).write_volatile(1) };
        assert_eq!(mem.resident_bytes(), Some(2 * PAGE));
        // SAFETY: the mapping made above, and nothing points into it any more.
        unsafe { libc::munmap(peer, size) };
    }

    #[test]
    fn ram_of_any_size_is_one_region() {
        // Nothing but the pages touched takes memory.
        for size in [2 << 20, 3 << 30, 20 << 30] {
            let mem = GuestMemory::new(size).unwrap();
            touch(&mem, 0);
            touch(&mem, size as u64 / PAGE - 1);
            assert_eq!(mem.resident_bytes(), Some(2 * PAGE), "{size} bytes");
        }
    }

    #[test]
    fn a_page_given_back_to_the_mac_no_longer_counts() {
        let size = 4 * HOST_PAGE_SIZE;
        let mem = GuestMemory::new(size).unwrap();
        touch(&mem, 1);
        touch(&mem, 2);
        assert_eq!(mem.resident_bytes(), Some(2 * PAGE));
        assert_eq!(mem.discard_range(RAM_BASE, size), Some(size));
        assert_eq!(mem.resident_bytes(), Some(0));
    }

    #[test]
    fn a_mapping_in_parts_is_not_guessed_at() {
        let mem = GuestMemory::new(4 * HOST_PAGE_SIZE).unwrap();
        let protect = |how| {
            // SAFETY: one whole page inside `mem`'s mapping, which nothing reads or writes meanwhile.
            unsafe { libc::mprotect(mem.host_ptr().add(HOST_PAGE_SIZE).cast(), HOST_PAGE_SIZE, how) }
        };
        assert_eq!(protect(libc::PROT_READ), 0);
        assert_eq!(mem.resident_bytes(), None);
        assert_eq!(protect(libc::PROT_READ | libc::PROT_WRITE), 0);
    }
}
