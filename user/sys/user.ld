/*
 * A user-mode program: linked at the user window's start (ferrite_abi::IMAGE_START), each
 * segment on pages of its own, so the kernel maps code read and run, constants read only,
 * data read and write (never write and run). The stack and the shared page are the kernel's.
 */
ENTRY(_start);

PHDRS
{
    text PT_LOAD FLAGS(5);   /* R X */
    rodata PT_LOAD FLAGS(4); /* R */
    data PT_LOAD FLAGS(6);   /* R W */
}

SECTIONS
{
    . = 0x20000000;
    .text : ALIGN(4096)
    {
        KEEP(*(.text.start));
        *(.text .text.*);
    } :text

    .rodata : ALIGN(4096)
    {
        *(.rodata .rodata.*);
    } :rodata

    /* (panic = "abort": unwinding tables only for what the prebuilt core carries) */
    .ARM.exidx : { *(.ARM.exidx .ARM.exidx.* .gnu.linkonce.armexidx.*) } :rodata

    /* (on a page of its own even when .data is empty: .bss starts there then) */
    . = ALIGN(4096);
    .data :
    {
        *(.data .data.*);
    } :data

    .bss (NOLOAD) : ALIGN(4)
    {
        *(.bss .bss.*);
        *(COMMON);
    } :data

    /DISCARD/ : { *(.ARM.extab .ARM.extab.*) }
}
