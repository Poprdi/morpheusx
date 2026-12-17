# What stock OVMF does to a QEMU q35 machine: observed inventory

Firmware: unmodified `edk2-ovmf 202608-1` (Arch, RELEASE, non-SMM). QEMU 11.1.3, `pc-q35-11.1`. No disk, NIC or VGA,
`-nodefaults`, followed to the final line `BdsDxe: No bootable option or device was found.` Research only.

| file in /usr/share/edk2/x64 | size | sha256 prefix |
|---|---|---|
| OVMF.4m.fd | 0x400000 | 2a489a243844bc21 |
| OVMF_CODE.4m.fd | 0x37C000 | 2febd26c0b4cf95a |
| OVMF_VARS.4m.fd | 0x84000 | 5d2ac383371b4083 |

## How to read this

- `[O Cn]` = OBSERVED (measured); `Cn` is the command in the table below that showed it.
- `[I]` = INFERRED from observed data.
- `[K]` = from edk2/QEMU knowledge, not observed.
- A tag on a table or list header covers every row or bullet under it that has no tag of its own.
- "ic" = guest instructions executed on that vCPU (TCG plugin count, exact to one translation block).
- Unless stated otherwise the CPU is TCG `-cpu max`: vendor AuthenticAMD, 40 physical address bits.
- Poll counts (ports 0x608, 0x64, 0x3FD, 0x3FC, 0x3FE, and CF8/CFC in PEI) depend on wall-clock speed and vary between
  runs. Order and non-poll counts matched between the plugin, trace-only and KVM runs `[O C2 C3 C10]`.

## Commands

`D=/tmp/claude-1000/s/395649126447/scratchpad/ovmf-trace`, run from there. Logs are in `runs/`; files over 1 MB are
zstd-compressed (`zstd -d FILE.zst` before feeding them to the scripts).

```
BASE = -machine q35,accel=tcg -cpu max -m 2G -smp 1 -nodefaults -bios /usr/share/edk2/x64/OVMF.4m.fd
TR   = -plugin $D/plugin/ovtrace.so,lowtop=0x80000000 -d plugin,cpu_reset,int,guest_errors,unimp
       -trace events=$D/events.txt -D $D/runs/NAME.log
```

| id | command | output |
|---|---|---|
| C1 | `./run.sh base 60 BASE` | `base.serial` |
| C2 | `./run.sh base_full 120 BASE TR`, then `analyze.py`, `sig.py`, `pciregs.py`, `pmtimer.py`, `tloader.py` | `base_full.*` |
| C3 | BASE with `-trace events=events.txt` only; `mrsum.py` | `base_trace.*` |
| C4 | `./runq.sh base_mon 60 "@walk;info registers;info lapic;info pic;info irq;info pci;info mtree -f;..." BASE` | `base_mon.monitor.txt` |
| C5 | C2 with `-smp 4`; again with `-cpu max,vendor=GenuineIntel` | `smp4_full.log`, `smp4_intel_full.log`, `smp4_cpu1.collapsed.txt` |
| C6 | C2 with `-m 6G`; `./runq.sh walk_6g ...`; `MEM=256M/2560M/3G ./ablsig.sh mem_SIZE "" max` (2560M with `LOWTOP=0xa0000000`) | `m6g_full.log`, `walk_6g.monitor.txt`, `ablp_mem_*` |
| C7 | C2 without `-bios`, with `-drive if=pflash,format=raw,unit=0,readonly=on,file=.../OVMF_CODE.4m.fd -drive if=pflash,format=raw,unit=1,file=<copy of OVMF_VARS.4m.fd>`; second boot on the same copy | `pflash_full.log`, `pflash_boot2.log` |
| C8 | `./ablate.sh NAME ",machine-opts" CPU [extra]` (untraced) | `abl_NAME.serial` |
| C9 | `./ablsig.sh NAME ",machine-opts" CPU [extra]`, `sigdiff.py runs/base_full.sig runs/ablp_NAME.sig` | `ablp_NAME.*` |
| C10 | BASE with `accel=kvm,kernel-irqchip=split -cpu host` and `-trace events=events.txt`; `mrsum.py` | `kvm_trace.*` |
| C11 | `python3 timeit.py ...` (5 runs each, TCG max and KVM host) | printed |
| C12 | `python3 reset_test.py reset_sys "system_reset" BASE TR` | `reset_sys.boot1.log`, `.boot2.log` |
| C13 | `python3 ui.py rst_cold "...;type:reset;key:enter;alive:3" -- BASE -no-reboot TR` (also `reset -w`, `reset -s`, and `reset -w` with `i8042=off`) | `rst_*.tail.log` |
| C14 | `./runq.sh bios_mem 60 'pmemsave ...' BASE`; `varstore.py` | `bios_top32m.bin`, `bios_low1m.bin` |
| C15 | `python3 noserial.py ns_none 4 ... -serial none` | printed |
| C16 | `python3 earlywalk.py earlywalk_max 0.45 BASE` (pause in SEC, walk page tables); also `-cpu qemu64` | `earlywalk_*.monitor.txt` |
| C17 | `./runq.sh walk_qemu64 60 "@walk"` with `-cpu qemu64` | `walk_qemu64.monitor.txt` |
| C18 | `python3 apertures.py ap_SIZE 0x80000000 <BASE with -m SIZE> -object memory-backend-ram,id=m0,size=64M,share=on -device ivshmem-plain,memdev=m0`; also KVM `-cpu host` and `vendor=GenuineIntel` | printed |
| C19 | `./run.sh insn_base 90 BASE -plugin $D/plugin/insnmap.so -d plugin -D runs/insn_base.log`; also `-smp 4` and the pflash pair | `insn_base.log`, `insn_smp4.log`, `insn_pflash.log` |
| C20 | `python3 noapic_keys.py key_noapic ... -cpu qemu64,apic=off` versus `-cpu qemu64` | printed, `key_*.low4k.bin` |

