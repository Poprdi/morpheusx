# MorpheusX Secure Boot Chain: Target Architecture

Companion to `secure-boot-ladder.md` (the territory map and the 12 design laws
referenced as L1-L12 below). This doc maps the chain onto MorpheusX
specifically: the loader/kernel split, the boot protocol, the key hierarchy,
HelixFS integrity, the update path, and a phased roadmap from today's single
UEFI binary to a firmware-direct anchored chain.

Status: research/target-architecture. Nothing here is implemented. Ground
truth of the current code verified 2026-08-16.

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
- **Zero cryptography in the repo.** CRC32C/CRC64/FNV only. The one checksum
  field in the update path (`PersistenceConfig::expected_checksum`) is a
  declared-but-unimplemented future feature.
- **HelixFS is a gift for this effort**: log-structured, dual superblock
  chosen by highest valid `committed_lsn`, monotonic LSNs, checkpointed B-tree
  index, CRC32C-validated log records. The structure an authenticated FS wants
  is already half-built (L12).
- Image: 713 KiB UEFI PE. ESP: `EFI/BOOT/BOOTX64.EFI` + `\morpheus\helix.img`.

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
loader_image: base/pages                  // loader's own footprint exclusion
stack: base/pages
staged_images[]: (kind, base, pages)      // helix.img, initfs, ...
boot_slot: A/B + slot_state_phys          // which capsule ran, where state is
measurements: log ptr/len                 // hash chain of what was verified
identity: loader_version, chain_state     // verified/dev-mode/recovery (L10)
```

Rules: pure data, no fn pointers crossing the boundary (today's hooks are an
artifact of single-binary linking; the capsule wires its own internals), no
callbacks back into the loader after handoff, capsule entry is a single
extern "C" entry point taking `&BootInfo`. The kernel capsule re-derives
everything else itself — exactly what `platform_init_selfcontained` already
does from `SelfContainedConfig`.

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

- Loader embeds: root pubkey hash + minimum key_version. Keyblock ships
  alongside the capsule; loader verifies keyblock against root, then manifest
  against release key. Rotating the release key = one new keyblock signed
  offline; no loader reflash (vboot's central trick).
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
2. **Authenticated checkpoint root.** At each checkpoint, the superblock
   gains: merkle root over the index + a MAC (or signature) by a device-held
   key over {root, committed_lsn, uuid}. `committed_lsn` is already monotonic
   — it becomes the anti-replay counter for free. Mount verifies the MAC and
   refuses a superblock whose committed_lsn is below the last-seen value
   (last-seen stored with the rollback counters, section 7).
3. **Key custody ladder**: phase 1, key derived from a loader-held secret
   passed via BootInfo (software-only, rung 0 honest); phase 2, sealed in TPM
   against PCR policy (x86); phase 3, fused/derived per-device key (ARM).
   Trust statement, honestly: "this FS state was produced by this device's
   kernel since last authorized reset" — not offline-signed, and that is the
   correct claim for mutable state.
4. Verified reads: mount-time root check + per-node hash check as B-tree/log
   blocks load (lazy, dm-verity style). Full-data verification is a later
   knob; metadata authenticity closes the realistic attacks first
   (superblock/index forgery, log grafting, snapshot rollback).

This also finally gives the pre-EBS staged helix.img a real answer: today it
is trusted bytes from an unverified ESP file; under the chain it is either
pinned by the capsule manifest (if shipped as base state) or verified by its
authenticated root at mount.

## 7. Slots, rollback, recovery (L6/L7/L8)

**ESP layout** (UEFI-hosted phase):

```
EFI/BOOT/BOOTX64.EFI          morph-loader (the only PE the firmware sees)
morpheus/capsule_a.mcap
morpheus/capsule_b.mcap
morpheus/keyblock.mkb
morpheus/slots.mst            slot state: 2 copies x {seq, active, try_count,
                              committed, crc} -- rigid, rewrite-atomic (L7)
morpheus/recovery.mcap        recovery capsule (optional, USB-preferred)
```

- Loader picks active slot, decrements try_count, verifies, boots; on verify
  fail or exhausted tries: sibling slot; both dead: recovery path (L8) —
  verified against the recovery key from the loader image, able to reflash
  capsules and re-init slot state.
- Kernel exposes a "mark boot good" syscall/step (init calls it once userspace
  is up) -> sets `committed`, resets tries — RAUC semantics.
- **Rollback counters**: minimum release_version (+ min key_version +
  last-seen HelixFS committed_lsn). Storage, honestly tiered: TPM 2.0 NV
  counter when present (the Fujitsu board should have one — verify);
  else a loader-managed ESP record, documented as software-only downgrade
  protection (attacker with disk write access can reset it — that gap is
  closed by rung 1/2/5 anchoring, not by pretending). Ratchet only after
  mark-boot-good (L6). Recovery boots skip the ratchet check but may not
  ratchet down.
- **Measurements regardless of anchor**: loader hashes keyblock + manifest +
  payloads into a measurement log handed via BootInfo; where a TPM exists,
  also extended into PCRs, enabling sealed secrets + a Heads-style canary
  later (L9).

## 8. What happens to `persistent/`

The reverse-relocation self-replication design solved "how does a running
relocated image write a valid copy of itself to disk". The split dissolves
most of the problem:

- The **capsule** is not a PE and is never relocated — self-update = write a
  verified capsule file to the inactive slot + flip slot state. No PE surgery.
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
  tamper evidence. No design changes — only an anchor slotted underneath.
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
   boundary; hooks internalized. Success: QEMU matrix + Fujitsu boot
   unchanged. (Biggest single step; pure refactor, no crypto.)
2. **Sign** — capsule format + host signer + Ed25519/SHA-256 verify in
   loader; negative-fixture QEMU tests. Root/release keys generated per the
   ceremony in the ladder doc.
3. **Slots** — A/B capsules, slot state file, try/commit/fallback,
   mark-boot-good syscall; software rollback counters.
4. **Update** — PersistenceOrchestrator downloads capsule -> verify -> stage
   to inactive slot -> flip; retire-or-keep decision on `persistent/`.
5. **Anchor x86** — SB custom keys + TPM measure/seal (phase B above).
6. **HelixFS auth root** — merkle + MAC'd checkpoint + LSN anti-replay.
7. **ARM firmware-direct** — phase C, merged with the ARM port playbook.

Ordering rationale: 1 unblocks everything and is pure architecture; 2-4 are
the chain proper and testable entirely in QEMU; 5 is a weekend once 2 exists;
6 is orthogonal to 2-5; 7 waits for hardware.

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
