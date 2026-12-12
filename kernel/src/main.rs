#![feature(abi_x86_interrupt)]
#![no_std]
#![no_main]

extern crate alloc;

#[cfg(any(feature = "selftest", feature = "wx-test"))]
use alloc::boxed::Box;
#[cfg(feature = "selftest")]
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::fmt::Write;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "selftest")]
use core::sync::atomic::AtomicUsize;
use x86_64::instructions::interrupts as x86_interrupts;
use x86_64::VirtAddr;

mod allocator;
mod apic;
mod boot;
mod config;
mod executor;
mod gdt;
mod http;
mod initfs;
mod interrupts;
mod memory;
mod net;
mod packet_pool;
mod power;
mod pvh;
mod rng;
#[macro_use]
mod serial;
mod time;
mod virtio;
mod wasm;

static PANICKED: AtomicBool = AtomicBool::new(false);

/// Halts the CPU between interrupts in an idle loop.
pub fn halt_loop() -> ! {
    loop {
        x86_64::instructions::hlt();
    }
}

/// Disables interrupts and halts the CPU permanently after a fatal fault or panic.
pub fn halt_forever() -> ! {
    x86_interrupts::disable();
    halt_loop();
}

#[no_mangle]
pub extern "C" fn kernel_main(start_info_addr: u64) -> ! {
    println!("Hello from ring0 (Ember microVM unikernel)");

    gdt::init();
    println!("[BOOT] GDT initialized");

    interrupts::init_idt();
    println!("[BOOT] IDT initialized");

    #[cfg(feature = "selftest")]
    {
        x86_interrupts::int3();
        println!("[BOOT] Returned cleanly from int3 breakpoint");
    }

    let pvh_info = unsafe { pvh::PvhBootInfo::parse(start_info_addr) }
        .expect("failed to parse PVH hvm_start_info");
    println!(
        "[PVH] magic={:#x} version={} memmap_entries={}",
        pvh_info.magic,
        pvh_info.version,
        pvh_info.memmap.len()
    );
    println!("[PVH] cmdline = \"{}\"", pvh_info.cmdline);

    let runtime_cfg = config::parse_from_cmdline(pvh_info.cmdline);
    config::init(runtime_cfg);
    println!(
        "[CFG] ip={}.{}.{}.{}/{} gw={}.{}.{}.{} http_port={} timeout_ms={} shutdown={} panic_reboot={} (source={})",
        runtime_cfg.ipv4[0],
        runtime_cfg.ipv4[1],
        runtime_cfg.ipv4[2],
        runtime_cfg.ipv4[3],
        runtime_cfg.prefix_len,
        runtime_cfg.gateway[0],
        runtime_cfg.gateway[1],
        runtime_cfg.gateway[2],
        runtime_cfg.gateway[3],
        runtime_cfg.http_port,
        runtime_cfg.http_timeout_ms,
        if runtime_cfg.allow_shutdown { "on" } else { "off" },
        if runtime_cfg.panic_reboot { "on" } else { "off" },
        runtime_cfg.source.as_str()
    );

    memory::print_memory_summary(pvh_info.memmap);

    // Physical memory [0, 4 GiB) is identity-mapped at virtual offset 0 by `_pvh_start`.
    let mut mapper = unsafe { memory::init(VirtAddr::new(0)) };
    let mut frame_allocator =
        unsafe { memory::PvhFrameAllocator::init(pvh_info.memmap, pvh_info.metadata_end) };
    time::init();
    println!(
        "[MEM] Frame allocator start: {:#x}",
        frame_allocator.min_allocatable_addr()
    );

    let t_wx = time::now_us();
    let guard_range = boot::boot_stack_guard_range();
    let wx = memory::enforce_wx_permissions(guard_range, &mut frame_allocator)
        .expect("failed to enforce W^X permissions");
    let wx_us = time::now_us().saturating_sub(t_wx);
    println!(
        "[MEM] W^X enforced (EFER.NXE=1, CR0.WP=1): text={}p R+X, rodata={}p R+NX, data={}p R+W+NX",
        wx.rx_pages, wx.ro_nx_pages, wx.rw_nx_pages
    );
    let (guard_start, guard_end) = guard_range;
    println!(
        "[MEM] Boot stack guard page unmapped at {:#x}..{:#x}",
        guard_start, guard_end
    );

    #[cfg(feature = "guard-page-test")]
    trigger_guard_page_overflow();

    #[cfg(feature = "panic-test")]
    trigger_panic_test();

    let t_heap = time::now_us();
    allocator::init_heap(&mut mapper, &mut frame_allocator).expect("heap initialization failed");
    let heap_us = time::now_us().saturating_sub(t_heap);

    #[cfg(feature = "wx-test")]
    run_wx_test(pvh_info.cmdline);
    memory::init_global_frame_allocator(frame_allocator);
    println!(
        "[HEAP] Initialized {} KiB at {:#x}",
        allocator::HEAP_SIZE / 1024,
        allocator::HEAP_START
    );

    #[cfg(feature = "selftest")]
    run_heap_selftest();

    let t_virtio = time::now_us();
    let devices = virtio::probe_and_init_devices(pvh_info.cmdline);
    let net_irq = devices.net_irq;
    assert!(devices.net_mmio_base != 0, "virtio-net MMIO base missing");
    let mut virtio_blk = devices.blk.expect("virtio-blk device missing");
    let virtio_net = devices.net.expect("virtio-net device missing");
    let virtio_rng = devices.rng;
    let virtio_us = time::now_us().saturating_sub(t_virtio);

    rng::init(virtio_rng);

    let t_initfs = time::now_us();
    initfs::mount(&mut virtio_blk);
    let initfs_us = time::now_us().saturating_sub(t_initfs);

    let t_wasm = time::now_us();
    wasm::init_from_initfs();
    let wasm_us = time::now_us().saturating_sub(t_wasm);

    // Reset DMA stats after heap-backed virtio-blk reads so networking stats prove 0 bounce copies.
    virtio::reset_dma_stats();
    let t_net = time::now_us();
    net::init_stack(virtio_net, &runtime_cfg);
    let net_us = time::now_us().saturating_sub(t_net);

    #[cfg(feature = "selftest")]
    net::run_ping_test(&runtime_cfg);

    let mut exec = executor::Executor::new();
    #[cfg(feature = "selftest")]
    run_async_selftest(&mut exec);

    let t_apic = time::now_us();
    let apic_info = apic::init();
    // Clear any pre-IRQ VirtIO status (e.g., from selftest ping) before edge-triggered routing.
    let _ = virtio::ack_net_interrupt_from_isr();
    apic::route_ioapic_irq(net_irq, apic::VIRTIO_NET_VECTOR, apic_info.lapic_id);
    let apic_us = time::now_us().saturating_sub(t_apic);
    println!(
        "[APIC] LAPIC@{:#x} (id={}, ver={:#x}) + IOAPIC@{:#x} ready (virtio-net gsi={} -> vec={:#x}, tickless timer -> vec={:#x})",
        apic_info.lapic_base,
        apic_info.lapic_id,
        apic_info.lapic_version,
        apic_info.ioapic_base,
        net_irq,
        apic::VIRTIO_NET_VECTOR,
        apic::LAPIC_TIMER_VECTOR
    );
    x86_interrupts::enable();

    println!(
        "[BOOT] Stage timings (us): wx={} heap={} virtio={} initfs={} wasm={} net={} apic={}",
        wx_us, heap_us, virtio_us, initfs_us, wasm_us, net_us, apic_us
    );
    http::spawn_server(&mut exec, &runtime_cfg);
    exec.run_forever_with(net::poll);
}

