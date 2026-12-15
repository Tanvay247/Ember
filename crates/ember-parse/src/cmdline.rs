/// Origin of the active runtime network/HTTP configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigSource {
    Default,
    Cmdline,
}

impl ConfigSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            ConfigSource::Default => "default",
            ConfigSource::Cmdline => "cmdline",
        }
    }
}

/// Runtime network and HTTP listener configuration resolved at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub ipv4: [u8; 4],
    pub prefix_len: u8,
    pub gateway: [u8; 4],
    pub http_port: u16,
    pub http_timeout_ms: u64,
    pub reboot_on_reset: bool,
    pub panic_reboot: bool,
    pub allow_shutdown: bool,
    pub source: ConfigSource,
}

impl RuntimeConfig {
    pub const fn default_config() -> Self {
        Self {
            ipv4: [10, 0, 2, 15],
            prefix_len: 24,
            gateway: [10, 0, 2, 2],
            http_port: 80,
            http_timeout_ms: 2000,
            reboot_on_reset: true,
            panic_reboot: false,
            allow_shutdown: false,
            source: ConfigSource::Default,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmdlineWarn<'a> {
    pub key: &'static str,
    pub value: &'a str,
}

/// Parsed VirtIO-MMIO device descriptor from the kernel command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtioMmioDeviceInfo {
    pub base: u64,
    pub size: usize,
    pub irq: u32,
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut parts = s.split('.');
    let p0 = parts.next()?;
    let p1 = parts.next()?;
    let p2 = parts.next()?;
    let p3 = parts.next()?;
    if parts.next().is_some()
        || !is_ascii_digits(p0)
        || !is_ascii_digits(p1)
        || !is_ascii_digits(p2)
        || !is_ascii_digits(p3)
    {
        return None;
    }
    Some([
        p0.parse::<u8>().ok()?,
        p1.parse::<u8>().ok()?,
        p2.parse::<u8>().ok()?,
        p3.parse::<u8>().ok()?,
    ])
}

pub fn parse_cidr(s: &str) -> Option<([u8; 4], Option<u8>)> {
    if let Some((ip_str, prefix_str)) = s.split_once('/') {
        let ip = parse_ipv4(ip_str)?;
        if !is_ascii_digits(prefix_str) {
            return None;
        }
        let prefix = prefix_str.parse::<u8>().ok()?;
        if !(1..=32).contains(&prefix) {
            return None;
        }
        Some((ip, Some(prefix)))
    } else {
        Some((parse_ipv4(s)?, None))
    }
}

pub fn netmask_to_prefix(mask: [u8; 4]) -> Option<u8> {
    let bits = u32::from_be_bytes(mask);
    let ones = bits.leading_ones();
    if ones == 0 {
        return None;
    }
    let expected = if ones == 32 {
        !0u32
    } else {
        !0u32 << (32 - ones)
    };
    if bits == expected {
        Some(ones as u8)
    } else {
        None
    }
}

fn apply_kernel_ip_param<'a, F>(
    spec: &'a str,
    cfg: &mut RuntimeConfig,
    overridden: &mut bool,
    warn: &mut F,
) where
    F: FnMut(CmdlineWarn<'a>),
{
    let mut fields = spec.split(':');
    let client_ip = fields.next().unwrap_or("");
    let _server_ip = fields.next();
    let gw_ip = fields.next().unwrap_or("");
    let netmask = fields.next().unwrap_or("");

    if !client_ip.is_empty() {
        if let Some((ip, prefix)) = parse_cidr(client_ip) {
            cfg.ipv4 = ip;
            if let Some(p) = prefix {
                cfg.prefix_len = p;
            }
            *overridden = true;
        } else {
            warn(CmdlineWarn {
                key: "ip= client address",
                value: client_ip,
            });
        }
    }

    if !gw_ip.is_empty() {
        if let Some(gw) = parse_ipv4(gw_ip) {
            cfg.gateway = gw;
            *overridden = true;
        } else {
            warn(CmdlineWarn {
                key: "ip= gateway",
                value: gw_ip,
            });
        }
    }

    if !netmask.is_empty() {
        if let Some(prefix) = parse_ipv4(netmask).and_then(netmask_to_prefix) {
            cfg.prefix_len = prefix;
            *overridden = true;
        } else {
            warn(CmdlineWarn {
                key: "ip= netmask",
                value: netmask,
            });
        }
    }
}

/// Parses Firecracker/Linux `ip=` and `ember.*` overrides from `cmdline`, reporting invalid tokens to `warn`.
pub fn parse_from_cmdline_with_warn<'a, F>(cmdline: &'a str, warn: &mut F) -> RuntimeConfig
where
    F: FnMut(CmdlineWarn<'a>),
{
    let mut cfg = RuntimeConfig::default_config();
    let mut overridden = false;

    for token in cmdline.split_ascii_whitespace() {
        if let Some(spec) = token.strip_prefix("ip=") {
            apply_kernel_ip_param(spec, &mut cfg, &mut overridden, warn);
        } else if let Some(spec) = token.strip_prefix("ember.ip=") {
            if let Some((ip, prefix)) = parse_cidr(spec) {
                cfg.ipv4 = ip;
                if let Some(p) = prefix {
                    cfg.prefix_len = p;
                }
                overridden = true;
            } else {
                warn(CmdlineWarn {
                    key: "ember.ip=",
                    value: spec,
                });
            }
        } else if let Some(spec) = token.strip_prefix("ember.gw=") {
            if let Some(gw) = parse_ipv4(spec) {
                cfg.gateway = gw;
                overridden = true;
            } else {
                warn(CmdlineWarn {
                    key: "ember.gw=",
                    value: spec,
                });
            }
        } else if let Some(spec) = token.strip_prefix("ember.port=") {
            match is_ascii_digits(spec).then(|| spec.parse::<u16>()).transpose() {
                Ok(Some(port)) if port > 0 => {
                    cfg.http_port = port;
                    overridden = true;
                }
                _ => warn(CmdlineWarn {
                    key: "ember.port=",
                    value: spec,
                }),
            }
        } else if let Some(val) = token.strip_prefix("reboot=") {
            cfg.reboot_on_reset = matches!(val, "k" | "t");
            overridden = true;
        } else if let Some(val) = token.strip_prefix("panic=") {
            match val.parse::<i32>() {
                Ok(timeout) => {
                    cfg.panic_reboot = timeout > 0;
                    overridden = true;
                }
                Err(_) => warn(CmdlineWarn {
                    key: "panic=",
                    value: val,
                }),
            }
        } else if let Some(val) = token.strip_prefix("ember.http_timeout_ms=") {
            match is_ascii_digits(val).then(|| val.parse::<u64>()).transpose() {
                Ok(Some(ms)) => {
                    cfg.http_timeout_ms = ms.clamp(100, 30_000);
                    overridden = true;
                }
                _ => warn(CmdlineWarn {
                    key: "ember.http_timeout_ms=",
                    value: val,
                }),
            }
        } else if let Some(val) = token.strip_prefix("ember.shutdown=") {
            match val {
                "1" | "true" => {
                    cfg.allow_shutdown = true;
                    overridden = true;
                }
                "0" | "false" => {
                    cfg.allow_shutdown = false;
                    overridden = true;
                }
                _ => warn(CmdlineWarn {
                    key: "ember.shutdown=",
                    value: val,
                }),
            }
        }
    }

    if overridden {
        cfg.source = ConfigSource::Cmdline;
    }
    cfg
}

/// Parses `ip=` and `ember.*` overrides from the PVH boot command line.
pub fn parse_from_cmdline(cmdline: &str) -> RuntimeConfig {
    parse_from_cmdline_with_warn(cmdline, &mut |_| {})
}

pub fn parse_virtio_size(s: &str) -> Option<usize> {
    if let Some(num) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        is_ascii_digits(num)
            .then(|| num.parse::<usize>().ok()?.checked_mul(1024))
            .flatten()
    } else if let Some(num) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        is_ascii_digits(num)
            .then(|| num.parse::<usize>().ok()?.checked_mul(1024 * 1024))
            .flatten()
    } else if is_ascii_digits(s) {
        s.parse::<usize>().ok()
    } else {
        None
    }
}

