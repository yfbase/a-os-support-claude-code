# TinyOS

TinyOS 是一个用 **xmake** 构建的、面向 QEMU (x86_64) 的精简 **宏内核** 操作系统内核。
内核将进程调度、内存管理、VFS/文件系统、设备驱动、终端与信号等全部实现在内核态，
可以直接启动静态链接的 **BusyBox**（1.38.0），并进入可用的交互式 shell。

- 架构：x86_64 长模式，单 CPU，宏内核（~9000 行 C/汇编）
- 引导：Multiboot1 + QEMU `-kernel`（内核用 ELF32 容器包装 ELF64 镜像）
- 根文件系统：内建 newc cpio initramfs + 内存文件系统（ramfs/tmpfs）+ procfs
- 用户态：ELF64 静态/动态（glibc）加载器（含 `#!` 脚本）、完整 fork/exec/wait/exit、
  POSIX 线程（clone3）/信号、管道、TTY；可在 QEMU 中运行 **BusyBox**、**Vim** 与 **Claude Code CLI**

## 架构总览

```
                 +---------------------------------------------+
  用户态         |   BusyBox /bin/busybox, /bin/{vim,vi,claude} |
                 |   Vim runtime + terminfo, /init, /test.sh    |
                 +----------------------+----------------------+
                                        | syscall / 中断 / 异常
                 +----------------------+----------------------+
  内核态         |  syscall.c    trap.c    signal.c            |
  (单地址空间)   |  proc.c(ELF/fork/exec/exit/wait)  sched.c    |
                 |  mm.c / vmm.c / pmm.c / kheap.c              |
                 |  vfs.c  ramfs.c  procfs.c  pipe.c  cpio.c    |
                 |  tty.c  serial.c  pic.c  pit.c  rtc.c        |
                 |  net.c (PCI/e1000 + ARP/IPv4/UDP/TCP + socket)|
                 |  power.c  time.c  string.c  printk.c         |
                 +----------------------+----------------------+
                                        | 硬件访问
                 +----------------------+----------------------+
                 |  GDT/IDT/TSS, PIT 100Hz, 8259 PIC, 16550     |
                 |  串口 COM1 (IRQ4), e1000 PCI NIC, CMOS RTC   |
                 |  QEMU 关机端口                               |
                 +---------------------------------------------+
```

### 启动流程

1. `src/boot/boot.S`：Multiboot1 入口（物理 1 MiB），建立 32 位 boot 页表（恒等映射 0–1 GiB），
   开启 PAE / LME / NXE / PG 进入 64 位长模式，清 BSS，切换至内核 64 位栈。
2. `src/kernel/main.c`：初始化串口、解析 Multiboot1 信息（内存图、cmdline、initrd 模块）、
   FPU/SSE、物理页分配器与页表、slab 堆、GDT/TSS、IDT、调度器、TTY、VFS、网络栈，
   解包 initramfs，初始化 PIC/PIT/串口中断和 `syscall` MSR，然后创建 PID 1 进程（默认 `/init`，
   可由内核命令行 `init=/path` 覆盖）并进入 idle 循环。
3. `/init` 挂载 procfs 并 `exec /bin/sh`，得到 BusyBox 交互式 shell。

### 内存布局

| 区域 | 虚拟地址 / 物理地址 | 说明 |
| --- | --- | --- |
| `.boot` 段 | 物理 `0x100000`，恒等映射 | Multiboot 头、32 位引导代码、boot 页表与 boot 栈 |
| 内核镜像 | 虚拟/物理 `0x04000000` (64 MiB) | 内核代码与数据，保留窗口 `[64 MiB, 80 MiB)` |
| physmap | `0xFFFF800000000000` 起 | 直接映射物理内存（支持最高 4 GiB） |
| 用户程序 | `0x400000` 起 | ELF PT_LOAD 段，brk 上限 64 MiB |
| 用户 mmap | 顶部 `0x7F0000000000` 向下增长 | 匿名/文件映射，最低可映射地址 `0x200000` |
| 用户栈 | 顶部 `0x7FFFFFFFE000`，向下 8 MiB | 惰性分配的 VMA |