#[cfg(feature = "selftest")]
fn run_heap_selftest() {
    let heap_value = Box::new(42u64);
    println!("[HEAP] Box<u64> = {} at {:p}", *heap_value, heap_value);

    let mut numbers = Vec::with_capacity(500);
    for i in 0..500usize {
        numbers.push(i);
    }
    let sum: usize = numbers.iter().sum();
    assert_eq!(sum, 499 * 500 / 2);
    println!("[HEAP] Vec<usize> len={} sum={}", numbers.len(), sum);

    let greeting: String = format!("Ember microVM heap ready ({} bytes)", allocator::HEAP_SIZE);
    println!("[HEAP] String = \"{}\"", greeting);

    // Quick slab reuse check (black_box prevents release builds from eliding Box allocations).
    for _ in 0..8 {
        let slab_box = core::hint::black_box(Box::new([0u64; 8]));
        drop(core::hint::black_box(slab_box));
    }
    let alloc_stats = allocator::stats();
    assert!(alloc_stats.slab_allocs > 0 && alloc_stats.slab_deallocs > 0);
    println!(
        "[HEAP] Hybrid slab+fallback tests passed (slab_allocs={}, slab_deallocs={}, fallback_allocs={})",
        alloc_stats.slab_allocs, alloc_stats.slab_deallocs, alloc_stats.fallback_allocs
    );
}

