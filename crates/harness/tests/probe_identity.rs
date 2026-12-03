//! The live antigravity probes identify as Mast, and still scrub both the
//! current `MAST_*` and legacy `ZERON_*` environment variables.

#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

fn read(path: &str) -> String {
    std::fs::read_to_string(format!("{}/examples/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn acp_probe_identifies_as_mast() {
    let src = read("antigravity_acp_probe.rs");
    assert!(src.contains(r#""name": "mast-probe""#));
    assert!(!src.contains("zeron-probe"));
    assert!(!src.contains("zeron project"));
}

#[test]
fn schema_probe_scrubs_current_and_legacy_env_prefixes() {
    let src = read("antigravity_mcp_schema_probe.rs");
    assert!(src.contains(r#"starts_with("MAST_")"#));
    assert!(src.contains(r#"starts_with("ZERON_")"#));
}
