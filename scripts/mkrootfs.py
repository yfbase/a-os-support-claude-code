#!/usr/bin/env python3
"""Build the TinyOS initramfs (newc cpio) containing busybox, /init and /dev nodes.

By default the initramfs also bundles the host's Claude Code CLI (if found) and
Vim (binary, shared libraries, runtime files and terminfo), so `xmake run`
boots a system where both `claude` and `vim` are immediately usable.  Set
TINYOS_MINIMAL=1 to build a small BusyBox-only image (used by the test suite).
"""
import glob
import os
import re
import shlex
import shutil
import stat
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BUSYBOX = os.environ.get("BUSYBOX", "/usr/bin/busybox")
LIBDIR = os.environ.get("TINYOS_HOST_LIBDIR", "/usr/lib64")
MINIMAL = os.environ.get("TINYOS_MINIMAL", "0") == "1"
GUEST_ENV_FILE = os.environ.get("TINYOS_GUEST_ENV_FILE", "")
VIM_BIN = os.environ.get("TINYOS_VIM_BIN", "/usr/bin/vim")
VIM_RUNTIME = os.environ.get("TINYOS_VIM_RUNTIME", "")
GLIBC_LIBS = [
    "ld-linux-x86-64.so.2",
    "libc.so.6",
    "libm.so.6",
    "libdl.so.2",
    "libpthread.so.0",
    "librt.so.1",
]

entries = []  # (name, mode, data, rdev)
bundled_libs = set()


def add_dir(name, mode=0o755):
    entries.append((name, stat.S_IFDIR | mode, b"", (0, 0)))


def add_file(name, data, mode=0o644):
    if isinstance(data, str):
        data = data.encode()
    entries.append((name, stat.S_IFREG | mode, data, (0, 0)))


def add_symlink(name, target):
    entries.append((name, stat.S_IFLNK | 0o777, target.encode(), (0, 0)))


def add_chr(name, major, minor, mode=0o660):
    entries.append((name, stat.S_IFCHR | mode, b"", (major, minor)))


def add_fifo(name, mode=0o666):
    entries.append((name, stat.S_IFIFO | mode, b"", (0, 0)))


def add_lib(name, src):
    if not name or name in bundled_libs or not os.path.exists(src):
        return
    bundled_libs.add(name)
    data = open(src, "rb").read()
    add_file("lib64/" + name, data, 0o755)
    add_file("usr/lib64/" + name, data, 0o755)
    add_symlink("lib/" + name, "/lib64/" + name)
    add_symlink("usr/lib/" + name, "/lib64/" + name)


def add_ldd_libs(binary):
    try:
        out = subprocess.check_output(
            ["ldd", binary], stderr=subprocess.DEVNULL, text=True, timeout=10)
    except Exception:
        out = ""
    found = False
    for line in out.splitlines():
        if "=>" not in line:
            continue
        left, right = line.split("=>", 1)
        name = os.path.basename(left.strip())
        path = right.strip().split(" (")[0].strip()
        if name and path.startswith("/") and os.path.exists(path):
            add_lib(name, path)
            found = True
    if not found:
        for lib in ("libpixman-1.so.0", "libselinux.so.1", "libtinfo.so.6",
                    "libsodium.so.26", "libacl.so.1", "libgpm.so.2",
                    "libpcre2-8.so.0", "libgcc_s.so.1"):
            add_lib(lib, os.path.join(LIBDIR, lib))


