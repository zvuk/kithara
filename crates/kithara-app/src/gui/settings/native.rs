use std::{collections::VecDeque, sync::Mutex};

use kithara::platform::{sync::Arc, tokio::runtime::Handle};
use tracing::error;

use super::Outcome;
use crate::document::preferences::{Edit, PreferenceWriter};

/// The one owner a settings row hands its preferences to, and the answers it
/// has sent back since the window last looked.
pub(crate) struct Writer {
    attached: Option<(PreferenceWriter, Handle)>,
    answers: Arc<Mutex<VecDeque<Outcome>>>,
}

impl Writer {
    /// The writer a running application has, bound to the runtime its owner
    /// works on.
    pub(crate) fn attached(owner: PreferenceWriter, runtime: Handle) -> Self {
        Self {
            attached: Some((owner, runtime)),
            answers: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// The writer a host without an owner has, which records nothing.
    pub(crate) fn detached() -> Self {
        Self {
            attached: None,
            answers: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// Hands the owner an edit the document has already admitted.
    pub(crate) fn edit(&self, key: &'static str, edit: Edit) {
        let Some((owner, runtime)) = &self.attached else {
            return;
        };
        let answer = match &edit {
            Edit::Set(value) => owner.set(key, value.clone()),
            Edit::Clear => owner.clear(key),
        };
        let Ok(receiver) = answer else {
            self.answer(Outcome {
                key,
                edit,
                refused: Some("the preferences writer refused the edit".to_owned()),
            });
            return;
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
                queue.push_back(Outcome { key, edit, refused });
            }
        }));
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
