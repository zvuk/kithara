use std::{
    io::{Error, Write},
    num::NonZeroUsize,
};

use kithara::{
    analysis::AnalysisOutcome,
    platform::{
        CancelToken,
        sync::Arc,
        tokio::{
            select,
            sync::{Semaphore, mpsc},
            task::{self, JoinHandle},
        },
    },
};

use crate::{
    Batch, RunError,
    analysis::{self, Engine, OpenError},
    input::{self, Track},
    sink::Sink,
};

pub(crate) type TrackResult = (Track, Result<AnalysisOutcome, OpenError>);

impl Batch {
    pub(crate) async fn analyze(
        self,
        jobs: NonZeroUsize,
        cancel: CancelToken,
        output: mpsc::Sender<TrackResult>,
    ) -> Result<(), RunError> {
        let permits = Arc::new(Semaphore::new(jobs.get()));
        let engine = Arc::new(Engine::try_new(&self.args, jobs, cancel.clone())?);
        let mut tasks: Vec<JoinHandle<Result<(), RunError>>> =
            Vec::with_capacity(self.tracks.len());
        for track in self.tracks {
            let permit = select! {
                biased;
                () = cancel.cancelled() => break,
                permit = Arc::clone(&permits).acquire_owned() => permit.map_err(Error::other)?,
            };
            let engine = Arc::clone(&engine);
            let output = output.clone();
            tasks.push(task::spawn(async move {
                let outcome = engine.analyze(&track).await;
                output
                    .send((track, outcome))
                    .await
                    .map_err(|error| Error::other(error.to_string()))?;
                drop(permit);
                Ok(())
            }));
        }
        drop(output);
        let mut result = Ok(());
        for task in tasks {
            result = result.and(task.await.map_err(RunError::from).flatten());
        }
        result
    }

    /// # Errors
    /// Returns an error if configuration, task execution or output fails.
    pub async fn run<W: Write + Send + 'static>(
        self,
        cancel: CancelToken,
        writer: W,
    ) -> Result<(bool, W), RunError> {
        let format = self.args.format;
        let fields = input::json_fields(&self.args.artifacts);
        let backend = input::decoder_backend(&self.args);
        let include_raw_beats = self.args.include_raw_beats;
        let sink = Sink::try_new(self.args.out.clone(), writer)?;
        let jobs = analysis::jobs(&self.args)?;
        let (output, records) = mpsc::channel(jobs.get());
        let writer = task::spawn(sink.consume(records, format, fields, backend, include_raw_beats));
        let analyzed = self.analyze(jobs, cancel.clone(), output).await;
        let (success, writer) = writer.await??;
        analyzed?;
        Ok((success && !cancel.is_cancelled(), writer))
    }
}
