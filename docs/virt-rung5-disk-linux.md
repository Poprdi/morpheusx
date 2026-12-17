# Rung 5: disk and Linux

Design for rung 5 of `docs/virt-ladder.md`. Builds on rungs 1 to 4.
Written 2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

Measurements of what Debian needs on QEMU are in `docs/virt-ref-debian-q35.md`.

## 1. What this rung delivers

An unmodified Debian cloud image boots on our machine: firmware finds the
disk, loads shim and grub from it, grub loads the kernel, the kernel finds
its root filesystem, and userspace comes up to a login prompt on the
guest's serial console. To get there the machine gains a real PCI bus, the
device side of virtio, a block device backed by a host disk, and ACPI
tables.

Proof, with one vCPU:

- the image reaches `login:` on the guest console and a login typed on that
  console succeeds;
- cloud-init finds its seed and applies it (host name and password come
  from the seed);
- the guest's `dmesg` has no "unchecked MSR access error", no ACPI error
  and no PCI resource complaint that the QEMU control run lacks;
- a file written in the guest and synced reads back with the same checksum
  after the page cache is dropped, and after the VM stops the image passes
  `fsck` on the workstation;
- `lspci`, `/proc/interrupts` and the detected clock source match the QEMU
  control run apart from documented differences.

Not in this rung: network (rung 6), more than one vCPU (rung 7), acting on
reboot and power-off (rung 8; here they stop the VM with a line saying so).

## 2. What the host has today

Read from the tree on 2026-12-13. Each of these shapes the design.

- The kernel reaches a disk through `RawBlockDevice`: synchronous, busy
  polling, at most 64 KiB per transfer through one bounce buffer, five
  second timeout, and only valid while `STORAGE_LOCK` is held.
- Disks are found by an opaque id only. An entry records its kind, sector
  size and sector count; no name, PCI address or serial.
- Every virtio-blk device the host probes is given the same virtqueue
  memory, so a second virtio disk breaks the first. A guest disk next to a
  host data disk is exactly two. AHCI controllers share one command list in
  the same way.
- A request that times out stays live in the device and still points at the
  shared bounce buffer, while the next request starts again at id 1. A late
  completion can be taken for the new request's.
- The virtio-blk driver's flush does nothing and reports success.
- `STORAGE_LOCK` does not mask interrupts. It is safe today because syscalls
  run with interrupts off. The process reaper takes it while holding the
  process table lock, from the tick too.
- If the ESP carries a `helix.img` with `/bin/init`, physical disks are not
  probed at all.
- Nothing stops raw access to a device whose volume the host has mounted,
  and nothing records which disk the host booted from.
- The global heap cannot hold large allocations; anything big comes from
  the page allocator.

## 3. Approaches

**Where disk requests are served**

- *A worker thread per virtio-blk device (picked).* A guest notification
  only wakes the worker. The worker takes requests off the queue, does the
  host I/O, and raises the guest interrupt. The vCPU is back in the guest
  at once, so it can take timer interrupts while its I/O is in flight, and
  with several vCPUs one slow request does not stall the others.
- *In the vCPU's exit handler.* Least code. The host I/O path busy-polls
  for up to five seconds under a global lock; a vCPU stuck there misses its
  timer ticks, and Linux reports stalls.
- *Make the host block layer asynchronous first.* The right long-term
  shape, and a rewrite of the host storage path that goal one does not
  need.

**How interrupts reach the guest from a PCI device**

- *Both MSI-X and the legacy pin (picked).* Linux uses MSI-X when a device
  has it, so that is the path under load. The pin costs little once the
  IOAPIC exists and is what a guest without MSI support falls back to.
- *Pin only.* Less device code; every interrupt then goes through the
  IOAPIC and is shared between devices on the same pin, which is slower
  and not what the QEMU control does.

**How ACPI tables are produced**

- *A static DSDT written by hand and compiled offline, plus small tables
  built at VM creation for everything that varies (picked).* The
  description of the machine that never changes (host bridge, interrupt
  routing, serial port, clock, the S5 package) is AML that someone can
  read as source. What depends on the VM is plain fixed-layout tables
  (MADT, MCFG, FADT) and one tiny table of named integers that the DSDT
  reads for the PCI windows. No AML compiler or builder runs in the
  kernel.
- *An AML builder in `morpheus-vmm`.* Flexible, and several hundred lines
  of generator that must itself be tested against a reference. Worth it
  only once the device set varies per VM in ways tables cannot express.
