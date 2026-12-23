# MorpheusX Secure Boot Chain: Target Architecture

Companion to `secure-boot-ladder.md` (the territory map and the 12 design laws
referenced as L1-L12 below). This doc maps the chain onto MorpheusX
specifically: the loader/kernel split, the boot protocol, the key hierarchy,
HelixFS integrity, the update path, and a phased roadmap from today's single
UEFI binary to a firmware-direct anchored chain.

Status: research/target-architecture. Nothing here is implemented. Ground
truth of the current code verified 2026-08-16; section 1 was partly re-checked
on 2026-12-18 (marked). Any number in this doc (image size, test counts,
matrix results) is a snapshot and must be re-measured at the start of each
task that relies on it.

Correction (review 2026-12-18): the host fixes made in the 2026-12-18 repair
pass (timer entry stack alignment, tick no longer reaps, process-context
reaper, BootContext moved off the firmware stack in stage B4, VirtIO/AHCI
geometry and VirtIO flush, xHCI 64-bit BAR) do not implement or test any part
of this chain. They touch no signature, measurement, slot, key or HelixFS
authentication code; none exists. They are prerequisites at most (a correct
stack switch and a real flush are needed by sections 3 and 7). Every contract
added below carries "Status: design only, not implemented, not tested." Each
such contract states (a) invariant, (b) real stimulus, (c) observable
outcome, (d) negative control, (e) remaining prerequisite.

---

## 1. Where the codebase stands (ground truth)

- **One artifact.** `morpheus-bootloader` is the only bin target; the kernel is
  a library statically linked into it. `boot.rs::run()` drives everything:
  pre-EBS stages A1-A7, EBS takeover B1-B6, hardware bring-up C
  (`platform_init_selfcontained`), kernel `late_init`, storage/initfs D-stages,
  then becomes the input loop. There is no "load a kernel" step because there
  is no separate kernel image.
- **Proto-handoff-ABI already exists.** `SelfContainedConfig`
  (`morpheus-hal-x86_64/src/platform.rs:78`) carries memory map ptr/size/
  descriptor info, image base/pages, stack base/pages, staged helix image
  base/pages, ACPI RSDP. `InitParams` (`morpheus-kernel/src/init.rs:9`)
  carries timer ISR, root FS size, stack top. Plus ~10 fn-pointer hooks
  installed by the bootloader. These structs are the seam the split will
  formalize.
- **`persistent/` is dead weight right now.** The PE unrelocate machinery
  (reverse relocations, RVA-to-file-layout, embedded `.reloc` from the 2-pass
  build) has no live caller; the installer it served no longer exists in the
  tree; `capture/` and `storage/` are `unimplemented!()`. Only
  `sys_pe_info` uses the crate, read-only. The 2-pass build exists solely to
  feed this dead path.
- **Zero cryptography in the repo** (re-checked 2026-12-18: no hash or
  signature crate in `Cargo.lock`). CRC32C/CRC64/FNV only. The one checksum
  field in the update path (`PersistenceConfig::expected_checksum`) is a
  declared-but-unimplemented future feature.
- **HelixFS is a gift for this effort**: log-structured, dual superblock
  chosen by highest valid `committed_lsn`, monotonic LSNs, checkpointed B-tree
  index, CRC32C-validated log records. The structure an authenticated FS wants
  is already half-built (L12).
- Image: 713 KiB UEFI PE as of 2026-08-16 (re-measure; not re-checked).
  ESP: `EFI/BOOT/BOOTX64.EFI` + `\morpheus\helix.img`.
