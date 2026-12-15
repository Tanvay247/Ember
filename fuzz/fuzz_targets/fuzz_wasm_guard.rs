#![no_main]

use ember_parse::wasm::{
    extract_wasm_fn_name, has_valid_wasm_header, is_wasm_asset_path, query_param,
    validate_asset_read_path, AssetPathError,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = has_valid_wasm_header(data);

    let lossy = String::from_utf8_lossy(data);
    let _ = extract_wasm_fn_name(&lossy);
    let (q, key) = lossy.split_once('|').unwrap_or((lossy.as_ref(), "asset"));
    let _ = query_param(q, key);

    let bytes = lossy.as_bytes();
    if bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b".wasm") {
        assert!(is_wasm_asset_path(&lossy));
        assert!(matches!(
            validate_asset_read_path(&lossy),
            Err(AssetPathError::WasmForbidden | AssetPathError::InvalidPath)
        ));
    } else {
        let _ = is_wasm_asset_path(&lossy);
        let _ = validate_asset_read_path(&lossy);
    }

    // Explicitly verify mixed-case `.wasm` exfiltration attempts are always blocked.
    let forced_wasm = format!("/{}.WAsM", lossy.as_ref());
    assert!(is_wasm_asset_path(&forced_wasm));
    assert_eq!(
        validate_asset_read_path(&forced_wasm),
        Err(AssetPathError::WasmForbidden)
    );
});