- 每个进程拥有独立 PML4（复制内核高半部及低地址内核窗口映射），用户映射按需分配 4K 页。
- 物理页分配器使用位图（支持 ≤4 GiB）；内核堆为 slab 小对象（16–2048 B 类）+ 连续页大分配。

### 已实现功能

- **进程与调度**：`clone`/`fork`（复制地址空间）、`clone3`（支持 `CLONE_VM`/`CLONE_FILES`/
  `CLONE_SIGHAND`/`CLONE_THREAD` 等线程标志、共享 fdtable/sighand、clear_child_tid）、
  `vfork`、`execve`（ELF64 可执行文件、PIE、动态链接器 `PT_INTERP`、`#!` 脚本）、
  `wait4`（阻塞/`WNOHANG`/停止/继续状态/僵尸回收）、`exit`/`exit_group`、
  进程组/会话/控制终端、PID 1 退出时自动关机、轮转调度、100 Hz PIT 时钟。
- **内存管理**：`brk`、`mmap`/`munmap`/`mprotect`/`mremap`/`msync`/`madvise`、惰性缺页、
  文件映射按需读入、写保护页故障处理、`mm_fork` 深拷贝。
- **信号**：标准信号（1–31）的 pending/blocked/sigaction、`rt_sigreturn`、默认动作、
  `kill`/`tkill`/`tgkill`、`rt_sigprocmask`/`rt_sigsuspend`/`rt_sigpending`、
  `SIGCHLD`/`SIGALRM`/`SIGPIPE`/`SIGSEGV` 等、用户态 sigframe 构造与恢复、
  停止/继续（`SIGSTOP`/`SIGCONT`）并正确恢复被中断的 `nanosleep`；
  sigframe 采用 Linux x86_64 `rt_sigframe` 布局（含 `siginfo_t`、`ucontext_t` 寄存器与 `si_addr`）。
- **VFS**：inode/file/mount 抽象；ramfs（目录、普通文件、符号链接、硬链接、设备节点、FIFO）；
  procfs（`meminfo`、`cpuinfo`、`uptime`、`version`、`mounts`、`loadavg`、`filesystems`、
  `stat`、`devices`、`cmdline` 以及每个进程的 `stat`/`status`/`statm`/`cmdline`/`comm`/`maps`/`exe`/`cwd`/`root`/`fd`/`ns`，
  其中 `/proc/<pid>/fd/<n>` 为可 readlink 的文件描述符符号链接）；
  管道与 FIFO（32 KiB 环形缓冲，阻塞/非阻塞/`SIGPIPE`/`poll`）；`mount`/`umount2`（`proc`、`ramfs`、`tmpfs`）。
- **终端与驱动**：16550 串口 COM1（中断接收）、termios 行规程（规范/原始模式、回显、
  ISIG 信号、VEOF）、`ioctl`（`TCGETS`/`TCSETS`/`TCGETS2`/`TCSETS2`、窗口大小、前台进程组、`TIOCSTI` 等）、
  `/dev/{console,tty,ttyS0,null,zero,full,random,urandom}`、8259 PIC、PIT、CMOS RTC、
  QEMU 关机/重启端口。
- **网络**：QEMU 用户态网络（slirp）下的 **Intel e1000 (82540EM) PCI 网卡驱动**（MMIO +
  轮询收包/TX 描述符环，由 PIT 时钟中断与阻塞流程驱动）；**ARP、IPv4、UDP、TCP** 协议栈，
  静态配置 `10.0.2.15/24`、网关 `10.0.2.2`、DNS `10.0.2.3`；支持 UDP 收发与面向连接的
  TCP 客户端（SYN/SYN-ACK、MSS 协商、接收/发送环形缓冲、滑动窗口、累计 ACK、超时重传、
  FIN/RST 关闭）；socket 系统调用（`socket`/`connect`/`bind`/`sendto`/`recvfrom`/
  `sendmsg`/`recvmsg`/`sendmmsg`/`recvmmsg`/`getsockname`/`getpeername`/`setsockopt`/
  `getsockopt`/`shutdown`），支持阻塞/非阻塞、`poll`/`epoll` 就绪通知，可完成 DNS 解析与
  HTTPS/TLS（由用户态库实现）对话。
