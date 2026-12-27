use clap::Parser;

fn main() {
    let cli = diskstack::cli::Cli::parse();
    match diskstack::cli::run(cli) {
        Ok(code) => {
            if code != 0 {
                std::process::exit(code);
            }
        }
        Err(err) => {
            eprintln!("Error: {err}");
            std::process::exit(1);
        }
    }
}
