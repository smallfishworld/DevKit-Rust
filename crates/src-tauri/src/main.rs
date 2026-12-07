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

    // 后台清理上次原位自更新遗留的 *.old / *.new 备份文件
    if let Ok(exe) = std::env::current_exe() {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            devkit_updater::swapper::cleanup_stale_old_executable(&exe);
        });
    }

    devkit::run();
}
