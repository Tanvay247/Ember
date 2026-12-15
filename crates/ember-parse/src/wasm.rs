pub const WASM_HEADER: &[u8; 8] = b"\x00asm\x01\x00\x00\x00";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetPathError {
    InvalidPath,
    WasmForbidden,
}

/// Returns `true` if `bytes` begins with the 8-byte WebAssembly v1 magic header `\0asm\x01\0\0\0`.
pub fn has_valid_wasm_header(bytes: &[u8]) -> bool {
    bytes.len() >= WASM_HEADER.len() && &bytes[..WASM_HEADER.len()] == WASM_HEADER
}

/// Extracts the function name from an `EMBERFS1` path such as `/hash.wasm` or `wasi-echo.wasm`.
pub fn extract_wasm_fn_name(rel_path: &str) -> Option<&str> {
    let rel = rel_path.trim_start_matches('/');
    let stem = rel.strip_suffix(".wasm")?;
    let fn_name = stem.rsplit('/').next().unwrap_or(stem);
    (!fn_name.is_empty()).then_some(fn_name)
}

/// Looks up `key` inside an HTTP URL query string (`a=19&b=23`).
pub fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

/// Returns `true` if `rel_path` ends in `.wasm` (ASCII case-insensitive), ignoring trailing `/` / NUL / whitespace.
pub fn is_wasm_asset_path(rel_path: &str) -> bool {
    let stripped =
        rel_path.trim_end_matches(|c: char| c == '/' || c == '\0' || c.is_ascii_whitespace());
    let bytes = stripped.as_bytes();
    bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b".wasm")
}

/// Validates guest `ember_read_asset` paths, blocking traversal and any `.wasm` read attempts.
pub fn validate_asset_read_path(path: &str) -> Result<&str, AssetPathError> {
    let rel = path.trim_start_matches('/');
    if rel.is_empty() {
        return Err(AssetPathError::InvalidPath);
    }
    if is_wasm_asset_path(rel) {
        return Err(AssetPathError::WasmForbidden);
    }
    if rel.contains('\0')
        || rel.contains('\\')
        || rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(AssetPathError::InvalidPath);
    }
    Ok(rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_wasm_magic_and_function_names() {
        assert!(has_valid_wasm_header(b"\x00asm\x01\x00\x00\x00\x01"));
        assert!(!has_valid_wasm_header(b"\x00asm\x02\x00\x00\x00"));
        assert!(!has_valid_wasm_header(b"\x00asm"));
        assert_eq!(extract_wasm_fn_name("/hash.wasm"), Some("hash"));
        assert_eq!(extract_wasm_fn_name("sub/wasi-echo.wasm"), Some("wasi-echo"));
        assert_eq!(extract_wasm_fn_name("/.wasm"), None);
        assert_eq!(extract_wasm_fn_name("/config.json"), None);
    }

    #[test]
    fn blocks_wasm_exfiltration_and_traversal_variants() {
        assert_eq!(validate_asset_read_path("/config.json"), Ok("config.json"));
        assert_eq!(validate_asset_read_path("about.txt"), Ok("about.txt"));
        assert_eq!(
            validate_asset_read_path("/handler.wasm"),
            Err(AssetPathError::WasmForbidden)
        );
        assert_eq!(
            validate_asset_read_path("WASI-ECHO.WASM"),
            Err(AssetPathError::WasmForbidden)
        );
        assert_eq!(
            validate_asset_read_path("/handler.WaSm/ \0"),
            Err(AssetPathError::WasmForbidden)
        );
        assert_eq!(
            validate_asset_read_path("../handler.wasm"),
            Err(AssetPathError::WasmForbidden)
        );
        assert_eq!(
            validate_asset_read_path("../config.json"),
            Err(AssetPathError::InvalidPath)
        );
        assert_eq!(
            validate_asset_read_path("/foo\\bar"),
            Err(AssetPathError::InvalidPath)
        );
        assert_eq!(validate_asset_read_path("///"), Err(AssetPathError::InvalidPath));
        assert!(is_wasm_asset_path("héllo.WASM"));
    }

    #[test]
    fn extracts_query_parameters() {
        assert_eq!(query_param("a=19&b=23&tag=v11", "tag"), Some("v11"));
        assert_eq!(query_param("empty=&k=v", "empty"), Some(""));
        assert_eq!(query_param("onlykey", "onlykey"), None);
    }
}
