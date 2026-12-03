/*
 * ORIGIN is the link address: SBOOT starts a kernel there, and uart_boot
 * starts an image at its stage (0x50000000), which moves itself down here.
 *
 * The phone has 2 GiB of DRAM; the ATAGS give 0x40000000..0xBFD00000 (the
 * top 3 MiB are the secure world's; the HAL's MMU leaves them unmapped). As
 * on the tablet: 40 MiB for the image, .bss and the cores' stacks (link.x
 * keeps eight cores' blocks), then the heap over the rest. The heap overlaps
 * uart_boot's stage, the stock kernel's `sec_log` (0x46000000) and SBOOT's
 * framebuffer (0x67000000): the image has moved itself before heap::init
 * runs, nothing of Linux runs, and the display is set up with buffers of
 * our own.
 */
MEMORY
{
    RAM : ORIGIN = 0x40008000, LENGTH = 0x7FBF8000
}

/*
 * (RAM ends a MiB short of the ATAGS' 0xBFD00000: the HAL's `pstore` keeps
 * its record there across a restart.)
 */

__heap_size = 1900M;

/*
 * (96 MiB of .bss are the GPU's own memory, `gpu_hw.rs`: it must be in
 * DRAM's first GiB, which the heap's blocks needn't be.)
 *
 * Each core's SVC stack (the code's; link.x's default is 16K): FreeType
 * (crates/text) rasterizes with a few KiB of cells and the auto-hinter's
 * tables on the stack, as on the tablet.
 */
__svc_stack_size = 256K;
