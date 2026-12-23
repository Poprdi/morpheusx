# Virtualization ladder: MorpheusX as a hypervisor

Roadmap for turning MorpheusX into a hypervisor. This is the map of the whole
climb, not the design of any one step: each rung below gets its own design and
plan when we reach it. Written 2026-12-13.

Items marked **(call)** are choices I made that were not discussed; they are
open to correction. Everything else was decided in conversation or follows from
the code.

## 1. Intent

The end state is unbounded recursion: MorpheusX hosting a hypervisor that hosts
a hypervisor, as deep as you like, with MorpheusX able to be any of the layers,
on AMD and on Intel hosts alike.

Goal one is a single level done properly: MorpheusX hosts an unmodified Linux
distro, booted through UEFI firmware, with disk, network and SMP working, and
stays stable while syzkaller runs inside the guest. It was picked because it is
verifiable from outside: a stock distro either boots and survives or it does
not.

Syzkaller is a soak here, not the real test of our exit handling. Most guest
syscalls never leave the guest. The direct attack on our exit surface comes
later and is ours: MorpheusX running as a guest of MorpheusX, fuzzing its own
host from inside.

## 2. Goals, non-goals, anti-goals

**Goals for goal one**

- An unmodified distro cloud image boots: stock firmware, then shim/grub, then
  the distro kernel, to a login prompt.
- Guest has a serial console, a virtio disk, a virtio NIC reachable from the
  LAN, and N virtual CPUs.
- Syzkaller runs in the guest for a long soak with no host panic and no host
  memory corruption.
- A guest that crashes, hangs, triple-faults or does something we do not
  emulate takes down only itself.
- MorpheusX boots as a plain guest of itself (not yet a hypervisor inside) and
  passes the existing boot assertions.

**Non-goals for goal one** (each is a later rung or out of scope)

- Guest display and keyboard. Goal one is headless.
- Persistent firmware variables, Secure Boot inside the guest.
- Exposing SVM/VT-x to the guest (nesting). That is goal two.
- Intel hosts. That is the last rung, after goal one is solid on AMD.
- More than one VM running at once. **(call)** Nothing may be built as a
  global singleton that would block it, but only one VM is proven.
- Memory overcommit, ballooning, snapshots, migration, device passthrough.
- Non-Linux guests other than MorpheusX itself.
- Performance work beyond "usable": no AVIC, no paravirtual clock, no
  fast-path tricks until correctness is done.
- The loader split from the secure-boot research. It is set aside; this
  ladder builds on the tree as it is.

**Anti-goals** (would make it a failure even if it boots)

- Needing a patched guest kernel, custom guest drivers or a patched firmware
  binary.
- A guest action that panics or corrupts the host.
- Guest-visible behaviour that departs from the QEMU q35 machine without a
  reason, because that throws away the oracle (section 6).
- Device model code that reaches into kernel internals instead of going
  through the seam (section 4).

## 3. Decisions

| Question | Decision | Why |
|---|---|---|
| Vendor order | AMD SVM first, Intel VT-x last | The workstation is a Ryzen 5800X with nested KVM, so QEMU gives MorpheusX SVM. QEMU cannot give it VT-x on this host. The real boards are Intel, so they wait for the last rung. |
| Guest boot path | Unmodified image through UEFI firmware | Direct kernel boot would be less work but MorpheusX itself boots through UEFI, so recursion needs this anyway. |
| Machine the guest sees | A QEMU q35 lookalike running the stock OVMF binary | See 3.1 |
| Where the device model lives | In the kernel image, in its own crate behind a seam | See 3.2 |
| First soak | Syzkaller in the guest | Verifiable, external, heavy on SMP, faults, timers and I/O. |
| Console | Headless: serial plus ssh | Syzkaller needs no screen; MorpheusX already boots headless. |

### 3.1 Approaches: which machine the guest sees

Firmware is built for one specific virtual machine, so choosing firmware
chooses everything we must emulate.

- **QEMU q35 lookalike, stock OVMF (picked).** The same `OVMF.4m.fd` the dev
  loop already uses. MorpheusX is developed and tested on exactly this machine,
  so MorpheusX-on-MorpheusX should need no guest-side porting and the existing
  `qemu-assert.sh` manifest applies to a nested boot as is. Real QEMU becomes a
  differential oracle for everything guest-visible. Cost: the largest device
  model of the options.
- **Cloud-Hypervisor-shaped minimal machine, CloudHv OVMF build.** Far fewer
  devices. Headless only, firmware not installed here, and MorpheusX has never
  booted on that shape, so recursion would need guest-side porting.
- **Own firmware or own EDK2 platform port.** Months of work that is not
  hypervisor work. Dropped.

