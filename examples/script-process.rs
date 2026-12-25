//! Runs one script for the shell in `run_all`'s tests, because the shell gives each a process.
dekopon_shell::script_allocator!();

fn main() -> std::process::ExitCode {
    dekopon_shell::run_script_process_if_requested(limit_allocator)
        .unwrap_or(std::process::ExitCode::FAILURE)
}
