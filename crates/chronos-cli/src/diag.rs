//! Diagnostics for failures a user can do something about.
//!
//! The one handled here is the kernel refusing `ptrace`. Chronos only ever
//! traces a program it started itself, which needs no special privilege on a
//! normal system, so a refusal means the environment forbids it. The message
//! says where to look and deliberately does not suggest switching protections
//! off for the whole machine.

use chronos_core::CoreError;
use chronos_ptrace::PtraceError;
use chronos_record::RecordError;

/// What to tell the user when the kernel will not let chronos trace.
pub const PTRACE_HINT: &str = "\
The kernel did not let chronos trace the program (ptrace was refused).
chronos only traces a program it starts itself, which needs no extra privilege on a
normal Linux system, so something in this environment forbids it:
  - a container: its seccomp profile blocks the ptrace system call, or the
    SYS_PTRACE capability was dropped. Allow ptrace for this one container, for
    example `docker run --cap-add=SYS_PTRACE ...` (Docker), or a securityContext with
    `capabilities: { add: [\"SYS_PTRACE\"] }` (Kubernetes).
  - kernel.yama.ptrace_scope is 3, which turns ptrace off for every process until the
    machine is rebooted (`cat /proc/sys/kernel/yama/ptrace_scope` shows it).
You do not need root, and you do not need to lower ptrace_scope for the whole machine:
the usual settings 0, 1 and 2 all allow a debugger to trace a program it launches.";

/// The ptrace-layer error inside an engine error, if that is what it is.
fn ptrace_error(e: &RecordError) -> Option<&PtraceError> {
    match e {
        RecordError::Ptrace(p) | RecordError::Core(CoreError::Ptrace(p)) => Some(p),
        _ => None,
    }
}

/// Whether a ptrace-layer error means "the kernel said no".
pub fn is_ptrace_refusal(e: &PtraceError) -> bool {
    let denied = |source: &std::io::Error| {
        matches!(
            source.raw_os_error(),
            Some(libc::EPERM) | Some(libc::EACCES)
        )
    };
    match e {
        PtraceError::Ptrace { source, .. } => denied(source),
        // The child asks to be traced and then execs. If the request was
        // refused it simply runs, so the debugger sees it exit (or get
        // killed) instead of stopping. Status 127 is the child reporting that
        // the program could not be executed at all, which is a different
        // problem.
        PtraceError::Launch { source, .. } => {
            let text = source.to_string();
            denied(source) || (text.contains("did not stop at exec") && !text.contains("code: 127"))
        }
        _ => false,
    }
}

/// The hint for an engine error, if it has one.
pub fn hint(e: &RecordError) -> Option<&'static str> {
    ptrace_error(e)
        .filter(|p| is_ptrace_refusal(p))
        .map(|_| PTRACE_HINT)
}

/// The engine's message, followed by the hint when there is one.
pub fn with_hint(e: &RecordError) -> String {
    match hint(e) {
        Some(hint) => format!("{e}\n{hint}"),
        None => e.to_string(),
    }
}

/// The hint for an error that reached `main`, wherever in its chain the
/// cause sits.
pub fn hint_for(e: &anyhow::Error) -> Option<&'static str> {
    e.chain().find_map(|cause| {
        if let Some(r) = cause.downcast_ref::<RecordError>() {
            return hint(r);
        }
        let p = match cause.downcast_ref::<CoreError>() {
            Some(CoreError::Ptrace(p)) => Some(p),
            _ => cause.downcast_ref::<PtraceError>(),
        };
        p.filter(|p| is_ptrace_refusal(p)).map(|_| PTRACE_HINT)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronos_arch::Pid;
    use std::io;

    fn refused(op: &'static str) -> PtraceError {
        PtraceError::Ptrace {
            op,
            pid: Pid(4242),
            addr: None,
            source: io::Error::from_raw_os_error(libc::EPERM),
        }
    }

    #[test]
    fn a_refused_ptrace_call_gets_the_hint_at_every_layer() {
        assert!(is_ptrace_refusal(&refused("PTRACE_SETOPTIONS")));
        let record = RecordError::Ptrace(refused("PTRACE_SETOPTIONS"));
        assert_eq!(hint(&record), Some(PTRACE_HINT));
        let core = RecordError::Core(CoreError::Ptrace(refused("PTRACE_CONT")));
        assert_eq!(hint(&core), Some(PTRACE_HINT));
        let text = with_hint(&record);
        assert!(text.starts_with(&record.to_string()));
        assert!(text.ends_with(PTRACE_HINT));

        let wrapped = anyhow::Error::new(refused("PTRACE_GETREGSET")).context("launching ./a");
        assert_eq!(hint_for(&wrapped), Some(PTRACE_HINT));
        let wrapped = anyhow::Error::new(record).context("recording ./a");
        assert_eq!(hint_for(&wrapped), Some(PTRACE_HINT));
    }

    #[test]
    fn a_target_that_ran_instead_of_stopping_gets_the_hint() {
        let ran_free = PtraceError::Launch {
            program: "./a".into(),
            source: io::Error::other(
                "target did not stop at exec: Some(Exited { code: 0 })".to_string(),
            ),
        };
        assert!(is_ptrace_refusal(&ran_free));
    }

    #[test]
    fn other_failures_get_no_hint() {
        let missing = PtraceError::Launch {
            program: "./nope".into(),
            source: io::Error::other(
                "target did not stop at exec: Some(Exited { code: 127 })".to_string(),
            ),
        };
        assert!(!is_ptrace_refusal(&missing));
        let gone = PtraceError::Ptrace {
            op: "PTRACE_CONT",
            pid: Pid(1),
            addr: None,
            source: io::Error::from_raw_os_error(libc::ESRCH),
        };
        assert!(!is_ptrace_refusal(&gone));
        assert_eq!(hint(&RecordError::Refused("imports read".into())), None);
        assert_eq!(hint(&RecordError::Ptrace(gone)), None);
        assert_eq!(hint_for(&anyhow::anyhow!("something else")), None);
    }

    #[test]
    fn the_hint_does_not_tell_anyone_to_weaken_the_whole_machine() {
        let lower = PTRACE_HINT.to_lowercase();
        for bad in [
            "ptrace_scope=0",
            "ptrace_scope = 0",
            "echo 0",
            "sudo",
            "--privileged",
            "seccomp=unconfined",
            "sysctl -w",
        ] {
            assert!(!lower.contains(bad), "hint must not suggest {bad:?}");
        }
    }
}
