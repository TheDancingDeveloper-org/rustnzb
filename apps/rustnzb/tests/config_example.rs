//! `config.example.toml` must stay a valid, strictly parsed configuration.
//!
//! This lives here, not in `nzb-core`, because the example belongs to the app
//! and the exported `nzb-core` crate must not read files outside its own dir.

use std::path::Path;

use nzb_web::nzb_core::config::AppConfig;

#[test]
fn example_config_parses_strictly_and_validates() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
    let config = AppConfig::read(&path).unwrap_or_else(|e| panic!("{e:#}"));
    assert!(config.validate().is_empty(), "{:?}", config.validate());
}
