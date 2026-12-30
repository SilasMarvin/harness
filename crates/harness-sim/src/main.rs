//! See `harness-sim` without arguments.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    harness_sim::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("harness-sim runs on Linux only");
    std::process::ExitCode::FAILURE
}
