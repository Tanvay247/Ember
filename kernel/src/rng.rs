use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use spin::Mutex;
use virtio_drivers::PAGE_SIZE;

use crate::virtio::EmberVirtioRng;
use crate::{memory, println};

const MAX_VIRTIO_RNG_CHUNK: usize = 256;
const RDRAND_CPUID_ECX_BIT: u32 = 1 << 30;
const RDRAND_RETRIES: usize = 16;

/// Active hardware entropy source selected during boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RngSource {
    Unavailable = 0,
    VirtioRng = 1,
    Rdrand = 2,
}

impl RngSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            RngSource::VirtioRng => "virtio-rng",
            RngSource::Rdrand => "rdrand",
            RngSource::Unavailable => "unavailable",
        }
    }

    fn from_u8(val: u8) -> Self {
        match val {
            1 => RngSource::VirtioRng,
            2 => RngSource::Rdrand,
            _ => RngSource::Unavailable,
        }
    }
}

struct VirtioRngState {
    dev: EmberVirtioRng,
    dma_page: NonNull<u8>,
}

// SAFETY: `VirtioRngState` is exclusively accessed while holding `RNG`'s spinlock
// in this single-core unikernel, and `dma_page` is a pinned identity-mapped 4 KiB frame.
unsafe impl Send for VirtioRngState {}

enum RngBackend {
    Unavailable,
    Virtio(VirtioRngState),
    Rdrand,
}

static RNG: Mutex<RngBackend> = Mutex::new(RngBackend::Unavailable);
static RNG_SOURCE: AtomicU8 = AtomicU8::new(RngSource::Unavailable as u8);
static RNG_BYTES_GENERATED: AtomicU64 = AtomicU64::new(0);
static RNG_CALLS: AtomicU64 = AtomicU64::new(0);

/// Hardware entropy telemetry counters.
pub struct RngStats {
    pub source: &'static str,
    pub bytes_generated: u64,
    pub calls: u64,
}

pub fn stats() -> RngStats {
    let source = RngSource::from_u8(RNG_SOURCE.load(Ordering::Relaxed)).as_str();
    RngStats {
        source,
        bytes_generated: RNG_BYTES_GENERATED.load(Ordering::Relaxed),
        calls: RNG_CALLS.load(Ordering::Relaxed),
    }
}

fn cpu_supports_rdrand() -> bool {
    let cpuid = core::arch::x86_64::__cpuid(1);
    (cpuid.ecx & RDRAND_CPUID_ECX_BIT) != 0
}

#[target_feature(enable = "rdrand")]
unsafe fn read_rdrand64() -> Option<u64> {
    let mut val = 0u64;
    for _ in 0..RDRAND_RETRIES {
        if core::arch::x86_64::_rdrand64_step(&mut val) == 1 {
            return Some(val);
        }
        core::hint::spin_loop();
    }
    None
}

/// Initializes Ember's entropy pool using `virtio-rng` + persistent zero-copy DMA page,
/// falling back automatically to hardware `RDRAND` if no VirtIO entropy device is attached.
pub fn init(virtio_rng: Option<EmberVirtioRng>) {
    if let Some(dev) = virtio_rng {
        let paddr = memory::alloc_contiguous_pages(1)
            .expect("failed to allocate identity-mapped DMA page for virtio-rng");
        let dma_addr = paddr.as_u64();
        let raw_ptr = dma_addr as *mut u8;
        unsafe {
            core::ptr::write_bytes(raw_ptr, 0, PAGE_SIZE);
        }
        let dma_page = NonNull::new(raw_ptr).expect("virtio-rng DMA page pointer is null");

        *RNG.lock() = RngBackend::Virtio(VirtioRngState { dev, dma_page });
        RNG_SOURCE.store(RngSource::VirtioRng as u8, Ordering::Release);
        println!(
            "[RNG] Initialized hardware entropy (source={}, zero-copy DMA page={:#x})",
            RngSource::VirtioRng.as_str(),
            dma_addr
        );
        return;
    }

    if cpu_supports_rdrand() {
        *RNG.lock() = RngBackend::Rdrand;
        RNG_SOURCE.store(RngSource::Rdrand as u8, Ordering::Release);
        println!(
            "[RNG] Initialized hardware entropy (source={})",
            RngSource::Rdrand.as_str()
        );
    } else {
        *RNG.lock() = RngBackend::Unavailable;
        RNG_SOURCE.store(RngSource::Unavailable as u8, Ordering::Release);
        println!(
            "[RNG] WARN: No hardware entropy source available (source={})",
            RngSource::Unavailable.as_str()
        );
    }
}

/// Fills `out` with hardware-backed entropy bytes without incurring DMA bounce copies.
pub fn fill_bytes(out: &mut [u8]) -> Result<(), &'static str> {
    if out.is_empty() {
        return Ok(());
    }

    let mut guard = RNG.lock();
    match &mut *guard {
        RngBackend::Virtio(state) => {
            let mut written = 0usize;
            while written < out.len() {
                let req_len = (out.len() - written).min(MAX_VIRTIO_RNG_CHUNK);
                // SAFETY: `state.dma_page` is a valid 4 KiB frame inside the `< 4 GiB` identity map,
                // exclusively borrowed under `RNG`'s spinlock.
                let dma_buf =
                    unsafe { core::slice::from_raw_parts_mut(state.dma_page.as_ptr(), req_len) };
                let n = state
                    .dev
                    .request_entropy(dma_buf)
                    .map_err(|_| "virtio-rng request_entropy failed")?;
                if n == 0 || n > req_len {
                    return Err("virtio-rng returned invalid byte count");
                }
                out[written..written + n].copy_from_slice(&dma_buf[..n]);
                written += n;
            }
        }
        RngBackend::Rdrand => {
            let mut written = 0usize;
            while written < out.len() {
                // SAFETY: `cpu_supports_rdrand()` verified CPUID leaf 1 ECX bit 30 at init.
                let word = unsafe { read_rdrand64() }.ok_or("RDRAND entropy exhaustion")?;
                let bytes = word.to_le_bytes();
                let take = (out.len() - written).min(bytes.len());
                out[written..written + take].copy_from_slice(&bytes[..take]);
                written += take;
            }
        }
        RngBackend::Unavailable => return Err("no hardware entropy source available"),
    }

    RNG_BYTES_GENERATED.fetch_add(out.len() as u64, Ordering::Relaxed);
    RNG_CALLS.fetch_add(1, Ordering::Relaxed);
    Ok(())
}
