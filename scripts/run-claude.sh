#!/usr/bin/env bash
# Build a Claude Code initramfs and boot TinyOS in QEMU with it.
# Usage: ./scripts/run-claude.sh
# Override the binary with TINYOS_CLAUDE_BIN=/path/to/claude
set -euo pipefail
cd "$(dirname "$0")/.."

xmake

find_default_claude() {
    local cand
    for cand in \
        "${HOME:-/root}"/.config/Claude-3p/claude-code-vm/*/claude \
        "${HOME:-/root}"/.config/Claude-3p/claude-code/*/*/claude \
        "${HOME:-/root}"/.local/share/claude/versions/*/claude \
        "$(command -v claude 2>/dev/null || true)"; do
        if [ -n "$cand" ] && [ -f "$cand" ] && [ -x "$cand" ]; then
            printf '%s\n' "$cand"
            return 0
        fi
    done
    return 1
}

CLAUDE_BIN="${TINYOS_CLAUDE_BIN:-}"
if [ -z "$CLAUDE_BIN" ]; then
    CLAUDE_BIN="$(find_default_claude || true)"
fi
if [ -z "$CLAUDE_BIN" ] || [ ! -x "$CLAUDE_BIN" ]; then
    echo "Claude Code CLI binary not found." >&2
    echo "Set TINYOS_CLAUDE_BIN=/path/to/claude and retry." >&2
    exit 1
fi

# Pick an HTTP(S) proxy from the host environment (if any).
pick_http_proxy() {
    local var val
    for var in HTTPS_PROXY https_proxy HTTP_PROXY http_proxy ALL_PROXY all_proxy; do
        val="${!var:-}"
        case "$val" in
            http://*|https://*) printf '%s\n' "$val"; return 0 ;;
        esac
    done
    return 1
}

RELAY_PID=""
QEMU_PID=""
cleanup() {
    if [ -n "${QEMU_PID:-}" ]; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
        QEMU_PID=""
    fi
    if [ -n "${RELAY_PID:-}" ]; then
        kill "$RELAY_PID" 2>/dev/null || true
        wait "$RELAY_PID" 2>/dev/null || true
        RELAY_PID=""
    fi
}
trap cleanup EXIT INT TERM

UPSTREAM_PROXY="$(pick_http_proxy || true)"
RELAY_PORT=""
if [ -n "$UPSTREAM_PROXY" ] && [ "${TINYOS_CLAUDE_NO_RELAY:-0}" != "1" ]; then
    RELAY_PORT="$(python3 - <<'PYPORT'
import socket
for p in range(17897, 17920):
    s = socket.socket()
    try:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", p))
        print(p)
        break
    except OSError:
        pass
    finally:
        s.close()
PYPORT
)"
    if [ -n "$RELAY_PORT" ]; then
        RELAY_ARGS=(--listen "127.0.0.1:$RELAY_PORT" --upstream "$UPSTREAM_PROXY")
        if [ "${TINYOS_RELAY_VERBOSE:-0}" = "1" ]; then
            RELAY_ARGS+=(--verbose)
        fi
        python3 scripts/proxy_relay.py "${RELAY_ARGS[@]}" &
        RELAY_PID=$!
        for _ in $(seq 1 100); do
            if python3 - "$RELAY_PORT" <<'PYWAIT'
import socket, sys
s = socket.socket()
s.settimeout(0.1)
try:
    r = s.connect_ex(("127.0.0.1", int(sys.argv[1])))
finally:
    s.close()
sys.exit(0 if r == 0 else 1)
PYWAIT
            then
                break
            fi
            sleep 0.02
        done
    fi
fi

ROOTFS="${TINYOS_CLAUDE_INITRD:-build/rootfs-claude.cpio}"
ENV_FILE="${TINYOS_CLAUDE_ENV_FILE:-build/rootfs-claude.env}"
mkdir -p "$(dirname "$ENV_FILE")"
TINYOS_RELAY_PORT="$RELAY_PORT" python3 - "$ENV_FILE" <<'PYENV'
import os, re, shlex, sys
path = sys.argv[1]
relay_port = os.environ.get("TINYOS_RELAY_PORT", "")
keys = ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy",
        "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy")
vals = {k: os.environ[k] for k in keys if os.environ.get(k)}
def rewrite(v):
    # QEMU slirp exposes the host loopback at 10.0.2.2.
    return re.sub(r'(?i)^([a-z0-9+.-]+://)?(127\.0\.0\.1|localhost|\[::1\])(?=[:/]|$)',
                  lambda m: (m.group(1) or "") + "10.0.2.2", v)
for upper, lower in (("HTTPS_PROXY", "https_proxy"), ("HTTP_PROXY", "http_proxy"),
                     ("ALL_PROXY", "all_proxy")):
    if not vals.get(upper) and not vals.get(lower):
        continue
    if not vals.get(upper) and vals.get(lower):
        vals[upper] = vals[lower]
    if not vals.get(lower) and vals.get(upper):
        vals[lower] = vals[upper]
relay_url = ("http://10.0.2.2:%s" % relay_port) if relay_port else ""
lines = []
for k in keys:
    if k not in vals:
        continue
    v = vals[k]
    if "PROXY" in k.upper() and k.upper() != "NO_PROXY":
        v = relay_url if relay_url else rewrite(v)
    lines.append("export %s=%s" % (k, shlex.quote(v)))
content = "\n".join(lines) + ("\n" if lines else "")
old = open(path).read() if os.path.exists(path) else None
if old != content:
    open(path, "w").write(content)
PYENV
if [ ! -f "$ROOTFS" ] || [ "$CLAUDE_BIN" -nt "$ROOTFS" ] || [ "$ENV_FILE" -nt "$ROOTFS" ] || [ scripts/mkrootfs.py -nt "$ROOTFS" ]; then
    echo "Building Claude initramfs: $ROOTFS"
    TINYOS_CLAUDE_BIN="$CLAUDE_BIN" TINYOS_GUEST_ENV_FILE="$ENV_FILE" \
        python3 scripts/mkrootfs.py "$ROOTFS"
fi

KERNEL=$(find build/linux -name tinyos.elf -type f | head -n 1)
if [ -z "$KERNEL" ]; then
    echo "kernel image not found" >&2
    exit 1
fi

set +e
# Preserve stdin for QEMU: bash redirects a background job's stdin to
# /dev/null when job control is off, which would break interactive serial I/O.
exec 3<&0
qemu-system-x86_64 \
    -m 2G \
    -cpu "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt,+cx16,+lahf_lm" \
    -kernel "$KERNEL" \
    -initrd "$ROOTFS" \
    -append "console=ttyS0" \
    -netdev user,id=net0 \
    -device e1000,netdev=net0 \
    -display none -chardev stdio,id=ser0,signal=off -serial chardev:ser0 \
    -monitor none -no-reboot <&3 &
QEMU_PID=$!
exec 3<&-
wait "$QEMU_PID"
STATUS=$?
QEMU_PID=""
set -e
cleanup
trap - EXIT INT TERM
exit "$STATUS"
