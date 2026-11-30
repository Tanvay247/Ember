use alloc::boxed::Box;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::future::Future;
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "selftest")]
use core::task::Poll;
use core::task::{Context, RawWaker, RawWakerVTable, Waker};
use spin::Mutex;

use crate::time;

static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);
static READY_QUEUE: Mutex<ReadyQueue> = Mutex::new(ReadyQueue::new());

struct Task {
    #[allow(dead_code)]
    id: u64,
    future: UnsafeCell<Option<Pin<Box<dyn Future<Output = ()> + 'static>>>>,
    next: UnsafeCell<Option<NonNull<Task>>>,
    queued: AtomicBool,
    completed: AtomicBool,
}

// SAFETY: Ember is a single-core cooperative unikernel; the executor polls one task at a time,
// `next` is only mutated while holding `READY_QUEUE`'s spinlock, and `queued`/`completed`
// coordinate state via atomic ordering.
unsafe impl Send for Task {}
unsafe impl Sync for Task {}

struct ReadyQueue {
    head: Option<NonNull<Task>>,
    tail: Option<NonNull<Task>>,
    len: usize,
}

// SAFETY: `ReadyQueue` nodes are `Arc<Task>` pointers owned by the queue while linked,
// and all accesses are serialized by `READY_QUEUE`'s spinlock.
unsafe impl Send for ReadyQueue {}

