# Rung 1: enter a guest - Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** MorpheusX runs small guests on AMD SVM as ordinary preemptible kernel threads and survives everything they do, on a scheduler whose thread hand-off and cleanup have been fixed first.

**Architecture:** Tasks 1 to 5 repair and prove the host: one home for MSR access, kernel threads that can be cleaned up, a heap lock that masks interrupts, a race-free thread hand-off, and gates that keep it that way. Tasks 6 to 8 add the vendor-neutral `Virt` trait, the SVM backend in the HAL, and a boot-time selftest in the kernel. Everything guest-related sits behind the `virt` cargo feature.

**Tech Stack:** Rust 1.97.1 stable, `no_std`, target `x86_64-unknown-uefi`; NASM win64 objects; QEMU/KVM with nested SVM.

**Spec:** `docs/virt-rung1-enter-guest.md` (roadmap: `docs/virt-ladder.md`)

## Global Constraints

- Toolchain 1.97.1 stable, no nightly features. `cargo fmt --all` and the CI clippy line must stay clean.
- `morpheus-kernel` contains no `asm!`, no `morpheus_hal_x86_64`, no `#[cfg(target_arch`.
- No compiled or hand-written host code touches x87, MMX, SSE or AVX registers outside the one `fxsave`/`fxrstor` pair. Toy guest code is the only exception and is embedded as data, never linked into `.text`.
- Features `virt` and `selftest` are off by default. With both off, the image changes only through Tasks 1 to 5.
- Committed code is ASCII, reads hand-written, and mentions no plan, spec or rung. Comments are terse, lowercase, and say why.
- Commits: short lowercase messages, no AI attribution, no trailers. Work on branch `virt/enter-guest`. Nothing is pushed.
- `docs/virt-*.md` stay untracked. `docs/REGRESSIONS.md` already has uncommitted edits that are not ours: add rows, never commit the file.
- Every UEFI build rewrites the tracked file `persistent/src/pe/embedded_reloc_data.rs`. Run `git restore` on it before each task's commit; Task 8 commits it once.
- Stop only QEMU processes the scripts started.

Commands used throughout (the old "baseline today: 326 passed" was stale and is removed; record the pass count and the matrix result at the start of each task and compare against that, not against a number in this file):

```bash
cargo test-host                                             # re-measure the pass count at the start of each task
./scripts/ci-build-uefi.sh --release [--features LIST]      # --features arrives in Task 2
EFI=target/x86_64-unknown-uefi/release/morpheus-bootloader.efi
./scripts/qemu-matrix.sh $EFI --kvm [--suite NAME] [--only CELL]   # --suite, --only arrive in Task 2
```

## Review Focus

1. **A machine without SVM, or without next-RIP save.** The `virt` image must print one skip line and boot normally. Pinned in Task 8: the four ordinary cells run the `virt` image on QEMU's default CPU, which has no SVM.
2. **SVM switched off in firmware setup.** Must be reported as that, not as missing, and must never reach `EFER.SVME` (the write would fault). QEMU cannot produce it, so Task 7 tests the decision as a pure function.
3. **A guest that turns interrupts off and loops forever.** The host must keep scheduling and be able to end it. Pinned in Task 8 by toy 4.
4. **One core.** Any wait that assumes another core makes progress hangs. Pinned in Tasks 2 to 4 by the `smp1` cell and in Task 8 by `virt-smp1`.
5. **No free process slot.** Spawning must return an error, leak nothing and leave the table lock released. Pinned in Task 2 by the fill phase.

## Owners

Every gate needs a named owner role who keeps it green and decides when it may be loosened. Fill in names when work starts.

| Gate | Owner role |
|---|---|
| `cargo test-host`, fmt, clippy | kernel maintainer |
| thread selftest and its negative controls (Tasks 2 to 4) | scheduler owner |
| `qemu-assert.sh`, `qemu-matrix.sh`, suites and markers | test harness owner |
| `check-no-fpu.sh`, CI portability greps (Task 5) | build/CI owner |
| `virt` suite, vCPU handle round, FPU and ASID checks (Tasks 6 to 8) | virt backend owner |
| cross-subsystem interactions, e.g. reaper x storage lock x interrupts | scheduler owner with storage owner; see `docs/virt-ladder.md` section 6 |

---

## File map

| File | Responsibility |
|---|---|
| `morpheus-x86-asm/src/msr.rs` (new) | the only `rdmsr`/`wrmsr` in the tree |
| `morpheus-kernel/src/selftest.rs` (new, `selftest`) | boot-time thread stress |
| `morpheus-kernel/src/schedular/{lifecycle,wait,spawn,tick}.rs` | kernel thread spawn, reaping, hand-off |
| `morpheus-hal-x86_64/src/cpu/gdt.rs`, `cpu/ap_boot.rs`, `platform.rs` | per-core interrupt stack |
| `bootloader/src/uefi_allocator.rs` | heap lock |
| `bootloader/src/boot.rs` | selftest stage, timer stack index |
| `scripts/{ci-build-uefi,qemu-assert,qemu-matrix}.sh`, `scripts/check-no-fpu.sh` (new) | build flavours, markers, suites, image guard |
| `.github/workflows/ci.yml` | portability and image gates |
| `morpheus-hal-api/src/virt.rs` (new) | `Virt` trait and plain types |
| `morpheus-hal-x86_64/src/virt/{mod,caps,vmcb,regs,exit,asid,vcpu,toy}.rs` (new, `virt`) | SVM backend, one concern per file |
| `morpheus-hal-x86_64/asm/virt/{svm_run,toy_count,toy_sse,toy_ud,toy_loop}.s` (new) | world switch, toy guests |
| `morpheus-kernel/src/vm/{mod,selftest}.rs` (new, `virt`) | vCPU threads and verdicts |