## 0. Design-critical answers

### 0.1 RAM split and PCI windows

`[O C18 C6]` The windows were read as base/limit records from firmware RAM and confirmed by where BARs landed
(a 64 MiB 64-bit prefetchable BAR went to the exact base of the 64-bit window; AHCI BAR5 to the base of the 32-bit one).

| -m | RAM below 4 GiB | RAM above 4 GiB | PCIEXBAR | 32-bit window | 64-bit window |
|---|---|---|---|---|---|
| 2G | 0-0x7FFFFFFF | none | 0xE0000000, 256 MiB | 0x80000000-0xDFFFFFFF | 0xC000000000-0xDFFFFFFFFF |
| 3G | 0-0x7FFFFFFF | 0x100000000-0x13FFFFFFF | same | same | same |
| 6G | 0-0x7FFFFFFF | 0x100000000-0x1FFFFFFFF | same | same | same |

The 64-bit window does not depend on RAM size at these sizes. It depends on the CPU the guest sees `[O C18]`:

| CPU | 64-bit window (same at 2G and 6G) |
|---|---|
| TCG `max`, AuthenticAMD, 40 physical bits | 0xC000000000-0xDFFFFFFFFF (128 GiB) |
| KVM `-cpu host`, Ryzen 5800X, host reports 48 physical bits | 0x380000000000-0x3FFFFFFFFFFF (8 TiB) |
| TCG `max,vendor=GenuineIntel` | 0x800000000-0xFFFFFFFFF (32 GiB) |

- The firmware therefore needs no hint from the hypervisor for the windows, but the guest physical address width and
  vendor string choose where 64-bit BARs go, and the nested page tables must cover that range `[I]`.
- Other sizes `[O C6]`: 2560M is all low RAM (0-0x9FFFFFFF), and BAR5 and the uncached MTRR start at 0xC0000000. 256M
  keeps 0x80000000. PCIEXBAR is 0xE0000000 in every run.
- QEMU switches to the 2 GiB low split at a RAM size of 0xB0000000 and above `[K]`.

### 0.2 Tick and first interrupt-dependent step

- The tick is the LAPIC timer: `DCR<-0xB` (divide by 1), `LVT_TIMER<-0x20020` (periodic, vector 0x20),
  `TIMER_ICR<-10000000`, programmed in DXE at ic 538.48 M `[O C2]`. 10 ms if the timer counts at 1 GHz `[I]`.
- First interrupt taken: ic 538659873, vector 0x20. It is the only vector ever delivered; 255 ticks arrive before the
  last serial byte and 32 after `[O C2]`.
- **Nothing up to the final line depends on an interrupt** `[O C9 C20]`. With `-cpu qemu64,apic=off`, zero interrupts
  were delivered and the 177 output bytes were identical. The first step that depends on the tick is keyboard
  input at the prompt: with the tick, one key produced 2798 bytes of menu; without it, 0 bytes in 5 s, with the
  CPU stuck in `HLT`.
- In that run MSR 0x1B read 0x100 (base 0), and the firmware wrote all its LAPIC registers into ordinary RAM at 0-0x3FF
  (found there afterwards: 0xF0=0x10F, 0x300=0xC4687, 0x320=0x20020, 0x380=0x989680) `[O C20]`. It did not detect the
  missing LAPIC.
- Limit: tested only with no disk and one CPU. Whether a disk boot, a BDS countdown or a network driver needs the tick
  earlier was not tested.

