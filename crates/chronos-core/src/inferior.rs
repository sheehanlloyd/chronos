//! The inferior: a launched target with breakpoints, stepping, and stop
//! classification layered over [`chronos_ptrace::Tracee`].
//!
//! The AArch64-specific subtlety encoded here is the **step-over sequence**. On a
//! breakpoint stop the PC points at the `BRK` (spike 2), so to make progress the
//! original instruction must be restored, single-stepped, and the `BRK` written
//! back — with no PC fixup, unlike x86's `RIP -= 1`. That sequence lives in
//! [`Inferior::step_over_current_breakpoint`].

use crate::breakpoint::{Breakpoint, BreakpointId, SourceLocation};
use crate::error::{CoreError, Result};
use crate::step::{is_svc_step_stop, take_pending_step_trap, PendingTrap};
use crate::stop::{classify_sigtrap, StopReason, TrapKind};
use crate::unwind::{self, Frame, MemReader, RowSource};
use chronos_arch::encoding::is_svc;
use chronos_arch::{InstructionWord, ModuleAddr, UserRegs, VirtAddr, BRK_WORD};
use chronos_dwarf::{
    resolve_load_base, AddressTranslator, DwarfInfo, ElfImage, LineRow, LineTable, UnwindInfo,
    UnwindRow,
};
use chronos_ptrace::{ProcessGroup, StraySignal, Tracee, WaitOutcome, WaitResult};
use std::collections::BTreeMap;

/// A described stack frame: the raw [`Frame`] plus resolved function and source.
#[derive(Clone, Debug)]
pub struct StackFrame {
    /// Frame index (0 = innermost).
    pub index: usize,
    /// Program counter.
    pub pc: VirtAddr,
    /// Canonical frame address (frame base).
    pub cfa: VirtAddr,
    /// Recovered register file for this frame.
    pub regs: UserRegs,
    /// Function name, if known.
    pub function: Option<String>,
    /// Source file basename, if known.
    pub file: Option<String>,
    /// Source line, if known.
    pub line: Option<u64>,
    /// Whether a PAC bit was stripped from this frame's return address.
    pub pac_stripped: bool,
}

/// A running (or exited) debug target.
pub struct Inferior {
    tracee: Tracee,
    elf: ElfImage,
    translator: AddressTranslator,
    line_table: LineTable,
    dwarf_info: DwarfInfo,
    unwind_info: UnwindInfo,
    /// Breakpoints keyed by virtual address.
    breakpoints: BTreeMap<u64, Breakpoint>,
    next_id: u32,
    alive: bool,
    last_stop: Option<StopReason>,
    /// The frame the user has selected for variable inspection (0 = innermost).
    selected_frame: usize,
}

impl Inferior {
    /// Launch `program` with `args` in the debugger's process group, resolve its
    /// load base, and return it stopped at the entry point.
    pub fn launch(program: &str, args: &[String]) -> Result<Inferior> {
        Inferior::launch_in(program, args, ProcessGroup::Inherit)
    }

    /// As [`Inferior::launch`], choosing the process group the target runs in.
    pub fn launch_in(program: &str, args: &[String], group: ProcessGroup) -> Result<Inferior> {
        let elf = ElfImage::load(program)?;
        let line_table = LineTable::build(&elf)?;
        let dwarf_info = DwarfInfo::build(&elf)?;
        let unwind_info = UnwindInfo::build(&elf)?;
        let tracee = Tracee::launch_in(program, args, group)?;
        let translator = resolve_load_base(tracee.pid(), &elf)?;
        Ok(Inferior {
            tracee,
            elf,
            translator,
            line_table,
            dwarf_info,
            unwind_info,
            breakpoints: BTreeMap::new(),
            next_id: 1,
            alive: true,
            last_stop: None,
            selected_frame: 0,
        })
    }

    /// The currently selected frame index (for variable inspection).
    pub fn selected_frame(&self) -> usize {
        self.selected_frame
    }

    /// Select a frame by index; errors if it is beyond the current stack depth.
    pub fn select_frame(&mut self, index: usize) -> Result<()> {
        let depth = self.backtrace()?.len();
        if index >= depth {
            return Err(CoreError::Unexpected(format!(
                "no frame {index} (stack depth {depth})"
            )));
        }
        self.selected_frame = index;
        Ok(())
    }