- **系统调用**：约 190 个 Linux x86_64 兼容系统调用（文件/目录/权限/时间/进程/信号/
  内存/轮询 `poll`/`ppoll`/`select`/`pselect6`/`epoll_create1`/`epoll_ctl`/`epoll_pwait`/
  `eventfd2`/`close_range`/`futex`/`nanosleep`/`alarm`/`setitimer`/
  `timer_create`/`timer_settime`/`timer_gettime`/`timer_delete`/
  `getrandom`/`sysinfo`/`uname`/`prlimit64`、BSD socket 等）；未实现调用返回 `-ENOSYS`。
- **内置应用**：默认 initramfs 会把宿主机的 **Claude Code CLI** 与 **Vim**（二进制、
  动态库、Vim runtime 语法/插件文件和 terminfo）一起打包进 guest，`/bin/claude`、
  `/bin/vim`、`/bin/vi` 开箱即用，默认 `EDITOR`/`VISUAL` 为 vim。
- **其他**：`/proc/sys/kernel` 风格的 `syslog`（`dmesg`）、`/dev/urandom`（xorshift64*）、
  内核日志环形缓冲、`kprintf`/`panic`。

## 目录结构

```
xmake.lua             xmake 构建配置（编译、链接、ELF32 包装、rootfs 打包、QEMU 运行）
linker.ld             链接脚本（.boot 在 1MiB，内核镜像在 64MiB）
scripts/elf32.py      将 ELF64 内核包装为 QEMU -kernel 可加载的 ELF32 容器
scripts/mkrootfs.py   打包 BusyBox + Vim + Claude Code + /init + /dev + /etc 为 newc cpio
scripts/run-qemu.sh   默认启动脚本（xmake run 调用）：代理中继 + 2G 内存 + 默认 rootfs
scripts/test.sh       一键构建并运行 QEMU 自动化测试套件（使用极简 rootfs）
scripts/run-claude.sh 兼容旧用法：打包单独的 rootfs-claude.cpio 并启动 QEMU
scripts/proxy_relay.py 本机 HTTP CONNECT 中继（并发重试卡顿的代理隧道）
rootfs/init           PID 1 启动脚本（挂载 procfs 并启动交互 shell）
rootfs/test.sh        BusyBox 自动化测试脚本（由 init=/test.sh 运行）
src/boot/boot.S       Multiboot1 入口、32→64 位长模式切换
src/arch/x86_64/      GDT/TSS/IDT/syscall MSR/cpu.c、isr.S（中断/异常/syscall 入口、上下文切换）
src/kernel/           内核主体：main、sched、trap、syscall、proc、elf、signal、mm、vmm、pmm、
                      kheap、vfs 相关、ramfs、procfs、pipe、eventpoll、net、cpio、time、string、printk
src/fs/vfs.c          VFS 核心（路径解析、挂载、文件操作、getdents64、statfs）
src/drivers/          serial、tty、pic、pit、rtc、power
src/include/          内核头文件
```

## 构建与运行

依赖：`xmake`、`gcc`（x86_64-elf 裸机可用）、`python3`、`qemu-system-x86_64`、
`/usr/bin/busybox`（静态链接 x86_64 版本；也可通过环境变量 `BUSYBOX=/path/to/busybox` 指定）。
默认镜像还会自动打包宿主机的 `/usr/bin/vim`（含 `ldd` 依赖的共享库、`/usr/share/vim/vim*`
runtime 和 terminfo）以及自动发现的 Claude Code CLI 二进制；可用环境变量
`TINYOS_VIM_BIN`/`TINYOS_CLAUDE_BIN` 显式指定，`TINYOS_MINIMAL=1` 可打不含它们的精简镜像。

