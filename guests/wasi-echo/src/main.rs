use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn main() {
    let wall_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::hint::black_box(wall_secs);

    let mut args_count = 0usize;
    let mut arg1 = String::new();
    for arg in std::env::args() {
        if args_count == 1 {
            arg1 = arg;
        }
        args_count += 1;
    }

    let mut stdin_buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin_buf);
    let stdin_bytes = stdin_buf.len();
    let upper = stdin_buf.to_ascii_uppercase();

    println!(
        "{{\"guest\":\"wasi-echo\",\"abi\":\"wasi_snapshot_preview1\",\"args_count\":{},\"arg1\":\"{}\",\"stdin_bytes\":{},\"upper\":\"{}\"}}",
        args_count,
        escape_json(&arg1),
        stdin_bytes,
        escape_json(&upper)
    );
}
