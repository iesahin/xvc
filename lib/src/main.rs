#![warn(missing_docs)]
//! The entry point for xvc cli
use std::env;

use clap::CommandFactory;

use xvc::{Error, cli::XvcCLI, error::Result};

/// The entry point of the `xvc` cli.
///
/// It parses the command line arguments [xvc::cli::XvcCLI] and calls [xvc::cli::dispatch]
fn main() -> Result<()> {
    if env::var_os("COMPLETE").is_some() {
        // FIXME: Handle -C option for completions here. Working directory should be considered when using outside of
        // the repository. It requires to get the context in completions. We currently don't have that.
        // See https://github.com/clap-rs/clap/discussions/5708
        let current_dir = env::current_dir().ok();
        let ran_completion = clap_complete::CompleteEnv::with_factory(XvcCLI::command)
            .try_complete(env::args_os(), current_dir.as_deref())
            .map_err(Error::from)?;

        if ran_completion {
            return Ok(());
        } else {
            eprintln!(
                "Something is broken with completions. Please undefine COMPLETE environment variable (if there is one) and report this."
            );
            return Err(Error::CompletionError);
        }
    }

    let cli_opts = xvc::cli::XvcCLI::from_args_os(std::env::args_os())?;

    // Run one Xvc command at a time in a repository. The lock is released when `_lock` is
    // dropped at the end of main.
    let _lock = xvc::cli::lock_repository(&cli_opts)?;
    if let Some(lock) = &_lock {
        // Let Xvc commands started by this one (e.g. in pipeline steps) know that the
        // repository is already locked for them.
        // SAFETY: No other thread is running yet, so nothing reads the environment concurrently.
        unsafe { env::set_var(xvc::cli::REPOSITORY_LOCK_ENV, lock.root.as_os_str()) };
    }
    match xvc::cli::dispatch(cli_opts) {
        Ok(_) => Ok(()),
        // Errors that only set the exit status, e.g. `check-ignore` with no ignored paths
        Err(e) if e.is_silent() => {
            // process::exit skips destructors. The OS releases the lock when the process exits
            // anyway; drop it here so that doesn't have to be relied on.
            drop(_lock);
            std::process::exit(1)
        }
        Err(e) => Err(e),
    }
}
