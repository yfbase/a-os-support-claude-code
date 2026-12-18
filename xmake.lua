set_project("tinyos")
set_version("0.1.0")
set_languages("gnu11")
add_rules("mode.debug", "mode.release")

target("tinyos")
    set_kind("binary")
    set_toolset("cc", "gcc")
    set_toolset("ld", "gcc")
    add_includedirs("src/include")
    add_files(
        "src/boot/boot.S",
        "src/arch/x86_64/*.c", "src/arch/x86_64/*.S",
        "src/kernel/*.c",
        "src/fs/*.c",
        "src/drivers/*.c"
    )
    add_cflags(
        "-ffreestanding", "-fno-builtin", "-mcmodel=kernel",
        "-mno-red-zone", "-mno-mmx", "-mno-sse", "-mno-sse2", "-mno-80387",
        "-fno-pic", "-fno-pie", "-fno-stack-protector",
        "-fno-asynchronous-unwind-tables", "-fno-unwind-tables",
        "-Wall", "-Wextra", "-Wno-unused-parameter", "-Wno-unused-function",
        "-Wno-address-of-packed-member", "-O2"
    )
    add_asflags("-ffreestanding", "-fno-pic", "-fno-pie")
    add_ldflags(
        "-nostdlib", "-static", "-no-pie",
        "-Wl,-T,linker.ld", "-Wl,-z,max-page-size=0x1000",
        "-Wl,--build-id=none", "-Wl,--no-warn-rwx-segments",
        {force = true}
    )
    set_optimize("fastest")
    after_build(function(target)
        local out = target:targetfile()
        os.execv("python3", {"scripts/elf32.py", out, out .. ".elf"})
        os.execv("python3", {"scripts/mkrootfs.py", "build/rootfs.cpio"})
    end)
    on_run(function(target)
        os.execv("bash", {path.join(os.projectdir(), "scripts", "run-qemu.sh")})
    end)
