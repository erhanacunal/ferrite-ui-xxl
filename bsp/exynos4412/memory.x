/*
 * ORIGIN is the load address U-Boot and uart_boot start images at (the image
 * moves itself down here from where it was started).
 *
 * The board has 1 GiB of DRAM (0x40000000..0x80000000; the MMU maps nothing
 * above it). As in ferrite-ui-xl: 40 MiB for the image, .bss and the four
 * cores' stacks, then a 960 MiB heap. RAM ends at 0x7E808000, leaving the top
 * ~24 MiB unused (the secure world usually reserves the last MiB). The heap
 * may overlap uart_boot's staging area at 0x50000000: the image has moved
 * itself before heap::init runs.
 */
MEMORY
{
    RAM : ORIGIN = 0x40008000, LENGTH = 1000M
}

__heap_size = 960M;

/*
 * Each core's SVC stack (the code's; link.x's default is 16K): FreeType
 * (crates/text) rasterizes with a few KiB of cells and the auto-hinter's
 * tables on the stack, and 16K overflowed into .bss below it (ferrite_text's
 * glyph cache was the first victim). 4 x 256K comes out of the image's 40M.
 */
__svc_stack_size = 256K;
