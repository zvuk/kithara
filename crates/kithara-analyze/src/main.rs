use std::{io, io::Error, process::ExitCode};

use clap::Parser;
use kithara::platform::{CancelScope, tokio};
use kithara_analyze::{Args, Batch, RunError};
use tracing::{Level, error};

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            error!(%error, "batch analysis failed");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, RunError> {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_max_level(Level::WARN)
        .try_init()
        .map_err(|error| Error::other(error.to_string()))?;
    let args = Args::parse();
    let batch = match Batch::try_new(args, io::stdin().lock()) {
        Ok(batch) => batch,
        Err(error) => error.exit(),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let scope = CancelScope::new(None);
    let result = runtime.block_on(async {
        let run = batch.run(scope.token(), io::stdout());
        tokio::pin!(run);
        tokio::select! {
            biased;
            signal = tokio::signal::ctrl_c() => {
                signal?;
                scope.cancel();
                run.await
            }
            result = &mut run => result,
        }
    });
    scope.cancel();
    let (success, _) = result?;
    Ok(if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
