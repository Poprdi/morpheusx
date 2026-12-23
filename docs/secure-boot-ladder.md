# The Trust Ladder: Secure Boot Territory Map

Research document for the MorpheusX secure boot chain effort. This doc is the
platform-agnostic territory: what verified/measured boot actually are, what each
rung of hardware anchoring buys, what the three best prior-art chains (U-Boot,
ChromeOS vboot, Android AVB) got right and wrong, how secure update systems
work, and what crypto a no_std Rust loader should use in 2026. The
MorpheusX-specific target architecture lives in `secure-boot-morpheusx.md`.

Companion research date: 2026-08-16. Sources cited inline.

Correction (review 2026-12-18): this is a research document. Nothing in it
is implemented or tested in MorpheusX. The host fixes made on 2026-12-18
(timer entry stack alignment, tick-free process-context reaper, boot stack
handoff in stage B4, block driver geometry and flush, xHCI BAR decode) do
not touch secure boot. Corrections below tighten laws 3, 5, 6, 9 and 12 and the
writable-state and update sections; the MorpheusX contracts with their
test plans are in `secure-boot-morpheusx.md`.

---

## 1. Two primitives: verify and measure

Everything in this territory composes two primitives:

- **Verified boot** (enforcement): stage N checks a signature over stage N+1
  against a key it trusts, and refuses to run it on failure. Trust flows
  *downward* from an anchor. Stops tampered images from running.
- **Measured boot** (evidence): stage N hashes stage N+1 into a tamper-evident
  register (TPM PCR or equivalent) *before* running it, unconditionally.
  Nothing is blocked; instead, secrets are *sealed* to expected measurements, so
  a tampered chain boots but cannot unlock anything, and an external party can
  demand a signed quote of the registers (attestation).

High-assurance chains do both: verify every stage AND measure every stage.
Verification without measurement gives no evidence trail when the anchor is
bypassed; measurement without verification lets malware run (merely
detectably).

A third, underrated primitive is **recovery**: a verified path, rooted in the
most immutable thing you have, that can always reinstall regardless of how
wrecked the mutable state is. ChromeOS treats recovery as first-class; U-Boot
mostly doesn't; the difference shows.

---

## 2. The hardware anchor ladder

The chain's first link — whatever verifies the first mutable code — determines
what attacker the whole chain resists. Rungs from weakest to strongest, with
the decision-relevant axis: **can an individual owner hold the keys?**

### Rung 0 — no anchor (software-only chain)

Loader verifies kernel, kernel verifies initfs. Buys integrity *within* the
chain against remote attackers and against tampering below the loader's own
level. An attacker with write access to the boot medium replaces the loader
itself; nothing notices. This is where every chain starts, and it is not
worthless — it stops disk-level tampering of everything *except* the loader,
and it is the portable core every higher rung reuses unchanged.

### Rung 1 — UEFI Secure Boot with custom keys (x86) — owner-ownable

Clear the factory keys to Setup Mode, enroll your own PK/KEK/db, sign your
loader. Firmware then refuses unsigned boot binaries. Microsoft's keys need not
exist on the machine at all. Stops evil-maid swaps of the ESP contents. Does
NOT stop SPI flash reflashing (external programmer or firmware exploit): the
keys live in NVRAM enforced by the very firmware being attacked. Free, hours of
work, fully owner-owned. The highest rung on x86 where the owner holds all
keys.

Firmware gate: QEMU/OVMF ships test ("snakeoil") PK/KEK/db variable stores.
A chain that passes there has shown its own logic, not that a given board's
firmware enrolls custom keys, enforces db/dbx, or behaves in Setup Mode the
same way. Each target board needs its own enrollment and rejection run
(an unsigned and a wrongly-signed loader must both be refused).

### Rung 2 — TPM 2.0 measured boot + sealed secrets — owner-ownable

Measures everything including the firmware itself (which Rung 1 cannot see).
Seal filesystem keys / canary secrets to PCR policy; tampered chain fails to
unseal. Caveat: discrete TPMs speak plaintext on LPC/SPI — bus interposers
capture unsealed secrets in transit (demonstrated against BitLocker repeatedly,
sub-30-minute attacks; see pulsesecurity.co.nz, trmm.net/tpm-sniffing).
Mitigation exists and should be non-optional in any new TPM driver: TPM2
parameter encryption (salted sessions) plus cpHash-bound authorizations. fTPMs
(in-CPU) have no sniffable bus.

