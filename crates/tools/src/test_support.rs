//! Helpers shared by unit tests in this crate.

use std::path::Path;

/// Create a file symlink at `link` pointing to `target`. Returns `false`
/// (after logging) when the platform refuses, e.g. Windows without the
/// symlink privilege, so the calling test can skip instead of failing.
pub fn try_symlink_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(target, link);
    report(result)
}

/// Directory counterpart of [`try_symlink_file`].
pub fn try_symlink_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_dir(target, link);
    report(result)
}

fn report(result: std::io::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(e) => {
            eprintln!("skipping symlink test: cannot create symlink ({e})");
            false
        }
    }
}
