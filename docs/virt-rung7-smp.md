# Rung 7: SMP guest

Design for rung 7 of `docs/virt-ladder.md`. Builds on rungs 1 to 6. Written
2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

## 1. What this rung delivers

A guest with N virtual CPUs. The firmware starts its application processors
the way it does on hardware, Linux brings them all up, they interrupt each
other, and time stays consistent across them. Earlier rungs were written
with this in mind; this rung turns "should work with more than one" into
"proven with more than one".

Proof, in a Debian guest with N = 4 on a host with at least 4 cores:

- `nproc` reports 4 and `dmesg` shows every CPU brought up with no warning
  about TSC synchronisation and no clocksource marked unstable;
- a parallel kernel build inside the guest completes;
- an hour of mixed load (CPU, context switches, timers, memory, disk and
  network together) completes with no guest stall warnings;
- `echo l > /proc/sysrq-trigger` prints a backtrace from every CPU, which
  only works if NMIs reach every vCPU;
- the same build completes with N larger than the number of host cores.

Not in this rung: CPU hotplug, more than one socket or any NUMA shape,
hardware-assisted interrupt delivery.

## 2. Approaches

**vCPUs and host cores**

- *One free-running kernel thread per vCPU (picked).* The host scheduler
  places them like any thread. More vCPUs than cores simply works, and the
  world switch was built for migration from rung 1.
- *Pin each vCPU to a core.* Slightly less to reason about, no migration
  cost. Fails when N exceeds the core count and leaves host scheduling
  rigid.

**Locking in the device model**

- *One lock per VM around device state, taken per exit, kept until it is
  measured to hurt (picked).* It is the arrangement least likely to hide a
  race, and goal one wants correct before fast. Everything that crosses
  vCPUs without the lock is a per-vCPU atomic request flag.
- *Fine-grained locks from the start.* Faster under interrupt-heavy load.
  Every pair of locks is a possible ordering bug, found only under exactly
  the load the soak applies.

If measurement later says the single lock is the bottleneck, the first
split is the local APIC, one lock per vCPU, since APIC access dominates.

**Who changes a vCPU's state on INIT and SIPI**

- *The target's own thread (picked).* The sender only posts a request and
  kicks or wakes the target. The rule from rung 1, one thread touches a
  vCPU, stays unbroken.
- *The sender writes the target's registers.* Needs the target stopped
  first, which is the same kick plus a wait, with more ways to go wrong.

## 3. Design

### 3.1 Threads and placement

- `Vm` owns N vCPUs and N threads, created at VM start.
- vCPU threads get one scheduler policy class of their own choosing
  **(call: throughput)** and no affinity.
- The pause filter is enabled: a vCPU that spins in a pause loop exits, and
  its thread gives up the core through the no-tick scheduler entry of
  rung 4. VT-x has the same feature under the name pause-loop exiting, and
  rung 9 uses it. This is what keeps N greater than the core count from collapsing
  when a preempted vCPU holds a guest spinlock.

### 3.2 vCPU states and start-up

Each vCPU is in one of: running, halted, waiting for SIPI, stopped.

- At power-on vCPU 0 is running from the reset vector with the BSP bit set
  in its APIC base; all others wait for SIPI with their threads blocked.
- INIT addressed to a vCPU posts an init request. Its thread, at the top of
  its loop, resets the vCPU with `ResetKind::Init`. A vCPU without the BSP
  bit then waits for SIPI; the one with it starts again at the reset vector.
- SIPI with vector V posts a start request carrying V. Since the sender does
  not wait, it often arrives before the target has acted on its INIT. The
  target therefore applies a pending INIT first and the start request
  second, and judges the start request by the state it is in then: waiting
  for SIPI means it sets its code segment and instruction pointer from V and
  runs; any other state means it drops the request, as hardware does.
- INIT must reach a vCPU that has halted with interrupts off. Firmware parks
  its application processors that way between uses and wakes them with a
  fresh INIT each time, nine times in one boot with four CPUs. The request
  wakes the thread regardless of the guest's interrupt flag.
- Firmware sends one SIPI per INIT when it sees an AMD CPU and two on Intel.
- INIT level de-assert is ignored.
- Broadcast forms (all, all but self) are expanded by the sender's APIC
  into individual requests.

### 3.3 Interrupts between and into vCPUs

- An interrupt command register write is resolved against all local APICs:
  physical or logical destination, flat or cluster format, and the
  shorthands. Fixed and lowest-priority delivery set the request bit on
  each target; NMI, INIT and start-up post requests.
- Lowest-priority delivery goes to the matching vCPU with the lowest
  processor priority, lowest id on a tie. IOAPIC pins and MSI messages use
  the same resolver.
- After the lock is released, each affected vCPU gets the full rung 4
  sequence: its request flag set with a locked read-modify-write, then both
  the blocked test and the guest-mode test, waking and kicking as each says.
  "Woken if blocked and kicked otherwise", decided once on a single read, is
  wrong: a vCPU between exit and block is neither, and only the flag reaches
  it; a stale read of one state must not skip the other test.
- NMI injection follows the rung 4 design: inject when the vCPU can take
  one, otherwise ask for an NMI window.

### 3.4 Waking without losing wake-ups

With several threads posting interrupts to a vCPU that is about to halt,
the blocking helper of rung 4 section 3.6 carries the weight. The case that
matters here is the target that has marked itself blocked while its core has
not switched away yet. No other core may run it, so the wake-up must go to
that core. Sent anywhere else it waits for the next tick, and the guest crawls
without anything being visibly wrong.

