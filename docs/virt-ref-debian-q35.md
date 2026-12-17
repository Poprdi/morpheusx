# Smallest q35-compatible machine that boots an unmodified Debian cloud image

Directory: `/tmp/claude-1000/s/395649126447/scratchpad/debian-q35/` (called BASE below; BASE is on /tmp, copy it if you want to keep it).

**How to read the marks.** OBSERVED = seen in a run here; the run name in brackets is a directory `BASE/logs/<run>/` holding `cmdline.txt` (exact QEMU command), `serial.log`, `result.json`, and where a dump was taken `guest/q35dump/` (dmesg, lspci, interrupts, iomem, ACPI tables, CPUID...). INFERRED = reasoning or general knowledge of QEMU, OVMF or Linux, not tested here. All runs in one line each: `BASE/logs/table.txt`.

Host: Ryzen 7 5800X, Linux 7.2.14-arch1-1, QEMU 11.1.3, `/usr/share/edk2/x64/OVMF.4m.fd` (edk2-ovmf 202608) through `-bios`.
Guest: `debian-13-genericcloud-amd64.qcow2` (trixie "latest", file dated 2026-12-09, SHA512 checked against the published SHA512SUMS), kernel `6.12.121+deb13-cloud-amd64`. Converted to raw, always booted with `snapshot=on`; the raw copy's sha256 was still unchanged at the end.

Most runs were made once, and batches ran 2-5 VMs in parallel. Treat times as +-2 s and single-run results as single samples.

## 1. What would stop or surprise a small hypervisor

1. **A working PIT is mandatory when there are no KVM paravirt interfaces and no HPET.** With both off the kernel panics: `..MP-BIOS bug: 8254 timer not connected to IO-APIC`, then `Kernel panic - not syncing: IO-APIC + timer doesn't work!` OBSERVED [k-hpet-pit-off, k-hpet-pit-off-notscd]. It needs channel 0 on IOAPIC pin 2 (the MADT override), channel 2, and port 0x61 (gate and OUT2). Port 0x61 was read 5509 times in one traced boot; OBSERVED [t-min-trace]. Port 0x61 is missing from the planned device list.
2. **Slow exits break TSC calibration.** With every device access traced (slow userspace exits), PIT calibration failed in 3 of 3 no-paravirt boots. In one, PM-timer calibration failed too: `tsc: HPET/PMTIMER calibration failed`, `Marking TSC unstable due to could not calculate TSC khz`, clocksource `acpi_pm`. It still reached login. OBSERVED [t-min-trace, t-min-reboot-trace, t-min-notscd-trace]. That exit latency is the cause is INFERRED.
3. **Hide AVX whenever you hide XSAVE.** Hiding XSAVE alone gives 5 kernel oopses; hiding both is clean (section 4).
4. **The ICH9 LPC function 00:1f.0 and its PM block are used, and are not on the planned list.** The firmware's first PCI accesses read the host bridge device ID (0x29c0) and then program 00:1f.0. OBSERVED [t-min-trace], details in section 8. QEMU cannot remove this function, so "boots without it" was not testable.
5. **PCI config ports 0xCF8/0xCFC are needed as well as ECAM.** OVMF turns ECAM on by writing PCIEXBAR through them. GRUB then made 41,043 config reads over 8,199 functions, all through the ports, and Linux used the ports for everything but 1 of 9,047 accesses. OBSERVED [t-min-trace]
6. **BARs land at 56 TiB.** Each virtio device's 64-bit BAR is at 0x380000000000 and up, even with 2 GiB RAM (section 7). The nested page tables and MMIO decoder must handle that.
7. **x2APIC is decided by the hypervisor signature.** Without "KVMKVMKVM" Linux refuses x2APIC and uses xAPIC MMIO, even with the x2APIC CPUID bit set (section 5).
8. **The firmware writes to the guest disk.** Under `-bios` (no variable store) OVMF created a 1689-byte `/NvVars` on the EFI system partition. OBSERVED [b1-baseline-dump]. Always boot a throwaway copy.
9. **A cloud-init seed without a network card costs 2 minutes**, from `systemd-networkd-wait-online` (section 3).
10. **The stock kernel has no KCOV and no KASAN.** syzkaller needs a custom kernel (section 11).

## 2. Minimal machine

