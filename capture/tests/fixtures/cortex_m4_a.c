/* 回归测试固件：zig cc -target thumb-freestanding-eabi -mcpu=cortex_m4 -Os -g -fno-lto -nostdlib -T cortex_m4.ld */
#include <stdint.h>
const uint32_t table[4096] = {1, 2, 3}; /* 16 KB 只读常量，只应占 Flash */
volatile uint8_t flag;
volatile uint32_t motor_speed_limit_max = 7;
volatile uint32_t big[256];
static volatile uint32_t dup_state = 1;
void other(void);
void _start(void) {
    flag = (uint8_t)table[flag];
    dup_state += motor_speed_limit_max;
    big[flag] = dup_state;
    other();
    for (;;) {}
}