---

### Task 1: One home for MSR access

**Files:**
- Create: `morpheus-x86-asm/src/msr.rs`
- Modify: `morpheus-x86-asm/src/lib.rs`, `morpheus-hal-x86_64/src/asm/mod.rs` (re-export), `morpheus-hal-x86_64/src/cpu/per_cpu.rs:147-175`, `morpheus-hal-x86_64/src/cpu/apic.rs:54-122`, `morpheus-hal-x86_64/src/platform.rs:200-220`

**Interfaces:**
- Produces: `morpheus_x86_asm::msr::{read(msr: u32) -> u64, write(msr: u32, val: u64)}`, both `unsafe`, `#[inline(always)]`, inline asm on x86_64 and stubs elsewhere like `tsc.rs`.

Pure refactor: no behaviour change. `wrmsr_parts(msr, lo, hi)` in `apic.rs` becomes `write(msr, (hi as u64) << 32 | lo as u64)`. Keep the NXE comment in `platform.rs`.

- [ ] **Step 1:** `git switch -c virt/enter-guest`
- [ ] **Step 2:** Add the module and replace all copies.
- [ ] **Step 3:** Run `grep -rnE '"(rd|wr)msr"' --include=*.rs .` Expected: hits in `morpheus-x86-asm/src/msr.rs` only.
- [ ] **Step 4:** Run `cargo fmt --all -- --check && cargo test-host`. Expected: the pass count recorded at the start of the task, 0 failed.
- [ ] **Step 5:** Build the default image and run `./scripts/qemu-matrix.sh $EFI --kvm`. Expected: `matrix: all 4 cell(s) passed`. Before 2026-12-18 that line was printed while the `smp4-usbkbd` cell had no USB keyboard: the device was not checked, and phase 9 read only the low dword of the 64-bit xHCI BAR0. `--device usb-kbd` is now enforced, so a pass now includes the keyboard.
- [ ] **Step 6:** Commit: `msr helpers live in x86-asm`

---

### Task 2: Kernel threads that can be cleaned up

**Files:**
- Create: `morpheus-kernel/src/selftest.rs`, `morpheus-kernel/tests/kernel_threads.rs`
- Modify: `morpheus-kernel/Cargo.toml`, `bootloader/Cargo.toml` (feature `selftest`, the bootloader's turns on the kernel's), `morpheus-kernel/src/lib.rs`, `schedular/lifecycle.rs` (`spawn_kernel_thread`), `schedular/wait.rs` (`reap_deferred`, `free_process_resources`), `schedular/spawn.rs` (`find_free_slot`), `schedular/tick.rs` (stale-waiter cleanup), `schedular/mod.rs`, `bootloader/src/boot.rs` (new stage between E1 and E2), the three scripts

**Interfaces:**
- Produces, in `morpheus_kernel::schedular`:
  - `unsafe fn spawn_kernel_thread_arg(name: &str, entry: unsafe extern "C" fn(u64) -> !, arg: u64, priority: u8) -> Result<u32, &'static str>`. `spawn_kernel_thread` keeps its signature and shares the body. An entry function ends with `exit_process(0)`; it never returns.
  - `unsafe fn drain_detached() -> usize`: process context only, table lock not held. Calls `wait::reap_deferred()`, then counts under the table lock how many detached slots are still occupied. Storage reclaim may be busy, so callers loop until 0 under a deadline.
  - `wait::owns_page_tables(cr3: u64, pid: u32, leader: u32, kernel_cr3: u64) -> bool`
- Produces: `morpheus_kernel::selftest::threads() -> bool` (`unsafe`), prints exactly one line, `[SELFTEST] threads: ok` or `[SELFTEST] FAIL threads: <reason>`.
- Produces, scripts:
  - `ci-build-uefi.sh --features LIST`, passed to cargo in both passes.
  - `qemu-assert.sh --require TEXT`: already implemented (2026-12-18), not new work. Repeatable. TEXT is a fixed string that must occur in a complete, newline-terminated line; a truncated last line never counts. A missing TEXT exits 1, a usage error (empty TEXT, unknown option or `--device` name) exits 2. `MORPHEUSX_BOOT_OK` means the kernel core reached the keypress gate, before `/bin/init` loads: it is not an init or selftest verdict, so a marker is only evidence when required with `--require`. `--device usb-kbd` and `--device e1000e` are enforced against their driver evidence. Still to add here: any line with `[SELFTEST] FAIL` or `[VIRT] FAIL` is a failure, always.
  - `qemu-matrix.sh --suite default|selftest|virt` and `--only CELL`. Cell fields today are `name|smp|reclaim|net|usb`. A nonempty `usb` field is passed as `--device`, so `smp4-usbkbd` fails without a keyboard. The `net` field only adds the NIC: core-smoke cells never activate networking, so the e1000e cell checks boot robustness with the NIC present and does not pass `--device e1000e`. Fields become `name|smp|reclaim|net|usb|cpu|mem|markers`; empty `cpu` means QEMU's default, empty `mem` means 512M, markers are separated by `;` and each is passed as `--require`. Suite `selftest` is the four existing cells, each also requiring `[SELFTEST] threads: ok`. Suite `virt` is filled in Task 8 and until then exits 2.

