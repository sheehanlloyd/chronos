#include <stdint.h>
#include <stdio.h>

static inline uint64_t read_cntvct(void) {
    uint64_t val;
    __asm__ volatile("mrs %0, cntvct_el0" : "=r"(val));
    return val;
}

int main(void) {
    uint64_t val = read_cntvct();
    printf("cntvct_el0 = %llu\n", (unsigned long long)val);
    return 0;
}
