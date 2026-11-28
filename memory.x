/* The application starts at Flash address 0 and owns the Flash up to the settings page. */
MEMORY
{
    FLASH (rx) : ORIGIN = 0x00000000, LENGTH = 0x2F000
    SETTINGS (r) : ORIGIN = 0x0002F000, LENGTH = 4K
    RAM (rwx) : ORIGIN = 0x20000000, LENGTH = 128K
}

REGION_ALIAS("REGION_TEXT", FLASH);
REGION_ALIAS("REGION_RODATA", FLASH);
REGION_ALIAS("REGION_DATA", RAM);
REGION_ALIAS("REGION_BSS", RAM);
REGION_ALIAS("REGION_HEAP", RAM);
REGION_ALIAS("REGION_STACK", RAM);

/* Measured worst-case stack use is 4388 bytes; 16 KiB is 3.7 times that. */
PROVIDE(_hart_stack_size = 16K);
ASSERT(_start == ORIGIN(FLASH), "application entry must be at Flash address 0");
ASSERT(_stack_start - _stack_end >= _hart_stack_size, "less than 16 KiB stack headroom");
