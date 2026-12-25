//! C3: what the live backend says about the session is what the engine did.
//!
//! Start-up, the exited point, a refused target, stop reasons, stepping over
//! and into calls, and error codes, on real recordings.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod c_common;

use c_common::{brk, err, example, live, local, ok, repo};
use chronos_cli::ui::RecorderBackend;
use chronos_server::{
    BackendKind, Command, DebugBackend, ErrorCode, LocalsResponse, Registers, Status, StopReason,
    Timeline, Verb,
};

#[test]
fn a_session_is_initializing_until_started_and_then_at_the_end_of_the_recording() {
    let program = example("loop_counter");
    let stop = chronos_cli::session::default_stop(&program).unwrap();
    let mut b = RecorderBackend::new(&program, stop, &[repo().join("examples")]);

    // Nothing has been launched yet.
    assert!(b.startup());
    assert_eq!(b.state().status, Status::Initializing);
    assert_eq!(b.state().stop_reason, None);
    assert_eq!(b.registers(), Registers::unavailable());
    assert_eq!(b.timeline(), Timeline::none());
    assert_eq!(
        err(&mut b, Command::Step).code,
        ErrorCode::SessionFailed,
        "no command runs before the session exists"
    );
    let caps = b.capabilities();
    assert_eq!(caps.backend, BackendKind::Live);
    assert!(!caps.verbs.contains(&Verb::Finish));
    assert!(caps.verbs.contains(&Verb::Next) && caps.verbs.contains(&Verb::ReverseNext));

    b.start();
    let state = b.state();
    assert_eq!(state.status, Status::Stopped);
    assert_eq!(state.error, None);
    assert_eq!(state.exit_code, None);
    // The documented initial position: the final recorded point.
    assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));
    let tl = b.timeline();
    assert!(tl.recording);
    assert!(tl.total_steps > 1000);
    assert_eq!(tl.current_step, tl.total_steps);
    assert_eq!(tl.checkpoints[0].step, 0);
    // Recording stopped at the last line of main, a live point.
    let loc = state.location.expect("location");
    assert_eq!((loc.file.as_str(), loc.line), ("loop_counter.c", 12));
    assert!(state.pc.starts_with("0x"));
    let regs = b.registers();
    assert!(regs.available);
    assert_eq!(regs.gprs.len(), 31);
    assert_eq!(
        u64::from_str_radix(regs.pc.trim_start_matches("0x"), 16).unwrap(),
        u64::from_str_radix(state.pc.trim_start_matches("0x"), 16).unwrap()
    );
    assert_eq!(local(&b.locals(0), "counter"), "4950");
    // Starting twice does not record twice.
    b.start();
    assert_eq!(b.timeline().total_steps, tl.total_steps);
}

#[test]
fn a_recording_that_ends_in_exit_ends_at_an_exited_point_with_nothing_to_read() {
    // exit_code.c computes 3 + 4 and calls _exit with it.
    let mut b = live("exit_code", true);
    let state = b.state();
    assert_eq!(state.status, Status::Exited);
    assert_eq!(state.exit_code, Some(7));
    assert_eq!(state.error, None);
    assert_eq!(state.pc, "");
    assert_eq!(state.location, None);
    assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));
    let total = b.timeline().total_steps;
    assert_eq!(b.timeline().current_step, total);

    // No process, so no registers, variables or frames; and no zeros.
    assert_eq!(b.registers(), Registers::unavailable());
    assert_eq!(b.locals(0), LocalsResponse::unavailable());
    assert!(b.stack().is_empty());

    // One instruction back there is a process again.
    let state = ok(&mut b, Command::ReverseStepi);
    assert_eq!(state.status, Status::Stopped);
    assert_eq!(state.exit_code, None);
    assert_eq!(state.stop_reason, Some(StopReason::Step));
    assert!(state.pc.starts_with("0x"));
    let regs = b.registers();
    assert!(regs.available);
    assert!(regs.gprs.iter().any(|r| r.value != "0x0000000000000000"));
    assert!(!b.stack().is_empty());

    // Back in main the variables are readable, and a frame that does not
    // exist is unavailable rather than empty.
    ok(&mut b, brk("exit_code.c", 9));
    let state = ok(&mut b, Command::ReverseContinue);
    assert_eq!(state.location.as_ref().unwrap().line, 9);
    let locals = b.locals(0);
    assert!(locals.available);
    assert_eq!(local(&locals, "code"), "7");
    assert_eq!(b.locals(40), LocalsResponse::unavailable());

    // Forward again: nothing to stop at, so the end, which is the exit.
    let state = ok(&mut b, Command::Continue);
    assert_eq!(state.status, Status::Exited);
    assert_eq!(state.exit_code, Some(7));
    assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));
    assert_eq!(b.registers(), Registers::unavailable());
    // Stepping forward at the end stays there and says so.
    for cmd in [Command::Stepi, Command::Step, Command::Next] {
        let state = ok(&mut b, cmd);
        assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));
        assert_eq!(b.timeline().current_step, total);
    }
}

