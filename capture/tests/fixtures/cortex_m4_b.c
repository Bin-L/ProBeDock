#include <stdint.h>
static volatile uint32_t dup_state = 2; /* 与 cortex_m4_a.c 中的 static 同名 */
void other(void) { dup_state++; }
