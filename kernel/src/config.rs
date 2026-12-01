use spin::Once;

use crate::println;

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
#[derive(Clone, Copy, Debug)]
pub struct RuntimeConfig {
    pub ipv4: [u8; 4],
    pub prefix_len: u8,
    pub gateway: [u8; 4],
    pub http_port: u16,
    pub reboot_on_reset: bool,
    pub panic_reboot: bool,
    pub allow_shutdown: bool,
    pub debug_net: bool,
    pub source: ConfigSource,
}

impl RuntimeConfig {
    pub const fn default_config() -> Self {
        Self {
            ipv4: [10, 0, 2, 15],
            prefix_len: 24,
            gateway: [10, 0, 2, 2],
            http_port: 80,
            reboot_on_reset: true,
            panic_reboot: false,
            allow_shutdown: false,
            debug_net: false,
            source: ConfigSource::Default,
        }
    }
}

static DEFAULT_CONFIG: RuntimeConfig = RuntimeConfig::default_config();
static RUNTIME_CONFIG: Once<RuntimeConfig> = Once::new();

/// Stores the parsed boot configuration globally for `net` and `http`.
pub fn init(cfg: RuntimeConfig) {
    RUNTIME_CONFIG.call_once(|| cfg);
}

/// Returns the active runtime configuration, falling back to `DEFAULT_CONFIG` if uninitialized.
pub fn get() -> RuntimeConfig {
    *RUNTIME_CONFIG.get().unwrap_or(&DEFAULT_CONFIG)
}

/// Returns `Some(RuntimeConfig)` once `config::init` has run, or `None` during very early boot.
pub fn try_get() -> Option<RuntimeConfig> {
    RUNTIME_CONFIG.get().copied()
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut parts = s.split('.');
    let a = parts.next()?.parse::<u8>().ok()?;
    let b = parts.next()?.parse::<u8>().ok()?;
    let c = parts.next()?.parse::<u8>().ok()?;
    let d = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some([a, b, c, d])
}

fn parse_cidr(s: &str) -> Option<([u8; 4], Option<u8>)> {
    if let Some((ip_str, prefix_str)) = s.split_once('/') {
        let ip = parse_ipv4(ip_str)?;
        let prefix = prefix_str.parse::<u8>().ok()?;
        if !(1..=32).contains(&prefix) {
            return None;
        }
        Some((ip, Some(prefix)))
    } else {
        Some((parse_ipv4(s)?, None))
    }
}

fn netmask_to_prefix(mask: [u8; 4]) -> Option<u8> {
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

fn apply_kernel_ip_param(spec: &str, cfg: &mut RuntimeConfig, overridden: &mut bool) {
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
            println!("[CFG] WARN: ignoring invalid ip= client address '{}'", client_ip);
        }
    }

    if !gw_ip.is_empty() {
        if let Some(gw) = parse_ipv4(gw_ip) {
            cfg.gateway = gw;
            *overridden = true;
        } else {
            println!("[CFG] WARN: ignoring invalid ip= gateway '{}'", gw_ip);
        }
    }

    if !netmask.is_empty() {
        if let Some(prefix) = parse_ipv4(netmask).and_then(netmask_to_prefix) {
            cfg.prefix_len = prefix;
            *overridden = true;
        } else {
            println!("[CFG] WARN: ignoring invalid ip= netmask '{}'", netmask);
        }
    }
}

/// Parses Firecracker/Linux `ip=` and `ember.*` overrides from the PVH boot command line.
pub fn parse_from_cmdline(cmdline: &str) -> RuntimeConfig {
    let mut cfg = RuntimeConfig::default_config();
    let mut overridden = false;

    for token in cmdline.split_ascii_whitespace() {
        if let Some(spec) = token.strip_prefix("ip=") {
            apply_kernel_ip_param(spec, &mut cfg, &mut overridden);
        } else if let Some(spec) = token.strip_prefix("ember.ip=") {
            if let Some((ip, prefix)) = parse_cidr(spec) {
                cfg.ipv4 = ip;
                if let Some(p) = prefix {
                    cfg.prefix_len = p;
                }
                overridden = true;
            } else {
                println!("[CFG] WARN: ignoring invalid ember.ip='{}'", spec);
            }
        } else if let Some(spec) = token.strip_prefix("ember.gw=") {
            if let Some(gw) = parse_ipv4(spec) {
                cfg.gateway = gw;
                overridden = true;
            } else {
                println!("[CFG] WARN: ignoring invalid ember.gw='{}'", spec);
            }
        } else if let Some(spec) = token.strip_prefix("ember.port=") {
            match spec.parse::<u16>() {
                Ok(port) if port > 0 => {
                    cfg.http_port = port;
                    overridden = true;
                }
                _ => {
                    println!("[CFG] WARN: ignoring invalid ember.port='{}'", spec);
                }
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
                Err(_) => {
                    println!("[CFG] WARN: ignoring invalid panic='{}'", val);
                }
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
                _ => {
                    println!("[CFG] WARN: ignoring invalid ember.shutdown='{}'", val);
                }
            }
        } else if let Some(val) = token.strip_prefix("ember.debug_net=") {
            match val {
                "1" | "true" => {
                    cfg.debug_net = true;
                    overridden = true;
                }
                "0" | "false" => {
                    cfg.debug_net = false;
                    overridden = true;
                }
                _ => {
                    println!("[CFG] WARN: ignoring invalid ember.debug_net='{}'", val);
                }
            }
        }
    }

    if overridden {
        cfg.source = ConfigSource::Cmdline;
    }
    cfg
}
