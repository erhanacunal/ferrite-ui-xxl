/*
 * ORIGIN is the load address U-Boot and uart_boot start images at (see the
 * HAL's hello_world/memory.x). The image, .bss and the four cores' stacks
 * take well under 8 MiB; the heap follows, 1 GiB, ending at 0x80808000,
 * below the end of DRAM at 0xBEA00000.
 */
MEMORY
{
    RAM : ORIGIN = 0x40008000, LENGTH = 1032M
}

__heap_size = 1024M;