The cost of the pick is contained by building lazily: implement what OVMF and
then Linux actually touch, found by tracing, not the whole q35 chipset.

### 3.2 Approaches: where the device model lives

- **All in ring 0, mixed into the kernel.** Fastest to write. Every emulated
  device bug is a host kernel bug and nothing is testable off-target.
- **KVM-style split, userspace device model.** Closest to the exokernel idea.
  Needs a new syscall ABI designed before anything boots, and a VMM in the
  private userland repo, so goal one could not be verified from this repo.
- **In-kernel now, behind a seam (picked).** The CPU core lives in the x86
  HAL. The device model is its own `no_std` crate that is handed an exit and a
  view of guest memory and knows nothing else. It runs under `cargo test-host`
  and can be lifted to userspace later without touching the CPU core. A cargo
  feature keeps all of it out of builds that do not want it.

## 4. Shape

Three pieces, matching the existing crate boundaries and the kernel
portability gates (no asm, no `cfg(target_arch)`, no dependency on
`morpheus-hal-x86_64` inside `morpheus-kernel`).

- **CPU core, in `morpheus-hal-x86_64`.** Enabling SVM per core, the guest
  control block, the world switch (NASM, like the rest of the HAL asm), nested
  page tables, and translation of raw vendor exits into a vendor-neutral exit
  record. A seam inside this piece is where VT-x slots in at the last rung.
  Nesting is wanted on both vendors eventually, so from rung 2 the seam and
  the nested-paging code are shaped to be shared between them, not written
  as SVM-only and ported later.
- **`Virt` sub-trait in `morpheus-hal-api`.** What the kernel sees: create and
  destroy a vCPU, run it until the next exit, read and write its register
  state, map guest memory. Plain `repr(C)` types. A HAL without virtualization
  reports unsupported.
- **Device model, new crate `morpheus-vmm` (name is a call).** Everything the
  guest can see that is not the CPU: port and MMIO buses, the instruction
  decoder for MMIO, the interrupt controllers and timers, the firmware config
  channel, PCI, the virtio devices, the ACPI tables. Its only inputs are the
  exit record, a guest-memory trait and backend traits (block, net, serial
  sink, clock). No kernel types.
- **Glue, in `morpheus-kernel`.** A VM object, one kernel thread per vCPU via
  `spawn_kernel_thread`, lifecycle and reset. The block backend comes straight
  from the in-kernel storage registry. The kernel cannot depend on
  `morpheus-nic` or `morpheus-net-stack`, so the NIC backend is handed in by
  the `bootloader` crate through registered hooks, the way `register_nic` and
  `register_net_stack` work today.

**(call)** With no userland in this repo, a VM is defined by a boot-time
config and started by the kernel itself, so every rung is provable from the
QEMU scripts. A control syscall comes when userland needs one.

**(call)** The guest disk is a whole host block device handed to the guest
raw, never the one the host booted from. Partitions and a HelixFS-backed
image file can come later.

## 5. What the repo gives us and what it lacks

Found by reading the tree on 2026-12-13.

- No virtualization code exists anywhere. This is greenfield.
- The kernel is identity-mapped, so control blocks and nested page tables are
  addressed by physical address directly. This holds only under the kernel
  page tables: a user address space overlays its own mappings on the identity
  range. Guest memory and control structures must be touched from threads on
  the kernel CR3 or under `KernelCr3Guard` (`syscall/handler/fb.rs`), never
  from an ISR or syscall that interrupted a user process. Note that
  `spawn_kernel_thread` inherits the caller's CR3.
- The buddy allocator handles blocks up to 256 GiB, so guest RAM can be large
  contiguous runs mapped with 2 MiB and 1 GiB pages.
- Kernel threads exist and NMI already runs on its own stack.
- The scheduler had defects that rung 1 must fix first. Their status as of
  2026-12-18 is in `docs/virt-rung1-enter-guest.md` section 3.0: reaping
  was moved out of the timer tick and the tick's call alignment was fixed,
  both checked at runtime; the timer still runs on the interrupted
  thread's stack, the heap lock still does not mask interrupts, and kernel
  threads still cannot be cleaned up.
- `rdmsr`/`wrmsr` exist only as private copies in `cpu/per_cpu.rs`,
  `cpu/apic.rs` and `platform.rs`. They need one shared home.
- The host saves FPU state with FXSAVE only and never sets `CR4.OSXSAVE`.
  Until that changes, AVX and XSAVE are hidden from the guest.
- The only host timer is a 100 Hz periodic LAPIC tick. Guest timers need a
  one-shot high-resolution timer.
