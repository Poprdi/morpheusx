# Rung 1: enter a guest

Design for rung 1 of `docs/virt-ladder.md`. Written 2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

## 1. What this rung delivers

MorpheusX turns on AMD SVM, runs a few bytes of guest code on a vCPU that is
an ordinary preemptible kernel thread, and gets control back on every exit.
Nothing a real guest needs is here yet: no guest RAM, no devices, no firmware.
The point is to get the most dangerous piece, the world switch and its
interaction with the host scheduler, right in isolation.

Proof, on the serial log of a `virt` build under QEMU with `-cpu host`:

- a line reporting the SVM features found;
- two toy guests running at once each write a counting sequence to a port and
  halt, and the host sees every value in order;
- at least one exit was caused by a host interrupt arriving in guest mode,
  and the host tick count advanced while guests ran;
- a toy guest that executes an undefined instruction ends only itself;
- a toy guest that loads a pattern into SSE registers reads it back intact
  after being preempted;
- the existing boot assertions still pass.

Not in this rung: nested paging, guest RAM, real mode, any device, any
`morpheus-vmm` code, interrupt injection.

## 2. Approaches

**How the toy guest gets memory without nested paging**

- *Long-mode toy on a private page table (picked).* The HAL builds a
  four-level table mapping exactly two pages, code and data, and starts the
  toy directly in 64-bit mode with that table as its CR3. Host memory is not
  mapped, so the toy is confined without nested paging. Nothing here is
  thrown away except the toy itself.
- *Minimal nested paging now.* Pulls half of rung 2 forward and makes the
  first working VMRUN depend on two new things at once.
- *Share the host page table.* A stray write in the toy corrupts the host.

**Who owns guest FPU state**

- *The vCPU thread's own FXSAVE area (picked).* The kernel is built for
  `x86_64-unknown-uefi`, whose only FPU-related target feature is `fxsr`:
  compiled Rust never touches x87 or SSE registers. So guest FPU state can
  simply stay live in the registers while the thread handles an exit, and the
  existing timer ISR saves and restores it per thread like any other task.
  No extra code and no per-exit cost. The hand-written asm is clean too: the
  built release image disassembles without a single xmm or ymm instruction.
  The price is that a vCPU belongs to one thread for life (section 3.2).
- *Explicit save and restore around every VMRUN.* Correct regardless of how
  the kernel is compiled, at a cost on every exit. This becomes necessary
  when XSAVE arrives in rung 8; until then it is waste.

The pick rests on one fact about the build, so a check of the built image
goes into the test scripts (section 5) and the assumption cannot rot
silently.

**Where SVM gets enabled on each core**

- *Lazily, at the top of the run path (picked).* vCPU threads migrate, so
  every core needs SVM on. A per-core flag checked with interrupts off covers
  the BSP, the APs and any core that comes online later, with no change to AP
  bring-up.
- *In AP bring-up.* Touches the trampoline path for no benefit.

## 3. Design

### 3.0 Host groundwork

Reading the scheduler for this design turned up defects in today's kernel.
They are fixed first, in every build, each as its own change with the existing
matrix as the gate. Items 3 and 4 were added on 2026-12-17, while planning.

1. **A preempted thread is released while its stack is still in use.** The
   timer interrupt runs on the stack of the thread it interrupted.
   `scheduler_tick` marks that thread free to run elsewhere and drops the
   table lock, and only then does the interrupt handler patch the return
   frame and leave (`context_switch.s:160-199`), still on that stack. Another
   core can pick the thread up in between and overwrite the frame. User
   processes are exposed too: their interrupt frame and their next syscall
   both start at the top of the same kernel stack. The window is tens of
   instructions on metal and much wider when the outer hypervisor
   deschedules a core inside it. vCPU threads would hit it constantly.
   **(call)** The timer vector gets its own stack per core through a second
   interrupt-stack-table entry, so nothing the handler touches after the
   lock is dropped belongs to the old thread. The alternative, releasing the
   thread from the asm after it has left the stack, also works and is easier
   to get wrong. The old thread's page tables have the same problem: they stay
   loaded until after the lock is dropped, and another core may free them by
   then. The table switch therefore moves in front of the unlock.
