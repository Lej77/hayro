#![expect(dead_code, reason = "we don't use all of the methods")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};

#[global_allocator]
pub static GLOBAL: ThreadLocalAlloc<System> = ThreadLocalAlloc::new(System);

thread_local! {
    static CURRNET_ALLOCATOR: Cell<Option<&'static dyn GlobalAlloc>> = const { Cell::new(None) };
}
pub struct ThreadLocalAlloc<T> {
    fallback: T,
}
impl<T> ThreadLocalAlloc<T> {
    pub const fn new(fallback: T) -> Self {
        Self { fallback }
    }
}
impl ThreadLocalAlloc<()> {
    /// # Safety
    ///
    /// All memory allocated inside the closure must be freed before the closure returns, or leaked forever.
    pub unsafe fn with_allocator<F, R>(allocator: &dyn GlobalAlloc, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        CURRNET_ALLOCATOR.with(|cell| {
            struct TempUsed<'a> {
                cell: &'a Cell<Option<&'static dyn GlobalAlloc>>,
                prev: Option<&'static dyn GlobalAlloc>,
            }
            impl Drop for TempUsed<'_> {
                fn drop(&mut self) {
                    self.cell.set(self.prev);
                }
            }

            // Safety: the allocator is only used during the call
            let static_allocator: &'static dyn GlobalAlloc = unsafe {
                &*(allocator as *const (dyn GlobalAlloc + '_) as *const (dyn GlobalAlloc + 'static))
            };
            let prev = cell.replace(Some(static_allocator));
            let _guard = TempUsed { cell, prev };

            f()
        })
    }
    pub fn with_no_leaks<R>(f: impl FnOnce(&TrackingAlloc<System>) -> R) -> R {
        TrackingAlloc::with(|allocator| {
            let f = || {
                struct Abort;
                impl Drop for Abort {
                    fn drop(&mut self) {
                        std::eprintln!(
                            "Aborting due to memory leak inside ThreadLocalAllocator::with_on_leaks closure"
                        );
                        std::process::abort();
                    }
                }

                struct AssertNoLeak<'a>(&'a TrackingAlloc<System>);
                impl<'a> Drop for AssertNoLeak<'a> {
                    fn drop(&mut self) {
                        let guard = Abort;
                        if self.0.forget_and_warn_all() == 0 {
                            std::mem::forget(guard);
                        }
                    }
                }
                let _guard = AssertNoLeak(allocator);

                f(allocator)
            };
            unsafe { Self::with_allocator(allocator, f) }
        })
    }
}
unsafe impl<T: GlobalAlloc> GlobalAlloc for ThreadLocalAlloc<T> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if let Ok(Some(memory)) = CURRNET_ALLOCATOR
            .try_with(|global| global.get().map(|alloc| unsafe { alloc.alloc(layout) }))
        {
            memory
        } else {
            unsafe { self.fallback.alloc(layout) }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if let Ok(Some(())) = CURRNET_ALLOCATOR.try_with(|global| {
            global
                .get()
                .map(|alloc| unsafe { alloc.dealloc(ptr, layout) })
        }) {
            // done
        } else {
            unsafe { self.fallback.dealloc(ptr, layout) }
        }
    }
}

struct TackedAllocItem {
    ptr: *mut u8,
    layout: Layout,
    backtrace: Backtrace,
}
pub struct TrackingAlloc<T> {
    allocations: RefCell<Vec<TackedAllocItem>>,
    allocator: T,
}
impl TrackingAlloc<System> {
    pub const fn new() -> Self {
        Self::with_allocator(System)
    }
    pub fn with<F, R>(f: F) -> R
    where
        F: FnOnce(&TrackingAlloc<System>) -> R,
    {
        thread_local! {
            static ALLOCATOR: TrackingAlloc<System> = const { TrackingAlloc::new() };
        }
        ALLOCATOR.with(|allocator| f(allocator))
    }
}
impl<T: GlobalAlloc> TrackingAlloc<T> {
    pub const fn with_allocator(allocator: T) -> Self {
        Self {
            allocations: RefCell::new(Vec::new()),
            allocator,
        }
    }

    pub fn forget(&self, ptr: *mut u8) {
        let mut allocations = self.allocations.borrow_mut();
        allocations.retain(|item| !std::ptr::addr_eq(item.ptr, ptr));
    }
    pub fn forget_and_warn_all(&self) -> usize {
        let mut guard = self.allocations.borrow_mut();
        let allocations = std::mem::take(&mut *guard);
        if !allocations.is_empty() {
            eprintln!(
                "\n\n\n\nThere was {} allocations leaked\n\n\n\n",
                allocations.len()
            );
            for item in allocations.iter() {
                eprintln!(
                    "\nMemory leak with layout {:?} at:\n{}\n\n",
                    item.layout, item.backtrace
                );
            }
            eprintln!("\n\nRun with RUST_BACKTRACE=1 to capture backtraces\n\n");
            allocations.len()
            // drops allocations while holding guard so that they are freed normally
        } else {
            0
        }
    }
}
unsafe impl<T: GlobalAlloc> GlobalAlloc for TrackingAlloc<T> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.allocator.alloc(layout) };

        if std::thread::panicking() {
            return ptr;
        }
        let Ok(mut allocations) = self.allocations.try_borrow_mut() else {
            // Allocating for Backtrace or Vec<TackedAllocItem>:
            return ptr;
        };

        let backtrace = Backtrace::capture();

        allocations.push(TackedAllocItem {
            ptr,
            layout,
            backtrace,
        });

        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if let Ok(mut allocations) = self.allocations.try_borrow_mut() {
            allocations.retain(|item| !std::ptr::addr_eq(item.ptr, ptr));
        }

        unsafe { self.allocator.dealloc(ptr, layout) };
    }
}
