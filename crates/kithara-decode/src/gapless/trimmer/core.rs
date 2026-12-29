use kithara_signal::AudioChunk;
use smallvec::SmallVec;

use crate::{DecodeResult, GaplessInfo, GaplessTailCompensation};

/// Inline batch of chunks released by one `GaplessTrimmer` operation.
pub type GaplessOutput<C = AudioChunk> = SmallVec<[C; 2]>;

use super::buffer::{BufferedChunks, chunk_frames, output_with, trim_leading, validate_geometry};

/// Stateful PCM trimmer that applies one track's gapless contract.
#[derive(Debug, Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub struct GaplessTrimmer {
    mode: GaplessMode,
    #[field(with, set)]
    tail_compensation: Option<GaplessTailCompensation>,
    tail_buffer: BufferedChunks,
    input_frames_seen: u64,
    /// Metadata-driven trailing trim held until EOF.
    trailing_frames: u64,
}

#[derive(Debug, Default)]
enum GaplessMode {
    #[default]
    Disabled,
    Fixed {
        leading_remaining: u64,
    },
    Seeked,
}

impl GaplessTrimmer {
    fn compensated_trailing_frames(&self) -> u64 {
        let Some(compensation) = self.tail_compensation else {
            return self.trailing_frames;
        };
        let deficit = compensation.deficit_frames(self.input_frames_seen);
        if deficit > 1 {
            debug_assert!(
                deficit <= 1,
                "gapless tail deficit exceeded one frame: deficit={deficit}, ideal={}, actual={}",
                compensation.ideal_pre_trim_frames(),
                self.input_frames_seen
            );
            tracing::warn!(
                deficit,
                ideal = compensation.ideal_pre_trim_frames(),
                actual = self.input_frames_seen,
                "gapless tail deficit exceeded one frame; bounding trailing trim compensation"
            );
        }
        self.trailing_frames.saturating_sub(deficit.min(1))
    }

    #[must_use]
    pub fn disabled() -> Self {
        Self::default()
    }

    /// # Errors
    /// Returns invalid geometry when retained PCM cannot be mapped.
    pub fn flush(&mut self) -> DecodeResult<GaplessOutput> {
        match &mut self.mode {
            GaplessMode::Disabled => Ok(GaplessOutput::new()),
            GaplessMode::Fixed { .. } | GaplessMode::Seeked => {
                let trailing_frames = self.compensated_trailing_frames();
                self.tail_buffer.trim(trailing_frames)?;
                Ok(self.tail_buffer.drain())
            }
        }
    }

    /// Drop leading trim after a seek.
    ///
    /// Call outside the non-blocking produce core: releasing a pooled buffer can deallocate
    /// when its shard is full.
    pub fn notify_seek(&mut self) {
        self.mode = GaplessMode::Seeked;
        self.tail_compensation = None;
        self.input_frames_seen = 0;
        self.tail_buffer.clear();
    }

    /// # Errors
    /// Rejects mapped metadata whose extent differs from the supplied PCM.
    pub fn push(&mut self, chunk: AudioChunk) -> DecodeResult<GaplessOutput> {
        validate_geometry(&chunk)?;
        if matches!(self.mode, GaplessMode::Fixed { .. } | GaplessMode::Seeked) {
            self.input_frames_seen = self.input_frames_seen.saturating_add(chunk_frames(&chunk));
        }
        let chunk = match &mut self.mode {
            GaplessMode::Disabled => return Ok(output_with(chunk)),
            GaplessMode::Fixed { leading_remaining } => {
                let Some(chunk) =
                    trim_leading(chunk, leading_remaining)?.filter(|chunk| chunk_frames(chunk) > 0)
                else {
                    return Ok(GaplessOutput::new());
                };
                chunk
            }
            GaplessMode::Seeked => chunk,
        };
        self.tail_buffer.push(chunk);
        Ok(self.tail_buffer.release(self.trailing_frames))
    }

    /// Refresh initial counts without restoring a skipped head or discarding buffered PCM.
    pub fn refresh_initial(&mut self, mut configuration: Self) {
        match self.mode {
            GaplessMode::Seeked => configuration.notify_seek(),
            GaplessMode::Fixed {
                leading_remaining: 0,
            } => {
                if let GaplessMode::Fixed { leading_remaining } = &mut configuration.mode {
                    *leading_remaining = 0;
                }
            }
            _ => {}
        }
        self.mode = configuration.mode;
        self.trailing_frames = configuration.trailing_frames;
        self.tail_compensation = configuration.tail_compensation;
    }
}

impl From<GaplessInfo> for GaplessTrimmer {
    fn from(info: GaplessInfo) -> Self {
        let enabled = info.leading_frames > 0 || info.trailing_frames > 0;
        Self {
            mode: if enabled {
                GaplessMode::Fixed {
                    leading_remaining: info.leading_frames,
                }
            } else {
                GaplessMode::Disabled
            },
            trailing_frames: info.trailing_frames,
            tail_compensation: None,
            input_frames_seen: 0,
            tail_buffer: BufferedChunks::default(),
        }
    }
}
