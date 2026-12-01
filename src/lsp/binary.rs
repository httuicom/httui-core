//! Locating the `httui-lsp` executable.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Environment variable naming an explicit server binary; wins over every
/// other lookup so a locally built server can be tested in place.
pub const LSP_BIN_ENV: &str = "HTTUI_LSP_BIN";

/// Executable name without the platform suffix.
pub const LSP_BIN_NAME: &str = "httui-lsp";

/// `HTTUI_LSP_BIN` > `httui-lsp` inside `exe_dir` > first executable match
/// on `PATH` > the bare name, left for the OS to resolve so a missing
/// binary surfaces as a spawn error that names it.
pub fn resolve_lsp_binary(exe_dir: Option<&Path>) -> PathBuf {
    resolve_lsp_binary_from(
        std::env::var_os(LSP_BIN_ENV).as_deref(),
        exe_dir,
        std::env::var_os("PATH").as_deref(),
    )
}

/// [`resolve_lsp_binary`] with the environment passed in. An empty
/// override counts as unset.
pub fn resolve_lsp_binary_from(
    env_override: Option<&OsStr>,
    exe_dir: Option<&Path>,
    path_var: Option<&OsStr>,
) -> PathBuf {
    if let Some(path) = env_override.filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    let file_name = format!("{LSP_BIN_NAME}{}", std::env::consts::EXE_SUFFIX);
    if let Some(sibling) = exe_dir.map(|dir| dir.join(&file_name)) {
        if sibling.is_file() {
            return sibling;
        }
    }
    path_var
        .and_then(|path| find_in_path(&file_name, path))
        .unwrap_or_else(|| PathBuf::from(LSP_BIN_NAME))
}

/// The running executable's directory, where release bundles ship
/// `httui-lsp`, or `None` when `dev_build` is set. Callers pass their own
/// `cfg!(debug_assertions)`: dev build outputs can hold a stale staged copy
/// (tauri-build copies `binaries/` into `target/debug/`) that would shadow
/// the freshly built server on `PATH`.
pub fn bundled_exe_dir(dev_build: bool) -> Option<PathBuf> {
    if dev_build {
        return None;
    }
    std::env::current_exe()
        .ok()?
        .parent()
        .map(Path::to_path_buf)
}

fn find_in_path(file_name: &str, path_var: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        // An empty entry means the current directory; never pick a server
        // up from wherever the app happened to be launched.
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(file_name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn bin_name() -> String {
        format!("{LSP_BIN_NAME}{}", std::env::consts::EXE_SUFFIX)
    }

    fn write_bin(dir: &Path, executable: bool) -> PathBuf {
        let path = dir.join(bin_name());
        std::fs::write(&path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = executable;
        path
    }

    #[test]
    fn override_wins_over_an_existing_sibling() {
        let dir = tempfile::tempdir().unwrap();
        write_bin(dir.path(), true);
        let got = resolve_lsp_binary_from(Some(OsStr::new("/x/lsp")), Some(dir.path()), None);
        assert_eq!(got, PathBuf::from("/x/lsp"));
    }

    #[test]
    fn empty_override_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let sibling = write_bin(dir.path(), true);
        let got = resolve_lsp_binary_from(Some(OsStr::new("")), Some(dir.path()), None);
        assert_eq!(got, sibling);
    }

    #[test]
    fn sibling_wins_over_path() {
        let exe_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let sibling = write_bin(exe_dir.path(), true);
        write_bin(path_dir.path(), true);
        let got = resolve_lsp_binary_from(
            None,
            Some(exe_dir.path()),
            Some(path_dir.path().as_os_str()),
        );
        assert_eq!(got, sibling);
    }

    #[test]
    fn missing_sibling_falls_back_to_path() {
        let exe_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let on_path = write_bin(path_dir.path(), true);
        let path_var =
            std::env::join_paths([Path::new("/nonexistent-dir"), path_dir.path()]).unwrap();
        let got = resolve_lsp_binary_from(None, Some(exe_dir.path()), Some(&path_var));
        assert_eq!(got, on_path);
    }

    #[cfg(unix)]
    #[test]
    fn path_lookup_skips_non_executable_files() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        write_bin(first.path(), false);
        let runnable = write_bin(second.path(), true);
        let path_var = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(
            resolve_lsp_binary_from(None, None, Some(&path_var)),
            runnable
        );
    }

    #[test]
    fn path_lookup_ignores_empty_entries() {
        let path_var = OsString::from(if cfg!(windows) { ";" } else { ":" });
        assert_eq!(
            resolve_lsp_binary_from(None, None, Some(&path_var)),
            PathBuf::from(LSP_BIN_NAME)
        );
    }

    #[test]
    fn nothing_found_yields_the_bare_name() {
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_lsp_binary_from(None, Some(empty.path()), Some(empty.path().as_os_str())),
            PathBuf::from(LSP_BIN_NAME)
        );
        assert_eq!(
            resolve_lsp_binary_from(None, None, None),
            PathBuf::from(LSP_BIN_NAME)
        );
    }

    #[test]
    fn dev_builds_skip_the_bundled_dir() {
        assert_eq!(bundled_exe_dir(true), None);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(bundled_exe_dir(false).as_deref(), exe.parent());
    }

    // The only test that touches HTTUI_LSP_BIN: the variable is
    // process-global and tests run in parallel threads.
    #[test]
    fn env_override_is_read_from_the_environment() {
        let previous = std::env::var_os(LSP_BIN_ENV);
        std::env::set_var(LSP_BIN_ENV, "/opt/custom/httui-lsp");
        let got = resolve_lsp_binary(None);
        match previous {
            Some(value) => std::env::set_var(LSP_BIN_ENV, value),
            None => std::env::remove_var(LSP_BIN_ENV),
        }
        assert_eq!(got, PathBuf::from("/opt/custom/httui-lsp"));
    }
}
