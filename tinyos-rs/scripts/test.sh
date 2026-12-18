#!/usr/bin/env bash
# Build TinyOS and run the automated BusyBox test suite inside QEMU.
set -uo pipefail
cd "$(dirname "$0")/.."

cargo build || exit 1
mkdir -p build
python3 -I scripts/elf32.py target/x86_64-unknown-none/debug/tinyos-rs build/tinyos.elf || exit 1

# The default rootfs now bundles Claude Code and Vim (hundreds of MB); use a
# small BusyBox-only initramfs for the fast automated test suite.
ROOTFS=build/rootfs-test.cpio
TINYOS_MINIMAL=1 python3 scripts/mkrootfs.py "$ROOTFS" >/dev/null || exit 1

KERNEL=build/tinyos.elf
if [ ! -f "$KERNEL" ]; then
    echo "kernel image not found" >&2
    exit 1
fi

OUT=$(mktemp)
timeout "${TEST_TIMEOUT:-90}" qemu-system-x86_64 \
    -m 256M \
    -cpu "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt,+cx16,+lahf_lm" \
    -kernel "$KERNEL" \
    -initrd "$ROOTFS" \
    -append "console=ttyS0 init=/test.sh" \
    -display none -serial stdio -monitor none -no-reboot > "$OUT" 2>&1
RC=$?

tr -d '\r' < "$OUT"
if [ "$RC" -ne 0 ]; then
    echo "QEMU exited with status $RC" >&2
    rm -f "$OUT"
    exit 1
fi
if grep -q "^FAIL:" "$OUT" || ! grep -q "ALL TESTS PASSED" "$OUT"; then
    echo "Test suite failed" >&2
    rm -f "$OUT"
    exit 1
fi
rm -f "$OUT"
echo "Test suite passed."
