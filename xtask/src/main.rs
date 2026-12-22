//! Workspace automation tasks (`cargo xtask <command>`).

use std::env;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let task = env::args().nth(1).unwrap_or_else(|| "ci".to_string());
    let result = match task.as_str() {
        "fmt" => run_cargo(&["fmt", "--all"]),
        "fmt-check" => run_cargo(&["fmt", "--all", "--", "--check"]),
        "clippy" => run_clippy(),
        "test" => run_tests(),
        "ci" | "check" => run_ci(),
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => {
            eprintln!("Unknown xtask command: {other}");
            print_help();
            Err(())
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
    }
}

fn run_ci() -> Result<(), ()> {
    run_cargo(&["fmt", "--all", "--", "--check"])?;
    run_clippy()?;
    run_tests()
}

fn run_clippy() -> Result<(), ()> {
    let mut args = vec!["clippy"];
    append_package_selection(&mut args);
    args.extend(["--all-targets", "--", "-D", "warnings"]);
    run_cargo(&args)
}

fn run_tests() -> Result<(), ()> {
    let mut args = vec!["test"];
    append_package_selection(&mut args);
    run_cargo(&args)
}

fn append_package_selection(args: &mut Vec<&str>) {
    if cfg!(target_os = "linux") {
        args.push("--locked");
    }
    args.push("--workspace");
}

fn run_cargo(args: &[&str]) -> Result<(), ()> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    eprintln!("> {cargo} {}", args.join(" "));
    let status = Command::new(cargo).args(args).status().map_err(|err| {
        eprintln!("Failed to run cargo: {err}");
    })?;
    if status.success() { Ok(()) } else { Err(()) }
}

fn print_help() {
    let (clippy_help, test_help) = if cfg!(target_os = "linux") {
        (
            "Run strict Clippy on the workspace (--locked)",
            "Run tests for the workspace (--locked)",
        )
    } else {
        (
            "Run `cargo clippy --workspace --all-targets -- -D warnings`",
            "Run `cargo test --workspace`",
        )
    };
    eprintln!(
        "Usage: cargo xtask <command>\n\n\
         Commands:\n  \
           fmt        Run `cargo fmt --all`\n  \
           fmt-check  Verify formatting without modifying files\n  \
           clippy     {clippy_help}\n  \
           test       {test_help}\n  \
           ci         Run fmt-check, clippy, and test (default)\n  \
           check      Alias for ci"
    );
}
