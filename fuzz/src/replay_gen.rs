//! The replay-class generator: programs the recorder is meant to support,
//! together with the outcome each one must have.
//!
//! Unlike the smoke generator in the crate root, everything emitted here
//! is controlled and bounded:
//!
//! - arithmetic is on unsigned types or goes through the checked
//!   `__builtin_*_overflow` operations, so there is no undefined behaviour;
//! - loops and recursion have small constant bounds;
//! - array indices are reduced modulo the array length;
//! - heap blocks are small, fixed-size, fully initialised before use and
//!   never touched after `free`;
//! - there is no input, no clock call and no randomness. The only
//!   nondeterministic thing a program may do is read the generic timer
//!   directly (`mrs cntvct_el0`), and that value is parked in a global and
//!   never reaches the checksum;
//! - nothing is printed until the last marked line has been passed.
//!
//! The generator runs every program in its head while writing it: the
//! checksum `chk` is tracked through each snippet with the same wrapping
//! arithmetic the C code performs. That gives the expected value of `chk`
//! at a few marked lines, the final value, the exit code and the single
//! line of output, all known before the program is ever compiled.
//!
//! Output depends only on the seed. All randomness comes from
//! [`SplitMix64`] and all arithmetic is fixed-width, so the same seed
//! yields the same bytes on every platform.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::SplitMix64;

/// File name the generated source is expected to be compiled under; line
/// numbers in [`Mark`] refer to this file.
pub const CASE_SOURCE_NAME: &str = "case.c";

/// Upper bound on the size of a generated source file, in bytes.
pub const MAX_SOURCE_BYTES: usize = 16 * 1024;

/// Upper bound on [`ReplayProgram::est_steps`].
pub const MAX_EST_STEPS: u64 = 120_000;

/// Exit code of a program whose final self-check fails.
pub const EXIT_FINAL_SELF_CHECK: i32 = 100;

/// Exit code base for a failed self-check at a marked line: the first
/// mark exits with 101, the second with 102, and so on.
pub const EXIT_MARK_SELF_CHECK_BASE: i32 = 100;

/// Exit code when `malloc` returns NULL.
pub const EXIT_ALLOC_FAILED: i32 = 90;

/// The building blocks a program is assembled from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SnippetKind {
    /// Straight-line unsigned arithmetic, shifts and rotations.
    Arith,
    /// A bounded `for` loop with a data-dependent branch.
    Loop,
    /// Bounded recursion through a static helper function.
    Recursion,
    /// A small stack array with in-range indexing.
    Array,
    /// `malloc`/`free` of small fixed-size blocks.
    Heap,
    /// Checked signed arithmetic (`__builtin_*_overflow`).
    Checked,
    /// A `switch` driven by the checksum inside a bounded loop.
    Switch,
    /// Direct generic-timer reads kept out of the checksum.
    Counter,
}

impl SnippetKind {
    /// Every kind, in a fixed order.
    pub const ALL: [SnippetKind; 8] = [
        SnippetKind::Arith,
        SnippetKind::Loop,
        SnippetKind::Recursion,
        SnippetKind::Array,
        SnippetKind::Heap,
        SnippetKind::Checked,
        SnippetKind::Switch,
        SnippetKind::Counter,
    ];

    /// Short lower-case name for reports.
    pub fn name(self) -> &'static str {
        match self {
            SnippetKind::Arith => "arith",
            SnippetKind::Loop => "loop",
            SnippetKind::Recursion => "recursion",
            SnippetKind::Array => "array",
            SnippetKind::Heap => "heap",
            SnippetKind::Checked => "checked",
            SnippetKind::Switch => "switch",
            SnippetKind::Counter => "counter",
        }
    }
}

/// A marked source line and the value the checksum has on arrival there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    /// Name in the `MARK:` comment (`m1`, `m2`, ..., `final`).
    pub name: String,
    /// 1-based line number in the generated source.
    pub line: u64,
    /// Expression to print (always the local `chk`).
    pub expr: String,
    /// Expected value when execution arrives at the line, before it runs.
    pub value: u64,
}