pub fn parse_virtio_addr(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u64::from_str_radix(hex, 16).ok()
    } else if is_ascii_digits(s) {
        s.parse::<u64>().ok()
    } else {
        None
    }
}

/// Parses a single `virtio_mmio.device=<size>@<base>:<irq>[:<id>]` cmdline token.
pub fn parse_virtio_device_token(token: &str) -> Option<VirtioMmioDeviceInfo> {
    let spec = token.strip_prefix("virtio_mmio.device=")?;
    let (size_str, rest) = spec.split_once('@')?;
    let (base_str, irq_rest) = rest.split_once(':')?;
    let irq_str = irq_rest.split(':').next()?;
    if !is_ascii_digits(irq_str) {
        return None;
    }
    Some(VirtioMmioDeviceInfo {
        base: parse_virtio_addr(base_str)?,
        size: parse_virtio_size(size_str)?,
        irq: irq_str.parse::<u32>().ok()?,
    })
}

/// Iterates over all valid `virtio_mmio.device=` entries in `cmdline`.
pub fn parse_cmdline_devices_iter(
    cmdline: &str,
) -> impl Iterator<Item = VirtioMmioDeviceInfo> + '_ {
    cmdline
        .split_ascii_whitespace()
        .filter_map(parse_virtio_device_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_firecracker_and_qemu_cmdlines() {
        let fc = parse_from_cmdline(
            "console=ttyS0 reboot=k panic=1 ip=172.16.0.2::172.16.0.1:255.255.255.0::eth0:off ember.port=8088 ember.shutdown=1 ember.http_timeout_ms=5000",
        );
        assert_eq!(fc.ipv4, [172, 16, 0, 2]);
        assert_eq!(fc.prefix_len, 24);
        assert_eq!(fc.gateway, [172, 16, 0, 1]);
        assert_eq!(fc.http_port, 8088);
        assert!(fc.allow_shutdown);
        assert!(fc.panic_reboot);
        assert!(fc.reboot_on_reset);
        assert_eq!(fc.http_timeout_ms, 5000);
        assert_eq!(fc.source, ConfigSource::Cmdline);

        let devs: Vec<_> = parse_cmdline_devices_iter(
            "virtio_mmio.device=4K@0xc0001000:5 virtio_mmio.device=512@0xfeb00e00:12:blk0",
        )
        .collect();
        assert_eq!(
            devs,
            vec![
                VirtioMmioDeviceInfo {
                    base: 0xc000_1000,
                    size: 4096,
                    irq: 5
                },
                VirtioMmioDeviceInfo {
                    base: 0xfeb0_0e00,
                    size: 512,
                    irq: 12
                },
            ]
        );
    }

    #[test]
    fn ignores_invalid_cmdline_and_virtio_values_without_panicking() {
        let mut warns = Vec::new();
        let cfg = parse_from_cmdline_with_warn(
            "ip=999.0.0.1::+1.2.3.4:255.0.255.0 ember.ip=10.0.0.1/0 ember.port=0 panic=-1 ember.shutdown=maybe ember.http_timeout_ms=5",
            &mut |w| warns.push((w.key, w.value)),
        );
        assert_eq!(cfg.ipv4, [10, 0, 2, 15]);
        assert_eq!(cfg.http_port, 80);
        assert_eq!(cfg.http_timeout_ms, 100);
        assert!(!cfg.panic_reboot);
        assert!(warns.len() >= 5);

        let devs: Vec<_> = parse_cmdline_devices_iter(
            "virtio_mmio.device=18446744073709551615K@0x1000:5 virtio_mmio.device=4K@0x+1000:5 virtio_mmio.device=4K@0x1000:+5 virtio_mmio.device=bad",
        )
        .collect();
        assert!(devs.is_empty());
    }
}
