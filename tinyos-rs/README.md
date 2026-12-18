# TinyOS-RS

TinyOS 的 Rust `no_std` 重写版本：一个运行在 x86_64 QEMU 上的精简宏内核，目标与 C 版本保持一致——启动到 BusyBox shell、通过 88 项集成测试，并支持 Vim 与 Claude Code CLI。

## 构建与运行

```bash
# 编译内核（x86_64-unknown-none，debug/opt-level=2）
cargo build

# 生成 QEMU -kernel 可加载的 ELF32 包装镜像
python3 -I scripts/elf32.py target/x86_64-unknown-none/debug/tinyos-rs build/tinyos.elf

# 运行 BusyBox 88 项集成测试（自动构建 minimal initramfs）
./scripts/test.sh

# 启动默认 rootfs（BusyBox + Vim + Claude Code CLI + 代理中继）
./scripts/run-qemu.sh
```

`scripts/run-qemu.sh` 会检测宿主的 HTTP(S) 代理并启动 `scripts/proxy_relay.py`，把中转地址（`10.0.2.2:<port>`）写入 guest 的 `/etc/tinyos.env`；宿主的环境变量和凭据不会复制进 guest，Claude 登录或 API key 需在 guest 内自行配置。

## 目录结构

- `asm/boot.S`：Multiboot1 引导，从 32 位切换到 64 位高半核。
- `asm/isr.S`：异常/中断桩、上下文切换、`iretq` 返回、`syscall` 入口。
- `linker.ld`：内核物理加载地址 `0x04000000`，虚拟基址 `0xFFFFFFFF80000000`。
- `src/arch.rs`：GDT/TSS/IDT、MSR、端口/寄存器等底层原语。
- `src/mem/`：物理页位图分配器（`pmm`）、页表（`vmm`）、slab/大块内核堆（`heap`）、每进程地址空间与用户拷贝（`mm`）。
- `src/proc/`：任务与调度器、ELF 加载、fork/clone/exec/exit、Linux 信号帧。
- `src/fs/`：VFS（ramfs、procfs、mounts）、CPIO initramfs、管道/FIFO、eventfd、epoll。
- `src/drivers/`：PIC/PIT/CMOS RTC、串口中断、TTY（规范/非规范模式与 termios）。
- `src/net.rs`：e1000、ARP、IPv4、UDP、TCP 客户端、socket 与 `sendmsg/recvmsg`。
- `src/syscall.rs`：Linux x86_64 系统调用分发。
- `src/trap.rs`：异常、IRQ 与系统调用统一入口。
- `src/sysdefs.rs` / `src/errno.rs`：ABI 常量。

## unsafe 边界

业务逻辑（VFS、进程/信号、系统调用参数处理、协议解析、socket 状态机）使用安全 Rust 编写。`unsafe` 主要局限于：

- 汇编与特权指令封装（`asm/*.S`、`arch.rs`、`memops.rs`）。
- 页表/物理内存映射和引导信息解析（`mem/`、`main.rs`）。
- 调度器上下文与 trapframe 的裸指针访问（`proc/mod.rs`、`trap.rs`）。
- 同步原语内部（`sync.rs`）。
- e1000 设备寄存器与 DMA 环描述符访问（`net.rs`）。