/// A generated program and everything known about its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayProgram {
    /// The seed the program was generated from.
    pub seed: u64,
    /// Complete C source.
    pub source: String,
    /// Intermediate marks (two to four), in execution order.
    pub marks: Vec<Mark>,
    /// The last mark. A recording is expected to stop on arrival here;
    /// output and exit happen after it.
    pub final_mark: Mark,
    /// Exit code of a correct run (`final checksum & 63`).
    pub exit_code: i32,
    /// Exact stdout of a correct run.
    pub stdout: String,
    /// Kind of each snippet, in program order.
    pub kinds: Vec<SnippetKind>,
    /// Rough static estimate of how many instructions the marked region
    /// executes at `-O0` on AArch64. It is a planning number used to keep
    /// programs small, not a measurement.
    pub est_steps: u64,
}

impl ReplayProgram {
    /// The set of snippet kinds this program contains.
    pub fn kind_set(&self) -> BTreeSet<SnippetKind> {
        self.kinds.iter().copied().collect()
    }

    /// All marks including the final one, in execution order.
    pub fn all_marks(&self) -> impl Iterator<Item = &Mark> {
        self.marks.iter().chain(std::iter::once(&self.final_mark))
    }
}

/// One generated snippet: optional top-level code, the lines to put in
/// `main`, and its share of the step estimate.
struct Snippet {
    kind: SnippetKind,
    top_level: String,
    body: String,
    est_steps: u64,
}

/// Generate the replay-class program for `seed`.
pub fn generate_replay_program(seed: u64) -> ReplayProgram {
    let mut rng = SplitMix64::new(seed);
    let init = rng.next_u64();
    let n_snippets = rng.range(4, 8) as usize;
    let n_marks = rng.range(2, 4).min(n_snippets as u64 - 1) as usize;

    // Run the model through each snippet, remembering the checksum after it.
    let mut chk = init;
    let mut snippets = Vec::with_capacity(n_snippets);
    let mut chk_after = Vec::with_capacity(n_snippets);
    for idx in 0..n_snippets {
        snippets.push(gen_snippet(&mut rng, idx, &mut chk));
        chk_after.push(chk);
    }
    let final_chk = chk;

    // Pick which snippets are followed by a mark (never the last one: the
    // final mark already sits there).
    let mut slots: Vec<usize> = (0..n_snippets - 1).collect();
    for i in (1..slots.len()).rev() {
        let j = rng.range(0, i as u64) as usize;
        slots.swap(i, j);
    }
    let mut mark_after: Vec<usize> = slots.into_iter().take(n_marks).collect();
    mark_after.sort_unstable();

    let mut src = String::new();
    let _ = writeln!(
        src,
        "/* chronos-fuzz replay-class program, seed {seed:#018x} */\n\
         #include <stdint.h>\n\
         #include <stdio.h>\n\
         #include <stdlib.h>\n\
         \n\
         /* Number of the most recently passed mark. */\n\
         volatile uint32_t fz_mark = 0;\n\
         /* Last raw timer value read; deliberately not part of the checksum. */\n\
         volatile uint64_t fz_ticks = 0;\n\
         /* Copy of the final checksum. */\n\
         uint64_t fz_final = 0;\n"
    );
    for s in &snippets {
        src.push_str(&s.top_level);
    }
    let _ = writeln!(
        src,
        "int main(void) {{\n    uint64_t chk = {init:#018x}ULL;\n"
    );

    let mut marks = Vec::with_capacity(n_marks);
    for (idx, s) in snippets.iter().enumerate() {
        src.push_str(&s.body);
        if mark_after.contains(&idx) {
            let number = marks.len() as u64 + 1;
            let value = chk_after[idx];
            let line = next_line(&src);
            let _ = writeln!(
                src,
                "    fz_mark = {number}u; /* MARK: m{number} */\n\
                 \x20   if (chk != {value:#018x}ULL) {{\n\
                 \x20       return {code};\n\
                 \x20   }}\n",
                code = i64::from(EXIT_MARK_SELF_CHECK_BASE) + number as i64
            );
            marks.push(Mark {
                name: format!("m{number}"),
                line,
                expr: "chk".to_string(),
                value,
            });
        }
    }

    let _ = writeln!(src, "    fz_final = chk;");
    let final_line = next_line(&src);
    let exit_code = (final_chk & 63) as i32;
    let _ = writeln!(
        src,
        "    fz_mark = {number}u; /* MARK: final */\n\
         \x20   if (chk != {final_chk:#018x}ULL) {{\n\
         \x20       return {EXIT_FINAL_SELF_CHECK};\n\
         \x20   }}\n\
         \x20   printf(\"chk=%016llx\\n\", (unsigned long long)chk);\n\
         \x20   return {exit_code};\n\
         }}",
        number = marks.len() + 1
    );

    ReplayProgram {
        seed,
        source: src,
        marks,
        final_mark: Mark {
            name: "final".to_string(),
            line: final_line,
            expr: "chk".to_string(),
            value: final_chk,
        },
        exit_code,
        stdout: format!("chk={final_chk:016x}\n"),
        kinds: snippets.iter().map(|s| s.kind).collect(),
        est_steps: 200 + snippets.iter().map(|s| s.est_steps).sum::<u64>(),
    }
}