### 0.3 PIC, PIT and HPET before the first interrupt

`[O C2 C5 C6 C7 C9]` Same in all five traced runs checked (2G, 6G, `-smp 4`, pflash, Intel vendor).

| device | accesses before the first interrupt | whole boot |
|---|---|---|
| 8259 | exactly two: `OUT 0x21<-0xFF`, `OUT 0xA1<-0xFF` (SEC, ic 70031 and 70050). No ICW, EOI or ELCR access | the same two |
| PIT (0x40-0x43, 0x61) | 0 | 0 |
| HPET (0xFED00000) | 0 | 0 |
| IOAPIC (0xFEC00000) | 0 | 0 |

### 0.4 SMI

- Zero accesses to 0xB2, 0xB3 and 0x630-0x637 (SMI_EN/SMI_STS) in every log that records port I/O, including SMP, pflash (first boot)
  and the reset/shutdown runs `[O C2 C5 C6 C7 C9 C12 C13]`.
- No access to host-bridge SMRAM (0x9D), ESMRAMC (0x9E) or LPC GEN_PMCON (0xA0) `[O C2 C9]`.
- The three `etc/smi/*` fw_cfg files are offered and never read `[O C2]`. An SMM or secure-boot OVMF build would differ `[K]`.

### 0.5 Instructions used on LAPIC, ECAM and flash

`[O C19]` Complete for the three runs. Every form is a register-indirect access with no displacement.

| region | direction | instruction (bytes) |
|---|---|---|
| LAPIC | read 32 | `movl (%rdi),%eax` (8b07), `movl (%rcx),%eax` (8b01) |
| LAPIC | write 32 | `movl %r12d,(%rbx)` (448923), `movl %ebx,(%rsi)` (891e), `movl %ebx,(%r12)` (41891c24, has a SIB byte) |
| ECAM | read 8 / 16 | `movb (%rbx),%sil` (408a33) / `movw (%rbx),%si` (668b33) |
| ECAM | read 32 | `movl` into `%r12d` (448b23, 448b26), `%eax` (8b03, 8b01), `%ebx` (8b1b) |
| ECAM | write 8 | `movb %bl,(%rsi)` (881e), `movb %sil,(%rbx)` (408833) |
| ECAM | write 16 / 32 | `movw %bx,(%rsi)` (66891e) / `movl %eax,(%rdi)` (8907) |
| flash | write 8 | `movb $imm,(%rax)` or `(%rbx)` (c600ii, c603ii); pflash also `movb %cl,(%rax)`, `movb %al,(%rbx)`, `movb %r13b,(%r12)` (45882c24) |
| flash | status read 8 | `movb (%rbx),%al`, `movb (%rax),%dl`, `movb (%rax),%sil` |
| flash | plain reads | many forms: `movzbl`, `movb`, `movq`, `addw mem,reg`, `cmpl $imm,mem`, `cmpq`, `testb`, `rep movsq` |
| PCI MMIO (AHCI) | 32 | `movl (%rbx),%eax`, `movl %edi,(%rbx)` |
| TPM probe | read 8 / 32 | `movb (%rcx),%al` / `movl (%rcx),%eax` |

- LAPIC and ECAM never see immediates, read-modify-write, string or 64-bit accesses `[O C19]`. A decoder for those two
  regions can be limited to opcodes 8A, 8B, 88, 89 with 0x66 and REX `[I]`; guest operating systems will use more `[K]`.
- Flash must be mapped as readable memory. About 1.85 M data reads, plus execution, go through it `[O C2]`.

## 1. I/O ports

`[O C2: runs/base_full.io.txt]` Complete set for the baseline, in order of first touch. `*` = poll-dependent count.

