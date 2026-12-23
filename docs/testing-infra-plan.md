# MorpheusX test automation plan

Scoped 2026-08-15. Investment roadmap for test infrastructure, ordered by
bang-for-buck. Anchored to bugs that actually shipped or nearly shipped — each
item names the failure it would have caught.

> **Companions:**
> - [testing-spec.md](testing-spec.md) — the authoritative test **surface**: 549
>   grep-verified units (what/where/why/how-to-prove/why-sufficient) across 16 crate
>   families, proof methodology, prioritized matrix, anti-list.
> - [testing-strategy.md](testing-strategy.md) — the **assurance case**: the CI
>   pipeline architecture (9 stages, the green contract), 11 red-teamed strategies,
>   the **residual-risk register** (119 enumerated escapes — the honest "what can
>   still ship green"), and a 15-milestone roadmap to the asymptote.
> - [testing-oracles.md](testing-oracles.md) — **external differential oracles**:
>   how to prove conformance to standards we don't control (Linux/POSIX, GPT/FAT/
>   ISO/PE/ELF, CRC, USB, wire formats). 12 surfaces, 91 ranked oracles, the
>   **legitimate-divergence register** (89 "a diff here is NOT a bug" entries), and
>   the differential-harness architecture. Closes strategy risks R3/R8 (wrong-but-
>   stable oracle).
>
> This roadmap is *how* to build; the spec is *what* to build against; the strategy
> is *how the pipeline guarantees* (and where it honestly can't). Its prioritization
> refines the tiers below (mock-HAL kernel harness is the keystone; ABI golden-pins
> are the day-1 win).

## Where the leverage is

Two structural gaps dominate; everything else is secondary.

1. **The kernel has zero host tests.** (2026-08 snapshot, now stale: morpheus-kernel has a host test under `tests/` and is in the `cargo test-host` alias. Re-measure at task start; do not quote counts from this doc.) ~15.5k lines of arch-agnostic policy
   (scheduler, syscall dispatch, process/fd tables, VMA, pipe, readiness/epoll,
   poll) is only exercised by a full boot — yet the whole `morpheus-hal-api`
   trait decoupling was done precisely to make this layer host-testable. The
   architecture already paid for it; we haven't collected. The only `impl Hal`
   is the real x86_64 one; no mock exists.
2. **The QEMU gate asserts one token and discards a boot log full of signal.**
   The kernel already emits `[MEM] reclaimed pages=`, `[MEM] CORRUPT ...`,
   `[MEM] VALIDATE: corrupt ...`, `[ERR]`, `[PANIC]`, SMP counts, per-device
   enumeration — and `qemu-e2e.sh` greps for exactly one string. It also runs a
   single machine config, when the bugs that bite live in config variance (the
   AP off-by-one hid at `-smp 8`, was fatal single-core) and on real silicon.

## Cross-cutting design decisions (decide before building)

- **One shared assert library.** The manifest-check logic — "given a serial
  capture, verify expected state" — is written once and called from BOTH the
  QEMU harness and the hardware harness, so they cannot drift. Language: a small
  Rust host bin or a python module; pick whichever the harness scripts already
  lean on.
- **Expected state = explicit assertions, not golden-log.** Assert the
  load-bearing invariants explicitly (reclaim ran & pages>0, SMP==N, zero
  corruption markers, no late panic, expected devices). Keep a golden-log diff
  only as an advisory/soft signal — golden-log-as-gate is too noisy since every
  intentional log tweak breaks it.
- **Every item has an owner role** (roles in testing-strategy.md section 3a):
  T0.1/T0.2 test-infra owner; T1.1 scheduler owner with test-infra owner;
  T2.1 hardware-lane owner; T3.1 test-infra owner; T3.2 the owner of each
  target crate. An item with no owner is not done.
- **Vendor gates.** Intel and AMD paths are gated separately; a pass on one
  vendor is no evidence for the other. QEMU/OVMF (incl. KVM and nested
  virtualization) is not silicon.

---

## Tier 0 — this week, hours each

### T0.1 Assertion-rich QEMU harness
- **Goal:** replace the single-token check in `scripts/qemu-e2e.sh` with a
  manifest assertion over the full serial capture.
- **Assertions (hard-fail):** `[MEM] reclaimed pages=` present AND value > 0;
  zero occurrences of `[MEM] CORRUPT` / `[MEM] VALIDATE: corrupt` / `probable
  loop`; SMP line matches expected cpu count; zero `[ERR]` / `[PANIC]`;
  `MORPHEUSX_BOOT_OK` present in a complete line; expected device rows for
  the given machine config.
- **Contract of the shared lib (`scripts/qemu-assert.sh`, as built):**
  - `MORPHEUSX_BOOT_OK` is core readiness only. It is printed at the keypress
    gate, before `/bin/init` is loaded. It is never evidence that init or any
    userspace ran.
  - `--require TEXT` (repeatable, fixed string) is how a caller demands
    evidence beyond core readiness, e.g. an init verdict. TEXT counts only in a
    complete newline-terminated line; a truncated last line never counts.
  - `--device NAME` is enforced against named evidence: `usb-kbd` needs the
    phase 9 `usb input (keyboard` row; `e1000e` needs `[e1000e]` driver output,
    which appears only after userspace network activation. Missing evidence is
    a test failure (exit 1). An unknown device name or bad argument is a usage
    error (exit 2).
  - Callers must keep capturing until the line holding the last required
    stage is complete. Killing QEMU on the first sighting of a token can cut
    that line and turn a pass into a false fail (or hide later errors).
- **Why:** would have auto-caught the BootServices-reclaim free-list corruption
  and any late panic. All markers are already emitted — this is plumbing.
- **Effort:** ~half a day. **Payoff:** high, immediate regression net.
- **Done when:** harness exits nonzero on an injected `CORRUPT` line and on a
  zeroed reclaim; exits 0 on a clean boot.

### T0.2 QEMU config matrix
- **Goal:** boot the same image across a device/topology cross product.
- **Matrix:** `{-smp 1, -smp 4}` × `{e1000e, virtio-net}` × `{AHCI disk,
  virtio-blk}` × `{usb-kbd present/absent}`. Each cell runs T0.1's manifest
  (with per-cell expected device set + cpu count).
- **Why:** the AP off-by-one was exactly this class — masked at `-smp 8`, fatal
  single-core. QEMU-cheap: same efi, different `-device`/`-smp` flags.
- **Effort:** ~half a day (bash matrix around T0.1).
- **As built:** `scripts/qemu-matrix.sh` runs 4 cells: `smp1`, `smp4`,
  `smp4-usbkbd`, `smp4-e1000e`. All are core-smoke cells (capture stops at the
  complete `MORPHEUSX_BOOT_OK` line). The `smp4-e1000e` cell checks boot
  robustness with the NIC present; it cannot claim NIC evidence because NIC
  bring-up is userspace-activated and the cell never reaches userspace. It does
  not pass `--device e1000e`.
- **Known gap closed (review 2026-12-18):** before `--device usb-kbd` was
  enforced, the `smp4-usbkbd` cell passed without a working USB keyboard (also
  on the baseline image). Enforcement exposed two defects: phase 9 read only
  the low dword of the 64-bit xHCI BAR0 (OVMF placed it above 4 GiB), and the
  storage USB-MSD probe re-initialized the xHCI owned by the input runtime.
  Both are fixed; black-box check "13 serial evidence" passes.
- **Done when:** all cells green in CI; a forced single-core regression trips;
  a cell requesting a device whose evidence is absent fails (exit 1).

---

## Tier 1 — the durable structural win (days)

### T1.1 Mock HAL + kernel host tests
- **Goal:** a `TestHal` implementing the 13 `morpheus-hal-api` sub-traits
  (`Mmio`, `Cpu`, `Serial`, `PhysAlloc`, `PageTable`, `InterruptController`,
  `Timer`, `DmaAllocator`, `BusEnumerator`, `UsbHost`, `Reset`, `Smp`,
  `Compositor`) with in-memory / no-op fakes, enabling host unit tests of the
  kernel policy layer.
- **Targets (where real bugs lived):** `schedular::pick_next` (7×-scan/tick,
  aging), syscall dispatch + every error path, process/fd tables (`ofd::alloc`
  O(n)), VMA alloc (`find_free_va` O(n²)), pipe, readiness/epoll wake ordering,
  `sys_poll` bounds + `fd0_available`.
- **Where it lives:** likely a `morpheus-kernel/tests/` dir + a `test-support`
  module (or a small `morpheus-hal-test` crate) holding `TestHal`. Gate the
  kernel's `#![no_std]` so `cfg(test)` builds against std on host — or keep
  no_std and use a `#[cfg(test)]` alloc shim. Confirm approach before writing.
- **Why:** converts the biggest, most bug-prone crate from boot-only to
  millisecond unit tests. Highest ROI; architecture already supports it.
- **Effort:** days (TestHal is the bulk; most sub-traits are trivial). Iterative
  — land TestHal + one subsystem's tests first, expand.
- **Done when:** scheduler + syscall-dispatch + poll/pipe/fd have host tests
  running in `cargo test`, and a reintroduced `sys_poll` overflow fails a test.

---

## Tier 2 — closes the real bottleneck (hardware throughput)

### T2.1 Semi-automated Fujitsu serial harness
- **Goal:** push-button (or push-power) capture+assert on real silicon, reusing
  T0.1's manifest.
- **Build:** $5 USB-TTL adapter on the board's UART pads → host `pexpect`/expect
  script on `/dev/ttyUSB0` captures the boot log → runs the shared assert lib.
  Manual power-cycle is acceptable to start; the win is automatic capture+assert
  removing the photo-round-trip friction.
- **Optional upgrade:** networked PDU or relay for automated power-cycle.
- **Fallback (no serial):** RAM log ring flushed to a fixed raw LBA on the boot
  USB, `dd`-ed off host-side for post-mortem — already noted as an approach.
- **Why:** directly kills the "fix pending Fujitsu confirmation" state (reclaim,
  NIC RX IRQ). This is the current throughput ceiling — QEMU structurally can't
  validate silicon-specific paths.
- **Effort:** ~1 day once the adapter is on hand. **Payoff:** removes the manual
  bottleneck on every hardware-path change.
- **Done when:** a Fujitsu boot produces a pass/fail verdict on the host without
  a photo.
- **Vendor scope:** the Fujitsu is Intel. Its verdict covers Intel paths on
  that board only; AMD-specific paths stay untested until an AMD board has its
  own lane.

---

## Tier 3 — guard the frozen ABI + untrusted parsers

### T3.1 In-repo syscall/ABI conformance (test-agent protocol)
- **Goal:** re-home the lost `syscall-e2e` as an in-repo CI gate protecting the
  std-port ABI freeze.
- **Build:** a tiny freestanding `x86_64-morpheus` self-test binary (NOT full
  userland — full userland is private). Exercises every syscall + error path,
  emits structured `PASS/FAIL` lines over serial, exits QEMU via
  `-device isa-debug-exit` (kernel writes the exit port). CI boots it and greps
  the verdict via the shared assert lib.
- **Why:** the frozen ABI currently has zero automated guard; a regression is
  silent until the std port breaks.
- **Effort:** 1–2 days. **Depends on:** the test-agent exit protocol (also
  reusable by T1-style in-kernel self-tests).

### T3.2 Fuzzing + Miri
- **Fuzz (`cargo-fuzz`):** the untrusted-input parsers — FAT32 / GPT / ISO9660 /
  helix on-disk formats, and the DHCP/DNS/TCP glue in net-stack. The `sys_poll`
  integer-overflow class is exactly what fuzzers find. One target per parser,
  host-runnable.
- **Miri:** on the pure-logic no_std crates (`morpheus-foundation`,
  `morpheus-storage-format`, `morpheus-helix`, net-stack logic) for UB in the
  unsafe-heavy paths. Nearly free once T1 host-test scaffolding exists.
- **Effort:** cheap per target; add incrementally.

---

## What NOT to invest in

- **QEMU fidelity for silicon quirks** — it cannot reproduce firmware-abandoned
  DMA, NXE-off, or MADT quirks (the "works on QEMU, fails on Intel" catalog).
  Keep QEMU for logic/regression; hardware (T2) owns the quirk catalog.
- **A self-hosted CI runner wired to the Fujitsu** — semi-automated (manual
  power, auto capture+assert) is ~80% of the value at ~10% of the effort for a
  solo project. Revisit only if hardware-test cadence becomes the bottleneck.
- **Unit-testing asm/FFI driver crates in isolation** — only meaningful against
  hardware/QEMU. That budget belongs in T0.1/T0.2.

## Recommended sequence

T0.1 + T0.2 first (hours, pure infra, no kernel risk, would have caught 3 of the
2026-08-15 session's bugs) → T1.1 (structural, highest ROI) → T2.1 (next time a
hardware-path fix needs confirmation) → T3 as capacity allows.

## Origin

Bugs from the 2026-08-15 hardening session that motivate each item: BootServices
reclaim DMA corruption (T0.1), AP off-by-one masked by `-smp 8` (T0.2), `sys_poll`
overflow + `poll(fd0)` + `pick_next` scans (T1.1), reclaim + NIC-IRQ fixes stuck
"pending Fujitsu" (T2.1), frozen syscall ABI unguarded post userland-split (T3.1).