Update caveat: sealing to raw PCR values breaks on every legitimate update,
because the new stage measures differently. Either seal through a policy
the release key can re-authorize (TPM2_PolicyAuthorize) or reseal to the
predicted values of the new stage before switching, and keep the old sealed
blob until the old stage can no longer boot. swtpm shows the policy logic;
it is not evidence for a hardware TPM's NV counters, endurance or bus.

### Rung 3 — Intel Boot Guard / AMD PSB — NOT owner-ownable

CPU/ME verifies the initial firmware block against an OEM key hash burned into
fuses at the factory. Closes the SPI reflash gap — but you inherit the OEM's
key hygiene forever. When MSI's Boot Guard private keys leaked (2023), affected
machines were unfixable: no revocation against fuses. AMD PSB additionally
fuses the CPU to one vendor's key. Consequence for an owner-controlled chain:
**do not chase this rung on x86**; prefer boards with Boot Guard unfused so
coreboot remains possible, and compensate with rungs 2, 5, and 8.

### Rung 4 — DRTM (Intel TXT, TrenchBoot) — partially owner-usable

Dynamic launch (`GETSEC[SENTER]`) resets dynamic PCRs and measures a launch
environment without trusting everything since power-on. Shrinks the TCB under
rung-2 sealing. The SINIT ACM is Intel-signed: you rent that link. Niche for a
hobby OS; noted for completeness.

Vendor gate (rungs 3-4): Boot Guard and TXT are Intel; PSB and SKINIT are
AMD, with different mechanisms. A result on one vendor is not evidence for
the other, and nested virtualization under QEMU/KVM is not silicon.

### Rung 5 — ARM SoCs with owner-programmable fuses — the fully owner-owned rung

The immutable in-die boot ROM verifies the first mutable stage against a hash
of *your* public key that *you* burn into OTP fuses. Boot-Guard-equivalent
strength with the owner holding the root. Standard downstream chain:
ROM -> SPL/BL2 -> TF-A trusted board boot (ROTPK-rooted cert chain over
BL31/BL32/BL33) -> loader -> kernel.

Concrete owner-fusable options, best-documented first:

| SoC | Mechanism | Maturity | Boards | Notes |
|---|---|---|---|---|
| NXP i.MX8M (HABv4/AHAB) | SRK table hash in OTP, burned via U-Boot `fuse` | Best in class | USB armory Mk II, Variscite/Toradex SoMs, MNT Reform | "Open" mode logs verification failures without enforcement until the close fuse is burned — full dry run before commitment. USB armory wiki is a complete hobbyist walkthrough. |
| TI AM62x (K3, HS-FS) | SMPK/SMEK via OTP keywriter, converts HS-FS -> HS-SE | Good | SK-AM62, BeaglePlay-class | Rare at this price: backup key slot (BMPK) enables key revocation. |
| Rockchip RK3566/RK3588 | ROTPK in OTP | Improving fast | Rock 5B, Orange Pi 5 | barebox v2026.02 + OP-TEE 4.9 do it without Rockchip closed tools; near-fully open boot chain (Collabora), but early-adopter territory. |
| Allwinner (A64/H6/H616) | ROTPK hash in eFuse, TOC0 images | Community archaeology | Pine64 | Mainline mkimage supports TOC0. Cheapest, least documented. Most shipped devices never burn the fuse — unfused parts accept any key and expose FEL USB recovery. |
| StarFive JH7110 (RISC-V) | undocumented publicly | Not viable today | VisionFive 2 | Watch for the RISC-V option. |

Universal caveats: fusing is irreversible (a PKI mistake bricks the board —
buy two, fuse the second only after the first survives a full signed-chain dry
run), and mask-ROM verifiers are glitchable (rung 7).

### Rung 6 — discrete roots of trust

- **OpenTitan**: open-source silicon RoT; first commercial discrete chips via
  zeroRISC/Nuvoton/Winbond are appearing. The Titan pattern worth imitating:
  the RoT interposes on the SPI flash and refuses/attests firmware before the
  host ever fetches it. The only rung where the silicon design itself is
  auditable. Today: FPGA experiments; soon: an external flash verifier.
