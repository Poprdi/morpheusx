# Rung 3: firmware starts

Design for rung 3 of `docs/virt-ladder.md`. Builds on rungs 1 and 2.
Written 2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

Measurements of what the stock firmware does on QEMU are in
`docs/virt-ref-ovmf-trace.md`.

## 1. What this rung delivers

The stock OVMF binary runs on our machine from the reset vector to its last
serial line, without a single interrupt being delivered. Everything that makes a guest more
than a CPU with RAM begins here: the machine model, the buses devices hang
on, the path that turns a faulting memory access into a device read or
write, the policy for what the virtual CPU claims to be, and the first
devices.

Proof:

- the guest serial shows the same 177 bytes as on QEMU, ending in "BdsDxe: No
  bootable option or device was found." and the key prompt;
- the ordered list of first-time device touches recorded by MorpheusX equals
  the list reduced from a QEMU trace, apart from a short file of allowed
  differences with a reason for each. It covers ports, device memory pages,
  PCI configuration writes and config channel items by name;
- the guest then halts waiting for a tick that this rung does not deliver,
  and the host reports exactly that.

That the firmware gets this far without interrupts was measured, not assumed:
on QEMU with the local APIC removed, no interrupt is delivered and the serial
output is identical (2026-12-17).

Not in this rung: delivering any interrupt, timers that fire, PCI devices
beyond the two bridges, ACPI tables, any disk.

## 2. Approaches

**Decoding the instruction behind a memory fault**

- *Our own small decoder, limited to instructions that touch memory-mapped
  devices, checked against an external decoder in tests (picked).* Nested
  KVM gives no decode assists and VT-x gives none for this kind of exit, so
  software decoding is unavoidable. The set that real code uses on device
  memory is small: the move family, zero and sign extending moves, the
  string moves, and a handful of logic and compare forms. An established
  decoder crate serves as the test oracle as a dev-dependency only.
- *Ship a full decoder crate in the kernel.* Complete, and a large
  third-party parser in ring 0 fed with guest-chosen bytes. It would also
  enter the shipped dependency graph the repo guards.
- *Avoid decoding by trapping only what the hardware decodes for us.* Not
  possible: firmware reaches the LAPIC, the PCI configuration window and
  virtio devices through memory.

**What to do with an access nothing claims**

- *Strict by default: stop the VM, with an explicit table of things known
  to be absent (picked).* Guests probe for hardware that is not there, so
  some unclaimed accesses must behave as on a real machine: all ones for an
  empty port, all ones for an empty PCI slot. Those go in a table, each
  entry a conscious decision. Anything else stops the VM with the address
  and the guest instruction pointer. This keeps the lazy build honest: the
  model only ever does what someone decided it should.
- *Permissive by default: log and return a default.* Boots further sooner
  and hides mistakes for hours. Available as a switch for exploration, not
  as the default.

**Where the virtual CPU's identity is decided**

- *In `morpheus-vmm` (picked).* CPUID answers, the MSR set and the allowed
  CR4 bits are what the guest sees. They must be the same on SVM and VT-x
  and they are pure data transformations, testable on the host.
- *In the HAL.* Would be written twice and tested on target only.

**Firmware image and its variables**

- *The image mapped read-only with writes discarded; variables live in
  guest RAM (picked, from the roadmap).* This is what `qemu -bios` does.
  The firmware probes for writable flash, finds none and falls back to a
  RAM store. The probe is four single-byte writes into the ROM, which must be
  discarded without a fault. Once a disk is attached this firmware also saves
  its variables to a file `NvVars` on the guest's EFI partition, so test
  images must be throwaway copies.
- *Emulate the flash chip.* Needed for persistent variables; a later rung.

## 3. Design

### 3.1 The machine model

`morpheus-vmm` gains `Machine`, the q35 lookalike. Its interface to the
glue:

```rust
impl Machine {
    pub fn new(cfg: &VmConfig, host: &dyn HostCpu) -> Result<Self, VmError>;
    pub fn handle_exit(&mut self, cpu: &mut dyn VcpuAccess,
                       mem: &dyn GuestMem, exit: &VmExit)
                       -> Result<Action, VmError>;
}
```