def add_tree(src_root, dst_root):
    if not os.path.isdir(src_root):
        return
    for dirpath, dirnames, filenames in os.walk(src_root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        rel = os.path.relpath(dirpath, src_root)
        dst_dir = dst_root if rel == "." else dst_root + "/" + rel.replace(os.sep, "/")
        add_dir(dst_dir, stat.S_IMODE(os.stat(dirpath).st_mode) or 0o755)
        for fn in filenames:
            p = os.path.join(dirpath, fn)
            try:
                st = os.lstat(p)
            except OSError:
                continue
            dst = dst_dir + "/" + fn
            if stat.S_ISLNK(st.st_mode):
                add_symlink(dst, os.readlink(p))
            elif stat.S_ISREG(st.st_mode):
                data = open(p, "rb").read()
                mode = 0o755 if (st.st_mode & 0o111) else 0o644
                add_file(dst, data, mode)


def find_default_claude():
    explicit = os.environ.get("TINYOS_CLAUDE_BIN", "")
    if explicit:
        return explicit if os.path.isfile(explicit) else ""
    home = os.path.expanduser("~")
    patterns = [
        os.path.join(home, ".config", "Claude-3p", "claude-code-vm", "*", "claude"),
        os.path.join(home, ".config", "Claude-3p", "claude-code", "*", "*", "claude"),
        os.path.join(home, ".local", "share", "claude", "versions", "*", "claude"),
    ]
    found = []
    for pat in patterns:
        found.extend(glob.glob(pat))
    found = [p for p in found if os.path.isfile(p) and os.access(p, os.X_OK)]
    if found:
        return sorted(found)[-1]
    return shutil.which("claude") or ""


def find_vim_runtime(vim_bin):
    if VIM_RUNTIME:
        return VIM_RUNTIME if os.path.isdir(VIM_RUNTIME) else ""
    try:
        out = subprocess.check_output(
            [vim_bin, "--version"], stderr=subprocess.DEVNULL, text=True, timeout=5)
        m = re.search(r"VIM - Vi IMproved\s+(\d+)\.(\d+)", out)
        if m:
            cand = "/usr/share/vim/vim%s%s" % (m.group(1), m.group(2))
            if os.path.isdir(cand):
                return cand
    except Exception:
        pass
    dirs = sorted(glob.glob("/usr/share/vim/vim[0-9]*"))
    return dirs[-1] if dirs else ""


def default_guest_env():
    """Proxy settings for the guest, rewriting host loopback to QEMU slirp."""
    keys = ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy",
            "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy")
    vals = {k: os.environ[k] for k in keys if os.environ.get(k)}
    for upper, lower in (("HTTPS_PROXY", "https_proxy"), ("HTTP_PROXY", "http_proxy"),
                         ("ALL_PROXY", "all_proxy")):
        if not vals.get(upper) and vals.get(lower):
            vals[upper] = vals[lower]
        if not vals.get(lower) and vals.get(upper):
            vals[lower] = vals[upper]

    def rewrite(v):
        return re.sub(
            r"(?i)^([a-z0-9+.-]+://)?(127\.0\.0\.1|localhost|\[::1\])(?=[:/]|$)",
            lambda m: (m.group(1) or "") + "10.0.2.2", v)

    lines = []
    for k in keys:
        if k not in vals:
            continue
        v = vals[k]
        if "PROXY" in k.upper() and k.upper() != "NO_PROXY":
            v = rewrite(v)
        lines.append("export %s=%s" % (k, shlex.quote(v)))
    return ("\n".join(lines) + "\n").encode() if lines else b""