```bash
# 编译内核并生成默认 build/rootfs.cpio（含 BusyBox + Vim + Claude Code，约 360 MB）
xmake

# 直接启动 QEMU（2G 内存，自动启动代理中继并写入 guest 代理环境）：
# 进入 shell 后可直接使用 vim 编辑文件、claude 进入 TUI
xmake run

# 如果在真实终端中手动启动（默认镜像需 2G 内存）
qemu-system-x86_64 -m 2G \
  -cpu "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt,+cx16,+lahf_lm" \
  -kernel build/linux/x86_64/release/tinyos.elf \
  -initrd build/rootfs.cpio \
  -append "console=ttyS0" \
  -netdev user,id=net0 -device e1000,netdev=net0 \
  -display none -chardev stdio,id=ser0,signal=off -serial chardev:ser0 \
  -monitor none -no-reboot
```

`xmake run` 实际执行 `scripts/run-qemu.sh`：它在宿主有 HTTP(S) 代理时启动
`scripts/proxy_relay.py`，把 relay 地址写入 guest 的 `/etc/tinyos.env`，
重新打包默认 initramfs 后以 2G 内存启动 QEMU。手动启动不经过该脚本时，
可照常进入 shell，并在 guest 中自行导出代理变量（见下文）。

启动日志会显示 `[net] e1000 at ...` 与 `[net] ip=10.0.2.15 gw=10.0.2.2 dns=10.0.2.3`；
`/etc/resolv.conf` 已指向 `10.0.2.3`，可用 BusyBox 验证网络：

```bash
nslookup api.anthropic.com
wget -O - http://10.0.2.2:8000/   # 访问宿主机 127.0.0.1:8000 上的服务
```

退出 shell 可执行 `poweroff` 或 `poweroff -f`。串口复用器已关闭（`signal=off`），
因此 `Ctrl+C` 会作为 `^C` 发送给 guest 内的前台程序，而不会直接杀掉 QEMU；
需要退出 QEMU 时请在 guest 中执行 `poweroff -f`，或直接关闭终端/终止启动脚本。

### 自动化测试

```bash
./scripts/test.sh
```

该脚本执行 `xmake`，再用 `TINYOS_MINIMAL=1` 生成只含 BusyBox 的
`build/rootfs-test.cpio`，然后以 `init=/test.sh` 启动 QEMU 运行 `rootfs/test.sh` 中的
88 项 BusyBox 集成测试（shell 语法、重定向、管道、文件系统操作、校验和、tar、
多级/大队列管道、设备节点、procfs、进程/后台作业、信号及处理函数、`SIGKILL`/`SIGSTOP`/
`SIGCONT`、超时、FIFO、tmpfs 挂载卸载、大文件与大量行排序、文件重命名覆盖、
procfs `statm`/`fd`/`root` 等），
要求输出 `ALL TESTS PASSED` 且 QEMU 正常退出。也可以用

```bash
qemu-system-x86_64 -m 256M \
  -cpu "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt,+cx16,+lahf_lm" \
  -kernel build/linux/x86_64/release/tinyos.elf -initrd build/rootfs.cpio \
  -append "console=ttyS0 init=/test.sh" \
  -display none -serial stdio -monitor none -no-reboot
```

手动观察测试输出。

## 使用 Vim 编辑文件

`xmake run` 启动的默认系统已安装真实 Vim（不是 BusyBox 的精简 vi）：

```bash
vim /tmp/note.txt     # 或 vi /tmp/note.txt
```

- `/bin/vim` 与 `/bin/vi` 都指向 `/opt/vim/vim`；Vim runtime（语法高亮、filetype 插件、
  `defaults.vim`）位于 `/usr/share/vim/vim92/`，terminfo 位于 `/usr/share/terminfo/`，
  `TERM` 默认为 `xterm-256color`，`EDITOR`/`VISUAL` 默认为 `vim`。
