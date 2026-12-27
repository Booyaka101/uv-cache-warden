use std::process::ExitCode;

fn main() -> ExitCode {
    let code = uv_cache_warden::cli::run_from_env();
    ExitCode::from(code as u8)
}
