//! The measurement loop.

use std::time::Instant;

use chronos_tests::engine::{Engine, EngineError, Location, RecordRequest, Session, StopOutcome};

use crate::fixture::Fixture;
use crate::plan::{seek_targets, Budgets};
use crate::procfs::{self_peak_rss_kb, sum_rss_kb, CleanupCheck, CleanupReport};
use crate::report::{metric, Sample};

/// Why a run produced no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchError {
    /// No engine is attached.
    NotWired,
    /// The engine failed.
    Engine(String),
    /// The recording does not look like the fixture (for example the
    /// sparse line was reached a different number of times than the
    /// source says), so the numbers would describe something else.
    Sanity(String),
}

impl std::fmt::Display for BenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BenchError::NotWired => write!(f, "{}", EngineError::NotWired),
            BenchError::Engine(e) => write!(f, "{e}"),
            BenchError::Sanity(e) => write!(f, "sanity check failed: {e}"),
        }
    }
}

impl From<EngineError> for BenchError {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::NotWired => BenchError::NotWired,
            other => BenchError::Engine(other.to_string()),
        }
    }
}

/// Everything a run measured.
#[derive(Debug, Clone, Default)]
pub struct RunOutput {
    /// Raw samples in the order they were taken.
    pub samples: Vec<Sample>,
    /// Leftover-process findings, one per iteration.
    pub cleanup: Vec<CleanupReport>,
}

impl RunOutput {
    /// True when no iteration left a process behind.
    pub fn clean(&self) -> bool {
        self.cleanup.iter().all(|c| c.clean)
    }
}

fn elapsed_ns(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

struct Recorder<'a> {
    iteration: u32,
    samples: &'a mut Vec<Sample>,
}

impl Recorder<'_> {
    fn push(
        &mut self,
        metric: &'static str,
        index: u32,
        target: String,
        value: u64,
        unit: &'static str,
    ) {
        self.samples.push(Sample {
            iteration: self.iteration,
            metric,
            index,
            target,
            value,
            unit,
        });
    }
}

/// Time reverse-continue from the end of the recording back through the
/// arrivals at `at`, at most `limit` times. Returns the number of hits
/// and whether the start of the recording was reached.
fn measure_reverse(
    session: &mut dyn Session,
    at: &Location,
    limit: u32,
    hit_metric: &'static str,
    no_hit_metric: &'static str,
    out: &mut Recorder<'_>,
) -> Result<(u64, bool), EngineError> {
    session.clear_breakpoints()?;
    session.seek(session.total_steps())?;
    session.add_breakpoint(at)?;
    let mut hits = 0u64;
    let mut exhausted = false;
    for index in 0..limit {
        let start = Instant::now();
        let outcome = session.reverse_continue()?;
        let ns = elapsed_ns(start);
        match outcome {
            StopOutcome::Hit { step } => {
                hits += 1;
                out.push(hit_metric, index, step.to_string(), ns, "ns");
            }
            StopOutcome::NoHit => {
                exhausted = true;
                out.push(no_hit_metric, 0, String::new(), ns, "ns");
                break;
            }
        }
    }
    session.clear_breakpoints()?;
    Ok((hits, exhausted))
}

