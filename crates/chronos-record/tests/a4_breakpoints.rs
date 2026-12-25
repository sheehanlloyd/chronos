//! A4: source identity and breakpoint semantics.
//!
//! Source identity is (file, line), so moving between two files at the same line
//! number is a stop. `reverse_next`/`forward_next` do not stop inside callees.
//! Breakpoints belong to the engine: one breakpoint covers every address at
//! which its line begins, a hit at step S means the PC at S is one of those
//! addresses, and continue reports a hit, the start of history or the end of the
//! recording as three different outcomes.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod a_common;

use a_common::example;
use chronos_record::{BreakpointId, ContinueOutcome, RecordError, Recorder, StepOutcome};

/// `(file name, line, function)` at the current position.
fn here(rec: &Recorder) -> (String, u64, String) {
    let row = rec
        .source_row()
        .expect("source row")
        .expect("line info here");
    let file = row.file.rsplit('/').next().unwrap().to_string();
    let frames = rec.inferior().unwrap().backtrace().expect("backtrace");
    let function = frames[0].function.clone().unwrap_or_default();
    (file, row.line, function)
}

fn depth(rec: &Recorder) -> usize {
    rec.inferior()
        .unwrap()
        .backtrace()
        .expect("backtrace")
        .len()
}

fn int(rec: &Recorder, expr: &str) -> i64 {
    rec.print(expr)
        .unwrap_or_else(|e| panic!("print {expr}: {e}"))
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("{expr} is not an integer: {e}"))
}

fn hit_step(outcome: ContinueOutcome, id: BreakpointId) -> u64 {
    match outcome {
        ContinueOutcome::Breakpoint { id: hit, step } if hit == id => step,
        other => panic!("expected a hit of breakpoint {id}, got {other:?}"),
    }
}

