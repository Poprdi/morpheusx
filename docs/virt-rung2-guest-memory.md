# Rung 2: guest memory

Design for rung 2 of `docs/virt-ladder.md`. Builds on
`docs/virt-rung1-enter-guest.md`. Written 2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

## 1. What this rung delivers

A guest gets its own physical address space: RAM it can use, read-only
regions it cannot write, and holes that trap. A vCPU can be started in the
state a real CPU has after reset, in real mode, with nothing mapped except
what we chose. This is the last rung that runs toy guests; after it the
guest is real firmware.

It also creates the `morpheus-vmm` crate, with its first two inhabitants: the
machine memory layout and the guest-memory interface.

Proof on the serial log:

- a toy firmware starts at the reset vector in real mode, climbs to long
  mode, writes an address-derived pattern over every byte of its RAM and
  reads it back, including RAM above 4 GiB in one test configuration;
- a deliberate read from a hole and a deliberate write to the read-only
  region each stop the guest with an exit naming the right guest address;
- creating and destroying the VM many times leaves host free memory where it
  started;
- the rung 1 proofs still pass.

Not in this rung: decoding the faulting instruction, any device, CPUID and
MSR policy beyond what the toy needs, interrupt injection.

## 2. Approaches

**Second-stage page tables**

- *A new small table module, generic over the entry format (picked).* AMD's
  nested tables use the ordinary x86-64 entry format; Intel's EPT uses a
  different one. One walker and mapper parameterised by a format type serves
  both, and nesting is wanted on both vendors. It takes its table pages from
  an allocator trait, so the whole thing is tested on the host with a fake
  arena.
- *Reuse `PageTableManager`.* It would work for AMD only, carries kernel
  policy (the registry, the kernel half, MMIO helpers), and could never
  serve EPT. Dropped.

**Backing guest RAM**

- *Allocate all of it up front, in large naturally aligned blocks (picked).*
  The buddy returns blocks aligned to their own size, so a 1 GiB block maps
  with one 1 GiB entry and a 2 MiB block with one 2 MiB entry. Simple, fast,
  no host fault path. Costs: the guest's full RAM is committed at creation
  and must be zeroed.
- *Fault RAM in on demand.* Needs a fault path, a reverse map and reclaim
  policy. That is overcommit, which the roadmap rules out for goal one.

**Who decides the memory map**

- *`morpheus-vmm` computes it, the kernel carries it out (picked).* The
  layout is part of what the guest sees and must match QEMU q35, so it
  belongs with the machine model and is a pure function tested on the host.
  The kernel only allocates and maps what the layout lists.
- *Kernel glue hardcodes it.* Puts PC knowledge in the arch-neutral kernel.

## 3. Design

### 3.1 Second-stage tables

New module `virt/stage2.rs` in the HAL.

- `Stage2<F>` where `F` supplies: how to encode a leaf for a given host
  address, permission and level; how to encode a pointer to a lower table;
  how to decode an entry. `NptFormat` lands now. `EptFormat` lands with the
  seam check.
- For AMD: pointers to lower tables carry present, writable and user. Leaves
  carry present and user, writable only when the permission says so, and
  no-execute when not executable. User is always set because the hardware
  treats every guest access as a user access to the nested tables.
- Operations: map a range, unmap a range, change permissions on a range,
  translate one address, destroy. Mapping picks 1 GiB, 2 MiB or 4 KiB leaves
  by the alignment of guest address, host address and length, and by what the
  CPU supports. Changing part of a large leaf splits it.
- Table pages come from a small allocator trait. On the target it is the
  buddy with the existing page-table tag; in host tests it is an arena.
- Invalidation: every unmap or permission change bumps a generation number
  on the address space. A vCPU compares it at entry and takes a fresh ASID
  when it moved, which flushes its translations. Mapping something that was
  absent needs no flush. With one vCPU this is complete; rung 7 adds forcing
  other running vCPUs out.

### 3.2 Additions to the `Virt` trait

```rust
fn space_create(&self) -> Result<GuestSpace, VirtError>;
fn space_destroy(&self, s: GuestSpace);
fn space_map(&self, s: GuestSpace, gpa: u64, hpa: u64, len: u64,
             perm: GuestPerm) -> Result<(), VirtError>;
fn space_unmap(&self, s: GuestSpace, gpa: u64, len: u64) -> Result<(), VirtError>;
fn space_protect(&self, s: GuestSpace, gpa: u64, len: u64,
                 perm: GuestPerm) -> Result<(), VirtError>;
fn vcpu_create(&self, s: GuestSpace) -> Result<VcpuHandle, VirtError>;
fn vcpu_reset(&self, v: VcpuHandle, kind: ResetKind);
```