#[cfg(feature = "selftest")]
fn run_async_selftest(exec: &mut executor::Executor) {
    let completed = Arc::new(AtomicUsize::new(0));
    let timer_10ms_done = Arc::new(AtomicBool::new(false));

    let c1 = Arc::clone(&completed);
    exec.spawn(async move {
        for step in 1..=3 {
            executor::yield_now().await;
            println!("[ASYNC] task=yield step={}", step);
        }
        c1.fetch_add(1, Ordering::Relaxed);
    });

    let c2 = Arc::clone(&completed);
    let t10_done_check = Arc::clone(&timer_10ms_done);
    exec.spawn(async move {
        println!("[ASYNC] task=timer_30ms started at {}ms", time::now_ms());
        time::sleep_ms(30).await;
        assert!(
            t10_done_check.load(Ordering::Acquire),
            "expected timer_10ms to complete before timer_30ms"
        );
        println!("[ASYNC] task=timer_30ms woke at {}ms", time::now_ms());
        time::sleep_ms(20).await;
        println!("[ASYNC] task=timer_30ms completed at {}ms", time::now_ms());
        c2.fetch_add(1, Ordering::Relaxed);
    });

    let c3 = Arc::clone(&completed);
    let t10_done = Arc::clone(&timer_10ms_done);
    exec.spawn(async move {
        println!("[ASYNC] task=timer_10ms started at {}ms", time::now_ms());
        time::sleep_ms(10).await;
        t10_done.store(true, Ordering::Release);
        println!(
            "[ASYNC] task=timer_10ms woke at {}ms (finished before timer_30ms)",
            time::now_ms()
        );
        c3.fetch_add(1, Ordering::Relaxed);
    });

    exec.run_until_complete();
    assert_eq!(completed.load(Ordering::Relaxed), 3);
    assert!(timer_10ms_done.load(Ordering::Acquire));
    println!("[ASYNC] Phase 3A intrusive executor tests passed (3/3 tasks completed)");
}

#[cfg(feature = "guard-page-test")]
#[inline(never)]
fn trigger_guard_page_overflow() {
    println!("[TEST] Triggering intentional boot stack overflow into guard page...");

    #[inline(never)]
    fn recurse_stack(depth: usize) -> usize {
        if depth == 100_000 {
            return 0;
        }
        // 1 KiB per frame prevents jumping over the 4 KiB guard page in a single step.
        let mut chunk = [0u8; 1024];
        unsafe { core::ptr::write_volatile(&mut chunk[0], depth as u8) };
        core::hint::black_box(&chunk);
        let child = core::hint::black_box(recurse_stack(depth + 1));
        unsafe { core::ptr::read_volatile(&chunk[0]) as usize }.wrapping_add(child)
    }

    let _ = core::hint::black_box(recurse_stack(0));
    halt_forever();
}

#[cfg(feature = "wx-test")]
#[inline(never)]
fn run_wx_test(cmdline: &str) {
    static WX_RO_PROBE: [u8; 8] = *b"EMBER_RO";

    if cmdline.contains("ember.wx_test=rodata") {
        println!("[TEST] Triggering intentional write to read-only .rodata...");
        let ro_addr = core::hint::black_box(WX_RO_PROBE.as_ptr() as usize);
        let ro_ptr = ro_addr as *mut u8;
        unsafe {
            core::ptr::write_volatile(ro_ptr, b'X');
        }
        halt_forever();
    }

    if cmdline.contains("ember.wx_test=nx") {
        println!("[TEST] Triggering intentional execution from non-executable heap...");
        let code = Box::new([0xC3u8, 0x90, 0x90, 0x90]); // ret; nop; nop; nop
        let code_addr = core::hint::black_box(Box::into_raw(code) as usize);
        let fn_ptr: extern "C" fn() = unsafe { core::mem::transmute(code_addr) };
        fn_ptr();
        halt_forever();
    }
}

#[cfg(feature = "panic-test")]
#[inline(never)]
fn trigger_panic_test() {
    println!("[TEST] Triggering intentional panic to verify panic=1 microVM exit...");
    panic!("intentional panic=1 self-exit test");
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    x86_interrupts::disable();

    if PANICKED.swap(true, Ordering::SeqCst) {
        halt_forever();
    }

    // SAFETY: Sound here because Ember runs single-core with interrupts disabled,
    // guarded against re-entrancy by PANICKED (AtomicBool), and exits/halts below,
    // preventing a deadlock if the panic fired while SERIAL1 was locked.
    unsafe {
        serial::SERIAL1.force_unlock();
    }
    let _ = writeln!(serial::SERIAL1.lock(), "[KERNEL PANIC] {info}");

    if config::try_get().is_some_and(|cfg| cfg.panic_reboot) {
        power::shutdown_vm("kernel_panic");
    }

    serial::flush();
    halt_forever();
}