Smallest configuration that reached `login:`, OBSERVED [m-min-noseed], login at 9.7 s:

```
qemu-system-x86_64 \
 -machine q35,accel=kvm,hpet=off,i8042=off,smm=off,vmport=off,sata=off,smbus=off \
 -cpu host,kvm=off,-xsave,-xsaveopt,-xsavec,-xsaves,-xgetbv1,-xsaveerptr,-avx,-avx2,-fma,-f16c,-vaes,-vpclmulqdq,-pku \
 -m 2G -smp 1 -nodefaults -bios /usr/share/edk2/x64/OVMF.4m.fd \
 -display none -serial file:serial.log -no-reboot \
 -drive if=none,id=d0,format=raw,file=debian-13-genericcloud-amd64.raw,snapshot=on \
 -device virtio-blk-pci,drive=d0,disable-legacy=on
```

(The runner also added a QMP socket.) With the seed disk it logs in at 11.7 s with 0 failed units and no warnings of note [m-min]. It also works with `-tsc-deadline,-x2apic,-hypervisor,-pdpe1gb,-rdtscp,-invtsc` on top [m-min-bare], with INTx only [m-min-novec], 4 CPUs [m-min-smp4], 6 GiB [m-min-6g], and virtio-net [n-min-net].

| Part | Needed for login? | Mark |
|---|---|---|
| virtio-blk-pci (modern only) | yes, it is the boot disk | OBSERVED used; trivially required |
| 16550 at 0x3f8, GSI 4 edge | yes, to see the prompt; about 1120 interrupts per boot | OBSERVED used |
| PIT + port 0x61 | yes, if no HPET and no paravirt clock | OBSERVED |
| HPET | no | OBSERVED [a-hpet-off, k-hpet-off, m-min] |
| PIT and HPET both absent | only with KVM paravirt clock | OBSERVED boots [a-all8-off], panics without paravirt |
| 8259 PIC | no, but without it Linux also ignores the PIT; tested only with HPET present | OBSERVED [a-pic-off-split, k-pic-off-split] |
| i8042, SMM, vmport, AHCI, SMBus, USB | no | OBSERVED [a-*-off, m-min] |
| virtio-net | no | OBSERVED |
| cloud-init seed | no (but then nobody can log in) | OBSERVED [b0-baseline-noseed] |
| MSI-X | no, INTx works | OBSERVED [b-novec, m-min-novec] |
| PCI hotplug ports 0xcc0-0xcd7 | no | OBSERVED [m-min-nopcihp] |
| ACPI tables | not for login on 1 CPU; without them XT-PIC is used, SMP is disabled and power-off fails | OBSERVED [m-min-acpi-off] |
| LAPIC, IOAPIC, RTC, PM timer, fw_cfg, host bridge, LPC 00:1f.0, port 0xcf9 | all are used; q35 has no switch to remove them | OBSERVED used; necessity INFERRED |

`pic=off` with the default in-kernel irqchip changed nothing in the guest; it only works with `kernel-irqchip=split`. `a-pic-off` and the PIC part of `a-all8-off` are therefore not evidence of a PIC-less boot.
`fw_cfg.dma_enabled=off` cannot be tested: QEMU itself asserts [m-min-nofwcfgdma].

## 3. Boot chain and time to login (questions 1, 2)

Chain, each step checked by deleting a file from a throwaway copy:
OVMF BDS -> `\EFI\BOOT\BOOTX64.EFI` (shim; without it: "No bootable option") [ko1] -> `\EFI\BOOT\grubx64.efi` (without it shim fails "Not Found") [ko2] -> `\EFI\debian\grub.cfg` (without it: `grub>` prompt) [ko3] -> `/boot/grub/grub.cfg` on the ext4 root -> kernel and initrd through the EFI stub. The other files in `\EFI\debian` are not used [ko4 logs in without them]. OBSERVED.

Serial works with no configuration: GRUB, kernel and getty all use ttyS0 at 115200. OBSERVED. Command line:
`BOOT_IMAGE=/boot/vmlinuz-6.12.121+deb13-cloud-amd64 root=PARTUUID=f9065ed7-... ro console=tty0 console=ttyS0,115200 earlyprintk=ttyS0,115200 consoleblank=0`