2. **Kernel threads cannot be cleaned up.** Nothing spawns one today, so this
   has never run. An exited kernel thread stays a zombie holding its slot
   (of 256) and its 128 KiB stack. Reaping it is worse: the reaper decides
   whether to free a thread's page tables by comparing them with whatever
   table is loaded at that moment (`wait.rs:440-446`). Reap a kernel thread
   while a user address space is loaded and the kernel's own top-level table
   is freed. Kernel threads are therefore created detached and on the
   recorded kernel table instead of the caller's, and the reaper never frees
   the recorded kernel table.
3. **The heap lock does not mask interrupts.** A thread preempted while
   allocating leaves the lock held. Whoever then allocates or frees with
   interrupts off on that core, the spawn path or the reaper in the tick,
   waits forever. The lock becomes one that masks interrupts.
4. **Reaping from the tick is left to chance.** It runs when a counter shared
   by all cores hits a multiple of 1024 on core 0, which on four cores may
   never happen. Finished threads are then only cleaned up by the next spawn.
   Core 0 counts its own ticks instead.

The proof is a stress test with no virtualization in it: many
short-lived kernel threads and busy ones that keep checking a pattern on
their own stack, on four cores, with free memory compared at the end.

### 3.1 Feature gate and crates

- New cargo feature `virt` on `morpheus-hal-x86_64`, `morpheus-kernel` and
  `morpheus-bootloader`; the bootloader's feature turns on the other two. Off
  by default. With it off the build differs from today only by the groundwork
  above and the MSR helper move below.
- `morpheus-hal-api` gains the `Virt` trait and its types unconditionally.
  `Hal` gains `fn virt(&self) -> Option<&dyn Virt>` with a default body
  returning `None`, so other HALs need no change and the kernel needs no
  `cfg`.
- `rdmsr`/`wrmsr` move to one home, `morpheus-x86-asm` (new `msr` module),
  and the private copies in `cpu/per_cpu.rs`, `cpu/apic.rs` and `platform.rs`
  are replaced. This is a pure refactor landed first, on its own.

### 3.2 The trait as this rung lands it

```rust
pub trait Virt: Send + Sync {
    fn caps(&self) -> VirtCaps;
    /// build a canned toy vcpu; which toy is picked by `kind`.
    fn selftest_guest(&self, kind: u32) -> Result<SelftestGuest, VirtError>;
    fn vcpu_destroy(&self, v: VcpuHandle);
    fn vcpu_get_regs(&self, v: VcpuHandle, which: RegSet, out: &mut VcpuRegs);
    fn vcpu_set_regs(&self, v: VcpuHandle, which: RegSet, regs: &VcpuRegs);
    /// run until the caller must look. a host interrupt ends the run with
    /// `VmExit::Interrupted`; this never holds the cpu against the host.
    /// call with interrupts on.
    fn vcpu_run(&self, v: VcpuHandle, exit: &mut VmExit) -> Result<(), VirtError>;
    /// accept the instruction that caused the exit and move past it.
    fn vcpu_advance(&self, v: VcpuHandle, next_rip: u64);
}
```

Later rungs add guest address spaces and `vcpu_create` (rung 2), reset
(rung 2), event injection and interrupt windows (rung 4), and a cross-thread
kick (rung 7). Nothing above should need to change shape for them.

Types, all plain data:

- `VcpuHandle(u64)`: opaque, like `Pml4Handle`.
- `VirtCaps`: vendor, nested paging present, ASID count, guest physical
  address bits, 1 GiB pages.