- `morpheus-virtio` is the driver side only. The device side is new.
- The host has block drivers (virtio-blk, AHCI, USB mass storage) and NIC
  drivers (e1000e, virtio-net) to back the guest devices.
- What nested KVM on the workstation exposes to MorpheusX (leaf 0x8000000A,
  checked 2026-12-13): nested paging, next-RIP save, flush-by-ASID, clean
  bits, virtual GIF, virtual VMLOAD/VMSAVE, and 16 ASIDs. It does not expose
  decode assists or AVIC. So the control block never carries instruction
  bytes: the MMIO path must walk the guest's page tables, fetch the
  instruction and decode it itself. The virtual LAPIC is software.
- What MorpheusX itself touches as a guest, which the machine must therefore
  provide: COM1, both PICs, PIT channel 2, CMOS RTC, i8042, ports 0x92 and
  0xCF9, virtio-blk-pci, and ACPI RSDP plus MADT. GOP is optional.

## 6. How it is verified

- **QEMU as the oracle.** Two uses. First, trace what stock OVMF and Linux do
  on real q35 to learn what to build. Second, boot the same firmware and the
  same image on QEMU and on MorpheusX and compare what the guest sees: serial
  logs, `lspci`, `/proc/interrupts`, ACPI dumps, `dmesg`.
- **Host tests.** `morpheus-vmm` is tested under `cargo test-host`: decoder,
  each device, the firmware config channel, ACPI generation, virtqueues.
- **Boot cells.** `scripts/qemu-matrix.sh` gains virtualization cells with
  hard assertions on the serial log. They need KVM with nested SVM, so they
  are a local gate. QEMU's software SVM has nested paging but lacks next-RIP
  save and flush-by-ASID. **(call)** The CPU core requires next-RIP save, so
  hosted CI runs the `morpheus-vmm` host tests and not the boot cells.
- **Unhandled exits.** Anything not emulated is logged once with the guest
  instruction pointer and stops that VM. It never stops the host. This log is
  the work queue for the lazy build.
- **Risk to keep in view.** Until the last rung everything runs under nested
  KVM, never on bare metal. Bugs in KVM's own nested SVM can hide ours or look
  like ours. The Intel rung is the first required contact with real silicon.
  **(call)** A bare-metal run on a spare AMD board at rung 8 is worth doing
  if one is at hand, but it is not a gate.
- **Vendor gates.** Every SVM-only or VT-x-only path is gated per vendor,
  and a pass on one vendor is no evidence for the other. A pass under
  nested KVM is evidence about KVM's emulation, not silicon. Each rung
  records which vendor and which host (nested KVM or bare metal) its proof
  ran on.
- **Model-checking limits.** Host tests, loom or Kani runs check the code
  or model they are given: a lock protocol or an allocator in isolation,
  under the interleavings the tool explores and the assumptions it is fed.
  They say nothing about interrupt masking, the asm entry paths, real
  preemption, the compiled image or other subsystems taking the same
  locks. A model of the scheduler is not verification of the kernel; any
  claim about the kernel needs a run on a booted image.
- **Cross-cutting coverage.** Bugs between subsystems fall through
  per-subsystem tests. Example: the tick reaped processes, the reaper took
  the storage lock, and a preempted storage-lock holder then deadlocked the
  tick with interrupts off. No storage or scheduler test alone could see
  it. Owner: the scheduler owner, together with the owner of the other
  subsystem. Each lock that a preemptible holder can own gets a booted
  check that preempts a holder and then drives every interrupt-context or
  interrupts-off path that could take it; the reaper x storage lock x
  interrupt case is the first. Each rung lists the new interactions it
  creates (vCPU threads with the reaper, device callbacks with the VM
  lock, and so on) and names who covers them.
- **Owners.** Every gate (host tests, matrix suites, CI greps, image
  checks, soak) has a named owner role in the rung's plan, who keeps it
  green and decides whether it may be loosened.

## 7. The ladder

Each rung ends in something observable on the serial log.

### Rung 1: enter a guest

Detect and enable SVM on every core. Build a control block, the world switch
and the exit loop. Run a vCPU as a kernel thread that the host tick can
preempt and move between cores. Keep host and guest FPU state apart. Add the
`virt` cargo feature, the `Virt` trait and the shared MSR helpers.

Proof: a hand-written guest of a few bytes does a port write and a halt, and
both exits appear on serial with the right values. The host keeps scheduling
other work throughout.

### Rung 2: guest memory

Allocate guest RAM, build nested page tables, lay out the q35 memory map with
its holes, map read-only regions, and classify nested page faults into RAM,
ROM and device access. Start a vCPU in the architectural reset state in real
mode.

Proof: a toy guest climbs from real mode to long mode and writes and reads
back all of its RAM.

