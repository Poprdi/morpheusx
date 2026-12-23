# Rung 8: hardening and soak

Design for rung 8 of `docs/virt-ladder.md`. Builds on rungs 1 to 7. Written
2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

## 1. What this rung delivers

Goal one, finished on AMD. The guest already boots, talks and scales; this
rung makes the claim "a guest can only hurt itself" true and then tests it
for a day. It has five parts: the guest's full life cycle, a systematic
pass over everything a guest controls, extended CPU state so guests get
AVX, MorpheusX booting as a plain guest of itself, and the syzkaller soak.

Proof:

- a guest that runs `reboot` in a loop comes back 100 times; `poweroff`
  stops the VM cleanly; a guest that triple-faults is reset, not stuck;
- creating and destroying a VM 1000 times, including while the guest is
  busy with disk and network, leaves host memory, threads and timers at the
  baseline recorded after a warm-up, within the tolerance of section 3.8;
- an AVX workload on every vCPU produces correct results while the host
  preempts and migrates the vCPU threads;
- an ordinary MorpheusX image boots as a guest and its serial log passes
  the existing `qemu-assert.sh` checks;
- the device model survives a long randomised exit stream on the host
  without a panic or an out-of-bounds access;
- the soak bar in section 3.6 is met, with zero unhandled-exit log lines
  during it.

Not in this rung: side-channel hardening between guest and host, guest
display, persistent firmware variables, anything nested.

## 2. Approaches

**Giving guests AVX when the host only saves legacy FPU state**

- *Extended state handled for vCPU threads only, through a scheduler
  switch-out hook (picked).* The host turns on `CR4.OSXSAVE` but keeps its
  own XCR0 at x87 plus SSE, so nothing else in the system starts using AVX.
  A vCPU loads the guest's XCR0 and full state before entry and leaves them
  live while its thread handles exits. When the scheduler takes the thread
  off its core, a hook saves the full state and restores the host XCR0. The
  existing FXSAVE of the outgoing thread has already run by then and the
  FXRSTOR of the next one follows, both unchanged. Before the next entry
  the state is reloaded, and XCR0 is checked and set to the guest's value
  on every entry, not only after a move between cores (section 3.4). Every
  other thread, the context switch assembly and the user ABI stay as they
  are.
- *Convert the whole kernel to XSAVE.* The right end state if userland is
  ever to have AVX. It changes the context switch, every thread's save
  area, signal frames and the syscall surface, none of which goal one
  needs.
- *Keep AVX hidden.* Zero work. Distributions built for newer x86-64
  levels would not run, which falls short of "everything working".

**How a wedged guest is reset from outside**

- *A command on the host's own serial line (picked).* The host already owns
  COM1. Reading single-line commands from it works when the network is
  dead, which is exactly when a reset is needed, and works unchanged on a
  real board behind the serial harness.
- *A TCP control port on the host stack.* Convenient from scripts, but
  depends on the very network path that may be what is wedged.
- *A watchdog device in the guest.* Needs guest cooperation; a hard hang
  never pets or trips it.

**Where guest crash reports come from**

The pass bar compares crash titles, and syzkaller's mode for a machine it
reaches only over ssh reads the console by running `dmesg` over that same
ssh. A guest that panics takes the connection with it, so many crashes would
arrive as "lost connection" with no title.

- *The guest's serial console, captured on the workstation for the whole
  soak and run through syzkaller's own report parser afterwards (picked).*
  The console is already captured, needs nothing from the dying guest, and
  the same procedure works on the control.
- *Kernel log preserved in RAM across the reset.* syzkaller can read it. It
  needs a reserved RAM range that firmware leaves alone on the way back up,
  which nobody guarantees.

**Which kernel the soak fuzzes**

- *Two stages: the stock Debian kernel without coverage, then a kernel
  built with syzkaller's configuration installed into the same image
  (picked).* The first is a quick end-to-end check of the whole setup with
  an untouched image. The second is the real soak: coverage-guided fuzzing
  goes far deeper, and its sanitisers turn silent guest memory corruption,
  which is how a virtualization bug would often show, into reports. The
  boot chain stays firmware, shim, grub, kernel either way. There is no
  shortcut here: the stock Debian cloud kernel has neither coverage nor the
  address sanitiser built in.
- *Stock kernel only.* Honours "unmodified image" to the letter and gives a
  shallow soak that would miss the bugs it exists to find.

## 3. Design

### 3.1 Life cycle

- **Reset sources:** the reset control port, the fast-reset bit of the
  system control port, the keyboard controller's reset command, the ACPI
  reset register (which points at the first), a triple fault, and a host
  request. The keyboard command works although no keyboard controller is
  there: the firmware's warm reset uses nothing else and spins forever if it
  has no effect, as it does on QEMU without that controller.
