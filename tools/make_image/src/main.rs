use bootloader::DiskImageBuilder;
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
    let image_only = args.iter().any(|arg| arg == "--image-only");
    let release = args.iter().any(|arg| arg == "--release");
    let gui = args.iter().any(|arg| arg == "--gui");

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

    let out_path: PathBuf = repo_root.join("boot-bios.img");
    DiskImageBuilder::new(kernel_elf)
        .create_bios_image(&out_path)
        .expect("failed to create BIOS image");

    println!("Boot image created: {}", out_path.display());

    if image_only {
        return;
    }

    let mut qemu_cmd = Command::new(qemu_binary());
    qemu_cmd
        .arg("-drive")
        .arg(format!("format=raw,file={}", out_path.display()))
        .arg("-serial")
        .arg("stdio")
        .arg("-no-reboot");
    if !gui {
        qemu_cmd.arg("-display").arg("none");
    }

    let qemu_status = qemu_cmd
        .status()
        .expect("failed to launch qemu-system-x86_64");

    if !qemu_status.success() {
        std::process::exit(qemu_status.code().unwrap_or(1));
    }
}
