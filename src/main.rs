use clap::Parser;
use phontrol::cli::{Cli, run_cli};

fn main() {
    let cli = Cli::parse();
    let code = run_cli(cli);
    std::process::exit(code);
}
