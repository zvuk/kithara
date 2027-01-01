use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use kithara::platform::{sync::Arc, tokio::runtime::Handle};
use tracing::error;

use super::Outcome;
use crate::document::preferences::{Edit, PreferenceWriter};

/// Preference writer and queued answers for settings rows.
pub(crate) struct Writer {
    attached: Option<(PreferenceWriter, Handle)>,
    answers: Arc<Mutex<VecDeque<Outcome>>>,
    issued: Arc<AtomicU64>,
}

impl Writer {
    /// Attaches preferences to their runtime.
    pub(crate) fn attached(owner: PreferenceWriter, runtime: Handle) -> Self {
        Self {
            attached: Some((owner, runtime)),
            answers: Arc::new(Mutex::new(VecDeque::new())),
            issued: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn detached() -> Self {
        Self {
            attached: None,
            answers: Arc::new(Mutex::new(VecDeque::new())),
            issued: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Issues an admitted edit under a sequence matched by the window.
    pub(crate) fn edit(&self, key: &'static str, edit: Edit) -> u64 {
        let issued = self.issued.fetch_add(1, Ordering::Relaxed) + 1;
        let Some((owner, runtime)) = &self.attached else {
            return issued;
        };
        let answer = match &edit {
            Edit::Set(value) => owner.set(key, value.clone()),
            Edit::Clear => owner.clear(key),
        };
        let Ok(receiver) = answer else {
            self.answer(Outcome {
                key,
                issued,
                edit,
                refused: Some("the preferences writer refused the edit".to_owned()),
            });
            return issued;
        };
        let answers = Arc::clone(&self.answers);
        let runtime = runtime.clone();
        drop(runtime.spawn(async move {
            let refused = match receiver.await {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(_) => Some("the preferences writer stopped".to_owned()),
            };
            if let Some(reason) = &refused {
                error!(%reason, key, "settings preference edit refused");
            }
            if let Ok(mut queue) = answers.lock() {
                queue.push_back(Outcome {
                    key,
                    issued,
                    edit,
                    refused,
                });
            }
        }));
        issued
    }

    fn answer(&self, outcome: Outcome) {
        if let Ok(mut queue) = self.answers.lock() {
            queue.push_back(outcome);
        }
    }

    pub(crate) fn drain(&self) -> Vec<Outcome> {
        self.answers
            .lock()
            .map_or_else(|_| Vec::new(), |mut queue| queue.drain(..).collect())
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::ui::render::WriteValue;
    use kithara_test_utils::kithara;
    use serde_yaml_ng::Value;

    use super::*;
    use crate::{document::Config, engine::EngineSnapshot, gui::settings::Settings};

    #[kithara::test(native)]
    fn limiter_timing_waits_for_reconstruction() {
        const RELEASE: f32 = 173.0;
        const LOOKAHEAD: f32 = 7.0;
        const TOO_LONG: f64 = 21.0;
        let directory = tempfile::tempdir().expect("private preferences");
        let path = directory.path().join("preferences.yaml");
        let load = || Config::load_at(None, None, &path).expect("valid preferences");
        let document = load();
        let initial = document.limiter();
        let runtime = crate::gui::test_fixture::runtime();
        let writer = document.preferences().unwrap().writer(runtime.handle());
        let attached = Writer::attached(writer.clone(), runtime.handle().clone());
        let mut settings = Settings::new(document.settings_source(), attached);
        let snapshot = EngineSnapshot::unpublished();
        for (key, value, invalid) in [
            ("limiter.release_ms", f64::from(RELEASE), 0.0),
            ("limiter.lookahead_ms", f64::from(LOOKAHEAD), TOO_LONG),
        ] {
            assert!(
                settings
                    .write(key, &WriteValue::Scalar(value), &snapshot)
                    .is_none()
            );
            assert!(settings.pending(key));
            assert!(
                settings
                    .write(key, &WriteValue::Scalar(invalid), &snapshot)
                    .is_none()
            );
            assert!(!settings.refusal(key).is_empty());
            assert_eq!(
                settings.shown(key, &snapshot).and_then(|v| v.as_f64()),
                Some(value)
            );
        }
        assert_eq!(document.limiter(), initial);
        runtime.block_on(writer.flush());
        let rebuilt = load().limiter();
        assert_eq!(f32::from(rebuilt.release_ms()), RELEASE);
        assert_eq!(f32::from(rebuilt.lookahead_ms()), LOOKAHEAD);
        assert_eq!(rebuilt.ceiling(), initial.ceiling());
    }

    #[kithara::test(native)]
    #[case::success_first(1, false)]
    #[case::failure_first(2, false)]
    #[case::newer_write_pending(2, true)]
    fn an_accepted_a_is_restored_when_b_fails(#[case] first: u64, #[case] newer: bool) {
        let key = "app.waveform_fold";
        let writer = Writer::detached();
        let answers = Arc::clone(&writer.answers);
        const RELEASE: f32 = 173.0;
        const LOOKAHEAD: f32 = 7.0;
        const TOO_LONG: f64 = 21.0;
        let directory = tempfile::tempdir().expect("private preferences");
        let source = Config::load_at(None, None, &directory.path().join("preferences.yaml"))
            .expect("baked configuration")
            .settings_source();
        let mut settings = Settings::new(source, writer);
        let snapshot = EngineSnapshot::unpublished();
        assert_eq!(settings.shown(key, &snapshot), Some(Value::from(1)));
        settings.write(key, &WriteValue::Scalar(2.0), &snapshot);
        settings.write(key, &WriteValue::Scalar(3.0), &snapshot);
        for issued in [first, 3 - first] {
            answers
                .lock()
                .expect("the test owns the queue")
                .push_back(Outcome {
                    key,
                    issued,
                    edit: Edit::Set(Value::from(issued + 1)),
                    refused: (issued == 2).then(|| "B failed".to_owned()),
                });
            settings.reconcile();
            if issued == first {
                assert_eq!(settings.text(key), Some(if first == 1 { "3" } else { "1" }));
                if newer {
                    settings.write(key, &WriteValue::Scalar(4.0), &snapshot);
                }
            }
        }
        let expected = if newer { 4 } else { 2 };
        assert_eq!(settings.shown(key, &snapshot), Some(Value::from(expected)));
        assert_eq!(settings.text(key), Some(if newer { "4" } else { "2" }));
        assert!(settings.pending(key));
        assert_eq!(settings.refusal(key), if newer { "" } else { "B failed" });
    }
}
