# TinyOS 开发会话记录

- 日期：2026-12-17 ~ 2026-12-18
- 项目：`test-xmake`（C 版 TinyOS）+ `tinyos-rs`（Rust `no_std` 重写版）
- 说明：本文件是本次开发会话的整理记录，已去除宿主用户名、绝对路径、代理地址和任何本机环境配置。

## 用户需求时间线

1. 使用 xmake 构建一个可在 QEMU 使用的精简 x86_64 宏内核，支持 BusyBox。
2. 讨论 C++ 改造与效率差异。
3. 询问文件系统实现方式。
4. 添加 Claude Code CLI 支持，使 Claude Code 能在 guest 中运行。
5. 修复 Claude 无法连接 Anthropic 服务、代理配置相关问题。
6. 接管 Ctrl+C，避免串口终端中 Ctrl+C 直接退出 QEMU。
7. 添加 Vim 支持，并让 Vim 与 Claude Code 一起默认加载（`xmake run` 直接可用）。
8. 将项目 Rust 化：创建新的 Rust `no_std` 项目，贴合 Rust 风格，收缩 `unsafe` 范围，实现与 C 版本一致的目标。
9. 询问 Claude Code rootfs 的构建方式与跨机器可移植性。
10. 提交 GitHub 前的隐私审计（Rust 项目与 C 项目）。
11. 将本会话记录保存到项目目录。

## 阶段一：C 版 TinyOS（xmake）

完成一个运行在 QEMU 的 x86_64 单 CPU 宏内核：

- Multiboot1 ELF32 包装加载 ELF64 高半内核，内核虚拟基址 `0xFFFFFFFF80000000`，物理加载地址 `0x04000000`。
- 物理页位图分配器、内核 slab/大块堆、每进程页表与 VMA。
- 进程调度、fork/clone/clone3、ELF/PIE/脚本 exec、信号与 POSIX 定时器。
- VFS（ramfs/tmpfs、procfs、mounts）、CPIO initramfs、管道/FIFO、eventfd、epoll。
- TTY（termios 规范/非规范模式、Ctrl+C 信号接管）、串口中断、PIC/PIT/CMOS RTC。
- 网络：e1000、ARP、IPv4、UDP、TCP 客户端与 socket 系统调用。
- 约 190 个 Linux x86_64 系统调用。
- 集成测试：BusyBox 测试脚本共 88 项，最终结果 `PASS=88 FAIL=0 / ALL TESTS PASSED`。

配套运行环境：

- `scripts/mkrootfs.py` 从宿主机打包 BusyBox、Vim（二进制/运行时/terminfo）、Claude Code CLI、glibc、CA 证书、代理环境文件到 newc CPIO（`build/rootfs.cpio`）。
- `scripts/run-qemu.sh` 检测宿主代理并启动 `scripts/proxy_relay.py`，将 guest 代理指向 QEMU slirp 可达的 `10.0.2.2:<relay端口>`；宿主机 `~/.claude` 配置和 API key 不会复制进 guest。
- `scripts/test.sh` 使用 `TINYOS_MINIMAL=1` 构建最小 rootfs 并运行 88 项测试。

## 阶段二：Rust `no_std` 重写（tinyos-rs）

### 结构与实现

- 目标：`x86_64-unknown-none`，`#![no_main] #![no_std]`，静态重定位、kernel code model、禁用 red zone 与 SSE/AVX。
- 链接脚本 `linker.ld`：Multiboot `.boot` 低地址段 + 高半 `.text/.rodata/.data/.bss`。
- 汇编：`asm/boot.S`（32→64 位引导）、`asm/isr.S`（异常/中断桩、`switch_context`、`fpu_save/restore`、`trap_return`、`syscall_entry`）。
- 核心模块：
  - `src/arch.rs`：GDT/TSS/IDT、系统调用 MSR、端口与寄存器原语、trapframe。
  - `src/mem/{pmm,vmm,heap,mm}.rs`：物理页分配、页表、slab/大块内核堆、每进程地址空间、用户拷贝、fork 深拷贝页表。
  - `src/proc/{mod,process,elf,signal}.rs`：任务/调度器、ELF 加载、fork/clone/exec/exit、信号帧与 POSIX 定时器。
  - `src/fs/{mod,procfs,cpio,pipe,epoll}.rs`：VFS/ramfs/procfs、CPIO、管道/FIFO、eventfd、epoll。
  - `src/drivers/{mod,tty}.rs`：PIC/PIT/RTC/串口与 TTY。
  - `src/net.rs`：e1000、ARP、IPv4、UDP、TCP 客户端、socket 与 `sendmsg/recvmmsg`。
  - `src/syscall.rs`：Linux x86_64 系统调用分发。
  - `src/trap.rs`：异常、IRQ、系统调用统一入口。
