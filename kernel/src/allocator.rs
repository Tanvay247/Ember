use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};
use linked_list_allocator::Heap;
use spin::Mutex;
use x86_64::structures::paging::mapper::MapToError;
use x86_64::structures::paging::{FrameAllocator, Mapper, Page, PageTableFlags, Size4KiB};
use x86_64::VirtAddr;

pub const HEAP_START: usize = 0x_4444_4444_0000;
pub const HEAP_SIZE: usize = 4 * 1024 * 1024; // 4 MiB

/// Power-of-two slab size classes backed by intrusive free-lists.
const BLOCK_SIZES: &[usize] = &[16, 32, 64, 128, 256, 512, 1024, 2048];

static SLAB_ALLOCS: AtomicU64 = AtomicU64::new(0);
static SLAB_DEALLOCS: AtomicU64 = AtomicU64::new(0);
static FALLBACK_ALLOCS: AtomicU64 = AtomicU64::new(0);

struct ListNode {
    next: Option<&'static mut ListNode>,
}

struct SlabAllocator {
    list_heads: [Option<&'static mut ListNode>; BLOCK_SIZES.len()],
    fallback: Heap,
}

impl SlabAllocator {
    const fn new() -> Self {
        const EMPTY: Option<&'static mut ListNode> = None;
        Self {
            list_heads: [EMPTY; BLOCK_SIZES.len()],
            fallback: Heap::empty(),
        }
    }
}

/// Fixed-size slab + linked-list fallback hybrid kernel allocator.
pub struct HybridAllocator {
    inner: Mutex<SlabAllocator>,
}

impl HybridAllocator {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(SlabAllocator::new()),
        }
    }

    unsafe fn init(&self, heap_start: *mut u8, heap_size: usize) {
        self.inner.lock().fallback.init(heap_start, heap_size);
    }
}

fn list_index(layout: &Layout) -> Option<usize> {
    let required_block_size = layout.size().max(layout.align());
    BLOCK_SIZES.iter().position(|&sz| sz >= required_block_size)
}

unsafe impl GlobalAlloc for HybridAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut allocator = self.inner.lock();
        match list_index(&layout) {
            Some(index) => {
                if let Some(node) = allocator.list_heads[index].take() {
                    allocator.list_heads[index] = node.next.take();
                    SLAB_ALLOCS.fetch_add(1, Ordering::Relaxed);
                    node as *mut ListNode as *mut u8
                } else {
                    let block_size = BLOCK_SIZES[index];
                    let block_layout = Layout::from_size_align(block_size, block_size).unwrap();
                    match allocator.fallback.allocate_first_fit(block_layout) {
                        Ok(ptr) => {
                            SLAB_ALLOCS.fetch_add(1, Ordering::Relaxed);
                            ptr.as_ptr()
                        }
                        Err(_) => core::ptr::null_mut(),
                    }
                }
            }
            None => match allocator.fallback.allocate_first_fit(layout) {
                Ok(ptr) => {
                    FALLBACK_ALLOCS.fetch_add(1, Ordering::Relaxed);
                    ptr.as_ptr()
                }
                Err(_) => core::ptr::null_mut(),
            },
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let mut allocator = self.inner.lock();
        match list_index(&layout) {
            Some(index) => {
                let new_node = ListNode {
                    next: allocator.list_heads[index].take(),
                };
                debug_assert!(core::mem::size_of::<ListNode>() <= BLOCK_SIZES[index]);
                debug_assert!(core::mem::align_of::<ListNode>() <= BLOCK_SIZES[index]);
                let new_node_ptr = ptr as *mut ListNode;
                new_node_ptr.write(new_node);
                allocator.list_heads[index] = Some(&mut *new_node_ptr);
                SLAB_DEALLOCS.fetch_add(1, Ordering::Relaxed);
            }
            None => {
                allocator
                    .fallback
                    .deallocate(NonNull::new_unchecked(ptr), layout);
            }
        }
    }
}

#[global_allocator]
static ALLOCATOR: HybridAllocator = HybridAllocator::new();

pub struct AllocatorStats {
    pub slab_allocs: u64,
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    pub slab_deallocs: u64,
    pub fallback_allocs: u64,
}

/// Returns live slab and fallback allocation counters.
pub fn stats() -> AllocatorStats {
    AllocatorStats {
        slab_allocs: SLAB_ALLOCS.load(Ordering::Relaxed),
        slab_deallocs: SLAB_DEALLOCS.load(Ordering::Relaxed),
        fallback_allocs: FALLBACK_ALLOCS.load(Ordering::Relaxed),
    }
}

/// Maps the kernel heap page range and initializes the global hybrid allocator.
pub fn init_heap(
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), MapToError<Size4KiB>> {
    let page_range = {
        let heap_start = VirtAddr::new(HEAP_START as u64);
        let heap_end = heap_start + HEAP_SIZE as u64 - 1u64;
        let heap_start_page = Page::containing_address(heap_start);
        let heap_end_page = Page::containing_address(heap_end);
        Page::range_inclusive(heap_start_page, heap_end_page)
    };

    for page in page_range {
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(MapToError::FrameAllocationFailed)?;
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE;
        unsafe {
            mapper.map_to(page, frame, flags, frame_allocator)?.ignore();
        }
    }
    crate::memory::flush_tlb_all();

    unsafe {
        ALLOCATOR.init(HEAP_START as *mut u8, HEAP_SIZE);
    }

    Ok(())
}
