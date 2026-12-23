# regression ledger

one row per fixed bug, pinned by a host test. every regression test starts
with a `// BUG: RB-#### <one-line>` tag so `grep -rn 'BUG: RB-'` enumerates
live coverage.

- id: `RB-####`, allocated in order, never reused.
- owning test: fails if the bug returns; `-` when no host test exists yet.
- fix sha: `WORKTREE` while the fix is an uncommitted working-tree edit
  (baseline `fbd30ed7`); update the cell once committed.
- status: `PINNED` (a host test guards it) or `DEFER: <why no host test yet>`.

## ledger

| id | bug | one-line | owning test | fix sha | status |
| --- | --- | --- | --- | --- | --- |
| RB-0001 | PE `OptionalHeader64::parse` OOB read | bounds guard must cover `opt_offset+112` (the `number_of_rva_and_sizes` u32 read at +108), not +96, else a ~16 byte out-of-bounds read | `persistent/src/pe/header/optional_header.rs` `mod bounds_regression` | WORKTREE | PINNED |
| RB-0002 | `WaitStatus::signaled` i8-before-shift | `signaled()` must match glibc `WIFSIGNALED`; a stopped status `0x7f` must not classify as signaled | `morpheus-foundation/src/types.rs` `mod wait_status_regression` | WORKTREE | PINNED |
| RB-0003 | helix `read_extent_file` unbounded alloc | `file_size` beyond the extent node's mapped coverage is a corrupt inode and must return `HelixError::FileTooLarge` before allocating an attacker-chosen size | `helix/tests/regression_read_extent_cap.rs` | WORKTREE | PINNED |
| RB-0004 | hal `import_uefi_map` divide-by-zero | `descriptor_size == 0` must early-return before `map_size / descriptor_size` | `morpheus-hal-x86_64/tests/regression_import_uefi_map.rs` | WORKTREE | PINNED |
| RB-0005 | libmorpheus `surface_map` errno window | must reject the full errno window `[-4095,-1]` via `is_error`, not a narrower `[-256,-1]` check, so a mid-range errno is never handed back as a surface pointer | - | WORKTREE | DEFER: `libmorpheus` sets `[lib] test = false` (its `#[panic_handler]` collides with std under `cargo test`) and `surface_map` issues a real `syscall` instruction with no host seam |
| RB-0006 | xHCI bulk `configure_endpoints` | endpoint-context configuration for bulk IN/OUT during mass-storage bring-up | - | WORKTREE | DEFER: hardware path (xHCI MMIO); covered only by the qemu/real-hw e2e harness, no host unit seam |
| RB-0007 | helix free-before-commit | blocks freed by overwrite/unlink/rename-over must stay allocated until the superblock that stops referencing them is durable, else a crash exposes reused blocks under a committed file | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0008 | helix `rename(p, p)` | renaming a file onto itself must be a no-op, not free and tombstone it | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0009 | helix silent log rollback | a damaged record below the committed head must fail the mount, not end replay early | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0010 | helix snapshot pins | snapshot lsns and the versions they pin must survive remount and checkpoint, and unlink/rename-over must honor pins | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0011 | helix data checksum | extent data must be crc-verified on read; a flipped data byte is an error | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0012 | helix one-segment log | checkpoint must free log space even when the ring has a single segment | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0013 | helix checkpoint on a full disk | checkpoint must not need a contiguous free run or fresh blocks to let a full volume delete | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0014 | helix fragmented alloc leak | a fragmented allocation that runs out of space must release what it took | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0015 | helix superblock geometry | a checksum-valid superblock with impossible geometry must be rejected before use | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0016 | helix directory rename | a multi-record rename must not be split by a checkpoint | `helix/tests/regression_audit.rs` | WORKTREE | PINNED |
| RB-0017 | scheduler tick reaper deadlock | the tick must never reap: reaping took `STORAGE_LOCK` (preemptible holders), heap and phys locks from IRQ context and spun forever with IRQs masked; now claim under the table lock, finalize only in process context (`reap_deferred`), storage via try-lock, PID kept until finalized; a zombie switched away from stays on-cpu until this core's next tick (`RETIRING`). wait syscalls had the same lock order and are fixed by the same change | - | WORKTREE | DEFER: needs real preemption of a lock holder on a booted kernel; black-box check "01 interrupted storage holder" FAIL -> PASS; a throwaway init (not in the tree) that spawns, detaches and polls `SYS_PS` saw 40/40 detached threads exit and be reaped exactly once on -smp 1 and 4, process count back to baseline |
| RB-0018 | timer `scheduler_tick` call misaligned | the timer ISR must call `scheduler_tick` with rsp 16-aligned (Win64); it was 8 mod 16 | - | WORKTREE | DEFER: asm entry path, no host seam; black-box check "02 timer ABI" rsp mod 16 = 8 -> 0, on the test and the normal image |
| RB-0019 | bootloader `BootContext` on the firmware stack | `BootContext` must outlive the stack switch in B4; it lived on the firmware stack and later stages read it through a stale pointer, giving storage `tsc_freq = 0` (every I/O timeout 0, "no SATA device") | - | WORKTREE | DEFER: UEFI boot path, no host seam; covered by the black-box storage checks, "native AHCI + VirtIO discovery" FAIL -> PASS |
| RB-0020 | VirtIO PCI cap walker clobbered R10 | the target cap id must survive the nested config-space reads; it lived in R10, which `asm_pci_cfg_read8/16` clobber, so no modern cap matched and the driver fell back to legacy BAR0 = 0. now a Rust walk, also used by virtio-net; 64-bit BARs above 4 GiB decoded and mapped | - | WORKTREE | DEFER: PCI config space on a booted image; "native AHCI + VirtIO discovery" FAIL -> PASS |
| RB-0021 | VirtIO-blk geometry units | config capacity and request `sector` are always 512-byte units; the driver used logical blocks of `blk_size`. unsupported block sizes must fail init | `morpheus-block/src/virtio_blk.rs` (`tests`) | WORKTREE | PINNED for the unit conversion (`logical_geometry`); the request scaling is device path, "4096-byte geometry and persistence" FAIL -> PASS |
| RB-0022 | VirtIO-blk `flush()` was a stub | flush must submit `VIRTIO_BLK_T_FLUSH`, wait with a TSC timeout, map a bad device status to an I/O error (fsync -EIO), and return Unsupported without `VIRTIO_BLK_F_FLUSH` | - | WORKTREE | DEFER: device path; "512-byte fsync power cut" FAIL -> PASS (dirty flushes 0 -> 3), "flush EIO" BLOCKED -> PASS (fsync -5) |
| RB-0023 | AHCI PRDT byte count assumed 512-byte sectors | the PRDT byte count must be `count << log2(logical sector size)`, not `count * 512` | - | WORKTREE | DEFER: unverified at runtime: QEMU IDE/AHCI only offers 512-byte logical sectors, so the 4 KiB case has never run |
| RB-0024 | xHCI 64-bit BAR0 in phase 9 | phase 9 must decode and map the full 64-bit xHCI BAR0; it read the low dword only, and OVMF placed the BAR above 4 GiB, so the matrix `smp4-usbkbd` cell never had a USB keyboard (baseline image too) | - | WORKTREE | DEFER: MMIO on a booted image; exposed by `qemu-assert.sh --device usb-kbd`, black-box check "13 serial evidence" |
| RB-0025 | storage probe re-initialized the input xHCI | the storage USB mass-storage probe must skip an xHCI controller already owned by the input runtime; re-initializing it killed the keyboard | - | WORKTREE | DEFER: needs both runtimes on a booted image; matrix `smp4-usbkbd` with `--device usb-kbd` enforced |
| RB-0026 | `qemu-assert.sh` accepted absent evidence | `--device NAME` must be enforced (unknown name exits 2, missing evidence exits 1); `--require TEXT` counts only in a complete newline-terminated line; `MORPHEUSX_BOOT_OK` is core readiness, not an init verdict; callers stop capture only after the token's line is complete | - | WORKTREE | DEFER: script, no host test harness; black-box check "13 serial evidence" PASS (absent USB 0 -> 1, required init 2 -> 0, prefix 2 -> 1) |

## notes

- RB-0001 and RB-0002 predate the inline tag convention and live as
  `#[cfg(test)]` modules inside their crates' source files; they are registered
  here by path. the next change touching those files may prepend the
  `// BUG: RB-000x` line.
- RB-0005: the underlying `is_error` window in `morpheus-foundation/src/errno.rs`
  is host-testable on its own, but that does not reproduce the `surface_map`
  call-site regression, so RB-0005 stays deferred.
- RB-0017 to RB-0026 (2026-12-18) are runtime fixes; only RB-0021's unit
  conversion has a host test.
  their evidence is a booted image under QEMU, failing before the fix and
  passing after, named in the status cell; RB-0023 has no runtime evidence. apart from RB-0021's conversion none is `PINNED`; a
  host test or a matrix marker that would fail if the bug returned is
  still owed for each. RB-0017 does not cover the general timer stack
  hand-off or the heap lock (`docs/virt-rung1-enter-guest.md` section
  3.0 items 1 and 3), which are still open.