/// The 1-based number of the line that the next appended text starts on.
fn next_line(src: &str) -> u64 {
    src.bytes().filter(|b| *b == b'\n').count() as u64 + 1
}

fn gen_snippet(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    match rng.range(0, 7) {
        0 => gen_arith(rng, idx, chk),
        1 => gen_loop(rng, idx, chk),
        2 => gen_recursion(rng, idx, chk),
        3 => gen_array(rng, idx, chk),
        4 => gen_heap(rng, idx, chk),
        5 => gen_checked(rng, idx, chk),
        6 => gen_switch(rng, idx, chk),
        _ => gen_counter(rng, idx, chk),
    }
}

/// Three to six straight-line operations on the checksum.
fn gen_arith(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let n_ops = rng.range(3, 6);
    let mut body = format!("    {{ /* snippet {idx}: arithmetic */\n");
    for _ in 0..n_ops {
        match rng.range(0, 6) {
            0 => {
                let k = rng.next_u64() | 1;
                let c = rng.next_u64();
                let _ = writeln!(body, "        chk = chk * {k:#x}ULL + {c:#x}ULL;");
                *chk = chk.wrapping_mul(k).wrapping_add(c);
            }
            1 => {
                let s = rng.range(1, 63);
                let _ = writeln!(body, "        chk ^= chk >> {s};");
                *chk ^= *chk >> s;
            }
            2 => {
                let r = rng.range(1, 63);
                let _ = writeln!(body, "        chk = (chk << {r}) | (chk >> {});", 64 - r);
                *chk = chk.rotate_left(r as u32);
            }
            3 => {
                let m = rng.range(2, 1000);
                let _ = writeln!(body, "        chk += (uint64_t)((uint32_t)chk % {m}u);");
                *chk = chk.wrapping_add(u64::from(*chk as u32) % m);
            }
            4 => {
                let k = rng.next_u64();
                let _ = writeln!(body, "        chk -= {k:#x}ULL;");
                *chk = chk.wrapping_sub(k);
            }
            5 => {
                let k = rng.next_u64();
                let _ = writeln!(body, "        chk = ~chk ^ {k:#x}ULL;");
                *chk = !*chk ^ k;
            }
            _ => {
                let d = rng.range(2, 97);
                let k = rng.next_u64() | 1;
                let _ = writeln!(body, "        chk = chk / {d}u + (chk % {d}u) * {k:#x}ULL;");
                *chk = (*chk / d).wrapping_add((*chk % d).wrapping_mul(k));
            }
        }
    }
    body.push_str("    }\n");
    Snippet {
        kind: SnippetKind::Arith,
        top_level: String::new(),
        body,
        est_steps: n_ops * 12,
    }
}

/// A bounded loop with a branch on the checksum, optionally nested.
fn gen_loop(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let n = rng.range(4, 64);
    let a = rng.next_u64() | 1;
    let b = rng.next_u64();
    let inner = if rng.chance(1, 2) { rng.range(2, 6) } else { 0 };

    let mut body = format!(
        "    {{ /* snippet {idx}: bounded loop */\n\
         \x20       for (uint32_t i = 0; i < {n}u; i++) {{\n\
         \x20           chk = chk * {a:#x}ULL + i;\n\
         \x20           if (chk & 1u) {{\n\
         \x20               chk ^= {b:#x}ULL;\n\
         \x20           }} else {{\n\
         \x20               chk += i * 3u;\n\
         \x20           }}\n"
    );
    if inner > 0 {
        let _ = write!(
            body,
            "            for (uint32_t j = 0; j < {inner}u; j++) {{\n\
             \x20               chk += (uint64_t)i * j;\n\
             \x20           }}\n"
        );
    }
    body.push_str("        }\n    }\n");

    for i in 0..n {
        *chk = chk.wrapping_mul(a).wrapping_add(i);
        if *chk & 1 != 0 {
            *chk ^= b;
        } else {
            *chk = chk.wrapping_add(i * 3);
        }
        for j in 0..inner {
            *chk = chk.wrapping_add(i * j);
        }
    }
    Snippet {
        kind: SnippetKind::Loop,
        top_level: String::new(),
        body,
        est_steps: n * (30 + inner * 14),
    }
}

