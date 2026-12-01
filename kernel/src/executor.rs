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

use crate::{apic, interrupts, net, println, time, virtio};

static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);
static IDLE_HALTS: AtomicU64 = AtomicU64::new(0);
static IDLE_HALT_US: AtomicU64 = AtomicU64::new(0);
static READY_QUEUE: Mutex<ReadyQueue> = Mutex::new(ReadyQueue::new());

/// Lock-free CPU idle halt telemetry.
#[derive(Debug, Clone, Copy)]
pub struct IdleStats {
    pub idle_halts: u64,
    pub idle_halt_us: u64,
}

/// Returns current idle halt count and cumulative microseconds spent in `hlt`.
pub fn idle_stats() -> IdleStats {
    IdleStats {
        idle_halts: IDLE_HALTS.load(Ordering::Relaxed),
        idle_halt_us: IDLE_HALT_US.load(Ordering::Relaxed),
    }
}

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

    /// Dequeues and polls one ready-queue batch, returning how many tasks ran.
    fn poll_ready_batch(&mut self) -> usize {
        let batch = READY_QUEUE.lock().len();
        let mut polled = 0usize;

        for _ in 0..batch {
            let Some(task) = READY_QUEUE.lock().dequeue() else {
                break;
            };
            polled += 1;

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

        polled
    }

    /// Drives `poll_io()`, expired timers, and ready tasks until all spawned tasks complete.
    #[cfg(feature = "selftest")]
    pub fn run_until_complete_with<F: FnMut()>(&mut self, mut poll_io: F) {
        while self.active_tasks > 0 {
            poll_io();
            time::poll_timers();
            let polled = self.poll_ready_batch();

            if polled == 0 && self.active_tasks > 0 {
                core::hint::spin_loop();
            }
        }
    }

    /// Drives expired timers and ready tasks until all spawned tasks complete.
    #[cfg(feature = "selftest")]
    pub fn run_until_complete(&mut self) {
        self.run_until_complete_with(|| {});
    }

    /// Continuously drives `poll_io()`, timers, and ready tasks with adaptive `sti; hlt` idle sleep.
    pub fn run_forever_with<F: FnMut() -> bool>(&mut self, mut poll_io: F) -> ! {
        const ADAPTIVE_SPIN_ITERS: u32 = 64;
        const MIN_ONESHOT_TIMER_US: u64 = 500;
        const DEBUG_HEARTBEAT_US: u64 = 1_000_000;
        let debug_net = net::debug_enabled();
        let mut hb_logged: u8 = 0;
        let mut next_hb_us = time::now_us().saturating_add(DEBUG_HEARTBEAT_US);
        let mut idle_spins: u32 = 0;

        loop {
            if debug_net && hb_logged < 4 {
                let now = time::now_us();
                if now >= next_hb_us {
                    let irq = interrupts::irq_stats();
                    let net_s = net::stats();
                    let net_dbg = net::debug_stats();
                    let mmio_isr = virtio::read_net_interrupt_status_raw();
                    let can_recv = net::can_recv();
                    let (rx_avail, rx_used, tx_avail, tx_used) = virtio::net_ring_indices();
                    let halts = IDLE_HALTS.load(Ordering::Relaxed);
                    println!(
                        "[CHK-HB] net_irqs={} isr_mask={:#x} isr_zero={} timer_irqs={} mmio_isr={:#x} can_recv={} rx_ring=(avail={},used={}) tx_ring=(avail={},used={}) polls={} recv_calls={} recv_attempts={} rx={} rx_errs={} tx={} halts={}",
                        irq.virtio_net_irqs,
                        irq.isr_status_mask,
                        irq.isr_zero_count,
                        irq.lapic_timer_irqs,
                        mmio_isr,
                        can_recv,
                        rx_avail,
                        rx_used,
                        tx_avail,
                        tx_used,
                        net_dbg.polls,
                        net_dbg.recv_calls,
                        net_dbg.recv_attempts,
                        net_s.rx_packets,
                        net_dbg.rx_errs,
                        net_s.tx_packets,
                        halts
                    );
                    hb_logged += 1;
                    next_hb_us = now.saturating_add(DEBUG_HEARTBEAT_US);
                }
            }

            let io_did_work = poll_io();
            let woken_timers = time::poll_timers();
            let polled_tasks = self.poll_ready_batch();

            if io_did_work || woken_timers > 0 || polled_tasks > 0 {
                idle_spins = 0;
                continue;
            }

            idle_spins = idle_spins.saturating_add(1);
            if idle_spins < ADAPTIVE_SPIN_ITERS {
                core::hint::spin_loop();
                continue;
            }

            let mut next_delay_us = match (time::next_timer_delay_us(), net::poll_delay_us()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if debug_net && hb_logged < 4 {
                let hb_rem = next_hb_us.saturating_sub(time::now_us());
                next_delay_us = Some(match next_delay_us {
                    Some(d) => d.min(hb_rem),
                    None => hb_rem,
                });
            }
            if next_delay_us == Some(0) {
                idle_spins = 0;
                continue;
            }

            // Re-check pending IRQ and ready queue with interrupts disabled before sleeping.
            x86_64::instructions::interrupts::disable();
            let has_pending_work =
                interrupts::peek_net_irq_pending() || READY_QUEUE.lock().len() > 0;
            if has_pending_work {
                x86_64::instructions::interrupts::enable();
                idle_spins = 0;
                continue;
            }

            if let Some(delay_us) = next_delay_us {
                apic::arm_oneshot_timer_us(delay_us.max(MIN_ONESHOT_TIMER_US));
            } else {
                apic::stop_timer();
            }

            let halt_start_us = time::now_us();
            // SAFETY: Interrupts are disabled (IF=0) and no spinlocks are held.
            // x86_64 guarantees the interrupt shadow of `sti` defers IRQ delivery until
            // `hlt` begins executing, preventing lost wakeups. Omit `preserves_flags`
            // because `sti` modifies RFLAGS.IF.
            unsafe {
                core::arch::asm!("sti", "hlt", options(nomem, nostack));
            }
            apic::stop_timer();

            let halt_elapsed_us = time::now_us().saturating_sub(halt_start_us);
            IDLE_HALTS.fetch_add(1, Ordering::Relaxed);
            IDLE_HALT_US.fetch_add(halt_elapsed_us, Ordering::Relaxed);
            idle_spins = 0;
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