#[test]
fn crossing_files_at_the_same_line_number_is_a_stop() {
    // cross_file_a.c:7 calls cross_callee, whose entire body is cross_file_b.c:7.
    let mut rec =
        Recorder::record_until(&example("cross_file"), &[], "cross_file_a.c", 8).expect("record");
    assert_eq!(here(&rec), ("cross_file_a.c".into(), 8, "main".into()));

    // Backward: the rest of line 7 in main (after the call returned), then the
    // callee in the other file at the same line number, then the start of line 7
    // in main, then line 6.
    assert!(matches!(
        rec.reverse_step().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(here(&rec), ("cross_file_a.c".into(), 7, "main".into()));
    let after_call = rec.current_step();

    assert!(matches!(
        rec.reverse_step().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(
        here(&rec),
        ("cross_file_b.c".into(), 7, "cross_callee".into()),
        "the callee is a stop even though its line number equals the call site's"
    );
    let callee_entry = rec.current_step();
    assert!(callee_entry < after_call);

    assert!(matches!(
        rec.reverse_step().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(here(&rec), ("cross_file_a.c".into(), 7, "main".into()));
    let before_call = rec.current_step();
    assert!(before_call < callee_entry);

    // Forward again visits the same three places in the opposite order.
    assert_eq!(
        rec.forward_step().unwrap(),
        StepOutcome::Moved { step: callee_entry }
    );
    assert_eq!(
        here(&rec),
        ("cross_file_b.c".into(), 7, "cross_callee".into())
    );
    assert_eq!(
        rec.forward_step().unwrap(),
        StepOutcome::Moved { step: after_call }
    );
    assert_eq!(here(&rec), ("cross_file_a.c".into(), 7, "main".into()));
    assert!(matches!(
        rec.forward_step().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(here(&rec), ("cross_file_a.c".into(), 8, "main".into()));

    // Stepping over the call from the start of line 7 does not stop in the
    // callee: next goes straight to line 8, and reverse-next comes straight back.
    rec.seek(before_call).unwrap();
    assert!(matches!(
        rec.forward_next().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(here(&rec), ("cross_file_a.c".into(), 8, "main".into()));
    assert_eq!(
        rec.reverse_next().unwrap(),
        StepOutcome::Moved { step: before_call }
    );
}

#[test]
fn breakpoint_in_a_recursive_function_hits_once_per_activation() {
    // recurse(5) calls itself down to recurse(0); line 4 is `int local = n * 2;`.
    let mut rec =
        Recorder::record_until(&example("recursion"), &[], "recursion.c", 15).expect("record");
    let total = rec.total_steps();
    let id = rec.add_breakpoint("recursion.c", 4).expect("breakpoint");
    let info = rec.breakpoints();
    assert_eq!(info.len(), 1);
    assert_eq!((info[0].id, info[0].line), (id, 4));
    assert!(info[0].file.ends_with("recursion.c"));
    assert_eq!(info[0].hits, 6, "one hit per activation: {info:?}");

    // Backward from the end: the activations in reverse order, n = 0 first.
    let mut steps = Vec::new();
    for n in 0..=5 {
        let step = hit_step(rec.reverse_continue().unwrap(), id);
        assert_eq!(rec.current_step(), step);
        assert_eq!(here(&rec), ("recursion.c".into(), 4, "recurse".into()));
        assert_eq!(int(&rec, "n"), n, "activation order going backward");
        // A hit means the line is about to execute: the PC is at the breakpoint.
        assert!(info[0].addrs.contains(&rec.pc().unwrap()));
        steps.push(step);
    }
    assert!(
        steps.windows(2).all(|w| w[0] > w[1]),
        "strictly earlier: {steps:?}"
    );

    // Frame selection reads a caller's variables and is reset by the next move.
    // The session is at the outermost activation (n = 5); its caller is main.
    rec.select_frame(1).expect("select the caller");
    assert!(rec.print("n").is_err(), "main has no n");
    assert!(rec.select_frame(99).is_err(), "no such frame");
    assert_eq!(
        rec.stepi().unwrap(),
        StepOutcome::Moved { step: steps[5] + 1 }
    );
    assert_eq!(
        int(&rec, "n"),
        5,
        "back to the innermost frame after a move"
    );
    rec.seek(steps[5]).unwrap();

    // Nothing earlier: an explicit start-of-history outcome, at step 0.
    assert_eq!(
        rec.reverse_continue().unwrap(),
        ContinueOutcome::StartOfHistory
    );
    assert_eq!(rec.current_step(), 0);
    // And again from step 0: still no hit, still at step 0.
    assert_eq!(
        rec.reverse_continue().unwrap(),
        ContinueOutcome::StartOfHistory
    );
    assert_eq!(rec.current_step(), 0);

    // Forward: the same six points in the opposite order, then the end.
    for (n, expected) in (0..=5).rev().zip(steps.iter().rev()) {
        assert_eq!(hit_step(rec.forward_continue().unwrap(), id), *expected);
        assert_eq!(int(&rec, "n"), n);
    }
    assert_eq!(
        rec.forward_continue().unwrap(),
        ContinueOutcome::EndOfRecording
    );
    assert_eq!(rec.current_step(), total);
}

#[test]
fn reverse_next_does_not_stop_inside_callees_but_reverse_step_does() {
    let mut rec =
        Recorder::record_until(&example("recursion"), &[], "recursion.c", 15).expect("record");
    // Line 10 is `return local + recurse(n - 1);`. Stop where the outermost
    // activation (n = 5) is about to run it.
    let id = rec.add_breakpoint("recursion.c", 10).expect("breakpoint");
    rec.seek(0).unwrap();
    let call_line = hit_step(rec.forward_continue().unwrap(), id);
    assert_eq!(int(&rec, "n"), 5);
    let frames = depth(&rec);

    // next: over the whole recursion, to the following line of the same frame.
    assert!(matches!(
        rec.forward_next().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(here(&rec), ("recursion.c".into(), 11, "recurse".into()));
    assert_eq!((int(&rec, "n"), depth(&rec)), (5, frames));
    let after = rec.current_step();

    // reverse-next from there: back over the whole recursion to where line 10
    // began in this same activation.
    assert_eq!(
        rec.reverse_next().unwrap(),
        StepOutcome::Moved { step: call_line }
    );
    assert_eq!(here(&rec), ("recursion.c".into(), 10, "recurse".into()));
    assert_eq!((int(&rec, "n"), depth(&rec)), (5, frames));

    // reverse-step from the same place stops later in history: at the part of
    // line 10 that runs after the inner call has returned.
    rec.seek(after).unwrap();
    let landed = match rec.reverse_step().unwrap() {
        StepOutcome::Moved { step } => step,
        other => panic!("{other:?}"),
    };
    assert!(
        landed > call_line && landed < after,
        "{call_line} < {landed} < {after}"
    );
    assert_eq!(here(&rec), ("recursion.c".into(), 10, "recurse".into()));
    // One more reverse-step enters the callee that had just returned.
    assert!(matches!(
        rec.reverse_step().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(here(&rec).2, "recurse");
    assert_eq!((int(&rec, "n"), depth(&rec)), (4, frames + 1));

    // step from the call line goes into the callee; next did not.
    rec.seek(call_line).unwrap();
    assert!(matches!(
        rec.forward_step().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(depth(&rec), frames + 1);

    // From the end of the recording, reverse-next stays in main while
    // reverse-step goes into the function that had just returned.
    rec.seek(rec.total_steps()).unwrap();
    assert!(matches!(
        rec.reverse_next().unwrap(),
        StepOutcome::Moved { .. }
    ));
    assert_eq!(here(&rec), ("recursion.c".into(), 14, "main".into()));
    rec.seek(rec.total_steps()).unwrap();
    rec.reverse_step().unwrap();
    assert_eq!(here(&rec), ("recursion.c".into(), 14, "main".into()));
    rec.reverse_step().unwrap();
    assert_eq!(here(&rec).2, "recurse");
}

#[test]
fn a_line_with_several_addresses_is_one_breakpoint_covering_all_of_them() {
    // loop_counter.c:6 is `for (int i = 0; i < 100; i++)`: the compiler emits the
    // initialisation in one place and the increment and test in another.
    let mut rec = Recorder::record_until(&example("loop_counter"), &[], "loop_counter.c", 10)
        .expect("record");
    let id = rec.add_breakpoint("loop_counter.c", 6).expect("breakpoint");
    let info = rec.breakpoints().remove(0);
    assert_eq!(
        info.addrs.len(),
        2,
        "two places where line 6 begins: {info:?}"
    );
    assert_eq!(
        info.hits, 101,
        "entered once for the initialisation and once per iteration for the increment"
    );

    // Both addresses really stop execution.
    rec.seek(0).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    let mut hits = 0;
    while let ContinueOutcome::Breakpoint { id: hit, step } = rec.forward_continue().unwrap() {
        assert_eq!(hit, id);
        assert_eq!(rec.current_step(), step);
        assert_eq!(here(&rec).1, 6);
        seen.insert(rec.pc().unwrap());
        hits += 1;
        if hits == 5 {
            break;
        }
    }
    assert_eq!(hits, 5);
    assert_eq!(seen.len(), 2, "hits came from both addresses: {seen:?}");
}

#[test]
fn removing_one_of_two_breakpoints_leaves_the_other() {
    let mut rec = Recorder::record_until(&example("use_after_free"), &[], "use_after_free.c", 25)
        .expect("record");
    let first_write = rec.add_breakpoint("use_after_free.c", 16).expect("bp 16");
    let bad_write = rec.add_breakpoint("use_after_free.c", 22).expect("bp 22");
    assert_ne!(first_write, bad_write);
    assert_eq!(rec.breakpoints().len(), 2);

    // With both set, going back from the end stops at line 22 first.
    hit_step(rec.reverse_continue().unwrap(), bad_write);
    assert_eq!(here(&rec).1, 22);

    // Remove it and start again from the end: line 22 no longer stops, line 16
    // (`p->value = 42;`) does, and after that there is nothing.
    rec.remove_breakpoint(bad_write).expect("remove");
    assert_eq!(rec.breakpoints().len(), 1);
    rec.seek(rec.total_steps()).unwrap();
    hit_step(rec.reverse_continue().unwrap(), first_write);
    assert_eq!(here(&rec).1, 16);
    assert_eq!(
        rec.reverse_continue().unwrap(),
        ContinueOutcome::StartOfHistory
    );
    // Forward from the start: line 16 once, then the end, never line 22.
    hit_step(rec.forward_continue().unwrap(), first_write);
    assert_eq!(
        rec.forward_continue().unwrap(),
        ContinueOutcome::EndOfRecording
    );

    // With no breakpoints at all, continue runs to the ends.
    rec.remove_breakpoint(first_write).expect("remove");
    assert_eq!(
        rec.reverse_continue().unwrap(),
        ContinueOutcome::StartOfHistory
    );
    assert_eq!(rec.current_step(), 0);
    assert_eq!(
        rec.forward_continue().unwrap(),
        ContinueOutcome::EndOfRecording
    );
    assert_eq!(rec.current_step(), rec.total_steps());
}

#[test]
fn duplicate_invalid_and_unresolvable_breakpoints() {
    let mut rec = Recorder::record_until(&example("loop_counter"), &[], "loop_counter.c", 10)
        .expect("record");

    // Adding the same location twice gives the same breakpoint.
    let a = rec.add_breakpoint("loop_counter.c", 7).expect("bp");
    let again = rec.add_breakpoint("loop_counter.c", 7).expect("bp again");
    assert_eq!(a, again);
    assert_eq!(rec.breakpoints().len(), 1);

    // A line without code resolves to the next line that has code (line 5 is
    // blank, line 6 is the loop header), and the breakpoint says so.
    let slid = rec
        .add_breakpoint("loop_counter.c", 5)
        .expect("bp on a blank line");
    assert_ne!(slid, a);
    assert_eq!(rec.breakpoints()[1].line, 6);
    assert_eq!(rec.add_breakpoint("loop_counter.c", 6).unwrap(), slid);

    // Unknown ids are typed errors, including an id that was valid before.
    assert!(matches!(
        rec.remove_breakpoint(BreakpointId(999)),
        Err(RecordError::NoSuchBreakpoint(999))
    ));
    rec.remove_breakpoint(a).expect("remove");
    assert!(matches!(
        rec.remove_breakpoint(a),
        Err(RecordError::NoSuchBreakpoint(_))
    ));
    // Ids are not reused.
    let b = rec.add_breakpoint("loop_counter.c", 7).expect("bp");
    assert!(b.0 > slid.0);

    // No such file, no such line, and a name that only matches part of a file
    // name are all "no code here".
    for (file, line) in [
        ("nope.c", 1u64),
        ("loop_counter.c", 10_000),
        ("counter.c", 7),
    ] {
        match rec.add_breakpoint(file, line) {
            Err(RecordError::NoCodeAt { file: f, line: l }) => {
                assert_eq!((f.as_str(), l), (file, line))
            }
            other => panic!("{file}:{line} should have no code, got {other:?}"),
        }
    }
    assert_eq!(rec.breakpoints().len(), 2);
}

#[test]
fn breakpoint_on_a_symbol_stops_at_its_address() {
    let mut rec =
        Recorder::record_until(&example("recursion"), &[], "recursion.c", 15).expect("record");
    let id = rec
        .add_breakpoint_symbol("recurse")
        .expect("symbol breakpoint");
    assert_eq!(rec.add_breakpoint_symbol("recurse").unwrap(), id);
    let info = rec.breakpoints().remove(0);
    assert_eq!(info.symbol.as_deref(), Some("recurse"));
    assert_eq!((info.file.as_str(), info.line), ("", 0));
    assert_eq!(info.addrs.len(), 1);
    assert_eq!(info.hits, 6, "entered once per activation");

    // A symbol breakpoint and a line breakpoint are different breakpoints even
    // when they are in the same function.
    let line = rec
        .add_breakpoint("recursion.c", 4)
        .expect("line breakpoint");
    assert_ne!(line, id);

    // Going back from the end, the body line of the innermost activation comes
    // first, then that activation's entry.
    hit_step(rec.reverse_continue().unwrap(), line);
    let entry = hit_step(rec.reverse_continue().unwrap(), id);
    assert_eq!(rec.pc().unwrap(), info.addrs[0]);
    assert_eq!(rec.current_step(), entry);

    match rec.add_breakpoint_symbol("no_such_symbol") {
        Err(RecordError::NoSuchSymbol(name)) => assert_eq!(name, "no_such_symbol"),
        other => panic!("expected NoSuchSymbol, got {other:?}"),
    }
}

#[test]
fn an_ambiguous_file_name_is_an_error_naming_the_candidates() {
    // same_name is built from left/part.c and right/part.c.
    let mut rec = Recorder::record_until(&example("same_name"), &[], "main.c", 11).expect("record");
    match rec.add_breakpoint("part.c", 2) {
        Err(RecordError::AmbiguousFile { file, candidates }) => {
            assert_eq!(file, "part.c");
            assert_eq!(candidates.len(), 2, "{candidates:?}");
            assert!(candidates.iter().any(|c| c.ends_with("left/part.c")));
            assert!(candidates.iter().any(|c| c.ends_with("right/part.c")));
        }
        other => panic!("expected an ambiguity error, got {other:?}"),
    }
    assert!(rec.breakpoints().is_empty());

    // Enough of the path makes it unique, and each one stops in its own file.
    let left = rec.add_breakpoint("left/part.c", 2).expect("left");
    let right = rec.add_breakpoint("right/part.c", 2).expect("right");
    assert_ne!(left, right);
    hit_step(rec.reverse_continue().unwrap(), right);
    assert_eq!(here(&rec), ("part.c".into(), 2, "right_part".into()));
    hit_step(rec.reverse_continue().unwrap(), left);
    assert_eq!(here(&rec), ("part.c".into(), 2, "left_part".into()));
}