| port | owner | IN | OUT | first ic | values |
|---|---|---|---|---|---|
| 0xCF8 | PCI address | 32b x660* | 32b x1320* | 65233 | saved, written, used, restored on every access |
| 0xCFE | PCI data +2 | 16b x326* | - | 65261 | 0x29C0, host bridge device id |
| 0xCFC | PCI data | 8b x17, 32b x313* | 8b x1, 32b x5 | 65346 | section 3 |
| 0x21, 0xA1 | 8259 | - | 8b x1 each | 70031 | 0xFF |
| 0x70 | RTC index | 8b x185 | 8b x188 | 72078 | the index port is also read |
| 0x71 | RTC data | 8b x184 | 8b x4 | 72091 | section 6 |
| 0x608 | ACPI PM timer | 32b x28363* | - | 523396040 | free-running |
| 0x510 | fw_cfg selector | - | 16b x26 | 523422805 | section 2 |
| 0x511 | fw_cfg data | `rep insb`, 2 x 4 bytes | - | 523423063 | signature, id |
| 0x514, 0x518 | fw_cfg DMA | - | 32b x344 each | 523425047 | high half always 0; low half big-endian |
| 0xCD8 | CPU hotplug | 32b x1 | 32b x4 | 523968431 | section 8 |
| 0xCDD | CPU hotplug | - | 8b x1 | 523968469 | 0 |
| 0xCDC | CPU hotplug | 8b x1 | - | 523968516 | 1 |
| 0xCE0 | CPU hotplug | 32b x1 | - | 523968545 | 0 |
| 0x92 | port 92 | 8b x1 | 8b x1 | 524259598 | in 0x00, out 0x02 |
| 0x3FF | COM1 scratch | 8b x3 | 8b x5 | 587643765 | 0xAA, 0x55 probe |
| 0x3FD | COM1 LSR | 8b x235* | - | 587646568 | 0x60 |
| 0x3FB | COM1 LCR | 8b x5 | 8b x8 | 587646603 | 0x00, 0x80, 0x03, 0x83, 0x03 |
| 0x3F9 | COM1 IER/DLM | 8b x2 | 8b x5 | 587646655 | 0 |
| 0x3FA | COM1 FCR | - | 8b x4 | 587646709 | 0x00 x2, 0x07 x2 |
| 0x3FC | COM1 MCR | 8b x55* | 8b x5 | 587646734 | out 0x00 x4, 0x03 |
| 0x3F8 | COM1 THR/DLL | - | 8b x180 | 587647104 | 3 divisor writes of 0x01, 177 data bytes |
| 0x3FE | COM1 MSR | 8b x50* | - | 588849318 | 0xB0 |
| 0x2FF | COM2 scratch (absent) | 8b x27 | 8b x27 | 589252949 | out 0xAA, 0x55, 0xFF; in 0xFF |
| 0x64 | i8042 | 8b x2300* | 8b x5 | 589653256 | out 0xAD, 0xA7, 0xAA, 0x60, 0xAB |
| 0x60 | i8042 data | 8b x12 | 8b x10 | 590130541 | self-test 0x55, keyboard reset, scancode set 2, LEDs |
| 0x604 | PM1a_CNT | 16b x1 | 16b x1 | 592652935 | in 0, out 1 (SCI_EN) |

- Never touched: 0x80, 0x402, 0xB2, 0xB3, 0xCF9, 0x20, 0xA0, 0x40-0x43, 0x61, 0x4D0/0x4D1, DMA, VGA, 0x600-0x603,
  0x620-0x637, 0xCC0-0xCD7 `[O C2]`.
- KVM showed the same ports in the same first-touch order with the same non-poll counts `[O C10]`.
- With COM1 absent and COM2 present, the console moves to 0x2F8 with the same 177 bytes `[O C9 ablp_noserial]`.

## 2. fw_cfg

### Interface

`[O C2]`

- Selection is always a 16-bit OUT to port 0x510. The DMA SELECT, SKIP and WRITE bits are never used; every DMA control
  word is 0x00000002 (READ).
- By port (`rep insb` from 0x511): only the first 4 bytes of key 0x00 ("QEMU") and key 0x01 (`03 00 00 00`).
- By DMA (OUT32 0x514 <- 0, then OUT32 0x518 <- byte-swapped structure address): everything else, 344 transfers:
  162 of 2 bytes, 94 of 4, 80 of 56, and one each of 964, 40, 6, 31, 312, 4096, 20, 131072.
- With DMA disabled (`-global fw_cfg.dma_enabled=off`, needs `acpi=off`) everything goes through `rep insb` on 0x511 and
  the final line is still reached `[O C8 C9]`.

### Items read, in order

`[O C2: FWCFG_SELECT_SEQ in runs/base_full.sig]` 26 selector writes.

| # | key | item | bytes | how | phase |
|---|---|---|---|---|---|
| 1 | 0x00 | signature | 4 | port | PEI |
| 2 | 0x01 | interface id | 4 | port | PEI |
| 3-10 | 0x19 | file directory, 8 name lookups | entry by entry | DMA | PEI |
| 11 | 0x00 | signature | 4 | DMA | PEI |
| 12 | 0x01 | interface id | 4 | DMA | PEI |
| 13 | 0x19 | directory, includes one 964-byte read | 964 | DMA | PEI |
| 14 | 0x25 | etc/e820 | 40 | DMA | PEI |
| 15 | 0x2B | etc/system-states | 6 | DMA | PEI |
| 16 | 0x0E | boot menu flag | 2 | DMA | PEI |
| 17 | 0x05 | CPU count | 2 | DMA | PEI |
| 18 | 0x26 | etc/smbios/smbios-anchor | 31 | DMA | DXE |
| 19 | 0x27 | etc/smbios/smbios-tables | 312 | DMA | DXE |
| 20-23 | 0x17, 0x08, 0x0B, 0x14 | setup, kernel, initrd, cmdline size | 4 each | DMA | DXE |
| 24 | 0x2C | etc/table-loader | 4096 | DMA | DXE |
| 25 | 0x22 | etc/acpi/rsdp | 20 | DMA | DXE |
| 26 | 0x23 | etc/acpi/tables | 131072 | DMA | DXE |

