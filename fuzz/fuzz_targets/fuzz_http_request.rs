#![no_main]

use ember_parse::http::{
    find_headers_end, parse_content_length, parse_header_value, parse_http_head,
    parse_request_line, parse_wasm_args, request_wants_close, split_target,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = find_headers_end(data);
    let _ = parse_request_line(data);
    let _ = request_wants_close(data);
    let _ = parse_content_length(data);
    let _ = parse_header_value(data, "content-length");
    let _ = parse_header_value(data, "connection");

    if let Ok(Some(head)) = parse_http_head(data) {
        assert!(head.headers_end >= 4 && head.headers_end <= data.len());
        let (p, q) = split_target(head.raw_target);
        assert_eq!(p, head.path);
        assert_eq!(q, head.query);
        let _ = parse_wasm_args(head.raw_target);
    }

    if let Ok(s) = core::str::from_utf8(data) {
        let _ = parse_wasm_args(s);
    }
});
