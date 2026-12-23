# Rung 9: Intel backend

Design for rung 9 of `docs/virt-ladder.md`. Builds on rungs 1 to 8 and on
the seam check described in `docs/virt-rung2-guest-memory.md`. Written
2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

## 1. What this rung delivers

Everything goal one proved on AMD, on Intel VT-x: the same guest, the same
device model, the same proofs, with only the CPU core swapped. It is also the
first time any of this runs on bare metal instead of under nested KVM, so
half of the work in this rung is expected to be things the real machine
shows that KVM hid.

Proof, in two steps:

1. Under nested KVM on an Intel Linux machine: the proofs of rungs 1 to 8,
   all of them.
2. On the Fujitsu board, bare metal: the same list, ending in the 24 hour
   soak with the bar of rung 8. Two proofs scale with the CPU that is fitted:
   the SMP proof runs with as many vCPUs as the board has cores, and the AVX
   proof is skipped with a logged reason if the CPU has no AVX.

**Vendor gates (correction, review 2026-12-18).** Every proof is gated per
vendor and per platform kind, and a pass counts only for the gate it ran in:

- An AMD SVM pass is no evidence for Intel VT-x. Rungs 1 to 8 passing on AMD
  says nothing about this backend; each proof runs again here.
- Nested QEMU/KVM is not silicon. Step 1 shows the backend against KVM's
  emulation of VT-x, which accepts some states real hardware rejects, hides
  missing invalidations and changes timing. Only step 2 is a VT-x result.
- The same holds the other way: a bare-metal Intel pass does not upgrade the
  AMD results from nested KVM to silicon.
- Each result records vendor, family, model, stepping, microcode revision and
  whether it ran nested or bare metal, read by the kernel from CPUID and
  printed on serial. A result without that line counts as not run.
- Skipped proofs (the AVX proof on a CPU without AVX, the SMP proof's vCPU
  count) are listed as skipped, never as passed.

Prerequisites: an Intel machine with Linux and nested KVM; serial capture
from the Fujitsu board (the harness `docs/testing-infra-plan.md` lists as
T2.1); and a disk for the guest that the host does not boot from, since a VM
claims whole disks. Booting the host from a USB stick and giving the guest
the SATA disk is enough. If both are SATA, the AHCI driver must first learn
to expose more than one port per controller, for which an unused function
already exists.

Not in this rung: VT-x exposed to guests, posted interrupts, APIC
virtualisation, any performance feature the AMD side does not also have.

## 2. Approaches

**Starting point**

- *Grow the spike into the backend (picked).* The spike of the seam check,
  done before rung 5, proved enabling, entry and exit, EPT and real mode
  against the shared trait. This rung fills in what the later rungs added to
  the seam since.
- *Start clean.* Discards a working core for no gain.

**Keeping a control structure valid across thread migration**

VT-x requires that a VMCS be cleared on the core where it was last loaded
before another core may load it. vCPU threads migrate.

- *A switch-out hook in the scheduler (picked).* A thread flagged as a vCPU
  gets a callback whenever it leaves a core, on that core.
  The backend clears the VMCS there and restores the host's SYSCALL MSRs. In
  between, entries use the fast resume path and guest MSR values stay
  loaded. The same hook is what rung 8 uses to save guest extended state, so
  it exists by now.
- *Clear on every return to the caller.* What the spike does. Always
  correct, but every entry pays for a full launch.
- *Pin vCPU threads to cores.* Gives up scheduling freedom to dodge a
  problem the hook solves.

**Taking host interrupts that arrive in guest mode**

- *Leave them pending and take them through the IDT after the exit (picked).*
  Same behaviour as the AMD path, so the scheduler sees no difference. NMI is
  the exception: VT-x consumes it on exit, so the backend re-raises it to the
  host handler itself.
- *Acknowledge on exit and call handlers by hand.* Faster by a little, and a
  second interrupt entry path to keep correct.

## 3. Design

### 3.1 Where it sits

`virt/vmx/` beside `virt/svm/` in the HAL. The vendor is chosen once at
probe; the `Virt` implementation dispatches on it. `stage2.rs` gains nothing
new beyond the `EptFormat` from the spike. Nothing in `morpheus-vmm` or the
kernel glue is aware of the vendor except the CPU policy tables in section
3.6.

### 3.2 Detection and enabling

- CPUID leaf 1 ECX bit 5 says VT-x exists.
- `IA32_FEATURE_CONTROL`: if locked with VT-x off, report disabled by
  firmware. If unlocked, enable and lock.