- Keys 0x17, 0x08, 0x0B, 0x14 are not offered by QEMU without `-kernel`; reads must return zeros, not fail `[O C2]`.
- File keys (0x20 and up) are assigned by QEMU in directory order; the firmware finds them by name `[I]`.
- DXE never re-reads the directory `[O C2]`, so it uses the copy made in step 13 `[I]`.

### Offered but never read

`[O C2]` Keys 0x02 uuid, 0x03 ram_size, 0x04, 0x0D numa, 0x0F max_cpus, 0x8000, 0x8002, 0x8004; files `bios-geometry` (0),
`bootorder` (0 bytes here), `etc/boot-fail-wait` (4), `etc/smi/features-ok` (1), `etc/smi/requested-features` (8),
`etc/smi/supported-features` (8), `etc/tpm/log` (0), `genroms/kvmvapic.bin` (9216). 15 files in total.

### What is learned from it

- RAM map: `etc/e820` only, 20-byte entries (u64 base, u64 length, u32 type). Not from CMOS, not from key 0x03 `[O C2 C6]`.
- ACPI: 19 loader commands of 128 bytes: 2 ALLOCATE, 9 ADD_POINTER, 8 ADD_CHECKSUM, 0 WRITE_POINTER. Tables: FACS, DSDT
  (8332 bytes), FACP, APIC, HPET, MCFG, WAET, RSDT; RSDP revision 0 `[O C2 tloader.py]`.
- With `acpi=off` those files disappear and the firmware does 23 selects `[O C9]`.
- SMBIOS: a 31-byte `_SM_` 2.8 anchor and types 1, 3, 4, 16, 17, 19, 32, 127 `[O C2]`.
- No `RSD PTR ` or `_SM_` exists below 1 MiB at the end; the RSDP is in high RAM at 0x7FE6B000 `[O C14]`. A guest must
  find it through the UEFI configuration table `[I]`.

## 3. PCI

- SEC and PEI use CF8/CFC from ic 65233 to about 528.3 M. PEI writes PCIEXBAR, and from ic about 528.455 M only
  ECAM at 0xE0000000 is used: 3120 reads, 225 writes, sizes 8/16/32, bus 0 only `[O C2]`.
- The platform is identified by the host bridge device id alone (0x29C0), re-read before PEI PM-timer reads `[O C2]`.
- Probed: bus 0, function 0 of devices 0-31, plus functions 1-7 of device 0x1F. Absent functions return 0xFFFFFFFF.
  Present: 00:00.0 8086:29C0, 00:1f.0 8086:2918, 00:1f.2 8086:2922, 00:1f.3 8086:2930, subsystem 1AF4:1100 `[O C2]`.

Config writes in order `[O C2]`:

1. 00:1f.0 0x40 `<- 0x00000601` (PMBASE 0x600; read 0x1 before), then 0x44 `<- 0x80` (ACPI enable). SEC, the first
   device writes of the boot.
2. 00:1f.0 0xF0 `<- 0xFED1C001` (RCBA; the region itself is never accessed). PEI.
3. 00:00.0 0x60 `<- 0`, 0x64 `<- 0`, 0x60 `<- 0xE0000001` (PCIEXBAR, 256 MiB). PEI.
4. DXE, every present function, three passes: COMMAND `<- 0`, BARs `<- 0xFFFFFFFF` then restored, ROM `<- 0xFFFFFFFE`.
5. 00:1f.3 0x20 `<- 0x6000`; 00:1f.2 0x20 `<- 0x6040`; 00:1f.2 0x24 `<- 0x80000000`.
6. COMMAND `<- 0x27`, `0x10` (probe), `0x3`, `0x7`; INTERRUPT_LINE `<- 0xFF`.
7. 00:1f.0 PIRQ: 0x60, 0x61 `<- 0x0A`; 0x62, 0x63 `<- 0x0B`; 0x68, 0x69 `<- 0x0A`; 0x6A, 0x6B `<- 0x0B`.
   INTERRUPT_LINE `<- 0x0A` for 1f.2 and 1f.3.