- `VcpuRegs`: the 16 general registers **in hardware encoding order**
  (rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8 to r15) so the instruction
  decoder of rung 3 can index by ModRM number; rip, rflags; eight segment
  registers as `{selector, attrib, limit, base}`; GDTR and IDTR; cr0, cr2,
  cr3, cr4, cr8, efer; dr6, dr7; the SYSCALL and SYSENTER MSRs,
  KernelGsBase and PAT; cpl and interrupt-shadow.
- `RegSet`: bit set choosing which groups a get or set touches
  (general, segments, control, system MSRs).
- Segment `attrib` uses one vendor-neutral encoding: descriptor bits 40 to 47
  in the low byte, bits 52 to 55 in bits 12 to 15. The SVM backend packs it
  to the 12-bit VMCB form; VT-x uses it nearly as is.
- `VmExit`:

  | Variant | Carries |
  |---|---|
  | `Interrupted` | nothing; the host needed the CPU |
  | `Io` | port, size, direction, string and rep flags, value for a write, next rip |
  | `Cpuid` | leaf, subleaf, next rip |
  | `MsrRead`, `MsrWrite` | index, value for a write, next rip |
  | `Halt` | next rip |
  | `Exception` | vector, error code |
  | `Shutdown` | nothing; triple fault |
  | `EntryFailed` | the hardware refused the guest state |
  | `Unknown` | raw exit code and both info words |

  Rung 2 adds a second-stage fault variant and rung 4 an interrupt-window
  variant. For instruction exits the caller accepts the instruction by
  calling `vcpu_advance`; the HAL never advances on its own. Advancing is more
  than setting rip: it also clears the guest's interrupt shadow, which a real
  instruction would have ended. A guest that idles with `sti; hlt; cli`, as
  MorpheusX and Linux do, exits on the `hlt` with the shadow still set. If it
  stays set, the pending interrupt waits, the guest runs its `cli`, and the
  tick never arrives (measured).
- `VirtError`: unsupported, disabled by firmware, out of memory, bad handle,
  busy.

**A vCPU belongs to one thread for life.** The first thread that runs it owns
it, and every call on it except destroy comes from that thread. The HAL does
not lock it. This follows from keeping guest FPU state in the owner's save
area: no other thread can reach it. Whoever wants something done to a vCPU
posts a request and the owner carries it out; rungs 4, 7 and 8 are built that
way. Destroy happens after the owner has stopped.

**`vcpu_run` is called with host interrupts on** and asserts it. Called with
them off, the host interrupt that ended the guest is never served, every entry
ends at once with the same one, and neither side makes progress (measured).

### 3.3 Detection and per-core enable

`caps()` probes once and caches:

- CPUID 0x8000_0001 ECX bit 2 says SVM exists.
- MSR `VM_CR` bit 4 set means firmware disabled it: report disabled.
- CPUID 0x8000_000A gives the revision, the ASID count and the feature bits.
- Next-RIP save is required. Nested paging is recorded and becomes required
  in rung 2. Flush-by-ASID and clean bits are used when present and not
  required.

Per-core state lives in a HAL array indexed by core index: an enabled flag,
the host save area page, a page for the host's extra state, and the ASID
allocator. Enabling a core sets `EFER.SVME` and writes the host save area
address to `VM_HSAVE_PA`. Both pages come from the buddy on first use.

### 3.4 Control block and bitmaps

- The VMCB is one 4 KiB page per vCPU, described by a `repr(C)` struct whose
  field offsets are locked with const assertions against the AMD manual, the
  same way `X86Context` is locked against `context_switch.s`.
- One I/O permission map (12 KiB) and one MSR permission map (8 KiB),
  allocated once, all ones: every port and every MSR access exits. They are
  shared by all vCPUs until a later rung needs them to differ.