- `VcpuAccess`: read and write the vCPU's registers and queue an exception.
  The glue implements it over the `Virt` handle.
- `HostCpu`: the host's CPUID, used once to build the policy.
- `Action`: continue, halted, reset requested, power-off requested.
- `VmError` always means stop this VM; it carries what was touched and
  where the guest was.

The `Virt` trait gains exception injection here (the rest of event
injection is rung 4), because policy faults need it. From here on the HAL also
gives #AC and #DB, which it intercepts since rung 2, back to the guest itself.
The caller never sees them.

### 3.2 Buses

- A port bus and a memory bus, each a sorted table of ranges mapping to a
  device and an offset. Ranges can be added and removed at run time,
  because firmware moves things: the ACPI I/O block and the PCI
  configuration window appear only when it programs their bases.
- The absent table sits behind both: ranges that answer like empty
  hardware.
- An I/O exit goes to the port bus directly. String and repeated port I/O
  is executed in bounded chunks.

### 3.3 From a memory fault to a device access

1. The HAL reports `MemFault` with the guest physical address.
2. The machine classifies the address: RAM that should have been mapped is
   a host bug; the firmware image is ROM; anything else is device space.
3. The instruction is fetched: the guest's instruction pointer is turned
   into a guest physical address by walking the guest's own page tables in
   whatever mode it is in (no paging, 32-bit, PAE, four-level long mode),
   and up to 15 bytes are read through `GuestMem`, across a page boundary
   if need be.
4. The decoder produces the length, the operation, the operand size, and
   where the other operand lives (a register or an immediate).
5. For a device: the read or write is performed on the memory bus and the
   result written to the register, with the correct extension rules. Logic
   and compare forms read, compute, write back if they store, and set the
   arithmetic flags. String forms run in bounded chunks and translate their
   second address through the same walker.
6. For ROM: a write is discarded.
7. The instruction pointer is advanced by the decoded length.

Supported from the start: the move family in both directions including
immediates and the accumulator short forms, zero and sign extending moves,
string store and string move with repeat, and the and/or/xor/add/sub/cmp/
test group against a register or an immediate, with all 32-bit and 64-bit
addressing forms and prefixes. Anything else, including vector moves and
16-bit addressing forms, stops the VM and names the bytes; that is the
queue for extending the decoder. The firmware alone needs very little of
this: plain moves between a register and memory for the local APIC and the
PCI window, and a byte move of an immediate for its ROM probe. The rest is
for Linux.

An access that straddles a page boundary into a different kind of region
stops the VM.

### 3.4 CPU policy

- **CPUID.** Start from the host's answers and filter:
  - hidden until a later rung makes them real: SVM (goal two); XSAVE and
    everything that depends on it (rung 8). That means AVX, AVX2, FMA, F16C
    and the vector AES bits by name: with XSAVE hidden and AVX left visible,
    Debian's kernel takes invalid-opcode faults in its own crypto code;
  - hidden as calls, each revisited when something needs it: MONITOR/MWAIT,
    PCID, RDTSCP and RDPID, protection keys, shadow stack, 57-bit
    addressing, performance monitoring, speculation-control MSR features;
  - set: the hypervisor-present bit, a hypervisor leaf with our own
    signature and no paravirtual interfaces, and the features our own local
    APIC provides whether or not the host CPU has them (x2APIC, TSC-deadline
    timer);
  - synthesised: APIC id and topology per vCPU;
  - passed through: an allow-list of leaves and bits, including invariant
    TSC, the brand string, the physical address width and the instruction set
    extensions below AVX. A bit not on the list reads as zero. Passing on
    whatever the host has would promise things nobody implemented: the dev
    loop already shows the TSC adjust MSR, and this CPU on bare metal adds
    instruction-based sampling, MWAITX and RDPRU.
