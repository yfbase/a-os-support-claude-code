#!/bin/sh
# TinyOS automated busybox smoke/integration test.
# Run with: -append "console=ttyS0 init=/test.sh"
PASS=0
FAIL=0

check() {
    # check <name> <actual> <expected>
    if [ "$2" = "$3" ]; then
        PASS=$((PASS + 1))
        echo "PASS: $1"
    else
        FAIL=$((FAIL + 1))
        echo "FAIL: $1: got [$2] want [$3]"
    fi
}

ok() { PASS=$((PASS + 1)); echo "PASS: $1"; }
bad() { FAIL=$((FAIL + 1)); echo "FAIL: $1"; }

export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t proc proc /proc 2>/dev/null
echo "=== TinyOS busybox test suite ==="

# ---------- basic shell ----------
check "echo" "$(echo hello)" "hello"
check "uname-sysname" "$(uname -s)" "Linux"
check "uname-machine" "$(uname -m)" "x86_64"
check "pwd-root" "$(pwd)" "/"
check "cd-subshell" "$(cd /tmp && pwd)" "/tmp"
check "command-subst" "$(echo "x$(echo y)z")" "xyz"
s=""
for i in 1 2 3; do s="$s$i"; done
check "for-loop" "$s" "123"
n=0
while [ $n -lt 5 ]; do n=$((n + 1)); done
check "while-arith" "$n" "5"
check "case" "$(case foo in f*) echo yes;; *) echo no;; esac)" "yes"
f() { echo "arg:$1:$#"; }
check "function" "$(f a b c)" "arg:a:3"

# ---------- files & redirection ----------
echo test > /tmp/f
check "redirect-write" "$(cat /tmp/f)" "test"
echo more >> /tmp/f
check "redirect-append" "$(wc -l < /tmp/f | tr -d ' ')" "2"
check "pipe" "$(printf 'b\na\nc\n' | sort | tr '\n' ' ')" "a b c "
check "grep" "$(printf 'foo\nbar\n' | grep foo)" "foo"
check "sed" "$(echo abc | sed 's/b/X/')" "aXc"
check "awk" "$(awk 'BEGIN{print 6*7}')" "42"
check "expr" "$(expr 2 + 3)" "5"
check "cut" "$(echo 'a:b:c' | cut -d: -f2)" "b"
check "head-tail" "$(seq 1 10 | head -n 3 | tr '\n' ' ')" "1 2 3 "
check "tail" "$(seq 1 10 | tail -n 2 | tr '\n' ' ')" "9 10 "
check "uniq" "$(printf 'a\na\nb\n' | uniq | tr '\n' ' ')" "a b "
check "od" "$(printf 'ABC' | od -An -tx1 | tr -d ' \n')" "414243"
mkdir -p /tmp/a/b/c
check "mkdir-p" "$(cd /tmp/a/b/c && pwd)" "/tmp/a/b/c"
cp /tmp/f /tmp/a/copy
check "cp" "$(cat /tmp/a/copy)" "$(printf 'test\nmore')"
mv /tmp/a/copy /tmp/a/moved
if [ -f /tmp/a/moved ] && [ ! -e /tmp/a/copy ]; then ok "mv"; else bad "mv"; fi
i=0
while [ $i -lt 8 ]; do
    echo "version-$i" > /tmp/ovr.tmp
    mv -f /tmp/ovr.tmp /tmp/ovr
    i=$((i+1))