- Intercepts in this rung: physical interrupt, NMI, every exception, HLT,
  all I/O, all MSR access, CPUID, shutdown, all control-register writes, and
  every SVM instruction (VMRUN's intercept is mandatory).
- `V_INTR_MASKING` is set so the guest's interrupt flag does not mask host
  interrupts.

### 3.5 The world switch

One NASM routine, `asm/virt/svm_run.s`, added to the HAL `build.rs` list
under the feature. MS x64 ABI like the rest. Its contract:

1. Entered with interrupts off. Push the callee-saved registers.
2. `clgi`. From here to step 9 nothing can interrupt: this is what makes it
   safe that GS base is the guest's in between.
3. `vmsave` the host's extra state (FS, GS, TR, LDTR, KernelGsBase, the
   SYSCALL and SYSENTER MSRs) to this core's page.
4. `vmload` the same set from the guest VMCB.
5. Load the guest general registers from the vCPU struct. rax, rsp, rip and
   rflags travel in the VMCB itself.
6. `sti`, `nop`, `vmrun`, `cli`. The host interrupt flag must be set at
   VMRUN: with `V_INTR_MASKING` it is the host flag as of VMRUN that decides
   whether a physical interrupt ends the guest. With it clear the guest could
   not be interrupted at all. The `nop` takes VMRUN out of the one-instruction
   shadow after `sti`, which can otherwise leak into the guest's own
   interrupt shadow. Nothing can fire on it, since `clgi` is in force.
7. Store the guest general registers back.
8. `vmsave` the guest's extra state, `vmload` the host's.
9. `stgi`, pop, return. Interrupts are still off; the Rust caller restores
   the previous flag, and a pending host interrupt is taken right there.

The Rust side of `vcpu_run`, per iteration:

1. Interrupts off. Enable SVM on this core if it is not yet.
2. If the vCPU last ran on another core, or this core's ASID generation
   moved on, take a fresh ASID and clear the VMCB clean bits.
3. Call the world switch.
4. Read the exit code, restore interrupts.
5. Translate the exit to a `VmExit` and return it. A physical interrupt or
   NMI exit returns `Interrupted`; the interrupt itself has by then been
   handled through the normal IDT path, including a possible preemption of
   this thread.

Host state the switch does not preserve, and why that is acceptable here:
debug registers (the host uses none), CR2 (fault handlers read it at once),
and speculation-control MSRs (side-channel hardening between guest and host
is outside goal one).

### 3.6 ASIDs

ASID 0 is the host. Each core hands out ASIDs from 1 to one less than the
count the CPU reports, and keeps a generation number. A vCPU remembers the
core, generation and ASID it last used. When a core runs out it bumps its
generation and asks for a full TLB flush on the next entry.

The dev loop will not catch mistakes here by itself: QEMU reports 16 ASIDs,
and nested KVM was seen to accept ASIDs far outside that range. So the
allocator takes its limit as a parameter, the selftest runs once with a limit
of two usable ASIDs to force wrapping, and an out-of-range value is an
assertion in our code.

### 3.7 Toy guests

Built into the HAL under the feature as small byte arrays with their source
beside them. All start in 64-bit mode at CPL 0 on a private two-page table.

- Toy 0: write 0, 1, 2, ... up to a count to a port, spinning long enough
  between writes that host ticks land in guest mode, then halt.
- Toy 1: load known patterns into the SSE registers, spin, fold them to a
  checksum, write that to the port, halt.
- Toy 2: execute an undefined instruction.

`SelftestGuest` returns the handle plus the port and count the kernel should
expect, so the kernel checks numbers without knowing they are x86 ports.

### 3.8 Kernel glue

New module `morpheus-kernel/src/vm/` under the feature.

- `selftest()`: called once by the bootloader from a new stage between
  `stage_e1_release_aps` and `stage_e2_enter_userspace` in `boot.rs`. That
  is after the APs can run threads and before `MORPHEUSX_BOOT_OK` is
  printed, so the result lines are on serial by the time the matrix script
  stops waiting. If `hal().virt()` is `None` or reports unsupported, it
  prints a warning step and returns: a `virt` build still boots on a machine
  without SVM.