Never accessed: PAM (0x90-0x96), TOLUD, any LPC register outside 0x40, 0x44, 0x60-0x6B, 0xF0 and the standard header `[O C2]`.

## 4. MMIO

`[O C2]`

| region | accesses | sizes |
|---|---|---|
| LAPIC 0xFEE00000 | 63 reads, 326 writes (287 are EOI) | 4 |
| ECAM 0xE0000000 | 3120 reads, 225 writes | 1, 2, 4 |
| TPM 0xFED40000 (absent) | 6 reads: offset 0x00 (1 byte), 0x30, 0x14, twice; all returned 0 | 1, 4 |
| AHCI BAR5 | 130 reads, 49 writes; 6 ports reset and polled, no drive | 4 |
| flash | about 1.85 M reads, 4 writes | 1-8 |

No data access to 0xA0000-0xFFFFF, the IOAPIC, the HPET or RCBA.

LAPIC writes on the boot CPU, in order `[O C2]`:

- SEC: SVR `0x1FF`; LVT_TIMER `0x20005`; TIMER_ICR `0xFFFFFFFF`; LVT_TIMER `0x30005`.
- PEI: SVR `0x10F`; LINT0 `0x700`; LINT1 `0x400`; two INIT+SIPI pairs.
- DXE CPU driver: the same three registers again; two INIT+SIPI pairs.
- DXE timer driver: LVT_TIMER `0x30005`; DCR `0xB`; LVT_TIMER `0x20020`; TIMER_ICR `0x989680`; LVT_TIMER `0x20020`; then EOI
  per tick.

Registers read: ID, SVR, LINT0, LINT1, TIMER_ICR, DCR, LVT_TIMER, ICR. The current-count register is never read.

## 5. Interrupts and timers

See 0.2 and 0.3. In addition:

- Delays use 32-bit reads of the ACPI PM timer at 0x608: 28363 reads in 39 episodes, about 250 ms of requested delay in
  one boot. 16159 reads under KVM `[O C2 C10]`. The counter must advance at 3.579545 MHz `[K]`.
- RDTSC runs once. No timer calibration was seen `[O C2]`.
- No RTC interrupt is enabled; register B is never written `[O C2]`.
- The boot CPU's first HLT is at ic 684417621, after the last serial byte; earlier waits are polling with PAUSE `[O C2]`.

## 6. CMOS / RTC

`[O C2: runs/base_full.cmos.txt]`

| index | reads | writes |
|---|---|---|
| 0x0F | 2 (0x00) | `0x00` |
| 0x0A | 18 (0x26) | `0x26` |
| 0x0B | 18 (0x02: 24 h, BCD) | none |
| 0x0C | 2 | none |
| 0x0D | 36 (0x80) | `0x00` |
| 0x00, 0x02, 0x04 | 17 each | none |
| 0x07, 0x08, 0x09 | 18 each | none |
| 0x01, 0x03, 0x05 | 1 each | none |
| 0x32 | none | `0x20` |

All but 0x0F are addressed with bit 7 set (0x8A and so on). The memory-size registers 0x34, 0x35, 0x5B-0x5D are never read.

## 7. CPU side

### Leaving real mode

`[O C2: runs/base_full.cr.txt, base_full.misc.txt]` Reset at F000:FFF0; `lgdt`; ic 18 CR0 `<- 0x33`; `ljmp 0x10:0xFFFFFE8F`;
CR4 `<- 0x640`; CPUID 0, 0x80000000, 0x8000001F; page tables built at 0x800000; CR3 `<- 0x800000`; CR4 `<- 0x660`; EFER
`<- 0x100`; CR0 `<- 0x80000033`; `ljmp 0x38:0xFFFFF6F8` into 64-bit mode at ic 27272. SEC then decompresses until ic 523.37 M
(76 percent of the boot) with no device access.

### Paging

- Early tables: identity map of 4 GiB with 2048 x 2 MiB pages, no 1 GiB pages on either CPU model `[O C16]`.
- Final tables with 1 GiB support: 1022 x 1 GiB, 1016 x 2 MiB, 4096 x 4 KiB, covering 1 TiB (the 40-bit space) `[O C4]`.
- Without it (`qemu64`): 524280 x 2 MiB; 864.8 M instructions to the final line instead of 684.4 M `[O C9 C17]`.
- Write-protect, NX and read-only pages are used in the final tables (EFER 0xD00, CR0 0x80010033). LA57 stays off `[O C2 C4]`.

### MSRs

`[O C2: runs/base_full.msr.txt]` Complete list, TCG:

