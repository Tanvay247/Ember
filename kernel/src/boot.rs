use core::arch::global_asm;

const GUARD_PAGE_SIZE: usize = 4096;
const BOOT_STACK_SIZE: usize = 512 * 1024;

#[repr(C, align(4096))]
struct PageTableStorage([u64; 512]);

#[repr(C, align(4096))]
struct BootStackRegion {
    guard: [u8; GUARD_PAGE_SIZE],
    stack: [u8; BOOT_STACK_SIZE],
}

#[no_mangle]
static mut BOOT_PML4: PageTableStorage = PageTableStorage([0; 512]);

#[no_mangle]
static mut BOOT_PDPT: PageTableStorage = PageTableStorage([0; 512]);

#[no_mangle]
static mut BOOT_PD: [PageTableStorage; 4] = [
    PageTableStorage([0; 512]),
    PageTableStorage([0; 512]),
    PageTableStorage([0; 512]),
    PageTableStorage([0; 512]),
];

#[no_mangle]
static mut BOOT_STACK: BootStackRegion = BootStackRegion {
    guard: [0; GUARD_PAGE_SIZE],
    stack: [0; BOOT_STACK_SIZE],
};

/// Returns `(guard_start, guard_end)` for the 4 KiB guard page directly below the boot stack.
pub fn boot_stack_guard_range() -> (u64, u64) {
    let start = unsafe { core::ptr::addr_of!(BOOT_STACK.guard) as u64 };
    (start, start + GUARD_PAGE_SIZE as u64)
}

/// Returns `(stack_bottom, stack_top)` for the 512 KiB usable boot stack.
#[allow(dead_code)]
pub fn boot_stack_range() -> (u64, u64) {
    let bottom = unsafe { core::ptr::addr_of!(BOOT_STACK.stack) as u64 };
    (bottom, bottom + BOOT_STACK_SIZE as u64)
}

global_asm!(
    r#"
    .section .note.Xen, "a", @note
    .balign 4
    .long 4                     // n_namesz: "Xen\0"
    .long 4                     // n_descsz: 32-bit entry pointer
    .long 18                    // n_type: XEN_ELFNOTE_PHYS32_ENTRY
    .asciz "Xen"
    .balign 4
    .long _pvh_start

    .section .rodata
    .balign 8
    BOOT_GDT:
        .quad 0x0000000000000000 // Null descriptor (0x00)
        .quad 0x00AF9A000000FFFF // 64-bit kernel code segment (0x08)
        .quad 0x00CF92000000FFFF // 64-bit kernel data segment (0x10)
    BOOT_GDT_END:

    .balign 4
    BOOT_GDT_PTR:
        .word BOOT_GDT_END - BOOT_GDT - 1
        .long BOOT_GDT

    .section .boot, "ax", @progbits
    .code32
    .global _pvh_start
    _pvh_start:
        cli
        cld

        // Preserve EBX (physical address of hvm_start_info) across .bss zeroing & paging setup.
        mov ebp, ebx

        // Zero .bss so BOOT_PML4, BOOT_PDPT, BOOT_PD, BOOT_STACK, and kernel statics start clean.
        mov edi, offset __bss_start
        mov ecx, offset __bss_end
        sub ecx, edi
        xor eax, eax
        shr ecx, 2
        rep stosd

        // Initialize a valid 32-bit stack pointer at the top of BOOT_STACK before any push/retf.
        // Firecracker strictly follows the PVH ABI and enters _pvh_start with ESP = 0.
        mov esp, offset BOOT_STACK + {guard_size} + {stack_size}

        // PML4[0] -> BOOT_PDPT | PRESENT | WRITABLE (0x03)
        mov eax, offset BOOT_PDPT
        or eax, 0x03
        mov dword ptr [BOOT_PML4], eax

        // PDPT[0..4] -> BOOT_PD[0..4] | PRESENT | WRITABLE (0x03)
        mov eax, offset BOOT_PD
        or eax, 0x03
        mov edi, offset BOOT_PDPT
        mov ecx, 4
    1:
        mov dword ptr [edi], eax
        add eax, 0x1000
        add edi, 8
        dec ecx
        jnz 1b

        // Identity-map first 4 GiB via 2048 x 2 MiB huge pages (PRESENT | WRITABLE | HUGE_PAGE = 0x83).
        mov eax, 0x83
        mov edi, offset BOOT_PD
        mov ecx, 2048
    2:
        mov dword ptr [edi], eax
        add eax, 0x200000
        add edi, 8
        dec ecx
        jnz 2b

        // Enable PAE (CR4.PAE = 1 << 5)
        mov eax, cr4
        or eax, 1 << 5
        mov cr4, eax

        // Load PML4 physical base into CR3
        mov eax, offset BOOT_PML4
        mov cr3, eax

        // Enable Long Mode (IA32_EFER.LME = 1 << 8)
        mov ecx, 0xC0000080
        rdmsr
        or eax, 1 << 8
        wrmsr

        // Enable Paging (CR0.PG = 1 << 31) and Protection (CR0.PE = 1 << 0), and clear CD/NW.
        mov eax, cr0
        or eax, (1 << 31) | (1 << 0)
        and eax, 0x9FFFFFFF
        mov cr0, eax

        // Load minimal 64-bit GDT and far-jump into 64-bit code segment (0x08)
        lgdt [BOOT_GDT_PTR]
        mov eax, offset _start64
        push 0x08
        push eax
        retf

    .code64
    _start64:
        mov ax, 0x10
        mov ds, ax
        mov es, ax
        mov ss, ax
        xor eax, eax
        mov fs, ax
        mov gs, ax

        // Set 16-byte-aligned top of 512 KiB usable boot stack above the 4 KiB guard page.
        mov rsp, offset BOOT_STACK + {guard_size} + {stack_size}

        // First argument (RDI): zero-extended physical address of hvm_start_info.
        mov edi, ebp
        call kernel_main

    3:
        cli
        hlt
        jmp 3b
    "#,
    guard_size = const GUARD_PAGE_SIZE,
    stack_size = const BOOT_STACK_SIZE,
);