    /// Compute the call stack from the current registers, resolving function names
    /// and source positions for each frame.
    pub fn backtrace(&self) -> Result<Vec<StackFrame>> {
        let live = self.registers()?;
        let ctx = UnwindCtx { inf: self };
        let frames = unwind::unwind(&live, &ctx, &ctx, 64)?;
        Ok(frames
            .into_iter()
            .enumerate()
            .map(|(index, f)| self.describe_frame(index, f))
            .collect())
    }

    fn describe_frame(&self, index: usize, f: Frame) -> StackFrame {
        // Attribute caller frames to their call site (pc - 1).
        let lookup = if index == 0 {
            f.pc.raw()
        } else {
            f.pc.raw().wrapping_sub(1)
        };
        let module = ModuleAddr(self.translator.to_module(VirtAddr(lookup)).raw());
        let function = self
            .dwarf_info
            .subprogram_at(module)
            .map(|s| s.name.clone())
            .or_else(|| self.elf.symbol_containing(module).ok().flatten());
        let (file, line) = match self.line_table.line_for_address(module) {
            Some(row) => (
                Some(chronos_dwarf::line::basename(&row.file)),
                Some(row.line),
            ),
            None => (None, None),
        };
        StackFrame {
            index,
            pc: f.pc,
            cfa: f.cfa,
            regs: f.regs,
            function,
            file,
            line,
            pac_stripped: f.pac_stripped,
        }
    }

    /// The resolved DWARF DIE index (subprograms, variables, types).
    pub fn dwarf_info(&self) -> &DwarfInfo {
        &self.dwarf_info
    }

    /// The loaded ELF image.
    pub fn elf(&self) -> &ElfImage {
        &self.elf
    }

    /// The line-number table for source-level operations.
    pub fn line_table(&self) -> &LineTable {
        &self.line_table
    }

    /// The source position active at a virtual address, translated through the
    /// load base. `None` if the address has no line information.
    pub fn source_at(&self, virt: VirtAddr) -> Option<&LineRow> {
        let module = self.translator.to_module(virt);
        self.line_table.line_for_address(module)
    }

    /// Set a breakpoint at a function by name, placed **after the prologue** (the
    /// first line-table row past the entry), so parameters are already in their
    /// home locations — matching gdb's `break <func>` behaviour.
    pub fn set_breakpoint_function(&mut self, name: &str) -> Result<(BreakpointId, VirtAddr)> {
        let sp = self
            .dwarf_info
            .subprogram_by_name(name)
            .ok_or_else(|| CoreError::Unexpected(format!("no function named {name}")))?;
        let (low, high) = (sp.low_pc, sp.high_pc);
        // Smallest line-row address strictly greater than the entry, if any.
        let post_prologue = self
            .line_table
            .rows()
            .iter()
            .filter(|r| !r.end_sequence && r.addr > low && r.addr < high)
            .map(|r| r.addr)
            .min()
            .unwrap_or(low);
        let module = ModuleAddr(post_prologue);
        let virt = self.translator.to_virt(module);
        let location = self
            .line_table
            .line_for_address(module)
            .map(|r| SourceLocation {
                file: chronos_dwarf::line::basename(&r.file),
                line: r.line,
            });
        let id = self.set_breakpoint_at(virt, module, location)?;
        Ok((id, virt))
    }

    /// Set a breakpoint at the first address of `file:line`. Returns the breakpoint
    /// id and the virtual address chosen. Errors if the location has no code.
    pub fn set_breakpoint_source(
        &mut self,
        file: &str,
        line: u64,
    ) -> Result<(BreakpointId, VirtAddr)> {
        let addrs = self.line_table.addresses_for_line(file, line);
        let first = addrs
            .into_iter()
            .min()
            .ok_or_else(|| CoreError::Unexpected(format!("no code for {file}:{line}")))?;
        let module = ModuleAddr(first);
        let virt = self.translator.to_virt(module);
        let loc = SourceLocation {
            file: file.to_string(),
            line,
        };
        let id = self.set_breakpoint_at(virt, module, Some(loc))?;
        Ok((id, virt))
    }

