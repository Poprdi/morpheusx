# Rung 4: interrupts and time

Design for rung 4 of `docs/virt-ladder.md`. Builds on rungs 1 to 3. Written
2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

Measurements behind the choices here are in `docs/virt-ref-ovmf-trace.md` and
`docs/virt-ref-debian-q35.md`.

## 1. What this rung delivers

The guest can be interrupted and can tell time. That takes three things: the
interrupt controllers and timers a PC has, a way to push an interrupt into a
running vCPU, and a host that can wake a sleeping vCPU or pull a running one
out of the guest at a precise moment. The third is host scheduler work and
is the larger half of this rung.

Proof, one vCPU, no disk:

- a key sent to the guest's serial port at the firmware's prompt opens the
  boot manager menu, as on QEMU. Without a working timer interrupt the
  firmware ignores keys, which was checked on QEMU;
- the firmware's periodic tick arrives every 10 ms, measured on the host;
- an interrupt test ROM prints the same results on MorpheusX and on QEMU. It
  takes interrupts from every source this rung builds: the APIC timer in its
  three modes, the PIT through the IOAPIC and through the PIC, an IPI to
  itself, an NMI, and interrupts that arrive while masked or in a shadow;
- while the firmware idles, the vCPU thread is blocked and its host core is
  idle, not spinning;
- of several thousand timer interrupts due while the guest is halted, on an
  otherwise idle host, 99 % are delivered within 100 microseconds of their
  deadline and none later than a tick. A hard maximum would fail at random: a
  bare timer wake-up under nested KVM, with nothing of ours around it, had a
  median of 9 microseconds and still exceeded 100 a few times in 3000.

Not in this rung: more than one vCPU (the design allows for it, rung 7
proves it), PCI interrupts, MSI.

## 2. Approaches

**Where the interrupt controllers live**

- *All in `morpheus-vmm`, software only (picked).* Local APIC, IOAPIC, both
  PICs and the PIT are plain state machines, identical on AMD and Intel,
  testable on the host, and they are exactly what the exit fuzzer will want
  to attack later. Nested KVM does not expose AVIC, so there is no hardware
  help to use anyway.
- *Local APIC in the HAL using hardware assists.* Faster on machines that
  have AVIC or APICv. Two implementations, neither testable off target, and
  unavailable in the dev loop. A later optimisation, not a starting point.

**How the host learns that a guest deadline has passed**

- *The host LAPIC timer in one-shot mode with a per-core deadline queue; the
  scheduler tick becomes one entry in it (picked).* One timer source,
  microsecond precision, works everywhere the kernel already runs.
- *A second hardware timer (HPET) for guest deadlines.* Leaves the tick
  alone, but needs IOAPIC or MSI routing the host does not have, and the
  inner MorpheusX would then need an emulated HPET from the outer one.
- *Handle guest timers at the existing 100 Hz tick.* No scheduler change,
  10 ms granularity. Good enough for firmware, poor for Linux. Kept as the
  first build step (section 3.7), not as the result.

**How a woken vCPU gets a core**

- *A reschedule IPI and a scheduler entry that switches without counting a
  tick (picked).* Today a woken thread waits for the next tick on some core,
  up to 10 ms. Guest interrupt latency would inherit that.
- *Raise the tick rate.* Burns every core to shave latency to 1 ms and
  changes all tick-based accounting.

**Which interrupts the model hands to the vCPU**

- *Inject at entry, ask for a window when the guest is not ready (picked).*
  The glue asks the virtual LAPIC for its highest deliverable vector. If the
  vCPU can take it, it is injected with the next entry; if not, the HAL is
  asked to exit as soon as the guest becomes interruptible. This is the
  model both vendors support directly and it keeps all priority logic in one
  place.
- *Let the hardware hold a pending virtual interrupt with its priority.*
  Vendor-specific and splits priority logic between hardware and model.

## 3. Design

### 3.1 Devices in `morpheus-vmm`

- **Local APIC, one per vCPU.** Full register set: ID, version, task and
  processor priority, EOI, logical destination and format, spurious vector,
  in-service, trigger-mode and request bitmaps, error status, the local
  vector table, the interrupt command register, and the timer (divide,
  initial count, current count). Reached two ways over one backend: the MMIO
  page at its default address, and the x2APIC MSR range. Moving the MMIO
  base is not supported and stops the VM.
