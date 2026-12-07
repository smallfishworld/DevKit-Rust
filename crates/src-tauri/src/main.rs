#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--devkit-apply-update") {
        if let Err(err) = devkit_updater::run_apply_update_from_args(&args) {
            eprintln!("devkit self-update failed: {err}");
            std::process::exit(1);
        }
        return;
    }
    devkit::run();
}
