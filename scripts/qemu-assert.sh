#!/usr/bin/env bash
# strip ansi from a captured serial log and assert the boot manifest. shared
# by qemu-e2e.sh and qemu-matrix.sh so the check logic cannot drift.
#
# usage: qemu-assert.sh <serial-log> [--smp N] [--expect-reclaim] [--device NAME]...
#                       [--require TEXT]... [--label TEXT]
# hard checks: MORPHEUSX_BOOT_OK present; none of [MEM] CORRUPT /
#   [MEM] VALIDATE: corrupt / probable loop / [PANIC] / unexpected [ERR].
# MORPHEUSX_BOOT_OK is core readiness only: it is printed at the keypress gate,
#   before /bin/init is loaded, so it is never an init verdict.
# --smp N: every 'smp (K cpu online)' must have K==N, at least one present.
# --expect-reclaim: '[MEM] reclaimed pages=0x..' present with value > 0.
# --device NAME: the boot must show that device's evidence; known names:
#   usb-kbd (phase 9 'usb input (keyboard...' row), e1000e ('[e1000e]' driver
#   output, only after userspace network activation). Repeatable.
# --require TEXT: TEXT must occur in a complete (newline-terminated) line, e.g.
#   an init verdict; the caller must capture through that stage. Repeatable.
# A truncated last line never counts as evidence.
# exit: 0 pass / 1 fail (incl. missing device or required evidence) / 2 usage.
set -euo pipefail
SELF="$(basename "$0")"

usage() { grep '^#' "$0" | sed 's/^# \{0,1\}//'; }

usage_err() { echo "$SELF: $*" >&2; exit 2; }
need_arg() { [[ $# -ge 2 && -n "$2" ]] || usage_err "$1 needs a non-empty argument"; }

LOG=""; SMP=""; EXPECT_RECLAIM=0; LABEL=""; DEVICES=(); REQUIRES=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --smp) need_arg "$@"; [[ "$2" =~ ^[1-9][0-9]*$ ]] || usage_err "--smp needs a positive integer"
           SMP="$2"; shift 2;;
    --expect-reclaim) EXPECT_RECLAIM=1; shift;;
    --device) need_arg "$@"
              case "$2" in usb-kbd|e1000e) ;; *) usage_err "--device $2: no evidence rule";; esac
              DEVICES+=("$2"); shift 2;;
    --require) need_arg "$@"; REQUIRES+=("$2"); shift 2;;
    --label) need_arg "$@"; LABEL="$2"; shift 2;;
    -h|--help) usage; exit 0;;
    -*) echo "$SELF: unknown option $1" >&2; exit 2;;
    *) if [[ -z "$LOG" ]]; then LOG="$1"; else echo "$SELF: extra arg $1" >&2; exit 2; fi; shift;;
  esac
done
[[ -n "$LOG" ]] || { echo "$SELF: no serial-log given" >&2; exit 2; }
[[ -f "$LOG" ]] || { echo "$SELF: serial-log not found: $LOG" >&2; exit 2; }

# strip ansi sgr/cursor escapes and CRs so every pattern below is a plain fixed string
CLEAN="$(mktemp)"; LINES="$(mktemp)"
trap 'rm -f "$CLEAN" "$LINES"' EXIT
sed -E 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r$//' "$LOG" > "$CLEAN"
# evidence only counts in complete lines: drop an unterminated last line
cp "$CLEAN" "$LINES"
if [[ -s "$CLEAN" && -n "$(tail -c1 "$CLEAN")" ]]; then sed -i '$d' "$LINES"; fi

fail=0
tag="${LABEL:+[$LABEL] }"
pass() { echo "  ${tag}PASS: $*"; }
bad()  { echo "  ${tag}FAIL: $*" >&2; fail=1; }
info() { echo "  ${tag}INFO: $*"; }
count() { grep -cF "$1" "$CLEAN" || true; }

# core readiness token (kernel core only; init has not run yet at this point)
if grep -qF 'MORPHEUSX_BOOT_OK' "$LINES"; then pass "core ready: MORPHEUSX_BOOT_OK present (not an init verdict)"
else bad "MORPHEUSX_BOOT_OK missing"; fi

# free-list corruption tokens must be absent
for pat in '[MEM] CORRUPT' '[MEM] VALIDATE: corrupt' 'probable loop'; do
  n=$(count "$pat")
  if [[ "$n" -eq 0 ]]; then pass "no '$pat'"; else bad "$n occurrence(s) of '$pat'"; fi
done

# panic is always fatal. [ERR] is fatal too, except the known-benign diskless
# boot error (no root disk in qemu/ci -> kernel mounts a fresh ram root)
n=$(count '[PANIC]')
if [[ "$n" -eq 0 ]]; then pass "no '[PANIC]'"; else bad "$n occurrence(s) of '[PANIC]'"; fi
nerr=$( { grep -aF '[ERR]' "$CLEAN" || true; } | { grep -avF 'failed to mount any root filesystem' || true; } | wc -l | tr -d ' ')
if [[ "$nerr" -eq 0 ]]; then pass "no unexpected '[ERR]'"; else bad "$nerr unexpected '[ERR]' line(s)"; fi

# reclaim value is '0x' + 16 hex digits; nonzero iff a non-'0' digit follows
# the leading zeros
if [[ "$EXPECT_RECLAIM" -eq 1 ]]; then
  if grep -Eq '\[MEM\] reclaimed pages=0x0*[1-9a-fA-F]' "$CLEAN"; then
    pass "reclaimed pages > 0"
  else
    bad "reclaimed pages missing or zero"
  fi
fi

# both the detected-cores row and the ap-bringup row print 'smp (N cpu online)';
# on a healthy boot every N equals the expected -smp
if [[ -n "$SMP" ]]; then
  mapfile -t counts < <(grep -Eo 'smp \([0-9]+ cpu online\)' "$CLEAN" | grep -Eo '[0-9]+')
  if [[ "${#counts[@]}" -eq 0 ]]; then
    bad "no 'smp (N cpu online)' line found (expected $SMP)"
  else
    mismatch=0
    for c in "${counts[@]}"; do [[ "$c" == "$SMP" ]] || mismatch=1; done
    if [[ "$mismatch" -eq 0 ]]; then pass "smp online == $SMP (${#counts[@]} line(s))"
    else bad "smp online mismatch: saw [${counts[*]}], expected all == $SMP"; fi
  fi
fi

# requested devices must show their own evidence, not generic controller noise
for d in "${DEVICES[@]}"; do
  case "$d" in
    usb-kbd) pat='usb input (keyboard';;
    e1000e)  pat='[e1000e]';;
  esac
  if grep -qF "$pat" "$LINES"; then pass "device $d: '$pat' present"
  else bad "device $d requested but no '$pat' evidence"; fi
done

# required evidence (e.g. an init verdict) beyond core readiness
if [[ "${#REQUIRES[@]}" -eq 0 ]]; then info "no init verdict requested (core smoke only)"; fi
for r in "${REQUIRES[@]}"; do
  if grep -qF -- "$r" "$LINES"; then pass "required '$r' present"
  else bad "required '$r' missing (or only in a truncated line)"; fi
done

if [[ "$fail" -eq 0 ]]; then echo "  ${tag}ALL ASSERTIONS PASSED"; exit 0
else echo "  ${tag}ASSERTIONS FAILED" >&2; exit 1; fi
