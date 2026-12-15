//! Harness selection and DeepSeek Harness CLI discovery.
//!
//! The selection gates which runtime connects (see `runtime_registry`). The
//! settings surface probes the DSH CLI off the render thread so the tab can
//! report what is actually installed, independent of whether the runtime is
//! currently connected.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::process::Command;

/// Harnesses the Settings surface can select.
///
/// This is the domain [`vela_core::runtime::RuntimeId`]: the persisted
/// `Settings::harness` string, the session runtime tag, and the runtime seam
/// all use one type.
pub use vela_core::runtime::RuntimeId as Harness;

/// The DSH CLI Vela probes. `VELA_DSH_BINARY` overrides discovery, mirroring
/// `VELA_OPENCODE_BINARY`.
pub fn executable() -> PathBuf {
    if let Some(path) = std::env::var_os("VELA_DSH_BINARY") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("dsh");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    // GUI apps launched from Finder often inherit a minimal PATH. Keep the
    // common Homebrew/system install locations as a fallback.
    for candidate in ["/usr/local/bin/dsh", "/opt/homebrew/bin/dsh"] {
        if Path::new(candidate).is_file() {
            return candidate.into();
        }
    }
    PathBuf::from(OsString::from("dsh"))
}

pub async fn installed_version() -> Option<String> {
    installed_version_at(&executable()).await
}

/// Runs `dsh --version` and returns its first non-empty stdout line.
pub async fn installed_version_at(program: &Path) -> Option<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(program)
            .arg("--version")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    #[tokio::test]
    async fn probes_the_dsh_cli_version_and_reports_missing() {
        let temp = tempfile::tempdir().unwrap();
        let dsh = temp.path().join("dsh");
        fs::write(&dsh, "#!/bin/sh\nprintf '0.2.2-rc.5\\n'\n").unwrap();
        fs::set_permissions(&dsh, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            installed_version_at(&dsh).await.as_deref(),
            Some("0.2.2-rc.5")
        );

        fs::write(&dsh, "#!/bin/sh\nexit 1\n").unwrap();
        assert_eq!(installed_version_at(&dsh).await, None);
        assert_eq!(
            installed_version_at(Path::new("/nonexistent/dsh")).await,
            None
        );
    }

    #[test]
    fn harness_ids_round_trip_and_default_is_opencode() {
        assert_eq!(Harness::default(), Harness::OpenCode);
        for harness in Harness::ALL {
            assert_eq!(Harness::from_id(harness.id()), Some(harness));
        }
        assert_eq!(Harness::from_id("dsh"), None);
    }
}
