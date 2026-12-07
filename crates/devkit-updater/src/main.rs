fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    devkit_updater::run_apply_update_from_args(&args)
}
