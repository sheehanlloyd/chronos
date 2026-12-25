/*
 * obs_state.c - self-checking observation fixture.
 *
 * A small deterministic, single-threaded program whose state at every
 * "named point" is known in advance. Tests record it, stop at the named
 * points and compare what the debugger reports against the table in
 * tests/fixtures/obs_state.expect.json.
 *
 * Conventions the tests rely on:
 *
 *  - A named point is a source line that carries a "POINT: <name>" comment.
 *    Tests find line numbers by scanning for that comment, never by
 *    hardcoding them.
 *  - The expected values of a point are the values that hold when
 *    execution ARRIVES at the marked line, before the line itself runs.
 *    The marked line only stores the point's id into `obs_marker`, so
 *    `obs_marker` still holds the id of the previous point on arrival.
 *  - The register/flag points live in `obs_probe`, a hand-written leaf
 *    function (AArch64 only). Each `obs_probe_*` symbol labels the
 *    instruction right after a flag-setting instruction, so the register
 *    and NZCV values at that address do not depend on compiler output.
 *  - The program checks its own state and exits with a distinct code
 *    (100 and up) if anything is off; a clean run exits 0.
 *  - There is no input, no clock, no randomness, no threads and no
 *    signals. The only output is one line printed after the last named
 *    point ("end"), which is where recordings are expected to stop.
 *
 * Building with -DOBS_TRACE makes every named point also print the state
 * it sees. That build exists only to cross-check the expectation table
 * against a real run; it is not meant to be recorded.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

#define OBS_LOOP_ITERS 48u

struct obs_node {
    uint32_t id;
    int32_t delta;
    uint64_t acc;
};

/* The observed global. */
uint64_t obs_global = 7;

/* Id of the most recently passed named point. */
volatile uint32_t obs_marker = 0;

#ifdef OBS_TRACE
static void obs_trace(uint32_t id, uint64_t global, uint32_t local,
                      const struct obs_node *node, int have_i, uint32_t i) {
    printf("POINT %u obs_marker=%u obs_global=%llu obs_local=%u", id,
           (unsigned)obs_marker, (unsigned long long)global, (unsigned)local);
    if (node != NULL) {
        printf(" node->id=%u node->delta=%d node->acc=%llu", (unsigned)node->id,
               (int)node->delta, (unsigned long long)node->acc);
    }
    if (have_i) {
        printf(" i=%u", (unsigned)i);
    }
    printf("\n");
}
#define OBS_POINT(id) \
    do { obs_trace((id), obs_global, obs_local, node, 0, 0); obs_marker = (id); } while (0)
#define OBS_POINT_I(id) \
    do { obs_trace((id), obs_global, obs_local, node, 1, i); obs_marker = (id); } while (0)
#else
#define OBS_POINT(id) obs_marker = (id)
#define OBS_POINT_I(id) obs_marker = (id)
#endif

/*
 * obs_probe: register and flag observation points.
 *
 * Only x0 and the caller-saved scratch registers x9-x15 are touched, and
 * nothing is read from or written to memory. After each flag-setting
 * instruction there is a global label; the values listed are what holds
 * when the program counter equals that label.
 *
 *   label            x9                   x10       x11                  N Z C V
 *   obs_probe_z      5                    5         -                    0 1 1 0
 *   obs_probe_n      3                    5         -                    1 0 0 0
 *   obs_probe_c      7                    5         -                    0 0 1 0
 *   obs_probe_v      0x7fffffffffffffff   1         0x8000000000000000   1 0 0 1
 *   obs_probe_const  0x1122334455667788   0xc0ffee  -                    1 0 0 1
 *
 * (obs_probe_const sets no flags, so the flags of obs_probe_v carry over.)
 *
 * After each label the four flags are folded into a nibble (N=8, Z=4,
 * C=2, V=1) with cset, which leaves the flags untouched, and packed into
 * x0. The return value is therefore fixed:
 *
 *   0x6 | 0x8 << 4 | 0x2 << 8 | 0x9 << 12 | 0xc0ffee << 16 = 0xc0ffee9286
 *
 * and main() checks it, so the fixture notices wrong flags by itself.
 */
#define OBS_PROBE_RESULT 0xc0ffee9286ULL