- **Nothing authenticates what runs as init** (re-checked 2026-12-18 against
  `bootloader/src/storage.rs` and `bootloader/src/boot.rs`). Stage A6 loads
  `\morpheus\helix.img` from the ESP best-effort, unverified.
  `init_persistent_storage` Direct-mounts that staged image at `/` and keeps
  it only if `/bin/init` exists; otherwise it unmounts it, logs "pre-EBS
  staged root unusable; falling back to device probe" (827), probes block
  devices and staged-mounts the first Helix volume that has `/bin/init`; if
  none, it mounts a fresh empty RAM root ("no data disk; mounted fresh RAM
  root", 836). `load_init_elf` then reads `/bin/init` from whatever root is
  mounted and `stage_e2_enter_userspace` spawns it (on the fresh RAM root the
  read fails and the boot ends in `boot_panic("/bin/init not found")`). There
  is no hash or signature check anywhere on that path. Any disk that wins the probe
  supplies PID 1. Section 7a defines the verified-mode replacement.
- **Handoff memory today** (re-checked 2026-12-18): the buddy import excludes
  two fixed windows - the PE image and the staged helix image - and a
  per-page hole list (live page-table pages, GDT, IDT, boot stack). The
  UEFI memory map buffer is a `.bss` static, so it is covered by the image
  window. The hole list is a fixed-size array and the GDT/IDT/stack loops in
  `platform_init_selfcontained` stop adding pages when it is full, without
  an error. The stage-B4 bug fixed on 2026-12-18 (BootContext left on the
  firmware stack, read after that stack was reclaimed; storage saw
  tsc_freq = 0) is the same class of defect section 3 must rule out: live
  handoff memory not owned by anyone.

## 2. Target shape: three artifacts, two verifiers

```
  [anchor: rung 0 today -> rung 1/2 x86 -> rung 5 ARM]
        |
        v
  morph-loader (small, "finished" software)          <- the u-boot-role piece
        | verifies + measures
        v
  kernel capsule  (manifest-signed container)         <- kernel + HAL + drivers
        | verifies + measures
        v
  system state    (initfs capsule + HelixFS auth root)
```

**morph-loader** — the specialized loader you asked for. Owns: minimal UEFI
env (later: minimal firmware-direct env), slot selection, capsule
verification, measurement, handoff, recovery. Explicitly does NOT own: USB,
networking, storage drivers beyond read-only capsule loading, TUI beyond a
recovery/warning screen. Target: small enough to declare finished (L4) —
tens of KB, not 713.

**kernel capsule** — everything else that currently lives in the bootloader
binary moves across the handoff: HAL init phases, xHCI, block, net, kernel
proper. One signed artifact, A/B slotted.

**system state** — the initfs (hash pinned by the capsule manifest) and
HelixFS (authenticated separately because it is writable; section 6).

The current `boot.rs` stage sequence survives almost intact — the split moves
the *border*. Stages A1-A7 + B1-B6 (UEFI negotiation, EBS, takeover) stay in
the loader; C/D/E stages (platform init, late_init, storage, userspace) move
into the capsule's entry path. The fn-pointer hooks the bootloader currently
installs into the kernel become internal to the capsule — the loader's
interface shrinks to one struct and one jump.

## 3. The boot protocol (handoff ABI)

Design host-agnostic so the same capsule boots from the UEFI-hosted loader now
and a firmware-direct loader later (this is what makes firmware-direct
reachable incrementally rather than a rewrite).

**`BootInfo` v1** — evolved `SelfContainedConfig`, frozen and versioned like
the syscall ABI was:

```
magic, abi_version, total_size            // rigid framing, length-checked (L2)
memory_map: ptr/len/desc_size/desc_ver    // UEFI-shaped now; firmware-direct
                                          //   loader synthesizes same format
framebuffer: base/size/w/h/stride/format  // from stage A2
acpi_rsdp_phys                            // 0 = none; ARM later: dtb_phys
loader_image: base/pages                  // loader's own footprint (reclaimable
                                          //   only per the ownership rules below)
capsule_image: base/pages                 // where the capsule was loaded
entry_stack: base/pages
staged_images[]: (kind, base, pages)      // helix.img, initfs, ...
boot_slot: A/B + trial flag + slot_state_phys
measurements: log ptr/len                 // hash chain of what was verified
identity: loader_version, chain_state     // verified/dev-mode/recovery (L10)
reserved[]: (base, pages, owner, kind)    // EVERY live range at entry, incl.
                                          //   BootInfo itself, the memory map
                                          //   buffer, the measurement log, the
                                          //   slot-state copy, the page tables
                                          //   in CR3 and the GDT
```

Rules: pure data, no fn pointers crossing the boundary (today's hooks are an
artifact of single-binary linking; the capsule wires its own internals), no
callbacks back into the loader after handoff, capsule entry is a single
entry point with the ABI fixed below (not a bare `extern "C"`, which means
Win64 on the UEFI target and SysV on others). The kernel capsule re-derives
everything else itself - exactly what `platform_init_selfcontained` already
does from `SelfContainedConfig`.

Correction (review 2026-12-18): the v1 sketch listed the loader image and
stack but not the capsule image, BootInfo, the map buffer, the measurement
log or the page tables, and left the entry register/stack state open. Both
gaps are closed here.

**Memory ownership at entry.** Every physical page is in exactly one class:

1. *Handoff-live*: everything in `reserved[]` plus `capsule_image`,
   `entry_stack`, `staged_images[]`. Owned by the capsule. Must be reserved
   before the capsule's first allocator creates any free list.
2. *Loader-reclaimable*: `loader_image` and loader data not in class 1. The
   capsule may free these only after it has copied out what it needs and
   runs on its own GDT, IDT and page tables.
3. *Firmware-retained*: RuntimeServices*, ACPI NVS, MMIO, reserved. Never
   freed. ACPI reclaim only after ACPI tables are parsed.
4. *Free*: Conventional memory, and BootServices* after the capsule's own
   GDT/IDT/page tables are live (today's phase 10.5 reclaim), minus class 1.

**Loader allocator.** Pre-EBS the loader allocates class-1 memory only with
`AllocatePages` using an OS-defined memory type (0x80000000 and up, one
value for "MorpheusX handoff"), so the final memory map itself marks those
pages. No allocation after the final `GetMemoryMap`. BootInfo `reserved[]`
must equal the set of pages of that type plus the page tables and GDT the
loader built.

**Capsule allocator.** The first allocator (today: the buddy import) takes
the memory map and `reserved[]` and builds free lists from class 4 only. It
validates before freeing anything: each range page-aligned, inside a RAM
descriptor, no two reserved ranges overlapping, every range of the handoff
memory type listed, count within capacity. Any violation is a hard stop in
verified mode. No silent truncation (today's fixed-size hole list stops
adding pages when full; that is not acceptable for `reserved[]`).

**Entry ABI (x86_64).** `extern "sysv64" fn(boot_info_phys: u64) -> !`.

- RDI = physical address of BootInfo. All other GPRs zero (no loader
  pointers leak by accident).
- RSP points into `entry_stack`, RSP = 8 (mod 16) at the first instruction,
  as after a `call` from a 16-aligned stack. [RSP] = 0 (no return address;
  the capsule never returns).
- RFLAGS: IF = 0, DF = 0, TF = 0, AC = 0. Interrupts stay off until the
  capsule has loaded its own IDT.
- Long mode, CR0.PG/PE/WP = 1, EFER.NXE = 1 when supported. CR3 = loader-
  built identity map covering all RAM in the map and every class-1 range;
  the tables themselves are in `reserved[]`.
- GDT: loader-built, in `reserved[]`, flat 64-bit code + data. IDT: none
  valid; an exception before the capsule loads its IDT is fatal by design.
- FPU/SSE: x87 after FNINIT, MXCSR = 0x1F80, CR4.OSFXSR/OSXMMEXCPT = 1.
  XCR0 and AVX state are unspecified; the capsule sets them.
- APs not started (still waiting for INIT-SIPI). PIC masked, LAPIC timer
  masked. ExitBootServices done; no firmware boot services remain.

Status: design only, not implemented, not tested.
(a) Invariant: from the first allocator init until an explicit release, no
page of class 1 is on a free list, and the first capsule instruction runs
with exactly the register, stack and flag state above.
(b) Real stimulus: QEMU q35 + OVMF boot of the split loader and capsule with
a staged helix.img and a non-empty measurement log; after import, the
capsule allocates every free page and fills it with a pattern, then
re-hashes BootInfo, the map, the log and each staged image. Repeat on the
Fujitsu board.
(c) Observable outcome: serial lines from the capsule entry check, e.g.
`HANDOFF rsp_mod16=8 if=0 df=0 gprs_zero=1` and `HANDOFF reserved=<pages>
rehash=ok`; qemu-assert `--require` on both lines, exit code 0.
(d) Negative control: (1) a loader build that omits one range (e.g. the
measurement log) from `reserved[]` must produce `rehash=FAIL` or a hard
stop at validation; (2) a loader build that enters with RSP = 0 (mod 16)
must produce `rsp_mod16=0` and a failing assert; (3) two overlapping
reserved ranges must be rejected. If these runs pass, the check is blind.
(e) Remaining prerequisite: phase 1 split (section 10) - separate loader
and capsule, BootInfo v1, an import that takes a range list, the entry
check stub.

## 4. The capsule format

Per L1/L2/L3 — the anti-FIT. Rigid, flat, verify-before-parse:

```
[header]    magic, format_version=1, manifest_len, manifest_sig_len   (fixed)
[manifest]  release_version (monotone u64)         // rollback (L6)
            expires (unix ts)                      // freeze defense
            capsule kind + target arch
            entry offset, load hints
            payload table: n x (kind, offset, len, sha256)
                           // kernel image, initfs, config, ...
            key_version                            // which release key
[signature] ed25519 over header||manifest          // one sig pins all (L1)
[payloads]  the bytes, hashed per table entry
```

Loader verify path: read fixed header (bounds-check three integers) -> read
manifest+sig as one blob -> verify signature against release key -> only then
parse manifest fields -> hash each payload against its table entry as it is
loaded. No DTB, no TLV nesting, no legacy format, no unsigned-boot flag
compiled into release loaders (L3). Recompute everything from the manifest;
nothing self-describing is trusted before the signature check.

Signing tool: host-side (extend `helix_host_tool` or a new `morph-sign`),
takes payloads + version + keys, emits capsule. The QEMU matrix gets a
signed-capsule fixture and negative fixtures (bad sig, bad hash, stale
version, expired manifest, truncated header — each must fail loudly).

## 5. Keys (L5)

```
root key (Ed25519 + LMS hedge)     offline, air-gapped, signs keyblocks only
  -> keyblock: {release pubkey, key_version, usage flags, root sig(s)}
       usage: normal | recovery | dev          // no cross-mode replay
  -> release key (Ed25519, YubiKey-resident)   signs capsule manifests
```

- Loader embeds: root pubkey hash + minimum key_version. Each slot carries
  its own keyblock (inside the capsule file or as a per-slot
  `keyblock_a.mkb` / `keyblock_b.mkb`); there is no single shared keyblock
  file. Loader verifies the slot's keyblock against root, then that slot's
  manifest against its release key. Rotating the release key = one new
  keyblock signed offline, written only into the inactive slot together
  with the capsule it signs; the previous slot keeps its old keyblock and
  stays verifiable (section 7). No loader reflash (vboot's central trick).
- Root cert carries Ed25519 AND LMS signatures (verify both) — the PQ hedge
  confined to the one unrotatable object; LMS state file lives with the
  offline root.
- Recovery key: separate, usage-flagged `recovery`, verifies recovery capsules
  only, exempt from rollback (L8).
- Dev mode: loader build (or physical-presence toggle once there is persistent
  loader config) that accepts self-signed keyblocks, wipes sealed secrets on
  transition, and paints a persistent warning + sets `chain_state = dev` in
  BootInfo so the kernel and attestation know (L10).

## 6. HelixFS: from integrity to authenticity (L12)

Static vs mutable split (the AVB lesson): the *base* system (kernel capsule,
initfs) is offline-signed and read-only. HelixFS is writable, so it gets the
authenticated-root treatment instead:

1. **Merkle over the existing structure.** Extend log records / B-tree nodes
   with SHA-256 child hashes rides the existing CoW write path (the pointers
   are already being rewritten; hashing what is written is incremental cost).
   CRC32C stays for corruption; SHA-256 carries tamper detection.
2. **Authenticated commits, not just the checkpoint root.** Correction
   (review 2026-12-18): the earlier text put the MAC on the checkpoint
   superblock only (merkle root, committed_lsn, uuid). Recovery also replays
   the log records written after the last checkpoint, and those records are
   published state (an fsync returned for them). A MAC over the superblock
   alone lets an attacker add, change or drop replay-suffix records with
   valid CRC32C. Rule: every published commit is authenticated.
   - Each log commit record carries `tag = MAC(k, uuid || lsn || epoch ||
     prev_tag || H(records of this commit))`. The chain starts at the
     checkpoint's tag.
   - The checkpoint MAC covers every superblock field recovery reads (merkle
     root, committed_lsn, epoch, log start/end, checkpoint location,
     geometry, uuid), not a chosen subset.
   - Recovery replays the longest prefix whose tags verify. A torn last
     record (bad CRC, never acknowledged) ends the replay normally. A record
     with a valid CRC and a bad tag is tampering: in verified mode the mount
     fails; it is not silently truncated.
   - Merkle hashes keep covering the index; the tag chain covers the log.
3. **Freshness under power loss.** Authentic is not fresh: an attacker can
   restore an older, fully authentic image or cut the log suffix. The old
   text ("refuse committed_lsn below last-seen") left the write order of the
   last-seen value undefined; written early it bricks the FS after a power
   cut, written late it opens a rollback window. Defined scheme, with a
   monotonic counter C (TPM NV counter, or the software tier in section 7):
   - The FS carries an `epoch` inside every tag. To advance freshness the
     kernel (1) writes and flushes a commit with epoch = C + 1, then
     (2) increments C and confirms it is durable. Never the other order.
   - Mount: epoch == C accept; epoch == C + 1 accept and increment C (power
     cut between steps 1 and 2); epoch < C reject (rollback); epoch > C + 1
     reject.
   - Residual, stated: within one epoch the device cannot tell commits
     apart, so a rollback to an earlier authentic commit of the current
     epoch is undetected. The epoch is advanced at checkpoints and on
     explicit fsync of files marked freshness-critical; the window is
     bounded by that policy, and TPM NV write endurance bounds how often.
   - Flush errors must be checked per file (fsync), not via sync(2), which
     today still ignores per-mount errors. The VirtIO FLUSH path was fixed
     and runtime-verified on 2026-12-18; other backends' flush must be
     verified before this scheme relies on them.
4. **Key custody ladder**: phase 1, key derived from a loader-held secret
   passed via BootInfo (software-only, rung 0 honest); phase 2, sealed in TPM
   against PCR policy (x86) - the policy must survive an expected PCR change
   from a capsule update (section 7); phase 3, fused/derived per-device key
   (ARM).
   Trust statement, honestly: "this FS state was produced by this device's
   kernel since last authorized reset" — not offline-signed, and that is the
   correct claim for mutable state.
5. Verified reads: mount-time root check + per-node hash check as B-tree/log
   blocks load (lazy, dm-verity style). Full-data verification is a later
   knob; metadata authenticity closes the realistic attacks first
   (superblock/index forgery, log grafting, snapshot rollback).

Status: design only, not implemented, not tested.
(a) Invariant: a verified-mode mount makes visible only state in which every
replayed log record is covered by a verified tag chain anchored at an
authenticated superblock, and whose epoch is C or C + 1.
(b) Real stimulus: QEMU with a VirtIO disk: write and fsync files, cut power
(kill QEMU) at each point between log flush, superblock flush and counter
increment; then, on the host, tamper with the image: change one byte of a
record after the last checkpoint and recompute its CRC32C; drop the log
suffix; restore a full copy of the image from an earlier epoch.
(c) Observable outcome: one mount verdict line per boot, e.g. `helix auth:
ok lsn=<n> epoch=<e>` or `helix auth: REJECT <reason>`; qemu-assert
`--require` on the expected line; after a power cut between steps 1 and 2,
the next boot shows the counter catch-up.
(d) Negative control: the suffix-record tamper must be rejected (a
superblock-only MAC would accept it - this is what proves the suffix is
covered); the earlier-epoch image must be rejected; the same tampered images
must mount on a build with the auth check disabled, proving the fixture
really tampers.
(e) Remaining prerequisite: SHA-256 and a MAC in the kernel, key custody
phase 1, counter storage (section 7), the HelixFS on-disk format change, a
power-cut harness for the disk image.

This also finally gives the pre-EBS staged helix.img a real answer: today it
is trusted bytes from an unverified ESP file; under the chain it is either
pinned by the capsule manifest (if shipped as base state) or verified by its
authenticated root at mount.

## 7. Slots, rollback, recovery (L6/L7/L8)

**ESP layout** (UEFI-hosted phase):

```
EFI/BOOT/BOOTX64.EFI          morph-loader (the only PE the firmware sees)
morpheus/capsule_a.mcap       capsule + its own keyblock (or keyblock_a.mkb)
morpheus/capsule_b.mcap       capsule + its own keyblock (or keyblock_b.mkb)
morpheus/slots.mst            slot state: 2 copies x {seq, active, trial,
                              try_count, committed[A,B], crc}
                              -- rigid, rewrite-atomic (L7)
morpheus/recovery.mcap        recovery capsule (optional, USB-preferred)
```

Correction (review 2026-12-18): the earlier layout had one shared
`keyblock.mkb`, so a release-key rotation replaced the only keyblock and the
previous slot stopped verifying; "write the inactive slot" could overwrite
the last known-good capsule while the running slot was still on trial; the
try_count decrement had no durability rule; and the counters were ratcheted
to the new version, which also makes the previous slot unbootable. Rules:

- **Retain a verifiable previous slot.** At every instant, including every
  power-cut point during an update, at least one slot holds a committed
  capsule that verifies under the currently stored trust state (root hash,
  min key_version, min release_version) with its own keyblock, and whose
  sealed secrets unseal under its own PCR values.
- **Never overwrite the last known-good.** An update writes only a slot
  whose capsule is not the last committed one. If the running slot is still
  on trial, the other slot is the last known-good: no update is accepted
  until the trial is confirmed or rolled back.
- **Durable retries.** Loader picks the active slot; if it is on trial it
  decrements try_count, writes the older of the two slots.mst copies with
  seq + 1, flushes, and only then verifies and boots. A power cut after the
  write costs one try (fail-safe); a cut before it boots nothing. No path
  boots a trial slot without a durable decrement first. On verify fail or
  exhausted tries: the sibling (committed) slot; both dead: recovery path
  (L8) - verified against the recovery key from the loader image, able to
  reflash capsules and re-init slot state.
- **Trial confirmation.** Kernel exposes a "mark boot good" syscall/step,
  callable only by the kernel booted from the trial slot named in BootInfo,
  after init reports userspace up. It sets `committed` for that slot, clears
  `trial`, writes slots.mst (same two-copy rule) and checks the fsync result
  of that file. A failed write leaves the slot on trial. RAUC semantics.
- **Rollback counters**: minimum release_version (+ min key_version +
  HelixFS epoch, section 6). Storage, honestly tiered: TPM 2.0 NV
  counter when present (the Fujitsu board should have one - verify);
  else a loader-managed ESP record, documented as software-only downgrade
  protection (attacker with disk write access can reset it - that gap is
  closed by rung 1/2/5 anchoring, not by pretending). Ratchet only after
  the confirmation write is durable (L6), and only up to the lower of the
  two retained committed slots' versions, so the previous slot stays
  bootable. The floor reaches the new version only when the previous slot
  is replaced by a newer committed capsule. Exception: an explicit
  root-signed revocation of a compromised key may make the old slot
  unverifiable; it is applied only after the new slot is committed, it is
  logged, and recovery is the fallback. Recovery boots skip the ratchet
  check but may not ratchet down.
- **Key rotation.** A new keyblock (key_version + 1) is written only into
  the inactive slot with the capsule it signs. min key_version follows the
  same rule as the release floor. The old slot's keyblock is untouched.
- **PCR changes.** A capsule update changes the measured values, so a secret
  sealed to raw PCR values of the old capsule will not unseal under the new
  one. Either seal with TPM2_PolicyAuthorize to a policy signed by the
  release key (a new capsule ships a signed policy for its own PCR values),
  or, before flipping slots, seal a second blob to the predicted PCRs of the
  new slot. Both blobs are kept until the new slot is committed and the old
  slot is replaced; the old blob is never deleted while the old slot can
  still boot.
- **Measurements regardless of anchor**: loader hashes keyblock + manifest +
  payloads into a measurement log handed via BootInfo; where a TPM exists,
  also extended into PCRs, enabling sealed secrets + a Heads-style canary
  later (L9).

Status: design only, not implemented, not tested.
(a) Invariant: the "retain a verifiable previous slot" rule above holds at
every power-cut point and after any number of failed trial boots, except
after an explicit revocation.
(b) Real stimulus: QEMU + OVMF with an ESP disk. Committed slot A; update
slot B with a new keyblock (key_version + 1) and a new release_version; cut
power at each write (capsule, keyblock, each slots.mst copy, decrement,
confirmation, counter ratchet); boot a slot-B capsule that panics before
mark-boot-good until tries are exhausted; with swtpm, seal a secret on A
and unseal it on A and on B. Repeat the non-TPM part on the Fujitsu board.
(c) Observable outcome: one loader line per boot, e.g. `SLOT sel=B trial=1
try=<n> floor=<v> verify=ok`, a kernel line after mark-boot-good, an
`UNSEAL ok|fail slot=<x>` line; after exhausted tries the next boot shows
`sel=A verify=ok`.
(d) Negative control: a loader variant with one shared keyblock file, or one
that ratchets the floor to B's version at confirmation, must end with slot A
failing verification when B is later broken - the test must fail on that
variant. A variant that boots before the decrement is durable must show an
extra try after a power cut. A seal to raw PCRs without the second blob must
show `UNSEAL fail slot=B`.
(e) Remaining prerequisite: implementation phases 1-3 (section 10), a
checked ESP write + flush path in the loader, a power-cut harness for the
ESP image; swtpm and a TPM driver for the PCR part.

## 7a. Verified mode: authenticated init, no fallback

Correction (review 2026-12-18). Section 1 describes today's path: staged
root, then device probe, then fresh RAM root, and `/bin/init` read from
whichever root won, with no check. L3 forbids fallback formats; the same
holds for fallback *sources*. In verified mode (`chain_state = verified`):

- PID 1 bytes must match a hash pinned by the signed manifest (initfs
  payload or an init hash entry), or come from an authenticated root
  (section 6) whose identity (uuid + key) is pinned by the manifest. The
  hash is checked on the bytes actually passed to the ELF loader, after
  the read, not on a file name.
- If the pinned root is missing, unauthenticated, or lacks `/bin/init`, or
  the hash differs: print one failure line and halt. No device probe for
  another root, no fresh RAM root, no second candidate.
- The probe/fresh-root fallbacks may exist only in dev mode
  (`chain_state = dev`, L10), visibly flagged, and must be compiled out of
  release loaders/capsules (L3), not gated at runtime.

Status: design only, not implemented, not tested.
(a) Invariant: in verified mode the only code run as PID 1 is code whose
hash equals the manifest-pinned value; every failure ends in a halt with no
alternative root mounted.
(b) Real stimulus: QEMU boots of a verified-mode image with: the good
initfs; an init with one byte changed; a staged helix.img without
`/bin/init` plus a second disk with a Helix volume that has its own
`/bin/init`; no disk at all.
(c) Observable outcome: good case `INIT verified sha256=<hex>` then init
output; each bad case one `VERIFY FAIL init <reason>` line, a halt, no
init output, and neither the 827 ("falling back to device probe") nor the
836 ("mounted fresh RAM root") line.
(d) Negative control: today's build, given the second-disk case and the
modified init, runs the attacker's init (it takes the 827 fallback); the
test must report FAIL on it. If it passes on today's build, it cannot see
the defect.
(e) Remaining prerequisite: signed manifest with an init or initfs hash
(phase 2), SHA-256 in the capsule, `chain_state` in BootInfo, section 6 for
the authenticated-root variant.

## 8. What happens to `persistent/`

The reverse-relocation self-replication design solved "how does a running
relocated image write a valid copy of itself to disk". The split dissolves
most of the problem:

- The **capsule** is not a PE and is never relocated - self-update = write a
  verified capsule (with its own keyblock) to the slot that does not hold
  the last committed capsule, then mark that slot as trial in slot state
  (section 7 rules; refused while the running slot is itself on trial). No
  PE surgery.
  The net-stack `PersistenceOrchestrator` becomes the transport for signed
  capsules (its unimplemented `expected_checksum` becomes real: manifest
  verification before commit, staged via DiskWriter to the inactive slot).
- The **loader** remains a PE, and loader self-update is the one place PE
  handling could still matter — but the sane design is A/B loader files
  written whole from a verified payload, not reverse-relocation of the
  running image. Recommendation: retire the unrelocate machinery (and the
  2-pass build with it) when the split lands; keep `pe/` parsing for
  `sys_pe_info` and loader-update validation. Decision point flagged, not
  taken — it deletes a subsystem you built.

## 9. Anchoring roadmap (the ladder applied)

- **Phase A (rung 0)** — the chain itself, software-only, gap documented:
  loader unverified below. Everything above (capsules, keys, slots, FS root)
  is anchor-independent and survives unchanged as rungs are added beneath.
- **Phase B (rungs 1+2, x86, cheap)** — enroll custom PK/KEK/db on the
  Fujitsu board, sign morph-loader as the platform's sole trusted PE; add
  TPM 2.0 driver (parameter-encrypted sessions from day one), measure the
  chain, seal the HelixFS key + a canary secret. Closes ESP-tamper and gives
  tamper evidence. No change to capsule format, keys or BootInfo, but one
  design addition: sealing must survive an expected PCR change on update
  (section 7, "PCR changes"); sealing to raw PCRs would lock the HelixFS key
  on the first update.
  Vendor/firmware gate: a pass with OVMF and its test ("snakeoil") PK/KEK/db
  or swtpm shows the loader logic only. It is not evidence for the Fujitsu
  board's firmware (Setup Mode entry, key enrollment, db/dbx handling,
  firmware quirks) or its TPM (NV counter behaviour, endurance, bus
  exposure). Each needs its own run on that board, recorded separately.
- **Phase C (rung 5, ARM, the firmware-direct endgame)** — i.MX8M-class board
  (best-documented owner fusing; dry-run HAB before burning; buy two).
  morph-loader becomes the ROM-verified stage (or the TF-A BL33 payload):
  ROM verifies loader with YOUR fused key -> loader verifies capsule ->
  same manifest, same keyblock, same BootInfo (dtb_phys instead of
  acpi_rsdp). This is where "own boot protocol, firmware-direct" fully
  materializes — and it doubles as the ARM port's boot plan (the hooks-free
  handoff is exactly what `bootloader-aarch64` needs anyway).

## 10. Implementation phases (each independently shippable)

1. **Split** — carve morph-loader out of `bootloader/`; kernel capsule as a
   raw unsigned container; BootInfo v1 replaces SelfContainedConfig at the
   boundary; hooks internalized; section 3 reservation + entry ABI with its
   entry check. Success: the QEMU matrix (4 cells: smp1, smp4,
   smp4-usbkbd, smp4-e1000e) and the Fujitsu boot give the same verdicts as
   a run of the pre-split image with the same scripts on the same day.
   Do not compare against older recorded results: before the 2026-12-18
   repair the smp4-usbkbd cell never actually had a USB keyboard (xHCI
   64-bit BAR bug), so its earlier passes were not evidence. (Biggest single
   step; pure refactor, no crypto.)
2. **Sign** — capsule format + host signer + Ed25519/SHA-256 verify in
   loader; negative-fixture QEMU tests. Root/release keys generated per the
   ceremony in the ladder doc. Verified mode without init fallback
   (section 7a) lands here.
3. **Slots** - A/B capsules, per-slot keyblocks, slot state file, durable
   try/commit/fallback, mark-boot-good syscall; software rollback counters
   with the retained-slot floor (section 7).
4. **Update** — PersistenceOrchestrator downloads capsule -> verify -> stage
   to the non-last-known-good slot -> mark trial; retire-or-keep decision on
   `persistent/`.
5. **Anchor x86** — SB custom keys + TPM measure/seal (phase B above).
6. **HelixFS auth** - merkle + authenticated commits including the replay
   suffix + epoch counter (section 6).
7. **ARM firmware-direct** — phase C, merged with the ARM port playbook.

Ordering rationale: 1 unblocks everything and is pure architecture; 2-4 are
the chain proper and testable entirely in QEMU; 5 needs 2 and real-board
time (estimate, not measured); 6 needs the counter storage from 3 (and 5 for
the TPM tier) but is otherwise independent of 2-5; 7 waits for hardware.

**Gates and owners.** Each gate has one owner role that keeps the test,
its negative control and its recorded result. Roles, not people, until
assigned:

| Gate | Owner role | Evidence class |
|---|---|---|
| Handoff reservation + entry ABI (s3) | loader owner | QEMU + Fujitsu |
| Capsule verify + negative fixtures (s4) | loader owner | QEMU |
| Keys, keyblocks, rotation ceremony (s5) | release/key custodian | host + QEMU |
| HelixFS auth + freshness (s6) | storage owner | QEMU power-cut + host tamper |
| Slots, retries, ratchet, PCR survival (s7) | loader owner + storage owner | QEMU + swtpm, then Fujitsu |
| Verified init, no fallback (s7a) | capsule/kernel owner | QEMU |
| UEFI SB custom keys (phase B) | platform owner (Fujitsu) | Fujitsu only |
| TPM driver, sealing, NV counter (phase B) | platform owner | swtpm, then Fujitsu TPM |
| Cross-gate runs (update during HelixFS write; power cut during slot flip with sealed key) | integration owner | QEMU |

Evidence from one class does not stand in for another: OVMF snakeoil keys
are not the board's keys, swtpm is not a hardware TPM, QEMU is not the
board, and any Intel- or AMD-specific path (Boot Guard vs PSB, TXT vs
SKINIT, TPM flavours) needs a pass on that vendor's hardware.

## 11. Open questions (decision points for later)

- Loader TCB budget: is a read-only FAT driver + capsule loader small enough,
  or does the capsule live at fixed LBAs to keep FAT out of the loader?
- `persistent/` retirement (section 8) — deletes the unrelocate subsystem and
  the 2-pass build.
- Does the Fujitsu board expose TPM 2.0? (Determines whether phase-3 rollback
  counters are real or software-only until ARM.)
- Recovery UX: USB-only recovery capsule vs on-ESP; physical-presence
  detection without keyboard drivers in the loader.
- initfs delivery: payload inside the capsule vs separate manifest-pinned
  file (capsule-internal is simpler; separate allows independent update).
- Dev-mode persistence: loader build flag now vs persistent loader config
  later (config = more loader-writable state = bigger TCB).
