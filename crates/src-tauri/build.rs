use std::process::Command;

fn main() {
    let rustc_ver = Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().nth(1).map(ToOwned::to_owned))
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=DEVKIT_RUSTC_VERSION={rustc_ver}");
    tauri_build::build();
}
