use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::{Duration, Instant};

const SECTOR_SIZE: usize = 512;
const EMBERFS_MAGIC: &[u8; 8] = b"EMBERFS1";
const EMBERFS_VERSION: u32 = 1;
const MAX_INITFS_FILES: usize = 16;
const DIR_ENTRY_SIZE: usize = 64;
const DIR_NAME_LEN: usize = 48;
const DATA_START_OFFSET: usize = 3 * SECTOR_SIZE;
const MAX_DYNAMIC_WASM_BYTES: usize = 512 * 1024;
const WASM_MAGIC_HEADER: &[u8; 8] = b"\x00asm\x01\x00\x00\x00";
const MAX_QEMU_WARM_POOL: usize = 4;
const MAX_FC_WARM_POOL: usize = 1;
const DEFAULT_QEMU_MAX_CONCURRENCY: usize = 4;
const DEFAULT_FC_MAX_CONCURRENCY: usize = 1;

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_ASSETS: &str = "assets";
const DEFAULT_DIST: &str = "dist";
const DEFAULT_SNAPSHOT_DIR: &str = "dist/snapshot";
const DEFAULT_FC_IP: &str = "172.16.0.2";
const DEFAULT_FC_GW: &str = "172.16.0.1";
const DEFAULT_FC_PORT: u16 = 80;
const DEFAULT_BENCH_REQUESTS: usize = 200;
const DEFAULT_BENCH_CONCURRENCY: usize = 4;

#[derive(Debug, PartialEq, Eq)]
enum Subcommand {
    Build {
        release: bool,
        selftest: bool,
    },
    BuildGuest,
    Run {
        release: bool,
        selftest: bool,
        no_guest_build: bool,
        allow_shutdown: bool,
        port: u16,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        guest_port: Option<u16>,
        assets: PathBuf,
    },
    Bench {
        selftest: bool,
        no_guest_build: bool,
        port: u16,
        requests: usize,
        concurrency: usize,
        assets: PathBuf,
    },
    Package {
        selftest: bool,
        no_guest_build: bool,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        guest_port: Option<u16>,
        out: PathBuf,
        assets: PathBuf,
    },
    TestGuardPage {
        assets: PathBuf,
    },
    TestWx {
        assets: PathBuf,
    },
    TestIdle {
        port: u16,
        assets: PathBuf,
    },
    TestConfig {
        assets: PathBuf,
    },
    TestShutdown {
        port: u16,
        assets: PathBuf,
    },
    TestTimeouts {
        port: u16,
        assets: PathBuf,
    },
    Invoke {
        fn_name: Option<String>,
        list: bool,
        data: Option<String>,
        query: Option<String>,
        no_build: bool,
        verbose: bool,
        assets: PathBuf,
        vmm: VmmBackend,
        tap: String,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        firecracker_bin: Option<PathBuf>,
    },
    TestInvoke {
        no_build: bool,
        assets: PathBuf,
        vmm: VmmBackend,
        tap: String,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        firecracker_bin: Option<PathBuf>,
    },
    ServeEphemeral {
        port: u16,
        no_build: bool,
        verbose: bool,
        assets: PathBuf,
        vmm: VmmBackend,
        tap: String,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        firecracker_bin: Option<PathBuf>,
        warm_pool: usize,
        auth_token: Option<String>,
        max_concurrency: Option<usize>,
    },
    TestGateway {
        no_build: bool,
        assets: PathBuf,
        vmm: VmmBackend,
        tap: String,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        firecracker_bin: Option<PathBuf>,
    },
    TestSandbox {
        no_build: bool,
        assets: PathBuf,
        vmm: VmmBackend,
        tap: String,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        firecracker_bin: Option<PathBuf>,
    },
    SnapshotCreate {
        out: PathBuf,
        tap: String,
        guest_ip: String,
        guest_gw: String,
        port: u16,
        no_build: bool,
        assets: PathBuf,
        firecracker_bin: Option<PathBuf>,
    },
    TestSnapshot {
        dir: PathBuf,
        tap: String,
        guest_ip: String,
        guest_gw: String,
        port: u16,
        no_build: bool,
        assets: PathBuf,
        firecracker_bin: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VmmBackend {
    Qemu,
    Firecracker,
}

impl VmmBackend {
    fn as_str(self) -> &'static str {
        match self {
            Self::Qemu => "qemu",
            Self::Firecracker => "firecracker",
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::Qemu => "QEMU microvm TCG",
            Self::Firecracker => "AWS Firecracker KVM",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "qemu" => Self::Qemu,
            "firecracker" => Self::Firecracker,
            other => {
                eprintln!(
                    "[ember] invalid --vmm backend '{other}' (expected 'qemu' or 'firecracker')"
                );
                std::process::exit(1);
            }
        }
    }
}

#[derive(Clone, Debug)]
struct EphemeralVmmConfig {
    vmm: VmmBackend,
    tap: String,
    guest_ip: String,
    netmask: String,
    guest_gw: String,
    firecracker_bin: Option<PathBuf>,
}

impl EphemeralVmmConfig {
    fn from_cli(
        vmm: VmmBackend,
        tap: String,
        guest_ip: Option<String>,
        guest_gw: Option<String>,
        firecracker_bin: Option<PathBuf>,
    ) -> Self {
        let mut net = NetworkSpec::firecracker_default();
        net.apply_overrides(guest_ip.as_deref(), guest_gw.as_deref(), Some(80));
        Self {
            vmm,
            tap,
            guest_ip: net.ip_str(),
            netmask: net.netmask_str(),
            guest_gw: net.gateway_str(),
            firecracker_bin,
        }
    }

    fn firecracker_boot_args(&self) -> String {
        format!(
            "console=ttyS0 reboot=k panic=1 ember.shutdown=1 ip={}::{}:{}::eth0:off ember.port=80",
            self.guest_ip, self.guest_gw, self.netmask
        )
    }
}

#[derive(Clone, Debug)]
struct NetworkSpec {
    ip: [u8; 4],
    prefix_len: u8,
    gateway: [u8; 4],
    guest_port: u16,
}

impl NetworkSpec {
    fn qemu_default() -> Self {
        Self {
            ip: [10, 0, 2, 15],
            prefix_len: 24,
            gateway: [10, 0, 2, 2],
            guest_port: 80,
        }
    }

    fn firecracker_default() -> Self {
        Self {
            ip: [172, 16, 0, 2],
            prefix_len: 24,
            gateway: [172, 16, 0, 1],
            guest_port: 80,
        }
    }

    fn parse_ipv4(raw: &str) -> [u8; 4] {
        let octets: Vec<u8> = raw
            .split('.')
            .map(|p| {
                p.parse::<u8>()
                    .unwrap_or_else(|_| panic!("invalid IPv4 address '{raw}'"))
            })
            .collect();
        assert_eq!(octets.len(), 4, "invalid IPv4 address '{raw}'");
        [octets[0], octets[1], octets[2], octets[3]]
    }

    fn parse_cidr(raw: &str) -> ([u8; 4], Option<u8>) {
        if let Some((ip_part, prefix_part)) = raw.split_once('/') {
            let ip = Self::parse_ipv4(ip_part);
            let prefix = prefix_part
                .parse::<u8>()
                .unwrap_or_else(|_| panic!("invalid prefix length in '{raw}'"));
            assert!((1..=32).contains(&prefix), "invalid prefix in '{raw}'");
            (ip, Some(prefix))
        } else {
            (Self::parse_ipv4(raw), None)
        }
    }

    fn apply_overrides(
        &mut self,
        guest_ip: Option<&str>,
        guest_gw: Option<&str>,
        guest_port: Option<u16>,
    ) {
        if let Some(raw_ip) = guest_ip {
            let (ip, prefix) = Self::parse_cidr(raw_ip);
            self.ip = ip;
            if let Some(p) = prefix {
                self.prefix_len = p;
            }
        }
        if let Some(raw_gw) = guest_gw {
            self.gateway = Self::parse_ipv4(raw_gw);
        }
        if let Some(port) = guest_port {
            assert!(port > 0, "--guest-port must be 1..=65535");
            self.guest_port = port;
        }
    }

    fn fmt_ip(ip: [u8; 4]) -> String {
        format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
    }

    fn ip_str(&self) -> String {
        Self::fmt_ip(self.ip)
    }

    fn cidr_str(&self) -> String {
        format!("{}/{}", self.ip_str(), self.prefix_len)
    }

    fn gateway_str(&self) -> String {
        Self::fmt_ip(self.gateway)
    }

    fn netmask_str(&self) -> String {
        let mask_bits = if self.prefix_len == 32 {
            !0u32
        } else {
            !0u32 << (32 - self.prefix_len)
        };
        Self::fmt_ip(mask_bits.to_be_bytes())
    }

    fn network_cidr_str(&self) -> String {
        let mask_bits = if self.prefix_len == 32 {
            !0u32
        } else {
            !0u32 << (32 - self.prefix_len)
        };
        let net_bits = u32::from_be_bytes(self.ip) & mask_bits;
        format!("{}/{}", Self::fmt_ip(net_bits.to_be_bytes()), self.prefix_len)
    }

    fn boot_args_suffix(&self) -> String {
        format!(
            "ip={}::{}:{}::eth0:off ember.port={}",
            self.ip_str(),
            self.gateway_str(),
            self.netmask_str(),
            self.guest_port
        )
    }
}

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

fn repo_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("failed to locate repository root")
        .to_path_buf()
}

fn resolve_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

fn read_u16_le(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn verify_pvh_elf(elf_path: &Path) -> u64 {
    let bytes = fs::read(elf_path)
        .unwrap_or_else(|e| panic!("failed to read ELF {}: {e}", elf_path.display()));
    assert!(bytes.len() >= 64, "ELF file too small");
    assert_eq!(&bytes[0..4], b"\x7fELF", "invalid ELF magic");
    assert_eq!(bytes[4], 2, "expected ELF64 binary");
    assert_eq!(bytes[5], 1, "expected little-endian ELF");
    assert_eq!(read_u16_le(&bytes[18..20]), 0x3E, "expected x86_64 ELF machine");

    let e_phoff = read_u64_le(&bytes[32..40]) as usize;
    let e_phentsize = read_u16_le(&bytes[54..56]) as usize;
    let e_phnum = read_u16_le(&bytes[56..58]) as usize;
    assert!(e_phentsize >= 56, "unexpected ELF64 program header size");

    let mut has_xen_pvh_note = false;
    for i in 0..e_phnum {
        let ph_start = e_phoff + i * e_phentsize;
        let ph = bytes
            .get(ph_start..ph_start + e_phentsize)
            .expect("truncated ELF program header");
        let p_type = read_u32_le(&ph[0..4]);
        if p_type == 4 {
            let p_offset = read_u64_le(&ph[8..16]) as usize;
            let p_filesz = read_u64_le(&ph[32..40]) as usize;
            if let Some(note_bytes) = bytes.get(p_offset..p_offset + p_filesz) {
                if note_bytes.windows(4).any(|w| w == b"Xen\0") {
                    has_xen_pvh_note = true;
                    break;
                }
            }
        }
    }
    assert!(
        has_xen_pvh_note,
        "ELF missing PT_NOTE XEN_ELFNOTE_PHYS32_ENTRY header"
    );

    bytes.len() as u64
}

fn build_kernel(root: &Path, release: bool, features: &[&str]) -> (PathBuf, u64) {
    build_kernel_inner(root, release, features, false)
}

fn build_kernel_inner(
    root: &Path,
    release: bool,
    features: &[&str],
    log_to_stderr: bool,
) -> (PathBuf, u64) {
    let kernel_dir = root.join("kernel");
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
    if !features.is_empty() {
        build_cmd.arg("--features").arg(features.join(","));
    }

    let status = build_cmd
        .status()
        .expect("failed to invoke cargo build for kernel");
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }

    let profile = if release { "release" } else { "debug" };
    let mode = if features.is_empty() {
        "production".to_string()
    } else {
        features.join("+")
    };
    let kernel_elf = kernel_dir
        .join("target")
        .join("x86_64-unknown-none")
        .join(profile)
        .join("ember");
    let size_bytes = verify_pvh_elf(&kernel_elf);
    if log_to_stderr {
        eprintln!(
            "Kernel ELF ready (PVH): {} ({:.1} KiB, mode={}, PT_NOTE verified)",
            kernel_elf.display(),
            size_bytes as f64 / 1024.0,
            mode
        );
    } else {
        println!(
            "Kernel ELF ready (PVH): {} ({:.1} KiB, mode={}, PT_NOTE verified)",
            kernel_elf.display(),
            size_bytes as f64 / 1024.0,
            mode
        );
    }
    (kernel_elf, size_bytes)
}

fn build_single_wasm_guest(
    root: &Path,
    crate_dir: &str,
    target: &str,
    artifact_stem: &str,
    asset_name: &str,
    log_to_stderr: bool,
) -> PathBuf {
    let guest_dir = root.join("guests").join(crate_dir);
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .current_dir(&guest_dir)
        .args(["build", "--release", "--target", target])
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke cargo build for {crate_dir} guest: {e}"));
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }

    let built_wasm = guest_dir
        .join("target")
        .join(target)
        .join("release")
        .join(format!("{artifact_stem}.wasm"));
    let dst_wasm = root.join("assets").join(asset_name);
    if let Some(parent) = dst_wasm.parent() {
        fs::create_dir_all(parent).expect("failed to create assets directory");
    }
    fs::copy(&built_wasm, &dst_wasm).unwrap_or_else(|e| {
        panic!(
            "failed to copy {} to {}: {e}",
            built_wasm.display(),
            dst_wasm.display()
        )
    });
    let size = fs::metadata(&dst_wasm)
        .unwrap_or_else(|e| panic!("failed to stat assets/{asset_name}: {e}"))
        .len();
    if log_to_stderr {
        eprintln!(
            "WASM guest ready ({target}): {} ({} bytes)",
            dst_wasm.display(),
            size
        );
    } else {
        println!(
            "WASM guest ready ({target}): {} ({} bytes)",
            dst_wasm.display(),
            size
        );
    }
    dst_wasm
}

fn build_wasm_guest(root: &Path) -> PathBuf {
    build_wasm_guest_inner(root, false)
}

fn build_wasm_guest_inner(root: &Path, log_to_stderr: bool) -> PathBuf {
    let handler = build_single_wasm_guest(
        root,
        "hello-wasm",
        "wasm32-unknown-unknown",
        "hello_wasm",
        "handler.wasm",
        log_to_stderr,
    );
    let _hash = build_single_wasm_guest(
        root,
        "hash-wasm",
        "wasm32-unknown-unknown",
        "hash_wasm",
        "hash.wasm",
        log_to_stderr,
    );
    let _config = build_single_wasm_guest(
        root,
        "config-wasm",
        "wasm32-unknown-unknown",
        "config_wasm",
        "config.wasm",
        log_to_stderr,
    );
    let _wasi = build_single_wasm_guest(
        root,
        "wasi-echo",
        "wasm32-wasip1",
        "wasi-echo",
        "wasi-echo.wasm",
        log_to_stderr,
    );
    handler
}

fn build_initfs_image(files: &[(&str, &[u8])]) -> Result<Vec<u8>, String> {
    if files.len() > MAX_INITFS_FILES {
        return Err(format!(
            "too many assets ({}), max is {}",
            files.len(),
            MAX_INITFS_FILES
        ));
    }

    let mut image = vec![0u8; DATA_START_OFFSET];
    for (idx, (name, data)) in files.iter().enumerate() {
        if name.len() >= DIR_NAME_LEN {
            return Err(format!(
                "asset filename '{}' exceeds {} bytes",
                name,
                DIR_NAME_LEN - 1
            ));
        }
        let offset = image.len();
        let size = data.len();
        let padded_len = if size == 0 {
            0
        } else {
            align_up(size, SECTOR_SIZE)
        };
        image.extend_from_slice(data);
        image.resize(offset + padded_len, 0);

        let entry_start = SECTOR_SIZE + idx * DIR_ENTRY_SIZE;
        image[entry_start..entry_start + name.len()].copy_from_slice(name.as_bytes());
        image[entry_start + 48..entry_start + 52]
            .copy_from_slice(&(offset as u32).to_le_bytes());
        image[entry_start + 52..entry_start + 56]
            .copy_from_slice(&(size as u32).to_le_bytes());
        // flags (offset 56..60) = 0 (read-only), reserved (60..64) = 0
    }

    let total_bytes = image.len() as u32;
    image[0..8].copy_from_slice(EMBERFS_MAGIC);
    image[8..12].copy_from_slice(&EMBERFS_VERSION.to_le_bytes());
    image[12..16].copy_from_slice(&(files.len() as u32).to_le_bytes());
    image[16..20].copy_from_slice(&total_bytes.to_le_bytes());
    Ok(image)
}

#[derive(Debug, PartialEq, Eq)]
struct WasmValidationError {
    status: u16,
    body_json: String,
}

fn validate_dynamic_wasm_upload(bytes: &[u8]) -> Result<(), WasmValidationError> {
    if bytes.is_empty() {
        return Err(WasmValidationError {
            status: 400,
            body_json: "{\"error\":\"empty_wasm_payload\"}\n".to_string(),
        });
    }
    if bytes.len() > MAX_DYNAMIC_WASM_BYTES {
        return Err(WasmValidationError {
            status: 413,
            body_json: format!(
                "{{\"error\":\"wasm_payload_too_large\",\"max_bytes\":{MAX_DYNAMIC_WASM_BYTES}}}\n"
            ),
        });
    }
    if bytes.len() < WASM_MAGIC_HEADER.len() || &bytes[..8] != WASM_MAGIC_HEADER {
        return Err(WasmValidationError {
            status: 400,
            body_json: "{\"error\":\"invalid_wasm_magic\"}\n".to_string(),
        });
    }
    Ok(())
}

/// Packs an untrusted single-function `EMBERFS1` disk image containing only `/user.wasm`.
fn pack_single_wasm_initfs(wasm_bytes: &[u8], out_path: &Path) -> Result<(), String> {
    let image = build_initfs_image(&[("user.wasm", wasm_bytes)])?;
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create output directory {}: {e}", parent.display()))?;
    }
    fs::write(out_path, &image)
        .map_err(|e| format!("failed to write {}: {e}", out_path.display()))
}

fn pack_initfs(assets_dir: &Path, out_img: &Path) -> Vec<(String, usize)> {
    pack_initfs_inner(assets_dir, out_img, false)
}

fn pack_initfs_inner(
    assets_dir: &Path,
    out_img: &Path,
    log_to_stderr: bool,
) -> Vec<(String, usize)> {
    assert!(
        assets_dir.is_dir(),
        "assets directory not found: {}",
        assets_dir.display()
    );

    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in fs::read_dir(assets_dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", assets_dir.display()))
    {
        let entry = entry.expect("failed to read directory entry");
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .expect("non-UTF-8 asset filename");
        if name.starts_with('.') {
            continue;
        }
        assert!(
            name.len() < DIR_NAME_LEN,
            "asset filename '{}' exceeds {} bytes",
            name,
            DIR_NAME_LEN - 1
        );
        let data = fs::read(&path)
            .unwrap_or_else(|e| panic!("failed to read asset {}: {e}", path.display()));
        files.push((name, data));
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, data)| (name.as_str(), data.as_slice()))
        .collect();
    let image = build_initfs_image(&refs).unwrap_or_else(|e| panic!("{e}"));
    let manifest: Vec<(String, usize)> = files
        .into_iter()
        .map(|(name, data)| (name, data.len()))
        .collect();

    if let Some(parent) = out_img.parent() {
        fs::create_dir_all(parent).expect("failed to create output directory for initfs image");
    }
    fs::write(out_img, &image)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", out_img.display()));

    if log_to_stderr {
        eprintln!(
            "InitFS image packed (EMBERFS1): {} ({} files, {} bytes)",
            out_img.display(),
            manifest.len(),
            image.len()
        );
    } else {
        println!(
            "InitFS image packed (EMBERFS1): {} ({} files, {} bytes)",
            out_img.display(),
            manifest.len(),
            image.len()
        );
    }
    manifest
}

fn spawn_qemu_args_with_net(
    kernel_elf: &Path,
    initfs_img: &Path,
    port: u16,
    append: &str,
    net: Option<&NetworkSpec>,
) -> Command {
    let full_append = match net {
        Some(spec) if !append.is_empty() => format!("{append} {}", spec.boot_args_suffix()),
        Some(spec) => spec.boot_args_suffix(),
        None => append.to_string(),
    };
    let netdev_arg = match net {
        Some(spec) => format!(
            "user,id=net0,net={},host={},hostfwd=tcp:127.0.0.1:{port}-{}:{}",
            spec.network_cidr_str(),
            spec.gateway_str(),
            spec.ip_str(),
            spec.guest_port
        ),
        None => format!("user,id=net0,hostfwd=tcp:127.0.0.1:{port}-:80"),
    };

    let mut cmd = Command::new(qemu_binary());
    cmd.arg("-M")
        .arg("microvm,x-option-roms=off,pit=off,pic=off,rtc=off,acpi=off,isa-serial=on,auto-kernel-cmdline=on")
        .arg("-m")
        .arg("128M")
        .arg("-kernel")
        .arg(kernel_elf)
        .arg("-append")
        .arg(full_append)
        .arg("-netdev")
        .arg(netdev_arg)
        .arg("-device")
        .arg("virtio-net-device,netdev=net0")
        .arg("-drive")
        .arg(format!(
            "id=blk0,file={},format=raw,if=none",
            initfs_img.display()
        ))
        .arg("-device")
        .arg("virtio-blk-device,drive=blk0")
        .arg("-device")
        .arg("virtio-rng-device")
        .arg("-serial")
        .arg("stdio")
        .arg("-display")
        .arg("none")
        .arg("-no-reboot")
        .arg("-nodefaults");
    cmd
}

fn spawn_qemu_args_with_append(
    kernel_elf: &Path,
    initfs_img: &Path,
    port: u16,
    append: &str,
) -> Command {
    spawn_qemu_args_with_net(kernel_elf, initfs_img, port, append, None)
}

fn open_tcp_stream(
    host: &str,
    port: u16,
    connect_timeout: Option<Duration>,
    read_timeout: Duration,
) -> Result<TcpStream, String> {
    let stream = match connect_timeout {
        Some(timeout) => {
            let addr: std::net::SocketAddr = format!("{host}:{port}")
                .parse()
                .map_err(|e| format!("invalid socket address {host}:{port}: {e}"))?;
            TcpStream::connect_timeout(&addr, timeout)
                .map_err(|e| format!("connect failed: {e}"))?
        }
        None => TcpStream::connect((host, port)).map_err(|e| format!("connect failed: {e}"))?,
    };
    stream
        .set_nodelay(true)
        .map_err(|e| format!("set_nodelay failed: {e}"))?;
    stream
        .set_read_timeout(Some(read_timeout))
        .map_err(|e| format!("set_read_timeout failed: {e}"))?;
    Ok(stream)
}

fn open_bench_stream(port: u16) -> Result<TcpStream, String> {
    open_tcp_stream("127.0.0.1", port, None, Duration::from_secs(5))
}

fn parse_content_length(headers: &str) -> Option<usize> {
    parse_header_value(headers, "content-length").and_then(|v| v.parse::<usize>().ok())
}

fn parse_header_value<'a>(headers: &'a str, target_name: &str) -> Option<&'a str> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case(target_name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

fn http_send_on_stream_with_headers_raw_host(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    close: bool,
) -> Result<(String, Vec<u8>), String> {
    let conn = if close { "close" } else { "keep-alive" };
    let host_header = if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let mut req_headers = format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n");
    for (name, val) in extra_headers {
        req_headers.push_str(name);
        req_headers.push_str(": ");
        req_headers.push_str(val);
        req_headers.push_str("\r\n");
    }
    if !body.is_empty() || method != "GET" {
        req_headers.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req_headers.push_str(&format!("Connection: {conn}\r\n\r\n"));
    stream
        .write_all(req_headers.as_bytes())
        .map_err(|e| format!("write headers failed: {e}"))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|e| format!("write body failed: {e}"))?;
    }

    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP headers".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let total_len = match parse_content_length(&headers) {
        Some(len) => {
            let needed = header_end + len;
            while buf.len() < needed {
                let n = stream
                    .read(&mut chunk)
                    .map_err(|e| format!("read failed: {e}"))?;
                if n == 0 {
                    return Err("unexpected EOF while reading HTTP body".to_string());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            needed
        }
        None => {
            loop {
                let n = stream
                    .read(&mut chunk)
                    .map_err(|e| format!("read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            buf.len()
        }
    };

    let mut body_bytes = buf[header_end..total_len].to_vec();
    while body_bytes.last() == Some(&0) {
        body_bytes.pop();
    }
    buf.drain(..total_len);
    Ok((headers, body_bytes))
}

fn http_send_on_stream_raw_host(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    close: bool,
) -> Result<(String, Vec<u8>), String> {
    http_send_on_stream_with_headers_raw_host(
        stream,
        buf,
        host,
        port,
        method,
        path,
        &[],
        body,
        close,
    )
}

fn http_send_on_stream(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    close: bool,
) -> Result<String, String> {
    let (headers, body_bytes) =
        http_send_on_stream_raw_host(stream, buf, "127.0.0.1", port, method, path, body, close)?;
    let mut combined = headers;
    combined.push_str(&String::from_utf8_lossy(&body_bytes));
    Ok(combined)
}

fn http_raw_request_with_headers_addr(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    connect_timeout: Option<Duration>,
    read_timeout: Duration,
) -> Result<(String, Vec<u8>), String> {
    let mut stream = open_tcp_stream(host, port, connect_timeout, read_timeout)?;
    let mut buf = Vec::new();
    http_send_on_stream_with_headers_raw_host(
        &mut stream,
        &mut buf,
        host,
        port,
        method,
        path,
        extra_headers,
        body,
        true,
    )
}

fn http_raw_request_addr(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    connect_timeout: Option<Duration>,
    read_timeout: Duration,
) -> Result<(String, Vec<u8>), String> {
    http_raw_request_with_headers_addr(
        host,
        port,
        method,
        path,
        &[],
        body,
        connect_timeout,
        read_timeout,
    )
}

fn http_raw_request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(String, Vec<u8>), String> {
    http_raw_request_with_headers_addr(
        "127.0.0.1",
        port,
        method,
        path,
        extra_headers,
        body,
        None,
        Duration::from_secs(15),
    )
}

fn http_raw_request(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(String, Vec<u8>), String> {
    http_raw_request_with_headers(port, method, path, &[], body)
}

fn http_request_on_stream(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    port: u16,
    path: &str,
    close: bool,
) -> Result<String, String> {
    http_send_on_stream(stream, buf, port, "GET", path, &[], close)
}

fn http_get(port: u16, path: &str) -> Result<String, String> {
    let mut stream = open_bench_stream(port)?;
    let mut buf = Vec::new();
    http_send_on_stream(&mut stream, &mut buf, port, "GET", path, &[], true)
}

fn http_post(port: u16, path: &str, body: &[u8]) -> Result<String, String> {
    let mut stream = open_bench_stream(port)?;
    let mut buf = Vec::new();
    http_send_on_stream(&mut stream, &mut buf, port, "POST", path, body, true)
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{key}\":");
    let start = json.find(&pattern)? + pattern.len();
    let rest = &json[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u64>().ok()
}

fn extract_json_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("\"{key}\":\"");
    let start = json.find(&pattern)? + pattern.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn is_lower_hex_len(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn split_response(resp: &str) -> (&str, &str) {
    resp.split_once("\r\n\r\n")
        .map(|(h, b)| (h, b.trim_end_matches('\0')))
        .unwrap_or((resp, ""))
}

fn run_interactive(
    kernel_elf: &Path,
    initfs_img: &Path,
    port: u16,
    allow_shutdown: bool,
    net: Option<&NetworkSpec>,
) {
    if let Some(spec) = net {
        println!(
            "[HOST] HTTP forwarded at http://127.0.0.1:{port}/ -> {}:{} (Ctrl+C to stop)",
            spec.ip_str(),
            spec.guest_port
        );
    } else {
        println!("[HOST] HTTP forwarded at http://127.0.0.1:{port}/ (Ctrl+C to stop)");
    }
    let append = if allow_shutdown {
        "console=ttyS0 reboot=k ember.shutdown=1"
    } else {
        "console=ttyS0"
    };
    let status = spawn_qemu_args_with_net(kernel_elf, initfs_img, port, append, net)
        .status()
        .expect("failed to launch qemu-system-x86_64");
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
}

fn spawn_and_wait_http_ready_with_append(
    kernel_elf: &Path,
    initfs_img: &Path,
    port: u16,
    append: &str,
    net: Option<&NetworkSpec>,
) -> (
    std::process::Child,
    Vec<String>,
    std::thread::JoinHandle<String>,
) {
    spawn_and_wait_http_ready_inner(kernel_elf, initfs_img, port, append, net, true)
}

fn try_spawn_and_wait_http_ready_inner(
    kernel_elf: &Path,
    initfs_img: &Path,
    port: u16,
    append: &str,
    net: Option<&NetworkSpec>,
    inherit_stderr: bool,
) -> Result<(std::process::Child, Vec<String>, std::thread::JoinHandle<String>), String> {
    let mut cmd = spawn_qemu_args_with_net(kernel_elf, initfs_img, port, append, net);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if inherit_stderr {
            Stdio::inherit()
        } else {
            Stdio::null()
        });
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch qemu-system-x86_64: {e}"))?;

    let stdout = child.stdout.take().expect("failed to capture QEMU stdout");
    let mut reader = BufReader::new(stdout);
    let mut startup_log = Vec::new();
    let mut server_ready = false;

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                let is_ready = trimmed.contains("[HTTP] Async HTTP/1.1 server listening");
                let is_fatal = trimmed.contains("[KERNEL PANIC]")
                    || trimmed.contains("EXCEPTION: DOUBLE FAULT")
                    || trimmed.contains("EXCEPTION: PAGE FAULT")
                    || trimmed.contains("EXCEPTION: GENERAL PROTECTION FAULT");
                startup_log.push(trimmed);
                if is_ready {
                    server_ready = true;
                    break;
                }
                if is_fatal {
                    break;
                }
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("error reading QEMU startup output: {err}"));
            }
        }
    }

    if !server_ready {
        let _ = child.kill();
        let _ = child.wait();
        let tail = startup_log.join("\n");
        return Err(format!("QEMU exited before HTTP server became ready:\n{tail}"));
    }

    let drain_handle = std::thread::spawn(move || {
        let mut drained = String::new();
        let _ = reader.read_to_string(&mut drained);
        drained
    });

    Ok((child, startup_log, drain_handle))
}