- Google Titan (not purchasable, architecture reference), Microsoft Pluton
  (vendor-rooted; relevant only as an interposer-immune TPM).

### Rung 7 — where the ladder tops out

- Bus interposers defeat discrete-TPM sealing unless sessions are encrypted.
- Voltage/EM glitching defeats ROM signature checks (ESP32 secure boot fully
  bypassed with single glitches — Raelize, LimitedResults; similar results
  against other SoCs). Fuses raise the bar from "SPI clip, minutes" to
  "glitching rig, days" — they do not eliminate the attack.
- Chip decap/microprobing reads fuses with lab equipment.

For a hobbyist the ladder tops out at: fused ROM verification + on-die key
storage + encrypted TPM sessions. That stops opportunistic-to-skilled physical
attackers with hours of access. Against a funded lab with days: shift from
prevention to evidence.

### Rung 8 — tamper evidence when prevention runs out

- **Heads-style sealed canary**: seal a TOTP/HOTP secret to firmware PCRs; on
  boot, a phone or hardware token verifies the firmware *before* you type any
  passphrase. Steal-and-modify becomes detectable even when not preventable.
- **External attestation**: TPM quote of PCRs checked by a second device.
- **Verified removable media**: the boot chain lives on media that never leaves
  your person; sealing makes a swapped internal disk fail loudly.

### Ladder summary

| Rung | Stops | Owner keys? | Cost |
|---|---|---|---|
| 0 software-only | disk tamper below loader | yes | free |
| 1 UEFI SB custom keys | ESP/bootloader swap | yes | free, hours |
| 2 TPM measured+sealed | undetected tamper (evidence) | yes (policy) | free; interposable if discrete |
| 3 Boot Guard/PSB | firmware reflash | NO — OEM forever | n/a — avoid |
| 4 DRTM | pre-launch code in TCB | partial | TXT hardware |
| 5 ARM owner fuses | firmware reflash, owner-rooted | yes | $30-150 board + brick risk |
| 6 OpenTitan-class | host-independent verification | yes (design too) | emerging |
| 8 tamper evidence | silent evil maid (detects) | yes | TPM + $50 token |

---

## 3. Prior art I: U-Boot FIT verified boot

The closest analogue to "specialized small loader with its own image format".

**Container**: FIT is a device-tree blob with `/images` (payloads + hashes +
optional signatures) and `/configurations` (named combinations referencing
images). Signatures attach to *configuration* nodes: with per-image signatures
only, every signed artifact is interchangeable, so an attacker mixes kernel-1
with fdt-2 (say, a DTB that disables the IOMMU) and everything still verifies.
Signing the configuration — which embeds the hashes of each referenced image —
makes approved *combinations* the unit of trust. Subtlety worth copying: at
verify time U-Boot recomputes the list of signed nodes from the configuration
instead of trusting the stored `hashed-nodes` property; trusting
attacker-controlled "what did I sign" metadata is a self-referential trap.

**Keys**: public keys are baked into U-Boot's control FDT at build time
(`mkimage -K`), stored as preprocessed RSA parameters so verification is bare
modular exponentiation (~6 KB of code). `required = "conf"` is the mode that
defeats mix-and-match. Rotation is essentially unaddressed in-core: keys ride
the bootloader binary, so rotation = bootloader update; chained key handover
(verified stage loads a newer stage carrying new keys) is the supported idea.

**Rollback protection: none in mainline.** A decade of "future work". Vendors
bolt on OTP fuses, RPMB via OP-TEE, or TPM NV per-platform. The loudest
omission in the whole design — a signature-valid but vulnerable old image
remains bootable forever.

**A/B**: `bootcount`/`bootlimit`/`altbootcmd` primitives; RAUC/SWUpdate drive
slot state through U-Boot *environment variables*. Critical caveat: the U-Boot
env is unauthenticated mutable state — the whole A/B state machine and often
`bootcmd` itself live in a blob any rooted userspace rewrites with
`fw_setenv`. State *selection* and state *integrity* are separate problems
U-Boot leaves to the integrator.

