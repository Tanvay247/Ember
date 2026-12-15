use spin::Once;

use crate::println;

pub use ember_parse::cmdline::RuntimeConfig;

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

/// Parses Firecracker/Linux `ip=` and `ember.*` overrides from the PVH boot command line.
pub fn parse_from_cmdline(cmdline: &str) -> RuntimeConfig {
    ember_parse::cmdline::parse_from_cmdline_with_warn(cmdline, &mut |warn| {
        println!("[CFG] WARN: ignoring invalid {} '{}'", warn.key, warn.value);
    })
}