fn spawn_and_wait_http_ready_inner(
    kernel_elf: &Path,
    initfs_img: &Path,
    port: u16,
    append: &str,
    net: Option<&NetworkSpec>,
    inherit_stderr: bool,
) -> (
    std::process::Child,
    Vec<String>,
    std::thread::JoinHandle<String>,
) {
    try_spawn_and_wait_http_ready_inner(kernel_elf, initfs_img, port, append, net, inherit_stderr)
        .unwrap_or_else(|e| panic!("{e}"))
}

fn run_benchmark(
    kernel_elf: &Path,
    elf_bytes: u64,
    initfs_img: &Path,
    port: u16,
    total_requests: usize,
    concurrency: usize,
    expected_initfs_files: usize,
    selftest: bool,
) {
    assert!(concurrency > 0 && total_requests >= concurrency);

    let (mut child, startup_log, drain_handle) =
        spawn_and_wait_http_ready(kernel_elf, initfs_img, port, None);

    println!("=== QEMU Startup Log ===");
    for line in &startup_log {
        println!("{line}");
    }

    // Open persistent keep-alive connections one at a time so macOS libslirp's
    // hardcoded listen(1) backlog never drops initial SYNs, then run workers concurrently.
    let mut streams = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let s = open_bench_stream(port).expect("failed to connect benchmark worker stream");
        streams.push(s);
        std::thread::sleep(Duration::from_millis(2));
    }

    let base_reqs = total_requests / concurrency;
    let extra = total_requests % concurrency;
    let barrier = Barrier::new(concurrency);
    let barrier_ref = &barrier;
    let bench_start = Instant::now();

    let mut latencies_us: Vec<u64> = Vec::with_capacity(total_requests);
    let mut errors = 0usize;

    std::thread::scope(|s| {
        let handles: Vec<_> = streams
            .into_iter()
            .enumerate()
            .map(|(tid, mut stream)| {
                let count = base_reqs + usize::from(tid < extra);
                s.spawn(move || {
                    let mut local_lat = Vec::with_capacity(count);
                    let mut local_err = 0usize;
                    let mut read_buf = Vec::with_capacity(512);
                    barrier_ref.wait();

                    for i in 0..count {
                        let is_last = i + 1 == count;
                        let t0 = Instant::now();
                        match http_request_on_stream(&mut stream, &mut read_buf, port, "/", is_last)
                        {
                            Ok(resp)
                                if resp.starts_with("HTTP/1.1 200 OK")
                                    && resp.contains("Hello from Ember async unikernel") =>
                            {
                                local_lat.push(t0.elapsed().as_micros() as u64);
                            }
                            Ok(resp) => {
                                eprintln!("unexpected HTTP response: {resp:?}");
                                local_err += 1;
                            }
                            Err(err) => {
                                eprintln!("HTTP request error: {err}");
                                local_err += 1;
                            }
                        }
                    }
                    (local_lat, local_err)
                })
            })
            .collect();

        for h in handles {
            let (l, e) = h.join().expect("benchmark worker thread panicked");
            latencies_us.extend(l);
            errors += e;
        }
    });

    let elapsed = bench_start.elapsed();

    // Verify initfs static serving, Rust-to-WASM GET/POST & fuel-trap containment, and observability.
    let index_resp = http_get(port, "/static/index.html").expect("GET /static/index.html failed");
    let config_resp = http_get(port, "/static/config.json").expect("GET /static/config.json failed");
    let wasm_resp = http_get(port, "/wasm?a=19&b=23").expect("GET /wasm?a=19&b=23 failed");
    let wasm_post_resp =
        http_post(port, "/wasm", b"hello ember cloud").expect("POST /wasm failed");
    let fn_list_resp = http_get(port, "/fn").expect("GET /fn failed");
    let fn_hash_resp =
        http_post(port, "/fn/hash", b"hello ember cloud").expect("POST /fn/hash failed");
    let fn_hash_get_resp =
        http_get(port, "/fn/hash?a=19&b=23").expect("GET /fn/hash?a=19&b=23 failed");
    let fn_config_get_resp =
        http_get(port, "/fn/config?tag=v11").expect("GET /fn/config?tag=v11 failed");
    let fn_config_block_resp = http_get(port, "/fn/config?asset=/handler.wasm")
        .expect("GET /fn/config?asset=/handler.wasm failed");
    let fn_config_post_resp =
        http_post(port, "/fn/config", b"/about.txt").expect("POST /fn/config failed");
    let fn_wasi_get_resp =
        http_get(port, "/fn/wasi-echo?hello=wasi").expect("GET /fn/wasi-echo?hello=wasi failed");
    let fn_wasi_post_resp = http_post(port, "/fn/wasi-echo", b"hello standard rust wasi")
        .expect("POST /fn/wasi-echo failed");
    let fn_missing_resp = http_get(port, "/fn/missing").expect("GET /fn/missing failed");
    let wasm_trap_resp = http_get(port, "/wasm/trap").expect("GET /wasm/trap failed");
    let post_trap_health = http_get(port, "/health").expect("GET /health after trap failed");
    let rand1_resp = http_get(port, "/random").expect("first GET /random failed");
    let rand2_resp = http_get(port, "/random").expect("second GET /random failed");
    let prom_resp =
        http_get(port, "/metrics/prometheus").expect("GET /metrics/prometheus failed");
    let metrics_resp = http_get(port, "/metrics").expect("GET /metrics failed");

    let _ = child.kill();
    let _ = child.wait();
    let drained_log = drain_handle.join().unwrap_or_default();

    let (index_hdr, index_body) = split_response(&index_resp);
    assert!(
        index_hdr.starts_with("HTTP/1.1 200 OK")
            && index_hdr.contains("Content-Type: text/html")
            && index_hdr.contains("X-Request-Id:")
            && index_body.contains("<title>Ember MicroVM Unikernel</title>"),
        "unexpected /static/index.html response: {index_resp:?}"
    );

    let (config_hdr, config_body) = split_response(&config_resp);
    assert!(
        config_hdr.starts_with("HTTP/1.1 200 OK")
            && config_hdr.contains("Content-Type: application/json")
            && config_body.contains("\"service\":\"ember-unikernel\""),
        "unexpected /static/config.json response: {config_resp:?}"
    );

    let (wasm_hdr, wasm_body) = split_response(&wasm_resp);
    let wasm_body = wasm_body.trim();
    let wasm_fuel = extract_json_u64(wasm_body, "fuel_consumed").unwrap_or(0);
    assert!(
        wasm_hdr.starts_with("HTTP/1.1 200 OK")
            && wasm_hdr.contains("Content-Type: application/json")
            && wasm_hdr.contains("X-Request-Id:")
            && wasm_body.contains("\"runtime\":\"ember-wasmi\"")
            && wasm_body.contains("\"sum\":42")
            && wasm_body.contains("Hello from Rust-WASM guest on Ember")
            && wasm_fuel > 0,
        "unexpected /wasm?a=19&b=23 response: {wasm_resp:?}"
    );

    let (wasm_post_hdr, wasm_post_body) = split_response(&wasm_post_resp);
    let wasm_post_body = wasm_post_body.trim();
    let wasm_nonce = extract_json_str(wasm_post_body, "nonce").unwrap_or("");
    assert!(
        wasm_post_hdr.starts_with("HTTP/1.1 200 OK")
            && wasm_post_hdr.contains("Content-Type: application/json")
            && wasm_post_hdr.contains("X-Request-Id:")
            && wasm_post_hdr.contains("X-Wasm-Fuel:")
            && wasm_post_body.contains("\"guest\":\"hello-wasm\"")
            && is_lower_hex_len(wasm_nonce, 16)
            && wasm_post_body.contains("\"echo_upper\":\"HELLO EMBER CLOUD\""),
        "unexpected POST /wasm response: {wasm_post_resp:?}"
    );

    let (rand1_hdr, rand1_body) = split_response(&rand1_resp);
    let rand1_body = rand1_body.trim();
    let rand1_hex = extract_json_str(rand1_body, "hex").unwrap_or("");
    assert!(
        rand1_hdr.starts_with("HTTP/1.1 200 OK")
            && rand1_hdr.contains("Content-Type: application/json")
            && rand1_hdr.contains("X-Request-Id:")
            && rand1_body.contains("\"source\":\"virtio-rng\"")
            && is_lower_hex_len(rand1_hex, 32),
        "unexpected first GET /random response: {rand1_resp:?}"
    );

    let (rand2_hdr, rand2_body) = split_response(&rand2_resp);
    let rand2_body = rand2_body.trim();
    let rand2_hex = extract_json_str(rand2_body, "hex").unwrap_or("");
    assert!(
        rand2_hdr.starts_with("HTTP/1.1 200 OK")
            && rand2_hdr.contains("Content-Type: application/json")
            && rand2_hdr.contains("X-Request-Id:")
            && rand2_body.contains("\"source\":\"virtio-rng\"")
            && is_lower_hex_len(rand2_hex, 32)
            && rand1_hex != rand2_hex,
        "unexpected or duplicate second GET /random response: {rand1_resp:?} vs {rand2_resp:?}"
    );

    let (fn_list_hdr, fn_list_body) = split_response(&fn_list_resp);
    assert!(
        fn_list_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_list_body.contains("\"count\":4")
            && fn_list_body.contains("\"name\":\"handler\"")
            && fn_list_body.contains("\"name\":\"hash\"")
            && fn_list_body.contains("\"name\":\"config\"")
            && fn_list_body.contains("\"name\":\"wasi-echo\""),
        "unexpected GET /fn response: {fn_list_resp:?}"
    );
    let expected_fnv1a = {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in b"hello ember cloud" {
            h ^= b as u64;
            h = h.wrapping_mul(0x1000_0000_1b3);
        }
        format!("{h:016x}")
    };
    let (fn_hash_hdr, fn_hash_body) = split_response(&fn_hash_resp);
    let fn_hash_token = extract_json_str(fn_hash_body, "token").unwrap_or("");
    assert!(
        fn_hash_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_hash_body.contains("\"guest\":\"hash-wasm\"")
            && fn_hash_body.contains("\"bytes\":17")
            && fn_hash_body.contains("\"words\":3")
            && fn_hash_body.contains(&format!("\"fnv1a_64\":\"{expected_fnv1a}\""))
            && fn_hash_token.len() == 16
            && fn_hash_token.bytes().all(|b| b.is_ascii_hexdigit())
            && fn_hash_token != "0000000000000000",
        "unexpected POST /fn/hash response: {fn_hash_resp:?}"
    );
    let (fn_hash_get_hdr, fn_hash_get_body) = split_response(&fn_hash_get_resp);
    let fn_hash_get_tok = extract_json_str(fn_hash_get_body, "token").unwrap_or("");
    assert!(
        fn_hash_get_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_hash_get_body.contains("\"guest\":\"hash-wasm\"")
            && fn_hash_get_body.contains("\"a\":19")
            && fn_hash_get_body.contains("\"b\":23")
            && fn_hash_get_tok.len() == 16
            && fn_hash_get_tok != "0000000000000000",
        "unexpected GET /fn/hash?a=19&b=23 response: {fn_hash_get_resp:?}"
    );
    let (fn_cfg_get_hdr, fn_cfg_get_body) = split_response(&fn_config_get_resp);
    assert!(
        fn_cfg_get_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_cfg_get_body.contains("\"guest\":\"config-wasm\"")
            && fn_cfg_get_body.contains("\"tag\":\"v11\"")
            && fn_cfg_get_body.contains("\"asset\":\"/config.json\"")
            && fn_cfg_get_body.contains("\"bytes\":64")
            && fn_cfg_get_body.contains("ember-unikernel"),
        "unexpected GET /fn/config?tag=v11 response: {fn_config_get_resp:?}"
    );
    let (fn_cfg_blk_hdr, fn_cfg_blk_body) = split_response(&fn_config_block_resp);
    assert!(
        fn_cfg_blk_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_cfg_blk_body.contains("\"guest\":\"config-wasm\"")
            && fn_cfg_blk_body.contains("\"status\":-2")
            && fn_cfg_blk_body.contains("\"bytes\":0"),
        "unexpected GET /fn/config?asset=/handler.wasm response: {fn_config_block_resp:?}"
    );
    let (fn_cfg_post_hdr, fn_cfg_post_body) = split_response(&fn_config_post_resp);
    assert!(
        fn_cfg_post_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_cfg_post_body.contains("\"guest\":\"config-wasm\"")
            && fn_cfg_post_body.contains("\"asset\":\"/about.txt\"")
            && fn_cfg_post_body.contains("\"bytes\":108"),
        "unexpected POST /fn/config response: {fn_config_post_resp:?}"
    );
    let (fn_wasi_get_hdr, fn_wasi_get_body) = split_response(&fn_wasi_get_resp);
    assert!(
        fn_wasi_get_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_wasi_get_body.contains("\"guest\":\"wasi-echo\"")
            && fn_wasi_get_body.contains("\"abi\":\"wasi_snapshot_preview1\"")
            && fn_wasi_get_body.contains("\"arg1\":\"hello=wasi\""),
        "unexpected GET /fn/wasi-echo?hello=wasi response: {fn_wasi_get_resp:?}"
    );
    let (fn_wasi_post_hdr, fn_wasi_post_body) = split_response(&fn_wasi_post_resp);
    assert!(
        fn_wasi_post_hdr.starts_with("HTTP/1.1 200 OK")
            && fn_wasi_post_body.contains("\"guest\":\"wasi-echo\"")
            && fn_wasi_post_body.contains("\"stdin_bytes\":24")
            && fn_wasi_post_body.contains("\"upper\":\"HELLO STANDARD RUST WASI\""),
        "unexpected POST /fn/wasi-echo response: {fn_wasi_post_resp:?}"
    );
    let (fn_miss_hdr, fn_miss_body) = split_response(&fn_missing_resp);
    assert!(
        fn_miss_hdr.starts_with("HTTP/1.1 404 Not Found")
            && fn_miss_body.contains("not found"),
        "unexpected GET /fn/missing response: {fn_missing_resp:?}"
    );

    let (trap_hdr, trap_body) = split_response(&wasm_trap_resp);
    let trap_body = trap_body.trim();
    assert!(
        trap_hdr.starts_with("HTTP/1.1 429 Too Many Requests")
            && trap_body.contains("\"status\":\"trapped\"")
            && trap_body.contains("\"reason\":\"out_of_fuel\""),
        "unexpected /wasm/trap response: {wasm_trap_resp:?}"
    );

    let (health_hdr, health_body) = split_response(&post_trap_health);
    assert!(
        health_hdr.starts_with("HTTP/1.1 200 OK") && health_body.contains("\"status\":\"ok\""),
        "kernel unhealthy after WASM trap: {post_trap_health:?}"
    );

    let (prom_hdr, prom_body) = split_response(&prom_resp);
    let expected_prom_initfs = format!("ember_initfs_files {expected_initfs_files}");
    assert!(
        prom_hdr.starts_with("HTTP/1.1 200 OK")
            && prom_hdr.contains("Content-Type: text/plain; version=0.0.4")
            && prom_body.contains("ember_dma_bounce_copies_total 0")
            && prom_body.contains("ember_virtio_net_irqs_total")
            && prom_body.contains("ember_lapic_timer_irqs_total")
            && prom_body.contains("ember_idle_halts_total")
            && prom_body.contains("ember_idle_halt_us_total")
            && prom_body.contains("ember_rng_bytes_total")
            && prom_body.contains("ember_rng_calls_total")
            && prom_body.contains(&expected_prom_initfs)
            && prom_body.contains("ember_wasm_compile_us")
            && prom_body.contains("ember_wasm_invocations_total 9")
            && prom_body.contains("ember_wasm_functions 4")
            && prom_body.contains("ember_wasm_traps_total 1")
            && prom_body.contains("ember_http_timeouts_total 0")
            && prom_body.contains("ember_wasm_host_calls_total"),
        "unexpected /metrics/prometheus response: {prom_resp:?}"
    );

    let (_, metrics_body) = split_response(&metrics_resp);
    let metrics_body = metrics_body.trim();
    assert!(
        metrics_body.contains("\"wasm_compiled\":true")
            && metrics_body.contains("\"rng_source\":\"virtio-rng\""),
        "expected wasm_compiled:true and rng_source:virtio-rng in metrics: {metrics_body}"
    );

    latencies_us.sort_unstable();
    let succeeded = latencies_us.len();
    let p50_ms = if succeeded > 0 {
        latencies_us[succeeded / 2] as f64 / 1000.0
    } else {
        0.0
    };
    let p99_ms = if succeeded > 0 {
        latencies_us[(succeeded * 99) / 100] as f64 / 1000.0
    } else {
        0.0
    };
    let elapsed_secs = elapsed.as_secs_f64();
    let rps = if elapsed_secs > 0.0 {
        succeeded as f64 / elapsed_secs
    } else {
        0.0
    };

    let dma_zc = extract_json_u64(metrics_body, "dma_zero_copy_shares").unwrap_or(0);
    let dma_bounce = extract_json_u64(metrics_body, "dma_bounce_copies").unwrap_or(u64::MAX);
    let boot_ready_us = extract_json_u64(metrics_body, "boot_ready_us").unwrap_or(0);
    let initfs_files = extract_json_u64(metrics_body, "initfs_files").unwrap_or(0);
    let wasm_compile_us = extract_json_u64(metrics_body, "wasm_compile_us").unwrap_or(0);
    let wasm_invocations = extract_json_u64(metrics_body, "wasm_invocations").unwrap_or(0);
    let wasm_functions = extract_json_u64(metrics_body, "wasm_functions").unwrap_or(0);
    let wasm_traps = extract_json_u64(metrics_body, "wasm_traps").unwrap_or(0);
    let wasm_host_calls = extract_json_u64(metrics_body, "wasm_host_calls").unwrap_or(0);
    let virtio_net_irqs = extract_json_u64(metrics_body, "virtio_net_irqs").unwrap_or(0);
    let lapic_timer_irqs = extract_json_u64(metrics_body, "lapic_timer_irqs").unwrap_or(0);
    let idle_halts = extract_json_u64(metrics_body, "idle_halts").unwrap_or(0);
    let idle_halt_us = extract_json_u64(metrics_body, "idle_halt_us").unwrap_or(0);
    let rng_bytes_generated = extract_json_u64(metrics_body, "rng_bytes_generated").unwrap_or(0);
    let rng_calls = extract_json_u64(metrics_body, "rng_calls").unwrap_or(0);
    let http_timeouts = extract_json_u64(metrics_body, "http_timeouts").unwrap_or(u64::MAX);
    let cold_start_ms = boot_ready_us as f64 / 1000.0;
    let wasm_compile_ms = wasm_compile_us as f64 / 1000.0;
    let idle_halt_ms = idle_halt_us as f64 / 1000.0;
    let elf_kib = elf_bytes as f64 / 1024.0;
    let mode = if selftest { "selftest" } else { "production" };

    let guest_logs: Vec<_> = drained_log
        .lines()
        .filter(|l| l.contains("[WASM-GUEST]"))
        .collect();
    if !guest_logs.is_empty() {
        println!("\n=== WASM Guest Host Import Logs ===");
        for l in &guest_logs {
            println!("{l}");
        }
    }

    println!("\n=== Phase 12 Benchmark Summary (QEMU microvm TCG, mode={mode}) ===");
    println!("ELF size:     {elf_kib:.1} KiB ({elf_bytes} bytes)");
    println!("Cold-start:   {cold_start_ms:.3} ms (boot_ready_us={boot_ready_us})");
    println!("WASM compile: {wasm_compile_ms:.3} ms (lazy first request, wasm_compile_us={wasm_compile_us})");
    println!("Requests:     {succeeded}/{total_requests} succeeded ({errors} errors) across {concurrency} threads");
    println!("Elapsed:      {:.2} ms", elapsed_secs * 1000.0);
    println!("Throughput:   {:.1} req/s", rps);
    println!("Latency:      p50={p50_ms:.2} ms, p99={p99_ms:.2} ms");
    println!("IRQs:         virtio_net={virtio_net_irqs}, lapic_timer={lapic_timer_irqs}");
    println!("Idle:         halts={idle_halts}, halted={idle_halt_ms:.2} ms");
    println!("Static OK:    /static/index.html ({}B), /static/config.json ({}B)", index_body.len(), config_body.len());
    println!("RNG OK:       /random -> 16B ({rand1_hex}), /random -> 16B ({rand2_hex}), /wasm nonce={wasm_nonce}");
    println!("WASM GET:     /wasm?a=19&b=23 -> {wasm_body}");
    println!("WASM POST:    /wasm -> {wasm_post_body}");
    println!(
        "FN OK:        /fn -> {}, GET /fn/hash -> {}, POST /fn/hash -> {}, /fn/missing -> 404",
        fn_list_body.trim(),
        fn_hash_get_body.trim(),
        fn_hash_body.trim()
    );
    println!(
        "FN CONFIG:    GET /fn/config?tag=v11 -> {}, GET /fn/config?asset=/handler.wasm -> {}, POST /fn/config -> {}",
        fn_cfg_get_body.trim(),
        fn_cfg_blk_body.trim(),
        fn_cfg_post_body.trim()
    );
    println!(
        "WASI ECHO:    GET /fn/wasi-echo?hello=wasi -> {}, POST /fn/wasi-echo -> {}",
        fn_wasi_get_body.trim(),
        fn_wasi_post_body.trim()
    );
    println!("WASM TRAP:    /wasm/trap -> 429 {trap_body}");
    println!("Metrics:      {metrics_body}");
    println!("\n=== /metrics/prometheus ===\n{}", prom_body.trim());

    if errors > 0 || succeeded != total_requests {
        let lines: Vec<_> = drained_log.lines().collect();
        eprintln!("Drained QEMU lines: {}", lines.len());
        for line in lines.iter().rev().take(25).rev() {
            eprintln!("QEMU: {line}");
        }
        eprintln!("FAIL: benchmark had {errors} errors ({succeeded}/{total_requests})");
        std::process::exit(1);
    }
    if dma_zc == 0
        || dma_bounce != 0
        || boot_ready_us == 0
        || wasm_compile_us == 0
        || initfs_files != expected_initfs_files as u64
        || wasm_invocations < 9
        || wasm_host_calls < 2
        || wasm_functions < 4
        || wasm_traps < 1
        || virtio_net_irqs == 0
        || rng_bytes_generated < 56
        || rng_calls < 5
        || http_timeouts != 0
    {
        eprintln!(
            "FAIL: invalid telemetry (dma_zc={dma_zc}, dma_bounce={dma_bounce}, boot_ready_us={boot_ready_us}, wasm_compile_us={wasm_compile_us}, initfs_files={initfs_files}, wasm_functions={wasm_functions}, wasm_invocations={wasm_invocations}, wasm_host_calls={wasm_host_calls}, wasm_traps={wasm_traps}, virtio_net_irqs={virtio_net_irqs}, rng_bytes_generated={rng_bytes_generated}, rng_calls={rng_calls}, http_timeouts={http_timeouts})"
        );
        std::process::exit(1);
    }
    println!(
        "\nPASS: 100% zero-copy DMA + hardware entropy + multi-fn Rust-WASM verified (dma_zero_copy_shares={dma_zc}, dma_bounce_copies=0, http_timeouts=0, rng_bytes={rng_bytes_generated}, virtio_net_irqs={virtio_net_irqs}, idle_halts={idle_halts}, wasm_functions={wasm_functions}, wasm_invocations={wasm_invocations}, wasm_host_calls={wasm_host_calls}, wasm_traps={wasm_traps})"
    );
}