    /// The address translator for the main module.
    pub fn translator(&self) -> &AddressTranslator {
        &self.translator
    }

    /// Whether the inferior is still running (has not exited or been terminated).
    pub fn is_alive(&self) -> bool {
        self.alive
    }

    /// The most recent stop reason, if any.
    pub fn last_stop(&self) -> Option<StopReason> {
        self.last_stop
    }

    /// The tracee's pid.
    pub fn pid(&self) -> chronos_arch::Pid {
        self.tracee.pid()
    }

    /// Read the register file.
    pub fn registers(&self) -> Result<UserRegs> {
        Ok(self.tracee.get_regs()?)
    }

    /// Write the register file.
    pub fn set_registers(&self, regs: &UserRegs) -> Result<()> {
        Ok(self.tracee.set_regs(regs)?)
    }

    /// The current program counter.
    pub fn pc(&self) -> Result<VirtAddr> {
        Ok(VirtAddr(self.tracee.get_regs()?.pc))
    }

    /// Read `len` bytes of raw target memory at `addr` (inserted `BRK` words show
    /// through). Prefer [`Self::read_mem`] for user-facing reads.
    pub fn read_mem_raw(&self, addr: VirtAddr, len: usize) -> Result<Vec<u8>> {
        Ok(self.tracee.read_mem(addr, len)?)
    }

    /// Read `len` bytes of target memory at `addr`, transparently overlaying the
    /// original instruction bytes wherever an inserted breakpoint's `BRK` would
    /// otherwise appear — so callers see the program's real instructions, exactly
    /// as gdb does.
    pub fn read_mem(&self, addr: VirtAddr, len: usize) -> Result<Vec<u8>> {
        let mut bytes = self.tracee.read_mem(addr, len)?;
        let start = addr.raw();
        let end = start.wrapping_add(len as u64);
        for bp in self.breakpoints.values() {
            if !bp.inserted {
                continue;
            }
            let b = bp.virt.raw();
            // The BRK occupies [b, b+4); overlay any part of it inside the request.
            let orig = bp.original.raw().to_le_bytes();
            for (i, ob) in orig.iter().enumerate() {
                let a = b + i as u64;
                if a >= start && a < end {
                    bytes[(a - start) as usize] = *ob;
                }
            }
        }
        Ok(bytes)
    }

    /// All breakpoints, ordered by address.
    pub fn breakpoints(&self) -> impl Iterator<Item = &Breakpoint> {
        self.breakpoints.values()
    }

    // ---- breakpoints -------------------------------------------------------

    /// Set a breakpoint at a module-relative address (translating it to the live
    /// address), inserting the `BRK` immediately.
    pub fn set_breakpoint_module(
        &mut self,
        module: ModuleAddr,
        location: Option<SourceLocation>,
    ) -> Result<BreakpointId> {
        let virt = self.translator.to_virt(module);
        self.set_breakpoint_at(virt, module, location)
    }

    /// Set a breakpoint at a virtual address whose module address is derived from
    /// the main module's load base.
    pub fn set_breakpoint_virt(&mut self, virt: VirtAddr) -> Result<BreakpointId> {
        let module = self.translator.to_module(virt);
        self.set_breakpoint_at(virt, module, None)
    }

    fn set_breakpoint_at(
        &mut self,
        virt: VirtAddr,
        module: ModuleAddr,
        location: Option<SourceLocation>,
    ) -> Result<BreakpointId> {
        if self.breakpoints.contains_key(&virt.raw()) {
            return Err(CoreError::DuplicateBreakpoint(virt));
        }
        let original = self.tracee.read_instruction(virt)?;
        let id = BreakpointId(self.next_id);
        self.next_id += 1;
        self.tracee.write_code(virt, InstructionWord(BRK_WORD))?;
        tracing::debug!(
            target: "chronos::breakpoint",
            id = id.0,
            virt = %virt,
            module = %module,
            original = original.raw(),
            "breakpoint inserted"
        );
        self.breakpoints.insert(
            virt.raw(),
            Breakpoint {
                id,
                virt,
                module,
                original,
                inserted: true,
                enabled: true,
                hits: 0,
                location,
            },
        );
        Ok(id)
    }