- *Ship the tables dumped from QEMU.* They describe QEMU's machine, with
  devices and hot-plug methods we do not have.

**Where the cloud-init seed comes from**

- *A small image file on the ESP, presented as a read-only disk backed by
  RAM (picked).* It is a few hundred kilobytes, changes per test, and is
  read before `ExitBootServices` like the firmware image.
- *Another host disk.* Works, and needs a third disk on every host for a
  file that fits in a page or two.

## 4. Design

### 4.1 Host groundwork

Landed first, each with the existing matrix as its gate.

1. **Own DMA memory per disk.** Each probed device gets its own rings or
   command list and its own bounce buffer from the DMA allocator.
2. **Disks are always probed.** The early return for a staged root image
   goes; the staged image still wins as root.
3. **Knowing the boot disk.** Before `ExitBootServices` the bootloader saves
   the identity of the disk it was loaded from, taken from its own device
   path. The disk a staged root came from is recorded as well. Without this
   the disk holding the bootloader would look like any other: the kernel
   never mounts it, and probe order puts it first in the test setup.
4. **Claiming a disk.** A VM takes a whole disk out of the registry for as
   long as it lives. **(call)** Whole disks only: sharing one disk between
   host and guest needs a locking scheme goal one can do without. A claim is
   refused for the boot disk, for the source of the staged root, for a disk
   with a mounted volume, and for one already claimed.
5. **Finding the disk.** The VM config names the guest disk by GPT disk
   GUID, or by kind and position in probe order as a fallback for
   unpartitioned media. **(call)** The GUID is the default because probe
   order changes when a board gains a disk. If two disks carry the same GUID,
   as two copies of one image do, the claim is refused.
6. **Timeouts and flush.** After a timed-out request the disk is taken out of
   service and every later request on it fails, since the old one may still
   complete into its buffer. virtio-blk gets a real flush, so a guest `fsync`
   means something.

### 4.2 PCI bus

The two fixed functions of rung 3 become a general bus 0.

- Each function owns a 256-byte configuration space with the standard
  header, a capability list, and the BAR sizing protocol.
- Programming a BAR and setting the memory-enable bit adds its range to
  the memory bus; clearing either removes it.
- **(call)** Our devices use 32-bit memory BARs only. Where firmware puts
  64-bit BARs depends on the CPU it sees: at 56 TiB with this workstation's
  address width, at 768 GiB with a narrower one, elsewhere again with an
  Intel vendor string. The 32-bit window depends only on the memory layout.
  It runs from 2 GiB, or the end of low RAM if that is higher, to
  0xDFFF_FFFF, and QEMU's tables name a second piece from 0xF000_0000 to
  0xFEBF_FFFF.
- Both ways into configuration space stay in use: firmware switches to the
  memory window early, while grub and Linux go through the two ports, grub
  with some forty thousand reads.
- Legacy pin routing mirrors q35: a function's pin maps to one of eight
  lines by slot and pin, and those lines are wired to IOAPIC inputs 16 to
  23. The DSDT's routing table states the same mapping.
- MSI-X: a capability, a vector table and pending bits in a BAR, per-vector
  and whole-function masking. An unmasked vector's message is decoded into
  destination and vector and handed to the local APIC logic of rung 4.
- Slots are fixed: 1 for the disk, 2 for the seed, 3 for the NIC. That is
  where QEMU puts them in the same order, and it gives them IOAPIC inputs 21,
  22 and 23 there.

### 4.3 Virtio, device side

The existing `morpheus-virtio` crate is driver-side throughout and has no
ring structures in Rust, so the device side is written fresh in
`morpheus-vmm` and shares nothing with it but the specification.

- **Queue.** Split virtqueue only. Reads the available ring, walks
  descriptor chains, writes the used ring, all through `GuestMem`. A chain
  is rejected if it is longer than the queue size, loops, points outside
  guest RAM, or has a readable descriptor after a writable one.
- **Transport.** Modern virtio over PCI: the common, notification,
  interrupt-status and device-specific regions in one BAR, the access window
  through configuration space that the specification requires, feature
  negotiation in two 32-bit halves, device status with reset, per-queue
  enable.
- **(call)** Offered transport features: version 1 only. No indirect
  descriptors, no event index, no packed ring. Each is an optimisation
  with its own failure modes; they come later, one at a time, with tests.
