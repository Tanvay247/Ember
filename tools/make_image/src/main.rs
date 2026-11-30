use std::path::{Path, PathBuf};
use std::process::Command;

fn qemu_binary() -> PathBuf {
    if let Some(qemu) = std::env::var_os("QEMU") {
        return PathBuf::from(qemu);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let homebrew_qemu = Path::new("/opt/homebrew/bin/qemu-system-x86_64");
        if homebrew_qemu.is_file() {
            return homebrew_qemu.to_path_buf();
        }
    }

    PathBuf::from("qemu-system-x86_64")
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let elf_only = args.iter().any(|arg| arg == "--elf-only");
    let release = args.iter().any(|arg| arg == "--release");

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("failed to locate repository root");
    let kernel_dir = repo_root.join("kernel");

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build_cmd = Command::new(cargo);
    build_cmd
        .current_dir(&kernel_dir)
        .arg("build")
        .arg("--target")
        .arg("x86_64-unknown-none");
    if release {
        build_cmd.arg("--release");
    }

    let build_status = build_cmd
        .status()
        .expect("failed to run cargo build for kernel");
    if !build_status.success() {
        std::process::exit(build_status.code().unwrap_or(1));
    }

    let profile = if release { "release" } else { "debug" };
    let kernel_elf = kernel_dir
        .join("target")
        .join("x86_64-unknown-none")
        .join(profile)
        .join("ember");
    assert!(
        kernel_elf.is_file(),
        "compiled kernel ELF not found at {}",
        kernel_elf.display()
    );

    println!("Kernel ELF ready (PVH): {}", kernel_elf.display());

    if elf_only {
        return;
    }

    let qemu_status = Command::new(qemu_binary())
        .arg("-M")
        .arg("microvm,x-option-roms=off,pit=off,pic=off,rtc=off,acpi=off,isa-serial=on,auto-kernel-cmdline=on")
        .arg("-m")
        .arg("128M")
        .arg("-kernel")
        .arg(&kernel_elf)
        .arg("-append")
        .arg("console=ttyS0")
        .arg("-netdev")
        .arg("user,id=net0")
        .arg("-device")
        .arg("virtio-net-device,netdev=net0")
        .arg("-serial")
        .arg("stdio")
        .arg("-display")
        .arg("none")
        .arg("-no-reboot")
        .arg("-nodefaults")
        .status()
        .expect("failed to launch qemu-system-x86_64");

    if !qemu_status.success() {
        std::process::exit(qemu_status.code().unwrap_or(1));
    }
}