**Anchor**: FIT covers U-Boot -> payload only. Below that is the SoC ROM
verifying SPL (rung 5). On unfused parts the whole edifice is theater.

**CVE history, all instructive**:
- CVE-2018-1000205: with legacy image format compiled in, `bootm` accepted
  unsigned legacy uImages even with FIT signatures configured. Fallback
  parsers silently widen the trust boundary — compile fallbacks OUT.
- CVE-2020-10648, CVE-2021-27097/27138: FIT parsing flaws (duplicate node
  names via unit-address tricks: verify one node, boot another).
- BRLY-2026-037..042 (Binarly, July 2026): six fresh FIT parser flaws, code
  present since 2013. Root architectural criticism: **the FDT parser runs on
  untrusted input before signature verification completes.** libfdt was never
  designed as a hostile-input parser.

---

## 4. Prior art II: ChromeOS vboot

The best complete owner-controllable chain ever shipped on commodity hardware,
and the richest source of structure for a new design.

**The load-bearing idea — split by mutability, not by function**: a small
read-only firmware region, hardware write-protected, containing only
verify + fall back + recover logic plus the root public keys (GBB). Everything
complex and updatable lives in two read-write slots (A/B). RO can plausibly be
bug-free for a device lifetime *because it is small*; RW can be fearlessly
updated *because RO can always recover*. Bricking resistance is a security
feature: people disable chains that brick.

**Key hierarchy** (why so many layers): root key (RSA-4096/8192, effectively
unrotatable, offline, signs rarely) -> signs RW firmware *keyblock* containing
the firmware data key -> data key signs the firmware preamble+body, preamble
embeds the *kernel subkey* -> kernel subkey verifies the kernel keyblock
containing the *kernel data key* -> which signs the kernel. The indirection
exists so (a) high-frequency signing never touches the root, (b) rotating a
data key costs one tiny root signature, not resigning history, (c) firmware
and kernel release cadences decouple. Keyblocks carry **usage flags**
(dev/recovery/normal mode) so a signature from one mode cannot be replayed in
another, and every key carries a **key version** feeding rollback.

**Rollback**: two TPM NV spaces (firmware version, kernel version), read and
compared during boot, advanced only *after* a successful boot of the new
version, then locked (`bGlobalLock`) so the running OS cannot rewrite them.
Recovery boots verify against the RO recovery key and are exempt from rollback
enforcement — a recovery image must be able to reinstall on a device with any
counter state. Rollback vs recoverability is a real tension; vboot resolves it
with a separate, larger recovery key plus physical-presence trigger.

**A/B mechanics worth copying verbatim**: nvdata fields `fw_try_next`,
`fw_try_count`, `fw_result`; a fresh slot gets a try budget and only the booted
OS marks it good; exhausted tries fall back to the sibling; kernel-level A/B
uses GPT attribute bits (priority/tries/successful) per partition.

