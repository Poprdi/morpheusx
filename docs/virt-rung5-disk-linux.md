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
  completion can be taken for the new request's. The 2026-12-18 repair pass
  did not change this: on a timeout the device may still own the DMA buffer,
  and there is no abort or reset path.
- The virtio-blk driver's flush did nothing and reported success when this
  was written. Fixed in the 2026-12-18 repair pass and runtime-verified: it
  submits `VIRTIO_BLK_T_FLUSH`, waits for that completion with a TSC timeout,
  maps a device status other than OK to an I/O error (fsync returns -EIO),
  and returns `Unsupported` when the device did not offer
  `VIRTIO_BLK_F_FLUSH`. The same pass fixed units: virtio capacity and the
  request sector field are always 512-byte units and the driver now converts;
  AHCI transfer lengths follow the logical sector size. AHCI with 4 KiB
  logical sectors could not be exercised on QEMU and is unverified. The early
  boot clock (TSC rate 0, so every timeout was 0) and modern virtio
  capability discovery were fixed in the same pass. `sync(2)` still ignores
  per-mount errors.
- `STORAGE_LOCK` does not mask interrupts, and its holders run with
  interrupts on and can be preempted. When this was written the process
  reaper took it from the tick while holding the process table lock. Since
  the 2026-12-18 repair pass (runtime-verified) the tick no longer reaps:
  reaping runs only in process context, and storage reclaim uses a try-lock
  on `STORAGE_LOCK` outside the process table lock. A thread that spins on
  the lock with interrupts off can still wait for a preempted holder, so
  nothing on a VM path takes it.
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
   complete into its buffer. That buffer is quarantined: never reused or
   freed until the host device has been reset. Not built yet. virtio-blk got
   a real flush in the 2026-12-18 repair pass (section 2), so a host `fsync`
   on it now means something; that is the host prerequisite for the guest
   flush contract in 4.4.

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
  guest RAM, or has a readable descriptor after a writable one. The ring
  addresses the driver programs are checked the same way when the queue is
  enabled. "Guest RAM" means the RAM regions of the rung 2 layout, checked
  with overflow-checked arithmetic; the precise rule is the buffer contract
  in 4.4.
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
  allow. Only the queue code creates one, from a range the buffer contract
  below has accepted, and it may be used only while the worker holds the
  device's DMA ownership token (see the worker below).
- Two backends in the kernel glue:
  - `HostDisk`: owns the claimed device outright. Only its worker thread
    touches it, so it needs no lock, and above all not `STORAGE_LOCK`. That
    lock's holders run with interrupts on and can be preempted, and a thread
    spinning on it with interrupts off waits for them. When this was written
    the tick also reaped and took it; that path is gone since the
    2026-12-18 repair pass, the rest of the reason stands.
  - `RamDisk`: a read-only image in pages from the page allocator, used
    for the seed.
- Data is copied once, between guest RAM and the disk's own bounce buffer.
  The bounce buffer stays on purpose: if a request times out, late DMA lands
  there and not in guest RAM. A buffer that crosses the end of a guest RAM
  block is split. Linux sends requests of up to 1280 KiB, twenty host
  transfers; the worker stays preemptible between and during them.
- Requests whose length is not a multiple of the device's sector size, or
  that run past the end, complete with an I/O error; the exact rule is the
  sector contract below.

**Guest contracts (correction, review 2026-12-18).** Three contracts the
device keeps towards the guest. The host side they rest on is the repair pass
of section 2: sector units, a real virtio-blk flush with error propagation,
and the fixed boot clock behind every timeout, all runtime-verified on the
host's own fsync path. Per-disk DMA memory, the out-of-service rule of 4.1
item 6 and more than one AHCI port are not built.

