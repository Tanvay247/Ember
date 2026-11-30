use alloc::vec::Vec;
#[cfg(feature = "selftest")]
use core::future::Future;
#[cfg(feature = "selftest")]
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "selftest")]
use core::task::{Context, Poll};
use core::task::Waker;
use spin::Mutex;

const DEFAULT_TICKS_PER_US: u64 = 1000; // 1 GHz fallback for QEMU TCG

static TSC_BASELINE: AtomicU64 = AtomicU64::new(0);
static TICKS_PER_US: AtomicU64 = AtomicU64::new(DEFAULT_TICKS_PER_US);
static TIMERS: Mutex<Vec<TimerEntry>> = Mutex::new(Vec::new());

struct TimerEntry {
    deadline_us: u64,
    waker: Waker,
}

#[inline]
fn read_tsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

fn detect_ticks_per_us() -> u64 {
    use core::arch::x86_64::__cpuid;

    let max_leaf = __cpuid(0).eax;

    // CPUID leaf 0x15: TSC/Core Crystal Clock Information.
    if max_leaf >= 0x15 {
        let leaf15 = __cpuid(0x15);
        if leaf15.eax != 0 && leaf15.ebx != 0 && leaf15.ecx != 0 {
            let tsc_hz = (leaf15.ecx as u64)
                .saturating_mul(leaf15.ebx as u64)
                / (leaf15.eax as u64);
            let ticks_per_us = tsc_hz / 1_000_000;
            if ticks_per_us > 0 {
                return ticks_per_us;
            }
        }
    }

    // CPUID leaf 0x16: Processor Frequency Information (EAX = base MHz).
    if max_leaf >= 0x16 {
        let leaf16 = __cpuid(0x16);
        if leaf16.eax > 0 {
            return leaf16.eax as u64;
        }
    }

    DEFAULT_TICKS_PER_US
}

/// Captures the boot TSC baseline and initializes ticks-per-microsecond scaling.
pub fn init() {
    let ticks_per_us = detect_ticks_per_us();
    TICKS_PER_US.store(ticks_per_us, Ordering::Relaxed);
    TSC_BASELINE.store(read_tsc(), Ordering::Relaxed);
    println!("[TIME] Monotonic TSC clock initialized ({} ticks/us)", ticks_per_us);
}

/// Returns monotonic elapsed microseconds since `time::init()`.
pub fn now_us() -> u64 {
    let start = TSC_BASELINE.load(Ordering::Relaxed);
    let ticks_per_us = TICKS_PER_US.load(Ordering::Relaxed).max(1);
    let delta = read_tsc().saturating_sub(start);
    delta / ticks_per_us
}

/// Returns monotonic elapsed milliseconds since `time::init()`.
pub fn now_ms() -> u64 {
    now_us() / 1000
}

/// Returns a monotonic `smoltcp::time::Instant` derived from the TSC clock.
pub fn smoltcp_now() -> smoltcp::time::Instant {
    smoltcp::time::Instant::from_micros(now_us() as i64)
}

/// Registers a waker to be woken once `now_us() >= deadline_us`.
pub fn register_timer(deadline_us: u64, waker: Waker) {
    TIMERS.lock().push(TimerEntry {
        deadline_us,
        waker,
    });
}

/// Wakes all timers whose deadline has expired and returns the count woken.
pub fn poll_timers() -> usize {
    let now = now_us();
    let mut expired = Vec::new();

    {
        let mut timers = TIMERS.lock();
        let mut idx = 0;
        while idx < timers.len() {
            if timers[idx].deadline_us <= now {
                expired.push(timers.swap_remove(idx).waker);
            } else {
                idx += 1;
            }
        }
    }

    let count = expired.len();
    for waker in expired {
        waker.wake();
    }
    count
}

/// Returns microseconds until the earliest queued timer expires (`Some(0)` if already due).
pub fn next_timer_delay_us() -> Option<u64> {
    let now = now_us();
    let timers = TIMERS.lock();
    let min_deadline = timers.iter().map(|entry| entry.deadline_us).min()?;
    Some(min_deadline.saturating_sub(now))
}

/// Returns `true` if any timer deadlines are still waiting in the queue.
#[allow(dead_code)]
pub fn has_pending_timers() -> bool {
    !TIMERS.lock().is_empty()
}

/// Future that resolves after at least `ms` milliseconds on the monotonic clock.
#[cfg(feature = "selftest")]
pub struct Sleep {
    deadline_us: u64,
}

#[cfg(feature = "selftest")]
impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if now_us() >= self.deadline_us {
            Poll::Ready(())
        } else {
            register_timer(self.deadline_us, cx.waker().clone());
            Poll::Pending
        }
    }
}

/// Creates a `Sleep` future that waits for `ms` milliseconds.
#[cfg(feature = "selftest")]
pub fn sleep_ms(ms: u64) -> Sleep {
    let deadline_us = now_us().saturating_add(ms.saturating_mul(1000));
    Sleep { deadline_us }
}
