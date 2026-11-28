mod cli;
mod config;
mod hook;
mod ledger;
mod planner;
mod platform;
mod runner;
mod types;

fn main() {
    let code = match cli::main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rigsem: error: {e:#}");
            2
        }
    };
    std::process::exit(code);
}
