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

/// The one owner a settings row hands its preferences to, and the answers it
/// has sent back since the window last looked.
pub(crate) struct Writer {
    attached: Option<(PreferenceWriter, Handle)>,
    answers: Arc<Mutex<VecDeque<Outcome>>>,
    issued: Arc<AtomicU64>,
}

impl Writer {
    /// The writer a running application has, bound to the runtime its owner
    /// works on.
    pub(crate) fn attached(owner: PreferenceWriter, runtime: Handle) -> Self {
        Self {
            attached: Some((owner, runtime)),
            answers: Arc::new(Mutex::new(VecDeque::new())),
            issued: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The writer a host without an owner has, which records nothing.
    pub(crate) fn detached() -> Self {
        Self {
            attached: None,
            answers: Arc::new(Mutex::new(VecDeque::new())),
            issued: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Hands the owner an edit the document has already admitted, under the
    /// sequence the window will match its answer against.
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

    /// The answers the owner has sent since the window last asked.
    pub(crate) fn drain(&self) -> Vec<Outcome> {
        self.answers
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default()
    }
}