### Seam check after rung 2

**(call)** A thin VT-x spike on an Intel machine running Linux with nested
KVM, reusing the QEMU dev loop there. It covers the proofs of rungs 1 and 2
and nothing more. Its purpose is to catch a wrong `Virt` trait or exit record
while they are still cheap to change. It is a spike: the real Intel backend
is rung 9.

### Rung 3: firmware starts

Map the stock OVMF image at the top of 4 GiB with a RAM-backed variable store,
as `qemu -bios` does. Build the port and MMIO buses, the MMIO path (guest
page-table walk, instruction fetch, decoder), the CPUID and MSR policy, and
the devices firmware needs before it has interrupts: the firmware config
channel with memory map and CPU count, CMOS, the ACPI PM timer, the PCI host
bridge and config access, COM1.

The stock OVMF is a release build and writes nothing to its debug port, so
there is no firmware log to read at this stage.

Proof (strengthened 2026-12-17): with no disk attached, firmware prints
"BdsDxe: No bootable option or device was found" on serial, as it does on
QEMU. Measured on QEMU, stock OVMF gets that far without a single interrupt.
The host-side exit trace also matches the order of first device accesses in a
QEMU trace of the same firmware.

### Rung 4: interrupts and time

Software LAPIC with its timer, both PICs, the PIT, the IOAPIC. Interrupt
injection and interrupt windows. A halted vCPU sleeps its thread and wakes on
an interrupt. A host one-shot timer to drive guest timers.

Proof (changed 2026-12-17, since the old one needs no interrupts): a key
sent to the guest's serial port at the firmware's prompt opens the boot
manager menu, which it only does when the timer tick arrives. A small
interrupt test ROM gives the same results on MorpheusX and on QEMU.

### Rung 5: disk and Linux

PCI bus model with BARs, capabilities and MSI-X. Device-side virtio over PCI
and virtio-blk on a raw host device. ACPI tables good enough for Linux,
delivered the way OVMF expects.

Proof: a stock Debian cloud image boots from firmware through grub to a login
prompt on serial, with a cloud-init seed disk for credentials.

### Rung 6: network

virtio-net backed by the host NIC, sharing it with the host stack.

Proof: ssh from the workstation into the guest, and `apt-get` inside it works.

### Rung 7: SMP

N vCPUs on N host threads. AP startup as the firmware does it, IPIs, forcing a
running vCPU out to take an interrupt, ASID and TLB handling across host
cores, locking in the device model.

Proof: `nproc` reports N, and a parallel kernel build inside the guest
completes with stable clocks.

### Rung 8: hardening and soak

Guest reset, shutdown and reboot. Every unexpected guest state ends the VM and
not the host. Host NMI and machine check while in guest mode. Host XSAVE
support so the guest gets AVX. Create and destroy a VM many times without
leaking. MorpheusX boots as a plain guest.

Soak: syz-manager on the workstation drives the guest over ssh. The same image
and config run on QEMU/KVM as the control.

Proof: **(call)** 24 hours of syzkaller with no host panic, no `[MEM] CORRUPT`,
and no guest crash that the control does not also produce. Goal one is done
here.

### Rung 9: Intel backend

VT-x and EPT behind the same seam, growing out of the spike. Nothing above the
seam changes. The fast loop is QEMU on an Intel Linux host with nested KVM;
the real boards are the proof.

Prerequisite: serial capture from the Fujitsu board. That harness is still
listed as to-build in `docs/testing-infra-plan.md` (T2.1).

Proof: the proofs of rungs 1 to 8 on the Fujitsu board.

## 8. After goal one

Not designed here, listed so earlier rungs do not block them.

1. Guest display and keyboard, so graphical installers work.
2. Persistent firmware variables.
3. Nesting on both vendors: SVM exposed to guests on AMD hosts, VT-x exposed
   to guests on Intel hosts, so a guest hypervisor can run its own guests.
4. MorpheusX-on-MorpheusX with the inner one acting as a hypervisor.
5. The exit fuzzer: the inner MorpheusX attacks the outer one.
6. Depth beyond two.

## 9. Left to the per-rung designs

- The exact `Virt` trait and exit record.
- How guest FPU state is switched, and when host XSAVE lands.
- The exact device list for rungs 3 and 4, which the trace decides.
- How ACPI's DSDT is produced.
- How the guest shares the host NIC.
- The format and location of the boot-time VM config.
- Whether syzkaller runs with coverage, which needs a custom guest kernel
  package installed into the stock image.
- How a wedged guest is reset from outside during the soak.
- Which Intel machine hosts the seam check and rung 9. Several boards and
  CPUs are available; one is picked when the spike starts.
