use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(windows)]
    mbx::util::restrict_dll_search();
    if let Some(code) = mbx::supervision::dispatch() {
        return code;
    }
    if let Some(code) = mbx::cli::launch::dispatch() {
        return code;
    }
    if let Some(code) = mbx::cli::test_runner::dispatch() {
        return code;
    }
    mbx::phase_timing::initialize();
    if mbx::session::is_build_script_shim() {
        return mbx::session::run_build_script_shim();
    }
    // Cargo invokes the rustc shim thousands of times per build. Dispatch on
    // argv0 before any runtime, logging, or configuration setup.
    if mbx::session::is_rustc_shim() {
        return mbx::session::run_rustc_shim();
    }
    if mbx::session::is_configured_as_rustc_wrapper() {
        return mbx::session::reject_configured_rustc_wrapper();
    }
    if mbx::session::is_rustdoc_shim() {
        return mbx::session::run_rustdoc_shim();
    }
    if let Some(code) = mbx::session::cmake::dispatch() {
        return code;
    }
    if let Some(language) = mbx::session::is_cc_shim() {
        return mbx::session::run_cc_shim(language);
    }

    let renderer = jdx_err::Renderer::new();

    match mbx::cli::launch::recover_cli() {
        Ok(Some(code)) => return code,
        Ok(None) => {}
        Err(error) => {
            return renderer
                .handle_exit(Err(error.wrap_err("failed to recover build environment")));
        }
    }
    mbx::cli::launch::remember_caller();
    let cargo_shim = mbx::cli::is_cargo_shim();

    // Top-level help and version terminate during argument parsing. Avoid
    // constructing the logger or panic hook for those read-only paths: they
    // exit during argument parsing, so the setup is unnecessary work.
    if cargo_shim
        || !matches!(
            std::env::args_os().nth(1).as_deref(),
            Some(arg) if arg == "--help" || arg == "-h" || arg == "--version" || arg == "-V"
        )
    {
        jdx_err::PanicHook::new()
            .app("mbx", env!("CARGO_PKG_VERSION"))
            .issues_url("https://github.com/jdx/mr-boxington/issues")
            .install();
        mbx::logging::init();
    }

    let result = if cargo_shim {
        mbx::cli::run_cargo_shim()
    } else {
        mbx::cli::run()
    };

    match result {
        Ok(code) => code,
        Err(error) => renderer.handle_exit(Err(error)),
    }
}
