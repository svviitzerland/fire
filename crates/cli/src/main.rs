mod cli;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
mod mcp;

use clap::Parser;

fn main() {
    #[cfg(target_os = "linux")]
    let result = linux::main();
    #[cfg(target_os = "macos")]
    let result = match cli::Cli::parse() {
        cli::Cli { command: cli::Command::Mcp { dir } } => mcp::serve(dir).map(|_| 0),
        cli => mac::main(cli),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("fire: {error:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(target_os = "linux")]
fn parse() -> cli::Cli {
    cli::Cli::parse()
}