| Setup | Login | Notes |
|---|---|---|
| baseline, no seed | 8.8 s | cloud-init off; `ssh.service` fails (no host keys); no password or key is set, so nobody can log in (INFERRED) |
| minimal, no seed | 9.7 s | same |
| seed, no NIC | 129.4 s | `systemd-networkd-wait-online` times out after 2 min [b1-baseline-dump]; disabling network config in cloud-init does not help, 129.9 s [t-nonet] |
| seed, no NIC, netplan dummy device with a static address | 10.6 s alone, 8.9-13.7 s over 61 batch runs | 0 failed units [t-dummy]; fastest reproducible setup that runs our commands |
| seed + virtio-net user network | 12.5 s | 0 failed units [t-usernet] |
| TCG, `-cpu max` | 83-85 s | [t-tcg-*] |

Baseline stages without seed: firmware boot option 0.56 s, GRUB loads kernel 1.86 s, first kernel line 2.11 s, /init 3.12 s, systemd 3.93 s, login 8.79 s. OBSERVED

## 4. XSAVE and AVX hidden (question 3)

| CPU flags removed | Result |
|---|---|
| `-xsave` only | reaches login, but 5 `Oops: invalid opcode` in `aesni_intel` AVX code (`aes_ctr_enc_128_avx_by8` and others, from crypto self-tests) and 2 FPU warnings; kernel tainted. QEMU gives no warning and leaves the AVX bit set [c-noxsave] |
| `-xsave,-avx` | clean, even with AVX2, FMA, F16C, VAES still visible [x-xsave-avx] |
| `-avx` only (XSAVE kept) | clean [c-noavx, x-avx-only-hidden] |
| the full set in section 2 | clean with and without paravirt [c-noxsave-full, x-xsave-avxfam-kvmoff, m-min] |

All OBSERVED. With XSAVE hidden the kernel says `x86/fpu: x87 FPU will use FXSAVE`. Userspace had no failures: systemd, cloud-init, Python, OpenSSL and an SSH session all worked [n-min-net].
Minimum safe set is `-xsave,-avx`; the full set is recommended because other software may test AVX2 or FMA bits alone (INFERRED).
Removing x2APIC, TSC-deadline, 1 GiB pages, RDTSCP or the hypervisor bit did not stop the boot. PCID is not exposed on this host, so that run proves nothing. OBSERVED [c-no-*, c-nohv]

## 5. Clocks, timers, APIC mode, with and without paravirt (question 3)

| Guest sees | Clocksource | TSC frequency from | Timer (`clockevent0`) | APIC |
|---|---|---|---|---|
| KVM signature + features (baseline) | kvm-clock | KVM | lapic-deadline | x2APIC (APIC_BASE 0xfee00d00) |
| KVM signature, every feature bit off [c-nopv] | tsc | PIT | lapic-deadline | x2APIC |
| hypervisor bit set, leaf 0x40000000 all zero [c-kvm-off] | tsc | PIT | lapic-deadline | xAPIC (0xfee00900) |
| hypervisor bit set, unknown signature "TCGTCGTCGTCG" [t-tcg-poweroff; TCG, not KVM] | tsc | PIT | lapic | xAPIC |
| hypervisor bit clear [c-nohv, c-kvmoff-nohv] | tsc | PIT, or HPET reference in one run | lapic-deadline | xAPIC |
| baseline + `invtsc` [c-invtsc-on] | tsc, preferred over kvm-clock | KVM | lapic-deadline | x2APIC |

All OBSERVED. Gap: an unknown non-zero signature was seen only under TCG; under KVM the unknown case was an all-zero leaf.

**No paravirt, unknown hypervisor: messages.** `Booting paravirtualized kernel on bare hardware`; `x2apic: IRQ remapping doesn't support X2APIC mode`; `tsc: Fast TSC calibration using PIT`; about 1 s later `tsc: Refined TSC clocksource calibration: 3800.06 MHz` and a switch from `tsc-early` to `tsc`. No oops, no `WARNING`, 0 failed units. OBSERVED [c-kvm-off, m-min]. systemd still reports "qemu", from DMI strings (source INFERRED).

**Calibration is not deterministic.** Of 37 untraced no-paravirt boots with PIT and PIC present: 32 used the fast PIT method, 2 the slow PIT method, 3 failed on the PIT and used a reference timer (PM timer twice, HPET once). First results were 3799.6-3800.4 MHz; 36 later refined to 3800.05-3800.11 MHz (the `acpi=off` run never refined). OBSERVED. So the ACPI PM timer is a real fallback and must count accurately.

