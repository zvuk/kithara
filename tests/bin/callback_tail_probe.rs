use std::{
    env,
    io::{Write as _, stdout},
    mem, process,
    sync::mpsc::{self, SyncSender},
};

use kithara::{
    host::{Host, HostConfig, HostSettings, MetronomeConfig, RealtimeOutput, Tap},
    output::{LiveOutput, OutputGroup},
    platform::{thread::sleep, time::Duration},
    signal::AudioSpec,
};
use kithara_test_utils::bufpool::pools;

mod consts {
    pub(super) const DURATION_MS: u64 = 1_500;
    pub(super) const LEVEL: f32 = 0.25;
    pub(super) const MIN_PEAK: f32 = 1e-4;
    pub(super) const MAX_PEAK: f32 = 1.0;
    pub(super) const CHANNELS: u64 = 2;
    pub(super) const EXIT_UNAVAILABLE: i32 = 2;
}

#[derive(Default)]
struct Stats {
    rate: u32,
    frames: u64,
    non_finite: u64,
    clipped: u64,
    peak: f32,
    sum_sq: f64,
}

struct Monitor {
    st: Stats,
    done: Option<SyncSender<Stats>>,
}

impl LiveOutput for Monitor {
    fn reconfigure(&mut self, spec: AudioSpec) {
        self.st.rate = spec.sample_rate.get();
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        self.st.frames += u64::try_from(frames).unwrap_or(u64::MAX);
        for &s in left.iter().take(frames).chain(right.iter().take(frames)) {
            if !s.is_finite() {
                self.st.non_finite += 1;
                continue;
            }
            let mag = s.abs();
            self.st.clipped += u64::from(mag > 1.0);
            self.st.peak = self.st.peak.max(mag);
            self.st.sum_sq += f64::from(s) * f64::from(s);
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(tx) = self.done.take() {
            tx.try_send(mem::take(&mut self.st)).ok();
        }
    }
}

fn exit_json(val: &serde_json::Value, code: i32) -> ! {
    let mut out = stdout().lock();
    let _ = writeln!(out, "{val}");
    out.flush().ok();
    process::exit(code);
}

fn main() {
    let ms = env::args()
        .skip_while(|a| a != "--duration-ms")
        .nth(1)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(consts::DURATION_MS)
        .max(1);
    let fail = |e: String| -> ! {
        exit_json(
            &serde_json::json!({"device_available": false, "device_name": null, "pcm_ok": false, "error": e}),
            consts::EXIT_UNAVAILABLE,
        )
    };
    let met = MetronomeConfig::builder()
        .enabled(true)
        .level(consts::LEVEL)
        .build();
    let cfg = HostConfig::builder(pools())
        .output(RealtimeOutput::Device)
        .settings(HostSettings::builder().metronome(met).build())
        .build();
    let host = Host::new(cfg).unwrap_or_else(|e| fail(e.to_string()));
    let (tx, rx) = mpsc::sync_channel(1);
    let mut outputs = OutputGroup::new();
    let st = Stats {
        rate: host.output_sample_rate().measured.unwrap_or(0),
        ..Default::default()
    };
    outputs.push(Monitor { st, done: Some(tx) });
    if let Err(e) = host.attach_outputs(Tap::Output, outputs) {
        drop(host);
        fail(e.to_string());
    }
    sleep(Duration::from_millis(ms));
    let device_name = host
        .output_device()
        .active
        .map(|device| device.name.trim().to_owned())
        .filter(|name| !name.is_empty());
    let _ = host.detach_outputs(Tap::Output);
    drop(host);
    let Some(device_name) = device_name else {
        fail("active output device identity unavailable".to_owned());
    };
    let st = rx.recv().unwrap_or_default();
    let denom =
        f64::from(u32::try_from(st.frames.saturating_mul(consts::CHANNELS)).unwrap_or(u32::MAX));
    let rms = if st.frames > 0 {
        (st.sum_sq / denom).sqrt()
    } else {
        0.0
    };
    let ok = st.frames > 0
        && st.non_finite == 0
        && st.clipped == 0
        && st.peak > consts::MIN_PEAK
        && st.peak <= consts::MAX_PEAK
        && rms.is_finite();
    exit_json(
        &serde_json::json!({"device_available": true, "device_name": device_name, "sample_rate": st.rate, "frames": st.frames, "non_finite": st.non_finite, "clipped": st.clipped, "peak": st.peak, "pcm_ok": ok, "error": null}),
        i32::from(!ok),
    );
}