- **Interrupts.** Through MSI-X when the driver set vectors, otherwise the
  interrupt-status register and the pin.
- **Limits set by the inner MorpheusX.** Its drivers need a queue of at
  least 32 entries, the capability regions within the first 16 KiB of the
  BAR, and tolerate a device that never interrupts. The transport meets
  all three so rung 8 needs no changes here.

### 4.4 virtio-blk

- Features: block size, flush, maximum segments, and read-only for a
  read-only backend. One queue of 256 entries.
- Requests: read, write, flush, get-id. Anything else completes with the
  unsupported status.
- The backend is a trait in `morpheus-vmm`:

  ```rust
  pub trait BlockBackend {
      fn sectors(&self) -> u64;
      fn sector_size(&self) -> u32;
      fn read_only(&self) -> bool;
      fn read(&mut self, lba: u64, dst: GuestBuf) -> Result<(), BlockErr>;
      fn write(&mut self, lba: u64, src: GuestBuf) -> Result<(), BlockErr>;
      fn flush(&mut self) -> Result<(), BlockErr>;
  }
  ```

  `GuestBuf` is a raw pointer and length into guest RAM. It is not a slice:
  the guest can write that memory at any moment, which Rust references do not
  allow.
- Two backends in the kernel glue:
  - `HostDisk`: owns the claimed device outright. Only its worker thread
    touches it, so it needs no lock, and above all not `STORAGE_LOCK`. A
    preemptible thread holding that lock would deadlock the host: its own
    core's tick could wait for the process table while the reaper, holding
    the table, waits for storage.
  - `RamDisk`: a read-only image in pages from the page allocator, used
    for the seed.
- Data is copied once, between guest RAM and the disk's own bounce buffer.
  The bounce buffer stays on purpose: if a request times out, late DMA lands
  there and not in guest RAM. A buffer that crosses the end of a guest RAM
  block is split. Linux sends requests of up to 1280 KiB, twenty host
  transfers; the worker stays preemptible between and during them.
- Requests whose length is not a multiple of the device's sector size, or
  that run past the end, complete with an I/O error.

**The worker.** One kernel thread per device. It sleeps until a
notification, drains the available ring, completes each request, and
raises the interrupt once per batch. It blocks with the helper of rung 4, so
a notification that races its going to sleep is not lost. A device reset waits for the worker to be idle.

### 4.5 ACPI

Tables reach the firmware through the firmware config channel as a blob
plus loader commands, the mechanism QEMU uses; the firmware installs them
and Linux reads them.

- **Static, compiled offline:** the DSDT. Host bridge with its resources
  (bus range, I/O ranges, memory windows), the routing table for all 32 slots, COM1, the RTC, and the S5
  package. The source and the compiled bytes are both committed; a host
  test recompiles and compares when the compiler is installed. A resource
  template holds only constants, so the bridge's resources are a method that
  copies the template and patches the window fields from the named integers,
  which the DSDT declares as external.
- **Built at VM creation:** RSDP, RSDT, FADT, MADT (one local APIC entry
  per vCPU, the IOAPIC, the interrupt source overrides), MCFG, WAET, FACS,
  and the named integers as a small SSDT listed in the RSDT. All fixed
  layouts plus checksums. Apart from the SSDT this is the set QEMU ships for
  a machine like ours.
- **(call)** No system management mode. The FADT's SMI command port is
  zero, which the specification defines as "always in ACPI mode". QEMU does
  the same with SMM switched off. The stock firmware never touches the SMI
  ports.
- **(call)** The routing table covers IOAPIC mode only. A guest that runs
  its PCI interrupts through the PIC is not supported.
- The FADT declares no keyboard controller and no VGA, so Linux does not
  probe for either.

### 4.6 What Linux needs that firmware did not

- **CPU policy.** Linux touches far more MSRs than firmware. The policy
  table grows until the guest's log is free of unchecked-access warnings.
  Hardware random number instructions pass through so the guest's entropy
  pool fills without a paravirtual device.
- **Timers.** Linux calibrates the TSC against the PIT, falls back to the
  ACPI timer when that fails, and then watches the TSC against another clock.
  All of our clocks derive from the one host clock of rung 4, so they agree
  by construction. Rung 4 section 6 has the one known risk, slow exits.
- **What it does not need,** measured on QEMU: HPET, keyboard controller,
  SMM, AHCI, SMBus, paravirtual clocks. With all of them off the image boots
  to login in about ten seconds.

### 4.7 Configuration and the dev loop