fn package_bundle(
    root: &Path,
    out_dir: &Path,
    assets_dir: &Path,
    selftest: bool,
    net: &NetworkSpec,
) {
    let features: &[&str] = if selftest { &["selftest"] } else { &[] };
    let (kernel_elf, elf_bytes) = build_kernel(root, true, features);
    fs::create_dir_all(out_dir)
        .unwrap_or_else(|e| panic!("failed to create {}: {e}", out_dir.display()));

    let dist_elf = out_dir.join("ember.elf");
    fs::copy(&kernel_elf, &dist_elf)
        .unwrap_or_else(|e| panic!("failed to copy ELF to {}: {e}", dist_elf.display()));

    let dist_initfs = out_dir.join("initfs.img");
    let manifest = pack_initfs(assets_dir, &dist_initfs);
    let initfs_bytes = fs::metadata(&dist_initfs)
        .expect("failed to stat initfs.img")
        .len();

    let boot_args = format!("console=ttyS0 reboot=k panic=1 {}", net.boot_args_suffix());
    let firecracker_json = format!(
        r#"{{
  "boot-source": {{
    "kernel_image_path": "./ember.elf",
    "boot_args": "{boot_args}"
  }},
  "drives": [
    {{
      "drive_id": "initfs",
      "path_on_host": "./initfs.img",
      "is_root_device": false,
      "is_read_only": true
    }}
  ],
  "network-interfaces": [
    {{
      "iface_id": "eth0",
      "guest_mac": "52:54:00:12:34:56",
      "host_dev_name": "tap0"
    }}
  ],
  "entropy": {{}},
  "machine-config": {{
    "vcpu_count": 1,
    "mem_size_mib": 128,
    "smt": false
  }}
}}
"#
    );
    fs::write(out_dir.join("firecracker.json"), firecracker_json)
        .expect("failed to write firecracker.json");

    let gw_cidr = format!("{}/{}", net.gateway_str(), net.prefix_len);
    let health_url = if net.guest_port == 80 {
        format!("http://{}/health", net.ip_str())
    } else {
        format!("http://{}:{}/health", net.ip_str(), net.guest_port)
    };
    let run_script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${{BASH_SOURCE[0]}}")" && pwd)"
cd "$SCRIPT_DIR"

if ! ip link show tap0 >/dev/null 2>&1; then
  sudo ip tuntap add dev tap0 mode tap
  sudo ip addr add {gw_cidr} dev tap0
  sudo ip link set tap0 up
fi

echo "Ember guest HTTP endpoint: {health_url}"
exec firecracker --no-api --config-file firecracker.json
"#
    );
    let run_script_path = out_dir.join("run-firecracker.sh");
    fs::write(&run_script_path, run_script).expect("failed to write run-firecracker.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&run_script_path)
            .expect("failed to read script metadata")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&run_script_path, perms)
            .expect("failed to chmod run-firecracker.sh");
    }

    let containerfile = r#"FROM scratch
COPY ember.elf /ember.elf
COPY initfs.img /initfs.img
COPY firecracker.json /firecracker.json
LABEL org.opencontainers.image.title="ember-unikernel"
LABEL org.opencontainers.image.description="Ember Rust-native PVH x86_64 microVM unikernel bundle"
"#;
    fs::write(out_dir.join("Containerfile"), containerfile)
        .expect("failed to write Containerfile");

    let files_json: Vec<String> = manifest
        .iter()
        .map(|(name, size)| format!("{{\"name\":\"{name}\",\"bytes\":{size}}}"))
        .collect();
    let guest_ip = net.cidr_str();
    let guest_gw = net.gateway_str();
    let http_port = net.guest_port;
    let manifest_json = format!(
        "{{\n  \"name\": \"ember\",\n  \"target\": \"x86_64-unknown-none\",\n  \"abi\": \"PVH\",\n  \"selftest\": {selftest},\n  \"guest_ip\": \"{guest_ip}\",\n  \"guest_gw\": \"{guest_gw}\",\n  \"http_port\": {http_port},\n  \"elf_file\": \"ember.elf\",\n  \"elf_bytes\": {elf_bytes},\n  \"initfs_file\": \"initfs.img\",\n  \"initfs_bytes\": {initfs_bytes},\n  \"initfs_format\": \"EMBERFS1\",\n  \"assets\": [{}]\n}}\n",
        files_json.join(", ")
    );
    fs::write(out_dir.join("bundle-manifest.json"), manifest_json)
        .expect("failed to write bundle-manifest.json");

    println!(
        "Packaged Firecracker/OCI bundle at {} (ember.elf={}B, initfs.img={}B, ip={}, gw={}, port={})",
        out_dir.display(),
        elf_bytes,
        initfs_bytes,
        guest_ip,
        guest_gw,
        http_port
    );
}

fn capture_fault_test_log(
    kernel_elf: &Path,
    initfs_img: &Path,
    append: &str,
    expected_marker: &str,
) -> (Vec<String>, bool, bool) {
    let mut child = spawn_qemu_args_with_append(kernel_elf, initfs_img, DEFAULT_PORT, append)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("failed to launch qemu-system-x86_64");

    let stdout = child.stdout.take().expect("failed to capture QEMU stdout");
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let reader_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(None);
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                    if tx.send(Some(trimmed)).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut lines = Vec::new();
    let mut caught_expected = false;
    let mut hit_double_fault = false;

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let timeout = if caught_expected {
            Duration::from_millis(50)
        } else {
            deadline.saturating_duration_since(now)
        };
        match rx.recv_timeout(timeout) {
            Ok(Some(line)) => {
                if line.contains(expected_marker) {
                    caught_expected = true;
                }
                if line.contains("EXCEPTION: DOUBLE FAULT")
                    || line.contains("EXCEPTION: GENERAL PROTECTION FAULT")
                    || line.contains("[KERNEL PANIC]")
                {
                    hit_double_fault = true;
                }
                lines.push(line);
                if hit_double_fault {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = reader_handle.join();
    (lines, caught_expected, hit_double_fault)
}

fn run_guard_page_test(kernel_elf: &Path, initfs_img: &Path) {
    let (lines, caught_overflow, hit_double_fault) = capture_fault_test_log(
        kernel_elf,
        initfs_img,
        "console=ttyS0",
        "[FAULT] STACK OVERFLOW: hit unmapped boot stack guard page",
    );

    println!("=== QEMU Guard-Page Test Log ===");
    for line in &lines {
        println!("{line}");
    }

    let has_unmap = lines
        .iter()
        .any(|l| l.contains("[MEM] Boot stack guard page unmapped at 0x"));
    let has_trigger = lines
        .iter()
        .any(|l| l.contains("[TEST] Triggering intentional boot stack overflow into guard page..."));

    if !has_unmap || !has_trigger || !caught_overflow || hit_double_fault {
        eprintln!(
            "FAIL: guard page verification failed (unmap={has_unmap}, trigger={has_trigger}, overflow={caught_overflow}, double_fault_or_panic={hit_double_fault})"
        );
        std::process::exit(1);
    }

    println!("\nPASS: Stack overflow caught cleanly on dedicated #PF IST stack!");
}

fn run_wx_test(kernel_elf: &Path, initfs_img: &Path) {
    let cases = [
        (
            "rodata",
            "console=ttyS0 ember.wx_test=rodata",
            "[TEST] Triggering intentional write to read-only .rodata",
            "[FAULT] W^X VIOLATION (RO)",
        ),
        (
            "nx",
            "console=ttyS0 ember.wx_test=nx",
            "[TEST] Triggering intentional execution from non-executable heap",
            "[FAULT] W^X VIOLATION (NX)",
        ),
    ];

    for (label, append, trigger_marker, fault_marker) in cases {
        let (lines, caught_fault, hit_double_fault) =
            capture_fault_test_log(kernel_elf, initfs_img, append, fault_marker);

        println!("\n=== QEMU W^X Test Log ({label}) ===");
        for line in &lines {
            println!("{line}");
        }

        let has_wx = lines.iter().any(|l| l.contains("[MEM] W^X enforced"));
        let has_trigger = lines.iter().any(|l| l.contains(trigger_marker));

        if !has_wx || !has_trigger || !caught_fault || hit_double_fault {
            eprintln!(
                "FAIL: W^X '{label}' verification failed (wx={has_wx}, trigger={has_trigger}, fault={caught_fault}, double_fault_or_panic={hit_double_fault})"
            );
            std::process::exit(1);
        }
    }

    println!(
        "\nPASS: Hardware W^X verified (read-only .rodata + non-executable heap both enforced in Ring 0)!"
    );
}

fn parse_ps_cputime_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parts: Vec<&str> = trimmed.split(':').collect();
    let (hours, mins, secs_str) = match parts.as_slice() {
        [m, s] => (0u64, m.parse::<u64>().ok()?, *s),
        [h, m, s] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *s),
        _ => return None,
    };

    let (whole_s, frac_ms) = if let Some((s, frac)) = secs_str.split_once('.') {
        let secs = s.parse::<u64>().ok()?;
        let digits: String = frac.chars().take(3).collect();
        let padded = format!("{digits:0<3}");
        let ms = padded.parse::<u64>().ok()?;
        (secs, ms)
    } else {
        (secs_str.parse::<u64>().ok()?, 0u64)
    };

    Some(hours * 3_600_000 + mins * 60_000 + whole_s * 1_000 + frac_ms)
}

fn sample_process_cpu_ms(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "time="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_ps_cputime_ms(&text)
}

fn run_idle_test(kernel_elf: &Path, elf_bytes: u64, initfs_img: &Path, port: u16) {
    const IDLE_SLEEP_MS: u64 = 1500;

    let (mut child, startup_log, drain_handle) =
        spawn_and_wait_http_ready(kernel_elf, initfs_img, port, None);

    println!("=== QEMU Startup Log ===");
    for line in &startup_log {
        println!("{line}");
    }

    let m0_resp = http_get(port, "/metrics").expect("initial /metrics failed");
    let (_, m0_body) = split_response(&m0_resp);
    let m0_body = m0_body.trim();

    let u0 = extract_json_u64(m0_body, "uptime_ms").unwrap_or(0);
    let h0 = extract_json_u64(m0_body, "idle_halts").unwrap_or(0);
    let hu0 = extract_json_u64(m0_body, "idle_halt_us").unwrap_or(0);
    let v0 = extract_json_u64(m0_body, "virtio_net_irqs").unwrap_or(0);
    let lt0 = extract_json_u64(m0_body, "lapic_timer_irqs").unwrap_or(0);

    let pid = child.id();
    let cpu0 = sample_process_cpu_ms(pid);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_millis(IDLE_SLEEP_MS));
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    let cpu1 = sample_process_cpu_ms(pid);

    let m1_resp = http_get(port, "/metrics").expect("post-idle /metrics failed");
    let (_, m1_body) = split_response(&m1_resp);
    let m1_body = m1_body.trim();

    let health_resp = http_get(port, "/health").expect("post-idle /health failed");
    let (health_hdr, health_body) = split_response(&health_resp);
    let health_body = health_body.trim();

    let _ = child.kill();
    let _ = child.wait();
    let _ = drain_handle.join();

    let u1 = extract_json_u64(m1_body, "uptime_ms").unwrap_or(0);
    let h1 = extract_json_u64(m1_body, "idle_halts").unwrap_or(0);
    let hu1 = extract_json_u64(m1_body, "idle_halt_us").unwrap_or(0);
    let v1 = extract_json_u64(m1_body, "virtio_net_irqs").unwrap_or(0);
    let lt1 = extract_json_u64(m1_body, "lapic_timer_irqs").unwrap_or(0);
    let dma_bounce = extract_json_u64(m1_body, "dma_bounce_copies").unwrap_or(u64::MAX);

    let delta_uptime_ms = u1.saturating_sub(u0);
    let delta_halts = h1.saturating_sub(h0);
    let delta_halt_us = hu1.saturating_sub(hu0);
    let delta_net_irqs = v1.saturating_sub(v0);
    let delta_timer_irqs = lt1.saturating_sub(lt0);

    let halt_pct = if delta_uptime_ms > 0 {
        (delta_halt_us as f64 / (delta_uptime_ms as f64 * 1000.0)) * 100.0
    } else {
        0.0
    };
    let cpu_ms = match (cpu0, cpu1) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => 0,
    };
    let cpu_pct = (cpu_ms as f64 / elapsed_ms.max(1) as f64) * 100.0;
    let elf_kib = elf_bytes as f64 / 1024.0;

    println!("\n=== Phase 9B Idle Sleep Summary (QEMU microvm TCG) ===");
    println!("ELF size:              {elf_kib:.1} KiB ({elf_bytes} bytes)");
    println!("Idle window:           {elapsed_ms} ms");
    println!("Guest uptime delta:    {delta_uptime_ms} ms");
    println!(
        "Guest hlt time:        {:.2} ms ({halt_pct:.1}% halted across {delta_halts} halts)",
        delta_halt_us as f64 / 1000.0
    );
    println!(
        "IRQs during idle+wake: virtio_net=+{delta_net_irqs}, lapic_timer=+{delta_timer_irqs}"
    );
    println!("Host QEMU CPU delta:   {cpu_ms} ms ({cpu_pct:.1}% of 1 core)");
    println!("Post-idle /health:     200 OK {health_body}");

    let halt_pct_int = if delta_uptime_ms > 0 {
        (delta_halt_us * 100) / (delta_uptime_ms * 1000)
    } else {
        0
    };

    assert!(
        health_hdr.starts_with("HTTP/1.1 200 OK") && health_body.contains("\"status\":\"ok\""),
        "unexpected post-idle /health response: {health_resp:?}"
    );
    if delta_halts == 0 || delta_uptime_ms == 0 || halt_pct_int < 80 || dma_bounce != 0 || delta_net_irqs == 0 {
        eprintln!(
            "FAIL: idle sleep check failed (delta_halts={delta_halts}, delta_uptime_ms={delta_uptime_ms}, halt_pct={halt_pct:.1}%, dma_bounce={dma_bounce}, delta_net_irqs={delta_net_irqs})"
        );
        std::process::exit(1);
    }

    println!(
        "\nPASS: Tickless sti;hlt idle sleep verified ({halt_pct:.1}% guest halted, host CPU {cpu_pct:.1}%, instant VirtIO IRQ wakeup)!"
    );
}

fn run_config_test(kernel_elf: &Path, elf_bytes: u64, initfs_img: &Path) {
    const HOST_PORT: u16 = 8098;
    let spec = NetworkSpec {
        ip: [10, 10, 0, 42],
        prefix_len: 24,
        gateway: [10, 10, 0, 1],
        guest_port: 8088,
    };

    let (mut child, startup_log, drain_handle) =
        spawn_and_wait_http_ready(kernel_elf, initfs_img, HOST_PORT, Some(&spec));

    println!("=== QEMU Startup Log (custom PVH cmdline) ===");
    for line in &startup_log {
        println!("{line}");
    }

    let health_resp = http_get(HOST_PORT, "/health").expect("GET /health on custom config failed");
    let metrics_resp = http_get(HOST_PORT, "/metrics").expect("GET /metrics on custom config failed");
    let wasm_post_resp = http_post(HOST_PORT, "/wasm", b"dynamic config ok")
        .expect("POST /wasm on custom config failed");

    let _ = child.kill();
    let _ = child.wait();
    let _ = drain_handle.join();

    let (health_hdr, health_body) = split_response(&health_resp);
    let health_body = health_body.trim();
    assert!(
        health_hdr.starts_with("HTTP/1.1 200 OK") && health_body.contains("\"status\":\"ok\""),
        "unexpected /health response: {health_resp:?}"
    );

    let (metrics_hdr, metrics_body) = split_response(&metrics_resp);
    let metrics_body = metrics_body.trim();
    let dma_bounce = extract_json_u64(metrics_body, "dma_bounce_copies").unwrap_or(u64::MAX);
    assert!(
        metrics_hdr.starts_with("HTTP/1.1 200 OK")
            && metrics_body.contains("\"ip\":\"10.10.0.42/24\"")
            && metrics_body.contains("\"gateway\":\"10.10.0.1\"")
            && metrics_body.contains("\"http_port\":8088")
            && dma_bounce == 0,
        "unexpected /metrics config telemetry: {metrics_resp:?}"
    );

    let (wasm_hdr, wasm_body) = split_response(&wasm_post_resp);
    let wasm_body = wasm_body.trim();
    assert!(
        wasm_hdr.starts_with("HTTP/1.1 200 OK")
            && wasm_body.contains("\"echo_upper\":\"DYNAMIC CONFIG OK\""),
        "unexpected POST /wasm response: {wasm_post_resp:?}"
    );

    let has_cfg_log = startup_log.iter().any(|l| {
        l.contains("[CFG] ip=10.10.0.42/24 gw=10.10.0.1 http_port=8088")
            && l.contains("(source=cmdline)")
    });
    let has_http_log = startup_log
        .iter()
        .any(|l| l.contains("[HTTP] Async HTTP/1.1 server listening on 10.10.0.42:8088"));
    assert!(
        has_cfg_log && has_http_log,
        "missing expected [CFG] or [HTTP] startup log lines"
    );

    println!("\n=== Phase 10A Dynamic Config Summary (QEMU microvm TCG) ===");
    println!("ELF size:    {:.1} KiB ({elf_bytes} bytes)", elf_bytes as f64 / 1024.0);
    println!("Cmdline:     console=ttyS0 {}", spec.boot_args_suffix());
    println!("Forwarded:   http://127.0.0.1:{HOST_PORT}/ -> 10.10.0.42:8088");
    println!("GET /health: 200 OK {health_body}");
    println!("POST /wasm:  200 OK {wasm_body}");
    println!("Metrics:     {metrics_body}");
    println!(
        "\nPASS: Dynamic PVH cmdline network config verified (ip=10.10.0.42/24, gw=10.10.0.1, port=8088, dma_bounce_copies=0)!"
    );
}

fn spawn_and_wait_http_ready(
    kernel_elf: &Path,
    initfs_img: &Path,
    port: u16,
    net: Option<&NetworkSpec>,
) -> (
    std::process::Child,
    Vec<String>,
    std::thread::JoinHandle<String>,
) {
    spawn_and_wait_http_ready_with_append(kernel_elf, initfs_img, port, "console=ttyS0", net)
}

fn wait_for_qemu_self_exit(
    child: &mut std::process::Child,
    timeout: Duration,
    label: &str,
) -> (std::process::ExitStatus, Duration) {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (status, start.elapsed()),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("{label}: QEMU did not self-exit within {} ms", timeout.as_millis());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("{label}: failed polling QEMU exit status: {err}"),
        }
    }
}

fn run_shutdown_test(
    root: &Path,
    kernel_elf: &Path,
    elf_bytes: u64,
    initfs_img: &Path,
    port: u16,
) {
    // 1. Default safety check: without ember.shutdown=1, POST /shutdown must return 403 Forbidden.
    {
        let (mut child, _, drain_handle) =
            spawn_and_wait_http_ready(kernel_elf, initfs_img, port, None);
        let denied_resp =
            http_post(port, "/shutdown", &[]).expect("POST /shutdown (default) failed");
        let health_resp = http_get(port, "/health").expect("GET /health after 403 failed");
        let _ = child.kill();
        let _ = child.wait();
        let _ = drain_handle.join();

        let (denied_hdr, denied_body) = split_response(&denied_resp);
        let denied_body = denied_body.trim();
        assert!(
            denied_hdr.starts_with("HTTP/1.1 403 Forbidden")
                && denied_body.contains("\"error\":\"shutdown_disabled\""),
            "expected 403 shutdown_disabled by default, got: {denied_resp:?}"
        );
        let (health_hdr, health_body) = split_response(&health_resp);
        assert!(
            health_hdr.starts_with("HTTP/1.1 200 OK") && health_body.contains("\"status\":\"ok\""),
            "VM unhealthy after 403 shutdown attempt: {health_resp:?}"
        );
        println!("Sub-test 1 (default safety): POST /shutdown -> 403 Forbidden {denied_body}");
    }

    // 2. Graceful POST /shutdown with reboot=k ember.shutdown=1: QEMU must self-exit with code 0.
    let (http_exit, http_exit_elapsed, http_full_log, http_resp_body) = {
        let (mut child, startup_log, drain_handle) = spawn_and_wait_http_ready_with_append(
            kernel_elf,
            initfs_img,
            port,
            "console=ttyS0 reboot=k ember.shutdown=1",
            None,
        );
        let resp = http_post(port, "/shutdown", &[]).expect("POST /shutdown (enabled) failed");
        let (hdr, body) = split_response(&resp);
        let body = body.trim().to_string();
        assert!(
            hdr.starts_with("HTTP/1.1 200 OK") && body.contains("\"status\":\"shutting_down\""),
            "unexpected POST /shutdown response: {resp:?}"
        );

        let (status, elapsed) =
            wait_for_qemu_self_exit(&mut child, Duration::from_millis(3000), "POST /shutdown");
        let drained = drain_handle.join().unwrap_or_default();
        let mut full_log = startup_log;
        full_log.extend(drained.lines().map(ToString::to_string));
        (status, elapsed, full_log, body)
    };

    assert!(
        http_exit.success(),
        "QEMU exited with non-zero status on POST /shutdown: {http_exit:?}"
    );
    assert!(
        http_full_log
            .iter()
            .any(|l| l.contains("[POWER] MicroVM shutdown initiated (reason=http_post_shutdown")),
        "missing [POWER] shutdown log for POST /shutdown"
    );
    println!("\n=== Phase 10B POST /shutdown Self-Exit Log (tail) ===");
    for line in http_full_log.iter().rev().take(8).rev() {
        println!("{line}");
    }
    println!(
        "Sub-test 2 (POST /shutdown): 200 OK {http_resp_body} -> QEMU self-exited ({http_exit}, elapsed={:.1} ms)",
        http_exit_elapsed.as_secs_f64() * 1000.0
    );

    // 3. panic=1 crash-exit with --features panic-test: QEMU must flush panic and self-exit with code 0.
    let (panic_elf, _) = build_kernel(root, true, &["panic-test"]);
    let mut panic_child = spawn_qemu_args_with_net(
        &panic_elf,
        initfs_img,
        port,
        "console=ttyS0 reboot=k panic=1",
        None,
    )
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::inherit())
    .spawn()
    .expect("failed to launch qemu-system-x86_64 for panic=1 test");
    let panic_stdout = panic_child
        .stdout
        .take()
        .expect("failed to capture panic-test stdout");
    let panic_reader_handle = std::thread::spawn(move || {
        let mut s = String::new();
        let mut r = BufReader::new(panic_stdout);
        let _ = r.read_to_string(&mut s);
        s
    });

    let (panic_exit, panic_elapsed) =
        wait_for_qemu_self_exit(&mut panic_child, Duration::from_millis(3000), "panic=1");
    let panic_log = panic_reader_handle.join().unwrap_or_default();

    // Restore the production release ELF so subsequent `--no-build` runs never boot `panic-test`.
    let _ = build_kernel_inner(root, true, &[], true);

    assert!(
        panic_exit.success(),
        "QEMU exited with non-zero status on panic=1: {panic_exit:?}"
    );
    assert!(
        panic_log.contains("[KERNEL PANIC]")
            && panic_log.contains("intentional panic=1 self-exit test")
            && panic_log.contains("[POWER] MicroVM shutdown initiated (reason=kernel_panic"),
        "missing expected panic/power log output in panic=1 test:\n{panic_log}"
    );

    println!("\n=== Phase 10B panic=1 Crash-Exit Log ===");
    for line in panic_log.lines() {
        println!("{line}");
    }
    println!(
        "\n=== Phase 10B MicroVM Shutdown Summary (QEMU microvm TCG) ===\n\
         Production ELF:       {:.1} KiB ({elf_bytes} bytes)\n\
         Default /shutdown:    403 Forbidden (VM stays alive)\n\
         Enabled /shutdown:    200 OK -> exit={} ({:.1} ms, zero child.kill())\n\
         panic=1 crash exit:   exit={} ({:.1} ms, zero child.kill())",
        elf_bytes as f64 / 1024.0,
        http_exit,
        http_exit_elapsed.as_secs_f64() * 1000.0,
        panic_exit,
        panic_elapsed.as_secs_f64() * 1000.0,
    );
    println!(
        "\nPASS: Graceful POST /shutdown + default 403 protection + panic=1 auto-exit all verified (QEMU exited cleanly on its own)!"
    );
}