**HPET / PIT matrix, no paravirt** (OBSERVED):

| HPET | PIT | Clocksource | Timer | Broadcast timer | Result |
|---|---|---|---|---|---|
| on | on | tsc | lapic-deadline | hpet | clean [c-kvm-off] |
| off | on | tsc (also acpi_pm) | lapic-deadline | none | clean [k-hpet-off, m-min] |
| off | on, no TSC-deadline | tsc | lapic | pit | clean [k-hpet-off-notscd, m-min-notscd] |
| on | off | **hpet** | lapic-deadline | hpet | TSC measured 3697 instead of 3800 MHz, then marked unstable by the watchdog [k-pit-off; same without TSC-deadline] |
| off | off | - | - | - | **panic** [k-hpet-pit-off, also without TSC-deadline] |

With paravirt on, HPET off, PIT off and both off all boot on kvm-clock and lapic-deadline. [a-hpet-off, a-pit-off, a-all8-off]

When fast calibration works and TSC-deadline exists, IRQ 0 is never set up; otherwise the kernel tests IRQ 0 on IOAPIC pin 2 at boot. OBSERVED (compare /proc/interrupts of m-min with m-min-notscd and m-min-novec). Implement it in all cases.
On AMD, Linux has no CPUID leaf for the TSC frequency outside hypervisor interfaces, so a KVM- or VMware-style frequency report is the likely way to avoid PIT dependence. INFERRED, untested.

## 6. Interrupts per device (question 5)

| Device | Default | With `vectors=0` |
|---|---|---|
| virtio-blk 00:01.0 | MSI-X: config + 1 queue vector per CPU | IOAPIC GSI 21, level (link GSIF) |
| virtio-blk seed 00:02.0 | MSI-X, same layout | GSI 22, level (GSIG) |
| virtio-net 00:03.0 | MSI-X: config, input, output | not run; lspci shows pin A routed to GSI 23 |
| ttyS0 | IOAPIC 4, edge | same |
| rtc0 | IOAPIC 8, edge (0 interrupts) | same |
| ACPI SCI | IOAPIC 9, level | same |
| PIT | IOAPIC 2 for IRQ 0, edge, only when needed | same |
| AHCI (baseline only) | MSI | same |
| i8042 (baseline only) | IOAPIC 1 and 12, edge | same |

OBSERVED [b2-baseline-fast, m-min, n-min-net, m-min-smp4, b-novec, m-min-novec]. MSI-X table is in BAR1 (4 KiB, 32-bit); the virtio registers are in BAR4 (16 KiB, 64-bit prefetchable); MSI-X capability at 0x98. Linux switches all PIRQ routing registers off (writes 0x8a/0x8b to 00:1f.0 0x60-0x63 and 0x68-0x6b) when it uses the IOAPIC. OBSERVED [t-min-trace]

## 7. Memory map, PCI windows, RAM size (questions 4, 8)

Host-bridge `_CRS`, decoded from the raw DSDT with `scripts/crs-decode.py` and matched by Linux's `root bus resource` lines. Identical at 2 GiB and 6 GiB. OBSERVED [m-min, m-min-6g, b-6g]

| Window | Range |
|---|---|
| bus | 00-ff |
| I/O | 0x0000-0x0cf7, 0x0d00-0xffff |
| legacy video | 0x000a0000-0x000bffff |
| 32-bit | 0x80000000-0xdfffffff |
| 32-bit | 0xf0000000-0xfebfffff |
| 64-bit | 0x380000000000-0x3807ffffffff (32 GiB) |
| ECAM (reserved in a separate device, not a window) | 0xe0000000-0xefffffff |

**BARs at `-m 6G`, minimal machine:** 00:01.0 BAR1 0x80001000, BAR4 0x380000000000; 00:02.0 BAR1 0x80000000, BAR4 0x380000004000. Linux kept the firmware's addresses. OBSERVED [m-min-6g, t-min-trace]

**The 64-bit window follows the guest's physical address width.** 48 bits (KVM): 0x380000000000. 40 bits (TCG): 0xc000000000, with BAR4 there too. Both OBSERVED [m-min, t-tcg-poweroff]; that address width is the cause is INFERRED, since KVM and TCG differ in other ways. If right, reporting 40 bits brings BARs down to 768 GiB.

