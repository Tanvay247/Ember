ENTRY(_pvh_start)

PHDRS
{
    text   PT_LOAD FLAGS(5); /* R | X */
    rodata PT_LOAD FLAGS(4); /* R */
    data   PT_LOAD FLAGS(6); /* R | W */
    note   PT_NOTE FLAGS(4); /* R */
}

SECTIONS
{
    . = 0x100000;
    __kernel_start = .;
    __text_start = .;

    .boot ALIGN(4K) : {
        KEEP(*(.boot))
        KEEP(*(.boot.*))
    } :text

    .text ALIGN(4K) : {
        *(.text .text.*)
    } :text

    . = ALIGN(4K);
    __text_end = .;

    __rodata_start = .;
    .rodata ALIGN(4K) : {
        *(.rodata .rodata.*)
    } :rodata

    .data.rel.ro ALIGN(4K) : {
        *(.data.rel.ro .data.rel.ro.*)
    } :rodata

    .got ALIGN(4K) : {
        *(.got .got.*)
        *(.got.plt .got.plt.*)
    } :rodata

    .note.Xen ALIGN(4) : {
        KEEP(*(.note.Xen))
    } :rodata :note

    . = ALIGN(4K);
    __rodata_end = .;

    __data_start = .;
    .data ALIGN(4K) : {
        *(.data .data.*)
    } :data

    .bss ALIGN(4K) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(8);
        __bss_end = .;
    } :data

    . = ALIGN(4K);
    __kernel_end = .;

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note.GNU-stack*)
        *(.comment*)
    }
}