| MSR | reads | writes |
|---|---|---|
| 0xC0000080 EFER | 392 | `0x100`, `0xD00` |
| 0x1B APIC_BASE | 757 (0xFEE00900) | none, so x2APIC is never enabled |
| 0x2FF MTRR_DEF_TYPE | 359 | `0x806`, `0x6`, `0xC06`, `0x406` |
| 0xFE MTRRCAP | 1050 (0x508) | none |
| 0x200-0x20F variable MTRRs | 354 each | 0: `0x80000000`/`0xFF80000800`; 1: `0xC000000000`/`0xE000000800`; rest 0 |
| 0x250, 0x258, 0x259, 0x268-0x26F fixed MTRRs | 8-9 each | `0x0606060606060606`; 0x259 and 0x268-0x26F then `0` |

Intel vendor adds reads of 0x17 and moves MTRR 1 to `0x800000000`/`0xF800000800` `[O C9]`.

### CPUID

`[O C2]` Leaf 0 (1843 times), 1 (1464), 0x80000000 (1454), 0x8000001F (704), 0x80000001 (397), 0x80000008 (352), 7.0 (351),
0xB.0 (20). Leaves 0x40000000, 0xD, 4, 0x15 and 0x16 are not queried. Each is a VM exit under SVM or VMX `[K]`.

### Other instructions

`[O C2]` WBINVD x9, RDTSC x1, RDRAND (at least 8; my log stopped at 8), FXSAVE/FXRSTOR in the timer handler. No XSETBV,
SYSCALL or VMMCALL was seen. The boot also completes with RDRAND off and with NX off `[O C8]`.

### Not obtained

MSR and CPUID traffic under KVM was **not observed**: the kernel tracepoints need root. A real CPU model may take
vendor paths not listed here. TCG runs with `EPYC` and `Skylake-Client-v4` gave the same list, plus 0x17 on Intel `[O C9]`.

## 8. Application processors

`[O C5]`

- Count: fw_cfg key 0x05, then the hotplug block: `OUT 0xCD8<-0` twice, `OUT 0xCDD<-0`, `IN 0xCD8` (0), then for each CPU n:
  `OUT 0xCD8<-n`, `IN 0xCE0` returns n (for n>0), `IN 0xCDC` bit 0 = enabled. It stops when 0xCE0 returns 0.
- Wakeup: `ICR_HI<-0`, `ICR_LO<-0xC4500` (INIT, all excluding self), 10 ms PM-timer delay (measured 10.00-10.08 ms), then
  `ICR_LO<-0xC469F` in PEI (start 0x9F000) or `0xC4687` in DXE (start 0x87000). Always xAPIC MMIO. Never a targeted IPI.
- SIPIs per wakeup: one with AuthenticAMD, two with GenuineIntel.
- Wakeups per boot: 9 with four CPUs (5 PEI, 4 DXE), 4 with one CPU. Broadcasts are sent even when there is no AP `[O C2 C5]`.
- Each AP: real mode, `lgdt`, 32-bit, long mode, then SVR `0x10F`, LINT0/LINT1 set then masked, timer masked, full MTRR
  copy with WBINVD, then `HLT` with interrupts off. No port I/O, no interrupts, about 75,000 instructions, 9 HLTs. INIT
  must wake it from that HLT each time.

## 9. Memory

`[O C6: etc/e820 dumps]`

| -m | type 1 (RAM) entries, base + length |
|---|---|
| 256M | 0 + 0x10000000 |
| 2G | 0 + 0x80000000 |
| 2560M | 0 + 0xA0000000 |
| 3G | 0 + 0x80000000; 0x100000000 + 0x40000000 |
| 6G | 0 + 0x80000000; 0x100000000 + 0x100000000 |

- With an AMD vendor string QEMU also lists 0xFD00000000 + 0x300000000 as type 2; with Intel it does not `[O C2 C9]`.
- 6G changes only the e820 file (60 bytes), the SMBIOS tables (345 bytes) and key 0x03. Ports, MSR values, config
  writes and CMOS use are the same `[O C6]`.
- 48M still reaches the final line. 32M exits silently, 16M and 24M print a #UD dump on COM1 `[O C8]`.

## 10. Variable store

### `-bios`

- Four ignored byte writes: `0x50` then `0x70` at 0xFFC00010 (ic 528.59 M) and at 0xFFC84010 (ic 639.2 M). Nothing else is
  written to flash `[O C2]`.
- The store is then a RAM copy of the VARS volume at 0x7FEF4000 (32 variable records) `[O C14]`. It is lost at power-off `[I]`.

### pflash pair

`[O C7]`