- **MSRs.** A table from index to behaviour: stored with a writable mask,
  constant, or computed. It covers the MTRR set (stored, never applied),
  the APIC base, the TSC (as an offset), machine-check capability reporting
  zero banks, the microcode revision, and the AMD housekeeping registers
  firmware and Linux read. The firmware's own list is short: EFER, the APIC
  base and the MTRR set. An index not in the table raises a general
  protection fault in the guest, as hardware does, and is logged once so
  the table can be reviewed.
- **Control registers.** The CR4 bits a guest may set follow from the CPUID
  policy, and a refused bit raises a fault in the guest. CR4 writes exit from
  this rung on, as a new `VmExit::CrWrite` carrying the register, the value
  when the HAL can tell, and the next rip. On SVM the hardware names the
  source register only with decode assists; without them the machine fetches
  the instruction and reads the register number from its operand byte. Nested
  KVM happens to fill the field in without advertising it; that is not relied
  on.
- **Hidden means absent.** A feature removed from CPUID must also not work.
  Where the hardware can intercept the instruction or police the control
  bit, it does, and the guest gets the fault real hardware without the
  feature would give. Every SVM instruction raises an undefined-opcode
  fault. The few instructions that cannot be intercepted are listed with
  what they could reveal.

### 3.5 Devices in this rung

The set is what the firmware was seen to touch on QEMU.

- **Firmware config channel.** The selector port, the data port and the DMA
  interface; this firmware uses both, reading the first two items through the
  port and everything else by DMA. Items: signature, interface
  id, file directory, boot menu flag, CPU count, and the file `etc/e820`,
  which is its only source for the RAM size. Four keys describing a directly
  loaded kernel are read although nothing offers them and must answer zero.
  A file not in the directory simply does not exist. The ACPI files come
  with rung 5. Two things QEMU always has and we leave out, the SMBIOS files
  and `etc/system-states`, are on the list of allowed differences.
- **CMOS.** The index and data ports, the status registers and static clock
  registers; the clock becomes real in rung 4. The old memory-size bytes are
  not provided, since nobody reads them.
- **PCI configuration access.** The two-port mechanism from the start, and
  the memory-mapped window from the moment firmware enables it in the host
  bridge. Two functions exist: the host bridge, by whose device id the
  firmware recognises the machine, and the LPC bridge at 00:1f.0, whose
  power-management registers are the first thing it writes. Every
  other bus, device and function reads as absent.
- **ACPI I/O block.** Appears at whatever base firmware writes into the LPC
  bridge. In this rung it carries the PM timer, a free-running counter
  derived from the host clock, which firmware uses for every delay, and the
  control register it sets once.
- **COM1.** A complete 16550 register model. Output goes to the guest
  console sink; input and its interrupt come with rungs 4 and 5.
- **Local APIC as registers only.** Firmware configures it before it uses
  it. Reads and writes are stored; the timer does not run and nothing is
  delivered until rung 4. Firmware broadcasts start-up messages to other
  CPUs even when there is only one; they go nowhere and must read back as
  sent.
- **Small ports.** System control (A20 and fast reset), the reset control
  port, and the two PIC mask registers, which firmware writes once each.
- **Known absent.** The second to fourth serial ports, the keyboard
  controller, the CPU hot-plug block and the TPM page. Each entry states the
  value it answers, taken from what QEMU answers: all ones for ports and PCI
  slots, zero for the TPM page. The hot-plug block is the one entry that
  differs from QEMU, which has one; firmware is expected to fall back to the
  CPU count from the config channel, and the first run shows whether it does.

The PIT, the IOAPIC and the HPET are never touched by this firmware.

The reference QEMU machine runs with everything we do not build switched
off: HPET, keyboard controller, SMM, the VMware port, AHCI and SMBus, and in
this rung ACPI. Stock OVMF reaches its last line in that configuration too.
The trace is taken under QEMU's software CPU, because under KVM the local
APIC is handled in the kernel and does not show up.

### 3.6 Glue: configuration, console, trace

