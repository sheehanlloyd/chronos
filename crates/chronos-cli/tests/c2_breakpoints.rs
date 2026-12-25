//! C2: the engine's breakpoint list is the only one.
//!
//! Drives the live web backend ([`RecorderBackend`]) over a real recording
//! and checks that what it reports is the engine's list, that deleting a
//! breakpoint really stops it from stopping execution in either direction,
//! and that duplicates and unknown ids behave as documented in
//! `docs/UI_API.md`.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod c_common;

use c_common::{brk, err, live, local, ok};
use chronos_server::{BreakTarget, Command, DebugBackend, ErrorCode, Status, StopReason};

const FILE: &str = "loop_counter.c";

#[test]
fn deleting_a_breakpoint_removes_it_from_the_engine() {
    let mut b = live("loop_counter", false);
    let state = b.state();
    assert_eq!(state.status, Status::Stopped);
    assert!(state.breakpoints.is_empty());
    let total = b.timeline().total_steps;
    assert_eq!(
        b.timeline().current_step,
        total,
        "a new session is at the end"
    );
    assert_eq!(b.timeline().hits, Some(Vec::new()));

    // Two breakpoints: the loop body (line 7) and the printf (line 10).
    let state = ok(&mut b, brk(FILE, 7));
    let body = state.breakpoints[0].clone();
    let state = ok(&mut b, brk(FILE, 10));
    assert_eq!(state.breakpoints.len(), 2);
    let printf = state.breakpoints[1].clone();
    assert_ne!(body.id, printf.id);
    assert_eq!((body.line, printf.line), (7, 10));
    assert_eq!(body.file, "loop_counter.c");
    assert!(body.source_id.is_some());
    assert_eq!(body.symbol, None);
    // The loop body runs once per iteration, the printf once.
    assert_eq!((body.hits, printf.hits), (100, 1));

    // What the API lists is what the engine holds: ids, addresses, hits.
    let engine = b.session().expect("started").recorder().breakpoints();
    assert_eq!(engine.len(), 2);
    for (wire, eng) in state.breakpoints.iter().zip(&engine) {
        assert_eq!(wire.id, eng.id.0);
        assert_eq!(wire.hits, eng.hits);
        let addrs: Vec<String> = eng.addrs.iter().map(|a| a.to_string()).collect();
        assert_eq!(wire.addrs, addrs);
        assert!(!wire.addrs.is_empty());
    }
    // The timeline lists every hit of both, in step order.
    let hits = b.timeline().hits.expect("hits are listed");
    assert_eq!(hits.len(), 101);
    assert!(hits.windows(2).all(|w| w[0].step < w[1].step));
    assert_eq!(
        hits.iter().filter(|h| h.breakpoint_id == body.id).count(),
        100
    );
    assert_eq!(hits.last().unwrap().breakpoint_id, printf.id);

    // With both set, going back from the end stops at the printf first.
    let state = ok(&mut b, Command::ReverseContinue);
    assert_eq!(
        state.stop_reason,
        Some(StopReason::Breakpoint {
            breakpoint_id: printf.id
        })
    );
    assert_eq!(state.location.as_ref().unwrap().line, 10);
    let printf_step = b.timeline().current_step;
    assert_eq!(printf_step, hits.last().unwrap().step);

    // Delete the printf breakpoint. The list shrinks to the other one.
    ok(&mut b, Command::Seek(total));
    let state = ok(&mut b, Command::Delete(printf.id));
    assert_eq!(state.breakpoints.len(), 1);
    assert_eq!(state.breakpoints[0].id, body.id);
    assert_eq!(b.session().unwrap().recorder().breakpoints().len(), 1);
    assert_eq!(b.timeline().hits.expect("listed").len(), 100);

    // Reverse-continue now passes line 10 and lands on the remaining
    // breakpoint: the last loop iteration, i == 99, before `counter += i`.
    let state = ok(&mut b, Command::ReverseContinue);
    assert_eq!(
        state.stop_reason,
        Some(StopReason::Breakpoint {
            breakpoint_id: body.id
        })
    );
    assert_eq!(state.location.as_ref().unwrap().line, 7);
    let last_body_step = b.timeline().current_step;
    assert!(last_body_step < printf_step);
    let locals = b.locals(0);
    assert_eq!(local(&locals, "i"), "99");
    assert_eq!(local(&locals, "counter"), (0..99).sum::<i64>().to_string());

    // Forward from there the removed location no longer stops execution:
    // nothing is hit and the recording runs out.
    let state = ok(&mut b, Command::Continue);
    assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));
    assert_eq!(b.timeline().current_step, total);

    // One more hit back is the iteration before (i == 98), not line 10.
    ok(&mut b, Command::ReverseContinue);
    let state = ok(&mut b, Command::ReverseContinue);
    assert_eq!(state.location.as_ref().unwrap().line, 7);
    assert_eq!(local(&b.locals(0), "i"), "98");

    // With the last breakpoint deleted too, nothing stops either direction.
    ok(&mut b, Command::Delete(body.id));
    let state = ok(&mut b, Command::ReverseContinue);
    assert_eq!(state.stop_reason, Some(StopReason::StartOfHistory));
    assert_eq!(b.timeline().current_step, 0);
    let state = ok(&mut b, Command::Continue);
    assert_eq!(state.stop_reason, Some(StopReason::EndOfRecording));
    assert!(state.breakpoints.is_empty());
}

