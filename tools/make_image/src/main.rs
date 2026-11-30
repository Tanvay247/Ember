use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BLK_IMAGE_SIZE: usize = 64 * 1024;
const BLK_TEST_SIGNATURE: &[u8] = b"EMBER-VIRTIO-BLK-OK";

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

fn ensure_test_block_image(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("failed to create target directory for test disk image");
    }
    let mut image = vec![0u8; BLK_IMAGE_SIZE];
    image[..BLK_TEST_SIGNATURE.len()].copy_from_slice(BLK_TEST_SIGNATURE);
    fs::write(path, image).expect("failed to write virtio-blk test disk image");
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

    let blk_image = repo_root.join("target").join("virtio-blk-test.img");
    ensure_test_block_image(&blk_image);

    println!("[HOST] HTTP forwarded at http://127.0.0.1:8080/ (Ctrl+C to stop)");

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
        .arg("user,id=net0,hostfwd=tcp:127.0.0.1:8080-:80")
        .arg("-device")
        .arg("virtio-net-device,netdev=net0")
        .arg("-drive")
        .arg(format!("id=blk0,file={},format=raw,if=none", blk_image.display()))
        .arg("-device")
        .arg("virtio-blk-device,drive=blk0")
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
