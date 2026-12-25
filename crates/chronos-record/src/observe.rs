//! Observed state, the comparison used to check replay against the first run, and
//! the verification report.

use crate::options::FaultPlan;
use chronos_arch::UserRegs;
use std::collections::BTreeMap;

/// The condition-flag bits of `PSTATE` (N, Z, C, V: bits 31..=28).
const NZCV_MASK: u64 = 0xF000_0000;

/// The program-determined register state at one execution point.
///
/// Covered: the 31 general registers, SP, PC and the NZCV condition flags.
/// Not covered: the other `PSTATE` bits (they are constant for a user program or
/// managed by the kernel's single-step machinery), floating-point/SIMD registers,
/// TLS and other system registers, memory contents and kernel state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observation {
    /// The execution point this state belongs to.
    pub step: u64,
    /// General registers x0..=x30.
    pub regs: [u64; 31],
    /// Stack pointer.
    pub sp: u64,
    /// Program counter.
    pub pc: u64,
    /// `PSTATE` masked to the NZCV bits (still in bit positions 31..=28).
    pub nzcv: u64,
}

impl Observation {
    /// Build an observation from a register file read at `step`.
    pub(crate) fn from_regs(step: u64, regs: &UserRegs) -> Observation {
        Observation {
            step,
            regs: regs.regs,
            sp: regs.sp,
            pc: regs.pc,
            nzcv: regs.pstate & NZCV_MASK,
        }
    }

    /// A 64-bit FNV-1a digest of the observed fields (not of `step`).
    pub fn digest(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        for r in self.regs {
            mix(r);
        }
        mix(self.sp);
        mix(self.pc);
        mix(self.nzcv);
        h
    }

    /// Every field that differs between `self` (expected) and `actual`, as
    /// `(field name, expected, actual)`.
    pub fn diff(&self, actual: &Observation) -> Vec<(String, u64, u64)> {
        let mut out = Vec::new();
        for (i, (e, a)) in self.regs.iter().zip(actual.regs.iter()).enumerate() {
            if e != a {
                out.push((format!("x{i}"), *e, *a));
            }
        }
        for (name, e, a) in [
            ("sp", self.sp, actual.sp),
            ("pc", self.pc, actual.pc),
            ("nzcv", self.nzcv, actual.nzcv),
        ] {
            if e != a {
                out.push((name.to_string(), e, a));
            }
        }
        out
    }

    pub(crate) fn perturb(&mut self, plan: &FaultPlan) {
        if let FaultPlan::PerturbRegister { reg, xor, .. } = plan {
            if let Some(slot) = self.regs.get_mut(*reg) {
                *slot ^= xor;
            }
        }
    }
}

/// Where an execution point sits relative to the recording's checkpoints.
/// When several apply, the first in this order wins: `Start`, `Final`,
/// `Checkpoint`, `BeforeCheckpoint`, `AfterCheckpoint`, `Interior`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BoundaryClass {
    /// Step 0, the first recorded point.
    Start,
    /// A step at which a checkpoint was taken (other than step 0).
    Checkpoint,
    /// The step immediately before a checkpoint step.
    BeforeCheckpoint,
    /// The step immediately after a checkpoint step.
    AfterCheckpoint,
    /// Any other step.
    Interior,
    /// The final recorded point.
    Final,
}

/// How strictly [`crate::Recorder::verify`] treats a point that does not match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyMode {
    /// One reconstruction per point. Any mismatch or acquisition error fails.
    Strict,
    /// Up to `max_attempts` reconstructions per point. A point passes if any
    /// attempt matches, but every failed attempt is still counted and listed.
    Diagnostic {
        /// Attempts per point (values below 1 are treated as 1).
        max_attempts: u32,
    },
}

/// What [`crate::Recorder::verify`] checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifyOptions {
    /// Check every `stride`-th step starting at 0 (values below 1 are treated
    /// as 1).
    pub stride: u64,
    /// Strict or diagnostic.
    pub mode: VerifyMode,
    /// Also check step 0, the final step, every checkpoint step and the steps
    /// immediately before and after each checkpoint, whatever the stride.
    pub include_boundaries: bool,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        VerifyOptions {
            stride: 1,
            mode: VerifyMode::Strict,
            include_boundaries: true,
        }
    }
}

/// One field of one reconstruction attempt that differed from the first run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mismatch {
    /// The execution point.
    pub step: u64,
    /// Its boundary class.
    pub boundary: BoundaryClass,
    /// `x0`..`x30`, `sp`, `pc`, `nzcv`, or `digest` when only a digest was kept
    /// for this step.
    pub field: String,
    /// The value recorded during the first run.
    pub expected: u64,
    /// The value the reconstruction produced.
    pub actual: u64,
    /// Which attempt at this point produced it (1-based).
    pub attempt: u32,
}