- The capability MSRs give, for every control field, which bits may be 0 and
  which may be 1. Every control value is computed as wanted bits clamped by
  those; a wanted bit that cannot be set is a probe failure naming the bit.
- Required: EPT, unrestricted guest, MSR bitmaps, load and save of EFER on
  entry and exit, virtual NMIs, EPT 2 MiB pages, single-context EPT
  invalidation, and control over CR8: the TPR shadow, or exiting on CR8
  loads and stores where it is missing. Without either, a guest write to CR8
  changes the real task priority, survives the exit, and can mask the host's
  own tick.
- Used when present: VPID, if single-context invalidation for it exists too;
  1 GiB EPT pages; pause-loop exiting, which stands in for the pause filter
  of rung 7.
- The Fujitsu board and the T450s are expected to have all of the required
  set. The probe is run on both before this rung starts.
- Per core, lazily as on AMD: set `CR4.VMXE`, check the fixed CR0 and CR4
  bits, allocate and enter the VMXON region.

### 3.3 Control structure and host state

- One VMCS page per vCPU. Field access goes through two tiny functions with
  a typed field enum, so no raw encodings are scattered.
- Host state fields that differ per core (GS base, TR base, GDT and IDT
  base, the stack and landing address) are rewritten whenever the vCPU is
  loaded on a core it did not last run on.
- **Guest state is reached through a copy.** VMCS fields can only be read and
  written on the core where the VMCS is loaded, and everything the trait
  offers besides running the guest is called with interrupts on, where a tick
  can take the thread and the VMCS away at any instruction. So: the exit
  fields and the commonly used guest registers are read into the vCPU struct
  before interrupts are enabled after an exit; changes are made to that copy
  and written back inside the interrupts-off window before the next entry;
  and the rarely used groups are fetched on demand by a short interrupts-off
  section that first makes sure the VMCS is loaded on this core. AMD needs
  none of this because the VMCB is ordinary memory.
- After every exit the CPU leaves GDT and IDT limits at maximum and the LDT
  empty. The exit path restores the limits before interrupts are enabled.
- The SYSCALL MSRs and KernelGsBase are not switched by the hardware. A
  kernel thread never executes SYSCALL or SWAPGS, so the guest's values stay
  loaded while the vCPU thread holds the core and the host's are put back by
  the switch-out hook. This mirrors what VMLOAD and VMSAVE give for free on
  AMD.
- VT-x does not switch XCR0 either. The rung 8 rule applies unchanged: in
  the interrupts-off window before every entry, not only after a core change
  or a VMCS clear, the core's XCR0 is compared with the guest's and set if it
  differs. The rung 8 XCR0 cell and its negative control run again here,
  under nested KVM and on the board, as separate results.

### 3.4 Entry, exit and mapping to the shared exit record

The world switch routine has the same contract as the AMD one: entered with
interrupts off, returns with interrupts off, guest general registers in the
vCPU struct.

| VT-x exit | Shared record |
|---|---|
| I/O instruction | `Io`, fields from the exit qualification |
| CPUID, RDMSR, WRMSR, HLT | same-named variants |
| EPT violation | `MemFault` with address and access bits |
| External interrupt, NMI | `Interrupted` |
| Triple fault | `Shutdown` |
| Entry failure | `EntryFailed` |
| Interrupt window, TPR below threshold | the rung 4 window variant |
| Pause-loop exit | same as the pause filter exit on AMD |
| Machine check | host handler called by the backend, then `Interrupted` |
| Anything else | `Unknown` with reason and qualification |

- Instruction length comes from the exit information, so `next_rip` is
  filled exactly as with next-RIP save on AMD.
- CR0 and CR4 use guest/host masks and read shadows. That is the native way
  to refuse bits the guest was not offered. The two cache bits of CR0 must be
  masked here even though AMD lets the guest have them: VT-x neither loads
  nor saves them on entry and exit, so a guest that cleared or set them would
  do it to the host.
- #AC and #DB stay intercepted and are injected back, for the same reason as
  on AMD.
- Event injection, interrupt shadow and the re-injection of an event that an
  exit interrupted all have direct counterparts; the rung 4 seam was written
  with both in view.
- Segment state is checked far more strictly on entry than on AMD. The
  backend derives the VT-x "unusable" flag from a clear present bit in the
  shared attribute encoding and normalises the reset-state values of TR and
  LDTR to what entry checks demand.
