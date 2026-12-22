//! Scan a Minecraft folder the way the import wizard does (read-only).
//!
//! `cargo run --example scan_folder -- <path>` prints the scan as JSON;
//! without a path it lists the launcher folders found on this computer.

fn main() {
    match std::env::args().nth(1) {
        None => {
            for c in mc_manager::core::import::find_candidates() {
                println!("{}  ({})", c.label, c.path.display());
            }
        }
        Some(path) => match mc_manager::core::import::scan_folder(std::path::Path::new(&path)) {
            Ok(scan) => println!("{}", serde_json::to_string_pretty(&scan).unwrap()),
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        },
    }
}