    /// Remove a breakpoint by id, restoring the original instruction.
    pub fn remove_breakpoint(&mut self, id: BreakpointId) -> Result<()> {
        let key = self
            .breakpoints
            .iter()
            .find(|(_, bp)| bp.id == id)
            .map(|(k, _)| *k)
            .ok_or(CoreError::NoSuchBreakpoint(id.0))?;
        if let Some(bp) = self.breakpoints.get(&key) {
            if bp.inserted && self.alive {
                self.tracee.write_code(bp.virt, bp.original)?;
            }
        }
        self.breakpoints.remove(&key);
        tracing::debug!(target: "chronos::breakpoint", id = id.0, "breakpoint removed");
        Ok(())
    }

    // ---- execution ---------------------------------------------------------

    /// Continue until the next stop, stepping over a breakpoint at the current PC
    /// first if necessary. Returns the reason for the resulting stop.
    pub fn cont(&mut self) -> Result<StopReason> {
        self.ensure_alive()?;
        if self.at_inserted_breakpoint()? {
            let stepped = self.step_over_current_breakpoint()?;
            if stepped.is_terminal() {
                return Ok(stepped);
            }
        }
        self.tracee.cont(0)?;
        self.wait_and_classify()
    }

    /// Execute exactly one instruction (`stepi`). Over a breakpoint this is the
    /// step-over sequence; otherwise a plain single-step. A system call is one
    /// instruction: the kernel runs it to completion inside the step, and the
    /// stop is reported as [`StopReason::SingleStep`] like any other.
    pub fn step_instruction(&mut self) -> Result<StopReason> {
        self.ensure_alive()?;
        let svc = is_svc(self.read_instruction_word(self.pc()?)?);
        let stop = if self.at_inserted_breakpoint()? {
            self.step_over_current_breakpoint()?
        } else {
            self.tracee.single_step(0)?;
            self.wait_and_classify()?
        };
        if svc && is_svc_step_stop(stop) {
            self.finish_svc_step()
        } else {
            Ok(stop)
        }
    }

    /// Complete a step over an `svc` by taking the step trap the kernel left
    /// pending (see [`crate::step`]).
    fn finish_svc_step(&mut self) -> Result<StopReason> {
        let stop = match take_pending_step_trap(&mut self.tracee)? {
            PendingTrap::NotPending | PendingTrap::Taken => StopReason::SingleStep,
            PendingTrap::Other(stop) => stop,
            PendingTrap::Ran => {
                return Err(CoreError::Unexpected(
                    "an instruction ran where the step trap left pending by a system call was \
                     expected"
                        .into(),
                ))
            }
        };
        if stop.is_terminal() {
            self.alive = false;
        }
        self.last_stop = Some(stop);
        Ok(stop)
    }

    /// Continue, resuming automatically through syscall stops and benign events,
    /// until a breakpoint, a real signal, or exit. This is the REPL's `continue`.
    pub fn resume(&mut self) -> Result<StopReason> {
        use chronos_ptrace::PtraceEvent;
        loop {
            let reason = self.cont()?;
            match reason {
                // A clone/fork/vfork event from the target itself means it is
                // spawning a thread or process — multi-threaded targets are out of
                // scope and rejected here rather than mishandled. Chronos's
                // own checkpoint injection does not go through this path.
                StopReason::PtraceEvent {
                    event: PtraceEvent::Clone | PtraceEvent::Fork | PtraceEvent::Vfork,
                } => {
                    return Err(CoreError::Unexpected(
                        "target created a thread or child process; multi-threaded targets are \
                         not supported"
                            .into(),
                    ))
                }
                StopReason::SyscallStop | StopReason::PtraceEvent { .. } => continue,
                other => return Ok(other),
            }
        }
    }

    /// Step one source line, stepping **into** called functions.
    pub fn step_line(&mut self) -> Result<StopReason> {
        self.step_source(false)
    }

    /// Step one source line, stepping **over** called functions by breakpointing
    /// the return address (the instruction after the `bl`/`blr`).
    pub fn next_line(&mut self) -> Result<StopReason> {
        self.step_source(true)
    }

