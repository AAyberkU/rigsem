mod cli;
mod commands;
mod config;
mod dedupe;
mod format;
mod hook;
mod ledger;
mod nested;
mod planner;
mod platform;
mod runner;
mod shell;
mod types;

fn main() {
    let code = match cli::main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rigsem: error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}