- `GuestPerm`: read, write, execute bits.
- `ResetKind`: power-on, and INIT (used from rung 7). Like every call on a
  vCPU, `vcpu_reset` comes from the owning thread. Power-on also resets the
  FPU registers, which are live on that thread; INIT leaves them alone, as
  hardware does.
- New exit `VmExit::MemFault { gpa, write, exec, present }`: a guest access
  the second-stage tables refused. The HAL does not interpret it.
- `selftest_guest` from rung 1 stays for the rung 1 toys.
- Nested paging becomes a requirement: `vcpu_create` fails without it.

### 3.3 CPU state changes in the HAL

- **Reset state.** `vcpu_reset(PowerOn)` writes the architectural values: CS
  selector 0xF000 with base 0xFFFF_0000, rip 0xFFF0, the other segments with
  base 0 and limit 0xFFFF, CR0 with only CD, NW and ET set, rflags 2, EFER 0,
  DR6 and DR7 at their reset values, rdx holding the CPU signature. With
  nested paging SVM runs real mode natively, so no emulation is involved.
- **CR0 is not intercepted. (call)** The guest's value is the hardware value,
  including the cache-disable bits. The guest runs uncached from reset until
  firmware clears them, a few dozen instructions, and again for the moment it
  takes to reprogram MTRRs, exactly as on hardware. The host's CR0 comes back
  on every exit. Shadowing the bits would need the operand of each CR0 write,
  and SVM reports that only with decode assists, which nested KVM does not
  advertise.
- **WBINVD and INVD** are intercepted and skipped. They would otherwise flush
  the host's caches at the guest's command.
- **EFER.** The hardware value always has SVME set; the guest never sees
  that bit.
- **MSRs that are only VMCB fields never surface as exits.** FS and GS base,
  KernelGsBase, the SYSCALL and SYSENTER MSRs are passed through by clearing
  their permission-map bits. Everything else exits to the caller as in rung 1,
  EFER and PAT included: which of their bits a guest may set follows from what
  CPUID tells it, and that is decided above the HAL. The caller writes the
  accepted value back through `vcpu_set_regs`.
- **Control registers written through the trait flush.** On hardware, writing
  CR4 or EFER bits that affect paging drops the guest's cached translations.
  `vcpu_set_regs` does the same by taking a fresh ASID when such a bit
  changes. Nested KVM hides a missing flush here, so this is a host test and
  not something the boot cells would notice.