done
check "rename-overwrite" "$(cat /tmp/ovr)" "version-7"
if [ ! -e /tmp/ovr.tmp ]; then ok "rename-overwrite-clean"; else bad "rename-overwrite-clean"; fi
rm -f /tmp/ovr
touch /tmp/t
if [ -f /tmp/t ]; then ok "touch"; else bad "touch"; fi
ln -s /tmp/f /tmp/link
check "readlink" "$(readlink /tmp/link)" "/tmp/f"
check "follow-symlink" "$(cat /tmp/link)" "$(printf 'test\nmore')"
ln /tmp/f /tmp/hard
check "hardlink" "$(cat /tmp/hard)" "$(printf 'test\nmore')"
rm -f /tmp/hard
if [ ! -e /tmp/hard ] && [ -e /tmp/f ]; then ok "rm-hardlink"; else bad "rm-hardlink"; fi
chmod 600 /tmp/f
check "chmod" "$(stat -c %a /tmp/f)" "600"
chmod 644 /tmp/f
check "stat-size" "$(stat -c %s /tmp/f)" "10"
check "ls-file" "$(ls /tmp/a/moved)" "/tmp/a/moved"
check "find" "$(find /tmp/a -name moved)" "/tmp/a/moved"
rm -rf /tmp/a
if [ ! -e /tmp/a ]; then ok "rm-rf"; else bad "rm-rf"; fi
check "printf" "$(printf '%s=%d\n' x 42)" "x=42"

# ---------- larger files / checksums ----------
dd if=/dev/zero of=/tmp/zeros bs=1024 count=64 2>/dev/null
check "dd-64k" "$(wc -c < /tmp/zeros | tr -d ' ')" "65536"
rm -f /tmp/zeros
check "md5sum" "$(printf abc | md5sum | cut -d' ' -f1)" "900150983cd24fb0d6963f7d28e17f72"
check "sha256sum" "$(printf abc | sha256sum | cut -d' ' -f1)" "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
dd if=/dev/zero bs=1024 count=200 2>/dev/null | wc -c > /tmp/pipecnt
check "big-pipe" "$(cat /tmp/pipecnt | tr -d ' ')" "204800"
check "sigpipe-yes-head" "$(yes 2>/dev/null | head -n 3 | wc -l | tr -d ' ')" "3"
tar -cf /tmp/t.tar /tmp/f 2>/dev/null
if tar -tf /tmp/t.tar 2>/dev/null | grep -q 'tmp/f'; then ok "tar"; else bad "tar"; fi
rm -f /tmp/t.tar /tmp/pipecnt

# ---------- devices ----------
echo x > /dev/null
check "dev-null" "$(wc -c < /dev/null | tr -d ' ')" "0"
check "dev-zero" "$(head -c 16 /dev/zero | wc -c | tr -d ' ')" "16"
check "dev-urandom" "$(head -c 32 /dev/urandom | wc -c | tr -d ' ')" "32"
check "dev-fd" "$({ echo hi >&2; } 2>&1 | cat)" "hi"

# ---------- procfs / system info ----------
if ps | grep -q 'PID'; then ok "ps"; else bad "ps"; fi
if ps | grep -q '/test.sh'; then ok "ps-test-script"; else bad "ps-test-script"; fi
if free | grep -q 'Mem:'; then ok "free"; else bad "free"; fi
if cat /proc/meminfo | grep -q 'MemTotal:'; then ok "proc-meminfo"; else bad "proc-meminfo"; fi
if cat /proc/cpuinfo | grep -q 'processor'; then ok "proc-cpuinfo"; else bad "proc-cpuinfo"; fi
if cat /proc/version | grep -q 'Linux version'; then ok "proc-version"; else bad "proc-version"; fi
if cat /proc/uptime | grep -q '\.'; then ok "proc-uptime"; else bad "proc-uptime"; fi
check "proc-self-status" "$(cat /proc/self/status | grep '^Name:' | awk '{print $2}')" "cat"
if cat /proc/self/maps | grep -q '400000-'; then ok "proc-maps"; else bad "proc-maps"; fi
if cat /proc/self/cmdline | tr '\0' ' ' | grep -q 'cat'; then ok "proc-cmdline"; else bad "proc-cmdline"; fi
check "proc-exe" "$(readlink /proc/self/exe)" "/bin/readlink"
check "proc-root" "$(readlink /proc/self/root)" "/"
check "proc-statm-fields" "$(cat /proc/self/statm | wc -w | tr -d ' ')" "7"
echo fdtest > /tmp/fdt
exec 9</tmp/fdt
check "proc-fd-link" "$(readlink /proc/$$/fd/9)" "/tmp/fdt"
exec 9<&-
rm -f /tmp/fdt
if mount | grep -q 'on /proc type proc'; then ok "mount"; else bad "mount"; fi
if df | grep -q '/proc'; then ok "df"; else bad "df"; fi
if dmesg | grep -q 'TinyOS'; then ok "dmesg"; else bad "dmesg"; fi
if uptime | grep -q 'up'; then ok "uptime"; else bad "uptime"; fi
if date | grep -q '202'; then ok "date"; else bad "date"; fi
check "nproc" "$(nproc)" "1"
check "sysinfo-mem" "$(free | awk '/Mem:/{ if ($2 > 1000) print "big"; else print "small" }')" "big"