/// Bounded recursion: `depth` nested calls of a static helper.
fn gen_recursion(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let depth = rng.range(2, 32);
    let a = rng.next_u64() | 1;
    let b = rng.next_u64();
    let top_level = format!(
        "static uint64_t fz_rec_{idx}(uint32_t n, uint64_t acc) {{\n\
         \x20   if (n == 0u) {{\n\
         \x20       return acc;\n\
         \x20   }}\n\
         \x20   return fz_rec_{idx}(n - 1u, acc * {a:#x}ULL + n) ^ {b:#x}ULL;\n\
         }}\n\n"
    );
    let body = format!(
        "    /* snippet {idx}: recursion to depth {depth} */\n\
         \x20   chk = fz_rec_{idx}({depth}u, chk);\n"
    );

    // The helper folds `acc * a + n` on the way down and xors `b` once per
    // level on the way back up.
    let mut acc = *chk;
    for n in (1..=depth).rev() {
        acc = acc.wrapping_mul(a).wrapping_add(n);
    }
    if depth % 2 == 1 {
        acc ^= b;
    }
    *chk = acc;
    Snippet {
        kind: SnippetKind::Recursion,
        top_level,
        body,
        est_steps: depth * 30 + 20,
    }
}

/// A small stack array: fill it, then swap and fold elements using
/// indices reduced modulo the length.
fn gen_array(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let n = rng.range(4, 16);
    let rounds = rng.range(2, 12);
    let c = rng.range(1, 0xffff);
    let stride = rng.range(1, n - 1);
    let body = format!(
        "    {{ /* snippet {idx}: array of {n} */\n\
         \x20       uint32_t arr[{n}];\n\
         \x20       for (uint32_t i = 0; i < {n}u; i++) {{\n\
         \x20           arr[i] = (uint32_t)(chk >> (i % 32u)) + i * {c}u;\n\
         \x20       }}\n\
         \x20       for (uint32_t r = 0; r < {rounds}u; r++) {{\n\
         \x20           uint32_t a = (uint32_t)(chk % {n}u);\n\
         \x20           uint32_t b = (a + {stride}u) % {n}u;\n\
         \x20           uint32_t t = arr[a];\n\
         \x20           arr[a] = arr[b] + r;\n\
         \x20           arr[b] = t;\n\
         \x20           chk = chk * 31u + arr[a];\n\
         \x20       }}\n\
         \x20   }}\n"
    );

    let mut arr = vec![0u32; n as usize];
    for i in 0..n {
        arr[i as usize] =
            ((*chk >> (i % 32)) as u32).wrapping_add((i as u32).wrapping_mul(c as u32));
    }
    for r in 0..rounds {
        let a = (*chk % n) as usize;
        let b = (a + stride as usize) % n as usize;
        let t = arr[a];
        arr[a] = arr[b].wrapping_add(r as u32);
        arr[b] = t;
        *chk = chk.wrapping_mul(31).wrapping_add(u64::from(arr[a]));
    }
    Snippet {
        kind: SnippetKind::Array,
        top_level: String::new(),
        body,
        est_steps: n * 25 + rounds * 60,
    }
}