- **Sectors.** The `sector` field of a request is always in 512-byte units,
  whatever block size the device offers; the config capacity is likewise
  backend bytes divided by 512. The byte offset is `sector * 512`, computed
  with checked arithmetic. Offset and length must both be multiples of the
  backend's logical sector size, and offset plus length must not exceed the
  capacity; otherwise the request completes with `VIRTIO_BLK_S_IOERR` and
  nothing is transferred. The backend LBA is the offset divided by the
  backend's sector size. A device with 4096-byte backend sectors offers
  `blk_size` 4096 and still counts `sector` in 512s.
  - Invariant: no request reaches the backend at an LBA or length other than
    the one its 512-byte offset and length name.
  - Real stimulus: the Debian guest on a host virtio-blk disk with 512-byte
    and, in a second cell, 4096-byte logical sectors; `dd` in the guest of
    the last sector and of one sector past the end.
  - Observable outcome: the guest's disk size in 512-byte units equals
    backend bytes / 512; its logical block size equals the backend's; the
    write-and-checksum test passes; the read past the end fails with an I/O
    error; host counters of rejected requests by reason.
  - Negative control: a debug build that passes `sector` to the backend as a
    backend LBA (the bug the host driver had) must fail the 4096-byte cell
    with a checksum or size mismatch; a host test with an unaligned offset
    must see `VIRTIO_BLK_S_IOERR`.
  - Remaining prerequisite: the device-side virtio and the worker; for an
    AHCI backend, a 4 KiB logical-sector AHCI disk to test on, which QEMU
    does not provide.
  - Status: design only, not implemented, not tested.
- **Guest buffers.** Every descriptor is validated before any byte moves:
  its whole range lies in the RAM regions of the rung 2 layout, checked with
  overflow-checked arithmetic. A range that spans two RAM regions is allowed
  only where they are contiguous in guest-physical space. Any byte in a hole
  (including 0xA_0000 to 0xB_FFFF below 2 MiB), in the firmware ROM, in the
  PCI window, the LAPIC or IOAPIC pages, or beyond RAM rejects the chain;
  the host block that may sit behind a hole does not count. The header is 16
  device-readable bytes, data descriptors are readable for a write and
  writable for a read, the status byte is the last descriptor and writable.
  A rejected chain marks the device as needing reset (section 5).
  - Invariant: the device never reads or writes guest-physical memory that
    is not RAM, and never writes a device-readable buffer.
  - Real stimulus: host tests with chains at every region edge; on the
    target, a small guest test program (the inner MorpheusX or a test ROM)
    that submits descriptors pointing at 0xA_0000, the LAPIC page, the PCI
    window, past the end of RAM, and across the end of low RAM.
  - Observable outcome: one `[VM]` line per rejected chain naming the
    descriptor address and the reason; the device reports needing reset; the
    host keeps running; per-reason counters.
  - Negative control: a debug build with the check skipped. The host pages
    behind the hole were zeroed at creation (rung 2); after the hostile run
    the glue checks they are still zero and reports, and the cell must fail.
  - Remaining prerequisite: rung 2 layout and `GuestMem`, the device-side
    queue, the hostile guest test program.
  - Status: design only, not implemented, not tested.
- **Flush.** A guest `VIRTIO_BLK_T_FLUSH` completes with `VIRTIO_BLK_S_OK`
  only after the backend's durability barrier was issued after every write
  the device had completed when the flush was taken, and that barrier
  returned success. The worker handles requests in order, so this holds by
  doing the backend flush when the flush request is reached. A barrier that
  fails or times out completes the flush with `VIRTIO_BLK_S_IOERR`; a write
  that fails does the same. No error is turned into success anywhere on the
  path. **(call)** `VIRTIO_BLK_F_FLUSH` is offered for every writable
  backend, and a writable backend without a durability barrier is refused at
  claim: a host virtio-blk disk that did not offer `VIRTIO_BLK_F_FLUSH`
  returns `Unsupported`, and the device must not pretend. The read-only
  `RamDisk` completes a flush with OK, since it holds no writes.
  - Invariant: guest flushes completed OK never exceed host barriers that
    succeeded, and every write completed before such a flush is durable when
    the guest sees it.
  - Real stimulus: the Debian guest writes a file and calls `fsync` on the
    guest disk, then QEMU is killed (a power cut for the host); a second run
    with an injected host flush error (for example QEMU's `blkdebug` on the
    flush path of the host disk).
  - Observable outcome: after the power cut, the image on the workstation
    holds the data whose `fsync` returned 0; in the injected run the guest's
    `fsync` returns an I/O error; host counters of guest flushes, host
    barriers issued and host barriers that succeeded, printed on request.
  - Negative control: a debug build that completes the guest flush before
    (or without) the backend flush must fail the power-cut check or the
    counter comparison; a run where the guest sees success after an injected
    flush error is a failure.
  - Remaining prerequisite: the host flush (done, section 2), the claim, the
    worker and the device side, and the out-of-service rule for timeouts.
  - Status: design only, not implemented, not tested.