- **APIC timer.** One-shot, periodic and TSC-deadline modes. The virtual APIC
  bus runs at 1 GHz, one count per nanosecond. This is fixed by the firmware:
  it asks for a 10 ms tick by writing 10,000,000 and never calibrates.
- **IOAPIC.** 24 pins, redirection table, edge and level with remote-IRR
  and EOI handling.
- **PIC pair.** Initialisation words, masks, priority, the cascade, polled
  mode, edge and level. Its output feeds LAPIC LINT0 as on a PC.
- **PIT.** Three channels, the modes firmware and Linux use for periodic
  ticks and for calibration, plus the gate and output bits of port 0x61.
  MorpheusX as a guest calibrates against channel 2 by polling, which needs
  no interrupt, only correct counting.
- **RTC.** Wall-clock registers derived from the host clock, the status
  registers including update-in-progress, and the CMOS bytes from rung 3.
  Its interrupts are not implemented in this rung; enabling one is logged.
- **ACPI PM block.** The PM timer from rung 3, plus status, enable and
  control registers and the SCI line.
- **Serial input.** A recurring 10 ms entry in one core's timer queue polls
  the host's guest-console port for received bytes and feeds them to the 16550
  model, which raises its line and wakes the vCPU. It does not live in the
  vCPU loop, because an idle Linux guest may not come round for seconds.
- **Routing.** One function, `raise(line, level)`, fans an ISA line out to
  its PIC pin and its IOAPIC pin with the q35 mapping, including the timer's
  override to pin 2.

No HPET is built. Debian on QEMU q35 without one, and without paravirtual
clocks, boots cleanly on the TSC. The PIT is not optional: without it the
same kernel panics in its IOAPIC timer check, so channel 0 on IOAPIC pin 2,
channel 2 and port 0x61 all have to be right.

### 3.2 Time

- Two traits in `morpheus-vmm`, implemented by the glue:
  - `Clock`: nanoseconds since VM power-on, monotonic.
  - `Timers`: arm or cancel a deadline for a small fixed set of timer ids
    (one APIC timer per vCPU, the PIT, later the RTC). On expiry the glue
    calls `Machine::timer_expired(id, now)`.
- Every guest-visible time source derives from that one clock: PIT counts,
  PM timer value, RTC seconds, APIC current count. A guest that calibrates
  one against another therefore gets a consistent answer no matter how long
  its exits take.
- Guest TSC is host TSC plus a per-VM offset fixed at power-on. No scaling.
  A guest write to the TSC adjusts the offset. Guest time keeps running
  while a vCPU is descheduled.

### 3.3 Additions to the `Virt` trait

```rust
fn vcpu_inject(&self, v: VcpuHandle, ev: GuestEvent) -> Result<(), VirtError>;
fn vcpu_inject_state(&self, v: VcpuHandle) -> InjectState;
fn vcpu_request_window(&self, v: VcpuHandle, irq: Option<IrqWindow>, nmi: bool);
fn vcpu_kick(&self, v: VcpuHandle);
```

- `GuestEvent`: external interrupt with vector, NMI, or exception with
  vector and optional error code. Exceptions are already used by rung 3 for
  policy faults; this rung adds the other two.
- `InjectState`: whether the vCPU can take an interrupt right now (interrupt
  flag set, no interrupt shadow, nothing already queued) and whether it can
  take an NMI.
- New exits `IrqWindow` and `NmiWindow`.
- `IrqWindow` is either "as soon as the guest takes interrupts at all" or the
  same plus "and its task priority is below this class". The hardware does the
  comparison itself (virtual interrupt priority on SVM, TPR threshold on
  VT-x), so a guest that lowers CR8 is noticed without intercepting CR8. The
  first form is for the PIC, whose interrupts ignore task priority: a window
  of class 0 never opens at task priority 0, so it cannot be expressed as a
  class (both measured on SVM).