/// The result of a verification pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FidelityReport {
    /// The mode the pass ran in.
    pub mode: VerifyMode,
    /// Number of distinct execution points checked.
    pub points_checked: u64,
    /// Points checked, per boundary class.
    pub by_boundary: BTreeMap<BoundaryClass, u64>,
    /// Every differing field of every attempt that did not match.
    pub mismatches: Vec<Mismatch>,
    /// Attempts where the point's state could not be acquired at all (the replay
    /// did not complete cleanly, or the register read failed), with the error.
    pub acquisition_errors: Vec<(u64, String)>,
    /// Attempts beyond the first, summed over all points (always 0 when strict).
    pub retries: u64,
    /// Points for which no attempt matched.
    pub failed_points: Vec<u64>,
}

impl FidelityReport {
    pub(crate) fn new(mode: VerifyMode) -> FidelityReport {
        FidelityReport {
            mode,
            points_checked: 0,
            by_boundary: BTreeMap::new(),
            mismatches: Vec::new(),
            acquisition_errors: Vec::new(),
            retries: 0,
            failed_points: Vec::new(),
        }
    }

    /// Whether the pass succeeded. Strict: no mismatch and no acquisition error
    /// anywhere. Diagnostic: every point matched on some attempt (failed attempts
    /// remain visible in `mismatches`, `acquisition_errors` and `retries`).
    pub fn passed(&self) -> bool {
        match self.mode {
            VerifyMode::Strict => {
                self.failed_points.is_empty()
                    && self.mismatches.is_empty()
                    && self.acquisition_errors.is_empty()
            }
            VerifyMode::Diagnostic { .. } => self.failed_points.is_empty(),
        }
    }

    /// The earliest step for which no attempt matched, if any.
    pub fn first_failed_step(&self) -> Option<u64> {
        self.failed_points.iter().copied().min()
    }

    /// Whether every point matched on its first attempt.
    pub fn first_attempt_clean(&self) -> bool {
        self.mismatches.is_empty() && self.acquisition_errors.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs() -> Observation {
        let mut regs = UserRegs::default();
        for (i, r) in regs.regs.iter_mut().enumerate() {
            *r = i as u64 * 3;
        }
        regs.sp = 0x7fff_0000;
        regs.pc = 0x40_0000;
        regs.pstate = 0x6000_0000 | (1 << 21);
        Observation::from_regs(9, &regs)
    }

    #[test]
    fn only_nzcv_is_kept_from_pstate() {
        assert_eq!(obs().nzcv, 0x6000_0000);
    }

    #[test]
    fn digest_ignores_step_and_tracks_every_field() {
        let a = obs();
        let mut b = a;
        b.step = 10;
        assert_eq!(a.digest(), b.digest());
        for i in 0..31 {
            let mut c = a;
            c.regs[i] ^= 1;
            assert_ne!(a.digest(), c.digest(), "x{i}");
        }
        let mut c = a;
        c.sp ^= 1;
        assert_ne!(a.digest(), c.digest());
        let mut c = a;
        c.pc ^= 4;
        assert_ne!(a.digest(), c.digest());
        let mut c = a;
        c.nzcv ^= 1 << 31;
        assert_ne!(a.digest(), c.digest());
    }

    #[test]
    fn diff_names_the_fields_that_differ() {
        let a = obs();
        let mut b = a;
        assert!(a.diff(&b).is_empty());
        b.regs[7] ^= 0xff;
        b.pc += 4;
        let d = a.diff(&b);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].0, "x7");
        assert_eq!(d[1], ("pc".to_string(), a.pc, a.pc + 4));
    }

    #[test]
    fn perturbation_flips_the_requested_register_only() {
        let a = obs();
        let mut b = a;
        b.perturb(&FaultPlan::PerturbRegister {
            step: 9,
            reg: 3,
            xor: 0x10,
            attempts: None,
        });
        assert_eq!(
            a.diff(&b),
            vec![("x3".to_string(), a.regs[3], a.regs[3] ^ 0x10)]
        );
    }

    #[test]
    fn strict_report_fails_on_any_mismatch_diagnostic_only_on_failed_points() {
        let mut r = FidelityReport::new(VerifyMode::Strict);
        assert!(r.passed());
        r.acquisition_errors.push((3, "boom".into()));
        assert!(!r.passed());

        let mut d = FidelityReport::new(VerifyMode::Diagnostic { max_attempts: 3 });
        d.mismatches.push(Mismatch {
            step: 1,
            boundary: BoundaryClass::Interior,
            field: "x1".into(),
            expected: 1,
            actual: 2,
            attempt: 1,
        });
        d.retries = 1;
        assert!(d.passed());
        assert!(!d.first_attempt_clean());
        d.failed_points.push(1);
        assert!(!d.passed());
    }
}