- **Power off:** the ACPI sleep control write for the S5 state. Linux writes
  the register twice, first without and then with the enable bit; only the
  second counts.
- **Suspend is not offered. (call)** QEMU's q35 advertises S3 and S4 as well.
  Ours advertises S5 only, and the control is started with S3 and S4 turned
  off so the two match.
- **Asking the guest to shut down:** the host can press the virtual power
  button, a status bit plus the ACPI interrupt. Debian powers off about two
  seconds later. It is the clean way to end a run.
- **VM reset:** every vCPU is asked to stop and acknowledged at the top of
  its loop; workers are quiesced by the reset and drain rule of rung 5
  section 4.4 (generation bump under the VM lock, drain outside every lock,
  stale completions dropped); each device's `reset` runs; then each
  vCPU's own thread resets it, vCPU 0 to the power-on state and the rest to
  waiting for SIPI. Guest RAM is kept as
  it is, as on a real warm reset, so the firmware's RAM-backed variable
  store survives.
- **VM stop:** the same quiesce, then teardown in the order threads,
  devices, vCPUs, address space, RAM. Guest RAM is freed only after every
  worker has exited and no DMA ownership token is held; a host bounce buffer
  left owned by a timed-out host request stays quarantined and is not freed
  with the VM.
- What happens after power-off is a VM config choice: stay off or start
  again.
- Every transition prints one `[VM]` line with the cause.

### 3.2 Everything the guest controls

One pass over the code with a fixed checklist, and the rules made
mechanical where possible.

- `morpheus-vmm` denies, at crate level, the clippy lints for `unwrap`,
  `expect`, `panic`, unchecked indexing and unchecked arithmetic. Every
  guest-derived number is handled with checked or explicitly wrapping
  operations.
- Every exit handler returns a result. An error stops the VM with a state
  dump. Nothing reachable from an exit can panic the host.
- Every loop whose bound comes from the guest has a cap: descriptor chains
  at the queue size, repeated string instructions in chunks with a check
  for pending host work between them, firmware config transfers at the
  item size.
- Guest memory is reached only through `GuestMem`.
- Logging a guest can trigger is once per distinct key with a global cap,
  so a guest cannot flood the host serial.
- No exit handler does unbounded work with interrupts off.
- A host NMI that arrives in guest mode stays pending through the exit and
  is taken by the host's handler. A machine check is consumed by the exit, so
  the backend calls the host's handler itself. Both end in the host's crash
  path, as they would have without a guest; the point is that the report is
  honest, not that the host survives.

### 3.3 Randomised exit streams on the host

A host test drives one machine model with a long seeded stream of random
port, MMIO and MSR accesses with random values, random guest memory
contents under the virtqueues, timer expiries and resets, and checks that
nothing panics and the model's invariants hold. A short run is part of
`cargo test-host`; a long run is started by hand or on a schedule. It is
the first, crude form of the exit fuzzer that goal two builds properly from
inside a guest.

What it, and any model checker or bounded proof run on host code (loom,
Kani or similar), can and cannot show: it covers the `morpheus-vmm` code it
runs, for the streams or bounds it reached, under the host's memory model and
the host's threads. It does not cover the kernel's scheduler, the HAL's world
switch, interrupt delivery, real DMA or the CPU. A model of the scheduler or
of the kick protocol is a check of that model, not verification of the
kernel. Each such run states its bound (stream length, seed count, thread
and preemption bound) with its result.

### 3.4 Extended state

- At `virt` init the host sets `CR4.OSXSAVE` on every core and sets XCR0 to
  x87 plus SSE.
- Each vCPU gets a save area sized from CPUID for the state the guest may
  enable, and a guest XCR0 value.
- A guest `XSETBV` exits; the value is checked against the allowed mask and
  stored. **(call)** The allowed mask is x87, SSE and AVX. AVX-512 and the
  supervisor state components stay hidden, as do `XSAVES` and its MSR.
- The scheduler gains a switch-out hook: a thread can be flagged, and when
  a flagged thread leaves a core a callback runs on that core. It sits in the
  switching code both scheduler entries share, so the tick, the pause yield
  of rung 7, blocking and thread exit all pass through it. It costs one flag
  test for every other thread. Rung 9 uses the same hook for VT-x.
- Before entry, inside the interrupts-off window that ends in the world
  switch: if the vCPU's extended state is not loaded on this core, set XCR0
  to the full allowed mask and restore the area. Then, on every entry, read
  the core's XCR0 and set the guest's own value if it differs. In the hook:
  set the full mask, save the area, set the host XCR0, mark not loaded.
  Saving and restoring always cover the full mask. Under the guest's own
  value, a component the guest has switched off for a moment would be
  skipped and come back holding another vCPU's registers.