fn run_timeouts_test(kernel_elf: &Path, elf_bytes: u64, initfs_img: &Path, port: u16) {
    let (mut child, startup_log, drain_handle) = spawn_and_wait_http_ready_with_append(
        kernel_elf,
        initfs_img,
        port,
        "console=ttyS0 reboot=k panic=1 ember.shutdown=1 ember.http_timeout_ms=300",
        None,
    );

    assert!(
        startup_log
            .iter()
            .any(|l| l.contains("[CFG]") && l.contains("timeout_ms=300")),
        "missing expected timeout_ms=300 in [CFG] log: {startup_log:?}"
    );

    // Case 1: Full-pool Slowloris saturation across all 4 concurrent Ember HTTP workers.
    let mut stalled_streams = Vec::with_capacity(4);
    for idx in 0..4 {
        let mut s = open_tcp_stream(
            "127.0.0.1",
            port,
            None,
            Duration::from_millis(1500),
        )
        .unwrap_or_else(|e| panic!("Case 1 connect {idx} failed: {e}"));
        s.write_all(b"GET / HTTP/1.1\r\nHost: slowloris\r\n")
            .unwrap_or_else(|e| panic!("Case 1 write {idx} failed: {e}"));
        let _ = s.flush();
        stalled_streams.push(s);
    }

    let case1_start = Instant::now();
    let handles: Vec<_> = stalled_streams
        .into_iter()
        .map(|mut s| {
            std::thread::spawn(move || {
                let mut raw = String::new();
                s.read_to_string(&mut raw)
                    .map_err(|e| format!("read_to_string failed: {e}"))?;
                Ok::<(String, f64), String>((raw, case1_start.elapsed().as_secs_f64() * 1000.0))
            })
        })
        .collect();

    let mut slowloris_results = Vec::with_capacity(4);
    for (idx, h) in handles.into_iter().enumerate() {
        let (resp, elapsed_ms) = h
            .join()
            .unwrap_or_else(|_| panic!("Case 1 worker thread {idx} panicked"))
            .unwrap_or_else(|e| panic!("Case 1 socket {idx} failed: {e}"));
        assert!(
            elapsed_ms <= 1500.0,
            "Case 1 socket {idx} took too long to timeout ({elapsed_ms:.1} ms)"
        );
        assert!(
            resp.starts_with("HTTP/1.1 408 Request Timeout") || resp.is_empty(),
            "Case 1 socket {idx} expected 408 Request Timeout or clean close, got: {resp:?}"
        );
        slowloris_results.push((resp, elapsed_ms));
    }
    let case1_elapsed_ms = case1_start.elapsed().as_secs_f64() * 1000.0;

    // Case 2: Post-attack worker recovery — immediately serve GET /health -> 200 OK.
    let recovery_resp = http_get(port, "/health").expect("Case 2 GET /health failed");
    let (rec_hdr, rec_body) = split_response(&recovery_resp);
    let rec_body = rec_body.trim();
    assert!(
        rec_hdr.starts_with("HTTP/1.1 200 OK") && rec_body.contains("\"status\":\"ok\""),
        "Case 2 post-Slowloris recovery failed: {recovery_resp:?}"
    );

    // Case 3: Keep-alive idle reclamation (valid keep-alive request followed by silence).
    let (idle_close_ms, idle_extra_bytes) = {
        let mut s = open_tcp_stream(
            "127.0.0.1",
            port,
            None,
            Duration::from_millis(1500),
        )
        .expect("Case 3 connect failed");
        let mut buf = Vec::new();
        let (hdr, body) = http_send_on_stream_raw_host(
            &mut s,
            &mut buf,
            "127.0.0.1",
            port,
            "GET",
            "/health",
            &[],
            false,
        )
        .expect("Case 3 keep-alive GET /health failed");
        let body_str = String::from_utf8_lossy(&body);
        assert!(
            hdr.starts_with("HTTP/1.1 200 OK") && body_str.contains("\"status\":\"ok\""),
            "Case 3 unexpected /health response: {hdr:?} {body_str:?}"
        );
        let idle_start = Instant::now();
        let mut extra = Vec::new();
        s.read_to_end(&mut extra)
            .expect("Case 3 failed waiting for idle socket closure");
        (idle_start.elapsed().as_secs_f64() * 1000.0, extra.len())
    };
    assert!(
        idle_close_ms <= 1500.0 && idle_extra_bytes == 0,
        "Case 3 expected clean keep-alive EOF within 1500ms with 0 extra bytes, got elapsed={idle_close_ms:.1}ms extra={idle_extra_bytes}B"
    );

    // Case 4: Verify telemetry (`http_timeouts >= 5`, `dma_bounce_copies == 0`) & clean self-exit.
    let metrics_resp = http_get(port, "/metrics").expect("Case 4 GET /metrics failed");
    let prom_resp = http_get(port, "/metrics/prometheus").expect("Case 4 GET /metrics/prometheus failed");
    let shutdown_resp = http_post(port, "/shutdown", &[]).expect("Case 4 POST /shutdown failed");

    let (exit_status, shutdown_elapsed) =
        wait_for_qemu_self_exit(&mut child, Duration::from_millis(3000), "test-timeouts");
    let drained_log = drain_handle.join().unwrap_or_default();

    let (sh_hdr, sh_body) = split_response(&shutdown_resp);
    assert!(
        sh_hdr.starts_with("HTTP/1.1 200 OK") && sh_body.contains("\"status\":\"shutting_down\""),
        "Case 4 unexpected POST /shutdown response: {shutdown_resp:?}"
    );
    assert!(
        exit_status.success(),
        "Case 4 QEMU exited non-zero on POST /shutdown: {exit_status:?}"
    );

    let (m_hdr, metrics_body) = split_response(&metrics_resp);
    let metrics_body = metrics_body.trim();
    let http_timeouts = extract_json_u64(metrics_body, "http_timeouts").unwrap_or(0);
    let dma_bounce = extract_json_u64(metrics_body, "dma_bounce_copies").unwrap_or(u64::MAX);
    assert!(
        m_hdr.starts_with("HTTP/1.1 200 OK") && http_timeouts >= 5 && dma_bounce == 0,
        "Case 4 invalid metrics (expected http_timeouts>=5 and dma_bounce_copies=0): {metrics_resp:?}"
    );
    assert!(
        prom_resp.contains("ember_http_timeouts_total"),
        "Case 4 missing ember_http_timeouts_total in Prometheus output: {prom_resp:?}"
    );

    println!("\n=== Stage 6A HTTP Timeout & Slowloris Summary (QEMU microvm TCG) ===");
    println!("Production ELF:         {:.1} KiB ({elf_bytes} bytes)", elf_bytes as f64 / 1024.0);
    println!("Config timeout:         ember.http_timeout_ms=300 (idle keep-alive=600 ms)");
    println!(
        "Case 1 (4x Slowloris):  4/4 reclaimed in {case1_elapsed_ms:.1} ms ({}x 408 Request Timeout)",
        slowloris_results
            .iter()
            .filter(|(r, _)| r.starts_with("HTTP/1.1 408 Request Timeout"))
            .count()
    );
    println!("Case 2 (Post-Attack):   GET /health -> 200 OK {rec_body}");
    println!("Case 3 (Keep-Alive):    Idle socket cleanly closed in {idle_close_ms:.1} ms (0 extra bytes)");
    println!(
        "Case 4 (Telemetry):     http_timeouts={http_timeouts}, dma_bounce_copies={dma_bounce}, vm_exit=0 ({:.1} ms, 0 kills)",
        shutdown_elapsed.as_secs_f64() * 1000.0
    );
    for line in drained_log.lines().filter(|l| l.contains("[HTTP] worker=") && (l.contains("408") || l.contains("idle timeout"))) {
        println!("  guest-log: {line}");
    }
    println!(
        "\nPASS: HTTP Slowloris + keep-alive idle timeouts verified (4/4 stalled sockets reclaimed, idle socket closed, http_timeouts={http_timeouts}, dma_bounce_copies=0, vm_exit=0)!"
    );
}

fn find_binary_in_path(bin: &Path) -> Option<PathBuf> {
    let is_exec_file = |p: &Path| -> bool {
        if !p.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(p)
                .map(|m| (m.permissions().mode() & 0o111) != 0)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            true
        }
    };

    if bin.components().count() > 1 {
        return is_exec_file(bin).then(|| bin.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_exec_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn check_vmm_preflight(cfg: &EphemeralVmmConfig) -> Result<Option<PathBuf>, String> {
    match cfg.vmm {
        VmmBackend::Qemu => {
            let qemu = qemu_binary();
            if find_binary_in_path(&qemu).is_none() {
                return Err(format!(
                    "QEMU binary '{}' was not found on PATH.\nInstall QEMU first:\n  macOS:         brew install qemu\n  Ubuntu/Debian: sudo apt update && sudo apt install -y qemu-system-x86\n(Or point QEMU=/path/to/qemu-system-x86_64.)",
                    qemu.display()
                ));
            }
            Ok(None)
        }
        VmmBackend::Firecracker => {
            if !cfg!(target_os = "linux") {
                return Err(format!(
                    "AWS Firecracker (--vmm firecracker / snapshot-create / test-snapshot) requires an x86_64 Linux host with /dev/kvm (detected OS: {}).\nUse '--vmm qemu' locally on macOS/non-Linux machines, or run Firecracker commands on an x86_64 Linux/KVM host.",
                    std::env::consts::OS
                ));
            }

            let kvm_path = Path::new("/dev/kvm");
            if !kvm_path.exists() {
                return Err(
                    "/dev/kvm was not found on this Linux host.\nEnable KVM hardware virtualization (or nested KVM in your cloud VM), or use '--vmm qemu'.".to_string(),
                );
            }
            if let Err(err) = fs::OpenOptions::new().read(true).write(true).open(kvm_path) {
                return Err(format!(
                    "/dev/kvm exists but is not readable/writable ({err}).\nGrant KVM access (e.g., add your user to the 'kvm' group or run on a KVM-enabled x86_64 Linux host), or use '--vmm qemu'."
                ));
            }

            let requested = cfg
                .firecracker_bin
                .as_deref()
                .unwrap_or_else(|| Path::new("firecracker"));
            let resolved = find_binary_in_path(requested).ok_or_else(|| {
                format!(
                    "Firecracker binary '{}' was not found.\nInstall AWS Firecracker on PATH or pass '--firecracker-bin <path>', or use '--vmm qemu'.",
                    requested.display()
                )
            })?;

            let tap_sysfs = PathBuf::from("/sys/class/net").join(&cfg.tap);
            if !tap_sysfs.exists() {
                return Err(format!(
                    "TAP network interface '{}' does not exist.\nCreate and bring it up on your Linux KVM host first:\n  sudo ip tuntap add dev {} mode tap user \"$(id -un)\"\n  sudo ip addr add {}/24 dev {}\n  sudo ip link set dev {} up",
                    cfg.tap, cfg.tap, cfg.guest_gw, cfg.tap, cfg.tap
                ));
            }

            Ok(Some(resolved))
        }
    }
}

fn preflight_or_exit(cfg: &EphemeralVmmConfig) -> Option<PathBuf> {
    match check_vmm_preflight(cfg) {
        Ok(bin) => bin,
        Err(msg) => {
            eprintln!("[ember] {msg}");
            std::process::exit(1);
        }
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn json_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn canonical_path_string(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    resolved.to_string_lossy().into_owned()
}

fn resolve_prebuilt_artifacts(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let target_elf = root
        .join("kernel")
        .join("target")
        .join("x86_64-unknown-none")
        .join("release")
        .join("ember");
    let dist_elf = root.join("dist").join("ember.elf");
    let kernel_elf = if target_elf.is_file() {
        target_elf
    } else if dist_elf.is_file() {
        dist_elf
    } else {
        return None;
    };

    let target_initfs = root.join("target").join("initfs.img");
    let dist_initfs = root.join("dist").join("initfs.img");
    let initfs_img = if target_initfs.is_file() {
        target_initfs
    } else if dist_initfs.is_file() {
        dist_initfs
    } else {
        return None;
    };

    Some((kernel_elf, initfs_img))
}

fn alloc_ephemeral_port() -> u16 {
    let listener =
        TcpListener::bind("127.0.0.1:0").expect("failed to bind ephemeral localhost port");
    listener
        .local_addr()
        .expect("failed to query ephemeral port")
        .port()
}

fn ensure_ephemeral_artifacts(
    root: &Path,
    assets_dir: &Path,
    no_build: bool,
    log_to_stderr: bool,
) -> (PathBuf, PathBuf) {
    if no_build {
        if let Some((kernel_elf, initfs_img)) = resolve_prebuilt_artifacts(root) {
            let _ = verify_pvh_elf(&kernel_elf);
            return (kernel_elf, initfs_img);
        }
    }

    let initfs_img = root.join("target").join("initfs.img");
    let _ = build_wasm_guest_inner(root, log_to_stderr);
    let (built_elf, _) = build_kernel_inner(root, true, &[], log_to_stderr);
    pack_initfs_inner(assets_dir, &initfs_img, log_to_stderr);
    (built_elf, initfs_img)
}

fn parse_http_status_code(headers: &str) -> u16 {
    headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0)
}

struct EphemeralInvokeResult {
    route: String,
    status_code: u16,
    content_type: String,
    body: Vec<u8>,
    boot_ms: f64,
    exec_ms: f64,
    shutdown_ms: f64,
    total_ms: f64,
    vm_exit_code: Option<i32>,
    used_fallback_kill: bool,
    serial_log: String,
}

struct RunningEphemeralVm {
    child: std::process::Child,
    host: String,
    port: u16,
    startup_lines: Vec<String>,
    stdout_drain: std::thread::JoinHandle<String>,
    stderr_drain: Option<std::thread::JoinHandle<String>>,
    _temp_cfg: Option<TempFileGuard>,
}

fn spawn_pipe_drain_thread<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = reader.read_to_string(&mut s);
        s
    })
}

fn write_temp_firecracker_config(
    kernel_elf: &Path,
    initfs_img: &Path,
    cfg: &EphemeralVmmConfig,
) -> Result<TempFileGuard, String> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let cfg_path = std::env::temp_dir().join(format!("ember-fc-{pid}-{seq}.json"));

    let elf_abs = json_escape(&canonical_path_string(kernel_elf));
    let initfs_abs = json_escape(&canonical_path_string(initfs_img));
    let boot_args = json_escape(&cfg.firecracker_boot_args());
    let tap = json_escape(&cfg.tap);

    let json = format!(
        r#"{{
  "boot-source": {{
    "kernel_image_path": "{elf_abs}",
    "boot_args": "{boot_args}"
  }},
  "drives": [
    {{
      "drive_id": "initfs",
      "path_on_host": "{initfs_abs}",
      "is_root_device": false,
      "is_read_only": true
    }}
  ],
  "network-interfaces": [
    {{
      "iface_id": "eth0",
      "guest_mac": "52:54:00:12:34:56",
      "host_dev_name": "{tap}"
    }}
  ],
  "entropy": {{}},
  "machine-config": {{
    "vcpu_count": 1,
    "mem_size_mib": 128,
    "smt": false
  }}
}}
"#
    );

    fs::write(&cfg_path, json).map_err(|e| {
        format!(
            "failed writing temp Firecracker config {}: {e}",
            cfg_path.display()
        )
    })?;
    Ok(TempFileGuard(cfg_path))
}

fn spawn_firecracker_and_wait_http_ready(
    kernel_elf: &Path,
    initfs_img: &Path,
    cfg: &EphemeralVmmConfig,
    fc_bin: &Path,
) -> Result<RunningEphemeralVm, String> {
    let temp_cfg = write_temp_firecracker_config(kernel_elf, initfs_img, cfg)?;
    let mut child = Command::new(fc_bin)
        .arg("--no-api")
        .arg("--config-file")
        .arg(&temp_cfg.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed spawning Firecracker '{}': {e}", fc_bin.display()))?;

    let stdout_drain = spawn_pipe_drain_thread(
        child
            .stdout
            .take()
            .expect("failed capturing Firecracker stdout"),
    );
    let stderr_drain = spawn_pipe_drain_thread(
        child
            .stderr
            .take()
            .expect("failed capturing Firecracker stderr"),
    );

    let probe_timeout = Duration::from_millis(50);
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = stdout_drain.join().unwrap_or_default();
                let err = stderr_drain.join().unwrap_or_default();
                return Err(format!(
                    "Firecracker exited before HTTP became ready ({status}): stdout={out:?} stderr={err:?}"
                ));
            }
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed polling Firecracker startup state: {err}"));
            }
        }

        if let Ok((hdr, _)) = http_raw_request_addr(
            &cfg.guest_ip,
            80,
            "GET",
            "/health",
            &[],
            Some(probe_timeout),
            probe_timeout,
        ) {
            if parse_http_status_code(&hdr) == 200 {
                break;
            }
        }

        if Instant::now() >= ready_deadline {
            let _ = child.kill();
            let _ = child.wait();
            let out = stdout_drain.join().unwrap_or_default();
            let err = stderr_drain.join().unwrap_or_default();
            return Err(format!(
                "Firecracker guest http://{}:80/health did not answer within 5s\nstdout:\n{out}\nstderr:\n{err}",
                cfg.guest_ip
            ));
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    Ok(RunningEphemeralVm {
        child,
        host: cfg.guest_ip.clone(),
        port: 80,
        startup_lines: Vec::new(),
        stdout_drain,
        stderr_drain: Some(stderr_drain),
        _temp_cfg: Some(temp_cfg),
    })
}

fn boot_ephemeral_vm(
    kernel_elf: &Path,
    initfs_img: &Path,
    cfg: &EphemeralVmmConfig,
    fc_bin: Option<&Path>,
    verbose: bool,
) -> Result<(RunningEphemeralVm, f64), String> {
    let boot_start = Instant::now();
    let vm = match cfg.vmm {
        VmmBackend::Qemu => {
            let port = alloc_ephemeral_port();
            let (child, startup_lines, stdout_drain) = try_spawn_and_wait_http_ready_inner(
                kernel_elf,
                initfs_img,
                port,
                "console=ttyS0 reboot=k panic=1 ember.shutdown=1",
                None,
                verbose,
            )?;
            RunningEphemeralVm {
                child,
                host: "127.0.0.1".to_string(),
                port,
                startup_lines,
                stdout_drain,
                stderr_drain: None,
                _temp_cfg: None,
            }
        }
        VmmBackend::Firecracker => {
            let bin = fc_bin.ok_or_else(|| "missing Firecracker binary path".to_string())?;
            spawn_firecracker_and_wait_http_ready(kernel_elf, initfs_img, cfg, bin)?
        }
    };
    let boot_ms = boot_start.elapsed().as_secs_f64() * 1000.0;
    Ok((vm, boot_ms))
}

fn format_log_tail(log: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = log.lines().collect();
    if lines.is_empty() {
        return String::from("<empty>");
    }
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn shutdown_running_vm(
    mut vm: RunningEphemeralVm,
) -> Result<(Option<i32>, bool, String, f64), String> {
    let shutdown_start = Instant::now();
    let shutdown_resp = http_raw_request_addr(
        &vm.host,
        vm.port,
        "POST",
        "/shutdown",
        &[],
        None,
        Duration::from_secs(5),
    );
    let deadline = Duration::from_millis(3000);
    let mut used_fallback_kill = false;
    let vm_exit_code = loop {
        match vm.child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                if shutdown_start.elapsed() >= deadline {
                    used_fallback_kill = true;
                    let _ = vm.child.kill();
                    break vm.child.wait().ok().and_then(|s| s.code());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = vm.child.kill();
                let _ = vm.child.wait();
                return Err(format!("failed polling VMM self-exit: {err}"));
            }
        }
    };
    let shutdown_ms = shutdown_start.elapsed().as_secs_f64() * 1000.0;

    let drained = vm.stdout_drain.join().unwrap_or_default();
    let stderr_drained = vm
        .stderr_drain
        .take()
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let mut serial_log = vm.startup_lines.join("\n");
    if !drained.is_empty() {
        if !serial_log.is_empty() && !serial_log.ends_with('\n') {
            serial_log.push('\n');
        }
        serial_log.push_str(&drained);
    }
    if !stderr_drained.is_empty() {
        if !serial_log.is_empty() && !serial_log.ends_with('\n') {
            serial_log.push('\n');
        }
        serial_log.push_str(&stderr_drained);
    }

    let (shutdown_hdr, shutdown_body_bytes) = shutdown_resp.map_err(|e| {
        let tail = format_log_tail(&serial_log, 40);
        format!("POST /shutdown failed: {e}\n=== VMM/Serial Log Tail (last 40 lines) ===\n{tail}")
    })?;
    let shutdown_body = String::from_utf8_lossy(&shutdown_body_bytes);
    if !shutdown_hdr.starts_with("HTTP/1.1 200 OK")
        || !shutdown_body.contains("\"status\":\"shutting_down\"")
    {
        let tail = format_log_tail(&serial_log, 40);
        return Err(format!(
            "unexpected POST /shutdown response: hdr={shutdown_hdr:?} body={shutdown_body:?}\n=== VMM/Serial Log Tail (last 40 lines) ===\n{tail}"
        ));
    }

    Ok((vm_exit_code, used_fallback_kill, serial_log, shutdown_ms))
}

fn shutdown_idle_vm(vm: RunningEphemeralVm) -> Result<(Option<i32>, bool), String> {
    let (vm_exit_code, used_fallback_kill, serial_log, _shutdown_ms) = shutdown_running_vm(vm)?;
    if used_fallback_kill || vm_exit_code != Some(0) {
        let tail = format_log_tail(&serial_log, 40);
        eprintln!(
            "[ember] WARNING: idle VM exited abnormally (fallback_kill={used_fallback_kill}, exit={vm_exit_code:?})\n=== VMM/Serial Log Tail (last 40 lines) ===\n{tail}"
        );
    }
    Ok((vm_exit_code, used_fallback_kill))
}

fn execute_and_shutdown_vm(
    vm: RunningEphemeralVm,
    boot_ms: f64,
    method: &str,
    route: &str,
    req_body: &[u8],
) -> Result<EphemeralInvokeResult, String> {
    let req_phase_start = Instant::now();
    let exec_start = Instant::now();
    let exec_resp = http_raw_request_addr(
        &vm.host,
        vm.port,
        method,
        route,
        req_body,
        None,
        Duration::from_secs(10),
    );
    let exec_ms = exec_start.elapsed().as_secs_f64() * 1000.0;

    // Always tear down the microVM cleanly, even if the guest invocation returned 404/500 or erred.
    let (vm_exit_code, used_fallback_kill, serial_log, shutdown_ms) = shutdown_running_vm(vm)?;

    let (hdr, body) = exec_resp?;
    let status_code = parse_http_status_code(&hdr);
    let content_type = parse_header_value(&hdr, "content-type")
        .unwrap_or("application/json")
        .to_string();
    let total_ms = boot_ms + req_phase_start.elapsed().as_secs_f64() * 1000.0;

    Ok(EphemeralInvokeResult {
        route: route.to_string(),
        status_code,
        content_type,
        body,
        boot_ms,
        exec_ms,
        shutdown_ms,
        total_ms,
        vm_exit_code,
        used_fallback_kill,
        serial_log,
    })
}

fn invoke_ephemeral_vm(
    kernel_elf: &Path,
    initfs_img: &Path,
    cfg: &EphemeralVmmConfig,
    fc_bin: Option<&Path>,
    method: &str,
    route: &str,
    req_body: &[u8],
    verbose: bool,
) -> Result<EphemeralInvokeResult, String> {
    let (vm, boot_ms) = boot_ephemeral_vm(kernel_elf, initfs_img, cfg, fc_bin, verbose)?;
    execute_and_shutdown_vm(vm, boot_ms, method, route, req_body)
}

fn build_invoke_route(fn_name: Option<&str>, list: bool, query: Option<&str>) -> String {
    if list {
        if fn_name.is_some() {
            panic!("--list cannot be combined with a function name");
        }
        return "/fn".to_string();
    }
    let name = fn_name.unwrap_or_else(|| {
        panic!("invoke requires <fn_name> or --list (run with --help for usage)")
    });
    let base = format!("/fn/{name}");
    match query {
        Some(q) if !q.is_empty() => format!("{base}?{}", q.trim_start_matches('?')),
        _ => base,
    }
}

fn run_invoke(
    root: &Path,
    assets_dir: &Path,
    fn_name: Option<String>,
    list: bool,
    data: Option<String>,
    query: Option<String>,
    no_build: bool,
    verbose: bool,
    cfg: &EphemeralVmmConfig,
) {
    if list && data.is_some() {
        eprintln!("[ember-invoke] --data cannot be combined with --list");
        std::process::exit(1);
    }
    let fc_bin = preflight_or_exit(cfg);
    let route = build_invoke_route(fn_name.as_deref(), list, query.as_deref());
    let (kernel_elf, initfs_img) =
        ensure_ephemeral_artifacts(root, assets_dir, no_build, true);

    let method = if data.is_some() { "POST" } else { "GET" };
    match invoke_ephemeral_vm(
        &kernel_elf,
        &initfs_img,
        cfg,
        fc_bin.as_deref(),
        method,
        &route,
        data.as_deref().map(str::as_bytes).unwrap_or(&[]),
        verbose,
    ) {
        Ok(res) => {
            let body_text = String::from_utf8_lossy(&res.body);
            if body_text.ends_with('\n') {
                print!("{body_text}");
            } else {
                println!("{body_text}");
            }

            let vm_exit = res
                .vm_exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            eprintln!(
                "[ember-invoke] vmm={} target={} status={} boot={:.1}ms exec={:.1}ms shutdown={:.1}ms total={:.1}ms vm_exit={vm_exit}",
                cfg.vmm.as_str(),
                res.route,
                res.status_code,
                res.boot_ms,
                res.exec_ms,
                res.shutdown_ms,
                res.total_ms,
            );
            if res.used_fallback_kill {
                eprintln!(
                    "[ember-invoke] WARNING: fallback child.kill() required (VM did not self-exit within 3000 ms)"
                );
            }
            if verbose {
                eprintln!(
                    "=== {} Serial Output ({} lines) ===",
                    cfg.vmm.display_name(),
                    res.serial_log.lines().count()
                );
                for line in res.serial_log.lines() {
                    eprintln!("{line}");
                }
            } else if res.used_fallback_kill || res.vm_exit_code != Some(0) {
                eprintln!(
                    "=== {} VMM/Serial Log Tail (last 40 lines) ===\n{}",
                    cfg.vmm.display_name(),
                    format_log_tail(&res.serial_log, 40)
                );
            }
            if !(200..300).contains(&res.status_code)
                || res.used_fallback_kill
                || res.vm_exit_code != Some(0)
            {
                std::process::exit(1);
            }
        }
        Err(err) => {
            eprintln!("[ember-invoke] error for {route}: {err}");
            std::process::exit(1);
        }
    }
}

fn run_invoke_test(root: &Path, assets_dir: &Path, no_build: bool, cfg: &EphemeralVmmConfig) {
    let fc_bin = preflight_or_exit(cfg);
    let (kernel_elf, initfs_img) = ensure_ephemeral_artifacts(root, assets_dir, no_build, false);

    struct Case<'a> {
        label: &'a str,
        method: &'a str,
        route: &'a str,
        body: &'a [u8],
        expected_status: u16,
    }

    let cases = [
        Case {
            label: "GET /fn (--list)",
            method: "GET",
            route: "/fn",
            body: &[],
            expected_status: 200,
        },
        Case {
            label: "POST /fn/hash",
            method: "POST",
            route: "/fn/hash",
            body: b"hello ephemeral ember",
            expected_status: 200,
        },
        Case {
            label: "GET /fn/handler?a=19&b=23",
            method: "GET",
            route: "/fn/handler?a=19&b=23",
            body: &[],
            expected_status: 200,
        },
        Case {
            label: "GET /fn/does-not-exist",
            method: "GET",
            route: "/fn/does-not-exist",
            body: &[],
            expected_status: 404,
        },
    ];

    let mut results = Vec::with_capacity(cases.len());
    for (idx, case) in cases.iter().enumerate() {
        let res = invoke_ephemeral_vm(
            &kernel_elf,
            &initfs_img,
            cfg,
            fc_bin.as_deref(),
            case.method,
            case.route,
            case.body,
            false,
        )
        .unwrap_or_else(|e| panic!("test-invoke case {} ({}) failed: {e}", idx + 1, case.label));

        let body_text = String::from_utf8_lossy(&res.body);
        if res.used_fallback_kill
            || res.vm_exit_code != Some(0)
            || res.status_code != case.expected_status
        {
            eprintln!(
                "=== test-invoke Case {} ('{}') VMM/Serial Log Tail (last 40 lines) ===\n{}",
                idx + 1,
                case.label,
                format_log_tail(&res.serial_log, 40)
            );
        }
        assert!(
            !res.used_fallback_kill && res.vm_exit_code == Some(0),
            "case {} ({}) required fallback kill or failed self-exit (fallback_kill={}, exit={:?})",
            idx + 1,
            case.label,
            res.used_fallback_kill,
            res.vm_exit_code
        );
        assert_eq!(
            res.status_code, case.expected_status,
            "case {} ({}) unexpected HTTP status: body={body_text:?}",
            idx + 1,
            case.label
        );

        match idx {
            0 => assert!(
                body_text.contains("\"handler\"") && body_text.contains("\"hash\""),
                "case 1 body missing handler/hash: {body_text:?}"
            ),
            1 => {
                assert!(
                    body_text.contains("\"guest\":\"hash-wasm\""),
                    "case 2 body missing guest=hash-wasm: {body_text:?}"
                );
                assert_eq!(
                    extract_json_u64(&body_text, "words"),
                    Some(3),
                    "case 2 expected words=3: {body_text:?}"
                );
                let token = extract_json_str(&body_text, "token")
                    .unwrap_or_else(|| panic!("case 2 missing token field: {body_text:?}"));
                assert!(
                    is_lower_hex_len(token, 16),
                    "case 2 expected 16-char hex token, got {token:?} in {body_text:?}"
                );
            }
            2 => assert!(
                body_text.contains("42"),
                "case 3 expected sum/result 42: {body_text:?}"
            ),
            3 => {}
            _ => unreachable!(),
        }

        results.push((case.label, res));
    }

    println!(
        "\n=== Phase 13A Ephemeral MicroVM Invoke Summary ({}) ===",
        cfg.vmm.display_name()
    );
    println!(
        "{:<28} {:<8} {:>9} {:>9} {:>11} {:>9}  {}",
        "Case", "Status", "Boot(ms)", "Exec(ms)", "Shutdn(ms)", "Total(ms)", "VM Exit"
    );
    for (label, res) in &results {
        println!(
            "{:<28} {:<8} {:>9.1} {:>9.1} {:>11.1} {:>9.1}  code={} (0 kills)",
            label,
            res.status_code,
            res.boot_ms,
            res.exec_ms,
            res.shutdown_ms,
            res.total_ms,
            res.vm_exit_code.unwrap_or(-1)
        );
    }
    println!(
        "\nPASS: Ephemeral microVM invoke lifecycle verified (4/4 runs self-exited cleanly with 0 zombie VMs)!"
    );
}

