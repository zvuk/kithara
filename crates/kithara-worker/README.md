<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-worker.svg)](https://crates.io/crates/kithara-worker)
[![docs.rs](https://docs.rs/kithara-worker/badge.svg)](https://docs.rs/kithara-worker)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-worker

Domain-free building blocks for prioritized, cancellable worker dispatch.

The crate owns scheduler threads, admission limits, task priority, bounded
compute submission, and cancellation ancestry. Playback, analysis, storage,
and other domain behavior remain in their owning crates.

## Usage

```rust
use std::{sync::mpsc, time::Duration};

use kithara_worker::{DispatcherConfig, Task, TaskConfig, TaskContext, TickResult, Worker, WorkerConfig};

struct CountTask(u32, mpsc::Sender<u32>);

impl Task for CountTask {
    fn tick(&mut self) -> TickResult {
        self.0 -= 1;
        if self.0 == 0 {
            let _ = self.1.send(3);
            return TickResult::Done;
        }
        TickResult::Progress
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let worker = Worker::new(WorkerConfig::new());
    let dispatcher = worker.dispatcher(DispatcherConfig::builder().name("example").build());
    let (tx, rx) = mpsc::channel();
    let _handle = dispatcher.register(TaskConfig::new(), move |_ctx: TaskContext| CountTask(3, tx))?;
    assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, 3);
    worker.shutdown();
    Ok(())
}
```

## Integration

[Crate contracts](https://github.com/zvuk/kithara/wiki/kithara-worker).