- **An event cut short by an exit** is put back by the HAL for the next entry.
  The caller never sees it. If the HAL also has a new exception to give the
  guest, such as a #DB raised while an interrupt was being delivered, the
  exception goes first. The interrupted interrupt or NMI follows at the next
  entry, and an interrupted exception is dropped, because running the
  instruction again raises it again. This is KVM's rule too.
- The guest's CR8 and the virtual LAPIC's task priority are kept equal: the
  glue copies it into the vCPU before entry and back after exit.
- `vcpu_kick` is the one call that does not have to come from the owning
  thread; any thread or interrupt handler may make it. **Both sides fence
  (correction, review 2026-12-18).** The requester sets the request flag with
  a locked read-modify-write, which is a full fence on x86, and only then
  reads the vCPU's published "in guest mode on core X". If it is set, it
  sends the kick IPI to X. `vcpu_run`, with interrupts off, does the mirror
  image: it publishes "in guest mode on this core", then a full fence, then
  takes the flag with an atomic swap and returns `Interrupted` without
  entering if it was set. x86 may let a load pass an earlier store to another
  address, so a fence on one side only is not enough: the requester's flag
  store can still sit in its store buffer when it reads "not in guest mode",
  while the vCPU reads the flag as clear and enters, and the request then
  waits for some unrelated exit. With both fences, in any interleaving at
  least one side sees the other. An IPI that lands after the check stays
  pending and ends the guest the moment it is entered. The order matters:
  checking before publishing loses kicks.