- [ ] **Step 1: Write the failing host test** in `morpheus-kernel/tests/kernel_threads.rs`

```rust
// BUG: RB-NNNN reaper compared against the loaded cr3 and could free the kernel table
use morpheus_kernel::schedular::wait::owns_page_tables;

const K: u64 = 0x10_0000;

#[test]
fn kernel_table_is_never_owned() {
    assert!(!owns_page_tables(K, 5, 0, K));
}

#[test]
fn process_owns_its_table_and_threads_do_not() {
    assert!(owns_page_tables(0x20_0000, 5, 0, K));
    assert!(!owns_page_tables(0x20_0000, 6, 5, K));
    assert!(!owns_page_tables(0, 5, 0, K));
    assert!(!owns_page_tables(0x20_0000, 0, 0, K));
}
```

- [ ] **Step 2:** Run `cargo test -p morpheus-kernel --test kernel_threads`. Expected: does not compile, `owns_page_tables` missing.
- [ ] **Step 3: Write the thread selftest and the script options.** Add `spawn_kernel_thread_arg` first, changing nothing but passing `arg`, so the selftest builds. `selftest::threads()` enables interrupts, then runs these phases; every wait is `cpu().halt()` in a loop with a 20 s TSC deadline, and a missed deadline is `FAIL <phase> timeout`.
  - `short`: 400 threads, at most 32 alive, each adds 1 to a counter and exits. The counter must read 400.
  - `fill`: spawn threads that halt until a flag is set, until spawning fails. The error must be `process table full` after at least 200 successes. Set the flag; all must finish, and one more spawn must succeed.
  - `leak`: warm-up: run `short` and `fill` once unmeasured so the heap and per-core caches have grown, then call `drain_detached()` until it returns 0. Baseline: record `phys().free_memory()` (free physical pages) and the number of occupied process slots, and print both as `[SELFTEST] leak baseline free=.. slots=..`. Run both phases again, drain to 0 the same way, and measure again. Tolerance: 0 slots; free pages may drop by at most 16 (64 KiB), the allowance for heap growth the warm-up did not reach. Both differences are printed with the result. Anything else is `FAIL threads: leak free=.. slots=..`. Not counted: heap bytes inside already-grown heap regions (no allocator counter exists); a leak there shows only once it grows the heap.

  The bootloader calls it from `stage_e1b_selftests()` under `#[cfg(feature = "selftest")]`.
- [ ] **Step 4:** Run `./scripts/ci-build-uefi.sh --release --features selftest && ./scripts/qemu-matrix.sh $EFI --kvm --suite selftest --only smp4`. Expected: FAIL, `[SELFTEST] FAIL threads:`, because finished threads are never reaped and the table fills up.
- [ ] **Step 5: Fix spawning.** In the shared spawn body: use `spawn::find_free_slot()` (make it `pub(super)`); set `detached = true`; set `cr3 = KERNEL_CR3`; start the stack at `kernel_stack_top - 40`, which is the win64 entry state: 32 bytes of home space plus a return slot, so rsp is 8 mod 16. Pass `arg` with `ctx_set_arg(.., 3, arg)`: slot 3 is rcx, the first `extern "C"` argument on this target. The shared body takes the table as a parameter, `cr3: u64`, and is `pub(crate)` as `spawn_kernel_thread_on`; Task 4's selftest needs threads on other tables.
- [ ] **Step 6: Fix reaping.** `free_process_resources` decides with `owns_page_tables(.., KERNEL_CR3)`, not with the CR3 loaded at the time: finalization now runs in whatever process context calls `reap_deferred()`, including a user process in `wait`. Exited detached kernel threads are claimed and finalized by the deferred reaper (`reap_deferred()`, process context only); nothing is reaped in `scheduler_tick`, which only sets request flags. In `scheduler_tick`, count core 0's own ticks in a new static and use that for the stale-waiter cleanup (every 1024); today it tests the counter shared by all cores, whose multiples of 1024 may never land on core 0.
- [ ] **Step 7:** Run the Step 2 command. Expected: 2 passed.
- [ ] **Step 8:** Rebuild and run the whole `selftest` suite. Expected: 4 cells passed, `smp1` included. Then build the default image and run the default suite. Expected: 4 passed.
- [ ] **Step 9:** Add a row with the next free RB id to `docs/REGRESSIONS.md` (do not commit it), and use that id in the test's `// BUG:` tag. Commit: `kernel threads: detached, on the kernel table, actually reaped`

---

### Task 3: Heap lock masks interrupts

**Files:**
- Modify: `bootloader/src/uefi_allocator.rs:12,28,39`, `morpheus-kernel/src/selftest.rs`

**Interfaces:**
- Consumes: `spawn_kernel_thread_arg`, `selftest::threads()`.
- Produces: nothing new. The heap becomes safe to share between preemptible threads and code that runs with interrupts off. It is still not to be used from interrupt context; the tick allocates and frees nothing.

Why: a thread preempted while holding the heap lock blocks anyone who then allocates or frees with interrupts off on that core. Spawning does (it boxes the process under the table lock), and so does every syscall that allocates, since syscalls run with interrupts off for the whole dispatch. The reaper no longer runs in the tick, so it is not the reason.