fn measure_session(
    session: &mut dyn Session,
    fixture: &Fixture,
    budgets: &Budgets,
    record_ns: u64,
    out: &mut Recorder<'_>,
) -> Result<(), BenchError> {
    let total = session.total_steps();
    if total == 0 {
        return Err(BenchError::Sanity("the recording has no steps".into()));
    }
    out.push(metric::RECORD_WALL, 0, String::new(), record_ns, "ns");
    out.push(metric::TOTAL_STEPS, 0, String::new(), total, "steps");
    let per_second = u128::from(total) * 1_000_000_000 / u128::from(record_ns.max(1));
    out.push(
        metric::RECORD_THROUGHPUT,
        0,
        String::new(),
        u64::try_from(per_second).unwrap_or(u64::MAX),
        "steps_per_s",
    );

    let stats = session.stats();
    let (rss_sum, rss_counted) = sum_rss_kb(&stats.checkpoint_pids);
    out.push(
        metric::CHECKPOINTS_RETAINED,
        0,
        String::new(),
        stats
            .checkpoint_steps
            .len()
            .max(stats.checkpoint_pids.len()) as u64,
        "count",
    );
    out.push(metric::CHECKPOINT_RSS_SUM, 0, String::new(), rss_sum, "kB");
    out.push(
        metric::CHECKPOINT_RSS_COUNTED,
        0,
        String::new(),
        rss_counted as u64,
        "count",
    );

    out.push(
        metric::STEPS_AFTER_LAST_CHECKPOINT,
        0,
        String::new(),
        total - stats.checkpoint_steps.last().copied().unwrap_or(0),
        "steps",
    );
    out.push(
        metric::SYSCALL_STEPS,
        0,
        String::new(),
        stats.syscall_steps,
        "steps",
    );

    for (index, target) in seek_targets(budgets.seed, total, budgets.seek_samples)
        .into_iter()
        .enumerate()
    {
        let start = Instant::now();
        session.seek(target)?;
        let ns = elapsed_ns(start);
        if session.current_step() != target {
            return Err(BenchError::Sanity(format!(
                "seek to step {target} ended at step {}",
                session.current_step()
            )));
        }
        out.push(metric::SEEK, index as u32, target.to_string(), ns, "ns");
    }

    let (sparse_hits, exhausted) = measure_reverse(
        session,
        &fixture.sparse(),
        budgets.reverse_samples,
        metric::REVERSE_SPARSE,
        metric::REVERSE_SPARSE_NO_HIT,
        out,
    )?;
    if exhausted && sparse_hits != fixture.spec.sparse_hits {
        return Err(BenchError::Sanity(format!(
            "the sparse line was reached {sparse_hits} time(s) in the recording, the source says {}",
            fixture.spec.sparse_hits
        )));
    }
    let (dense_hits, exhausted) = measure_reverse(
        session,
        &fixture.dense(),
        budgets.reverse_samples,
        metric::REVERSE_DENSE,
        metric::REVERSE_DENSE_NO_HIT,
        out,
    )?;
    if exhausted && dense_hits != fixture.spec.dense_hits {
        return Err(BenchError::Sanity(format!(
            "the dense line was reached {dense_hits} time(s) in the recording, the source says {}",
            fixture.spec.dense_hits
        )));
    }

    out.push(
        metric::DEBUGGER_PEAK_RSS,
        0,
        String::new(),
        self_peak_rss_kb().unwrap_or(0),
        "kB",
    );
    Ok(())
}

/// Run the whole measurement `budgets.iterations` times.
///
/// Each iteration records the fixture afresh, takes every sample, closes
/// the session and then looks for processes that were left behind. An
/// engine error ends the run; a leftover process does not (it is part of
/// the result), but shows up in [`RunOutput::cleanup`].
pub fn run(
    engine: &dyn Engine,
    fixture: &Fixture,
    budgets: &Budgets,
) -> Result<RunOutput, BenchError> {
    budgets.validate().map_err(BenchError::Sanity)?;
    let mut output = RunOutput::default();
    for iteration in 0..budgets.iterations {
        let cleanup = CleanupCheck::start();
        let mut request = RecordRequest::new(&fixture.binary).until(fixture.end());
        request.checkpoint_interval = budgets.checkpoint_interval;

        let start = Instant::now();
        let mut session = engine.record(&request)?;
        let record_ns = elapsed_ns(start);

        let mut recorder = Recorder {
            iteration,
            samples: &mut output.samples,
        };
        let measured =
            measure_session(session.as_mut(), fixture, budgets, record_ns, &mut recorder);
        let closed = session.close();
        measured?;
        closed?;
        output.cleanup.push(cleanup.finish());
    }
    Ok(output)
}
