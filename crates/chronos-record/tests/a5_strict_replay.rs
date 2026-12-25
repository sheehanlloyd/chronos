//! Repeated strict replay verification, as a measurement.
//!
//! The required strict gate is `replay_fidelity.rs` (every fixture, every
//! point, one attempt). This file holds only `soak`, the measurement behind
//! the numbers in docs/ENGINE_CONTRACT.md: it repeats the same strict pass
//! many times, optionally on several threads at once (each with its own
//! recording), and prints how many points were checked per boundary class and
//! how many did not match. It never retries a point. Run it with
//! `CHRONOS_SOAK_RUNS=<n> CHRONOS_SOAK_THREADS=<t> cargo test --test a5_strict_replay soak -- --ignored --nocapture`.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod a_common;

use a_common::example;
use chronos_record::{BoundaryClass, FidelityReport, Recorder, VerifyMode, VerifyOptions};
use std::collections::BTreeMap;

const FIXTURES: [(&str, &str, u64); 4] = [
    ("loop_counter", "loop_counter.c", 10),
    ("recursion", "recursion.c", 15),
    ("counter_read", "counter_read.c", 12),
    ("use_after_free", "use_after_free.c", 25),
];

fn strict_pass(name: &str, file: &str, line: u64) -> (u64, FidelityReport) {
    let mut rec = Recorder::record_until(&example(name), &[], file, line)
        .unwrap_or_else(|e| panic!("record {name}: {e}"));
    let report = rec
        .verify(VerifyOptions {
            stride: 1,
            mode: VerifyMode::Strict,
            include_boundaries: true,
        })
        .unwrap_or_else(|e| panic!("verify {name}: {e}"));
    (rec.total_steps(), report)
}

#[derive(Default)]
struct Tally {
    runs: u64,
    steps: u64,
    points: BTreeMap<BoundaryClass, u64>,
    mismatched_points: BTreeMap<BoundaryClass, u64>,
    mismatching_fields: u64,
    acquisition_errors: u64,
    samples: Vec<String>,
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
#[ignore = "measurement, not a gate: run explicitly with CHRONOS_SOAK_RUNS / CHRONOS_SOAK_THREADS"]
fn soak() {
    let runs = env_u64("CHRONOS_SOAK_RUNS", 3);
    let threads = env_u64("CHRONOS_SOAK_THREADS", 1);
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                let mut tallies: BTreeMap<&str, Tally> = BTreeMap::new();
                for _ in 0..runs {
                    for (name, file, line) in FIXTURES {
                        let (total, report) = strict_pass(name, file, line);
                        let t = tallies.entry(name).or_default();
                        t.runs += 1;
                        t.steps = total;
                        for (class, n) in &report.by_boundary {
                            *t.points.entry(*class).or_default() += n;
                        }
                        let mut seen = std::collections::BTreeSet::new();
                        for m in &report.mismatches {
                            if seen.insert(m.step) {
                                *t.mismatched_points.entry(m.boundary).or_default() += 1;
                            }
                            if t.samples.len() < 10 {
                                t.samples.push(format!("{m:?}"));
                            }
                        }
                        t.mismatching_fields += report.mismatches.len() as u64;
                        t.acquisition_errors += report.acquisition_errors.len() as u64;
                        for e in report.acquisition_errors.iter().take(3) {
                            if t.samples.len() < 10 {
                                t.samples.push(format!("{e:?}"));
                            }
                        }
                    }
                }
                tallies
            })
        })
        .collect();

    let mut merged: BTreeMap<&str, Tally> = BTreeMap::new();
    for w in workers {
        for (name, t) in w.join().expect("worker") {
            let m = merged.entry(name).or_default();
            m.runs += t.runs;
            m.steps = t.steps;
            for (c, n) in t.points {
                *m.points.entry(c).or_default() += n;
            }
            for (c, n) in t.mismatched_points {
                *m.mismatched_points.entry(c).or_default() += n;
            }
            m.mismatching_fields += t.mismatching_fields;
            m.acquisition_errors += t.acquisition_errors;
            m.samples.extend(t.samples);
        }
    }
    println!("soak: {runs} run(s) per fixture on each of {threads} thread(s), strict, stride 1");
    let mut bad = 0;
    for (name, t) in &merged {
        let points: u64 = t.points.values().sum();
        let mismatched: u64 = t.mismatched_points.values().sum();
        println!(
            "soak {name}: runs={} steps={} points={points} by_class={:?} mismatched_points={mismatched} \
             by_class={:?} mismatching_fields={} acquisition_errors={}",
            t.runs, t.steps, t.points, t.mismatched_points, t.mismatching_fields,
            t.acquisition_errors
        );
        for s in &t.samples {
            println!("soak {name}:   {s}");
        }
        bad += mismatched + t.acquisition_errors;
    }
    assert_eq!(
        bad, 0,
        "strict replay verification found problems (see above)"
    );
}
