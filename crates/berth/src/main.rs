use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TARGET: &str = env!("BERTH_TARGET");

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-V" | "--version") => {
            println!("berth {VERSION}");
            ExitCode::SUCCESS
        }
        Some("version") => {
            println!("berth {VERSION} ({TARGET})");
            ExitCode::SUCCESS
        }
        None | Some("-h" | "--help" | "help") => {
            print!("{}", usage());
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("berth: unknown command '{other}'\n");
            eprint!("{}", usage());
            ExitCode::from(2)
        }
    }
}

fn usage() -> String {
    format!(
        "berth {VERSION}\n\n\
         usage: berth <command>\n\n\
         commands:\n  \
           version   print version and target\n  \
           help      show this help\n"
    )
}