RAM at 6 GiB: low RAM to 0x7fffffff, high RAM 0x100000000-0x1ffffffff; reserved 0xe0000000-0xefffffff, 0xfeffc000-0xfeffffff and 0xfd00000000-0xffffffffff. OBSERVED. The last range matches the AMD HyperTransport hole (INFERRED).

Smallest RAM: no seed, 200 MiB works and 196 fails [mem-200M-noseed, mem-196M-noseed]. With seed, 208 works and 200 fails, with AppArmor failing to load at 208 and 224 [mem-*]. Failures are in the EFI stub (`Failed to load initrd`, `Failed to decompress kernel`) or GRUB (`out of memory` at 96). 256 MiB is the smallest size with no failed unit on both machines; use 512 MiB or more. OBSERVED

## 8. What firmware and kernel touch (minimal machine)

From a full trace of device accesses [t-min-trace], `trace-summary.txt` and `pci-config-writes.txt`. The LAPIC stays in the kernel and is not in the trace; MSR accesses were not captured at all. OBSERVED unless marked.

Firmware, in order:
1. reads 00:00.0 device ID through 0xCF8/0xCFC: 0x29c0
2. 00:1f.0 reg 0x40 (PMBASE) <- 0x601, reg 0x44 (ACPI_CNTL) <- 0x80: PM block at I/O 0x600
3. reads the PM timer at 0x608 from here on (3138 reads in this phase; for delays, INFERRED)
4. 00:1f.0 reg 0xf0 (RCBA) <- 0xfed1c001
5. 00:00.0 reg 0x60 (PCIEXBAR) <- 0xe0000001: ECAM on at 0xe0000000; ECAM used from here
6. PIRQ registers 0x60-0x63, 0x68-0x6b <- 10, 10, 11, 11 (twice)
7. sets SCI_EN: 0x604 <- 1

fw_cfg: I/O 0x510/0x511 plus DMA at 0x514/0x518 (344 DMA requests). Items read: signature, id, CPU count, boot menu, kernel/initrd/cmdline/setup sizes, file directory, `etc/e820`, `etc/acpi/rsdp`, `etc/acpi/tables`, `etc/table-loader`, `etc/smbios/smbios-anchor`, `etc/smbios/smbios-tables`, `etc/system-states`. CMOS is read for the clock and status registers, not for memory size.

Other ports touched: CPU hotplug block 0xcd8-0xce3 (firmware and Linux); 0x92; 0x60/0x64 even with i8042 off; COM2-COM4 probes; 0x80; GPE0 0x620-0x62f. QEMU has nothing behind 0x60, 0x64, 0x92 (minimal machine) or the COM2-4 ports, and the guest coped.

Device accesses per phase: firmware 11,624; bootloader 94,283; kernel before /init 77,323; userspace to login 46,379. The serial port is most of the kernel and userspace share.

**ACPI tables** (raw and decoded in `BASE/acpi/`), bytes. OBSERVED

| Table | Baseline | Minimal | Minimal, 4 CPUs |
|---|---|---|---|
| FACP | 244 | 244 | 244 |
| APIC | 120 | 120 | 144 |
| MCFG | 60 | 60 | 60 |
| WAET | 40 | 40 | 40 |
| FACS | 64 | 64 | 64 |
| HPET | 56 | absent | absent |
| DSDT | 8366 | 8098 (7658 without PCI hotplug) | 8353 |

Key FADT fields, minimal: SCI 9; PM1a event 0x600, control 0x604, timer 0x608 (24-bit), GPE0 0x620 (16 bytes); reset register I/O 0xcf9 value 0x0f; SMI_CMD 0 (0xb2 in baseline); boot flags 0 (8042 bit set in baseline). MADT: IOAPIC 0xfec00000, GSI 0-23, IRQ0 -> GSI 2, IRQs 5/9/10/11 level active-high. `iasl` is not installed; decoding was done with `scripts/acpi-decode.py`.

## 9. Four CPUs (question 6)