#[cfg(unix)]
mod unix_signal {
    use std::sync::atomic::{AtomicBool, Ordering};

    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_sig: i32) {
        STOP_REQUESTED.store(true, Ordering::Relaxed);
    }

    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub fn install() {
        STOP_REQUESTED.store(false, Ordering::Relaxed);
        unsafe {
            signal(SIGINT, on_signal);
            signal(SIGTERM, on_signal);
        }
    }

    pub fn stop_requested() -> bool {
        STOP_REQUESTED.load(Ordering::Relaxed)
    }

    pub fn send_sigterm(pid: u32) -> bool {
        unsafe { kill(pid as i32, SIGTERM) == 0 }
    }
}

#[cfg(not(unix))]
mod unix_signal {
    pub fn install() {}
    pub fn stop_requested() -> bool {
        false
    }
    pub fn send_sigterm(_pid: u32) -> bool {
        false
    }
}

#[derive(Clone, Debug)]
struct GatewayConfig {
    vmm: EphemeralVmmConfig,
    warm_pool: usize,
    auth_token: Option<String>,
    max_concurrency: usize,
}

impl GatewayConfig {
    fn from_options(
        vmm: EphemeralVmmConfig,
        requested_warm_pool: usize,
        auth_token: Option<String>,
        requested_concurrency: Option<usize>,
    ) -> Self {
        let cap = match vmm.vmm {
            VmmBackend::Firecracker => MAX_FC_WARM_POOL,
            VmmBackend::Qemu => MAX_QEMU_WARM_POOL,
        };
        let warm_pool = requested_warm_pool.min(cap);
        let default_concurrency = match vmm.vmm {
            VmmBackend::Firecracker => DEFAULT_FC_MAX_CONCURRENCY,
            VmmBackend::Qemu => DEFAULT_QEMU_MAX_CONCURRENCY,
        };
        let max_concurrency = requested_concurrency.unwrap_or(default_concurrency).max(1);
        Self {
            vmm,
            warm_pool,
            auth_token: auth_token.filter(|s| !s.is_empty()),
            max_concurrency,
        }
    }
}

struct GatewayMetrics {
    requests_total: AtomicU64,
    vm_boots_total: AtomicU64,
    vm_clean_exits_total: AtomicU64,
    vm_fallback_kills_total: AtomicU64,
    total_boot_us: AtomicU64,
    total_exec_total_us: AtomicU64,
    dynamic_runs: AtomicU64,
    warm_pool_target: AtomicUsize,
    warm_pool_ready: AtomicUsize,
    warm_pool_hits: AtomicU64,
    warm_pool_misses: AtomicU64,
    auth_rejections: AtomicU64,
    concurrency_rejections: AtomicU64,
    in_flight: AtomicUsize,
}

impl GatewayMetrics {
    fn new(warm_pool_target: usize) -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            vm_boots_total: AtomicU64::new(0),
            vm_clean_exits_total: AtomicU64::new(0),
            vm_fallback_kills_total: AtomicU64::new(0),
            total_boot_us: AtomicU64::new(0),
            total_exec_total_us: AtomicU64::new(0),
            dynamic_runs: AtomicU64::new(0),
            warm_pool_target: AtomicUsize::new(warm_pool_target),
            warm_pool_ready: AtomicUsize::new(0),
            warm_pool_hits: AtomicU64::new(0),
            warm_pool_misses: AtomicU64::new(0),
            auth_rejections: AtomicU64::new(0),
            concurrency_rejections: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
        }
    }

    fn record_vm_run(&self, boot_ms: f64, total_ms: f64, clean_exit: bool, fallback_kill: bool) {
        self.vm_boots_total.fetch_add(1, Ordering::Relaxed);
        if clean_exit {
            self.vm_clean_exits_total.fetch_add(1, Ordering::Relaxed);
        }
        if fallback_kill {
            self.vm_fallback_kills_total.fetch_add(1, Ordering::Relaxed);
        }
        self.total_boot_us
            .fetch_add((boot_ms * 1000.0).round() as u64, Ordering::Relaxed);
        self.total_exec_total_us
            .fetch_add((total_ms * 1000.0).round() as u64, Ordering::Relaxed);
    }

    fn to_json(&self) -> String {
        let requests_total = self.requests_total.load(Ordering::Relaxed);
        let vm_boots_total = self.vm_boots_total.load(Ordering::Relaxed);
        let vm_clean_exits_total = self.vm_clean_exits_total.load(Ordering::Relaxed);
        let vm_fallback_kills_total = self.vm_fallback_kills_total.load(Ordering::Relaxed);
        let total_boot_us = self.total_boot_us.load(Ordering::Relaxed);
        let total_exec_total_us = self.total_exec_total_us.load(Ordering::Relaxed);
        let dynamic_runs = self.dynamic_runs.load(Ordering::Relaxed);
        let warm_pool_target = self.warm_pool_target.load(Ordering::Relaxed);
        let warm_pool_ready = self.warm_pool_ready.load(Ordering::Relaxed);
        let warm_pool_hits = self.warm_pool_hits.load(Ordering::Relaxed);
        let warm_pool_misses = self.warm_pool_misses.load(Ordering::Relaxed);
        let auth_rejections = self.auth_rejections.load(Ordering::Relaxed);
        let concurrency_rejections = self.concurrency_rejections.load(Ordering::Relaxed);

        let (avg_boot_ms, avg_total_ms) = if vm_boots_total > 0 {
            (
                total_boot_us as f64 / 1000.0 / vm_boots_total as f64,
                total_exec_total_us as f64 / 1000.0 / vm_boots_total as f64,
            )
        } else {
            (0.0, 0.0)
        };

        format!(
            "{{\"requests_total\":{requests_total},\"vm_boots_total\":{vm_boots_total},\"vm_clean_exits_total\":{vm_clean_exits_total},\"vm_fallback_kills_total\":{vm_fallback_kills_total},\"avg_boot_ms\":{avg_boot_ms:.2},\"avg_total_ms\":{avg_total_ms:.2},\"dynamic_runs\":{dynamic_runs},\"warm_pool_target\":{warm_pool_target},\"warm_pool_ready\":{warm_pool_ready},\"warm_pool_hits\":{warm_pool_hits},\"warm_pool_misses\":{warm_pool_misses},\"auth_rejections\":{auth_rejections},\"concurrency_rejections\":{concurrency_rejections}}}\n"
        )
    }
}

struct InFlightGuard<'a>(&'a AtomicUsize);

impl<'a> InFlightGuard<'a> {
    fn try_acquire(counter: &'a AtomicUsize, limit: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= limit {
                return None;
            }
            match counter.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(counter)),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct WarmPoolState {
    queue: VecDeque<RunningEphemeralVm>,
    stopping: bool,
    fc_busy: bool,
}

struct FcBusyGuard<'a> {
    pool: &'a WarmPool,
    active: bool,
}

impl<'a> FcBusyGuard<'a> {
    fn new(pool: &'a WarmPool, active: bool) -> Self {
        Self { pool, active }
    }
}

impl Drop for FcBusyGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut st = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            st.fc_busy = false;
            self.pool.cv.notify_all();
        }
    }
}