- 根文件系统是内存中的 ramfs，可直接用 `:w path` 保存修改；关机后修改不会持久化到宿主机。
- 常用操作：`i` 进入插入模式，`Esc` 退出插入模式，`:wq` 保存退出，`:q!` 放弃退出。
- 内核已实现 POSIX timer 系统调用（`timer_create` 等），Vim 搜索超时和插入模式不会出现
  `E1286: Could not set timeout`。

## 运行 Claude Code CLI

TinyOS 已加入运行 Claude Code CLI（Bun 编译的 glibc 动态可执行文件）所需的支持：
动态链接器与 glibc 共享库、`mmap`/`madvise` 大地址空间布局、`epoll`/`eventfd`/`close_range`、
pthread 线程（`clone3` + `futex` + 线程组退出）、Linux 兼容信号帧（`rt_sigframe`/`ucontext`）、
`termios2` ioctl、procfs 的 `/proc/self/{fd,ns,statm,root}`，以及 e1000 网卡驱动与
ARP/IPv4/UDP/TCP 协议栈和 BSD socket 数据通道。`mkrootfs.py` 在打包 Claude 时还会写入
`/etc/resolv.conf`、`/etc/nsswitch.conf` 与系统 CA 根证书，供 DNS 与 TLS 校验使用。

默认的 `build/rootfs.cpio`（即 `xmake run` 使用的镜像）已经同时包含 Claude Code 和 Vim；
`./scripts/run-claude.sh` 仍保留为兼容入口，会生成单独的 `build/rootfs-claude.cpio`（同样含 Vim）：

```bash
# 推荐：直接 xmake run，guest 中已有 claude 与 vim
xmake run

# 兼容旧用法：生成独立的 build/rootfs-claude.cpio 并启动 QEMU
./scripts/run-claude.sh

# 或自行指定 Claude 二进制并只生成 initramfs
TINYOS_CLAUDE_BIN=/path/to/claude python3 scripts/mkrootfs.py build/rootfs-claude.cpio

# 手动启动（Claude CLI 需要较大内存，建议 -m 2G；必须添加 e1000 用户态网络）
qemu-system-x86_64 -m 2G \
  -cpu "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt,+cx16,+lahf_lm" \
  -kernel build/linux/x86_64/release/tinyos.elf \
  -initrd build/rootfs-claude.cpio \
  -append "console=ttyS0" \
  -netdev user,id=net0 -device e1000,netdev=net0 \
  -display none -serial stdio -monitor none -no-reboot
```

进入 shell 后（已设置 `HOME=/root`，`claude` 位于 `/bin/claude`）：

```bash
claude --version          # 2.1.347 (Claude Code)
claude --help
claude --print hi         # 未登录/无凭据时输出：Not logged in · Please run /login
claude                    # 首次运行进入主题选择 -> 登录方式选择（订阅账号 / API Key 等）
```

网络与代理说明：

- 内核网络栈使用 QEMU slirp 的固定地址（guest `10.0.2.15`，网关/宿主机 `10.0.2.2`，
  DNS `10.0.2.3`），在 `run-claude.sh` 与 `xmake run` 中已自动添加
  `-netdev user,id=net0 -device e1000,netdev=net0`。
- `scripts/run-claude.sh` 会自动读取宿主机的 `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`
  （大小写均可）。若检测到 HTTP(S) 代理，脚本会先在宿主机启动
  `scripts/proxy_relay.py`（监听 `127.0.0.1:17897` 起的空闲端口），并把 guest 内所有
  代理变量（包括 `ALL_PROXY`）统一设为该中继的 `http://10.0.2.2:<端口>`，写入
  initramfs 的 `/etc/tinyos.env` 并由 `/init` 加载；若没有代理，则直接把
  `127.0.0.1`/`localhost` 改写为 guest 可达的 `10.0.2.2`。
  中继用于缓解宿主机代理偶发的“CONNECT 成功但 TLS ClientHello 无响应”卡顿：
  它收到首个请求字节后若上游迟迟不回，会并发开新的 CONNECT 隧道并重放首包，
  任一隧道先返回即转发，避免 Claude 10 秒连通性预检失败。
  调试可加 `TINYOS_RELAY_VERBOSE=1 ./scripts/run-claude.sh` 查看中继日志；
  `TINYOS_CLAUDE_NO_RELAY=1` 可禁用中继。