/// Two small heap blocks, initialised, folded into the checksum and
/// freed in a seeded order. Nothing is read after it is freed.
fn gen_heap(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let n = rng.range(1, 8);
    let k = rng.next_u64();
    let bytes = [16u64, 24, 32, 48][rng.range(0, 3) as usize];
    let free_words_first = rng.chance(1, 2);
    let (free_a, free_b) = if free_words_first {
        ("h", "g")
    } else {
        ("g", "h")
    };
    let body = format!(
        "    {{ /* snippet {idx}: heap blocks of {n} words and {bytes} bytes */\n\
         \x20       uint64_t *h = malloc({n}u * sizeof *h);\n\
         \x20       uint8_t *g = malloc({bytes}u);\n\
         \x20       if (h == NULL || g == NULL) {{\n\
         \x20           return {EXIT_ALLOC_FAILED};\n\
         \x20       }}\n\
         \x20       for (uint32_t i = 0; i < {n}u; i++) {{\n\
         \x20           h[i] = chk + (uint64_t)i * {k:#x}ULL;\n\
         \x20       }}\n\
         \x20       for (uint32_t i = 0; i < {bytes}u; i++) {{\n\
         \x20           g[i] = (uint8_t)(chk >> ((i % 8u) * 8u));\n\
         \x20       }}\n\
         \x20       for (uint32_t i = 0; i < {n}u; i++) {{\n\
         \x20           chk ^= h[i] >> (i + 1u);\n\
         \x20           chk += h[{n}u - 1u - i];\n\
         \x20       }}\n\
         \x20       for (uint32_t i = 0; i < {bytes}u; i++) {{\n\
         \x20           chk = chk * 131u + g[i];\n\
         \x20       }}\n\
         \x20       free({free_a});\n\
         \x20       free({free_b});\n\
         \x20   }}\n"
    );

    let h: Vec<u64> = (0..n)
        .map(|i| chk.wrapping_add(i.wrapping_mul(k)))
        .collect();
    let g: Vec<u8> = (0..bytes).map(|i| (*chk >> ((i % 8) * 8)) as u8).collect();
    for i in 0..n {
        *chk ^= h[i as usize] >> (i + 1);
        *chk = chk.wrapping_add(h[(n - 1 - i) as usize]);
    }
    for byte in g {
        *chk = chk.wrapping_mul(131).wrapping_add(u64::from(byte));
    }
    Snippet {
        kind: SnippetKind::Heap,
        top_level: String::new(),
        body,
        // The allocator's own work dominates and varies with libc; this
        // leaves generous room for it.
        est_steps: 12_000 + n * 60 + bytes * 40,
    }
}

/// Checked signed arithmetic. Overflow is detected, never performed.
fn gen_checked(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let add = rng.next_u64();
    let x1 = rng.next_u64();
    let shift = rng.range(20, 50);
    let mul = rng.next_u64() >> rng.range(24, 50);
    let x2 = rng.next_u64();
    let sub = rng.next_u64() as u32;
    let body = format!(
        "    {{ /* snippet {idx}: checked signed arithmetic */\n\
         \x20       int64_t s = 0;\n\
         \x20       uint32_t u = 0;\n\
         \x20       if (__builtin_add_overflow((int64_t)chk, (int64_t){add:#x}ULL, &s)) {{\n\
         \x20           chk ^= {x1:#x}ULL;\n\
         \x20       }} else {{\n\
         \x20           chk += (uint64_t)s;\n\
         \x20       }}\n\
         \x20       if (__builtin_mul_overflow((int64_t)(chk >> {shift}), (int64_t){mul:#x}ULL, &s)) {{\n\
         \x20           chk ^= {x2:#x}ULL;\n\
         \x20       }} else {{\n\
         \x20           chk ^= (uint64_t)s;\n\
         \x20       }}\n\
         \x20       if (__builtin_sub_overflow((uint32_t)chk, {sub:#x}u, &u)) {{\n\
         \x20           chk += 1u;\n\
         \x20       }}\n\
         \x20       chk ^= u;\n\
         \x20   }}\n"
    );

    match (*chk as i64).checked_add(add as i64) {
        None => *chk ^= x1,
        Some(s) => *chk = chk.wrapping_add(s as u64),
    }
    match ((*chk >> shift) as i64).checked_mul(mul as i64) {
        None => *chk ^= x2,
        Some(s) => *chk ^= s as u64,
    }
    let (u, borrowed) = (*chk as u32).overflowing_sub(sub);
    if borrowed {
        *chk = chk.wrapping_add(1);
    }
    *chk ^= u64::from(u);
    Snippet {
        kind: SnippetKind::Checked,
        top_level: String::new(),
        body,
        est_steps: 80,
    }
}

