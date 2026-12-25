/*
 * bench_short.c - short benchmark fixture (a few hundred instructions).
 *
 * Lines carrying a "BENCH: <name>" comment are the places the benchmark
 * harness uses, found by scanning for the comment:
 *
 *   start   reached once, before the loop
 *   dense   reached on every loop iteration (BENCH_SHORT_ITERS times)
 *   sparse  reached once, after the loop
 *   end     reached once; recordings stop here, before any output
 *
 * No input, no clock, no randomness. The program checks its own result
 * and exits non-zero if it is wrong.
 */
#include <stdint.h>
#include <stdio.h>

#define BENCH_SHORT_ITERS 16u

/* Number of the most recently passed marker line. */
volatile uint32_t bench_marker = 0;

int main(void) {
    uint64_t acc = 1;

    bench_marker = 1; /* BENCH: start */
    for (uint32_t i = 0; i < BENCH_SHORT_ITERS; i++) {
        acc = acc * 31u + i; /* BENCH: dense */
    }
    bench_marker = 2; /* BENCH: sparse */
    if (acc != 9253862405722754569ULL) {
        return 100;
    }
    bench_marker = 3; /* BENCH: end */

    printf("bench_short acc=%llu\n", (unsigned long long)acc);
    return 0;
}
