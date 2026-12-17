//! DEV validator: parse every `<n>.bin` in a directory with the pure-Rust `parse_bin_net` and
//! compare to the sibling `<n>.expected.json` (produced by the native oracle, scripts/binnet_gen.js).
//!
//!   cargo run -p zca --example binnet_check -- /tmp/binnet-vectors
//!
//! Exits non-zero if any vector mismatches. Normalizes quote/mentions (not modeled) out of both
//! sides before comparing.
use serde_json::Value;
use std::path::PathBuf;

fn strip(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("quote");
        o.remove("mentions");
    }
    v
}

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "/tmp/binnet-vectors".into());
    let dir = PathBuf::from(dir);
    let mut total = 0;
    let mut fail = 0;
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("bin"))
        .collect();
    entries.sort();
    for bin_path in entries {
        let exp_path = bin_path.with_file_name(
            bin_path.file_stem().unwrap().to_string_lossy().to_string() + ".expected.json",
        );
        let bytes = std::fs::read(&bin_path).unwrap();
        let expected: Value =
            serde_json::from_slice(&std::fs::read(&exp_path).unwrap()).unwrap();
        let got = zca::sync::parse_bin_net(&bytes).unwrap_or(Value::Null);
        total += 1;
        if strip(got.clone()) != strip(expected.clone()) {
            fail += 1;
            if fail <= 10 {
                eprintln!("MISMATCH {}", bin_path.display());
                eprintln!("  expected: {}", strip(expected));
                eprintln!("  got:      {}", strip(got));
            }
        }
    }
    println!("checked {total} vectors, {fail} mismatches");
    if fail > 0 {
        std::process::exit(1);
    }
}
