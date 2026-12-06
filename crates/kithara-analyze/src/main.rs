use std::{
    env,
    io::{self, Error, IsTerminal},
    process::ExitCode,
};

use clap::Parser;
use kithara::platform::{
    CancelScope,
    tokio::{pin, runtime::Builder, select, signal},
};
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
        .with_ansi(
            io::stderr().is_terminal()
                && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
        )
        .with_max_level(Level::WARN)
        .try_init()
        .map_err(|error| Error::other(error.to_string()))?;
    let args = Args::parse();
    let batch = match Batch::try_new(args, io::stdin().lock()) {
        Ok(batch) => batch,
        Err(error) => error.exit(),
    };
    let runtime = Builder::new_multi_thread().enable_all().build()?;
    let scope = CancelScope::new(None);
    let result = runtime.block_on(async {
        let work = batch.run(scope.token(), io::stdout());
        pin!(work);
        select! {
            biased;
            interrupt = signal::ctrl_c() => {
                scope.cancel();
                let result = work.await;
                interrupt?;
                result
            }
            result = &mut work => result,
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