/// A switch on `chk % 5` inside a bounded loop.
fn gen_switch(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let rounds = rng.range(3, 20);
    let k = rng.next_u64();
    let s = rng.range(1, 31);
    let body = format!(
        "    {{ /* snippet {idx}: switch */\n\
         \x20       for (uint32_t i = 0; i < {rounds}u; i++) {{\n\
         \x20           switch (chk % 5u) {{\n\
         \x20           case 0u:\n\
         \x20               chk += {k:#x}ULL;\n\
         \x20               break;\n\
         \x20           case 1u:\n\
         \x20               chk ^= chk << {s};\n\
         \x20               break;\n\
         \x20           case 2u:\n\
         \x20               chk = chk * 3u + 1u;\n\
         \x20               break;\n\
         \x20           case 3u:\n\
         \x20               chk -= i;\n\
         \x20               break;\n\
         \x20           default:\n\
         \x20               chk = ~chk;\n\
         \x20               break;\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20   }}\n"
    );
    for i in 0..rounds {
        match *chk % 5 {
            0 => *chk = chk.wrapping_add(k),
            1 => *chk ^= *chk << s,
            2 => *chk = chk.wrapping_mul(3).wrapping_add(1),
            3 => *chk = chk.wrapping_sub(i),
            _ => *chk = !*chk,
        }
    }
    Snippet {
        kind: SnippetKind::Switch,
        top_level: String::new(),
        body,
        est_steps: rounds * 30,
    }
}

/// Direct generic-timer reads. The raw value goes to a global and stays
/// out of the checksum, so the outcome is the same on every run; only
/// the read count is folded in. Compiled out on other architectures.
fn gen_counter(rng: &mut SplitMix64, idx: usize, chk: &mut u64) -> Snippet {
    let reads = rng.range(1, 5);
    let body = format!(
        "    {{ /* snippet {idx}: {reads} direct timer reads, value not folded in */\n\
         #ifdef __aarch64__\n\
         \x20       for (uint32_t i = 0; i < {reads}u; i++) {{\n\
         \x20           uint64_t ticks;\n\
         \x20           __asm__ volatile(\"mrs %0, cntvct_el0\" : \"=r\"(ticks));\n\
         \x20           fz_ticks = ticks;\n\
         \x20       }}\n\
         #endif\n\
         \x20       chk += {reads}u;\n\
         \x20   }}\n"
    );
    *chk = chk.wrapping_add(reads);
    Snippet {
        kind: SnippetKind::Counter,
        top_level: String::new(),
        body,
        est_steps: reads * 12 + 10,
    }
}