- [ ] **Step 1: Add phase `heap`** between `fill` and `leak`: 4 threads allocate and drop `Vec<u8>` of 64 to 4096 bytes in a loop for 2 s while the boot thread spawns 200 `short` threads.
- [ ] **Step 2:** Build with `--features selftest`, run `--suite selftest --only smp1 --timeout 60`. Expected: the cell times out. If it passes, raise the churn to 10 s before going on; the test has to be seen failing.
- [ ] **Step 3:** Replace `spin::Mutex` with `morpheus_hal_x86_64::sync::SpinLock` for `PRIMARY_HEAP` and `OVERFLOW_HEAP`. It has the same `const fn new` and `lock()`, and saves and restores the interrupt flag.
- [ ] **Step 4:** Rebuild, run the whole `selftest` suite. Expected: 4 passed.
- [ ] **Step 5:** Commit: `heap lock masks interrupts`

---

### Task 4: Race-free thread hand-off

**Files:**
- Modify: `morpheus-hal-x86_64/src/cpu/gdt.rs`, `cpu/ap_boot.rs:148-190`, `platform.rs:342-357`, `morpheus-kernel/src/init.rs:10-46`, `morpheus-kernel/src/schedular/tick.rs` (`scheduler_tick`), `morpheus-kernel/src/selftest.rs`, `bootloader/src/boot.rs:809-816`

**Interfaces:**
- Produces, in `morpheus_hal_x86_64::cpu::gdt`: `pub const IRQ_IST: u8 = 2`, `pub const IRQ_STACK_SIZE: usize = 64 * 1024`, `unsafe fn set_irq_stack(core_idx: u32, top: u64)`, called before that core loads its TSS; both `init_gdt` and `init_gdt_for_ap` put the value in `ist[1]`.
- Produces: `InitParams { .., pub timer_ist: u8 }`.
- Produces, in `tick.rs`: `unsafe fn finish_switch(next_cr3: u64)`, the only place that releases `PROCESS_TABLE_LOCK` on the way out of `scheduler_tick`.
- Produces, under `selftest`: `selftest::after_handoff(next_cr3: u64)`.

Two things of the old thread are still in use after the lock is dropped: its stack and its page tables. The timer gets its own stack per core, and the page table switch moves in front of the unlock.

Already in the tree (2026-12-18), keep both: the per-core `RETIRING` slot, which holds a zombie switched away from on this core until the core's next tick (the only subcase fixed so far), and the Win64 alignment of the `scheduler_tick` call in `context_switch.s` (context pointer in rbx, `and rsp, -16`, 32 bytes of shadow space). The new IST stack must keep that alignment.

- [ ] **Step 1: Route every exit of `scheduler_tick` through `finish_switch`**, which for now only unlocks and, under `selftest`, calls `after_handoff`. That hook spins 200 us, which stretches the race window, and sets a failure flag if `current_cr3() & 0x000F_FFFF_FFFF_F000 != next_cr3` for a nonzero `next_cr3`. Exits pass the CR3 they stored with `set_percpu_next_cr3`, or 0 where none was stored.
- [ ] **Step 2: Add phase `spin`** after `heap`: `3 * cpu_count()` threads for 3 s. Each repeatedly calls a non-inlined function that recurses 8 levels, fills a `[u64; 32]` per level with volatile writes derived from its pid and a counter, and checks it on the way back. Every second thread is started with `spawn_kernel_thread_on` on its own top-level table, made with `pml4_new_empty` and `pml4_clone_kernel_half` as `spawn_user_process` does, so table switches and table freeing are exercised. A bad pattern is `FAIL threads: stack`, the hook's flag is `FAIL threads: cr3`.
- [ ] **Step 3:** Build with `--features selftest`, run `--suite selftest --only smp4` three times. Expected: every run fails, as `stack`, `cr3`, a crash or a timeout. Keep one log excerpt for the commit discussion; this is the first reproduction of the defect.
- [ ] **Step 4: Give the timer its own stack.** Allocate `IRQ_STACK_SIZE` as `AllocatedStack` per core: for the BSP next to the kernel stack in `platform.rs`, for each AP in `boot_single_ap`, freed again if the AP never comes online. 64 KiB is the smallest stack the tick runs on today, so nothing gets tighter. The bootloader passes `timer_ist: gdt::IRQ_IST`, and `late_init` hands it to `set_handler(0x20, ..)`.
- [ ] **Step 5: Switch tables before unlocking.** `finish_switch` calls `paging().write_cr3(next_cr3)` when `next_cr3` is nonzero and differs from the loaded one, then unlocks. The compare in `context_switch.s` then finds nothing to do and stays.
- [ ] **Step 6:** Confirm nothing reachable from the tick enables interrupts unconditionally, since a nested timer interrupt would now reuse the same stack: run `grep -rn "enable_interrupts()\|\"sti\"" --include=*.rs morpheus-* bootloader` and check each hit. Expected: hits are lock guards restoring a saved flag, idle loops, boot code, or `exit_process`. List them in the task report.
- [ ] **Step 7:** Rebuild, run `--only smp4` ten times, then the whole `selftest` suite, then the default suite on a default image. Expected: all pass.
- [ ] **Step 8:** Update the header comment of `context_switch.s` for the new stack. Add rows with the next two free RB ids, hand-off and heap lock, to `docs/REGRESSIONS.md`, status `DEFER: needs real preemption; covered by the selftest suite`. Commit: `timer runs on its own stack, cr3 switches before the old thread is released`

---

### Task 5: Gates that keep it true

**Files:**
- Create: `scripts/check-no-fpu.sh`
- Modify: `.github/workflows/ci.yml`, `scripts/qemu-matrix.sh`

