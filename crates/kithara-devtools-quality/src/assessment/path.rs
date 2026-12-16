use std::path::Path;

use kithara_devtools_context::util::relative_display_path;

pub(super) fn relative(root: &Path, path: &Path) -> String {
    relative_display_path(root, path)
}