impl ReadyQueue {
    const fn new() -> Self {
        Self {
            head: None,
            tail: None,
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn enqueue(&mut self, task: Arc<Task>) {
        if task.completed.load(Ordering::Acquire) {
            return;
        }
        if task
            .queued
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        // SAFETY: `queued` transitioned false -> true under `READY_QUEUE`'s lock,
        // so this node is not currently linked and we hold exclusive access to `next`.
        unsafe {
            *task.next.get() = None;
        }

        // Keep an `Arc` strong reference alive while the raw pointer sits in the queue.
        let raw = Arc::into_raw(task) as *mut Task;
        let node = unsafe { NonNull::new_unchecked(raw) };

        if let Some(tail) = self.tail {
            unsafe {
                *tail.as_ref().next.get() = Some(node);
            }
            self.tail = Some(node);
        } else {
            self.head = Some(node);
            self.tail = Some(node);
        }
        self.len += 1;
    }

    fn dequeue(&mut self) -> Option<Arc<Task>> {
        let head = self.head?;

        // SAFETY: `head` was placed into the queue via `Arc::into_raw`, and `READY_QUEUE`
        // holds exclusive access to `next` until `queued` is cleared.
        let next = unsafe { *head.as_ref().next.get() };
        unsafe {
            *head.as_ref().next.get() = None;
        }

        self.head = next;
        if self.head.is_none() {
            self.tail = None;
        }
        self.len -= 1;

        let task = unsafe { Arc::from_raw(head.as_ptr()) };
        // Clear `queued` before polling so `yield_now()` or timers can re-queue this task.
        task.queued.store(false, Ordering::Release);
        Some(task)
    }
}

static VTABLE: RawWakerVTable =
    RawWakerVTable::new(clone_waker, wake_waker, wake_by_ref_waker, drop_waker);

unsafe fn clone_waker(ptr: *const ()) -> RawWaker {
    Arc::increment_strong_count(ptr as *const Task);
    RawWaker::new(ptr, &VTABLE)
}

unsafe fn wake_waker(ptr: *const ()) {
    let task = Arc::from_raw(ptr as *const Task);
    READY_QUEUE.lock().enqueue(task);
}

unsafe fn wake_by_ref_waker(ptr: *const ()) {
    let task = ManuallyDrop::new(Arc::from_raw(ptr as *const Task));
    READY_QUEUE.lock().enqueue(Arc::clone(&task));
}

unsafe fn drop_waker(ptr: *const ()) {
    drop(Arc::from_raw(ptr as *const Task));
}

fn make_waker(task: Arc<Task>) -> Waker {
    let ptr = Arc::into_raw(task) as *const ();
    unsafe { Waker::from_raw(RawWaker::new(ptr, &VTABLE)) }
}

/// Single-core cooperative `async/await` executor backed by an intrusive FIFO ready queue.
pub struct Executor {
    active_tasks: usize,
}

impl Executor {
    pub fn new() -> Self {
        Self { active_tasks: 0 }
    }

    /// Spawns a future onto the intrusive ready queue.
    pub fn spawn(&mut self, future: impl Future<Output = ()> + 'static) {
        let id = NEXT_TASK_ID.fetch_add(1, Ordering::Relaxed);
        let task = Arc::new(Task {
            id,
            future: UnsafeCell::new(Some(Box::pin(future))),
            next: UnsafeCell::new(None),
            queued: AtomicBool::new(false),
            completed: AtomicBool::new(false),
        });
        self.active_tasks += 1;
        READY_QUEUE.lock().enqueue(task);
    }

    /// Drives `poll_io()`, expired timers, and ready tasks until all spawned tasks complete.
    #[cfg(feature = "selftest")]
    pub fn run_until_complete_with<F: FnMut()>(&mut self, mut poll_io: F) {
        while self.active_tasks > 0 {
            poll_io();
            time::poll_timers();

            let batch = READY_QUEUE.lock().len();
            let mut polled_any = false;

            for _ in 0..batch {
                let Some(task) = READY_QUEUE.lock().dequeue() else {
                    break;
                };
                polled_any = true;

                // SAFETY: Cooperative single-core polling guarantees only one mutable borrow
                // of `task.future` at a time.
                let future_slot = unsafe { &mut *task.future.get() };
                let Some(future) = future_slot.as_mut() else {
                    continue;
                };

                let waker = make_waker(Arc::clone(&task));
                let mut cx = Context::from_waker(&waker);
                if future.as_mut().poll(&mut cx).is_ready() {
                    *future_slot = None;
                    task.completed.store(true, Ordering::Release);
                    self.active_tasks -= 1;
                }
            }

            if !polled_any && self.active_tasks > 0 {
                core::hint::spin_loop();
            }
        }
    }

    /// Drives expired timers and ready tasks until all spawned tasks complete.
    #[cfg(feature = "selftest")]
    pub fn run_until_complete(&mut self) {
        self.run_until_complete_with(|| {});
    }

    /// Continuously drives `poll_io()`, expired timers, and ready tasks forever.
    pub fn run_forever_with<F: FnMut()>(&mut self, mut poll_io: F) -> ! {
        loop {
            poll_io();
            time::poll_timers();

            let batch = READY_QUEUE.lock().len();
            let mut polled_any = false;

            for _ in 0..batch {
                let Some(task) = READY_QUEUE.lock().dequeue() else {
                    break;
                };
                polled_any = true;

                // SAFETY: Cooperative single-core polling guarantees only one mutable borrow
                // of `task.future` at a time.
                let future_slot = unsafe { &mut *task.future.get() };
                let Some(future) = future_slot.as_mut() else {
                    continue;
                };

                let waker = make_waker(Arc::clone(&task));
                let mut cx = Context::from_waker(&waker);
                if future.as_mut().poll(&mut cx).is_ready() {
                    *future_slot = None;
                    task.completed.store(true, Ordering::Release);
                    self.active_tasks -= 1;
                }
            }

            if !polled_any {
                core::hint::spin_loop();
            }
        }
    }
}

/// Future that yields control back to the cooperative executor once.
#[cfg(feature = "selftest")]
pub struct YieldNow {
    yielded: bool,
}

#[cfg(feature = "selftest")]
impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Cooperatively yields to other ready tasks for one executor turn.
#[cfg(feature = "selftest")]
pub fn yield_now() -> YieldNow {
    YieldNow { yielded: false }
}