#[test]
fn duplicates_unknown_ids_and_bad_targets_behave_as_documented() {
    let mut b = live("loop_counter", false);

    // The same location twice is one breakpoint with one id.
    let first = ok(&mut b, brk(FILE, 7)).breakpoints;
    let again = ok(&mut b, brk(FILE, 7)).breakpoints;
    assert_eq!(first, again);
    assert_eq!(again.len(), 1);
    let body = again[0].id;

    // A line without code (line 5 is blank) moves to the next line that has
    // some, and the breakpoint reports the line it is really on...
    let state = ok(&mut b, brk(FILE, 5));
    assert_eq!(state.breakpoints.len(), 2);
    let head = state.breakpoints[1].clone();
    assert_eq!(head.line, 6);
    // ...the `for` line was compiled in more than one piece.
    assert!(head.addrs.len() >= 2, "{:?}", head.addrs);
    // Asking for that line directly is the same breakpoint again.
    let state = ok(&mut b, brk(FILE, 6));
    assert_eq!(state.breakpoints.len(), 2);
    assert_eq!(state.breakpoints[1].id, head.id);

    // A function name is a breakpoint on that symbol: no file, no line.
    let state = ok(&mut b, Command::Break(BreakTarget::Function("main".into())));
    let on_main = state.breakpoints[2].clone();
    assert_eq!(on_main.symbol.as_deref(), Some("main"));
    assert_eq!((on_main.file.as_str(), on_main.line), ("", 0));
    assert_eq!(on_main.source_id, None);
    assert_eq!(on_main.addrs.len(), 1);
    let state = ok(&mut b, Command::Break(BreakTarget::Function("main".into())));
    assert_eq!(state.breakpoints.len(), 3, "the same symbol twice is one");

    // Unknown ids: never set, and already deleted.
    let before = b.state();
    let e = err(&mut b, Command::Delete(999));
    assert_eq!(e.code, ErrorCode::UnknownBreakpoint);
    assert_eq!(e.message, "no breakpoint with id 999");
    ok(&mut b, Command::Delete(head.id));
    let e = err(&mut b, Command::Delete(head.id));
    assert_eq!(e.code, ErrorCode::UnknownBreakpoint);
    // A failed delete changes nothing.
    assert_eq!(b.state().breakpoints.len(), before.breakpoints.len() - 1);
    // Ids are not reused: the location that was deleted comes back with a
    // new one.
    let state = ok(&mut b, brk(FILE, 6));
    let new_head = state.breakpoints.last().unwrap();
    assert_eq!(new_head.line, 6);
    assert!(new_head.id > on_main.id);
    assert!(state.breakpoints.iter().any(|bp| bp.id == body));

    // Targets that do not exist are invalid arguments, with the engine's
    // message, and leave the list alone.
    let count = b.state().breakpoints.len();
    let e = err(&mut b, brk("no_such_file.c", 3));
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    let e = err(&mut b, brk(FILE, 9999));
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    assert!(e.message.contains("no code at"), "{}", e.message);
    let e = err(
        &mut b,
        Command::Break(BreakTarget::Function("no_such_function".into())),
    );
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    assert!(e.message.contains("no_such_function"), "{}", e.message);
    assert_eq!(b.state().breakpoints.len(), count);
}

#[test]
fn two_files_with_the_same_name_are_told_apart() {
    let mut b = live("same_name", false);
    let sources = b.sources();
    let id_of = |file: &str| {
        sources
            .iter()
            .find(|s| s.file == file)
            .unwrap_or_else(|| panic!("{file} not in {sources:?}"))
            .id
            .clone()
    };
    let left = id_of("same_name/left/part.c");
    let right = id_of("same_name/right/part.c");
    assert_ne!(left, right);
    assert!(b.source(&left).unwrap().lines[0].contains("left_part"));
    assert!(b.source(&right).unwrap().lines[0].contains("right_part"));

    // The bare name fits both files; the engine says so and nothing is set.
    let e = err(&mut b, brk("part.c", 2));
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    assert!(e.message.contains("ambiguous"), "{}", e.message);
    assert!(e.message.contains("left/part.c") && e.message.contains("right/part.c"));
    assert!(b.state().breakpoints.is_empty());

    // The names the source list shows pick one file each.
    let state = ok(&mut b, brk("same_name/left/part.c", 2));
    let state2 = ok(&mut b, brk("same_name/right/part.c", 2));
    assert_eq!(
        state.breakpoints[0].source_id.as_deref(),
        Some(left.as_str())
    );
    let bps = state2.breakpoints;
    assert_eq!(bps.len(), 2);
    assert_eq!(bps[1].source_id.as_deref(), Some(right.as_str()));
    assert_eq!(bps[1].file, "same_name/right/part.c");
    assert_ne!(bps[0].addrs, bps[1].addrs);

    // main calls left_part(1) and then right_part(2); each stop names its
    // own file, although both are line 2 of a file called part.c.
    ok(&mut b, Command::Seek(0));
    let state = ok(&mut b, Command::Continue);
    assert_eq!(
        state.stop_reason,
        Some(StopReason::Breakpoint {
            breakpoint_id: bps[0].id
        })
    );
    let loc = state.location.unwrap();
    assert_eq!(loc.source_id.as_deref(), Some(left.as_str()));
    assert_eq!((loc.file.as_str(), loc.line), ("same_name/left/part.c", 2));
    assert_eq!(local(&b.locals(0), "x"), "1");
    let frames = b.stack();
    assert_eq!(frames[0].function, "left_part");
    assert_eq!(frames[0].source_id.as_deref(), Some(left.as_str()));
    assert_eq!(frames[1].function, "main");
    assert_eq!(frames[1].file, "same_name/main.c");

    let state = ok(&mut b, Command::Continue);
    let loc = state.location.unwrap();
    assert_eq!(loc.source_id.as_deref(), Some(right.as_str()));
    assert_eq!(local(&b.locals(0), "x"), "2");
}