#[test]
fn a_refused_target_is_a_failed_session_with_the_engines_message() {
    // clock_reader.c calls clock_gettime, which the engine cannot replay.
    let mut b = live("clock_reader", false);
    let state = b.state();
    assert_eq!(state.status, Status::Failed);
    let message = state.error.expect("the engine's message");
    assert!(message.contains("cannot record faithfully"), "{message}");
    assert!(message.contains("clock_gettime"), "{message}");
    assert_eq!(state.exit_code, None);
    assert_eq!(state.stop_reason, None);
    assert_eq!(state.pc, "");
    assert!(state.breakpoints.is_empty());

    assert_eq!(b.timeline(), Timeline::none());
    assert_eq!(b.registers(), Registers::unavailable());
    assert_eq!(b.locals(0), LocalsResponse::unavailable());
    assert!(b.stack().is_empty());
    for cmd in [
        Command::Seek(0),
        Command::Continue,
        brk("clock_reader.c", 5),
    ] {
        let e = err(&mut b, cmd);
        assert_eq!(e.code, ErrorCode::SessionFailed);
        assert!(e.message.contains("clock_gettime"), "{}", e.message);
    }
    // It stays failed.
    b.start();
    assert_eq!(b.state().status, Status::Failed);
}

#[test]
fn stop_reasons_are_the_engines_outcomes() {
    let mut b = live("loop_counter", false);
    let total = b.timeline().total_steps;

    // No breakpoints: a continue is never reported as a breakpoint.
    let state = ok(&mut b, Command::ReverseContinue);
    assert_eq!(state.stop_reason, Some(StopReason::StartOfHistory));
    assert_eq!(b.timeline().current_step, 0);
    assert_eq!(state.location.as_ref().unwrap().line, 4);
    // Moving back at the start stays there and says so.
    for cmd in [
        Command::ReverseStepi,
        Command::ReverseStep,
        Command::ReverseNext,
        Command::ReverseContinue,
    ] {
        let state = ok(&mut b, cmd);
        assert_eq!(state.stop_reason, Some(StopReason::StartOfHistory));
        assert_eq!(b.timeline().current_step, 0);
    }
    let state = ok(&mut b, Command::Continue);
    assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));
    assert_eq!(b.timeline().current_step, total);

    // A seek is a seek, an instruction step is a step.
    let state = ok(&mut b, Command::Seek(50));
    assert_eq!(state.stop_reason, Some(StopReason::Seek));
    let state = ok(&mut b, Command::Stepi);
    assert_eq!(state.stop_reason, Some(StopReason::Step));
    assert_eq!(b.timeline().current_step, 51);
    let state = ok(&mut b, Command::ReverseStepi);
    assert_eq!(state.stop_reason, Some(StopReason::Step));
    assert_eq!(b.timeline().current_step, 50);

    // A continue that does hit names the breakpoint the engine reported.
    let id = ok(&mut b, brk("loop_counter.c", 10)).breakpoints[0].id;
    let state = ok(&mut b, Command::Continue);
    assert_eq!(
        state.stop_reason,
        Some(StopReason::Breakpoint { breakpoint_id: id })
    );
    assert_eq!(state.location.as_ref().unwrap().line, 10);
    // The next continue has nothing left to hit.
    let state = ok(&mut b, Command::Continue);
    assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));

    // A seek outside the recording is refused with the engine's words and
    // the session stays put.
    let e = err(&mut b, Command::Seek(total + 1));
    assert_eq!(e.code, ErrorCode::OutOfRange);
    assert_eq!(
        e.message,
        format!(
            "step {} is outside the recording (valid steps are 0..={total})",
            total + 1
        )
    );
    assert_eq!(b.timeline().current_step, total);
    assert_eq!(
        b.state().stop_reason,
        Some(StopReason::EndOfRecording),
        "a refused command does not change why the session is where it is"
    );
}

