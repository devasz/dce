use std::process::ExitCode;

use dce::cli::{RuntimeRequirement, dispatch_async, dispatch_sync, runtime_requirement};
use dce::cli_parse::{ParseOutcome, parse_env_args};

fn main() -> ExitCode {
    dce::log::init_from_env();

    let cmd = match parse_env_args() {
        ParseOutcome::Command(c) => *c,
        ParseOutcome::PrintAndExit(msg) => {
            println!("{msg}");
            return ExitCode::SUCCESS;
        }
        ParseOutcome::Error(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let result = match runtime_requirement(&cmd) {
        RuntimeRequirement::Sync => dispatch_sync(cmd),
        RuntimeRequirement::CurrentThread => {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(dispatch_async(cmd)),
                Err(e) => Err(dce::error::DceError::Io(e)),
            }
        }
        RuntimeRequirement::MultiThread(workers) => {
            match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(dispatch_async(cmd)),
                Err(e) => Err(dce::error::DceError::Io(e)),
            }
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}