    /// Shared line-stepping loop. Advances until the source line changes at a
    /// statement boundary, the function returns to a line with debug info, a
    /// breakpoint is hit, or the program exits. Functions without line
    /// information are always stepped over (both `step` and `next`); `next`
    /// additionally steps over every call.
    fn step_source(&mut self, over_calls: bool) -> Result<StopReason> {
        self.ensure_alive()?;
        let start = self.current_source_key()?;
        for _ in 0..2_000_000 {
            let pc = self.pc()?;
            let insn = self.read_instruction_word(pc)?;
            let stop = if chronos_arch::encoding::is_call(insn)
                && (over_calls || self.call_steps_over(pc, insn))
            {
                let ret = VirtAddr(pc.raw() + 4);
                let s = self.run_to(ret)?;
                // A user breakpoint inside the callee: surface that stop.
                if !s.is_terminal() && self.pc()? != ret {
                    return Ok(s);
                }
                s
            } else {
                self.step_instruction()?
            };
            if stop.is_terminal() {
                return Ok(stop);
            }
            if let StopReason::Breakpoint { .. } = stop {
                return Ok(stop);
            }
            // Stop once we are on a known line different from where we started.
            let here = self.current_source_key()?;
            if here.is_some() && here != start {
                return Ok(StopReason::SingleStep);
            }
        }
        Err(CoreError::Unexpected(
            "line step exceeded instruction budget".into(),
        ))
    }

    /// Whether a call at `pc` should be stepped over even in `step` mode — true
    /// when the callee has no line information (a `BL` into a PLT stub or libc, or
    /// any `BLR` whose target is not statically known).
    fn call_steps_over(&self, pc: VirtAddr, insn: u32) -> bool {
        // BL: 26-bit signed word offset. BLR: unknown target -> step over.
        if (insn & 0xFC00_0000) != 0x9400_0000 {
            return true;
        }
        let imm26 = (insn & 0x03FF_FFFF) as i64;
        let offset = (imm26 << 38) >> 38; // sign-extend 26 bits
        let target = VirtAddr((pc.raw() as i64 + (offset << 2)) as u64);
        self.source_at(target).is_none()
    }

    /// The current `(file, line)` key, or `None` when there is no line info here.
    fn current_source_key(&self) -> Result<Option<(String, u64)>> {
        let pc = self.pc()?;
        Ok(self.source_at(pc).map(|r| (r.file.clone(), r.line)))
    }

