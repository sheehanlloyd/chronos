//! Report formats: raw samples as CSV and a JSON summary.
//!
//! `samples.csv` has one row per measured value:
//!
//! ```text
//! iteration,metric,index,target,value,unit
//! 0,record_wall,0,,81234567,ns
//! 0,seek,3,4711,1203344,ns
//! ```
//!
//! `iteration` counts repetitions of the whole measurement, `index`
//! counts samples of one metric within an iteration, and `target` says
//! what the sample was aimed at (a step for seeks, the landing step for
//! reverse-continue; empty otherwise).
//!
//! `summary.json` carries everything needed to interpret or repeat the
//! run; see [`Report`].

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use serde::Serialize;

use crate::fixture::Fixture;
use crate::meta::HostMeta;
use crate::plan::Budgets;
use crate::procfs::CleanupReport;
use crate::stats::{summarize, Distribution};

/// Metric names used in both output files.
pub mod metric {
    /// Wall time of one recording, in ns.
    pub const RECORD_WALL: &str = "record_wall";
    /// Recorded steps per second of recording wall time.
    pub const RECORD_THROUGHPUT: &str = "record_throughput";
    /// Number of steps in the recording.
    pub const TOTAL_STEPS: &str = "total_steps";
    /// Latency of one seek, in ns.
    pub const SEEK: &str = "seek";
    /// Latency of a reverse-continue that stopped at the sparse breakpoint.
    pub const REVERSE_SPARSE: &str = "reverse_continue_sparse";
    /// Latency of the reverse-continue that ran out of sparse hits.
    pub const REVERSE_SPARSE_NO_HIT: &str = "reverse_continue_sparse_no_hit";
    /// Latency of a reverse-continue that stopped at the dense breakpoint.
    pub const REVERSE_DENSE: &str = "reverse_continue_dense";
    /// Latency of the reverse-continue that ran out of dense hits.
    pub const REVERSE_DENSE_NO_HIT: &str = "reverse_continue_dense_no_hit";
    /// Checkpoint processes retained after recording.
    pub const CHECKPOINTS_RETAINED: &str = "checkpoints_retained";
    /// Summed resident memory of the retained checkpoint processes, kB.
    pub const CHECKPOINT_RSS_SUM: &str = "checkpoint_rss_sum";
    /// How many checkpoint processes' memory could be read for the sum.
    pub const CHECKPOINT_RSS_COUNTED: &str = "checkpoint_rss_counted";
    /// Peak resident memory of the debugger process so far, kB (`VmHWM`).
    pub const DEBUGGER_PEAK_RSS: &str = "debugger_peak_rss";
    /// Steps between the last retained checkpoint and the end of the
    /// recording. Larger than the checkpoint interval when the engine
    /// stopped taking checkpoints (its cap), which makes late seeks slow.
    pub const STEPS_AFTER_LAST_CHECKPOINT: &str = "steps_after_last_checkpoint";
    /// Recorded steps that were system calls.
    pub const SYSCALL_STEPS: &str = "syscall_steps";
}

/// One measured value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// Repetition of the whole measurement, from 0.
    pub iteration: u32,
    /// Metric name (see [`metric`]).
    pub metric: &'static str,
    /// Sample number within the metric and iteration, from 0.
    pub index: u32,
    /// What the sample was aimed at; empty when not applicable.
    pub target: String,
    /// The value.
    pub value: u64,
    /// Unit of the value (`ns`, `steps_per_s`, `steps`, `count`, `kB`).
    pub unit: &'static str,
}

/// The CSV header line (without newline).
pub const CSV_HEADER: &str = "iteration,metric,index,target,value,unit";

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// Write the samples as CSV, header first.
pub fn write_csv<W: Write>(mut out: W, samples: &[Sample]) -> std::io::Result<()> {
    writeln!(out, "{CSV_HEADER}")?;
    for s in samples {
        writeln!(
            out,
            "{},{},{},{},{},{}",
            s.iteration,
            csv_field(s.metric),
            s.index,
            csv_field(&s.target),
            s.value,
            csv_field(s.unit)
        )?;
    }
    Ok(())
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    /// All iterations ran and nothing was left behind.
    Complete,
    /// No engine is attached; nothing was measured.
    NotWired,
    /// Only the plan and the host description were produced.
    DryRun,
    /// The run broke or left processes behind; see `error`.
    Failed,
}

/// Summary of one metric.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricSummary {
    /// Unit of the values.
    pub unit: &'static str,
    /// Order statistics over all samples of the metric.
    #[serde(flatten)]
    pub distribution: Distribution,
}

/// The fixture as described in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixtureDoc {
    /// Fixture name.
    pub name: String,
    /// Source path.
    pub source: String,
    /// Binary path.
    pub binary: String,
    /// Line where the recording stops.
    pub end_line: u64,
    /// Line of the dense breakpoint and how often it is reached.
    pub dense_line: u64,
    /// Arrivals at the dense line.
    pub dense_hits: u64,
    /// Line of the sparse breakpoint.
    pub sparse_line: u64,
    /// Arrivals at the sparse line.
    pub sparse_hits: u64,
}

impl From<&Fixture> for FixtureDoc {
    fn from(f: &Fixture) -> Self {
        Self {
            name: f.spec.name.to_string(),
            source: f.source.display().to_string(),
            binary: f.binary.display().to_string(),
            end_line: f.end_line,
            dense_line: f.dense_line,
            dense_hits: f.spec.dense_hits,
            sparse_line: f.sparse_line,
            sparse_hits: f.spec.sparse_hits,
        }
    }
}