**Interfaces:**
- Produces: `check-no-fpu.sh <efi>`, exit 0 clean, 1 with the offending lines, 2 on usage or a missing disassembler. `qemu-matrix.sh` runs it on the image before the first cell.

- [ ] **Step 1: Write the script.** `${OBJDUMP:-objdump} -d -M intel --no-show-raw-insn`, then fail on any line naming `xmm`, `ymm`, `zmm`, `mm0`-`mm7` or `st(N)`, and on any mnemonic that starts with `f` other than `fxsave` and `fxrstor`, plus `emms`, `ldmxcsr`, `stmxcsr`. Fail as well if the output has fewer than 1000 instructions, so an empty disassembly cannot pass.
- [ ] **Step 2:** Run it on the current image. Expected: exit 0 (checked by hand on today's image: exactly one `fxsave` and one `fxrstor`).
- [ ] **Step 3: See it fail.** Temporarily add `movaps xmm0, xmm0` to `asm/cpu/calibrate.s`, build, run. Expected: exit 1 naming the line. Revert.
- [ ] **Step 4: CI.** In the `ci` job add a step that fails if any of these finds something in `morpheus-kernel/src`: `asm!`, `morpheus_hal_x86_64`, `#\[cfg(target_arch`; and if `cargo tree -p morpheus-kernel -e no-dev` lists `morpheus-hal-x86_64`. In `boot-smoke` run `check-no-fpu.sh` after the build.
- [ ] **Step 5:** Run the new CI commands locally. Expected: all clean. Comment text counts as a hit; reword the comment rather than loosening the grep.
- [ ] **Step 6:** Commit: `ci: kernel portability greps and an fpu check on the image`

---

### Task 6: `Virt` trait and the pure half of the SVM backend

**Files:**
- Create: `morpheus-hal-api/src/virt.rs`, `morpheus-hal-x86_64/src/virt/{mod,vmcb,regs,exit,asid}.rs`, `morpheus-hal-x86_64/tests/{virt_vmcb,virt_exit,virt_asid}.rs`
- Modify: `morpheus-hal-api/src/lib.rs`, `morpheus-hal-x86_64/src/lib.rs`, the three `Cargo.toml` (feature `virt`; the bootloader's turns on the kernel's and the HAL's)

**Interfaces:**
- Produces, in `morpheus_hal_api`, unconditionally: the `Virt` trait exactly as in spec 3.2 plus `fn selftest_tag_limit(&self, usable: u32) -> u32` (limits TLB tags per core, 0 restores the hardware count, returns wraps since the last call), and `Hal::virt(&self) -> Option<&dyn Virt> { None }`.
- Produces, types, all `Clone + Copy + Debug`:
  - `VcpuHandle(pub u64)`; `enum VirtVendor { None, Svm, Vmx }`; `enum VirtState { Ready, Unsupported, FirmwareDisabled }`
  - `VirtCaps { state, vendor, nested_paging: bool, tags: u32, gpa_bits: u8, pages_1g: bool }`
  - `Segment { selector: u16, attrib: u16, limit: u32, base: u64 }`, `TableReg { limit: u32, base: u64 }`
  - `VcpuRegs` (`Default`): `gpr: [u64; 16]`, `rip`, `rflags`, `es, cs, ss, ds, fs, gs, ldtr, tr: Segment`, `gdtr, idtr: TableReg`, `cr0, cr2, cr3, cr4, cr8, efer, dr6, dr7`, `star, lstar, cstar, sfmask, kernel_gs_base, sysenter_cs, sysenter_esp, sysenter_eip, pat`, `cpl: u8`, `int_shadow: bool`
  - `RegSet(pub u32)` with `GENERAL = 1`, `SEGMENTS = 2`, `CONTROL = 4`, `SYSTEM = 8`, `ALL = 15`, `contains`, `union`. `GENERAL` covers gpr, rip, rflags and int_shadow; `CONTROL` covers the cr, efer and dr fields.
  - `IoExit { port: u16, size: u8, is_in: bool, string: bool, rep: bool, value: u32, next_rip: u64 }`
  - `VmExit` (`PartialEq`): `Interrupted`, `Io(IoExit)`, `Cpuid { leaf: u32, subleaf: u32, next_rip: u64 }`, `MsrRead { index: u32, next_rip: u64 }`, `MsrWrite { index: u32, value: u64, next_rip: u64 }`, `Halt { next_rip: u64 }`, `Exception { vector: u8, error: u32 }`, `Shutdown`, `EntryFailed`, `Unknown { code: u64, info1: u64, info2: u64 }`
  - `VirtError { Unsupported, FirmwareDisabled, OutOfMemory, BadHandle, Busy }`
  - `SelftestGuest { vcpu: VcpuHandle, port: u16, writes: u32, first: u32, step: u32, end: SelftestEnd }`, `enum SelftestEnd { Halt, Exception(u8), Never }`
- Produces, in `morpheus_hal_x86_64::virt`:
  - `vmcb::Vmcb`, `repr(C, align(4096))`, size 4096
  - `regs::{pack_attrib(u16) -> u16, unpack_attrib(u16) -> u16, store(&mut Vmcb, RegSet, &VcpuRegs), load(&Vmcb, RegSet, &mut VcpuRegs)}`. rax, rsp, rip and rflags live in the VMCB; the caller keeps the other 14 gprs.
  - `exit::{RawExit { code, info1, info2, next_rip, rax, rcx, rdx: u64 }, decode(&RawExit) -> VmExit}`
  - `asid::{AsidPool, Tag { asid: u32, generation: u64, flush_all: bool }}` with `const fn new(limit: u32)`, `take(&mut self) -> Tag`, `is_current(&self, generation: u64) -> bool`, `set_limit(&mut self, limit: u32)`, `wraps(&mut self) -> u32` (reads and clears)

VMCB offsets, locked by const assertions like `X86Context`:

| Control | | Save area | |
|---|---|---|---|
| CR read / write intercepts | 0x000 / 0x002 (u16) | ES CS SS DS FS GS | 0x400 + 0x10 * n |
| DR read / write intercepts | 0x004 / 0x006 (u16) | GDTR LDTR IDTR TR | 0x460 0x470 0x480 0x490 |
| exceptions, misc 1, misc 2 | 0x008 0x00C 0x010 (u32) | CPL, EFER | 0x4CB, 0x4D0 |
| IOPM, MSRPM, TSC offset | 0x040 0x048 0x050 | CR4 CR3 CR0 DR7 DR6 | 0x548 0x550 0x558 0x560 0x568 |
| ASID (u32), TLB control (u8) | 0x058 0x05C | RFLAGS RIP RSP RAX | 0x570 0x578 0x5D8 0x5F8 |
| interrupt control, shadow | 0x060 0x068 | STAR LSTAR CSTAR SFMASK | 0x600 0x608 0x610 0x618 |
| exit code, info 1, info 2, int info | 0x070 0x078 0x080 0x088 | KernelGsBase | 0x620 |
| NP control, event inject, nCR3 | 0x090 0x0A8 0x0B0 | SYSENTER CS ESP EIP | 0x628 0x630 0x638 |
| clean bits (u32), next RIP | 0x0C0 0x0C8 | CR2, G_PAT | 0x640, 0x668 |

A segment in the save area is selector u16, attrib u16, limit u32, base u64.

- [ ] **Step 1: Write the failing tests.** All three files start with `#![cfg(feature = "virt")]`.

```rust
// virt_vmcb.rs
#[test] fn attrib_round_trip() {
    assert_eq!(pack_attrib(0xA09B), 0x0A9B);      // 64-bit code
    assert_eq!(unpack_attrib(0x0A9B), 0xA09B);
    for a in [0u16, 0xC093, 0x0082, 0x008B] { assert_eq!(unpack_attrib(pack_attrib(a)), a); }
}
#[test] fn svme_is_set_in_hardware_and_hidden_from_the_guest_view() {
    // store efer = 0xD00 -> vmcb holds 0x1D00; load gives 0xD00 back
}
#[test] fn regs_round_trip_touches_only_the_asked_groups() {
    // store ALL with distinct values, load ALL into a default, compare every vmcb-held field;
    // then store SEGMENTS only with other values and check rip, cr3 and star are unchanged
}

// virt_exit.rs, via a helper raw(code, info1)
#[test] fn exits() {
    // 0x60 and 0x61 -> Interrupted;  0x78 next_rip 0x400010 -> Halt { next_rip: 0x400010 }
    // 0x72 rax 7 rcx 1 -> Cpuid { leaf: 7, subleaf: 1, .. };  0x7F -> Shutdown;  u64::MAX -> EntryFailed
    // 0x46 -> Exception { vector: 6, error: 0 };  0x4D info1 0x10 -> Exception { vector: 13, error: 0x10 }
    // 0x7C info1 0 rcx 0x1B -> MsrRead;  info1 1 rax 0xFFFF_FFFF_0000_0005 rdx 2 -> MsrWrite value 0x2_0000_0005
    // 0x14 info1 9 info2 8 -> Unknown { code: 0x14, info1: 9, info2: 8 }
}
#[test] fn io_exits() {
    // info1 0x0099_0210: out, port 0x99, size 1, value = rax & 0xFF
    // info1 0x0099_0240 rax 0x1_2345_6789: size 4, value 0x2345_6789
    // info1 0x0060_0211: in, port 0x60, value 0;  bits 2 and 3 set -> string, rep
}

// virt_asid.rs
#[test] fn hands_out_one_to_limit_then_wraps_with_a_flush() {
    let mut p = AsidPool::new(2);
    let a = p.take(); let b = p.take();
    assert_eq!((a.asid, a.flush_all, b.asid, b.flush_all), (1, true, 2, false));
    assert!(p.is_current(a.generation));
    let c = p.take();
    assert_eq!((c.asid, c.flush_all), (1, true));
    assert!(!p.is_current(a.generation) && p.is_current(c.generation));
    assert_eq!((p.wraps(), p.wraps()), (1, 0));   // the first take is not a wrap
}
#[test] fn zero_is_never_current_and_never_handed_out() { /* generation 0 is not current before or after 10 takes; asid is never 0 with limit 1 */ }
#[test] fn lowering_the_limit_invalidates_old_tags() { /* take with limit 15, set_limit(2): old generation not current, next asid is 1 with flush_all */ }
```

- [ ] **Step 2:** Run `cargo test -p morpheus-hal-x86_64 --all-features`. Expected: does not compile.
- [ ] **Step 3:** Implement the types and the four modules. An IN exit carries value 0. Exception exits carry `info1 as u32` as error code for vectors 8, 10 to 14, 17, 21, 29 and 30, otherwise 0.
- [ ] **Step 4:** Run the same command, then `cargo test-host`, clippy and fmt. Expected: all pass.
- [ ] **Step 5:** Commit: `virt trait, vmcb layout, exit decoding, asid pool`

---

### Task 7: World switch, per-core enable, toy guests

**Files:**
- Create: `morpheus-hal-x86_64/src/virt/{caps,vcpu,toy}.rs`, `morpheus-hal-x86_64/asm/virt/{svm_run,toy_count,toy_sse,toy_ud,toy_loop}.s`, `morpheus-hal-x86_64/tests/virt_caps.rs`
- Modify: `morpheus-hal-x86_64/build.rs`, `src/virt/mod.rs`, `src/hal_impl.rs` (`impl Hal::virt` under the feature)

**Interfaces:**
- Consumes: everything Task 6 produces, `morpheus_x86_asm::msr`, `cpu::per_cpu::{current_core_index, current_pid, MAX_CPUS}`, `memory::global_registry_mut`.
- Produces: `impl Virt for HalImpl`.
- Produces: `caps::decide(ext_ecx: u32, vm_cr: u64, svm_ebx: u32, svm_edx: u32, addr_eax: u32, ext_edx: u32) -> VirtCaps`, pure. `VM_CR` may only be read when SVM exists; pass 0 otherwise.
- Produces, asm: `svm_run(guest_vmcb_pa: u64, host_extra_pa: u64, gprs: *mut [u64; 16])`, win64 ABI.

- [ ] **Step 1: Write the failing test** `virt_caps.rs`: no SVM bit (0x8000_0001 ECX bit 2) gives `Unsupported`; SVM with `VM_CR` bit 4 gives `FirmwareDisabled`; SVM without next-RIP save (0x8000_000A EDX bit 3) gives `Unsupported`; a full set with EBX 16, 0x8000_0008 EAX 0x3030 and 0x8000_0001 EDX bit 26 gives `Ready`, `Svm`, `tags: 15`, `gpa_bits: 48`, `pages_1g: true`, and `nested_paging` from EDX bit 0. Run it. Expected: does not compile.
- [ ] **Step 2: Implement `caps`,** probed once and cached.
- [ ] **Step 3: Per-core enable,** called with interrupts off from the run path: one array of `MAX_CPUS` entries with an enabled flag, host save page, host extra-state page and `AsidPool`. Set `EFER` (0xC000_0080) bit 12 first, then write `VM_HSAVE_PA` (0xC001_0117).
- [ ] **Step 4: `svm_run`,** steps 1 to 9 of spec 3.5 in that order. What the spec leaves open: NASM takes `vmrun`, `vmload` and `vmsave` without an operand (rax is implied); rax comes back from `vmrun` holding the guest VMCB address; keep the gprs pointer and the host extra-state address on the stack, since no register survives; skip slots 0 (rax) and 4 (rsp) of the gpr array. Assemble it only with the feature (`CARGO_FEATURE_VIRT`).
- [ ] **Step 5: vCPU.** One page for the private struct (magic, VMCB address, gprs, owner pid, last core, generation, toy pages) and one for the VMCB; the handle is (slot index, generation) into a fixed HAL vCPU table, never the struct's address, and a generation mismatch gives `BadHandle` with no side effect (spec 3.2, vCPU handle contract). One shared all-ones I/O map (3 contiguous pages) and MSR map (2 contiguous pages). Intercepts: CR writes 0xFFFF, exceptions 0xFFFF_FFFF, misc 1 0x9D04_0003 (INTR, NMI, CPUID, HLT, INVLPGA, I/O, MSR, shutdown), misc 2 0x7F. Interrupt control bit 24 (`V_INTR_MASKING`).
  - `vcpu_run` asserts interrupts are on, records the first caller's pid as owner and returns `Busy` to any other, then follows the Rust-side steps of spec 3.5. It asserts that the ASID it is about to use lies in `1..=tags`. A fresh tag is taken when the core changed or the generation is stale: TLB control 1 if `flush_all`, else 0, and clean bits 0. After a completed run clean bits are 0x3FF where the CPU has them; `store` and `vcpu_advance` reset them to 0.
  - `vcpu_advance` sets rip and clears bit 0 of the interrupt shadow.
  - `vcpu_destroy` bumps the slot generation first, then waits until no core is inside `vcpu_run` for it and its reference count is 0, then frees every page exactly once and only then makes the slot reusable. The stale-handle round of spec 3.2 joins Task 8 Step 4, with its negative controls in Step 6.
- [ ] **Step 6: Toys,** flat binaries assembled by `build.rs` like the AP trampoline (empty placeholder on other targets) and embedded with `include_bytes!`. Each gets a private four-level table mapping code at 0x40_0000 and data at 0x40_1000. Start state: cs attrib 0xA09B, data segments 0xC093, cr0 0x8001_0033, cr4 0x620, efer 0xD00, rflags 2, so guest interrupts are off throughout. Register inputs: rdx port 0x99, rbx count or seed, rsi spin count.

  | kind | guest | expected |
  |---|---|---|
  | 0 | writes 0, 1, 2, .. as 32-bit OUTs, spinning 2,000,000 iterations between writes | 200 writes, first 0, step 1, `Halt` |
  | 1, 3 | xmm0 to xmm15 = seed + i, spins 200,000,000 iterations, writes the low 32 bits of their sum | 1 write of `16 * seed + 120`, `Halt`; seeds 0x1111_1111 and 0x2222_2222 |
  | 2 | `ud2` | no writes, `Exception(6)` |
  | 4 | `jmp $` | no writes, `Never` |

- [ ] **Step 7:** Run `cargo test-host`, clippy, fmt. Then `./scripts/ci-build-uefi.sh --release --features selftest,virt && ./scripts/check-no-fpu.sh $EFI`. Expected: all pass and the toys do not trip the guard.
- [ ] **Step 8:** Commit: `svm backend: world switch, per-core enable, toy guests`

---

### Task 8: Guests as kernel threads, and the proof

**Files:**
- Create: `morpheus-kernel/src/vm/mod.rs`, `morpheus-kernel/src/vm/selftest.rs`
- Modify: `morpheus-kernel/src/lib.rs`, `bootloader/src/boot.rs` (call from `stage_e1b_selftests` after the thread selftest), `scripts/qemu-matrix.sh`

**Interfaces:**
- Consumes: `Virt`, `spawn_kernel_thread_arg`, `drain_detached`, `SCHEDULER.tick_count()`.
- Produces: `unsafe fn vm::selftest::run() -> bool`. Only the boot thread prints; vCPU threads fill in a record and set a done flag. Lines:
  - `[VIRT] caps vendor=svm nested_paging=.. tags=.. gpa_bits=..`
  - `[VIRT] skipped: unsupported` or `[VIRT] skipped: disabled by firmware`
  - per vCPU `[VIRT] toy=K ok exits=.. interrupted=.. cores=..` or `[VIRT] FAIL toy=K <reason>`
  - `[VIRT] selftest: ok vcpus=.. exits=.. interrupted=.. ticks=..`

- [ ] **Step 1: Add the cells first.** Suite `virt` is the four ordinary cells requiring `[SELFTEST] threads: ok;[VIRT] skipped: unsupported`, plus `virt-smp4` and `virt-smp1` with cpu `host,+invtsc`, mem `2G`, requiring `[SELFTEST] threads: ok;[VIRT] handles: ok;[VIRT] selftest: ok`. A cell with a `host` CPU needs `/dev/kvm` usable and `/sys/module/kvm_amd/parameters/nested` equal to 1 or Y. Without that it prints `SKIPPED`, is counted separately from passed, and fails only under `--kvm`.
- [ ] **Step 2:** Build with `--features selftest,virt` and run `--suite virt --kvm --only virt-smp4`. Expected: FAIL, marker missing.
- [ ] **Step 3: The vCPU thread.** Assert `paging().current_cr3()` is the kernel table. Loop on `vcpu_run`: compare each OUT with `first + i * step` on the expected port, advance, tally exits, `Interrupted` exits and a bitmask of cores. Stop at the expected end, on any other exit (log raw code, both info words and rip), or after 100,000 exits. A `Never` guest is stopped after 20 `Interrupted` exits, and that is its pass. Then destroy the vCPU, set done, `exit_process(0)`.
- [ ] **Step 4: The rounds,** each waiting for all its threads with a 60 s deadline:
  - A: toys 0, 0, 1, 3, 2, 4 together.
  - B: `cpu_count() + 1` copies each of toys 1 and 3. More SSE guests than cores is what forces two different register sets to share a core; without it a lost FPU save would go unnoticed.
  - C: `selftest_tag_limit(2)`, then `cpu_count() / 2 + 1` times toys 0, 0, 1, 2, one batch after the other. Every new vCPU takes a tag, so some core must run out: the next `selftest_tag_limit(0)` must return more than 0, otherwise `FAIL tags never wrapped`.
  - Leak: warm-up is round A once, then `drain_detached()` until 0. Baseline: free physical pages, occupied process slots and occupied vCPU slots, printed as `[VIRT] leak baseline ..`. Then A, B and C, drain to 0 again, measure. Tolerance: 0 slots, 0 vCPU slots, and at most 64 KiB of free-page difference from heap growth; anything more is `FAIL leak` with the numbers. Counted: buddy pages (VMCBs, private structs, toy pages, thread stacks) and slots; not counted: bytes inside already-grown heap regions.
  - Across A to C at least one exit was `Interrupted` and the host tick count advanced.
- [ ] **Step 5:** Rebuild and run the cell. Expected: PASS.
- [ ] **Step 6: Prove the FPU check can fail.** Temporarily skip `set_percpu_fpu_ptr` for the next thread in `scheduler_tick`, so threads share one save area. Expected: `FAIL toy=1` or `FAIL toy=3`. Revert. If it passes, round B does not force sharing; fix it before going on. There is no such check for a missing TLB flush: nested KVM flushes on its own and hides it, so the pool's unit tests and the wrap count in round C are all this setup can offer.
- [ ] **Step 7: Full gate.** `cargo test-host`; fmt; clippy; suite `virt` on the `selftest,virt` image, ten runs of `virt-smp4`; default suite on the default image. Expected: all pass.
- [ ] **Step 8:** Compare image size and the `[MEM] footprint` line of the default image with `master` (`scripts/kernel-footprint.sh`) and report the numbers. Expected growth in RAM: 64 KiB per online core.
- [ ] **Step 9:** Commit the code as `virt: toy guests run as kernel threads`, then the regenerated `embedded_reloc_data.rs` from a default build as `refresh reloc data`.

---

## Done when

- Suite `virt` passes all 6 cells with none skipped on the workstation, and the default suite passes on the default image.
- Task 2 Step 4, Task 3 Step 2 and Task 4 Step 3 were seen failing before their fixes, and both vCPU handle negative controls were seen failing.
- `git status` shows no changes beyond `docs/`.