**The worker.** One kernel thread per device. It sleeps until a
notification, drains the available ring, completes each request, and
raises the interrupt once per batch. It blocks with the helper of rung 4, so
a notification that races its going to sleep is not lost.

**Reset and drain (correction, review 2026-12-18).** The earlier rule, "a
device reset waits for the worker to be idle", is wrong when the wait happens
in the exit handler: the reset arrives as a guest write under the VM lock
(the one device-model lock of rung 7 section 2, present from this rung on
because the worker and the vCPU share device state), and the worker needs
that lock to complete. Instead:

- A guest write of 0 to the device status, or a VM reset or stop, bumps the
  device's generation and marks it resetting, under the VM lock, and returns.
  Nothing waits while holding the VM lock or any lock the worker needs.
- Every request the worker pops carries the generation it was popped in.
  The worker touches guest memory for the device (copying data in or out,
  writing the used ring, raising the interrupt) only while it holds the
  device's DMA ownership token: a holder count plus the generation it was
  taken at, taken only if that generation is current and the device is not
  resetting. Reset revokes the token by bumping the generation; the drain
  then waits for the holder count to reach zero, outside every lock.
- A host completion whose generation is not current is stale. It is dropped:
  no copy into guest RAM, no used-ring entry, no interrupt; it is counted.
  Host DMA never targets guest RAM, only the bounce buffer, which a timed-out
  request leaves quarantined (4.1 item 6).
- The worker itself finishes the reset once it holds no token: it clears the
  queue state under the VM lock and only then lets the status read 0. The
  specification has the driver wait for status 0 before it starts again, so
  no vCPU blocks. VM stop waits for the worker thread to exit, on the
  stopping thread and outside the VM lock, before guest RAM is freed.
- Invariant: after the status reads 0, no pre-reset completion writes guest
  memory, the used ring or raises an interrupt; no thread waits for the
  worker while holding the VM lock; guest RAM is not freed while a token is
  held.
- Real stimulus: the Debian guest unbinds and rebinds its virtio-blk driver
  in a loop while a write load runs, with the host disk throttled in QEMU so
  requests are in flight at each reset; and rung 8's destroy-while-busy loop.
- Observable outcome: counters of resets, stale completions dropped and the
  longest drain; the write-and-checksum test after the loop; no stall.
- Negative control: a debug build without the generation check must show a
  used-ring write after a reset, caught by a host-side check that counts
  used-ring writes per generation; a debug build that drains under the VM
  lock must hang the loop, caught by the cell's timeout and the lost wake-up
  detector.
- Remaining prerequisite: worker threads, which need kernel-thread spawn and
  reap (`spawn_kernel_thread` exists but is unused, and reaping is process
  context only since the repair pass); the VM lock; the host timeout path.
- Status: design only, not implemented, not tested.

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
- **Guest contracts:** the cells named in 4.4: 512-byte and 4096-byte
  backends, hostile buffers, the flush power cut and injected flush error,
  and reset during I/O, each with its negative control.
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