- Long mode entry control follows the guest's `EFER.LMA`.

### 3.5 Second-stage tables and TLB tagging

- EPT with four levels, write-back memory type for RAM, device ranges never
  mapped, read-only mapping for the firmware image.
- Each vCPU gets a VPID when VPIDs exist.
- Cached translations belong to one core, and the invalidation instructions
  act only on the core that executes them. So a vCPU that enters on a
  different core than last time invalidates its VPID and the EPT context
  there first, and so does one that finds the address space's generation
  moved. This is the counterpart of taking a fresh ASID on AMD. Skipping it
  on a core change would let a vCPU come back to a core and use translations
  its guest had flushed elsewhere, which is silent memory corruption.

### 3.6 What differs above the seam

Only data, not code paths:

- CPUID policy starts from the host's CPUID and filters, so the vendor
  string and feature set follow the host without special cases.
- The MSR policy gains the Intel-only registers a Linux guest reads: feature
  control (reported locked with VT-x off), platform info, misc enable,
  microcode revision, architectural capabilities. The unhandled-exit log on
  the first Intel boot is the list.

### 3.7 Bare metal

Things nested KVM cannot show and the board will:

- Real interrupt load and SMIs during guest execution.
- Host idle behaviour when every vCPU is halted.
- The real disk and NIC drivers as backends: AHCI or USB mass storage under
  the guest disk, e1000e under the guest NIC, both far slower paths than
  QEMU's virtio.
- Real TSC behaviour across cores.
- Firmware that locks feature control or leaves odd MTRR and CR state.

Each is handled as found. The board runs the rung 1 selftest on every boot
of a `virt` build, so the cheapest failures surface first.

## 4. Failure handling

Same rules as AMD. Two additions:

- A probe failure names the missing control bit on serial and leaves the
  machine booting without virtualisation.
- An entry failure dumps the guest state area fields the entry checks cover,
  since on VT-x a rejected entry is nearly always one inconsistent field.

## 5. Testing

- **Host tests:** control computation against sample capability values;
  exit mapping as pure functions; the table suite instantiated for
  `EptFormat`; segment normalisation.
- **Boot cells:** the virtualization cells of `scripts/qemu-matrix.sh` run
  unchanged on the Intel Linux machine. A cell reports which vendor it ran
  on so an AMD pass is never mistaken for an Intel pass. The check fails
  closed: a VT-x cell whose serial log lacks the vendor line, or names AMD,
  fails.
  - Invariant: no result is recorded for VT-x unless the log shows the VT-x
    backend ran, and the platform kind (nested or bare metal) is part of the
    result.
  - Real stimulus: the virtualization cells on the Intel nested-KVM machine,
    then on the Fujitsu board through the serial harness.
  - Observable outcome: the vendor and platform line from the probe, then the
    cell's own pass or fail.
  - Negative control: the same VT-x cell started on the AMD workstation must
    fail on the vendor line, not pass on SVM; a log with the vendor line
    removed must fail.
  - Remaining prerequisite: the VT-x backend, the vendor line in the probe
    output, the vendor check in the cell, the Intel machine and the board
    harness (T2.1).
  - Status: design only, not implemented, not tested.
- **Board:** the serial harness runs the rung 5 to 7 proofs against the
  Fujitsu board; the soak follows.
- **Cross-vendor check:** the same guest image and the same syzkaller config
  are used on AMD, on Intel and on the QEMU control, so a crash signature
  can be placed as guest bug, device model bug or one backend's bug.
- **Owners:** the VT-x backend gates (probe, entry checks, EPT and VPID
  invalidation, the XCR0 and kick cells) belong to the HAL (VMX) maintainer
  role; the board runs and their harness to the bare-metal test owner role;
  the soak to the soak owner of rung 8. Baseline figures for any gate are
  measured again at the start of the task, not copied from AMD runs.

## 6. Risks and unknowns

- This is the first bare-metal contact for the whole stack. Budget for it.
- The switch-out hook changes the scheduler's hot path for flagged threads.
  It must cost nothing for every other thread.
- Performance of polling disk and NIC drivers on the board may make the soak
  impractically slow. If so, that is fixed in the drivers, not by weakening
  the soak.
- Which Intel machine serves as the nested-KVM host is still to be picked.

## 7. Left to the builder

- Field enum naming and how the VMCS accessors are generated.
- Whether vendor dispatch is an enum match or two trait objects.
- The order in which board problems are attacked.