#[test]
fn next_steps_over_a_call_and_step_goes_into_it() {
    // recursion.c: main (line 14) calls recurse(5); recurse starts at line 4.
    let mut b = live("recursion", false);
    ok(&mut b, Command::Seek(0));
    let at = |b: &mut RecorderBackend| {
        let frames = b.stack();
        (frames[0].function.clone(), frames[0].line)
    };
    assert_eq!(at(&mut b), ("main".to_owned(), 14));

    // `next` runs the whole call and stops on the next line of main.
    let state = ok(&mut b, Command::Next);
    assert_eq!(state.stop_reason, Some(StopReason::Step));
    assert_eq!(at(&mut b), ("main".to_owned(), 15));
    let after_call = b.timeline().current_step;
    assert_eq!(local(&b.locals(0), "result"), "30"); // 10+8+6+4+2+0

    // `reverse_next` goes back over the call to the line that made it.
    ok(&mut b, Command::ReverseNext);
    assert_eq!(at(&mut b), ("main".to_owned(), 14));
    assert_eq!(b.timeline().current_step, 0);

    // `step` goes into the call instead: first the function's opening line
    // (its prologue), then its first statement.
    ok(&mut b, Command::Step);
    assert_eq!(at(&mut b), ("recurse".to_owned(), 3));
    ok(&mut b, Command::Step);
    assert_eq!(at(&mut b), ("recurse".to_owned(), 4));
    assert!(b.timeline().current_step < after_call);
    assert_eq!(local(&b.locals(0), "n"), "5");
    assert_eq!(b.stack()[1].function, "main");

    // `reverse_step` from the line after the call does not skip the call:
    // it first lands on the part of line 14 that ran after the call returned
    // (where `reverse_next` went to step 0), and from there goes into the
    // callee.
    ok(&mut b, Command::Seek(after_call));
    ok(&mut b, Command::ReverseStep);
    assert_eq!(at(&mut b), ("main".to_owned(), 14));
    assert!(b.timeline().current_step > 0);
    ok(&mut b, Command::ReverseStep);
    assert_eq!(at(&mut b).0, "recurse");
}

#[test]
fn an_interrupt_that_arrives_between_commands_does_not_break_the_next_one() {
    let mut b = live("loop_counter", false);
    let interrupt = b.interrupt().expect("the live backend can be interrupted");
    // Nothing is running, so this request is stale by the time a command
    // starts. The command must run normally.
    interrupt();
    interrupt();
    let state = ok(&mut b, Command::Seek(100));
    assert_eq!(state.stop_reason, Some(StopReason::Seek));
    assert_eq!(b.timeline().current_step, 100);
    interrupt();
    let state = ok(&mut b, Command::ReverseContinue);
    assert_eq!(state.stop_reason, Some(StopReason::StartOfHistory));
    interrupt();
    ok(&mut b, Command::Seek(0)); // already there: nothing to replay
    ok(&mut b, Command::Stepi);
    assert_eq!(b.timeline().current_step, 1);
}