- It spawns one kernel thread per toy, two copies of toy 0 at once. Each
  thread loops on `vcpu_run`, accepts and tallies exits, and stops on halt,
  on an unexpected exit, or on a step limit.
- The boot thread waits a bounded time and prints one `[VIRT]` result line
  per toy plus a summary line with totals: exits, interrupted exits, cores
  the thread ran on.
- `spawn_kernel_thread` takes only an entry address. It gains a variant that
  passes one argument through `Cpu::ctx_set_arg`, so a thread can be handed
  its vCPU. `extern "C"` on this target takes its first argument in rcx,
  which is slot 3 of that call, not slot 0.
- Threads run on the kernel CR3, which the groundwork guarantees; the glue
  asserts it.

## 4. Failure handling

- No SVM, or disabled by firmware: warn and continue booting.
- Allocation failure while building a vCPU: the selftest reports it and
  continues; nothing is left enabled half way.
- `EntryFailed` or `Unknown`: the thread logs the raw exit code, both info
  words and the guest rip, destroys the vCPU and exits. The host carries on.
  This is the first instance of the rule that holds for the whole ladder: a
  guest problem ends the guest.
- A toy that never halts hits its step limit and is reported as failed.

## 5. Testing

- **Host tests** in `morpheus-hal-x86_64` (already in `cargo test-host`):
  VMCB layout assertions; exit decoding as pure functions over raw exit code
  and info words; the ASID allocator including wrap; segment attribute
  packing both ways; register struct to VMCB and back on a fake page. The
  world switch itself is not built for the host target.
- **Build guard:** a script step that disassembles the built `.efi` and fails
  on any instruction that touches an x87, xmm or ymm register outside the
  FXSAVE pair. A `cfg` check would miss asm, and a host test would see the
  host target.
- **Thread stress:** the groundwork test of section 3.0, kept as a matrix
  cell.
- **Boot cell:** a new `scripts/qemu-matrix.sh` cell with four cores,
  `-cpu host,+invtsc` and KVM forced, and more RAM than the 512 MiB default.
  Plain `-cpu host` hides the invariant-TSC bit, and everything about guest
  time later rests on it. The
  cell table has a fixed five-field shape today, so it gains fields for the
  CPU model, the memory size and expected marker lines.
  `scripts/qemu-assert.sh` gains a repeatable option that requires a fixed
  string, used for the `[VIRT]` pass lines, and a `[VIRT]` fail line counts
  as a failure. Without usable KVM the cell reports skipped, not passed.
- **Portability gates in CI. (call)** The three kernel portability greps
  exist only as a convention; no workflow runs them. This work leans on
  them, so they become a CI step now.
- **Regression:** the four existing cells run against the `virt` build and
  against the default build. The MSR helper refactor is verified by the
  default build alone before anything else lands.

## 6. Risks and unknowns

- Everything runs under nested KVM. A bug in KVM's emulation of VMRUN can
  look like ours. Unexplained behaviour gets cross-checked on a second kernel
  version or a spare AMD board before it is believed.
- The lazy FPU design depends on the compiler target; the build guard is the
  mitigation. Hand-written asm added later must not touch SSE on a vCPU
  thread's exit path.
- `spawn_kernel_thread` has no callers today, so kernel threads have never
  actually run. This rung is their first user, which is why the groundwork
  proves them alone before any vCPU depends on one.
- `exit_process` is the only way a kernel thread ends today and was written
  for user processes. If it turns out not to be clean for a kernel thread, a
  small kernel-thread exit goes in with the groundwork.
- The stack hand-off defect was found by reading and has not been reproduced.
  The stress test should be run before the fix as well, with the window
  widened artificially, so that it is known to catch it.

## 7. Left to the builder

- Exact field names and module split inside `virt/`.
- How vCPU structs are stored behind the handle.
- The toy sources and how they are assembled.
- Wording of the `[VIRT]` lines, as long as the assert script matches them.