**Developer mode as an honest chain break**: physical-presence toggle, forced
TPM/stateful wipe on transition (mode A's secrets never leak into mode B),
persistent warning screen, self-signed kernels allowed but flagged. Owner
control without silently weakening locked-mode users.

**vboot2** rewrote the implementation into a tiny allocation-free core with
caller-supplied workbuf, streaming hashes, storage-layout independence — an
embeddable library, which is why coreboot adopted it wholesale.

**Published weaknesses**: unchecked TPM reset (reset TPM without resetting CPU
=> rollback bypass + false attestation — the lesson: the counter's reset
domain must be welded to the CPU's); the 2012 Chromium OS bypass (on hardware
without firmware WP, replace rootfs *and* its verification data together —
dm-verity is only as strong as the anchored chain above it); battery-presence
WP / CCD are physical-presence bypasses by design.

---

## 5. Prior art III: Android Verified Boot 2.0 + dm-verity

The best prior art for extending verification to filesystem state.

**vbmeta — one signed blob pins everything**: a small image containing hash
descriptors (whole-image hash for small partitions loaded fully into RAM),
hashtree descriptors (merkle root + salt + layout for big filesystem
partitions), and chain-partition descriptors (delegate a partition to another
public key with its own rollback index slot). Verify one signature ->
transitively pin every byte of every verified partition. The signed metadata
is *external* to the data it describes.

**dm-verity**: merkle tree over 4K blocks, leaves up to a pinned root;
verification is lazy (per-block on first read, verified tree blocks cached),
so boot cost is near zero and steady-state cost is one hash per cold read.
Error policy is explicit and configurable: EIO / restart / panic. Android's
ladder: first corruption -> reboot with flag -> bootloader switches to
eio-mode and warns. Optional Reed-Solomon FEC turns flash rot from a security
event into a repaired read.

**fs-verity** (contrast): per-file merkle trees on a *read-write* filesystem,
for independently-updated immutable files (APKs); each file root needs its own
authentication. Exists because immutability granularity differs — system
image vs user-installed artifact.

**Rollback**: each vbmeta carries a rollback index; the device stores minimum
indices in tamper-evident storage (RPMB keyed by a fused HMAC key, or
dedicated fuses); reject if image index < stored; ratchet stored only after
the new slot proves bootable.

**Boot states**: green (locked, OEM root), **yellow (locked, user-enrolled
custom root — the owner-controlled case, with a dismissible boot warning)**,
orange (unlocked, verify-don't-enforce), red (failed). Lock-state transitions
wipe userdata so a regime change can never expose data written under the old
regime. Boot state feeds key attestation so remote parties can distinguish.

**The writable-state problem** (the part that matters most for a custom FS):
a merkle root is a snapshot — one legitimate write invalidates it, so AVB
verified partitions are strictly read-only and Android exiles mutable state to
an *encrypted but not authenticated* userdata partition. dm-integrity +
dm-crypt gets per-sector authenticated encryption but **no replay protection**
— any sector (or the whole device) can be reverted to an earlier valid state
undetected, because there is no single fresh root.

**What a writable verified store actually needs**: a dynamic merkle structure
with an authenticated, replay-protected root. ZFS/btrfs already maintain the
merkle DAG (block pointers embed child checksums up to the superblock) — but
the root is only a checksum: integrity, not authenticity. Adding authenticity
= sign or MAC the root at every commit with a device-held key, and bind a
monotonic counter into it to kill rollback-to-old-snapshot. The trust
statement honestly degrades from "the owner signed these bytes offline" to
"this state was produced by this device's own kernel since the last
authorized reset" — an online signer on the device is unavoidable for mutable
state. **A log-structured FS is the best possible substrate**: every
checkpoint already atomically publishes a new root, merkle maintenance rides
the existing copy-on-write writes nearly free.

Correction (review 2026-12-18): two claims here were too strong. (1) A
checkpoint is not the only publication point: log records written after the
last checkpoint are replayed by recovery and are published state once their
fsync returned. Authenticating only the checkpoint root lets an attacker
edit or graft that replay suffix. Every published commit must be covered,
e.g. a MAC chain over each commit record anchored at the checkpoint MAC.
(2) The checkpoint sequence number is not a rollback counter by itself: an
attacker restores an older authentic image together with its older
sequence number. Freshness needs a counter outside the medium (TPM NV,
RPMB) and a fixed write order under power loss: make the FS commit that
carries counter + 1 durable first, then advance the counter; on mount accept
counter or counter + 1 (and catch up), reject anything lower. Rollback
within one counter epoch remains possible and must be stated.

---

## 6. Secure updates

**TUF's durable contribution is its attack taxonomy**: rollback (serve old
signed image — defeated by monotone version in signed metadata), freeze (serve
current image forever, hiding fixes — defeated by expiry timestamps in signed
metadata), mix-and-match (combine artifacts across releases — defeated by one
signed manifest binding a release's artifact set), key compromise (recovered
by threshold roles + offline root that signs a rotation chain).

For a single-signer hobby chain, steal: (a) offline root key that only
certifies a replaceable online release key; (b) ONE signed manifest carrying a
monotone release counter, an expiry date, and hashes of every artifact — that
single object kills rollback, freeze, and mix-and-match; (c) root rotation as
a signed chain (new root metadata signed by old root, version+1), with the
root pubkey hash baked into the loader. Skip: separate snapshot/timestamp
roles, delegations, thresholds, Uptane's dual repositories. One Uptane idea
transfers: **partial verification** — a tiny first stage verifies only the
manifest signature against one pinned key; a fatter later stage does the rest.

**RAUC/SWUpdate operational pattern**: signed bundle verified against a pinned
keyring *before unpacking anything*; install to inactive slot; give it N boot
attempts; only a successfully-booted userspace marks it good; exhausted
attempts auto-fall-back. The bootloader owns try-count + committed flag per
slot. Keep slot state storage rewrite-atomic and syntactically rigid (two
copies + sequence number + CRC) — and remember the U-Boot lesson: slot state
must be able to select *which verified thing* boots, never to alter *what
verification means*.

**Anti-rollback counter storage, honestly ranked**: TPM 2.0 NV counter
(`TPMA_NV_COUNTER`, increment-only, policy-gated) — best when a TPM exists;
eMMC RPMB (authenticated by a fused HMAC key, survives reflash) — needs
owner-provisionable RPMB, rare outside armory-class hardware; plain
flash/ESP file — resettable by any attacker with medium access, only stops
software-only downgrade, unless an earlier stage write-protects the region
before handoff. Universal semantics (TF-M): check
`image.security_version >= counter` at verify time; bump only after the new
image is confirmed good (bumping at first boot bricks A/B fallback).

Correction (review 2026-12-18): "bump after confirmed good" is necessary but
not sufficient. Bumping the counter to the new image's version also makes
the previous slot unbootable, so a fault found later has no fallback. Keep
the counter at or below the version of the oldest committed slot still
retained as fallback; raise it further only when that slot is replaced, or
by an explicit signed revocation that accepts the loss. The same holds for
key rotation: the previous slot must keep a keyblock that still verifies
under the stored root and min key_version, so keyblocks are per slot, never
one shared file. The try counter must be decremented durably (written and
flushed) before a trial slot is handed control, and an update must never
overwrite the last confirmed slot while the running slot is still on trial.

---

## 7. Crypto for a no_std Rust loader (2026)

**Image signing: Ed25519.** 64-byte signatures, 32-byte keys, mature.
`ed25519-dalek` 3.x (`default-features = false`; heavily reviewed,
fiat-crypto verified field arithmetic backend, ~30-60 KB verify footprint) or
`ed25519-compact` (~15-25 KB, simpler to read end-to-end, unaudited). Pin the
verification semantics explicitly (cofactorless RFC 8032 vs ZIP-215) so every
verifier in the chain agrees.

**Hashing: SHA-256** via `sha2`. It is what LMS parameter sets use anyway (one
hash implementation serves signature verification and artifact digests), and
SHA-NI exists on the x86 targets. BLAKE3 is 5-10x faster in software but
non-NIST and its speed lives in SIMD paths a loader would compile out — skip
unless hashing large images dominates boot time.

**The post-quantum question, answered honestly**: harvest-now-decrypt-later
does not apply to signatures — an attacker needs a CRQC *before the key stops
being used*. PQ is not a real 2026 hobby threat. The cheap hedge, mirroring
CNSA 2.0 (which approves LMS/XMSS *specifically for firmware signing*, NIST SP
800-208): put an **LMS** hash-based signature alongside Ed25519 on the
innermost, hardest-to-rotate object only — the root certificate baked into the
loader. Verifier is hashing only (no bignum/lattice code in the TCB),
signatures ~2-3 KB, `hbs-lms` (Fraunhofer AISEC) / `lms-signature`
(RustCrypto, Trail-of-Bits-reviewed) exist in no_std. Hazard: LMS keys are
stateful — one state file, kept with the offline root, incremented before
signing, never restored from backup. ML-DSA buys nothing over LMS for firmware
and adds young lattice code to the TCB (the RustCrypto `ml-dsa` crate already
had a real verification-bypass advisory).

**Solo-dev key management**: generate the root air-gapped; passphrase-encrypted
copies on two media plus paper; it never touches a networked machine.
Day-to-day release key on a YubiKey (Ed25519 supported in OpenPGP/PIV/FIDO2
flows). Rotation: loader pins root pubkey hash + root-version counter; new
root cert must be signed by the old root with version+1 — routine rotation
never needs a loader reflash.

---

## 8. Consolidated design laws

Cross-cutting lessons the three chains + CVE history agree on. These are the
constraints the MorpheusX design must satisfy:

1. **Sign the manifest, never just components.** The unit of trust is an
   approved combination with embedded component hashes. Recompute what-was-
   signed from the manifest; never trust self-describing signature metadata.
2. **Verify, then parse.** Authenticate the container blob — rigid, fixed
   framing, length-checked, dumb — before any structured parser touches it.
   FIT's pre-verification DTB parsing is its most-exploited sin.
3. **No fallback formats on the verified path.** Compile them out; runtime
   gating of legacy paths is how CVE-2018-1000205 happened. The same holds
   for fallback *sources*: if the pinned root or init is missing or fails
   verification, stop. Probing other devices or building an empty root is
   a dev-mode feature, never part of the verified path.
4. **Split by mutability.** Tiny frozen verifier + recovery; everything
   complex in A/B-updatable slots. Small enough to be finished is the only
   plausible "bug-free".
5. **Two-level keys minimum**, offline root signing only keyblocks (key +
   version + usage flags), online data keys signing releases. Usage flags
   prevent cross-mode signature replay. Keyblocks travel with their slot so
   a rotation never makes the fallback slot unverifiable.
6. **Rollback protection from day one** — signed monotone version in the
   manifest + counter in the most tamper-resistant storage available, ratcheted
   only after confirmed-good boot and never above the oldest slot kept as
   fallback, reset domain welded to the CPU's. Try counts are durable before
   a trial boot. U-Boot's decade of "future work" here is the loudest
   warning.
7. **Authenticate or eliminate mutable boot state.** Slot-selection state:
   tiny, rigid, rewrite-atomic, unable to change what verification means.
   Never a scriptable environment.
8. **Recovery is a first-class verified path** from the immutable region, its
   own (larger) key, physical-presence trigger, exempt from rollback.
9. **Measure as well as verify** wherever a TPM exists; seal a canary;
   encrypted TPM sessions from day one. Seal through a policy that survives
   an expected update (rung 2 caveat).
10. **Honest chain breaks.** Developer/unlocked mode with physical presence,
    forced secret wipe, persistent warning — never silent weakening.
11. **Be honest about the anchor.** Without a fused ROM -> first-stage check,
    document the chain as remote-attacker integrity, not physical-attacker
    secure boot. The rungs are additive; design so each can be slotted in
    beneath the chain without changing it.
12. **For writable state**: merkle root per commit, device-held key
    authenticates every published commit (including log records that
    recovery replays after the last checkpoint), monotonic counter outside
    the medium bound into it, written after the commit it covers is
    durable. Static base verified offline-signed; mutable overlay
    authenticated online. Do not try to make one mechanism cover both.

---

## 9. Source index

Prior art: docs.u-boot.org FIT signature docs; LWN 571031 (Glass); Binarly
BRLY-2026-037..042; chromium.org verified-boot design docs (firmware boot &
recovery, data structures, crypto, TPM usage); coreboot vboot docs; Glass,
"Verified Boot in Chrome OS" (research.google 42038); chromium.org unchecked
TPM reset advisory; source.android.com AVB/verified-boot/boot-flow; libavb
README; kernel.org dm-verity/fs-verity/dm-integrity docs.

Anchors: Microsoft SB key management guidance; ArchWiki Secure Boot;
pulsesecurity.co.nz + trmm.net TPM sniffing; Binarly MSI Boot Guard leak
analysis; IOActive AMD PSB; TrenchBoot docs; TF-A Trusted Board Boot; NXP
HAB/AHAB guides; Foundries.io secure-boot docs (i.MX, AM62x); USB armory Mk II
wiki; 3mdeb + Collabora Rockchip writeups; linux-sunxi TOC0; opentitan.org;
Raelize / LimitedResults ESP32 glitching; osresearch.net (Heads).

Updates/crypto: TUF spec + FAQ; Uptane; RAUC docs; SWUpdate; TF-M rollback
protection design; NIST SP 800-208; CNSA 2.0; RFC 8554 (LMS); crates:
ed25519-dalek, ed25519-compact, sha2, hbs-lms, lms-signature, slh-dsa,
fips204/205; RustCrypto ml-dsa advisory GHSA-5x2r-hc65-25f9.