- VARS at 0xFFC00000-0xFFC83FFF, CODE at 0xFFC84000-0xFFFFFFFF.
- VARS probe at offset 0x10: `W 0x50`, `W 0x70`, read 0x00, `W 0x10`, `W 0x8D` (same byte back), `W 0x70`, read 0x80, `W 0xFF`.
- CODE probe: the same commands; status reads 0x90 because the device is read-only.
- Programming is one byte at a time: `0x10`, then the data byte, with `0xFF` after each buffer. First boot: 5572 bytes
  programmed, 11249 byte writes. Second boot: 3412 bytes, 6889 writes.
- No erase (0x20/0xD0) and no buffered program (0xE8) was seen. A fuller store will need erase `[I]`.

## 11. Ablation

`[O C8 C9]` "Yes" = final line reached with identical 177 bytes.

| configuration | reaches the end | difference |
|---|---|---|
| `hpet=off`, `pit=off`, `smm=off`, `vmport=off`, `usb=off` (each) | yes | none seen (`vmport`, `usb` checked untraced only) |
| `pic=off` | yes | the two mask writes hit unassigned ports |
| `i8042=off` | yes | 0x60/0x64 read 0xFF, no writes to them |
| `acpi=off` | yes | no ACPI files; PM timer, PM1a_CNT and hotplug block still present and used |
| `sata=off`, `smbus=off` (each) | yes | function and its BARs absent |
| all ten off | yes | only 00:00.0 and 00:1f.0 remain |
| `-cpu max,x2apic=off` | yes | none |
| `-cpu qemu64` | yes | no 1 GiB pages |
| all ten off + `-cpu qemu64`, also with `-m 48M` or `-smp 4` | yes | sum of the above |
| `-cpu qemu64,apic=off` | yes | no interrupts; prompt ignores keys (0.2) |
| `-serial none` | same idle state, no text | `[O C15]` |

Smallest machine that reached the line: all ten options off, `-cpu qemu64 -m 48M -smp 1`, one UART. It still had the host
bridge with PCIEXBAR, the LPC bridge, the ICH9 ACPI block (PM timer, PM1a_CNT, CPU hotplug), fw_cfg, RTC, LAPIC and flash.
QEMU cannot remove those, so whether the firmware needs each one was not tested.

## 12. Serial output and timing

177 bytes `[O C1]`; `ESC` is 0x1B, and the spaces between sequences are not in the stream:

```
ESC[2J ESC[001;001H ESC[=3h ESC[2J ESC[001;001H ESC[2J ESC[001;001H ESC[8;056;240t ESC[2J ESC[001;001H
BdsDxe: No bootable option or device was found.\r\n
BdsDxe: Press any key to enter the Boot Manager Menu.\r\n
```

| measurement | value |
|---|---|
| instructions to the last byte | 684.4 M (`max`), 864.8 M (`qemu64`) `[O C2 C9]` |
| TCG wall clock: first byte / final line | 0.88-0.93 s / 1.22-1.28 s `[O C11]` |
| KVM `-cpu host` wall clock | 0.25-0.26 s / 0.475-0.488 s `[O C11]` |
| `-smp 4` final line | TCG 1.36 s, KVM 0.54 s `[O C11]` |

Times include QEMU start-up.

## 13. Reset

- Monitor `system_reset`: the CPU restarts at the reset vector and the second boot repeats the first. PMBASE reads 0x1 and
  ACPI_CNTL reads 0x00 again, so device state must return to power-on values `[O C12]`.
- Firmware cold reset: `OUT8 0xCF9<-0x06` `[O C13]`.
- Firmware warm reset: `OUT8 0x64<-0xFE`. With `i8042=off` nothing happens and the firmware spins; no fallback was seen `[O C13]`.
- Firmware shutdown: `OUT16 0x604<-0x0001`, then `OUT16 0x604<-0x2001` `[O C13]`.

## Limits

- One firmware build, one QEMU version. Addresses in high RAM move with memory size and CPU model.
- No boot disk, NIC or display was attached, so those drivers never ran (except the idle AHCI controller).
- LAPIC accesses were observed under TCG only; under KVM the LAPIC is in the kernel and was not visible.

## Trace event list

The `events.txt` used by C2, C3 and C10. C3 needs nothing else, so it can be repeated without the TCG plugin:

```
cpu_in
cpu_out
fw_cfg_*
pci_cfg_read
pci_cfg_write
pci_update_mappings_*
apic_*
cpu_set_apic_base
cpu_get_apic_base
pic_*
x86_gsi_interrupt
x86_pic_interrupt
ioapic_*
pit_*
hpet_*
mc146818_rtc_*
pflash_*
port92_*
pckbd_*
serial_*
ich9_cc_*
tco_*
acpi_gpe_*
acpi_pci_*
memory_region_ops_read
memory_region_ops_write
cpu_reset
runstate_set
qemu_system_shutdown_request
qemu_system_powerdown_request
```
