use std::process::ExitCode;

fn main() -> ExitCode {
    uv_cache_warden::uvcmd::install_interrupt_handler();
    let code = uv_cache_warden::cli::run_from_env();
    ExitCode::from(code as u8)
}