- 手动启动（不经 `run-claude.sh`）时，可在 guest shell 中自行设置代理：
  `export HTTPS_PROXY=http://10.0.2.2:7897 HTTP_PROXY=http://10.0.2.2:7897`
  （将端口换成宿主机代理端口；guest 通过 `10.0.2.2` 访问宿主机回环地址）。
  也可以手动运行中继：`python3 scripts/proxy_relay.py --listen 127.0.0.1:17897
  --upstream http://127.0.0.1:7897`，再在 guest 中设置
  `export HTTPS_PROXY=http://10.0.2.2:17897 ALL_PROXY=http://10.0.2.2:17897`。
- 登录凭据不会自动从宿主机复制进 guest。可在 guest 中通过 `claude` 的登录流程认证，
  或临时导出 API Key：`export ANTHROPIC_API_KEY=sk-ant-...` 后再运行 `claude`。
- 首次启动 Claude 时会连接 `api.anthropic.com` / `platform.claude.com` 做连通性检查；
  通过后显示主题选择与登录方式菜单（其中第 3 项为 3rd-party platform，可进入第三方
  Bedrock / Microsoft Foundry / Google Vertex AI 等配置），也可在 TUI 中配置第三方网关。
  正常时不再出现 `EAI_AGAIN` 或 `Unable to connect to Anthropic services`。
- 串口终端使用 `-chardev stdio,id=ser0,signal=off`，`Ctrl+C` 会被送入 guest：
  TUI 中按 Claude Code 的提示（如连按两次 Ctrl+C 退出 TUI），shell 中则中断当前命令；
  不会退出 QEMU。退出 QEMU 请在 shell 中执行 `poweroff -f`（或关闭终端）。

## 已知限制

- 单 CPU，非抢占式内核（内核态主要在关中断下运行，阻塞点显式调用 `schedule()`；
  用户态由 PIT 时钟抢占）。不支持 SMP。
- `fork` 复制整个地址空间（非写时复制）；支持用户态 pthread 线程（`clone3` 的 `CLONE_VM`/
  `CLONE_FILES`/`CLONE_SIGHAND`/`CLONE_THREAD`），但无线程取消/`robust_list` 等高级特性，
  无内核线程。
- 无磁盘驱动与持久化文件系统：根文件系统来自 initramfs，其余为 ramfs/tmpfs；无块设备。
  默认 initramfs 约 360 MB（含 Claude Code 与 Vim runtime），启动需 2G 内存；
  自动化测试使用 `TINYOS_MINIMAL=1` 的精简 rootfs。
- 网络仅实现 QEMU 用户态网络下的单网卡 e1000 + 静态 IPv4 客户端栈：
  支持 ARP、UDP、面向连接 TCP（主动 connect）、DNS 与 HTTPS 等客户端场景；
  暂不支持 DHCP、IPv6、IP 分片重组、ICMP、TCP 监听/accept（服务端）、
  `AF_UNIX`/`AF_NETLINK`/原始套接字及回环地址 `127.0.0.1` 通信。
  无图形/帧缓冲控制台（仅串口 TTY）。
- 仅支持 x86_64-v2 级别 CPU 特性（SSE4.2/POPCNT/CX16/LAHF，不支持 AVX），
  以满足 BusyBox 静态二进制的需求。
- 交互式 BusyBox ash 的行编辑会在提示符前输出终端光标位置查询 `ESC[6n`；
  在真实终端（或支持 DSR 回复的终端）中会由终端自动应答而不显示，
  若将 QEMU 串口接入非终端管道则可能在提示符处看到该转义序列（不影响命令执行）。
- 自动化测试或非交互脚本建议通过 `-append "... init=/test.sh"` 或 `sh -c ...` 运行。
