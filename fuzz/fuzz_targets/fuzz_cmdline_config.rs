#![no_main]

use ember_parse::cmdline::{parse_cmdline_devices_iter, parse_from_cmdline};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(exact) = core::str::from_utf8(data) {
        let cfg = parse_from_cmdline(exact);
        assert!((1..=32).contains(&cfg.prefix_len));
        assert!((100..=30_000).contains(&cfg.http_timeout_ms));
        let _count = parse_cmdline_devices_iter(exact).count();
    }

    let lossy = String::from_utf8_lossy(data);
    let cfg = parse_from_cmdline(&lossy);
    assert!((1..=32).contains(&cfg.prefix_len));
    assert!((100..=30_000).contains(&cfg.http_timeout_ms));
    let _count = parse_cmdline_devices_iter(&lossy).count();
});