**Kicks across cores and migration (correction, review 2026-12-18).** The
kick and entry ordering of rung 4 section 3.3 is two-sided: the requester's
flag store and the vCPU's "in guest mode on core X" store are each followed
by a full fence before the other side's state is read. With one vCPU most of
this was hidden; here many requesters on many cores hit vCPUs that migrate.
The published core id is cleared before the vCPU thread can leave its core,
so a requester sees either the current core, a stale core (a spurious kick,
harmless), or "not in guest mode" (the vCPU will see the flag before its next
entry). Several requesters may set flags at once; each does the whole
sequence, and the flag is a set of bits, never a counter a requester clears.

- Invariant: no posted request (interrupt, NMI, INIT, SIPI, stop) waits
  longer than one IPI delivery in guest mode, or one wake-up in a blocked
  state, before the target's loop sees it, across any number of requesters
  and any migration of the target.
- Real stimulus: Debian with four vCPUs on four host cores, and with more
  vCPUs than host cores, under an IPI-heavy load (a parallel kernel build,
  and `perf bench sched` or a similar IPI ping-pong in the guest), with the
  host scheduler free to migrate the vCPU threads.
- Observable outcome: per-vCPU counters of requests posted and seen, kicks
  sent, spurious kicks and migrations; posted equals seen at the end; the
  lost wake-up detector logs nothing; no guest RCU stall or soft lockup line.
- Negative control: the two rung 4 debug builds (requester fence removed;
  vCPU checking before publishing). The second must produce a detector line
  or a guest stall within the run; if the first does not reproduce, that is
  recorded and not claimed. The host stress test of section 5 runs against
  the model crate and does not cover this kernel path.
- Remaining prerequisite: the rung 4 kick protocol and counters, vCPU
  threads that can migrate, and an SMP guest.
- Status: design only, not implemented, not tested.

### 3.5 What the guest is told

- The CPU count goes to firmware through the firmware config channel and
  to the OS through one local APIC entry per vCPU in the MADT.
- APIC id equals vCPU index.
- CPUID topology describes one socket with N single-threaded cores. The
  per-vCPU parts of CPUID (initial APIC id, topology leaves) are filled in
  per vCPU; everything else is shared.
- Every vCPU has the same TSC offset. Together with a host whose cores have
  synchronised, invariant TSCs, the guest's cross-CPU TSC check passes even
  as threads migrate. In the dev loop QEMU hides the invariant bit unless
  told otherwise, so the cells and the control run use `+invtsc`.

### 3.6 Address-space changes

Guest TLB shootdowns are ordinary guest IPIs and involve the host only as
IPIs. The second-stage tables do not change after VM start in goal one, so
no cross-vCPU invalidation protocol is built. If a later rung changes them
at run time, it must kick every vCPU and wait for each to leave guest mode
before the change counts as done; this note is the reminder.

### 3.7 Workers

The disk workers and the net pump from rungs 5 and 6 already run on their
own threads and already use the wake-or-kick function. With N vCPUs they
choose the interrupt's target through the resolver instead of assuming
vCPU 0.

## 4. Failure handling

- A vCPU that takes a triple fault stops the whole VM, as on hardware where
  it resets the machine; rung 8 turns that into a reset.
- The lost wake-up detector from rung 4 now covers every vCPU and reports
  which one, with its pending vectors.
- A vCPU thread that fails to start aborts VM creation and tears down the
  ones already started.
- Start-up requests to a vCPU index that does not exist are ignored.

## 5. Testing

- **Host tests:** the destination resolver over the full matrix of
  destination mode, format, shorthand and delivery mode; the INIT and SIPI
  state machine including out-of-order and repeated requests; lowest
  priority selection.
- **Host stress:** a multi-threaded test that hammers one machine model
  from several threads with APIC writes, interrupt raises and timer
  expiries, checking invariants (no vector both lost and unserviced, in
  service bits balanced by EOIs). It tests the model crate on the host's
  memory model and scheduler. It says nothing about the kernel's scheduler,
  the HAL's entry path or the kick IPIs; those are covered only by the boot
  cells.
- **Boot cells:** firmware alone with four vCPUs reaching its final line;
  Debian with four vCPUs and the `nproc` and `dmesg` checks; one cell with
  more vCPUs than host cores.
- **Oracle:** the same guest on QEMU with four CPUs; CPU bring-up lines,
  `/proc/interrupts` layout and topology as the guest reports them are
  compared.
- **Load:** the mixed load hour and the kernel build are run by hand at
  first and scripted once stable, with the guest disk sized for it.

## 6. Risks and unknowns

- Lost wake-ups and lost kicks present as a guest that hangs or crawls.
  They are the expected bug class of this rung; the detector and the
  per-vCPU counters exist to make them visible quickly.
- The single lock may make interrupt-heavy loads slow under nested
  virtualization. That is accepted until it blocks a proof.
- A Linux guest on an unknown hypervisor stays in xAPIC mode even when
  x2APIC is offered, which makes every IPI two decoded MMIO exits. Measured
  on QEMU, Linux switches to x2APIC when the hypervisor signature is KVM's,
  even with every KVM feature bit off. Presenting that signature is the known
  lever if IPI cost blocks a proof; it is not used by default.
- The kernel build needs packages, disk space and a long run under nested
  virtualization. If it proves impractical in the dev loop, it runs on a
  smaller configuration; it is not replaced by a synthetic load.
- The host scheduler has never carried this many compute-bound kernel
  threads. Starvation of the boot thread or the workers is watched for.

## 7. Left to the builder

- The request flag encoding and the state enum.
- Pause filter thresholds.
- The mixed load recipe.
- When and whether to split the lock.