struct WarmPool {
    kernel_elf: PathBuf,
    initfs_img: PathBuf,
    cfg: EphemeralVmmConfig,
    fc_bin: Option<PathBuf>,
    target: usize,
    verbose: bool,
    metrics: Arc<GatewayMetrics>,
    state: Mutex<WarmPoolState>,
    cv: Condvar,
    replenisher: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl WarmPool {
    fn new(
        kernel_elf: PathBuf,
        initfs_img: PathBuf,
        cfg: EphemeralVmmConfig,
        fc_bin: Option<PathBuf>,
        target: usize,
        verbose: bool,
        metrics: Arc<GatewayMetrics>,
    ) -> Arc<Self> {
        let pool = Arc::new(Self {
            kernel_elf,
            initfs_img,
            cfg,
            fc_bin,
            target,
            verbose,
            metrics,
            state: Mutex::new(WarmPoolState {
                queue: VecDeque::with_capacity(target),
                stopping: false,
                fc_busy: false,
            }),
            cv: Condvar::new(),
            replenisher: Mutex::new(None),
        });

        if target > 0 {
            let pool_bg = Arc::clone(&pool);
            let handle = std::thread::spawn(move || pool_bg.replenisher_loop());
            *pool.replenisher.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        }

        pool
    }

    fn replenisher_loop(&self) {
        let is_fc = self.cfg.vmm == VmmBackend::Firecracker;
        loop {
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                while !st.stopping
                    && (st.queue.len() >= self.target || (is_fc && st.fc_busy))
                {
                    st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.stopping {
                    break;
                }
                if is_fc {
                    st.fc_busy = true;
                }
            }

            let fc_guard = FcBusyGuard::new(self, is_fc);
            let booted = boot_ephemeral_vm(
                &self.kernel_elf,
                &self.initfs_img,
                &self.cfg,
                self.fc_bin.as_deref(),
                self.verbose,
            );

            match booted {
                Ok((vm, _boot_ms)) => {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.stopping && st.queue.len() < self.target {
                        st.queue.push_back(vm);
                        self.metrics
                            .warm_pool_ready
                            .store(st.queue.len(), Ordering::Relaxed);
                        drop(st);
                        drop(fc_guard);
                    } else {
                        drop(st);
                        let _ = shutdown_idle_vm(vm);
                        drop(fc_guard);
                    }
                }
                Err(err) => {
                    eprintln!("[ember-gateway] warm pool replenish error: {err}");
                    drop(fc_guard);
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    fn run_prebundled_vm(
        &self,
        method: &str,
        route: &str,
        req_body: &[u8],
    ) -> Result<(EphemeralInvokeResult, bool), String> {
        let is_fc = self.cfg.vmm == VmmBackend::Firecracker;
        let popped = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if is_fc {
                while !st.stopping && st.fc_busy {
                    st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.stopping {
                    return Err("gateway shutting down".to_string());
                }
                st.fc_busy = true;
            }
            let vm = st.queue.pop_front();
            self.metrics
                .warm_pool_ready
                .store(st.queue.len(), Ordering::Relaxed);
            vm
        };

        let _fc_guard = FcBusyGuard::new(self, is_fc);

        let (result, is_warm_hit) = if let Some(vm) = popped {
            self.metrics.warm_pool_hits.fetch_add(1, Ordering::Relaxed);
            let res = execute_and_shutdown_vm(vm, 0.0, method, route, req_body)?;
            (res, true)
        } else {
            if self.target > 0 {
                self.metrics.warm_pool_misses.fetch_add(1, Ordering::Relaxed);
            }
            let (vm, boot_ms) = boot_ephemeral_vm(
                &self.kernel_elf,
                &self.initfs_img,
                &self.cfg,
                self.fc_bin.as_deref(),
                self.verbose,
            )?;
            let res = execute_and_shutdown_vm(vm, boot_ms, method, route, req_body)?;
            (res, false)
        };

        drop(_fc_guard);
        if self.target > 0 {
            self.cv.notify_all();
        }
        Ok((result, is_warm_hit))
    }

    fn run_dynamic_vm(
        &self,
        custom_initfs_img: &Path,
        method: &str,
        route: &str,
        req_body: &[u8],
    ) -> Result<EphemeralInvokeResult, String> {
        let is_fc = self.cfg.vmm == VmmBackend::Firecracker;
        let evicted = if is_fc {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while !st.stopping && st.fc_busy {
                st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.stopping {
                return Err("gateway shutting down".to_string());
            }
            st.fc_busy = true;
            let drained: Vec<RunningEphemeralVm> = st.queue.drain(..).collect();
            self.metrics.warm_pool_ready.store(0, Ordering::Relaxed);
            drained
        } else {
            Vec::new()
        };

        let _fc_guard = FcBusyGuard::new(self, is_fc);
        for idle_vm in evicted {
            if let Ok((_code, used_kill)) = shutdown_idle_vm(idle_vm) {
                if used_kill {
                    self.metrics
                        .vm_fallback_kills_total
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let (vm, boot_ms) = boot_ephemeral_vm(
            &self.kernel_elf,
            custom_initfs_img,
            &self.cfg,
            self.fc_bin.as_deref(),
            self.verbose,
        )?;
        let res = execute_and_shutdown_vm(vm, boot_ms, method, route, req_body)?;

        drop(_fc_guard);
        if self.target > 0 {
            self.cv.notify_all();
        }
        Ok(res)
    }

    fn begin_stop(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stopping = true;
        self.cv.notify_all();
    }

    fn stop_and_drain(&self) {
        self.begin_stop();
        let handle = self
            .replenisher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        let leftover: Vec<RunningEphemeralVm> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.metrics.warm_pool_ready.store(0, Ordering::Relaxed);
            st.queue.drain(..).collect()
        };
        for vm in leftover {
            if let Ok((_code, used_kill)) = shutdown_idle_vm(vm) {
                if used_kill {
                    self.metrics
                        .vm_fallback_kills_total
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

impl Drop for WarmPool {
    fn drop(&mut self) {
        self.stop_and_drain();
    }
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    path: String,
    query: String,
    authorization: Option<String>,
    ember_input: Option<String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest, (u16, String)> {
    stream
        .set_nonblocking(false)
        .map_err(|e| (500, format!("socket mode error: {e}")))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| (500, format!("socket timeout error: {e}")))?;

    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 16 * 1024 {
            return Err((400, "HTTP headers exceed 16 KiB limit".to_string()));
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| (400, format!("failed reading HTTP request: {e}")))?;
        if n == 0 {
            return Err((400, "empty HTTP request".to_string()));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let headers_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let request_line = headers_str
        .lines()
        .next()
        .ok_or_else(|| (400, "missing HTTP request line".to_string()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP method".to_string()))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP request target".to_string()))?
        .to_string();
    let _version = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP version".to_string()))?;

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };

    let content_len = parse_content_length(&headers_str).unwrap_or(0);
    if path == "/run" && method == "POST" {
        if content_len > MAX_DYNAMIC_WASM_BYTES {
            return Err((
                413,
                format!(
                    "{{\"error\":\"wasm_payload_too_large\",\"max_bytes\":{MAX_DYNAMIC_WASM_BYTES}}}\n"
                ),
            ));
        }
    } else if content_len > 1024 * 1024 {
        return Err((400, "request body too large".to_string()));
    }

    let needed = header_end + content_len;
    while buf.len() < needed {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| (400, format!("failed reading HTTP body: {e}")))?;
        if n == 0 {
            return Err((400, "truncated HTTP body".to_string()));
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let authorization = parse_header_value(&headers_str, "authorization").map(str::to_string);
    let ember_input = parse_header_value(&headers_str, "x-ember-input").map(str::to_string);
    let body = buf[header_end..needed].to_vec();

    Ok(ParsedHttpRequest {
        method,
        target,
        path,
        query,
        authorization,
        ember_input,
        body,
    })
}

fn http_reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ if (200..300).contains(&status) => "OK",
        _ => "Error",
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
) {
    let reason = http_reason_phrase(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, val) in extra_headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(val);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ab = *a.get(i).unwrap_or(&0);
        let bb = *b.get(i).unwrap_or(&0);
        diff |= usize::from(ab ^ bb);
    }
    diff == 0
}

fn extract_bearer_token(header_val: &str) -> Option<&str> {
    let trimmed = header_val.trim();
    let (scheme, rest) = trimmed.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let token = rest.trim();
        if !token.is_empty() {
            return Some(token);
        }
    }
    None
}

fn is_authorized(auth_header: Option<&str>, expected_token: Option<&str>) -> bool {
    match expected_token {
        None => true,
        Some(expected) => auth_header
            .and_then(extract_bearer_token)
            .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes())),
    }
}

fn build_dynamic_user_dispatch<'a>(
    ember_input: Option<&'a str>,
    query: &str,
) -> (&'static str, String, &'a [u8]) {
    let q_suffix = if query.is_empty() {
        String::new()
    } else {
        format!("?{}", query.trim_start_matches('?'))
    };
    match ember_input {
        Some(input) => ("POST", format!("/fn/user{q_suffix}"), input.as_bytes()),
        None if !query.is_empty() => ("GET", format!("/fn/user{q_suffix}"), &[]),
        None => ("POST", "/fn/user".to_string(), &[]),
    }
}

fn classify_workload_route(method: &str, path: &str) -> Result<(), u16> {
    if path == "/run" {
        return if method == "POST" { Ok(()) } else { Err(405) };
    }

    let is_get_only = matches!(path, "/fn" | "/wasm/trap" | "/random" | "/health")
        || path.strip_prefix("/static/").is_some_and(|rest| !rest.is_empty());
    if is_get_only {
        return if method == "GET" { Ok(()) } else { Err(405) };
    }

    let is_get_or_post = path == "/wasm"
        || path
            .strip_prefix("/fn/")
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'));
    if is_get_or_post {
        return if matches!(method, "GET" | "POST") {
            Ok(())
        } else {
            Err(405)
        };
    }

    Err(404)
}

fn handle_gateway_connection(
    mut stream: TcpStream,
    gateway_cfg: &GatewayConfig,
    warm_pool: &WarmPool,
    verbose: bool,
    metrics: &GatewayMetrics,
) {
    let req = match read_http_request(&mut stream) {
        Ok(req) => req,
        Err((413, raw_json)) => {
            write_http_response(&mut stream, 413, "application/json", &[], raw_json.as_bytes());
            return;
        }
        Err((status, msg)) => {
            let body = format!("{{\"error\":\"bad_request\",\"reason\":\"{msg}\"}}\n");
            write_http_response(&mut stream, status, "application/json", &[], body.as_bytes());
            return;
        }
    };

    metrics.requests_total.fetch_add(1, Ordering::Relaxed);

    match req.path.as_str() {
        "/gateway/health" => {
            if req.method != "GET" {
                let body = format!(
                    "{{\"error\":\"method_not_allowed\",\"method\":\"{}\",\"path\":\"{}\"}}\n",
                    req.method, req.path
                );
                write_http_response(&mut stream, 405, "application/json", &[], body.as_bytes());
                return;
            }
            let body = format!(
                "{{\"status\":\"ok\",\"mode\":\"ephemeral-gateway\",\"vmm\":\"{}\",\"vm_isolation\":\"per-request\"}}\n",
                gateway_cfg.vmm.vmm.as_str()
            );
            write_http_response(&mut stream, 200, "application/json", &[], body.as_bytes());
            return;
        }
        "/gateway/metrics" => {
            if req.method != "GET" {
                let body = format!(
                    "{{\"error\":\"method_not_allowed\",\"method\":\"{}\",\"path\":\"{}\"}}\n",
                    req.method, req.path
                );
                write_http_response(&mut stream, 405, "application/json", &[], body.as_bytes());
                return;
            }
            let json = metrics.to_json();
            write_http_response(&mut stream, 200, "application/json", &[], json.as_bytes());
            return;
        }
        "/shutdown" => {
            if req.method != "POST" {
                let body = format!(
                    "{{\"error\":\"method_not_allowed\",\"method\":\"{}\",\"path\":\"{}\"}}\n",
                    req.method, req.path
                );
                write_http_response(&mut stream, 405, "application/json", &[], body.as_bytes());
                return;
            }
            let body = b"{\"error\":\"forbidden\",\"reason\":\"shutdown is managed by ember gateway\"}\n";
            write_http_response(&mut stream, 403, "application/json", &[], body);
            return;
        }
        _ => {}
    }

    if !is_authorized(req.authorization.as_deref(), gateway_cfg.auth_token.as_deref()) {
        metrics.auth_rejections.fetch_add(1, Ordering::Relaxed);
        write_http_response(
            &mut stream,
            401,
            "application/json",
            &[],
            b"{\"error\":\"unauthorized\"}\n",
        );
        return;
    }

    if let Err(err_status) = classify_workload_route(&req.method, &req.path) {
        let body = if err_status == 405 {
            format!(
                "{{\"error\":\"method_not_allowed\",\"method\":\"{}\",\"path\":\"{}\"}}\n",
                req.method, req.path
            )
        } else {
            format!("{{\"error\":\"not_found\",\"path\":\"{}\"}}\n", req.path)
        };
        write_http_response(
            &mut stream,
            err_status,
            "application/json",
            &[],
            body.as_bytes(),
        );
        return;
    }

    if req.path == "/run" {
        if let Err(val_err) = validate_dynamic_wasm_upload(&req.body) {
            write_http_response(
                &mut stream,
                val_err.status,
                "application/json",
                &[],
                val_err.body_json.as_bytes(),
            );
            return;
        }
    }

    let Some(_inflight_guard) =
        InFlightGuard::try_acquire(&metrics.in_flight, gateway_cfg.max_concurrency)
    else {
        metrics
            .concurrency_rejections
            .fetch_add(1, Ordering::Relaxed);
        write_http_response(
            &mut stream,
            429,
            "application/json",
            &[],
            b"{\"error\":\"concurrency_limit_exceeded\"}\n",
        );
        return;
    };

    let is_dynamic = req.path == "/run";
    let vm_outcome: Result<(EphemeralInvokeResult, bool), String> = if is_dynamic {
        static INITFS_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = INITFS_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let temp_initfs = std::env::temp_dir().join(format!("ember-initfs-{pid}-{seq}.img"));
        match pack_single_wasm_initfs(&req.body, &temp_initfs) {
            Ok(()) => {
                let _initfs_guard = TempFileGuard(temp_initfs);
                let (guest_method, guest_route, guest_body) =
                    build_dynamic_user_dispatch(req.ember_input.as_deref(), &req.query);
                metrics.dynamic_runs.fetch_add(1, Ordering::Relaxed);
                warm_pool
                    .run_dynamic_vm(&_initfs_guard.0, guest_method, &guest_route, guest_body)
                    .map(|res| (res, false))
            }
            Err(err) => Err(err),
        }
    } else {
        warm_pool.run_prebundled_vm(&req.method, &req.target, &req.body)
    };

    match vm_outcome {
        Ok((res, is_warm_hit)) => {
            let clean_exit = res.vm_exit_code == Some(0) && !res.used_fallback_kill;
            metrics.record_vm_run(res.boot_ms, res.total_ms, clean_exit, res.used_fallback_kill);

            let vm_exit = res
                .vm_exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            if verbose || is_dynamic || is_warm_hit {
                eprintln!(
                    "[ember-gateway] vmm={} {} {} -> {} (dynamic={} warm_hit={} boot={:.1}ms exec={:.1}ms shutdown={:.1}ms total={:.1}ms vm_exit={vm_exit})",
                    gateway_cfg.vmm.vmm.as_str(),
                    req.method,
                    req.target,
                    res.status_code,
                    is_dynamic,
                    is_warm_hit,
                    res.boot_ms,
                    res.exec_ms,
                    res.shutdown_ms,
                    res.total_ms
                );
            } else {
                eprintln!(
                    "[ember-gateway] vmm={} {} {} -> {} (boot={:.1}ms exec={:.1}ms shutdown={:.1}ms total={:.1}ms vm_exit={vm_exit})",
                    gateway_cfg.vmm.vmm.as_str(),
                    req.method,
                    req.target,
                    res.status_code,
                    res.boot_ms,
                    res.exec_ms,
                    res.shutdown_ms,
                    res.total_ms
                );
            }
            if res.used_fallback_kill {
                eprintln!(
                    "[ember-gateway] WARNING: fallback child.kill() required for {} {}",
                    req.method, req.target
                );
            }
            if res.used_fallback_kill || res.vm_exit_code != Some(0) {
                eprintln!(
                    "=== {} Gateway VMM/Serial Log Tail (last 40 lines, {} {}) ===\n{}",
                    gateway_cfg.vmm.vmm.display_name(),
                    req.method,
                    req.target,
                    format_log_tail(&res.serial_log, 40)
                );
            }

            let mut headers = vec![
                ("X-Ember-Isolated", "true".to_string()),
                ("X-Ember-Vmm", gateway_cfg.vmm.vmm.as_str().to_string()),
                ("X-Ember-Boot-Ms", format!("{:.2}", res.boot_ms)),
                ("X-Ember-Exec-Ms", format!("{:.2}", res.exec_ms)),
                ("X-Ember-Shutdown-Ms", format!("{:.2}", res.shutdown_ms)),
                ("X-Ember-Total-Ms", format!("{:.2}", res.total_ms)),
                ("X-Ember-Vm-Exit", vm_exit),
            ];
            if is_dynamic {
                headers.push(("X-Ember-Dynamic", "true".to_string()));
            } else {
                headers.push((
                    "X-Ember-Warm-Hit",
                    if is_warm_hit { "true" } else { "false" }.to_string(),
                ));
            }
            write_http_response(&mut stream, res.status_code, &res.content_type, &headers, &res.body);
        }
        Err(err) => {
            metrics.record_vm_run(0.0, 0.0, false, true);
            eprintln!(
                "[ember-gateway] vmm={} {} {} -> 502 error: {err}",
                gateway_cfg.vmm.vmm.as_str(),
                req.method,
                req.target
            );
            let body = format!("{{\"error\":\"vm_gateway_error\",\"detail\":\"{err}\"}}\n");
            write_http_response(&mut stream, 502, "application/json", &[], body.as_bytes());
        }
    }
}

fn serve_gateway_loop(
    listener: TcpListener,
    kernel_elf: PathBuf,
    initfs_img: PathBuf,
    gateway_cfg: GatewayConfig,
    fc_bin: Option<PathBuf>,
    verbose: bool,
    metrics: Arc<GatewayMetrics>,
    stop_flag: Option<Arc<AtomicBool>>,
    watch_unix_signals: bool,
) {
    if stop_flag.is_some() || watch_unix_signals {
        listener
            .set_nonblocking(true)
            .expect("failed to set non-blocking gateway listener");
    }

    let warm_pool = WarmPool::new(
        kernel_elf,
        initfs_img,
        gateway_cfg.vmm.clone(),
        fc_bin,
        gateway_cfg.warm_pool,
        verbose,
        Arc::clone(&metrics),
    );
    let gw_cfg = Arc::new(gateway_cfg);

    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    loop {
        let should_stop = stop_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
            || (watch_unix_signals && unix_signal::stop_requested());
        if should_stop {
            break;
        }

        match listener.accept() {
            Ok((stream, _addr)) => {
                workers.retain(|h| !h.is_finished());
                let cfg_ref = Arc::clone(&gw_cfg);
                let pool_ref = Arc::clone(&warm_pool);
                let metrics_ref = Arc::clone(&metrics);
                workers.push(std::thread::spawn(move || {
                    handle_gateway_connection(stream, &cfg_ref, &pool_ref, verbose, &metrics_ref);
                }));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                eprintln!("[ember-gateway] accept error: {err}");
                break;
            }
        }
    }

    warm_pool.begin_stop();
    for worker in workers {
        let _ = worker.join();
    }
    warm_pool.stop_and_drain();
}

fn run_serve_ephemeral(
    root: &Path,
    assets_dir: &Path,
    port: u16,
    no_build: bool,
    verbose: bool,
    cfg: &EphemeralVmmConfig,
    requested_warm_pool: usize,
    auth_token: Option<String>,
    requested_concurrency: Option<usize>,
) {
    let fc_bin = preflight_or_exit(cfg);
    let gateway_cfg = GatewayConfig::from_options(
        cfg.clone(),
        requested_warm_pool,
        auth_token,
        requested_concurrency,
    );
    if gateway_cfg.warm_pool < requested_warm_pool {
        eprintln!(
            "[ember-gateway] {} warm pool capped at {} (requested {})",
            cfg.vmm.as_str(),
            gateway_cfg.warm_pool,
            requested_warm_pool
        );
    }

    let (kernel_elf, initfs_img) =
        ensure_ephemeral_artifacts(root, assets_dir, no_build, false);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("failed to bind gateway on 127.0.0.1:{port}: {e}"));

    unix_signal::install();

    let auth_mode = if gateway_cfg.auth_token.is_some() {
        "bearer"
    } else {
        "none"
    };
    println!(
        "\n[ember-gateway] Listening on http://127.0.0.1:{port} (vmm={}, warm_pool={}, auth={}, max_concurrency={}, Ctrl+C to stop)\n\
         Try:\n\
           curl -s http://127.0.0.1:{port}/gateway/health\n\
           curl -s http://127.0.0.1:{port}/gateway/metrics\n\
           curl -s http://127.0.0.1:{port}/fn\n\
           curl -i -X POST -d \"hello gateway sandbox\" http://127.0.0.1:{port}/fn/hash\n\
           curl -i -X POST -H 'X-Ember-Input: dynamic hello' --data-binary @assets/hash.wasm http://127.0.0.1:{port}/run",
        cfg.vmm.as_str(),
        gateway_cfg.warm_pool,
        auth_mode,
        gateway_cfg.max_concurrency
    );

    let metrics = Arc::new(GatewayMetrics::new(gateway_cfg.warm_pool));
    serve_gateway_loop(
        listener,
        kernel_elf,
        initfs_img,
        gateway_cfg,
        fc_bin,
        verbose,
        metrics,
        None,
        true,
    );
}

fn run_gateway_test(root: &Path, assets_dir: &Path, no_build: bool, cfg: &EphemeralVmmConfig) {
    let fc_bin = preflight_or_exit(cfg);
    let (kernel_elf, initfs_img) = ensure_ephemeral_artifacts(root, assets_dir, no_build, false);
    let listener =
        TcpListener::bind("127.0.0.1:0").expect("failed to bind ephemeral gateway test port");
    let gw_port = listener
        .local_addr()
        .expect("failed to query gateway test port")
        .port();

    let gateway_cfg = GatewayConfig::from_options(cfg.clone(), 0, None, None);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let metrics = Arc::new(GatewayMetrics::new(0));
    let server_handle = {
        let elf = kernel_elf.clone();
        let img = initfs_img.clone();
        let fc_clone = fc_bin.clone();
        let stop = Arc::clone(&stop_flag);
        let m = Arc::clone(&metrics);
        std::thread::spawn(move || {
            serve_gateway_loop(
                listener,
                elf,
                img,
                gateway_cfg,
                fc_clone,
                false,
                m,
                Some(stop),
                false,
            );
        })
    };

    struct GwCase<'a> {
        label: &'a str,
        method: &'a str,
        path: &'a str,
        body: &'a [u8],
        expected_status: u16,
        isolated: bool,
    }

    let cases = [
        GwCase {
            label: "GET /gateway/health",
            method: "GET",
            path: "/gateway/health",
            body: &[],
            expected_status: 200,
            isolated: false,
        },
        GwCase {
            label: "GET /fn",
            method: "GET",
            path: "/fn",
            body: &[],
            expected_status: 200,
            isolated: true,
        },
        GwCase {
            label: "POST /fn/hash",
            method: "POST",
            path: "/fn/hash",
            body: b"hello gateway sandbox",
            expected_status: 200,
            isolated: true,
        },
        GwCase {
            label: "GET /fn/does-not-exist",
            method: "GET",
            path: "/fn/does-not-exist",
            body: &[],
            expected_status: 404,
            isolated: true,
        },
        GwCase {
            label: "POST /shutdown",
            method: "POST",
            path: "/shutdown",
            body: &[],
            expected_status: 403,
            isolated: false,
        },
        GwCase {
            label: "GET /gateway/metrics",
            method: "GET",
            path: "/gateway/metrics",
            body: &[],
            expected_status: 200,
            isolated: false,
        },
    ];

    struct GwRecord<'a> {
        label: &'a str,
        status: u16,
        isolated_hdr: String,
        boot_ms: String,
        total_ms: String,
        vm_exit: String,
    }

    let mut records = Vec::with_capacity(cases.len());
    for (idx, case) in cases.iter().enumerate() {
        let (hdr, body_bytes) = http_raw_request(gw_port, case.method, case.path, case.body)
            .unwrap_or_else(|e| panic!("test-gateway case {} ({}) failed: {e}", idx + 1, case.label));
        let status = parse_http_status_code(&hdr);
        let body = String::from_utf8_lossy(&body_bytes);

        assert_eq!(
            status, case.expected_status,
            "case {} ({}) unexpected status: hdr={hdr:?} body={body:?}",
            idx + 1,
            case.label
        );

        let isolated_hdr = parse_header_value(&hdr, "x-ember-isolated")
            .unwrap_or("-")
            .to_string();
        let vmm_hdr = parse_header_value(&hdr, "x-ember-vmm")
            .unwrap_or("-")
            .to_string();
        let boot_ms = parse_header_value(&hdr, "x-ember-boot-ms")
            .unwrap_or("-")
            .to_string();
        let total_ms = parse_header_value(&hdr, "x-ember-total-ms")
            .unwrap_or("-")
            .to_string();
        let vm_exit = parse_header_value(&hdr, "x-ember-vm-exit")
            .unwrap_or("-")
            .to_string();

        if case.isolated {
            assert_eq!(
                isolated_hdr, "true",
                "case {} ({}) expected X-Ember-Isolated: true, got {isolated_hdr:?}",
                idx + 1,
                case.label
            );
            assert_eq!(
                vmm_hdr,
                cfg.vmm.as_str(),
                "case {} ({}) expected X-Ember-Vmm: {}, got {vmm_hdr:?}",
                idx + 1,
                case.label,
                cfg.vmm.as_str()
            );
            assert_eq!(
                vm_exit, "0",
                "case {} ({}) expected X-Ember-Vm-Exit: 0, got {vm_exit:?}",
                idx + 1,
                case.label
            );
        } else {
            assert_eq!(
                isolated_hdr, "-",
                "case {} ({}) host-handled route must not boot VM (got X-Ember-Isolated={isolated_hdr:?})",
                idx + 1,
                case.label
            );
        }

        match idx {
            0 => {
                assert!(
                    body.contains("\"ephemeral-gateway\""),
                    "case 1 expected ephemeral-gateway: {body:?}"
                );
                let expected_vmm = format!("\"vmm\":\"{}\"", cfg.vmm.as_str());
                assert!(
                    body.contains(&expected_vmm),
                    "case 1 expected {expected_vmm}: {body:?}"
                );
            }
            1 => assert!(
                body.contains("\"handler\"") && body.contains("\"hash\""),
                "case 2 expected handler and hash: {body:?}"
            ),
            2 => {
                assert!(
                    body.contains("\"guest\":\"hash-wasm\""),
                    "case 3 expected guest=hash-wasm: {body:?}"
                );
                assert_eq!(
                    extract_json_u64(&body, "words"),
                    Some(3),
                    "case 3 expected words=3: {body:?}"
                );
                let token = extract_json_str(&body, "token")
                    .unwrap_or_else(|| panic!("case 3 missing token: {body:?}"));
                assert!(
                    is_lower_hex_len(token, 16),
                    "case 3 expected 16-char hex token, got {token:?} in {body:?}"
                );
            }
            3 => {}
            4 => assert!(
                body.contains("\"error\":\"forbidden\""),
                "case 5 expected forbidden error: {body:?}"
            ),
            5 => {
                assert_eq!(
                    extract_json_u64(&body, "vm_boots_total"),
                    Some(3),
                    "case 6 expected vm_boots_total=3: {body:?}"
                );
                assert_eq!(
                    extract_json_u64(&body, "vm_clean_exits_total"),
                    Some(3),
                    "case 6 expected vm_clean_exits_total=3: {body:?}"
                );
                assert_eq!(
                    extract_json_u64(&body, "vm_fallback_kills_total"),
                    Some(0),
                    "case 6 expected vm_fallback_kills_total=0: {body:?}"
                );
            }
            _ => unreachable!(),
        }

        records.push(GwRecord {
            label: case.label,
            status,
            isolated_hdr,
            boot_ms,
            total_ms,
            vm_exit,
        });
    }

    stop_flag.store(true, Ordering::Release);
    server_handle
        .join()
        .expect("gateway background thread panicked");

    println!(
        "\n=== Phase 13B Ephemeral MicroVM Gateway Summary ({}) ===",
        cfg.vmm.display_name()
    );
    println!(
        "{:<25} {:<8} {:<10} {:>9} {:>9}  {}",
        "Request", "Status", "Isolated", "Boot(ms)", "Total(ms)", "VM Exit"
    );
    for rec in &records {
        println!(
            "{:<25} {:<8} {:<10} {:>9} {:>9}  {}",
            rec.label, rec.status, rec.isolated_hdr, rec.boot_ms, rec.total_ms, rec.vm_exit
        );
    }
    println!(
        "\nPASS: Ephemeral microVM gateway verified (3/3 isolated VMs self-exited cleanly with 0 fallback kills)!"
    );
}

fn list_child_pids(parent_pid: u32) -> Vec<u32> {
    let Ok(out) = Command::new("ps").args(["-eo", "pid=,ppid="]).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut children = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(pid_s), Some(ppid_s)) = (parts.next(), parts.next()) {
            if let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.parse::<u32>()) {
                if ppid == parent_pid {
                    children.push(pid);
                }
            }
        }
    }
    children
}

fn is_pid_alive(target_pid: u32) -> bool {
    let Ok(out) = Command::new("ps").args(["-eo", "pid="]).output() else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .any(|pid| pid == target_pid)
}

fn run_sandbox_test(root: &Path, assets_dir: &Path, no_build: bool, cfg: &EphemeralVmmConfig) {
    let _fc_bin = preflight_or_exit(cfg);
    let (_kernel_elf, _initfs_img) = ensure_ephemeral_artifacts(root, assets_dir, no_build, false);

    let hash_wasm_path = assets_dir.join("hash.wasm");
    let wasi_wasm_path = assets_dir.join("wasi-echo.wasm");
    let hash_wasm_bytes = fs::read(&hash_wasm_path)
        .unwrap_or_else(|e| panic!("failed reading {}: {e}", hash_wasm_path.display()));
    let wasi_wasm_bytes = fs::read(&wasi_wasm_path)
        .unwrap_or_else(|e| panic!("failed reading {}: {e}", wasi_wasm_path.display()));

    let gw_port = alloc_ephemeral_port();
    let exe = std::env::current_exe().expect("failed resolving current executable path");
    let max_conc = if cfg.vmm == VmmBackend::Firecracker {
        "1"
    } else {
        "2"
    };

    let mut cmd = Command::new(&exe);
    cmd.current_dir(root)
        .arg("serve-ephemeral")
        .arg("--port")
        .arg(gw_port.to_string())
        .arg("--warm-pool")
        .arg("1")
        .arg("--auth-token")
        .arg("ember-phase16-secret")
        .arg("--max-concurrency")
        .arg(max_conc)
        .arg("--vmm")
        .arg(cfg.vmm.as_str())
        .arg("--tap")
        .arg(&cfg.tap)
        .arg("--guest-ip")
        .arg(&cfg.guest_ip)
        .arg("--guest-gw")
        .arg(&cfg.guest_gw)
        .arg("--assets")
        .arg(assets_dir)
        .arg("--no-build")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(fc) = &cfg.firecracker_bin {
        cmd.arg("--firecracker-bin").arg(fc);
    }

    let mut gw_child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("failed spawning serve-ephemeral subprocess: {e}"));
    let stdout_drain = spawn_pipe_drain_thread(
        gw_child
            .stdout
            .take()
            .expect("failed capturing gateway stdout"),
    );
    let stderr_drain = spawn_pipe_drain_thread(
        gw_child
            .stderr
            .take()
            .expect("failed capturing gateway stderr"),
    );
    let mut gw_guard = ChildKillGuard::new(gw_child);

    let startup_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(child) = gw_guard.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let out = stdout_drain.join().unwrap_or_default();
                    let err = stderr_drain.join().unwrap_or_default();
                    panic!(
                        "serve-ephemeral exited unexpectedly ({status}) before /gateway/health was ready:\nstdout:\n{out}\nstderr:\n{err}"
                    );
                }
                Ok(None) => {}
                Err(err) => panic!("failed polling gateway process: {err}"),
            }
        }
        if let Ok((hdr, _)) = http_raw_request(gw_port, "GET", "/gateway/health", &[]) {
            if parse_http_status_code(&hdr) == 200 {
                break;
            }
        }
        assert!(
            Instant::now() < startup_deadline,
            "serve-ephemeral failed to respond on /gateway/health within 10s"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    struct SandboxRecord {
        label: String,
        status: u16,
        dynamic: String,
        warm_hit: String,
        boot_ms: String,
        total_ms: String,
        vm_exit: String,
    }

    let mut records: Vec<SandboxRecord> = Vec::new();
    let auth_header = ("Authorization", "Bearer ember-phase16-secret");

    let push_record = |records: &mut Vec<SandboxRecord>, label: &str, hdr: &str| {
        records.push(SandboxRecord {
            label: label.to_string(),
            status: parse_http_status_code(hdr),
            dynamic: parse_header_value(hdr, "x-ember-dynamic")
                .unwrap_or("-")
                .to_string(),
            warm_hit: parse_header_value(hdr, "x-ember-warm-hit")
                .unwrap_or("-")
                .to_string(),
            boot_ms: parse_header_value(hdr, "x-ember-boot-ms")
                .unwrap_or("-")
                .to_string(),
            total_ms: parse_header_value(hdr, "x-ember-total-ms")
                .unwrap_or("-")
                .to_string(),
            vm_exit: parse_header_value(hdr, "x-ember-vm-exit")
                .unwrap_or("-")
                .to_string(),
        });
    };

    let cases_res: Result<String, String> = (|| {
        // Case 1a: Auth enforcement — missing token -> 401 Unauthorized.
        let (hdr, body_bytes) = http_raw_request(gw_port, "POST", "/run", b"ignored")
            .map_err(|e| format!("Case 1a missing token request failed: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes);
        if parse_http_status_code(&hdr) != 401 || !body.contains("\"unauthorized\"") {
            return Err(format!("Case 1a expected 401 unauthorized: {hdr:?} {body:?}"));
        }
        push_record(&mut records, "1a. POST /run (no auth)", &hdr);

        // Case 1b: Auth enforcement — wrong token -> 401 Unauthorized.
        let (hdr, body_bytes) = http_raw_request_with_headers(
            gw_port,
            "POST",
            "/run",
            &[("Authorization", "Bearer wrong")],
            b"ignored",
        )
        .map_err(|e| format!("Case 1b wrong token request failed: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes);
        if parse_http_status_code(&hdr) != 401 || !body.contains("\"unauthorized\"") {
            return Err(format!("Case 1b expected 401 unauthorized: {hdr:?} {body:?}"));
        }
        push_record(&mut records, "1b. POST /run (bad auth)", &hdr);

        // Case 1c: Health probe stays open without auth -> 200 OK.
        let (hdr, body_bytes) = http_raw_request(gw_port, "GET", "/gateway/health", &[])
            .map_err(|e| format!("Case 1c health request failed: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes);
        if parse_http_status_code(&hdr) != 200 || !body.contains("\"ephemeral-gateway\"") {
            return Err(format!(
                "Case 1c expected 200 ephemeral-gateway: {hdr:?} {body:?}"
            ));
        }
        push_record(&mut records, "1c. GET /gateway/health", &hdr);

        // Case 2: Invalid WASM magic rejected -> 400 Bad Request.
        let (hdr, body_bytes) = http_raw_request_with_headers(
            gw_port,
            "POST",
            "/run",
            &[auth_header],
            b"not a wasm module",
        )
        .map_err(|e| format!("Case 2 invalid wasm request failed: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes);
        if parse_http_status_code(&hdr) != 400 || !body.contains("invalid_wasm_magic") {
            return Err(format!(
                "Case 2 expected 400 invalid_wasm_magic: {hdr:?} {body:?}"
            ));
        }
        push_record(&mut records, "2. POST /run (bad wasm)", &hdr);

        // Case 3: Dynamic #![no_std] WASM upload (hash.wasm) with X-Ember-Input.
        let (hdr, body_bytes) = http_raw_request_with_headers(
            gw_port,
            "POST",
            "/run",
            &[auth_header, ("X-Ember-Input", "dynamic sandbox test")],
            &hash_wasm_bytes,
        )
        .map_err(|e| format!("Case 3 dynamic hash.wasm request failed: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes);
        if parse_http_status_code(&hdr) != 200
            || parse_header_value(&hdr, "x-ember-dynamic") != Some("true")
            || parse_header_value(&hdr, "x-ember-isolated") != Some("true")
            || parse_header_value(&hdr, "x-ember-vm-exit") != Some("0")
            || !body.contains("\"guest\":\"hash-wasm\"")
            || extract_json_u64(&body, "bytes") != Some(20)
            || extract_json_u64(&body, "words") != Some(3)
        {
            return Err(format!("Case 3 failed: hdr={hdr:?} body={body:?}"));
        }
        push_record(&mut records, "3. POST /run (hash.wasm)", &hdr);

        // Case 4: Dynamic Rust std WASI upload (wasi-echo.wasm) with X-Ember-Input.
        let (hdr, body_bytes) = http_raw_request_with_headers(
            gw_port,
            "POST",
            "/run",
            &[auth_header, ("X-Ember-Input", "hello dynamic wasi")],
            &wasi_wasm_bytes,
        )
        .map_err(|e| format!("Case 4 dynamic wasi-echo.wasm request failed: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes);
        if parse_http_status_code(&hdr) != 200
            || parse_header_value(&hdr, "x-ember-dynamic") != Some("true")
            || parse_header_value(&hdr, "x-ember-isolated") != Some("true")
            || parse_header_value(&hdr, "x-ember-vm-exit") != Some("0")
            || !body.contains("\"abi\":\"wasi_snapshot_preview1\"")
            || !body.contains("\"upper\":\"HELLO DYNAMIC WASI\"")
        {
            return Err(format!("Case 4 failed: hdr={hdr:?} body={body:?}"));
        }
        push_record(&mut records, "4. POST /run (wasi-echo)", &hdr);

        // Case 5: Wait briefly for single-use warm pool replenishment, then hit POST /fn/hash.
        let warm_deadline = Instant::now() + Duration::from_millis(2000);
        let mut last_metrics = String::new();
        let mut warm_ready = false;
        while Instant::now() < warm_deadline {
            if let Ok((m_hdr, m_body)) = http_raw_request(gw_port, "GET", "/gateway/metrics", &[]) {
                if parse_http_status_code(&m_hdr) == 200 {
                    let text = String::from_utf8_lossy(&m_body).into_owned();
                    if extract_json_u64(&text, "warm_pool_ready").unwrap_or(0) >= 1 {
                        warm_ready = true;
                        break;
                    }
                    last_metrics = text;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if !warm_ready {
            return Err(format!(
                "Case 5 timed out waiting up to 2000ms for warm_pool_ready >= 1 (last metrics: {last_metrics:?})"
            ));
        }

        let (hdr, body_bytes) = http_raw_request_with_headers(
            gw_port,
            "POST",
            "/fn/hash",
            &[auth_header],
            b"warm pool check",
        )
        .map_err(|e| format!("Case 5 warm pool POST /fn/hash failed: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes);
        let boot_ms_val: f64 = parse_header_value(&hdr, "x-ember-boot-ms")
            .unwrap_or("999.0")
            .parse()
            .unwrap_or(999.0);
        if parse_http_status_code(&hdr) != 200
            || parse_header_value(&hdr, "x-ember-warm-hit") != Some("true")
            || parse_header_value(&hdr, "x-ember-vm-exit") != Some("0")
            || boot_ms_val > 0.05
            || !body.contains("\"guest\":\"hash-wasm\"")
            || extract_json_u64(&body, "bytes") != Some(15)
            || extract_json_u64(&body, "words") != Some(3)
        {
            return Err(format!("Case 5 failed: hdr={hdr:?} body={body:?}"));
        }
        push_record(&mut records, "5. POST /fn/hash (warm)", &hdr);

        // Case 6: Verify gateway metrics & clean zero-zombie SIGTERM shutdown.
        let (hdr, body_bytes) = http_raw_request(gw_port, "GET", "/gateway/metrics", &[])
            .map_err(|e| format!("Case 6 GET /gateway/metrics failed: {e}"))?;
        let metrics_body = String::from_utf8_lossy(&body_bytes).into_owned();
        if parse_http_status_code(&hdr) != 200
            || extract_json_u64(&metrics_body, "dynamic_runs") != Some(2)
            || extract_json_u64(&metrics_body, "warm_pool_hits").unwrap_or(0) < 1
            || extract_json_u64(&metrics_body, "auth_rejections").unwrap_or(0) < 2
            || extract_json_u64(&metrics_body, "vm_fallback_kills_total") != Some(0)
        {
            return Err(format!("Case 6 failed: hdr={hdr:?} metrics={metrics_body:?}"));
        }
        push_record(&mut records, "6. GET /gateway/metrics", &hdr);
        Ok(metrics_body)
    })();

    let gw_pid = gw_guard.as_mut().expect("missing gateway child").id();
    let pre_children = list_child_pids(gw_pid);
    let _ = unix_signal::send_sigterm(gw_pid);
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    let mut exit_status_opt = None;
    loop {
        let child = gw_guard.as_mut().expect("missing gateway child");
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status_opt = Some(status);
                break;
            }
            Ok(None) => {
                if Instant::now() >= stop_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    if exit_status_opt.is_none() {
        if let Some(mut c) = gw_guard.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    } else {
        let _ = gw_guard.take();
    }
    let gw_stdout = stdout_drain.join().unwrap_or_default();
    let gw_stderr = stderr_drain.join().unwrap_or_default();

    let metrics_body = match cases_res {
        Ok(m) => m,
        Err(err) => {
            eprintln!(
                "=== test-sandbox Gateway Stdout Tail (last 40 lines) ===\n{}",
                format_log_tail(&gw_stdout, 40)
            );
            eprintln!(
                "=== test-sandbox Gateway Stderr/VMM Tail (last 40 lines) ===\n{}",
                format_log_tail(&gw_stderr, 40)
            );
            panic!("test-sandbox failed: {err}");
        }
    };

    let exit_status = exit_status_opt.unwrap_or_else(|| {
        eprintln!(
            "=== test-sandbox Gateway Stderr/VMM Tail (last 40 lines) ===\n{}",
            format_log_tail(&gw_stderr, 40)
        );
        panic!("serve-ephemeral pid={gw_pid} did not exit cleanly within 5s of SIGTERM");
    });
    assert!(
        exit_status.success() && !gw_stderr.contains("WARNING: fallback child.kill()"),
        "serve-ephemeral exit={exit_status}\n=== Gateway Stderr Tail (last 40 lines) ===\n{}",
        format_log_tail(&gw_stderr, 40)
    );

    let post_children = list_child_pids(gw_pid);
    assert!(
        post_children.is_empty(),
        "found leftover child processes after serve-ephemeral exit: {post_children:?}"
    );
    for child_pid in pre_children {
        assert!(
            !is_pid_alive(child_pid),
            "found orphaned child VM process pid={child_pid} after gateway exit"
        );
    }

    let dyn_runs = extract_json_u64(&metrics_body, "dynamic_runs").unwrap_or(0);
    let warm_hits = extract_json_u64(&metrics_body, "warm_pool_hits").unwrap_or(0);
    let auth_rej = extract_json_u64(&metrics_body, "auth_rejections").unwrap_or(0);
    let kills = extract_json_u64(&metrics_body, "vm_fallback_kills_total").unwrap_or(0);

    println!(
        "\n=== Phase 16 Dynamic Sandbox & Warm Pool Summary ({}) ===",
        cfg.vmm.display_name()
    );
    println!(
        "{:<26} {:<7} {:<8} {:<8} {:>9} {:>9}  {}",
        "Case", "Status", "Dynamic", "WarmHit", "Boot(ms)", "Total(ms)", "VM Exit"
    );
    for rec in &records {
        println!(
            "{:<26} {:<7} {:<8} {:<8} {:>9} {:>9}  {}",
            rec.label,
            rec.status,
            rec.dynamic,
            rec.warm_hit,
            rec.boot_ms,
            rec.total_ms,
            rec.vm_exit
        );
    }
    println!(
        "Metrics: dynamic_runs={dyn_runs}, warm_pool_hits={warm_hits}, auth_rejections={auth_rej}, vm_fallback_kills_total={kills}, zombie_children=0"
    );
    println!(
        "\nPASS: Phase 16 dynamic WASM/WASI sandbox (POST /run), single-use warm pool, bearer auth, and zero-zombie teardown verified!"
    );
}

struct ChildKillGuard(Option<std::process::Child>);

impl ChildKillGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> Option<&mut std::process::Child> {
        self.0.as_mut()
    }

    fn take(&mut self) -> Option<std::process::Child> {
        self.0.take()
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Clone, Debug)]
struct SnapshotRunConfig {
    dir: PathBuf,
    tap: String,
    guest_ip: String,
    guest_gw: String,
    port: u16,
    no_build: bool,
    assets_dir: PathBuf,
    firecracker_bin: Option<PathBuf>,
}

impl SnapshotRunConfig {
    fn vmm_config(&self) -> EphemeralVmmConfig {
        EphemeralVmmConfig::from_cli(
            VmmBackend::Firecracker,
            self.tap.clone(),
            Some(self.guest_ip.clone()),
            Some(self.guest_gw.clone()),
            self.firecracker_bin.clone(),
        )
    }

    fn boot_args(&self) -> String {
        let mut net = NetworkSpec::firecracker_default();
        net.apply_overrides(Some(&self.guest_ip), Some(&self.guest_gw), Some(self.port));
        format!(
            "console=ttyS0 reboot=k panic=1 ip={}::{}:{}::eth0:off ember.port={} ember.shutdown=1",
            net.ip_str(),
            net.gateway_str(),
            net.netmask_str(),
            self.port
        )
    }
}

fn parse_http_head(raw: &[u8]) -> Option<(usize, u16, Option<usize>)> {
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let status = parse_http_status_code(&headers);
    if status == 0 {
        return None;
    }
    let content_len = parse_content_length(&headers);
    Some((header_end, status, content_len))
}

fn decode_http_response_bytes(raw: &[u8]) -> Result<(u16, String), String> {
    let (header_end, status, content_len) =
        parse_http_head(raw).ok_or_else(|| "incomplete or invalid HTTP response headers".to_string())?;
    if status == 204 {
        return Ok((status, String::new()));
    }
    let body_slice = match content_len {
        Some(len) => {
            let needed = header_end + len;
            raw.get(header_end..needed).ok_or_else(|| {
                format!(
                    "truncated HTTP body (expected {len} bytes, got {})",
                    raw.len().saturating_sub(header_end)
                )
            })?
        }
        None => &raw[header_end..],
    };
    let body = String::from_utf8_lossy(body_slice)
        .trim_end_matches('\0')
        .to_string();
    Ok((status, body))
}

fn format_fc_api_http_request(method: &str, path: &str, body: Option<&str>) -> String {
    match body {
        Some(json) => format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        ),
        None => format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        ),
    }
}

fn format_snapshot_create_payload(snapshot_path: &str, mem_file_path: &str) -> String {
    format!(
        "{{\"snapshot_type\":\"Full\",\"snapshot_path\":\"{}\",\"mem_file_path\":\"{}\"}}",
        json_escape(snapshot_path),
        json_escape(mem_file_path)
    )
}

fn format_snapshot_load_payload(
    snapshot_path: &str,
    mem_file_path: &str,
    resume_vm: bool,
) -> String {
    format!(
        "{{\"snapshot_path\":\"{}\",\"mem_backend\":{{\"backend_path\":\"{}\",\"backend_type\":\"File\"}},\"resume_vm\":{resume_vm}}}",
        json_escape(snapshot_path),
        json_escape(mem_file_path)
    )
}

#[cfg(unix)]
fn fc_api_request(
    sock_path: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let mut stream = UnixStream::connect(sock_path).map_err(|e| {
        format!(
            "failed connecting to Firecracker socket {}: {e}",
            sock_path.display()
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| format!("failed setting unix socket read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("failed setting unix socket write timeout: {e}"))?;

    let req = format_fc_api_http_request(method, path, body);
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("failed writing Firecracker API request {method} {path}: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("failed flushing Firecracker API request {method} {path}: {e}"))?;

    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 2048];
    let (header_end, status, content_len) = loop {
        if let Some(parsed) = parse_http_head(&buf) {
            break parsed;
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("failed reading Firecracker API headers ({method} {path}): {e}"))?;
        if n == 0 {
            return Err(format!(
                "unexpected EOF reading Firecracker API headers ({method} {path})"
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    if status == 204 {
        return Ok((204, String::new()));
    }

    if let Some(len) = content_len {
        let needed = header_end + len;
        while buf.len() < needed {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("failed reading Firecracker API body ({method} {path}): {e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    } else {
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(err) => {
                    return Err(format!(
                        "failed reading Firecracker API body ({method} {path}): {err}"
                    ));
                }
            }
        }
    }

    decode_http_response_bytes(&buf)
}

#[cfg(not(unix))]
fn fc_api_request(
    _sock_path: &Path,
    _method: &str,
    _path: &str,
    _body: Option<&str>,
) -> Result<(u16, String), String> {
    Err("Firecracker Unix socket API requires a Unix/Linux host".to_string())
}

fn fc_api_expect(
    sock_path: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    expected_status: u16,
) -> Result<String, String> {
    let (status, resp_body) = fc_api_request(sock_path, method, path, body)?;
    if status != expected_status {
        return Err(format!(
            "Firecracker API {method} {path} returned HTTP {status} (expected {expected_status}): {resp_body}"
        ));
    }
    Ok(resp_body)
}

#[cfg(unix)]
fn wait_for_unix_socket(
    sock_path: &Path,
    child: &mut ChildKillGuard,
    timeout: Duration,
) -> Result<(), String> {
    let start = Instant::now();
    loop {
        if let Some(c) = child.as_mut() {
            match c.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "Firecracker exited ({status}) before creating API socket {}",
                        sock_path.display()
                    ));
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(format!("failed polling Firecracker process state: {err}"));
                }
            }
        }
        if sock_path.exists() && UnixStream::connect(sock_path).is_ok() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            return Err(format!(
                "timed out after {}ms waiting for Firecracker API socket {}",
                timeout.as_millis(),
                sock_path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(not(unix))]
fn wait_for_unix_socket(
    _sock_path: &Path,
    _child: &mut ChildKillGuard,
    _timeout: Duration,
) -> Result<(), String> {
    Err("Firecracker Unix socket API requires a Unix/Linux host".to_string())
}

fn wait_for_guest_http_health(
    host: &str,
    port: u16,
    child: &mut ChildKillGuard,
    poll_interval: Duration,
    timeout: Duration,
) -> Result<(), String> {
    let start = Instant::now();
    loop {
        if let Some(c) = child.as_mut() {
            match c.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "Firecracker exited ({status}) before http://{host}:{port}/health became ready"
                    ));
                }
                Ok(None) => {}
                Err(err) => return Err(format!("failed polling Firecracker status: {err}")),
            }
        }

        if let Ok((hdr, _)) = http_raw_request_addr(
            host,
            port,
            "GET",
            "/health",
            &[],
            Some(Duration::from_millis(50)),
            Duration::from_millis(500),
        ) {
            if parse_http_status_code(&hdr) == 200 {
                return Ok(());
            }
        }

        if start.elapsed() >= timeout {
            return Err(format!(
                "Ember guest http://{host}:{port}/health did not become ready within {}s",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(poll_interval);
    }
}

struct SnapshotCreatedInfo {
    cold_boot_ms: f64,
    vmstate_path: PathBuf,
    mem_path: PathBuf,
    initfs_path: PathBuf,
    vmstate_bytes: u64,
    mem_bytes: u64,
    initfs_bytes: u64,
}

fn create_firecracker_snapshot(
    root: &Path,
    cfg: &SnapshotRunConfig,
    fc_bin: &Path,
) -> Result<SnapshotCreatedInfo, String> {
    let (kernel_elf, src_initfs) =
        ensure_ephemeral_artifacts(root, &cfg.assets_dir, cfg.no_build, false);

    fs::create_dir_all(&cfg.dir).map_err(|e| {
        format!(
            "failed creating snapshot output directory {}: {e}",
            cfg.dir.display()
        )
    })?;

    let staged_initfs = cfg.dir.join("initfs.img");
    fs::copy(&src_initfs, &staged_initfs).map_err(|e| {
        format!(
            "failed staging initfs into {}: {e}",
            staged_initfs.display()
        )
    })?;

    let vmstate_path = cfg.dir.join("vmstate.snap");
    let mem_path = cfg.dir.join("mem.snap");
    let sock_path = cfg.dir.join("fc-create.sock");
    let _ = fs::remove_file(&vmstate_path);
    let _ = fs::remove_file(&mem_path);
    let _ = fs::remove_file(&sock_path);
    let _sock_guard = TempFileGuard(sock_path.clone());

    let elf_abs = canonical_path_string(&kernel_elf);
    let initfs_abs = canonical_path_string(&staged_initfs);
    let dir_abs = fs::canonicalize(&cfg.dir)
        .unwrap_or_else(|_| PathBuf::from(canonical_path_string(&cfg.dir)));
    let vmstate_abs = dir_abs.join("vmstate.snap").to_string_lossy().into_owned();
    let mem_abs = dir_abs.join("mem.snap").to_string_lossy().into_owned();

    let mut child = ChildKillGuard::new(
        Command::new(fc_bin)
            .arg("--api-sock")
            .arg(&sock_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed spawning Firecracker '{}': {e}", fc_bin.display()))?,
    );
    let stdout_drain = spawn_pipe_drain_thread(
        child
            .as_mut()
            .unwrap()
            .stdout
            .take()
            .expect("failed capturing Firecracker stdout"),
    );
    let stderr_drain = spawn_pipe_drain_thread(
        child
            .as_mut()
            .unwrap()
            .stderr
            .take()
            .expect("failed capturing Firecracker stderr"),
    );

    let step_res: Result<f64, String> = (|| {
        wait_for_unix_socket(&sock_path, &mut child, Duration::from_millis(2000))?;

        let boot_body = format!(
            "{{\"kernel_image_path\":\"{}\",\"boot_args\":\"{}\"}}",
            json_escape(&elf_abs),
            json_escape(&cfg.boot_args())
        );
        fc_api_expect(&sock_path, "PUT", "/boot-source", Some(&boot_body), 204)?;

        let drive_body = format!(
            "{{\"drive_id\":\"initfs\",\"path_on_host\":\"{}\",\"is_root_device\":false,\"is_read_only\":true}}",
            json_escape(&initfs_abs)
        );
        fc_api_expect(&sock_path, "PUT", "/drives/initfs", Some(&drive_body), 204)?;

        let net_body = format!(
            "{{\"iface_id\":\"eth0\",\"guest_mac\":\"52:54:00:12:34:56\",\"host_dev_name\":\"{}\"}}",
            json_escape(&cfg.tap)
        );
        fc_api_expect(
            &sock_path,
            "PUT",
            "/network-interfaces/eth0",
            Some(&net_body),
            204,
        )?;
        fc_api_expect(&sock_path, "PUT", "/entropy", Some("{}"), 204)?;
        fc_api_expect(
            &sock_path,
            "PUT",
            "/machine-config",
            Some("{\"vcpu_count\":1,\"mem_size_mib\":128,\"smt\":false}"),
            204,
        )?;

        let boot_start = Instant::now();
        fc_api_expect(
            &sock_path,
            "PUT",
            "/actions",
            Some("{\"action_type\":\"InstanceStart\"}"),
            204,
        )?;
        wait_for_guest_http_health(
            &cfg.guest_ip,
            cfg.port,
            &mut child,
            Duration::from_millis(2),
            Duration::from_secs(5),
        )?;
        let cold_boot_ms = boot_start.elapsed().as_secs_f64() * 1000.0;

        // Allow the readiness HTTP worker to finish `flush_and_close()` cleanly back to `Listen`.
        std::thread::sleep(Duration::from_millis(15));

        fc_api_expect(&sock_path, "PATCH", "/vm", Some("{\"state\":\"Paused\"}"), 204)?;
        let snap_body = format_snapshot_create_payload(&vmstate_abs, &mem_abs);
        fc_api_expect(&sock_path, "PUT", "/snapshot/create", Some(&snap_body), 204)?;
        Ok(cold_boot_ms)
    })();

    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    let fc_out = stdout_drain.join().unwrap_or_default();
    let fc_err = stderr_drain.join().unwrap_or_default();

    let cold_boot_ms = step_res.map_err(|e| {
        format!(
            "{e}\n=== Firecracker stdout (last 40 lines) ===\n{}\n=== Firecracker stderr (last 40 lines) ===\n{}",
            format_log_tail(&fc_out, 40),
            format_log_tail(&fc_err, 40)
        )
    })?;
    let vmstate_bytes = fs::metadata(&vmstate_path)
        .map_err(|e| format!("missing snapshot vmstate file {}: {e}", vmstate_path.display()))?
        .len();
    let mem_bytes = fs::metadata(&mem_path)
        .map_err(|e| format!("missing snapshot mem file {}: {e}", mem_path.display()))?
        .len();
    let initfs_bytes = fs::metadata(&staged_initfs)
        .map_err(|e| format!("missing staged initfs {}: {e}", staged_initfs.display()))?
        .len();

    let manifest_json = format!(
        "{{\n  \"snapshot_path\": \"{}\",\n  \"mem_file_path\": \"{}\",\n  \"initfs_path\": \"{}\",\n  \"guest_ip\": \"{}\",\n  \"guest_gw\": \"{}\",\n  \"tap\": \"{}\",\n  \"http_port\": {},\n  \"cold_boot_ms\": {:.3},\n  \"vmstate_bytes\": {},\n  \"mem_bytes\": {},\n  \"initfs_bytes\": {}\n}}\n",
        json_escape(&vmstate_abs),
        json_escape(&mem_abs),
        json_escape(&initfs_abs),
        json_escape(&cfg.guest_ip),
        json_escape(&cfg.guest_gw),
        json_escape(&cfg.tap),
        cfg.port,
        cold_boot_ms,
        vmstate_bytes,
        mem_bytes,
        initfs_bytes
    );
    fs::write(cfg.dir.join("snapshot-manifest.json"), manifest_json)
        .map_err(|e| format!("failed writing snapshot-manifest.json: {e}"))?;

    Ok(SnapshotCreatedInfo {
        cold_boot_ms,
        vmstate_path,
        mem_path,
        initfs_path: staged_initfs,
        vmstate_bytes,
        mem_bytes,
        initfs_bytes,
    })
}

fn run_snapshot_create(root: &Path, cfg: &SnapshotRunConfig) {
    let vmm_cfg = cfg.vmm_config();
    let fc_bin = preflight_or_exit(&vmm_cfg)
        .expect("Firecracker binary path missing after preflight");
    match create_firecracker_snapshot(root, cfg, &fc_bin) {
        Ok(info) => {
            println!(
                "Snapshot created at {} (cold_boot={:.2}ms, vmstate={}B ({:.1} KiB), mem={}B ({:.1} MiB), initfs={}B)",
                cfg.dir.display(),
                info.cold_boot_ms,
                info.vmstate_bytes,
                info.vmstate_bytes as f64 / 1024.0,
                info.mem_bytes,
                info.mem_bytes as f64 / (1024.0 * 1024.0),
                info.initfs_bytes
            );
            println!("  vmstate:  {}", info.vmstate_path.display());
            println!("  mem:      {}", info.mem_path.display());
            println!("  initfs:   {}", info.initfs_path.display());
            println!(
                "  manifest: {}",
                cfg.dir.join("snapshot-manifest.json").display()
            );
        }
        Err(err) => {
            eprintln!("[ember-snapshot] snapshot-create failed: {err}");
            std::process::exit(1);
        }
    }
}

struct CloneVerifyResult {
    label: &'static str,
    api_load_ms: f64,
    ready_ms: f64,
    total_ms: f64,
    hex: String,
    token: String,
    reqs: u64,
    vm_exit_code: Option<i32>,
}

fn run_snapshot_clone(
    label: &'static str,
    sock_name: &str,
    cfg: &SnapshotRunConfig,
    fc_bin: &Path,
    vmstate_abs: &str,
    mem_abs: &str,
) -> Result<CloneVerifyResult, String> {
    let sock_path = cfg.dir.join(sock_name);
    let _ = fs::remove_file(&sock_path);
    let _sock_guard = TempFileGuard(sock_path.clone());

    let restore_start = Instant::now();
    let mut child = ChildKillGuard::new(
        Command::new(fc_bin)
            .arg("--api-sock")
            .arg(&sock_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Clone {label}: failed spawning Firecracker: {e}"))?,
    );
    let stdout_drain = spawn_pipe_drain_thread(
        child
            .as_mut()
            .unwrap()
            .stdout
            .take()
            .expect("failed capturing Firecracker stdout"),
    );
    let stderr_drain = spawn_pipe_drain_thread(
        child
            .as_mut()
            .unwrap()
            .stderr
            .take()
            .expect("failed capturing Firecracker stderr"),
    );

    let clone_res: Result<CloneVerifyResult, String> = (|| {
        wait_for_unix_socket(&sock_path, &mut child, Duration::from_millis(2000))?;

        let load_start = Instant::now();
        let load_payload = format_snapshot_load_payload(vmstate_abs, mem_abs, true);
        fc_api_expect(&sock_path, "PUT", "/snapshot/load", Some(&load_payload), 204)?;
        let api_load_ms = load_start.elapsed().as_secs_f64() * 1000.0;

        wait_for_guest_http_health(
            &cfg.guest_ip,
            cfg.port,
            &mut child,
            Duration::from_millis(1),
            Duration::from_secs(5),
        )?;
        let ready_ms = restore_start.elapsed().as_secs_f64() * 1000.0;

        let (rand_hdr, rand_body) = http_raw_request_addr(
            &cfg.guest_ip,
            cfg.port,
            "GET",
            "/random",
            &[],
            None,
            Duration::from_secs(5),
        )?;
        let rand_str = String::from_utf8_lossy(&rand_body);
        if parse_http_status_code(&rand_hdr) != 200 {
            return Err(format!("Clone {label} GET /random failed: {rand_hdr:?} {rand_str:?}"));
        }
        let hex = extract_json_str(&rand_str, "hex")
            .filter(|h| is_lower_hex_len(h, 32))
            .ok_or_else(|| format!("Clone {label} invalid /random hex: {rand_str:?}"))?
            .to_string();

        let (hash_hdr, hash_body) = http_raw_request_addr(
            &cfg.guest_ip,
            cfg.port,
            "POST",
            "/fn/hash",
            b"snapshot clone test",
            None,
            Duration::from_secs(5),
        )?;
        let hash_str = String::from_utf8_lossy(&hash_body);
        if parse_http_status_code(&hash_hdr) != 200 || !hash_str.contains("\"guest\":\"hash-wasm\"") {
            return Err(format!(
                "Clone {label} POST /fn/hash failed: {hash_hdr:?} {hash_str:?}"
            ));
        }
        let token = extract_json_str(&hash_str, "token")
            .filter(|t| is_lower_hex_len(t, 16))
            .ok_or_else(|| format!("Clone {label} invalid /fn/hash token: {hash_str:?}"))?
            .to_string();

        let (wasi_hdr, wasi_body) = http_raw_request_addr(
            &cfg.guest_ip,
            cfg.port,
            "POST",
            "/fn/wasi-echo",
            b"hello snapshot wasi",
            None,
            Duration::from_secs(5),
        )?;
        let wasi_str = String::from_utf8_lossy(&wasi_body);
        if parse_http_status_code(&wasi_hdr) != 200
            || !wasi_str.contains("\"abi\":\"wasi_snapshot_preview1\"")
            || !wasi_str.contains("\"upper\":\"HELLO SNAPSHOT WASI\"")
        {
            return Err(format!(
                "Clone {label} POST /fn/wasi-echo failed: {wasi_hdr:?} {wasi_str:?}"
            ));
        }

        let (m_hdr, m_body) = http_raw_request_addr(
            &cfg.guest_ip,
            cfg.port,
            "GET",
            "/metrics",
            &[],
            None,
            Duration::from_secs(5),
        )?;
        let m_str = String::from_utf8_lossy(&m_body);
        if parse_http_status_code(&m_hdr) != 200 {
            return Err(format!("Clone {label} GET /metrics failed: {m_hdr:?} {m_str:?}"));
        }
        let reqs = extract_json_u64(&m_str, "requests_served")
            .ok_or_else(|| format!("Clone {label} missing requests_served in metrics: {m_str:?}"))?;
        let dma_bounce = extract_json_u64(&m_str, "dma_bounce_copies").unwrap_or(u64::MAX);
        if dma_bounce != 0 {
            return Err(format!(
                "Clone {label} expected dma_bounce_copies == 0, got {dma_bounce}: {m_str:?}"
            ));
        }

        let (sh_hdr, sh_body) = http_raw_request_addr(
            &cfg.guest_ip,
            cfg.port,
            "POST",
            "/shutdown",
            &[],
            None,
            Duration::from_secs(5),
        )?;
        let sh_str = String::from_utf8_lossy(&sh_body);
        if parse_http_status_code(&sh_hdr) != 200 || !sh_str.contains("\"status\":\"shutting_down\"") {
            return Err(format!(
                "Clone {label} unexpected POST /shutdown response: {sh_hdr:?} {sh_str:?}"
            ));
        }

        let mut raw_child = child
            .take()
            .ok_or_else(|| format!("Clone {label} missing Firecracker child handle"))?;
        let exit_start = Instant::now();
        let exit_status = loop {
            match raw_child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if exit_start.elapsed() >= Duration::from_millis(3000) {
                        let _ = raw_child.kill();
                        let _ = raw_child.wait();
                        return Err(format!(
                            "Clone {label} did not self-exit cleanly within 3000 ms after POST /shutdown"
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    let _ = raw_child.kill();
                    let _ = raw_child.wait();
                    return Err(format!("Clone {label} error polling exit status: {err}"));
                }
            }
        };
        let vm_exit_code = exit_status.code();
        if vm_exit_code != Some(0) {
            return Err(format!(
                "Clone {label} expected vm_exit=0 on POST /shutdown, got {exit_status:?}"
            ));
        }

        let total_ms = restore_start.elapsed().as_secs_f64() * 1000.0;
        Ok(CloneVerifyResult {
            label,
            api_load_ms,
            ready_ms,
            total_ms,
            hex,
            token,
            reqs,
            vm_exit_code,
        })
    })();

    drop(child);
    let fc_out = stdout_drain.join().unwrap_or_default();
    let fc_err = stderr_drain.join().unwrap_or_default();

    clone_res.map_err(|e| {
        format!(
            "{e}\n=== Clone {label} stdout (last 40 lines) ===\n{}\n=== Clone {label} stderr (last 40 lines) ===\n{}",
            format_log_tail(&fc_out, 40),
            format_log_tail(&fc_err, 40)
        )
    })
}

fn run_snapshot_test(root: &Path, cfg: &SnapshotRunConfig) {
    let vmm_cfg = cfg.vmm_config();
    let fc_bin = preflight_or_exit(&vmm_cfg)
        .expect("Firecracker binary path missing after preflight");

    let snap = create_firecracker_snapshot(root, cfg, &fc_bin).unwrap_or_else(|e| {
        eprintln!("[ember-snapshot] Step 1 (snapshot-create) failed: {e}");
        std::process::exit(1);
    });
    let vmstate_abs = canonical_path_string(&snap.vmstate_path);
    let mem_abs = canonical_path_string(&snap.mem_path);

    let clone_a = run_snapshot_clone("A", "fc-clone-a.sock", cfg, &fc_bin, &vmstate_abs, &mem_abs)
        .unwrap_or_else(|e| {
            eprintln!("[ember-snapshot] Step 2 (Clone A restore) failed: {e}");
            std::process::exit(1);
        });
    let clone_b = run_snapshot_clone("B", "fc-clone-b.sock", cfg, &fc_bin, &vmstate_abs, &mem_abs)
        .unwrap_or_else(|e| {
            eprintln!("[ember-snapshot] Step 3 (Clone B restore) failed: {e}");
            std::process::exit(1);
        });

    assert_ne!(
        clone_a.hex, clone_b.hex,
        "RNG entropy replayed across snapshot clones (hex_a == hex_b == {})",
        clone_a.hex
    );
    assert_ne!(
        clone_a.token, clone_b.token,
        "hash-wasm token replayed across snapshot clones (token_a == token_b == {})",
        clone_a.token
    );
    assert_eq!(
        clone_a.reqs, clone_b.reqs,
        "CoW memory isolation violation: clone_a.reqs ({}) != clone_b.reqs ({})",
        clone_a.reqs, clone_b.reqs
    );

    let avg_ready_ms = (clone_a.ready_ms + clone_b.ready_ms) / 2.0;
    let speedup = if avg_ready_ms > 0.0 {
        snap.cold_boot_ms / avg_ready_ms
    } else {
        0.0
    };

    println!("\n=== Phase 15 Firecracker Snapshot & Restore Summary (AWS Firecracker KVM) ===");
    println!(
        "Snapshot files:  vmstate={:.1} KiB ({}B), mem={:.1} MiB ({}B), initfs={}B",
        snap.vmstate_bytes as f64 / 1024.0,
        snap.vmstate_bytes,
        snap.mem_bytes as f64 / (1024.0 * 1024.0),
        snap.mem_bytes,
        snap.initfs_bytes
    );
    println!(
        "{:<16} {:>12} {:>12} {:>10} {:>8}  {}",
        "Instance", "API Load(ms)", "Ready(ms)", "Total(ms)", "Reqs", "VM Exit"
    );
    println!(
        "{:<16} {:>12} {:>12.2} {:>10} {:>8}  source paused+killed",
        "Cold Boot", "-", snap.cold_boot_ms, "-", 1
    );
    for c in [&clone_a, &clone_b] {
        println!(
            "{:<16} {:>12.2} {:>12.2} {:>10.2} {:>8}  code={} (0 kills)",
            format!("Clone {}", c.label),
            c.api_load_ms,
            c.ready_ms,
            c.total_ms,
            c.reqs,
            c.vm_exit_code.unwrap_or(-1)
        );
    }
    println!(
        "Speedup factor:  {speedup:.2}x (cold={:.2} ms -> avg clone ready={avg_ready_ms:.2} ms)",
        snap.cold_boot_ms
    );
    println!(
        "RNG divergence:  PASS (hex_a={} != hex_b={}, token_a={} != token_b={})",
        clone_a.hex, clone_b.hex, clone_a.token, clone_b.token
    );
    println!(
        "CoW isolation:   PASS (clone_a.reqs={} == clone_b.reqs={}, dma_bounce_copies=0)",
        clone_a.reqs, clone_b.reqs
    );
    println!("WASI Preview 1:  PASS (POST /fn/wasi-echo verified on Clone A & Clone B)");
    println!(
        "\nPASS: Firecracker Full snapshot + repeatable CoW cloning + clone-safe virtio-rng + WASI Preview 1 verified (0 kills)!"
    );
}

fn next_arg_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> &'a str {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .unwrap_or_else(|| panic!("missing value for {flag}"))
}

fn parse_cli(raw_args: Vec<String>) -> Subcommand {
    let args = if raw_args.first().map(String::as_str) == Some("unikernel") {
        raw_args[1..].to_vec()
    } else {
        raw_args
    };

    if args.iter().any(|a| a == "-h" || a == "--help" || a == "help") {
        println!(
            "cargo-unikernel — Ember microVM build, benchmark, and packaging CLI\n\n\
             Subcommands:\n\
               build           [--release] [--selftest]                                         Compile PVH ELF and verify PT_NOTE\n\
               build-guest                                                                      Compile Rust WASM guests into assets/*.wasm\n\
               run             [--release] [--selftest] [--no-guest-build] [--allow-shutdown] [--port 8080] [--guest-ip cidr] [--guest-gw ip] [--guest-port p]\n\
               bench           [--selftest] [--no-guest-build] [--port 8080] [--requests 200] [--concurrency 4]\n\
               package         [--release] [--selftest] [--no-guest-build] [--guest-ip cidr] [--guest-gw ip] [--guest-port p] [--out dist]\n\
               test-guard-page [--assets dir]                                                   Verify stack guard page #PF IST trap\n\
               test-wx         [--assets dir]                                                   Verify hardware W^X (RO + NX)\n\
               test-idle       [--port 8080] [--assets dir]                                     Verify tickless sti;hlt idle sleep\n\
               test-config     [--assets dir]                                                   Verify dynamic PVH cmdline IP/GW/port\n\
               test-shutdown   [--port 8080] [--assets dir]                                     Verify 403 default, POST /shutdown, and panic=1 exit\n\
               test-timeouts   [--port 8080] [--assets dir]                                     Verify Slowloris 408 and keep-alive idle timeouts\n\
               invoke          [<fn_name> | --list] [-d|--data <text>] [-q|--query <k=v>] [--vmm qemu|firecracker] [--tap tap0] [--guest-ip ip] [--guest-gw ip] [--firecracker-bin path] [--no-build] [-v|--verbose]\n\
               test-invoke     [--vmm qemu|firecracker] [--tap tap0] [--guest-ip ip] [--guest-gw ip] [--firecracker-bin path] [--no-build] [--assets dir]\n\
               serve-ephemeral [--port 8080] [--warm-pool 0] [--auth-token tok] [--max-concurrency N] [--vmm qemu|firecracker] [--tap tap0] [--guest-ip ip] [--guest-gw ip] [--firecracker-bin path] [--no-build] [--assets dir] [--verbose]\n\
               test-gateway    [--vmm qemu|firecracker] [--tap tap0] [--guest-ip ip] [--guest-gw ip] [--firecracker-bin path] [--no-build] [--assets dir]\n\
               test-sandbox    [--vmm qemu|firecracker] [--tap tap0] [--guest-ip ip] [--guest-gw ip] [--firecracker-bin path] [--no-build] [--assets dir]\n\
               snapshot-create [--out dist/snapshot] [--tap tap0] [--ip 172.16.0.2] [--gw 172.16.0.1] [--port 80] [--firecracker-bin path] [--no-build] [--assets dir]\n\
               test-snapshot   [--dir dist/snapshot] [--tap tap0] [--ip 172.16.0.2] [--gw 172.16.0.1] [--port 80] [--firecracker-bin path] [--no-build] [--assets dir]"
        );
        std::process::exit(0);
    }

    parse_cli_args(args)
}

fn parse_cli_args(mut raw_args: Vec<String>) -> Subcommand {
    if raw_args.first().map(String::as_str) == Some("unikernel") {
        raw_args.remove(0);
    }

    // Legacy flag fallback + default `run` when invoked with no subcommand.
    let (cmd_name, rest): (&str, &[String]) = match raw_args.first().map(String::as_str) {
        Some(
            cmd @ ("build" | "build-guest" | "run" | "bench" | "package" | "test-guard-page"
            | "test-wx" | "test-idle" | "test-config" | "test-shutdown" | "test-timeouts"
            | "invoke" | "test-invoke" | "serve-ephemeral" | "test-gateway" | "test-sandbox"
            | "snapshot-create" | "test-snapshot"),
        ) => (cmd, &raw_args[1..]),
        Some("--elf-only") => ("build", &raw_args[1..]),
        Some("--bench") => ("bench", &raw_args[1..]),
        Some(_) => ("run", &raw_args[..]),
        None => ("run", &[]),
    };

    let mut release = false;
    let mut selftest = false;
    let mut no_guest_build = false;
    let mut no_build = false;
    let mut allow_shutdown = false;
    let mut list = false;
    let mut verbose = false;
    let mut fn_name: Option<String> = None;
    let mut data: Option<String> = None;
    let mut query: Option<String> = None;
    let mut port_override: Option<u16> = None;
    let mut guest_ip: Option<String> = None;
    let mut guest_gw: Option<String> = None;
    let mut guest_port: Option<u16> = None;
    let mut assets = PathBuf::from(DEFAULT_ASSETS);
    let mut out_override: Option<PathBuf> = None;
    let mut dir_override: Option<PathBuf> = None;
    let mut requests = DEFAULT_BENCH_REQUESTS;
    let mut concurrency = DEFAULT_BENCH_CONCURRENCY;
    let mut vmm = VmmBackend::Qemu;
    let mut tap = String::from("tap0");
    let mut firecracker_bin: Option<PathBuf> = None;
    let mut warm_pool: usize = 0;
    let mut auth_token: Option<String> = None;
    let mut max_concurrency: Option<usize> = None;

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--release" => release = true,
            "--selftest" => selftest = true,
            "--no-guest-build" => no_guest_build = true,
            "--no-build" => no_build = true,
            "--allow-shutdown" => allow_shutdown = true,
            "--list" => list = true,
            "-v" | "--verbose" => verbose = true,
            "--vmm" => {
                vmm = VmmBackend::parse(next_arg_value(rest, &mut i, "--vmm"));
            }
            "--tap" => {
                tap = next_arg_value(rest, &mut i, "--tap").to_string();
            }
            "--firecracker-bin" => {
                firecracker_bin =
                    Some(PathBuf::from(next_arg_value(rest, &mut i, "--firecracker-bin")));
            }
            "--warm-pool" => {
                warm_pool = next_arg_value(rest, &mut i, "--warm-pool")
                    .parse()
                    .expect("invalid --warm-pool");
            }
            "--auth-token" => {
                let tok = next_arg_value(rest, &mut i, "--auth-token");
                assert!(!tok.is_empty(), "--auth-token cannot be empty");
                auth_token = Some(tok.to_string());
            }
            "--max-concurrency" => {
                let val: usize = next_arg_value(rest, &mut i, "--max-concurrency")
                    .parse()
                    .expect("invalid --max-concurrency");
                assert!(val >= 1, "--max-concurrency must be >= 1");
                max_concurrency = Some(val);
            }
            "-d" | "--data" => {
                data = Some(next_arg_value(rest, &mut i, "--data").to_string());
            }
            "-q" | "--query" => {
                query = Some(next_arg_value(rest, &mut i, "--query").to_string());
            }
            "--port" => {
                port_override = Some(
                    next_arg_value(rest, &mut i, "--port")
                        .parse()
                        .expect("invalid --port"),
                );
            }
            flag @ ("--ip" | "--guest-ip") => {
                guest_ip = Some(next_arg_value(rest, &mut i, flag).to_string());
            }
            flag @ ("--gw" | "--guest-gw") => {
                guest_gw = Some(next_arg_value(rest, &mut i, flag).to_string());
            }
            "--guest-port" => {
                guest_port = Some(
                    next_arg_value(rest, &mut i, "--guest-port")
                        .parse()
                        .expect("invalid --guest-port"),
                );
            }
            "--assets" => {
                assets = PathBuf::from(next_arg_value(rest, &mut i, "--assets"));
            }
            "--out" => {
                out_override = Some(PathBuf::from(next_arg_value(rest, &mut i, "--out")));
            }
            "--dir" => {
                dir_override = Some(PathBuf::from(next_arg_value(rest, &mut i, "--dir")));
            }
            "--requests" => {
                requests = next_arg_value(rest, &mut i, "--requests")
                    .parse()
                    .expect("invalid --requests");
            }
            "--concurrency" => {
                concurrency = next_arg_value(rest, &mut i, "--concurrency")
                    .parse()
                    .expect("invalid --concurrency");
            }
            other if cmd_name == "invoke" && !other.starts_with('-') && fn_name.is_none() => {
                fn_name = Some(other.to_string());
            }
            other => panic!("unknown flag '{other}' for '{cmd_name}'"),
        }
        i += 1;
    }

    let port = port_override.unwrap_or(DEFAULT_PORT);
    let out = out_override
        .clone()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DIST));

    match cmd_name {
        "build" => Subcommand::Build { release, selftest },
        "build-guest" => Subcommand::BuildGuest,
        "run" => Subcommand::Run {
            release,
            selftest,
            no_guest_build,
            allow_shutdown,
            port,
            guest_ip,
            guest_gw,
            guest_port,
            assets,
        },
        "bench" => Subcommand::Bench {
            selftest,
            no_guest_build,
            port,
            requests,
            concurrency,
            assets,
        },
        "package" => Subcommand::Package {
            selftest,
            no_guest_build,
            guest_ip,
            guest_gw,
            guest_port,
            out,
            assets,
        },
        "test-guard-page" => Subcommand::TestGuardPage { assets },
        "test-wx" => Subcommand::TestWx { assets },
        "test-idle" => Subcommand::TestIdle { port, assets },
        "test-config" => Subcommand::TestConfig { assets },
        "test-shutdown" => Subcommand::TestShutdown { port, assets },
        "test-timeouts" => Subcommand::TestTimeouts { port, assets },
        "invoke" => Subcommand::Invoke {
            fn_name,
            list,
            data,
            query,
            no_build,
            verbose,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        },
        "test-invoke" => Subcommand::TestInvoke {
            no_build,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        },
        "serve-ephemeral" => Subcommand::ServeEphemeral {
            port,
            no_build,
            verbose,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
            warm_pool,
            auth_token,
            max_concurrency,
        },
        "test-gateway" => Subcommand::TestGateway {
            no_build,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        },
        "test-sandbox" => Subcommand::TestSandbox {
            no_build,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        },
        "snapshot-create" => Subcommand::SnapshotCreate {
            out: out_override.unwrap_or_else(|| PathBuf::from(DEFAULT_SNAPSHOT_DIR)),
            tap,
            guest_ip: guest_ip.unwrap_or_else(|| DEFAULT_FC_IP.to_string()),
            guest_gw: guest_gw.unwrap_or_else(|| DEFAULT_FC_GW.to_string()),
            port: port_override.unwrap_or(DEFAULT_FC_PORT),
            no_build,
            assets,
            firecracker_bin,
        },
        "test-snapshot" => Subcommand::TestSnapshot {
            dir: dir_override.unwrap_or_else(|| PathBuf::from(DEFAULT_SNAPSHOT_DIR)),
            tap,
            guest_ip: guest_ip.unwrap_or_else(|| DEFAULT_FC_IP.to_string()),
            guest_gw: guest_gw.unwrap_or_else(|| DEFAULT_FC_GW.to_string()),
            port: port_override.unwrap_or(DEFAULT_FC_PORT),
            no_build,
            assets,
            firecracker_bin,
        },
        _ => unreachable!(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = parse_cli(args);
    let root = repo_root();

    match cmd {
        Subcommand::Build { release, selftest } => {
            let features: &[&str] = if selftest { &["selftest"] } else { &[] };
            let _ = build_kernel(&root, release, features);
        }
        Subcommand::BuildGuest => {
            let _ = build_wasm_guest(&root);
        }
        Subcommand::Run {
            release,
            selftest,
            no_guest_build,
            allow_shutdown,
            port,
            guest_ip,
            guest_gw,
            guest_port,
            assets,
        } => {
            if !no_guest_build {
                let _ = build_wasm_guest(&root);
            }
            let features: &[&str] = if selftest { &["selftest"] } else { &[] };
            let (kernel_elf, _) = build_kernel(&root, release, features);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            pack_initfs(&assets_dir, &initfs_img);
            let custom_net =
                if guest_ip.is_some() || guest_gw.is_some() || guest_port.is_some() {
                    let mut spec = NetworkSpec::qemu_default();
                    spec.apply_overrides(
                        guest_ip.as_deref(),
                        guest_gw.as_deref(),
                        guest_port,
                    );
                    Some(spec)
                } else {
                    None
                };
            run_interactive(&kernel_elf, &initfs_img, port, allow_shutdown, custom_net.as_ref());
        }
        Subcommand::Bench {
            selftest,
            no_guest_build,
            port,
            requests,
            concurrency,
            assets,
        } => {
            if !no_guest_build {
                let _ = build_wasm_guest(&root);
            }
            let features: &[&str] = if selftest { &["selftest"] } else { &[] };
            let (kernel_elf, elf_bytes) = build_kernel(&root, true, features);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            let manifest = pack_initfs(&assets_dir, &initfs_img);
            run_benchmark(
                &kernel_elf,
                elf_bytes,
                &initfs_img,
                port,
                requests,
                concurrency,
                manifest.len(),
                selftest,
            );
        }
        Subcommand::Package {
            selftest,
            no_guest_build,
            guest_ip,
            guest_gw,
            guest_port,
            out,
            assets,
        } => {
            if !no_guest_build {
                let _ = build_wasm_guest(&root);
            }
            let out_dir = resolve_path(&root, &out);
            let assets_dir = resolve_path(&root, &assets);
            let mut spec = NetworkSpec::firecracker_default();
            spec.apply_overrides(guest_ip.as_deref(), guest_gw.as_deref(), guest_port);
            package_bundle(&root, &out_dir, &assets_dir, selftest, &spec);
        }
        Subcommand::TestGuardPage { assets } => {
            let (kernel_elf, _) = build_kernel(&root, true, &["guard-page-test"]);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            pack_initfs(&assets_dir, &initfs_img);
            run_guard_page_test(&kernel_elf, &initfs_img);
        }
        Subcommand::TestWx { assets } => {
            let (kernel_elf, _) = build_kernel(&root, true, &["wx-test"]);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            pack_initfs(&assets_dir, &initfs_img);
            run_wx_test(&kernel_elf, &initfs_img);
        }
        Subcommand::TestIdle { port, assets } => {
            let _ = build_wasm_guest(&root);
            let (kernel_elf, elf_bytes) = build_kernel(&root, true, &[]);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            pack_initfs(&assets_dir, &initfs_img);
            run_idle_test(&kernel_elf, elf_bytes, &initfs_img, port);
        }
        Subcommand::TestConfig { assets } => {
            let _ = build_wasm_guest(&root);
            let (kernel_elf, elf_bytes) = build_kernel(&root, true, &[]);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            pack_initfs(&assets_dir, &initfs_img);
            run_config_test(&kernel_elf, elf_bytes, &initfs_img);
        }
        Subcommand::TestShutdown { port, assets } => {
            let _ = build_wasm_guest(&root);
            let (kernel_elf, elf_bytes) = build_kernel(&root, true, &[]);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            pack_initfs(&assets_dir, &initfs_img);
            run_shutdown_test(&root, &kernel_elf, elf_bytes, &initfs_img, port);
        }
        Subcommand::TestTimeouts { port, assets } => {
            let _ = build_wasm_guest(&root);
            let (kernel_elf, elf_bytes) = build_kernel(&root, true, &[]);
            let assets_dir = resolve_path(&root, &assets);
            let initfs_img = root.join("target").join("initfs.img");
            pack_initfs(&assets_dir, &initfs_img);
            run_timeouts_test(&kernel_elf, elf_bytes, &initfs_img, port);
        }
        Subcommand::Invoke {
            fn_name,
            list,
            data,
            query,
            no_build,
            verbose,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        } => {
            let assets_dir = resolve_path(&root, &assets);
            let cfg = EphemeralVmmConfig::from_cli(vmm, tap, guest_ip, guest_gw, firecracker_bin);
            run_invoke(
                &root,
                &assets_dir,
                fn_name,
                list,
                data,
                query,
                no_build,
                verbose,
                &cfg,
            );
        }
        Subcommand::TestInvoke {
            no_build,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        } => {
            let assets_dir = resolve_path(&root, &assets);
            let cfg = EphemeralVmmConfig::from_cli(vmm, tap, guest_ip, guest_gw, firecracker_bin);
            run_invoke_test(&root, &assets_dir, no_build, &cfg);
        }
        Subcommand::ServeEphemeral {
            port,
            no_build,
            verbose,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
            warm_pool,
            auth_token,
            max_concurrency,
        } => {
            let assets_dir = resolve_path(&root, &assets);
            let cfg = EphemeralVmmConfig::from_cli(vmm, tap, guest_ip, guest_gw, firecracker_bin);
            let effective_auth = auth_token.or_else(|| {
                std::env::var("EMBER_AUTH_TOKEN")
                    .ok()
                    .filter(|v| !v.is_empty())
            });
            run_serve_ephemeral(
                &root,
                &assets_dir,
                port,
                no_build,
                verbose,
                &cfg,
                warm_pool,
                effective_auth,
                max_concurrency,
            );
        }
        Subcommand::TestGateway {
            no_build,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        } => {
            let assets_dir = resolve_path(&root, &assets);
            let cfg = EphemeralVmmConfig::from_cli(vmm, tap, guest_ip, guest_gw, firecracker_bin);
            run_gateway_test(&root, &assets_dir, no_build, &cfg);
        }
        Subcommand::TestSandbox {
            no_build,
            assets,
            vmm,
            tap,
            guest_ip,
            guest_gw,
            firecracker_bin,
        } => {
            let assets_dir = resolve_path(&root, &assets);
            let cfg = EphemeralVmmConfig::from_cli(vmm, tap, guest_ip, guest_gw, firecracker_bin);
            run_sandbox_test(&root, &assets_dir, no_build, &cfg);
        }
        Subcommand::SnapshotCreate {
            out,
            tap,
            guest_ip,
            guest_gw,
            port,
            no_build,
            assets,
            firecracker_bin,
        } => {
            let cfg = SnapshotRunConfig {
                dir: resolve_path(&root, &out),
                tap,
                guest_ip,
                guest_gw,
                port,
                no_build,
                assets_dir: resolve_path(&root, &assets),
                firecracker_bin,
            };
            run_snapshot_create(&root, &cfg);
        }
        Subcommand::TestSnapshot {
            dir,
            tap,
            guest_ip,
            guest_gw,
            port,
            no_build,
            assets,
            firecracker_bin,
        } => {
            let cfg = SnapshotRunConfig {
                dir: resolve_path(&root, &dir),
                tap,
                guest_ip,
                guest_gw,
                port,
                no_build,
                assets_dir: resolve_path(&root, &assets),
                firecracker_bin,
            };
            run_snapshot_test(&root, &cfg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_firecracker_api_responses() {
        let r204 = decode_http_response_bytes(
            b"HTTP/1.1 204 No Content\r\nServer: Firecracker API\r\nConnection: keep-alive\r\n\r\n",
        )
        .unwrap();
        assert_eq!(r204, (204, String::new()));

        let r200 = decode_http_response_bytes(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\n\r\n{\"id\":\"ember\"}",
        )
        .unwrap();
        assert_eq!(r200, (200, "{\"id\":\"ember\"}".to_string()));

        let r400 = decode_http_response_bytes(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 28\r\n\r\n{\"fault_message\":\"bad json\"}",
        )
        .unwrap();
        assert_eq!(r400, (400, "{\"fault_message\":\"bad json\"}".to_string()));
    }

    #[test]
    fn formats_snapshot_json_payloads() {
        let create_json = format_snapshot_create_payload("/tmp/snap/vmstate.snap", "/tmp/snap/mem.snap");
        assert_eq!(
            create_json,
            "{\"snapshot_type\":\"Full\",\"snapshot_path\":\"/tmp/snap/vmstate.snap\",\"mem_file_path\":\"/tmp/snap/mem.snap\"}"
        );

        let load_json =
            format_snapshot_load_payload("/tmp/snap/vmstate.snap", "/tmp/snap/mem.snap", true);
        assert_eq!(
            load_json,
            "{\"snapshot_path\":\"/tmp/snap/vmstate.snap\",\"mem_backend\":{\"backend_path\":\"/tmp/snap/mem.snap\",\"backend_type\":\"File\"},\"resume_vm\":true}"
        );
    }

    #[test]
    fn parses_snapshot_cli_subcommands() {
        let def_create = parse_cli_args(vec!["snapshot-create".into()]);
        assert_eq!(
            def_create,
            Subcommand::SnapshotCreate {
                out: PathBuf::from("dist/snapshot"),
                tap: "tap0".into(),
                guest_ip: "172.16.0.2".into(),
                guest_gw: "172.16.0.1".into(),
                port: 80,
                no_build: false,
                assets: PathBuf::from("assets"),
                firecracker_bin: None,
            }
        );

        let custom_create = parse_cli_args(vec![
            "snapshot-create".into(),
            "--out".into(),
            "tmp/snap".into(),
            "--tap".into(),
            "tap1".into(),
            "--ip".into(),
            "172.16.1.2".into(),
            "--gw".into(),
            "172.16.1.1".into(),
            "--port".into(),
            "8081".into(),
            "--no-build".into(),
        ]);
        assert_eq!(
            custom_create,
            Subcommand::SnapshotCreate {
                out: PathBuf::from("tmp/snap"),
                tap: "tap1".into(),
                guest_ip: "172.16.1.2".into(),
                guest_gw: "172.16.1.1".into(),
                port: 8081,
                no_build: true,
                assets: PathBuf::from("assets"),
                firecracker_bin: None,
            }
        );

        let custom_test = parse_cli_args(vec![
            "test-snapshot".into(),
            "--dir".into(),
            "tmp/snap".into(),
            "--no-build".into(),
        ]);
        assert_eq!(
            custom_test,
            Subcommand::TestSnapshot {
                dir: PathBuf::from("tmp/snap"),
                tap: "tap0".into(),
                guest_ip: "172.16.0.2".into(),
                guest_gw: "172.16.0.1".into(),
                port: 80,
                no_build: true,
                assets: PathBuf::from("assets"),
                firecracker_bin: None,
            }
        );
    }

    #[test]
    fn packs_single_wasm_initfs_with_only_user_wasm() {
        let img_path = std::env::temp_dir().join(format!(
            "ember-unit-single-initfs-{}.img",
            std::process::id()
        ));
        let _guard = TempFileGuard(img_path.clone());
        let wasm_sample = b"\x00asm\x01\x00\x00\x00\x01\x02\x03\x04";
        pack_single_wasm_initfs(wasm_sample, &img_path).unwrap();

        let raw = fs::read(&img_path).unwrap();
        assert_eq!(&raw[0..8], EMBERFS_MAGIC);
        assert_eq!(read_u32_le(&raw[8..12]), EMBERFS_VERSION);
        assert_eq!(read_u32_le(&raw[12..16]), 1);
        assert_eq!(read_u32_le(&raw[16..20]) as usize, raw.len());
        assert_eq!(raw.len() % SECTOR_SIZE, 0);

        let entry0 = &raw[SECTOR_SIZE..SECTOR_SIZE + DIR_ENTRY_SIZE];
        let mut expected_name = [0u8; DIR_NAME_LEN];
        expected_name[..9].copy_from_slice(b"user.wasm");
        assert_eq!(&entry0[0..DIR_NAME_LEN], &expected_name);
        assert_eq!(read_u32_le(&entry0[48..52]) as usize, DATA_START_OFFSET);
        assert_eq!(read_u32_le(&entry0[52..56]) as usize, wasm_sample.len());
        assert_eq!(&raw[DATA_START_OFFSET..DATA_START_OFFSET + wasm_sample.len()], wasm_sample);

        // Second directory entry slot must remain completely zeroed (no host asset leakage).
        let entry1 = &raw[SECTOR_SIZE + DIR_ENTRY_SIZE..SECTOR_SIZE + 2 * DIR_ENTRY_SIZE];
        assert!(entry1.iter().all(|&b| b == 0));
    }

    #[test]
    fn validates_dynamic_wasm_upload_payloads() {
        let empty = validate_dynamic_wasm_upload(b"").unwrap_err();
        assert_eq!(empty.status, 400);
        assert!(empty.body_json.contains("empty_wasm_payload"));

        let bad_magic = validate_dynamic_wasm_upload(b"not a wasm module").unwrap_err();
        assert_eq!(bad_magic.status, 400);
        assert!(bad_magic.body_json.contains("invalid_wasm_magic"));

        let short_magic = validate_dynamic_wasm_upload(b"\x00asm\x01\x00\x00").unwrap_err();
        assert_eq!(short_magic.status, 400);
        assert!(short_magic.body_json.contains("invalid_wasm_magic"));

        let mut oversized = vec![0u8; MAX_DYNAMIC_WASM_BYTES + 1];
        oversized[..8].copy_from_slice(WASM_MAGIC_HEADER);
        let too_large = validate_dynamic_wasm_upload(&oversized).unwrap_err();
        assert_eq!(too_large.status, 413);
        assert!(too_large.body_json.contains("wasm_payload_too_large"));
        assert!(too_large.body_json.contains("524288"));

        assert!(validate_dynamic_wasm_upload(WASM_MAGIC_HEADER).is_ok());
        assert!(validate_dynamic_wasm_upload(&oversized[..MAX_DYNAMIC_WASM_BYTES]).is_ok());
    }

    #[test]
    fn verifies_bearer_auth_and_phase16_cli_parsing() {
        assert_eq!(extract_bearer_token("Bearer secret123"), Some("secret123"));
        assert_eq!(extract_bearer_token("bearer secret123"), Some("secret123"));
        assert_eq!(extract_bearer_token("Basic secret123"), None);
        assert_eq!(extract_bearer_token("Bearer   "), None);

        assert!(is_authorized(Some("Bearer tok"), Some("tok")));
        assert!(!is_authorized(Some("Bearer wrong"), Some("tok")));
        assert!(!is_authorized(None, Some("tok")));
        assert!(is_authorized(None, None));

        assert_eq!(
            build_dynamic_user_dispatch(Some("payload"), ""),
            ("POST", "/fn/user".to_string(), &b"payload"[..])
        );
        assert_eq!(
            build_dynamic_user_dispatch(None, "a=1&b=2"),
            ("GET", "/fn/user?a=1&b=2".to_string(), &b""[..])
        );
        assert_eq!(
            build_dynamic_user_dispatch(None, ""),
            ("POST", "/fn/user".to_string(), &b""[..])
        );

        let guard = AtomicUsize::new(0);
        let g1 = InFlightGuard::try_acquire(&guard, 2).expect("slot 1");
        let g2 = InFlightGuard::try_acquire(&guard, 2).expect("slot 2");
        assert!(InFlightGuard::try_acquire(&guard, 2).is_none());
        drop(g1);
        let _g3 = InFlightGuard::try_acquire(&guard, 2).expect("reclaimed slot");
        drop(g2);

        let gw_cmd = parse_cli_args(vec![
            "serve-ephemeral".into(),
            "--warm-pool".into(),
            "2".into(),
            "--auth-token".into(),
            "secret".into(),
            "--max-concurrency".into(),
            "3".into(),
        ]);
        assert_eq!(
            gw_cmd,
            Subcommand::ServeEphemeral {
                port: 8080,
                no_build: false,
                verbose: false,
                assets: PathBuf::from("assets"),
                vmm: VmmBackend::Qemu,
                tap: "tap0".into(),
                guest_ip: None,
                guest_gw: None,
                firecracker_bin: None,
                warm_pool: 2,
                auth_token: Some("secret".into()),
                max_concurrency: Some(3),
            }
        );

        let sb_cmd = parse_cli_args(vec![
            "test-sandbox".into(),
            "--vmm".into(),
            "firecracker".into(),
            "--tap".into(),
            "tap1".into(),
            "--no-build".into(),
        ]);
        assert_eq!(
            sb_cmd,
            Subcommand::TestSandbox {
                no_build: true,
                assets: PathBuf::from("assets"),
                vmm: VmmBackend::Firecracker,
                tap: "tap1".into(),
                guest_ip: None,
                guest_gw: None,
                firecracker_bin: None,
            }
        );
    }
}
