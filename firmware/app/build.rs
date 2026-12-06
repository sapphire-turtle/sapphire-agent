//! Reads `cfg.toml` next to this file and hands each setting to the crate as
//! a `RECORDER_CFG_<KEY>` compile-time variable (see `src/config.rs`).
//!
//! Read from the crate directory rather than through toml-cfg, which finds
//! the file from rustc's out dir and so misses it when `CARGO_TARGET_DIR`
//! moves `target/` (needed on Windows for the esp-idf build's long paths).

const KEYS: &[&str] = &[
    "wifi_ssid",
    "wifi_psk",
    "server_url",
    "token",
    "device_label",
    "language",
];

fn main() {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let path = dir.join("cfg.toml");
    println!("cargo:rerun-if-changed={}", path.display());
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!("firmware/app/cfg.toml is missing: copy cfg.toml.example to cfg.toml and fill it in")
    });
    let mut table: toml::Table = text
        .parse()
        .unwrap_or_else(|e| panic!("firmware/app/cfg.toml: {e}"));
    // The toml-cfg layout, with the keys under `[recorder-app]`, still works.
    if let Some(toml::Value::Table(inner)) = table.remove("recorder-app") {
        table.extend(inner);
    }
    for key in table.keys() {
        assert!(KEYS.contains(&key.as_str()), "firmware/app/cfg.toml: unknown key `{key}`");
    }
    for key in KEYS {
        let value = match table.get(*key) {
            None => "",
            Some(toml::Value::String(s)) => s.as_str(),
            Some(_) => panic!("firmware/app/cfg.toml: `{key}` must be a string"),
        };
        assert!(!value.contains(['\n', '\r']), "firmware/app/cfg.toml: `{key}` has a line break");
        println!("cargo:rustc-env=RECORDER_CFG_{}={value}", key.to_uppercase());
    }
    embuild::espidf::sysenv::output();
}
