//! Бинарь L1 `audit-tools`: тонкая обёртка над `cli::parse_and_run`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(audit_tools::cli::parse_and_run(&args));
}