- **XCR0 on same-core re-entry (correction, review 2026-12-18).** Setting
  the guest XCR0 only when the state was not loaded, that is only after a
  migration or a switch-out, is wrong. Neither SVM nor VT-x switches XCR0, so
  the guest runs with whatever value the core holds. On the same core it can
  differ from the guest's: a guest `XSETBV` was stored but never applied; host
  code on the core (the hook for another flagged thread, a future host user
  of `XSETBV`) set another value; or another vCPU ran on the core in between.
  "Loaded" is tracked per core as the vCPU and the generation of its state,
  not as a flag in the vCPU, so another vCPU's use of the core shows up. The
  check sits in the interrupts-off window because a switch-out between the
  set and the entry would restore the host value under the guest.
  - Invariant: at every guest entry the core's XCR0 equals the vCPU's guest
    XCR0, and the extended registers are that vCPU's.
  - Real stimulus: an AVX workload in the guest that switches AVX off and on
    with `XSETBV` (a small guest kernel module or the inner MorpheusX) while
    two vCPUs share one host core and the host preempts and migrates them;
    plus the AVX workload proof of section 1.
  - Observable outcome: the guest workload's own result check passes; the
    guest reads back XCR0 with `XGETBV` after each `XSETBV` and reports any
    mismatch; host counters of XCR0 writes at entry, split into after
    switch-out and same-core.
  - Negative control: a debug build that sets the guest XCR0 only when the
    state was not loaded. Its `XGETBV` read-back after a same-core `XSETBV`
    must report a mismatch, or the AVX check must fail with an
    invalid-opcode fault in the guest; the cell must fail.
  - Remaining prerequisite: the switch-out hook, the per-vCPU save area,
    `XSETBV` exits, the CPUID change, and a guest-side test program.
  - Status: design only, not implemented, not tested.
- The CPUID policy stops hiding `XSAVE`, AVX, AVX2, FMA and the features
  that depend on them, and builds the state-enumeration leaf from the
  allowed mask. The `OSXSAVE` bit the guest sees follows the guest's CR4.
- With `CR4.OSXSAVE` on, host user programs see that bit in CPUID too.
  Correct programs then read XCR0, find only x87 and SSE, and stay away
  from AVX.

### 3.5 MorpheusX as a plain guest

An ordinary MorpheusX build on a small disk image is the guest. It does not
virtualise anything; the guest is not offered SVM yet.

What it needs from the machine, from reading its drivers:

- COM1, both PICs, PIT channel 2 with the gate and output bits, the CMOS
  RTC, the system control port and the reset port.
- A keyboard controller that at least answers as absent without hanging the
  probe. If the probe does not tolerate an absent one, a minimal controller
  goes in.
- virtio-blk as a modern device with a memory BAR, version 1 offered, a
  queue of at least 32 entries, requests arriving as three-descriptor
  chains, 16-bit notify writes, and all capability regions within the
  first 16 KiB of the BAR, because that is all its block path maps.
- ACPI RSDP and MADT handed over by the firmware.

The guest's serial output is captured and fed to `qemu-assert.sh` with the
guest's CPU count. Whatever is missing shows up in the unhandled-exit log.

### 3.6 The soak

**Setup in the dev loop**

- The workstation runs QEMU with MorpheusX as the host. MorpheusX runs the
  Debian guest with four vCPUs, a disk and a NIC. QEMU forwards a
  workstation port to the guest's ssh.
- syz-manager runs on the workstation in its mode for a machine it reaches
  only over ssh, pointed at that port. The guest console log, with
  timestamps, is the source of crash titles.
- The guest kernel is set to panic on oops, soft lockup and hung task and
  to reboot on panic, so most guest deaths end in a guest-initiated reset,
  which exercises section 3.1 continuously.
- A small watchdog script beside syz-manager sends the serial reset command
  when ssh has been dead longer than a threshold.
- Syscalls that need `/dev/kvm` in the guest are disabled; they come back
  as the soak for goal two.
- QEMU's serial capture of the host is watched for a panic, a memory
  corruption line or an unexpected `[VM]` stop.

**Control run**

The same image, kernel, syzkaller build and config run against plain
QEMU/KVM with the matching q35 machine, its console captured and parsed the
same way.

**Stages**

1. Stock Debian kernel, coverage off, two hours. Proves the setup.
2. syzkaller-configured kernel installed into the image, 24 hours.

**Pass bar (call, from the roadmap)**

- No host panic and no `[MEM] CORRUPT` line.
- No VM stop that was not a guest-initiated reset or power-off.
- No unhandled-exit log line.
- Every guest crash title seen on MorpheusX is also seen on the control, or
  reproduces on the control when replayed there. A title that reproduces
  only on MorpheusX is a failure until explained.