/// The seeds the required lane runs. Together they contain every
/// snippet kind (see [`coverage`]); the list is fixed so a failure in the
/// required lane always names a seed anyone can rerun.
pub const CURATED_SEEDS: [u64; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

/// How many of the given seeds contain each snippet kind.
pub fn coverage(seeds: &[u64]) -> Vec<(SnippetKind, usize)> {
    let sets: Vec<BTreeSet<SnippetKind>> = seeds
        .iter()
        .map(|s| generate_replay_program(*s).kind_set())
        .collect();
    SnippetKind::ALL
        .iter()
        .map(|k| (*k, sets.iter().filter(|set| set.contains(k)).count()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FNV-1a, used to pin the exact bytes of a few programs.
    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    #[test]
    fn same_seed_same_program() {
        for seed in [0, 1, 42, u64::MAX] {
            assert_eq!(generate_replay_program(seed), generate_replay_program(seed));
        }
        assert_ne!(
            generate_replay_program(1).source,
            generate_replay_program(2).source
        );
    }

    /// The bytes for a seed are pinned. The same numbers must come out on
    /// every platform; a change here means every recorded seed now names
    /// a different program.
    #[test]
    fn source_bytes_are_pinned_across_platforms() {
        let pinned: [(u64, u64, u64); 4] = PINNED;
        for (seed, source_hash, final_chk) in pinned {
            let p = generate_replay_program(seed);
            assert_eq!(
                fnv1a(p.source.as_bytes()),
                source_hash,
                "source of seed {seed} changed"
            );
            assert_eq!(p.final_mark.value, final_chk, "final value of seed {seed}");
        }
    }

    /// `(seed, FNV-1a of the source, final checksum)`.
    const PINNED: [(u64, u64, u64); 4] = [
        (0x1, 0x9205_71ad_b9d7_1a0a, 0xdb77_9d2f_2acd_d89f),
        (0x7, 0x4fef_3b50_b1a9_319e, 0xc086_91c6_92d7_07ae),
        (0xdead_beef, 0x888b_4352_2108_de9c, 0xdce3_bb04_0d44_89d1),
        (u64::MAX, 0x1d3b_99ed_4705_f02e, 0x93d3_df56_5be6_b8db),
    ];

    #[test]
    #[ignore = "prints the values for PINNED; run by hand after an intended generator change"]
    fn print_pinned_values() {
        for (seed, _, _) in PINNED {
            let p = generate_replay_program(seed);
            println!(
                "({seed:#x}, {:#018x}, {:#018x}),",
                fnv1a(p.source.as_bytes()),
                p.final_mark.value
            );
        }
    }

    #[test]
    fn programs_stay_inside_their_bounds() {
        for seed in 0..3000u64 {
            let p = generate_replay_program(seed);
            assert!(
                p.source.len() <= MAX_SOURCE_BYTES,
                "seed {seed} source size"
            );
            assert!(p.est_steps <= MAX_EST_STEPS, "seed {seed}: {}", p.est_steps);
            assert!((4..=8).contains(&p.kinds.len()), "seed {seed}");
            assert!((2..=4).contains(&p.marks.len()), "seed {seed}");
            assert!((0..64).contains(&p.exit_code), "seed {seed}");
            assert_eq!(p.exit_code, (p.final_mark.value & 63) as i32);
            assert_eq!(p.stdout, format!("chk={:016x}\n", p.final_mark.value));
        }
    }

    #[test]
    fn marks_point_at_their_own_lines() {
        for seed in 0..500u64 {
            let p = generate_replay_program(seed);
            let lines: Vec<&str> = p.source.lines().collect();
            let mut previous = 0;
            for m in p.all_marks() {
                let text = lines[m.line as usize - 1];
                assert!(
                    text.contains(&format!("/* MARK: {} */", m.name)) && text.contains("fz_mark ="),
                    "seed {seed}: line {} is `{text}`",
                    m.line
                );
                // The self-check right after the mark carries the same value.
                assert!(
                    lines[m.line as usize].contains(&format!("{:#018x}ULL", m.value)),
                    "seed {seed}: self-check after {} disagrees",
                    m.name
                );
                assert!(m.line > previous);
                previous = m.line;
            }
            // No stray marks.
            let count = p.source.matches("/* MARK: ").count();
            assert_eq!(count, p.marks.len() + 1, "seed {seed}");
        }
    }

    #[test]
    fn nothing_from_the_refused_or_unbounded_set_is_emitted() {
        // Calls the recorder refuses, plus anything that would bring in
        // input, time or output before the final mark.
        let banned = [
            "clock_gettime",
            "gettimeofday",
            "time(",
            "getrandom",
            "getentropy",
            "read(",
            "fread",
            "fgets",
            "scanf",
            "getline",
            "getc",
            "recv",
            "open(",
            "write(",
            "rand(",
            "pthread",
            "signal",
            "fork",
            "while",
            "goto",
        ];
        for seed in 0..500u64 {
            let p = generate_replay_program(seed);
            for word in banned {
                assert!(!p.source.contains(word), "seed {seed} contains `{word}`");
            }
            // Output happens once, after the final mark.
            let printf_at = p.source.find("printf(").expect("one printf");
            let final_at = p.source.find("/* MARK: final */").expect("final mark");
            assert!(printf_at > final_at);
            assert_eq!(p.source.matches("printf(").count(), 1);
            // The timer value is never folded into the checksum.
            assert!(!p.source.contains("chk += ticks") && !p.source.contains("chk ^= ticks"));
        }
    }

    #[test]
    fn curated_seeds_cover_every_snippet_kind() {
        for (kind, count) in coverage(&CURATED_SEEDS) {
            assert!(
                count >= 2,
                "{} appears in only {count} curated seed(s)",
                kind.name()
            );
        }
        let mut sorted = CURATED_SEEDS.to_vec();
        sorted.dedup();
        assert_eq!(sorted.len(), CURATED_SEEDS.len());
    }

    #[test]
    fn recursion_model_matches_a_direct_evaluation() {
        // Evaluate the helper the way C does and compare with the closed
        // form used by the generator.
        fn rec(n: u64, acc: u64, a: u64, b: u64) -> u64 {
            if n == 0 {
                acc
            } else {
                rec(n - 1, acc.wrapping_mul(a).wrapping_add(n), a, b) ^ b
            }
        }
        for seed in 0..200u64 {
            let mut rng = SplitMix64::new(seed);
            let start = rng.next_u64();
            let mut chk = start;
            let mut probe = rng.clone();
            let snippet = gen_recursion(&mut rng, 0, &mut chk);
            assert_eq!(snippet.kind, SnippetKind::Recursion);
            let depth = probe.range(2, 32);
            let a = probe.next_u64() | 1;
            let b = probe.next_u64();
            assert_eq!(chk, rec(depth, start, a, b), "seed {seed}");
        }
    }
}