/// Process cleanup over all iterations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CleanupDoc {
    /// True when every iteration ended without leftovers or zombies;
    /// absent when no iteration ran, because then nothing was checked.
    pub clean: Option<bool>,
    /// The per-iteration findings.
    pub iterations: Vec<CleanupReport>,
}

/// The JSON summary of a run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    /// Format version of this document.
    pub schema: u32,
    /// Tool name.
    pub tool: &'static str,
    /// Tool version.
    pub tool_version: &'static str,
    /// How the run ended.
    pub status: Status,
    /// What went wrong, for failed or unwired runs.
    pub error: Option<String>,
    /// Name of the engine that was driven.
    pub engine: String,
    /// The exact command line.
    pub command_line: Vec<String>,
    /// Seconds since the Unix epoch at the start of the run.
    pub started_unix_s: u64,
    /// The fixed budgets, including clean/stress mode.
    pub budgets: Budgets,
    /// The fixture.
    pub fixture: FixtureDoc,
    /// The machine and toolchain.
    pub host: HostMeta,
    /// Name of the raw sample file next to this one.
    pub samples_file: &'static str,
    /// Number of rows in the sample file.
    pub sample_count: usize,
    /// Per-metric statistics over the raw samples.
    pub metrics: BTreeMap<String, MetricSummary>,
    /// Leftover-process findings.
    pub cleanup: CleanupDoc,
    /// Remarks a reader needs to interpret the numbers.
    pub notes: Vec<String>,
}

impl CleanupDoc {
    /// Build the cleanup section from the per-iteration findings.
    pub fn from_iterations(iterations: &[CleanupReport]) -> Self {
        Self {
            clean: (!iterations.is_empty()).then(|| iterations.iter().all(|c| c.clean)),
            iterations: iterations.to_vec(),
        }
    }
}

/// Group samples by metric and summarise each group.
pub fn summarize_samples(samples: &[Sample]) -> BTreeMap<String, MetricSummary> {
    let mut groups: BTreeMap<&'static str, (&'static str, Vec<u64>)> = BTreeMap::new();
    for s in samples {
        groups
            .entry(s.metric)
            .or_insert_with(|| (s.unit, Vec::new()))
            .1
            .push(s.value);
    }
    groups
        .into_iter()
        .filter_map(|(name, (unit, values))| {
            summarize(&values)
                .map(|distribution| (name.to_string(), MetricSummary { unit, distribution }))
        })
        .collect()
}

/// The fixed remarks stored in every report.
pub fn standard_notes(budgets: &Budgets, host: &HostMeta) -> Vec<String> {
    let mut notes = vec![
        "These are raw measurements of one machine in one configuration; they are not a performance claim.".to_string(),
        "Percentiles are nearest-rank over the raw samples in samples.csv.".to_string(),
        format!(
            "Run mode: {} with {} recorder(s) at once.",
            budgets.mode.name(),
            budgets.concurrency
        ),
    ];
    if host.virtualization.verdict != "none-detected" {
        notes.push(host.measured_on.clone());
    }
    if let Some(declared) = &host.declared_environment {
        notes.push(format!("Declared environment: {declared}"));
    }
    if host.git_dirty == Some(true) {
        notes.push("The working tree had uncommitted changes.".to_string());
    }
    notes
}

/// Write `samples.csv` and `summary.json` into `dir`.
pub fn write_report(dir: &Path, report: &Report, samples: &[Sample]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut csv = Vec::new();
    write_csv(&mut csv, samples)?;
    std::fs::write(dir.join(report.samples_file), csv)?;
    let mut json = serde_json::to_string_pretty(report).map_err(std::io::Error::other)?;
    json.push('\n');
    std::fs::write(dir.join("summary.json"), json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(metric: &'static str, index: u32, target: &str, value: u64) -> Sample {
        Sample {
            iteration: 0,
            metric,
            index,
            target: target.to_string(),
            value,
            unit: "ns",
        }
    }

    #[test]
    fn csv_has_a_header_and_one_row_per_sample() {
        let samples = [
            sample(metric::RECORD_WALL, 0, "", 5),
            sample(metric::SEEK, 3, "4711", 9),
        ];
        let mut out = Vec::new();
        write_csv(&mut out, &samples).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "iteration,metric,index,target,value,unit\n0,record_wall,0,,5,ns\n0,seek,3,4711,9,ns\n"
        );
    }

    #[test]
    fn csv_quotes_fields_that_need_it() {
        let mut out = Vec::new();
        write_csv(&mut out, &[sample(metric::SEEK, 0, "a,b \"c\"", 1)]).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.ends_with("0,seek,0,\"a,b \"\"c\"\"\",1,ns\n"),
            "{text}"
        );
    }

    #[test]
    fn empty_sample_set_is_just_the_header() {
        let mut out = Vec::new();
        write_csv(&mut out, &[]).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("{CSV_HEADER}\n"));
        assert!(summarize_samples(&[]).is_empty());
    }

    #[test]
    fn samples_are_grouped_by_metric() {
        let mut samples: Vec<Sample> = (1..=100u64)
            .map(|v| sample(metric::SEEK, v as u32, "", v))
            .collect();
        samples.push(sample(metric::RECORD_WALL, 0, "", 77));
        let summary = summarize_samples(&samples);
        assert_eq!(summary.len(), 2);
        let seek = &summary[metric::SEEK];
        assert_eq!(seek.unit, "ns");
        assert_eq!(
            (
                seek.distribution.count,
                seek.distribution.p50,
                seek.distribution.p95
            ),
            (100, 50, 95)
        );
        assert_eq!(summary[metric::RECORD_WALL].distribution.p95, 77);
    }
}
