use clap::Parser;
use phontrol::cli::{Cli, run_cli};

fn main() {
    // Windows defaults to a 1 MiB main-thread stack, which can overflow in debug builds
    // when clap constructs a large multi-subcommand parser. Run on an explicit 8 MiB stack.
    let code = std::thread::Builder::new()
        .name("phontrol-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let cli = Cli::parse();
            run_cli(cli)
        })
        .expect("failed to spawn main thread")
        .join()
        .unwrap_or(1);
    std::process::exit(code);
}
