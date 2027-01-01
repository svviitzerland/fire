mod cli;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
mod mcp;

fn main() {
    #[cfg(target_os = "linux")]
    let result = linux::main();
    #[cfg(target_os = "macos")]
    let result = cli::parse().and_then(|cli| match cli {
        cli::Cli { command: cli::Command::Mcp { dir } } => mcp::serve(dir).map(|_| 0),
        cli => mac::main(cli),
    });
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("fire: {error:#}");
            std::process::exit(1);
        }
    }
}