#ifdef __aarch64__
uint64_t obs_probe(void);
__asm__(
    "    .text\n"
    "    .macro obs_pack_flags shift\n"
    "    cset    x12, mi\n"
    "    cset    x13, eq\n"
    "    cset    x14, cs\n"
    "    cset    x15, vs\n"
    "    lsl     x12, x12, #3\n"
    "    orr     x12, x12, x13, lsl #2\n"
    "    orr     x12, x12, x14, lsl #1\n"
    "    orr     x12, x12, x15\n"
    "    orr     x0, x0, x12, lsl #\\shift\n"
    "    .endm\n"
    "    .balign 4\n"
    "    .global obs_probe\n"
    "    .type   obs_probe, %function\n"
    "obs_probe:\n"
    "    .cfi_startproc\n"
    "    mov     x0, #0\n"
    /* Z: 5 - 5 == 0, no borrow */
    "    mov     x9, #5\n"
    "    mov     x10, #5\n"
    "    cmp     x9, x10\n"
    "    .global obs_probe_z\n"
    "obs_probe_z:\n"
    "    obs_pack_flags 0\n"
    /* N: 3 - 5 is negative and borrows */
    "    mov     x9, #3\n"
    "    cmp     x9, x10\n"
    "    .global obs_probe_n\n"
    "obs_probe_n:\n"
    "    obs_pack_flags 4\n"
    /* C: 7 - 5 is positive, no borrow */
    "    mov     x9, #7\n"
    "    cmp     x9, x10\n"
    "    .global obs_probe_c\n"
    "obs_probe_c:\n"
    "    obs_pack_flags 8\n"
    /* V: INT64_MAX + 1 overflows the signed range (defined for adds) */
    "    mov     x9, #0x7fffffffffffffff\n"
    "    mov     x10, #1\n"
    "    adds    x11, x9, x10\n"
    "    .global obs_probe_v\n"
    "obs_probe_v:\n"
    "    obs_pack_flags 12\n"
    /* Known constants in known registers */
    "    mov     x9, #0x7788\n"
    "    movk    x9, #0x5566, lsl #16\n"
    "    movk    x9, #0x3344, lsl #32\n"
    "    movk    x9, #0x1122, lsl #48\n"
    "    mov     x10, #0xffee\n"
    "    movk    x10, #0xc0, lsl #16\n"
    "    .global obs_probe_const\n"
    "obs_probe_const:\n"
    "    add     x0, x0, x10, lsl #16\n"
    "    ret\n"
    "    .cfi_endproc\n"
    "    .size   obs_probe, .-obs_probe\n");
#else
/* Other architectures have no probe; keep the portable logic checkable. */
static uint64_t obs_probe(void) { return OBS_PROBE_RESULT; }
#endif

int main(void) {
    uint32_t obs_local = 3;
    struct obs_node *node = NULL;
    uint64_t probe = 0;
    int64_t checked = 0;

    OBS_POINT(1); /* POINT: start */

    node = malloc(sizeof *node);
    if (node == NULL) {
        return 100;
    }
    node->id = 1;
    node->delta = -5;
    node->acc = 0x1000;
    OBS_POINT(2); /* POINT: heap_ready */

    obs_global += 35;
    OBS_POINT(3); /* POINT: global_updated */

    obs_local = obs_local * 9u + 1u;
    OBS_POINT(4); /* POINT: local_updated */

    node->id += 1;
    node->delta -= 2;
    node->acc ^= 0xff;
    OBS_POINT(5); /* POINT: heap_updated */

    for (uint32_t i = 0; i < OBS_LOOP_ITERS; i++) {
        OBS_POINT_I(6); /* POINT: loop_body */
        obs_global = obs_global * 6364136223846793005ULL + i;
        obs_local = (obs_local ^ (uint32_t)(obs_global >> 33)) + i;
        node->id = i + 10u;
        node->delta = (int32_t)i - 20;
        node->acc += obs_local;
    }
    OBS_POINT(7); /* POINT: loop_done */

    /* A signed overflow detected without undefined behaviour. */
    if (!__builtin_add_overflow(INT64_MAX, (int64_t)node->id, &checked)) {
        return 101;
    }
    obs_global ^= (uint64_t)checked;
    OBS_POINT(8); /* POINT: overflow_checked */

    probe = obs_probe();
    if (probe != OBS_PROBE_RESULT) {
        return 102;
    }
    obs_local += (uint32_t)(probe & 0xffu);
    OBS_POINT(9); /* POINT: probe_done */

    if (obs_global != 1756462706745837610ULL) {
        return 103;
    }
    if (obs_local != 704391384u) {
        return 104;
    }
    if (node->id != 57u || node->delta != 27 || node->acc != 50967660832ULL) {
        return 105;
    }
    OBS_POINT(10); /* POINT: end */

    free(node);
    printf("obs_state ok\n");
    return 0;
}
