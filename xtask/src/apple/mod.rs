use std::path::Path;

use anyhow::{Result, ensure};

mod command;
mod demo;

pub(crate) use command::{AppleCommand, copy_dir_all, run};

pub(crate) fn require_local_framework(root: &Path) -> Result<()> {
    let path = root.join("apple/KitharaFFIInternal.xcframework");
    ensure!(
        path.is_dir(),
        "{} is missing; prepare the debug XCFramework",
        path.display()
    );
    Ok(())
}
