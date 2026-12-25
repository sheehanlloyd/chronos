/*
 * bench_long.c - long benchmark fixture.
 *
 * One bounded loop whose length is fixed at compile time. With the
 * default BENCH_LONG_ITERS the marked region runs a few hundred thousand
 * instructions at -O0 on AArch64, far below the recorder's step budget.
 *
 * Lines carrying a "BENCH: <name>" comment are the places the benchmark
 * harness uses, found by scanning for the comment:
 *
 *   start   reached once, before the loop
 *   dense   reached on every iteration (BENCH_LONG_ITERS times)
 *   sparse  reached once every BENCH_SPARSE_EVERY iterations
 *   end     reached once; recordings stop here, before any output
 *
 * No input, no clock, no randomness. The program checks its own result
 * and exits non-zero if it is wrong.
 */
#include <stdint.h>
#include <stdio.h>

#define BENCH_LONG_ITERS 16384u
#define BENCH_SPARSE_EVERY 2048u

/* Number of the most recently passed marker line. */
volatile uint32_t bench_marker = 0;

int main(void) {
    uint64_t acc = 1;
    uint32_t sparse_hits = 0;

    bench_marker = 1; /* BENCH: start */
    for (uint32_t i = 0; i < BENCH_LONG_ITERS; i++) {
        acc = acc * 6364136223846793005ULL + i; /* BENCH: dense */
        if ((i & (BENCH_SPARSE_EVERY - 1u)) == 0u) {
            sparse_hits++; /* BENCH: sparse */
        }
    }
    if (acc != 17985641053155811329ULL || sparse_hits != BENCH_LONG_ITERS / BENCH_SPARSE_EVERY) {
        return 100;
    }
    bench_marker = 2; /* BENCH: end */

    printf("bench_long acc=%llu sparse_hits=%u\n", (unsigned long long)acc,
           (unsigned)sparse_hits);
    return 0;
}