- **Intercepts narrow.** The guest now handles its own exceptions, with three
  exceptions that stay intercepted: machine check, alignment check (#AC) and
  debug (#DB). A guest can make the last two fault while being delivered,
  over and over, without ever reaching an instruction boundary; a host
  interrupt then never ends the guest and the core is lost (CVE-2015-5307,
  CVE-2015-8104). In this rung they end the VM; from rung 3 they are injected
  back into the guest, and the exit in between is what breaks the loop.
- **CR3 and CR4 are not intercepted** in this rung; the only guest is our own
  toy. Refusing CR4 bits the guest was not offered needs the operand of the
  write, so it arrives with the instruction decoder in rung 3.
- **Debug registers.** DR6 and DR7 travel in the VMCB, DR0 to DR3 do not.
  Access to them is intercepted until the guest first writes one; from then
  on the HAL loads them before entry and saves them after exit for that
  vCPU.
- **Guest PAT** starts at the reset default.

### 3.4 `morpheus-vmm`: layout and guest memory

The crate is added to the workspace and to the `test-host` alias. It is
`no_std` outside tests, depends on `morpheus-hal-api` for the exit and
register types and on nothing in the kernel or the HAL implementation.

- `layout::q35(ram_bytes, rom_bytes)` returns the list of regions, each with
  a guest address, a length and a kind: RAM, ROM, or reserved hole. It
  follows QEMU q35:
  - RAM starts at 0. If total RAM is at least 0xB000_0000 the low part ends
    at 2 GiB and the rest starts at 4 GiB; otherwise all of it is low.
  - The range 0xA_0000 to 0xB_FFFF is a hole, as on a PC. The rest of the
    first megabyte is plain RAM: firmware never reads the old BIOS area
    there and never touches the registers that would remap it.
  - The firmware image sits read-only directly below 4 GiB.
  - Everything between the end of low RAM and the firmware is hole: that is
    where the PCI window, the IOAPIC, the HPET and the LAPIC will appear.
- `GuestMem` trait: read bytes at a guest address, write bytes at a guest
  address, both fallible, plus typed helpers on top. It never hands out a
  reference into guest RAM, because the guest can write concurrently.
- `classify(gpa)`: RAM, ROM or device, used to interpret a `MemFault`.

The split matches what QEMU 11.1.3 reports to firmware at 2, 2.5, 3 and 6 GiB
(measured 2026-12-17).

### 3.5 Kernel glue: the VM object

In `morpheus-kernel/src/vm/`.

- `Vm::new(ram_bytes, rom_image)`: asks the layout for regions; for each RAM
  region allocates host memory and maps it; maps the ROM image read and
  execute only; creates the address space and one vCPU.
- Allocation: walk the region from its start, each time taking the largest
  power-of-two block that fits the remaining length and the alignment of the
  current guest address, capped at 1 GiB. If the buddy cannot supply it,
  halve, down to 2 MiB. **(call)** Below 2 MiB creation fails: a guest is
  not built from crumbs.
- A new memory tag `AllocatedGuest` in `MemoryType` (HAL API and buddy) so
  guest RAM is visible in the memory map and the footprint line.
- Every block is zeroed before the guest can see it.
- `Vm` records its blocks as `(gpa, hpa, len)` and implements `GuestMem` over
  that list with bounds-checked copies through the identity map. All of it
  runs on vCPU or worker threads, which are on the kernel CR3.
- `Vm::destroy`: destroys vCPUs, then the address space, then returns every
  block to the buddy.

### 3.6 Toy firmware

A flat binary of a few hundred bytes mapped as the top page below 4 GiB.
It lives in `morpheus-vmm` as test payload: committed bytes with the NASM
source beside them and a host test that reassembles and compares when NASM
is present.

Before start the glue writes the region list into a fixed page of guest RAM.
The toy then: enters protected mode, builds identity page tables in guest
RAM, enters long mode, walks every RAM region writing and verifying a
pattern derived from the address, reports each region on a port, performs
the two deliberate bad accesses when asked to by a flag in the region page,
and halts.

## 4. Failure handling

- Host out of memory during `Vm::new`: everything allocated so far is
  returned and creation fails with an error; nothing is left mapped.
- `MemFault` in this rung is always terminal: the glue logs guest address,
  access type, classification and rip, and destroys the VM.
- `EntryFailed`, or an intercepted #AC, #DB or machine check: terminal for
  the VM, logged with the register state.

## 5. Testing

- **Host tests, HAL:** the table module over an arena: mapping at each page
  size, alignment choices, splits, unmap and protect, translation, destroy
  returning every page, and the same suite instantiated for a second dummy
  format to keep the format seam honest. Reset state against a table of
  expected values.
- **Host tests, `morpheus-vmm`:** layout for a spread of RAM sizes including
  both sides of the split threshold; no overlaps; classification; `GuestMem`
  over a fake.
- **Boot cells:** the rung 1 virtualization cell gains the memory selftest
  with a small guest. A second cell gives the host enough RAM for a guest
  above 4 GiB so the high region is exercised.
- **Leak check:** the selftest creates and destroys the VM in a loop and
  compares host free memory before and after.

## 6. Risks and unknowns

- Real mode under nested paging is native on SVM. On VT-x it needs the
  unrestricted-guest feature; the seam check is where that is first met.
- Zeroing several gigabytes at creation is slow under nested virtualization.
  If it is too slow for the test loop, zeroing moves to a worker with the
  guest start delayed until it finishes. It is never skipped.
- Fragmentation: a host that has run for a while may be unable to supply
  1 GiB blocks. The halving fallback handles it; the failure floor of 2 MiB
  is the call to revisit if it bites.

## 7. Seam check: VT-x spike

Done after this rung, on an Intel machine running Linux with nested KVM,
using the same QEMU loop. It is a spike: minimal, not kept as is.

- Implements just enough VT-x behind the `Virt` trait to pass the rung 1 and
  rung 2 proofs: enabling, one control structure, the entry and exit path,
  `EptFormat` for the table module, real mode via unrestricted guest, and
  translation of exits into the same `VmExit`.
- Output is a short list of everything in the trait, the register struct or
  the exit record that was awkward for VT-x, and the changes made to fix
  them. Those changes land in the AMD code too.
- It is not a gate for rungs 3 and 4, but nothing from rung 3 on may add to
  the seam without asking how VT-x would provide it. **(call)** It must be
  done before rung 5 starts. By then the trait is complete in shape, and
  every later rung makes a seam mistake more expensive.

## 8. Left to the builder

- The format trait's exact shape and whether the walker is recursive.
- How the toy firmware is structured and assembled.
- Loop counts and guest sizes in the selftest.
- Where the region page for the toy sits.