def main():
    out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "build", "rootfs.cpio")
    os.makedirs(os.path.dirname(os.path.abspath(out)), exist_ok=True)

    # Directories
    for d, mode in [
        ("dev", 0o755), ("proc", 0o755), ("sys", 0o755), ("tmp", 0o1777),
        ("root", 0o700), ("etc", 0o755), ("bin", 0o755), ("sbin", 0o755),
        ("usr", 0o755), ("usr/bin", 0o755), ("usr/sbin", 0o755),
        ("home", 0o755), ("var", 0o755), ("var/tmp", 0o1777), ("mnt", 0o755),
        ("run", 0o755), ("lib", 0o755), ("lib64", 0o755),
        ("usr/lib", 0o755), ("usr/lib64", 0o755),
    ]:
        add_dir(d, mode)

    # Dynamic loader and glibc library stubs, used by dynamically linked binaries.
    for lib in GLIBC_LIBS:
        add_lib(lib, os.path.join(LIBDIR, lib))

    vim_installed = False
    if not MINIMAL and VIM_BIN and os.path.isfile(VIM_BIN) and os.access(VIM_BIN, os.X_OK):
        vim_installed = True
        add_dir("opt", 0o755)
        add_dir("opt/vim", 0o755)
        add_file("opt/vim/vim", open(VIM_BIN, "rb").read(), 0o755)
        add_ldd_libs(VIM_BIN)
        rt = find_vim_runtime(VIM_BIN)
        if rt:
            add_tree(rt, rt.lstrip("/"))
        # Runtime overrides shared by all users (filetype plugins, templates).
        add_tree("/usr/share/vim/vimfiles", "usr/share/vim/vimfiles")
        # Vim needs terminfo for the serial console's TERM (xterm-256color etc.).
        seen_ti = set()
        for ti_root, dst in (("/usr/share/terminfo", "usr/share/terminfo"),
                             ("/lib/terminfo", "lib/terminfo")):
            if not os.path.isdir(ti_root):
                continue
            real = os.path.realpath(ti_root)
            if real in seen_ti:
                continue
            seen_ti.add(real)
            add_tree(ti_root, dst)

    # Optional Claude Code CLI binary and CA trust store.
    claude_bin = "" if MINIMAL else find_default_claude()
    if claude_bin and os.path.exists(claude_bin):
        add_dir("opt", 0o755)
        add_dir("opt/claude", 0o755)
        add_file("opt/claude/claude", open(claude_bin, "rb").read(), 0o755)
        add_symlink("bin/claude", "/opt/claude/claude")

        # CA trust store so TLS clients (Bun/Claude) can verify api.anthropic.com.
        ca_data = None
        for ca_src in (
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/ssl/cert.pem",
            "/etc/pki/tls/certs/ca-bundle.crt",
        ):
            if os.path.exists(ca_src):
                ca_data = open(ca_src, "rb").read()
                break
        if ca_data:
            for d in ("etc/ssl", "etc/ssl/certs", "etc/pki", "etc/pki/tls",
                      "etc/pki/tls/certs", "etc/pki/ca-trust",
                      "etc/pki/ca-trust/extracted", "etc/pki/ca-trust/extracted/pem"):
                add_dir(d, 0o755)
            for ca_dst in ("etc/ssl/cert.pem", "etc/ssl/certs/ca-certificates.crt",
                           "etc/pki/tls/certs/ca-bundle.crt",
                           "etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem"):
                add_file(ca_dst, ca_data, 0o644)

    # Busybox + applet symlinks (prefer real vim for vi when vim is bundled).
    bb = open(BUSYBOX, "rb").read()
    add_file("bin/busybox", bb, 0o755)
    applets = subprocess.check_output([BUSYBOX, "--list"]).decode().split()
    for applet in applets:
        if vim_installed and applet in ("vi", "vim"):
            continue
        add_symlink("bin/" + applet, "/bin/busybox")
    add_symlink("sbin/init", "/bin/busybox")
    add_symlink("usr/bin/env", "/bin/busybox")
    if vim_installed:
        add_symlink("bin/vim", "/opt/vim/vim")
        add_symlink("bin/vi", "/opt/vim/vim")

    # Init and optional test scripts
    for script, target in [("init", "init"), ("test.sh", "test.sh"), ("bench.sh", "bench.sh")]:
        p = os.path.join(ROOT, "rootfs", script)
        if os.path.exists(p):
            add_file(target, open(p, "rb").read(), 0o755)

    env_data = b""
    if GUEST_ENV_FILE and os.path.exists(GUEST_ENV_FILE):
        env_data = open(GUEST_ENV_FILE, "rb").read()
    elif not MINIMAL:
        env_data = default_guest_env()
    if env_data:
        add_file("etc/tinyos.env", env_data, 0o600)

    # Basic /etc files
    add_file("etc/passwd", "root:x:0:0:root:/root:/bin/sh\n"
                           "nobody:x:65534:65534:nobody:/:/bin/false\n")
    add_file("etc/group", "root:x:0:\nnogroup:x:65534:\n")
    add_file("etc/hostname", "tinyos\n")
    add_file("etc/hosts", "127.0.0.1 localhost tinyos\n")
    add_file("etc/resolv.conf",
             "nameserver 10.0.2.3\nnameserver 10.0.2.2\noptions timeout:1 attempts:1\n")
    add_file("etc/nsswitch.conf",
             "passwd: files\ngroup: files\nhosts: files dns\n")
    add_file("etc/fstab", "proc /proc proc defaults 0 0\n")
    add_file("etc/profile", "export PATH=/bin:/sbin:/usr/bin:/usr/sbin\nexport PS1='tinyos:\\w# '\n"
                            "export EDITOR=vim\nexport VISUAL=vim\n")
    add_file("etc/issue", "TinyOS (x86_64 monolithic kernel)\\n\\n")

    # Device nodes
    add_chr("dev/console", 5, 1, 0o600)
    add_chr("dev/tty", 5, 0, 0o666)
    add_chr("dev/ttyS0", 4, 64, 0o600)
    add_chr("dev/null", 1, 3, 0o666)
    add_chr("dev/zero", 1, 5, 0o666)
    add_chr("dev/full", 1, 7, 0o666)
    add_chr("dev/random", 1, 8, 0o666)
    add_chr("dev/urandom", 1, 9, 0o666)

    # Compose cpio newc archive
    buf = bytearray()
    ino = 1
    for name, mode, data, (rmaj, rmin) in entries:
        nm = name.encode() + b"\0"
        hdr = b"070701" + b"".join(
            b"%08X" % v for v in (
                ino, mode, 0, 0, 2 if stat.S_ISDIR(mode) else 1, 0,
                len(data), 0, 0, rmaj, rmin, len(nm), 0,
            )
        )
        assert len(hdr) == 110
        buf += hdr + nm
        while len(buf) % 4:
            buf += b"\0"
        buf += data
        while len(buf) % 4:
            buf += b"\0"
        ino += 1
    # trailer
    nm = b"TRAILER!!!\0"
    hdr = b"070701" + b"".join(
        b"%08X" % v for v in (0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(nm), 0)
    )
    buf += hdr + nm
    while len(buf) % 4:
        buf += b"\0"
    with open(out, "wb") as f:
        f.write(buf)
    print("initramfs: %s (%d entries, %d bytes)%s" % (
        out, len(entries), len(buf),
        "" if not MINIMAL else " [minimal]"))

if __name__ == "__main__":
    main()