Works on the minimal machine: `.... node #0, CPUs: #1 #2 #3`, `smp: Brought up 1 node, 4 CPUs`. No TSC sync or warp message in any 4-CPU run; clocksource stays `tsc`. Bring-up took about 240 ms without paravirt and 4 ms with it. Each virtio-blk gets 4 queue vectors. OBSERVED [m-min-smp4, m-min-smp4-notscd, b-smp4]. The time difference is probably INIT/SIPI delays and slower cross-checks (INFERRED). With `acpi=off`, SMP is disabled.

## 10. Network, power-off, reboot (questions 7, 9)

**Network** OBSERVED [n-min-net]: minimal machine + `-netdev user,...,hostfwd=tcp:127.0.0.1:10022-:22 -device virtio-net-pci,netdev=n0,disable-legacy=on`. Interface `enp0s3`, DHCP 10.0.2.15/24, SSH with the injected key worked first try. 1 rx and 1 tx queue. Negotiated: CTRL_GUEST_OFFLOADS, MAC, MRG_RXBUF, STATUS, CTRL_VQ, CTRL_RX, CTRL_VLAN, GUEST_ANNOUNCE, CTRL_MAC_ADDR, INDIRECT_DESC, EVENT_IDX, VERSION_1, RING_RESET.
virtio-blk negotiated: SEG_MAX, GEOMETRY, BLK_SIZE, FLUSH, TOPOLOGY, CONFIG_WCE, DISCARD, WRITE_ZEROES, INDIRECT_DESC, EVENT_IDX, VERSION_1, RING_RESET.

| Action | What the guest does | QEMU |
|---|---|---|
| power-off | 16-bit write to 0x604: 0x0001, then 0x2001 (SLP_EN, S5 type 0) | exits, code 0 [t-min-trace, t-base-trace, r-min-poweroff-ev] |
| reboot | one 8-bit write of 0x0f to 0xcf9 | with `-no-reboot` exits, code 0 [t-min-reboot-trace]; without it boots to login again [r-min-reboot-loop] |
| halt | `reboot: System halted` | keeps running [r-min-halt] |
| host power button | fixed button: PM1 status bit 8 and the SCI; the guest then powers off in about 2 s | [t-min-trace] |
| power-off with `acpi=off` | `Power off not available: System halted instead` | keeps running [m-min-acpi-off] |

OBSERVED. `-trace cpu_out` under TCG logged nothing in this QEMU [t-tcg-*]; the writes come from `memory_region_ops_write` traces under KVM.

## 11. Kernel configuration (question 10)

From `/boot/config-6.12.121+deb13-cloud-amd64` (copy in `BASE/offline/`). OBSERVED

- **KCOV: not set. KASAN: not set.** Also off: KCSAN, UBSAN, FAULT_INJECTION, PROVE_LOCKING. KFENCE=y, DEBUG_FS=y.
- DEBUG_INFO=y, DEBUG_INFO_BTF=y, KALLSYMS_ALL=y.
- Built in: VIRTIO, VIRTIO_PCI (with legacy), VIRTIO_CONSOLE, SERIAL_8250 and console, EXT4, NVMe, PCI_MSI, PCI_MMCONFIG, X86_PM_TIMER, HPET_TIMER, RTC_DRV_CMOS.
- **Modules: VIRTIO_BLK, VIRTIO_NET, SCSI_VIRTIO** (all three in the initramfs), HW_RANDOM_VIRTIO, SATA_AHCI, KVM, KVM_AMD, KVM_INTEL.
- HYPERVISOR_GUEST=y, PARAVIRT=y, PARAVIRT_SPINLOCKS=y, KVM_GUEST=y, X86_X2APIC=y, PVH=y.
- Not set: E1000, E1000E, NET_9P, X86_MPPARSE.

A syzkaller target therefore needs its own kernel; the Debian image can still serve as the root filesystem (INFERRED).

## 12. Not covered

- MSR accesses and LAPIC register use.
- A non-zero unknown hypervisor signature under KVM.
- Machines without 00:1f.0, fw_cfg, the IOAPIC or the PM timer: q35 cannot remove them.
- PIC, PIT and HPET in every combination: PIC-off was run only with HPET present.
- The guest saw host features a first hypervisor may not offer: SVM (it loaded `kvm_amd`) and the PMU (the NMI watchdog took a counter). Neither was hidden in any run.

Leftovers: four edited image copies in `BASE/work/`, and one QEMU core dump from the fw_cfg DMA test (PID 121570) in the system coredump store.
