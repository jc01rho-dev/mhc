use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = maho_support::args_lossy().skip(1).collect();
    git_bash_mcp::cli::run(&args)
}