### 3.7 Gates and owners (correction, review 2026-12-18)

Each gate of this rung has a named owner role, who keeps it running and
decides when a failure blocks. Roles, not people, so the table survives a
change of hands:

| Gate | Owner role |
|---|---|
| Life cycle cells (reboot, power-off, triple fault) | VMM maintainer |
| Destroy-while-busy loop and leak baseline | VMM maintainer with kernel scheduler maintainer |
| Randomised exit streams | VMM maintainer |
| Extended state and XCR0 cells | HAL (SVM) maintainer |
| MorpheusX as a guest | kernel release owner |
| Soak and crash triage | soak owner |
| Interactions across subsystems (worker x storage lock x interrupts, reaper x VM teardown, timer x kick) | kernel scheduler maintainer |

The last row exists because each subsystem's own tests pass alone. The
destroy-while-busy loop and the soak are the only places these paths meet,
and their owner reads every host-side warning from them, not only the guest
crash titles.

The baseline numbers behind each gate (host test counts, matrix cells,
timings) are measured again at the start of each task, never copied from an
older document.

### 3.8 Leak baselines (correction, review 2026-12-18)

A leak check compares against a baseline recorded after a warm-up run, not
against the state at boot: first use allocates caches, per-core structures
and pools that are not leaks.

- Counted: free pages per memory tag, including `AllocatedGuest` and the
  page-table tag; kernel threads in each state; armed timer queue entries
  per core; DMA allocations; claimed disks; heap bytes in use.
- Procedure: one create, run and destroy cycle as warm-up; record the
  counts; run the 1000 cycles; record again.
- Tolerance: zero for guest RAM, table pages, threads, timers, DMA and
  claims. The heap figure gets a tolerance stated with the check and
  justified by a second warm-up run, never assumed.
- Invariant: after the loop every counted figure is at its baseline within
  its tolerance.
- Real stimulus: the destroy-while-busy loop of section 1 on the target.
- Observable outcome: one serial line with each count before and after,
  and pass or fail.
- Negative control: a debug build that skips freeing one guest block per
  destroy must fail the page count.
- Remaining prerequisite: the VM life cycle, kernel-thread spawn and reap
  (not built, see section 6), and per-tag counters.
- Status: design only, not implemented, not tested.

### 3.9 Observability

Per-VM counters, printed by a serial command: exits by kind, injections,
kicks, wake-ups, guest timer latency histogram, frames and requests
dropped by reason, resets by cause. During the soak they are dumped
periodically into the host log.

## 4. Failure handling

This rung is failure handling. The one rule added: when in doubt between
continuing with a guessed emulation and stopping the VM, stop the VM and
say why. A stopped VM is a line in a log; a guessed emulation is a guest
that corrupts itself hours later.

## 5. Testing

Beyond the proofs in section 1:

- **Host tests:** device reset returns each model to its power-on state;
  the life cycle state machine; the XCR0 validation rules.
- **Boot cells:** reboot loop, power-off, triple-fault reset, the
  destroy-while-busy loop, the AVX workload, MorpheusX as a guest.
- **Lints:** the crate-level denials are themselves a test; CI fails when
  one is violated.

## 6. Risks and unknowns

- Crash triage against the control is the expensive part of the soak. Guest
  kernels with sanitisers crash often for reasons that have nothing to do
  with us. The title comparison keeps it mechanical, and it will still
  take time.
- Fuzzing over ssh through two layers of virtualization may be slow enough
  that 24 hours covers little. Executions per second on MorpheusX and on
  the control are recorded so the soak's depth is known, not assumed.
- The create and destroy proof leans on kernel threads being cleaned up
  properly. That is not built yet: `spawn_kernel_thread` exists but nothing
  uses it, and there is no kernel-thread reap path. Since the 2026-12-18
  repair pass reaping runs only in process context, never from the tick, so
  the kernel-thread path must follow the same rule.
- The switch-out hook is another change on the scheduler's hot path.
- Turning on `CR4.OSXSAVE` is visible to the private userland. It needs a
  heads-up there.
- If the stock Debian userland or kernel turns out to require AVX earlier
  than expected, the extended-state work moves forward to whichever rung
  hits it.
- Everything here is still under nested KVM. A pass there is not a pass on
  silicon: nested KVM emulates parts of SVM, hides missing flushes and
  changes timing. Until a bare-metal AMD run exists, the result is reported
  as "AMD under nested KVM", and none of it is evidence for Intel VT-x
  (rung 9). A spare AMD board for one bare-metal run of the proofs is worth
  using if one is at hand.

## 7. Left to the builder

- Serial command syntax.
- Counter set and dump format.
- The seeded stream generator's weighting.
- The watchdog script and its thresholds.
- How the syzkaller kernel package is built and installed into the image.