- **Core publication.** The published word holds the core id and an "in
  guest" bit. Only the vCPU's own thread writes it, with interrupts off: set
  as above, cleared right after the exit returns and before interrupts are
  enabled, so before the thread can be switched out or migrate. A requester
  reads it fresh for every request and never caches it. A requester that read
  a core id which has just gone stale sends a spurious kick; the handler only
  acknowledges, so the cost is one exit of whatever runs there. Only the
  vCPU consumes the flag.
  - Invariant: once a requester's flag store is done, the vCPU does not stay
    in guest mode longer than one IPI delivery without returning
    `Interrupted`, and never enters with the flag set.
  - Real stimulus: on a host with at least two cores (QEMU `-smp 2` or more,
    nested SVM), a host thread on another core posts requests in a loop to a
    vCPU running a guest loop that makes no exits of its own; plus the test
    ROM's IPI and timer cases.
  - Observable outcome: per-vCPU counters for requests posted, requests seen,
    kicks sent and `Interrupted` exits, printed as one line at the end;
    posted equals seen, the worst request-to-exit delay is printed, and the
    lost wake-up detector of section 4 logs nothing.
  - Negative control: a debug build where the requester sets the flag with a
    plain store and no fence, and one where `vcpu_run` checks before it
    publishes. The second must show a lost request (the guest loop runs past
    the cell's timeout). The first window is a few cycles wide and may not
    reproduce in a cell; if it does not, that is recorded, and the cell is
    not claimed to detect it. A host model-check of the two-sided protocol
    covers that ordering for a model only, not the kernel's code or the HAL
    assembly.
  - Remaining prerequisite: the rung 1 SVM entry path, the kick vector and
    the one-shot timer of this rung, the per-vCPU counters.
  - Status: design only, not implemented, not tested.

On SVM: injection uses the event-injection field; the interrupt window is a
pending virtual interrupt with its intercept; NMI masking is tracked by
intercepting the guest's return from the handler.

### 3.4 The vCPU loop

In the kernel glue, per iteration:

1. Clear this vCPU's wake flag. From here on, anything that arrives sets it
   again.
2. Handle requests addressed to this vCPU: stop, reset, expired timers.
3. Look for work in the virtual LAPIC, and in the PIC if LINT0 is in
   external-interrupt mode. Three different questions are asked, and mixing
   them up loses interrupts:
   - *Can it be injected now?* The vector is above the processor priority and
     the vCPU can take an interrupt. Inject it and mark it in service.
   - *Is something waiting that could become injectable without an exit?* The
     guest has interrupts off, is in a shadow, or masks the vector by task
     priority alone. Request a window of the matching kind. A vector held
     back by one already in service needs no window, since the guest's EOI is
     an exit.
   - *Should a halted vCPU wake?* Only for an interrupt above the processor
     priority with the guest's interrupt flag set, or for an NMI or INIT. A
     guest that halts with interrupts off stays halted.
4. Copy task priority in, run, copy it out.
5. On `Halt`: advance past it; if the third question says no, block (section
   3.6). On `IrqWindow`: drop the request and loop. On `Interrupted`: loop.
   Everything else goes to `Machine::handle_exit`.

**Raising an interrupt always does three things in this order:** record it in
the model, set the target's wake flag, then wake or kick. The flag is set in
every case, with a locked read-modify-write, so the reads that follow cannot
pass it. Then both states are checked, not one or the other: the blocked
state under the process table lock (section 3.6), and the published guest
mode (section 3.3). A timer that expires after the loop looked for work and
before the thread blocks finds the vCPU neither blocked nor in guest mode,
and only the flag tells the thread not to sleep.

Device code runs with host interrupts off while it holds a lock, so a tick
cannot preempt a lock holder and spin every other vCPU for a timeslice. No
exit handler does slow work; slow work belongs to worker threads (rung 5).

### 3.5 Host timer

Under the `virt` feature only; without it the periodic tick is untouched.

- `Timer` in the HAL API gains a one-shot arm in nanoseconds for the calling
  core. The x86 HAL implements it with the LAPIC timer using the calibration
  it already has; TSC-deadline mode is used where the CPU has it.
- New kernel module with one small deadline queue per core. Entries are
  touched only by their owning core with interrupts off; another core
  cancels by flipping an atomic state, never by editing the queue.
- The 100 Hz scheduler tick is a recurring entry in each core's queue.
- The timer interrupt handler runs expired entries, then: if the tick entry
  was among them, the normal `scheduler_tick` path runs; if not, the
  no-tick scheduler entry of section 3.6 runs only if an expiry woke a
  thread. Then it arms the core for its next deadline.
- A guest timer is armed on the core its vCPU thread is on at that moment.
  If the thread has moved by expiry, the expiry handler kicks or wakes it
  where it is. That costs one IPI in the uncommon case and keeps the queues
  private.

### 3.6 Blocking, waking and two new interrupt vectors

**A scheduler entry that is not a tick.** The reschedule vector enters the
same save, pick and restore path as the timer interrupt, on the per-core
interrupt stack from rung 1's groundwork, through a new Rust entry. It can
also be raised by the running thread on itself. It makes a scheduling decision
and nothing else. That needs more than splitting `scheduler_tick`: budget,
ageing, load averages and the parking decision are updated inside `pick_next`
today, so choosing a thread and accounting for a tick have to be separated
there first. Idle time is booked by a timestamp the boot thread keeps for one
core and every core's pass clears; it becomes a per-core measurement taken
when a core enters and leaves its idle context.

**Blocking gives up the core. (call)** Today a thread that blocks halts in
place, and its core does nothing else until the next tick. Instead it marks
itself blocked and raises the reschedule vector on itself, so another ready
thread, for instance the disk worker it is waiting for, runs at once. The
steps, with host interrupts off from before the first to the end of the third
and on again before the caller continues:

1. Take the process table lock. If the wake flag is set, leave.
2. Mark the thread blocked, drop the lock.
3. Raise the reschedule vector. The thread comes back from it when woken.
4. Go to step 1 in case it came back for another reason. On leaving, mark it
   running again.

**The existing blocking paths move to the same helper, as groundwork.** There
are twelve open-coded halts in the scheduler and the syscall handlers, futex
wait, sleep, process wait and readiness wait among them. Those that halt once
and return are wrong today: an interrupt that is not a scheduler pass sends
them back to their caller still marked blocked, and the next tick parks them
until someone wakes them again. NIC and USB interrupts can do that now, and
this rung adds three more sources that hit every process. Two related
problems are fixed alongside: the readiness wait counts itself again on every
spurious wake, and the boot thread, which spins for a key after
`MORPHEUSX_BOOT_OK`, halts between polls.

**Waking.** `BlockReason::VcpuIdle` is new. Waking sets the flag with a
locked read-modify-write, then takes the process table lock, sets the thread
ready if it was marked blocked, and sends a reschedule IPI. The blocker
checks the flag and marks itself blocked under the same lock, so either it
sees the flag or the waker sees it blocked:

- If the thread has not left its core yet, that core gets it, since no other
  core may run it.
- Otherwise an idle core gets it, the last one it ran on by preference.
- Otherwise the last core it ran on gets it and preempts what runs there.

**(call)** The IPI names the thread it is for, and the receiving core switches
to that thread directly if it is still ready. Going through the normal choice
would not do: it gives a woken thread no preference, and the latency would be
anything up to a tick. Two limits keep this fair: only vCPU threads and VM
workers are woken this way, and they do not preempt each other, which is left
to the tick. They may run on any core, the boot core included.

**The kick vector**'s handler only acknowledges the interrupt. Its whole
effect is that its arrival ends guest mode.

A device raising an interrupt calls one glue function that does the three
steps of section 3.4.

### 3.7 Build order inside the rung

1. Devices and injection, with guest deadlines handled at the existing
   100 Hz tick and wake-ups waiting for the next tick. The key press and the
   test ROM, minus its timing checks, work here. This separates device-model
   bugs from scheduler bugs.
2. The blocking helper, still halting in place, as a fix on its own. Then the
   scheduler split and the reschedule vector, in every build and not only with
   `virt`, and the helper switched over to it.
3. The one-shot host timer and the kick vector. The latency proof is met
   here.

## 4. Failure handling

- An access to a register a device does not model is logged once per
  register and treated as reads-zero, writes-ignored for interrupt
  controllers and timers, where guests probe freely. A mode the model does
  not implement (for example an unsupported PIT mode) stops the VM, since
  silently wrong timing is worse than a clean stop.
- A deadline queue that is full is a host bug; it asserts in debug builds
  and falls back to the tick in release.
- A vCPU that stays blocked with a deliverable interrupt is a lost wake-up.
  The tick-time housekeeping checks for exactly that and logs it, so the
  bug class is visible instead of presenting as a slow guest.

## 5. Testing

- **Host tests, per device:** each model against its datasheet behaviour:
  LAPIC priority and EOI rules, timer modes, IOAPIC level handling, PIC
  initialisation and cascade, PIT counting in each mode.
- **Trace replay:** a trace of Debian booting under QEMU's software CPU
  contains every write to and read from the PIC, PIT, LAPIC and IOAPIC.
  Replaying the writes into the models and comparing every read that does not
  depend on time is a differential test against QEMU's own devices. The
  firmware trace alone is not enough: it uses nothing but the local APIC.
- **Test ROM:** a flat image like rung 2's toy, so plain `qemu -bios` runs it
  unchanged and provides the expected output.
- **Host tests, glue logic:** the deadline queue, including cross-core
  cancel, with a fake clock.
- **Boot cell:** the key press and the test ROM against stored QEMU
  references.
- **Scheduler regression:** all existing matrix cells, with and without
  `virt`.
  The scheduler split is the riskiest change so far to existing behaviour.
- **Latency:** the host records deadline and delivery time for guest timer
  interrupts and prints a small histogram on request.

## 6. Risks and unknowns

- The scheduler change touches the core of the kernel. It is done as its
  own step with the matrix as its gate, before any guest depends on it.
- **Slow exits can spoil the guest's TSC calibration.** Linux times a burst of
  PIT reads against the TSC and gives up if single reads take too long. On
  QEMU with every device access traced, that failed in three boots out of
  three; Linux then used the PM timer, and once fell back to it as the clock
  for good. Our port exits are dearer than KVM's and nested on top. The PIT
  read path is therefore kept short, and the PM timer has to be accurate
  because it is the fallback.
- Under nested KVM every host LAPIC write is itself an exit to the outer
  hypervisor. Re-arming the timer on every interrupt may be visibly slow in
  the dev loop while being fine on metal. If so, arming is skipped when the
  next deadline is unchanged.
- NMI injection is designed here but first exercised under load in rung 7.
- Timing checks have natural noise under nested virtualization; tolerances
  are set from repeated runs, not guessed.

## 7. Left to the builder

- Internal structure of each device model.
- Queue sizes and the choice of data structure for deadlines.
- Vector numbers for the two new interrupts.
