MEMORY
{
  F (rx) : ORIGIN = 0x08000000, LENGTH = 512K
  R (rwx) : ORIGIN = 0x20000000, LENGTH = 128K
}
SECTIONS
{
  .text : { *(.text*) } > F
  .rodata : { *(.rodata*) } > F
  .data : { *(.data*) } > R AT> F
  .bss (NOLOAD) : { *(.bss*) *(COMMON) } > R
  /DISCARD/ : { *(.ARM.exidx*) }
}