    /// Read the instruction word at `addr`, with breakpoints masked out.
    fn read_instruction_word(&self, addr: VirtAddr) -> Result<u32> {
        let bytes = self.read_mem(addr, 4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Run until the target address is reached (or another stop occurs), using a
    /// temporary breakpoint that is removed afterward.
    fn run_to(&mut self, target: VirtAddr) -> Result<StopReason> {
        let already = self.breakpoints.contains_key(&target.raw());
        let saved = if already {
            None
        } else {
            let orig = self.tracee.read_instruction(target)?;
            self.tracee.write_code(target, InstructionWord(BRK_WORD))?;
            Some(orig)
        };
        let stop = self.resume();
        if let Some(orig) = saved {
            if self.alive {
                let _ = self.tracee.write_code(target, orig);
            }
        }
        stop
    }

    /// The step-over sequence: restore the original instruction, single-step it,
    /// then re-insert the `BRK`. No PC adjustment — the AArch64 PC already sits on
    /// the `BRK`, which is the instruction we execute.
    fn step_over_current_breakpoint(&mut self) -> Result<StopReason> {
        let pc = self.pc()?;
        let Some((virt, original, enabled)) = self
            .breakpoints
            .get(&pc.raw())
            .map(|bp| (bp.virt, bp.original, bp.enabled))
        else {
            // Not actually on a breakpoint; just single-step.
            self.tracee.single_step(0)?;
            return self.wait_and_classify();
        };
        self.tracee.write_code(virt, original)?;
        if let Some(bp) = self.breakpoints.get_mut(&pc.raw()) {
            bp.inserted = false;
        }
        self.tracee.single_step(0)?;
        let stop = self.wait_and_classify()?;
        if !stop.is_terminal() && enabled {
            self.tracee.write_code(virt, InstructionWord(BRK_WORD))?;
            if let Some(bp) = self.breakpoints.get_mut(&virt.raw()) {
                bp.inserted = true;
            }
        }
        Ok(stop)
    }

    /// Whether the PC currently sits on an inserted breakpoint.
    fn at_inserted_breakpoint(&self) -> Result<bool> {
        let pc = self.pc()?;
        Ok(self
            .breakpoints
            .get(&pc.raw())
            .map(|bp| bp.inserted)
            .unwrap_or(false))
    }

    /// Wait for the next stop and classify it, updating hit counts and liveness.
    fn wait_and_classify(&mut self) -> Result<StopReason> {
        let res = self
            .tracee
            .wait(0)?
            .ok_or_else(|| CoreError::Unexpected("waitpid returned no state change".into()))?;
        let reason = self.classify(res)?;
        match reason {
            StopReason::Exited { .. } | StopReason::Terminated { .. } => self.alive = false,
            StopReason::Breakpoint { addr } => {
                if let Some(bp) = self.breakpoints.get_mut(&addr.raw()) {
                    bp.hits += 1;
                }
            }
            _ => {}
        }
        self.last_stop = Some(reason);
        // A new stop resets variable inspection to the innermost frame.
        self.selected_frame = 0;
        Ok(reason)
    }

    fn classify(&self, res: WaitResult) -> Result<StopReason> {
        classify_stop(&self.tracee, res)
    }

    fn ensure_alive(&self) -> Result<()> {
        if self.alive {
            Ok(())
        } else {
            Err(CoreError::Exited)
        }
    }

    // ---- record/replay support (used by chronos-record) --------------------

    /// Create a checkpoint: a copy-on-write forked snapshot with **clean** code
    /// (breakpoints are removed before the fork and reinserted after), returned as
    /// a stopped tracee the caller owns.
    ///
    /// A signal sent to this process from outside that is reported while the
    /// snapshot is being made is not discarded: the call fails with
    /// [`chronos_ptrace::PtraceError::SignalDuringInjection`] and no snapshot is
    /// left behind.
    pub fn fork_checkpoint(&mut self) -> Result<Tracee> {
        self.remove_breakpoints_from_memory()?;
        // Owned from the moment it exists, so an error below kills and reaps it.
        let child = self
            .tracee
            .checkpoint(StraySignal::Report)
            .map(|pid| Tracee::from_stopped(pid, true));
        // Reinsert regardless of the checkpoint outcome so the live process is
        // always left consistent.
        let reinsert = self.reinsert_breakpoints();
        let child = child?;
        reinsert?;
        Ok(child)
    }

    /// Replace the live tracee with another (e.g. a re-forked checkpoint during
    /// replay). The previous tracee is dropped, which kills and reaps it. Breakpoint
    /// bookkeeping is marked absent because the new process has clean memory.
    pub fn replace_tracee(&mut self, new: Tracee) {
        self.tracee = new;
        self.alive = true;
        self.selected_frame = 0;
        for bp in self.breakpoints.values_mut() {
            bp.inserted = false;
        }
    }

    /// Record that the current tracee has exited, so later execution requests fail
    /// with [`CoreError::Exited`] instead of touching a process that is gone.
    pub fn mark_exited(&mut self) {
        self.alive = false;
    }

    /// Single-step exactly one instruction with no breakpoint handling or hit
    /// accounting — the primitive the recorder steps the live target with.
    pub fn raw_step(&mut self) -> Result<StopReason> {
        self.ensure_alive()?;
        let reason = step_tracee(&mut self.tracee)?;
        if reason.is_terminal() {
            self.alive = false;
        }
        Ok(reason)
    }

    /// The message attached to the current ptrace event stop — for a
    /// clone/fork/vfork event, the pid of the process the target just created.
    pub fn event_msg(&self) -> Result<u64> {
        Ok(self.tracee.event_msg()?)
    }

    /// The rule for computing the canonical frame address at `pc`, from the unwind
    /// information that covers it. `None` when `pc` has no unwind information.
    ///
    /// Two execution points in the same activation of a function have the same
    /// CFA, and a callee's CFA is lower than its caller's (the stack grows down),
    /// which is what makes the CFA usable as a frame-depth measure.
    pub fn cfa_rule_at(&self, pc: VirtAddr) -> Result<Option<chronos_dwarf::CfaRule>> {
        let module_pc = self.translator.to_module(pc).raw();
        Ok(self.unwind_info.row_for(module_pc)?.map(|row| row.cfa))
    }

    /// Write the original instruction back for every inserted breakpoint.
    pub fn remove_breakpoints_from_memory(&mut self) -> Result<()> {
        let inserted: Vec<(VirtAddr, InstructionWord)> = self
            .breakpoints
            .values()
            .filter(|b| b.inserted)
            .map(|b| (b.virt, b.original))
            .collect();
        for (virt, original) in inserted {
            self.tracee.write_code(virt, original)?;
        }
        for bp in self.breakpoints.values_mut() {
            bp.inserted = false;
        }
        Ok(())
    }

    /// Write a `BRK` for every enabled breakpoint (used after a replay positions a
    /// fresh fork, so forward execution sees the breakpoints again).
    pub fn reinsert_breakpoints(&mut self) -> Result<()> {
        let enabled: Vec<VirtAddr> = self
            .breakpoints
            .values()
            .filter(|b| b.enabled)
            .map(|b| b.virt)
            .collect();
        for virt in &enabled {
            self.tracee.write_code(*virt, InstructionWord(BRK_WORD))?;
        }
        for bp in self.breakpoints.values_mut() {
            if bp.enabled {
                bp.inserted = true;
            }
        }
        Ok(())
    }

    /// The virtual addresses of all enabled breakpoints (for software reverse
    /// operations that check the PC directly rather than trapping).
    pub fn enabled_breakpoint_addrs(&self) -> Vec<VirtAddr> {
        self.breakpoints
            .values()
            .filter(|b| b.enabled)
            .map(|b| b.virt)
            .collect()
    }
}

/// Refine a structural wait result for `tracee` into a semantic [`StopReason`],
/// consulting `siginfo` to tell the kinds of `SIGTRAP` apart.
pub fn classify_stop(tracee: &Tracee, res: WaitResult) -> Result<StopReason> {
    Ok(match res.outcome {
        WaitOutcome::Exited { code } => StopReason::Exited { code },
        WaitOutcome::Signaled { signal } => StopReason::Terminated { signal },
        WaitOutcome::SyscallStop => StopReason::SyscallStop,
        WaitOutcome::PtraceEvent { event } => StopReason::PtraceEvent { event },
        WaitOutcome::Stopped { signal } => {
            if signal == libc::SIGTRAP {
                let si = tracee.siginfo()?;
                match classify_sigtrap(si.si_code) {
                    TrapKind::Breakpoint => StopReason::Breakpoint {
                        addr: VirtAddr(tracee.get_regs()?.pc),
                    },
                    TrapKind::SingleStep => StopReason::SingleStep,
                    TrapKind::HwBreakpoint => StopReason::HwBreakpoint,
                    TrapKind::Other(si_code) => StopReason::UnknownTrap { si_code },
                }
            } else {
                StopReason::Signal { signal }
            }
        }
    })
}

/// Single-step a bare tracee one instruction and classify the resulting stop. No
/// breakpoint handling: this is what the replay engine steps clean forks with.
pub fn step_tracee(tracee: &mut Tracee) -> Result<StopReason> {
    tracee.single_step(0)?;
    let res = tracee
        .wait(0)?
        .ok_or_else(|| CoreError::Unexpected("no state change on single step".into()))?;
    classify_stop(tracee, res)
}

/// Adapter that lets the generic unwinder read this inferior's CFI, translate
/// addresses, and read memory.
struct UnwindCtx<'a> {
    inf: &'a Inferior,
}

impl MemReader for UnwindCtx<'_> {
    fn read_u64(&self, addr: VirtAddr) -> Result<u64> {
        let bytes = self.inf.read_mem(addr, 8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }
}

impl RowSource for UnwindCtx<'_> {
    fn row_for(&self, module_pc: u64) -> Result<Option<UnwindRow>> {
        Ok(self.inf.unwind_info.row_for(module_pc)?)
    }
    fn to_module(&self, virt: VirtAddr) -> u64 {
        self.inf.translator.to_module(virt).raw()
    }
    fn is_main(&self, module_pc: u64) -> bool {
        self.inf
            .dwarf_info
            .subprogram_at(ModuleAddr(module_pc))
            .map(|s| s.name == "main")
            .unwrap_or(false)
    }
}
