use std::path::PathBuf;

use kithara::platform::tokio::{runtime::Handle, sync::mpsc::UnboundedSender, task};
use rfd::AsyncFileDialog;
use tracing::debug;

use super::explorer::Found;
use crate::gui::wake::UiWake;

#[derive(Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(super) struct MusicFolders {
    #[field(get = list, vis = "pub(super)")]
    folders: Vec<PathBuf>,
}

impl MusicFolders {
    pub(super) fn add(&mut self, folder: PathBuf) {
        if !self.folders.contains(&folder) {
            self.folders.push(folder);
        }
    }
}

#[derive(Clone)]
pub(in crate::gui) struct FolderPicker {
    wake: UiWake,
    found: UnboundedSender<Found>,
    runtime: Handle,
}

impl FolderPicker {
    pub(super) const fn new(found: UnboundedSender<Found>, runtime: Handle, wake: UiWake) -> Self {
        Self {
            wake,
            found,
            runtime,
        }
    }

    pub(in crate::gui) fn open(&self) {
        let picker = self.clone();
        drop(task::spawn_on(&self.runtime, async move {
            picker.picked(
                AsyncFileDialog::new()
                    .pick_folder()
                    .await
                    .map(|folder| folder.path().to_path_buf()),
            );
        }));
    }

    pub(in crate::gui) fn picked(&self, folder: Option<PathBuf>) {
        let Some(folder) = folder else {
            return;
        };
        self.send(Found::Picked(folder));
    }

    pub(super) fn send(&self, result: Found) {
        if self.found.send(result).is_ok() {
            self.wake.wake();
        } else {
            debug!("the library closed before the result arrived");
        }
    }
}