- New keys in `vm.cfg`: `disk` (a selector from 4.1), `seed` (an ESP
  path).
- In the dev loop the Debian image is converted to raw and attached to
  QEMU as a second, modern-only virtio-blk disk; MorpheusX hands it to the
  guest. Each run starts from a fresh copy.
- The seed image is built on the workstation from three text files and
  copied to the ESP directory. The third describes a dummy network interface
  with a fixed address. Without a NIC and without it, Debian waits two
  minutes for a network before it offers a login.
- The guest gets at least 512 MiB. The image fails to unpack below roughly
  200 MiB.
- The QEMU control is the same image on
  `-machine q35,hpet=off,i8042=off,smm=off,vmport=off,sata=off,smbus=off`
  with `-cpu host,kvm=off,+invtsc` and the XSAVE and AVX families removed,
  which is as close to our machine as QEMU gets.

## 5. Failure handling

- A hostile or broken descriptor chain marks the device as needing reset
  and stops queue processing. The guest sees a dead disk; the host is
  unaffected.
- A host I/O error completes the request with the error status and is
  counted. A timeout does the same and takes the disk out of service, logged
  once; the guest then sees a failing disk.
- A claim that fails (device missing, mounted, already claimed) fails VM
  creation with a line naming the selector.
- A BAR programmed over RAM or over another device is not mapped, and the
  conflict is logged.
- The firmware rejecting our tables shows up as Linux booting without
  ACPI; the proof checks for it.

## 6. Testing

- **Host tests, queue:** chains built in fake guest memory: valid,
  too long, looping, out of range, wrong direction order; used-ring
  wrap-around.
- **Host tests, transport:** the full driver initialisation sequence as
  Linux, the firmware and MorpheusX each perform it, including the feature
  halves and a reset in the middle.
- **Host tests, block:** every request type against a RAM backend,
  boundary sectors, read-only refusal, unaligned lengths.
- **Host tests, PCI:** BAR sizing, enable and disable, MSI-X masking and
  pending bits, pin routing against a table derived from QEMU.
- **Host tests, ACPI:** every generated table's checksum and length; the
  loader command stream replayed by a small interpreter that then walks
  from the RSDP to each table.
- **Oracle:** in the guest on QEMU and on MorpheusX, the ACPI tables are
  dumped and decompiled and compared table by table; `lspci -vv`,
  `/proc/interrupts`, `/proc/iomem` and the clock source likewise.
- **kvm-unit-tests. (call)** From this rung on the guest can start EFI
  programs from a disk, and KVM's own test suite builds as such. Its
  interrupt controller, timer, event injection and MSR tests run on the
  control first to see which apply, and those then run on MorpheusX. It is
  the cheapest independent check of rungs 3, 4 and 7 there is.
- **Regression:** two virtio-blk disks on the host, both usable, as a new
  matrix cell; the staged-root boot still chooses the staged root.
- **Claim refusals,** tested before anything writes: the boot disk by GUID
  and by position, a staged root's source, a mounted disk, a duplicate GUID.
- **Boot cell:** Debian to `login:`, a scripted login on the guest
  console, the write-and-checksum test, then `fsck` of the image.
- **By hand:** one boot with MSI disabled on the guest kernel command
  line, entered at the grub prompt, to exercise the pin path.

## 7. Risks and unknowns

- The host disk path is synchronous, bounced and limited to 64 KiB per
  transfer. The guest will boot slowly. If it is slow enough to trip guest
  timeouts, larger transfers in the host driver come before anything else.
- ACPI is where small mistakes cost days: Linux falls back silently or
  routes an interrupt to the wrong input. The decompiled comparison with
  QEMU's tables is the main defence.
- Firmware decides where BARs go. If its rule changes between firmware
  versions, the windows in our tables must follow; the test that replays a
  recorded firmware trace against the windows catches a mismatch.
- The first Linux boot will hit MSRs, CPUID leaves and ports nobody
  predicted. That is the lazy build working as intended, and it takes
  rounds.
- Writes go to a real disk. A bug in the selector could hand the guest the
  wrong one; the claim rules exist for that and are tested first.

## 8. Left to the builder

- BAR layout within the constraints of 4.3.
- Slot numbers.
- Worker batching and the exact wake protocol.
- The DSDT source text. The compiler, `iasl`, is not installed on the
  workstation yet.
- Seed image format, whichever of the two cloud-init accepts is simpler to
  build.