- 构建脚本改为 `cargo build` + `scripts/elf32.py` 包装；`scripts/test.sh` 与 `scripts/run-qemu.sh` 已适配 Rust 产物。

### 调试中修复的关键问题

- 修正 `switch_context` 第二个参数传递：汇编期望 `u64 *new_rsp` 指针而非 `u64` 值，避免切换后跳到垃圾地址 triple fault。
- 修正 `vfs_openat` 中 `O_CREAT | O_EXCL` 的判断时机：新建文件不应误判为 `EEXIST`（修复 BusyBox `cp` 测试失败）。
- 补齐网络栈并修正 TCP 校验和/报文头字节序、socket 读写与阻塞等待、e1000 初始化和 DMA 环处理。
- 清理占位常量与告警，`cargo build` 达到零警告。

### `unsafe` 边界

业务逻辑（VFS、进程/信号、系统调用参数处理、协议解析、socket 状态机）使用安全 Rust。`unsafe` 主要集中在：

- `asm/*.S`、`arch.rs`、`memops.rs` 的特权指令/汇编封装；
- 页表、物理内存映射、引导信息解析；
- 调度器上下文/trapframe 裸指针访问；
- `sync.rs` 自旋锁内部；
- e1000 MMIO 与 DMA 描述符访问。

### 验证结果

- `./scripts/test.sh`：`=== RESULT: PASS=88 FAIL=0 === / ALL TESTS PASSED`。
- 网络测试（最小 rootfs）：
  - `wget` 与 `nc` 成功访问宿主 HTTP 服务；
  - 300 KB TCP 下载成功，MD5 与源文件一致；
  - guest 经 `proxy_relay.py` 发送 `CONNECT api.anthropic.com:443` 返回 `HTTP/1.1 200 Connection established`。
- 默认 rootfs（BusyBox + Vim + Claude Code）：
  - `vim --version` 输出 `VIM - Vi IMproved 9.2`，在 Vim 中编辑并保存 `/tmp/vimtest.txt` 成功；
  - `claude --version` 输出 `2.1.347 (Claude Code)`，`claude --help` 正常输出；
  - 未在 guest 内登录或配置 API key 时，`claude --print hello` 返回 `Not logged in · Please run /login`；实际 API 调用未验证（按隐私原则未向 guest 复制宿主凭据）。

## 阶段三：Rootfs 构建与可移植性

- 默认 rootfs 打包宿主已有的 Claude Code 二进制到 `/opt/claude/claude` 并链接 `/bin/claude`，同时打包 glibc 库、CA 证书、Vim、BusyBox、init 与测试脚本。
- Claude 二进制搜索路径：`TINYOS_CLAUDE_BIN`、`~/.config/Claude-3p/claude-code-vm/*/claude`、`~/.config/Claude-3p/claude-code/*/*/claude`、`~/.local/share/claude/versions/*/claude`、`PATH` 中的 `claude`。
- 代理配置由 `run-qemu.sh` 生成 `build/rootfs.env` 并打包为 `/etc/tinyos.env`。
- 跨机器构建条件：x86_64 Linux、Python 3、BusyBox、可选 Vim/Claude x86_64 二进制、glibc 库目录（可用 `TINYOS_HOST_LIBDIR` 覆盖）、CA bundle；仅构建最小 rootfs 可用 `TINYOS_MINIMAL=1`。

## 阶段四：隐私审计

- Rust 与 C 版源码中未发现真实 API key、密码、token、宿主机用户名或绝对路径。
- 生成产物 `build/`（包括 `rootfs*.cpio`、`rootfs*.env`、`tinyos.elf`）包含本机环境配置、宿主 Claude 二进制或绝对路径，不应提交；父项目 `.gitignore` 已忽略 `build/`、`.xmake/`，`tinyos-rs/.gitignore` 忽略 `target`。
- 提交前仍需确认 `git config user.name` / `user.email` 符合公开身份预期。

## 复现命令

```bash
# Rust 版
cd tinyos-rs
cargo build
./scripts/test.sh
./scripts/run-qemu.sh

# C 版
cd ..
xmake
./scripts/test.sh
xmake run
```