# ---------- processes & signals ----------
(exit 7)
check "exit-status" "$?" "7"
sleep 0.05 &
p=$!
wait $p
check "background-wait" "$?" "0"
sleep 5 &
p=$!
kill -TERM $p
wait $p 2>/dev/null
st=$?
if [ $st -eq 143 ] || [ $st -eq 143 ]; then ok "sigterm-wait-status"; else bad "sigterm-wait-status($st)"; fi
out="$( { echo one; echo two; } | while read l; do echo "got:$l"; done )"
check "pipeline-loop" "$out" "got:one
got:two"
trap 'echo GOT_USR1' USR1
(sleep 0.2; kill -USR1 $$) &
sleep 0.6
trap - USR1
ok "signal-usr1-survived"
if kill -0 $$ 2>/dev/null; then ok "kill-0"; else bad "kill-0"; fi
timeout 1 sleep 5
if [ $? -eq 143 ]; then ok "timeout"; else bad "timeout"; fi
out="$(sh -c 'echo child-ok')"
check "sh-c" "$out" "child-ok"
out="$(xargs echo <<EOF
a b c
EOF
)"
check "xargs" "$out" "a b c"


# ---------- more filesystem / memory / signals ----------
echo stdin > /tmp/in
check "redirect-in" "$(cat < /tmp/in)" "stdin"
mkfifo /tmp/fifo
(echo fifo-msg > /tmp/fifo) &
sleep 0.1
check "fifo" "$(cat /tmp/fifo)" "fifo-msg"
wait
rm -f /tmp/fifo
mkdir -p /mnt/t
mount -t tmpfs none /mnt/t
if mount | grep -q '/mnt/t'; then ok "tmpfs-mount"; else bad "tmpfs-mount"; fi
echo tmpfs > /mnt/t/x
check "tmpfs-write" "$(cat /mnt/t/x)" "tmpfs"
umount /mnt/t
if mount | grep -q '/mnt/t'; then bad "umount"; else ok "umount"; fi
rmdir /mnt/t
check "sort-big" "$(seq 1 5000 | sort -rn | head -n 1 | tr -d ' ')" "5000"
check "big-pipe-1m" "$(dd if=/dev/zero bs=1024 count=1024 2>/dev/null | wc -c | tr -d ' ')" "1048576"
dd if=/dev/urandom of=/tmp/u bs=1024 count=256 2>/dev/null
a="$(md5sum < /tmp/u | cut -d' ' -f1)"
b="$(md5sum /tmp/u | cut -d' ' -f1)"
rm -f /tmp/u
check "urandom-file-md5" "$a" "$b"
sleep 10 &
p=$!
kill -KILL $p
wait $p 2>/dev/null
st=$?
if [ $st -eq 137 ]; then ok "sigkill-status"; else bad "sigkill-status($st)"; fi
sleep 5 &
p=$!
sleep 0.1
kill -STOP $p
sleep 0.1
kill -CONT $p
kill -TERM $p
wait $p 2>/dev/null
st=$?
if [ $st -eq 143 ]; then ok "sigstop-cont"; else bad "sigstop-cont($st)"; fi

# ---------- summary ----------
echo "=== RESULT: PASS=$PASS FAIL=$FAIL ==="
if [ $FAIL -eq 0 ]; then echo "ALL TESTS PASSED"; else echo "SOME TESTS FAILED"; fi
sync
poweroff -f
sleep 5