- **VM configuration.** There is no boot-time configuration of any kind
  today. **(call)** A small text file of `key=value` lines at
  `\morpheus\vm.cfg` on the ESP defines the VM. It and the firmware image
  it names are read before `ExitBootServices`, the way `helix.img` is
  staged now. Like it, they live in loader memory, which the allocator takes
  over when it imports the firmware's memory map. Today exactly two ranges
  are exempt from that, the kernel and the root image. The list becomes a
  small array that these files, and rung 5's seed, are added to. Forgetting
  one means the allocator writes into it. Keys
  in this rung: `ram`, `firmware`. No file means no VM. The parser lives in
  `morpheus-vmm` and is tested on the host.
- **Start.** The VM is started from the same boot stage as the rung 1
  selftest, after it. It runs on its own threads; the boot thread goes on.
- **Guest console. (call)** Guest serial output goes to the host's second
  serial port when the machine has one, so the two logs stay separate and
  QEMU can capture each to its own file. Without one, guest output is
  line-buffered and written to the host log with a fixed prefix.
- **Exit trace.** The glue counts exits by kind and records the first touch
  of each distinct port, device memory page, MSR, CPUID leaf, firmware
  config item and PCI configuration register write, in order, as `[VX]`
  lines on the host log. A script reduces a QEMU trace, made with QEMU's own
  trace events, to the same form. MSRs and CPUID leaves are logged but left
  out of the comparison: QEMU has no trace event for them, and which ones
  firmware touches depends on the CPU model. They are read by a person
  against the list in the trace document.

### 3.7 The matrix

A VM keeps running after `MORPHEUSX_BOOT_OK`, and the matrix script stops
QEMU as soon as it sees that line. Cells gain a field naming the line to
wait for, so a VM cell can wait for a `[VM]` line or a guest console line.
Since the 2026-12-18 repair pass `MORPHEUSX_BOOT_OK` means core readiness
only, and `qemu-assert.sh` already takes a repeatable `--require TEXT` that
must appear in a complete line. `qemu-e2e.sh` can wait for another token
with `--token`; `qemu-matrix.sh` still stops at `MORPHEUSX_BOOT_OK`, so the
per-cell field is still to be built there.

## 4. Failure handling

- Unclaimed access outside the absent table: stop the VM, print kind,
  address or port, size, direction, and the guest instruction pointer.
- Undecodable instruction: stop the VM, print the fetched bytes.
- A fault while walking the guest's page tables for a fetch: the guest's
  own page fault is not reinjected in this rung; the VM stops. Firmware
  does not trigger this; a later rung handles it properly.
- Firmware config DMA with an address outside RAM: the operation's error
  bit is set, as the interface defines.
- Reset requested: in this rung the VM stops with a line saying so. Real
  reset is rung 8.

## 5. Testing

- **Decoder against the oracle:** random byte strings and a curated corpus;
  length, operation and operands must agree with the reference decoder
  wherever ours claims to support the instruction, and ours must refuse
  cleanly everywhere else.
- **Decoder semantics:** hand-written cases for extension rules, flag
  results and string direction.
- **Page walker:** each paging mode over synthetic tables, including large
  pages and not-present entries.
- **Policy:** CPUID filtering over recorded host CPUID dumps from an AMD
  and an Intel machine; MSR table behaviour.
- **Devices:** each model over its register interface; the firmware config
  channel against the layout QEMU documents.
- **Boot cell:** the trace comparison above, for one RAM size on each side
  of the layout's split.

## 6. Risks and unknowns

- The firmware's MSR and CPUID use is known only from QEMU's software CPU. A
  real CPU model may send it down other paths, and Linux's list is not known
  at all. Both come from running and reading the fault log. Expect several
  rounds.
- Trace equality assumes firmware behaves deterministically before
  interrupts. If it reads a time source and branches on it, the comparison
  is made on the set of touches instead of the sequence.
- The decoder is the most attack-exposed code so far: it parses bytes the
  guest chose. It is written with no unchecked indexing and no panics from
  day one, which rung 8 then enforces crate-wide.
- A machine without a second serial port mixes two logs on one line. The
  prefix keeps them separable but the oracle comparisons then need a
  filter.

## 7. Left to the builder

- Decoder table layout and the device dispatch mechanism.
- The exact contents of the absent table.
- The reduction script and the exact `[VX]` line format.
- Config parser details.
