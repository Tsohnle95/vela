//! Single-instance launches.
//!
//! Source holds Electron's single-instance lock and forwards `second-instance`
//! file arguments into the running window. Native has no such lock, so it
//! listens on a private Unix socket under the data profile: a later launch
//! sends its absolute file arguments (or just a focus request) and exits, and
//! the running process opens them in its existing window.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use vela_ui::LaunchQueue;

const MAX_PATH_MESSAGE: usize = 64 * 1024;
const MAX_PENDING_PATHS: usize = 10;
const ACK: &[u8; 2] = b"ok";
const TIMEOUT: Duration = Duration::from_secs(2);

/// The result of trying to become the single running Vela for this profile.
pub enum Claim {
    /// A running process accepted the launch and will open the files.
    Forwarded,
    /// This process owns the socket for its lifetime.
    Owner(InstanceGuard),
    /// Another process owns the socket but did not accept the launch.
    Broken(String),
}

/// Removes the socket when the owning process exits normally.
pub struct InstanceGuard {
    socket: PathBuf,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

pub fn socket_path(data_dir: Option<&Path>) -> PathBuf {
    match data_dir {
        Some(directory) => directory.join("instance.sock"),
        None => std::env::temp_dir().join("vela-native-instance.sock"),
    }
}

/// Source `collectLaunchPaths`: absolute, existing, non-option arguments,
/// excluding the executable itself.
pub fn collect_launch_paths(
    args: impl IntoIterator<Item = String>,
    executable: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for raw in args {
        if raw.is_empty() || raw.starts_with('-') || raw.starts_with('+') {
            continue;
        }
        let path = PathBuf::from(&raw);
        if !path.is_absolute() {
            continue;
        }
        if executable.is_some_and(|executable| path == executable) {
            continue;
        }
        if !path.exists() || paths.contains(&path) {
            continue;
        }
        paths.push(path);
    }
    paths
}

/// Drop `--workspace` and its value before launch-path collection, so the
/// workspace directory is not also opened as a file argument.
pub fn file_arguments(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if arg == "--workspace" {
            skip = true;
            continue;
        }
        if arg.starts_with("--workspace=") {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

/// Try to hand this launch to an already-running process.
fn try_forward(socket: &Path, paths: &[PathBuf]) -> std::io::Result<bool> {
    let mut stream = match UnixStream::connect(socket) {
        Ok(stream) => stream,
        Err(_) => return Ok(false),
    };
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    let payload = encode(paths);
    let mut message = Vec::with_capacity(4 + payload.len());
    message.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    message.extend_from_slice(&payload);
    stream.write_all(&message)?;
    let mut ack = [0u8; 2];
    stream.read_exact(&mut ack)?;
    if ack != *ACK {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unexpected single-instance acknowledgement",
        ));
    }
    Ok(true)
}

pub fn claim(socket: &Path, paths: &[PathBuf], queue: Arc<LaunchQueue>) -> Claim {
    match try_forward(socket, paths) {
        Ok(true) => return Claim::Forwarded,
        Ok(false) => {}
        Err(error) => return Claim::Broken(format!("Vela is already running but did not accept this launch: {error}")),
    }
    // A socket left by a crashed process is not a listener; remove it so this
    // launch can become the owner.
    if socket.exists() {
        if UnixStream::connect(socket).is_ok() {
            return Claim::Broken("Vela is already running but did not accept this launch.".into());
        }
        let _ = std::fs::remove_file(socket);
    }
    match serve(socket, queue) {
        Ok(guard) => Claim::Owner(guard),
        Err(error) => {
            // Another launch may be binding right now; give it a moment to
            // start accepting before reporting a broken instance.
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(50));
                if let Ok(true) = try_forward(socket, paths) {
                    return Claim::Forwarded;
                }
            }
            Claim::Broken(format!(
                "Vela could not open its single-instance socket: {error}"
            ))
        }
    }
}

fn serve(socket: &Path, queue: Arc<LaunchQueue>) -> std::io::Result<InstanceGuard> {
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(socket)?;
    let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));
    std::thread::Builder::new()
        .name("vela-instance".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue; };
                let _ = stream.set_read_timeout(Some(TIMEOUT));
                let Ok(length) = read_length(&mut stream) else { continue; };
                let mut payload = vec![0u8; length];
                if stream.read_exact(&mut payload).is_err() {
                    continue;
                }
                queue.push(decode(&payload), true);
                let _ = stream.write_all(ACK);
            }
        })?;
    Ok(InstanceGuard {
        socket: socket.to_owned(),
    })
}

fn read_length(stream: &mut UnixStream) -> std::io::Result<usize> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    Ok((u32::from_le_bytes(length) as usize).min(MAX_PATH_MESSAGE))
}

fn encode(paths: &[PathBuf]) -> Vec<u8> {
    let mut payload = Vec::new();
    for path in paths.iter().take(MAX_PENDING_PATHS) {
        let Some(path) = path.to_str() else { continue; };
        payload.extend_from_slice(path.as_bytes());
        payload.push(0);
    }
    payload
}

fn decode(payload: &[u8]) -> Vec<PathBuf> {
    payload
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .filter_map(|part| std::str::from_utf8(part).ok())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .take(MAX_PENDING_PATHS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_paths_are_absolute_existing_and_never_options() {
        let root = std::env::temp_dir().join(format!("vela-launch-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("main.ts");
        std::fs::write(&file, "x").unwrap();
        let second = root.join("lib.rs");
        std::fs::write(&second, "x").unwrap();
        let missing = root.join("missing.ts");
        let args = vec![
            file.to_string_lossy().into_owned(),
            "-not-a-file".to_owned(),
            "+also-not".to_owned(),
            "relative.ts".to_owned(),
            missing.to_string_lossy().into_owned(),
            file.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
            std::env::current_exe().unwrap().to_string_lossy().into_owned(),
        ];
        assert_eq!(
            collect_launch_paths(args, std::env::current_exe().ok().as_deref()),
            vec![file, second]
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn workspace_arguments_are_not_treated_as_file_launches() {
        let args = vec![
            "--workspace".to_owned(),
            "/tmp/project".to_owned(),
            "--workspace=/tmp/other".to_owned(),
            "--flag".to_owned(),
            "/tmp/file.ts".to_owned(),
        ];
        assert_eq!(file_arguments(&args), vec!["--flag", "/tmp/file.ts"]);
    }

    #[test]
    fn socket_path_follows_the_data_profile() {
        let directory = PathBuf::from("/tmp/vela-profile");
        assert_eq!(
            socket_path(Some(&directory)),
            directory.join("instance.sock")
        );
        assert!(socket_path(None).ends_with("vela-native-instance.sock"));
    }

    #[test]
    fn path_messages_round_trip_and_reject_relative_paths() {
        let paths = vec![
            PathBuf::from("/tmp/one file.ts"),
            PathBuf::from("/tmp/two\nlines.rs"),
            PathBuf::from("relative.ts"),
        ];
        let decoded = decode(&encode(&paths));
        assert_eq!(decoded, vec![paths[0].clone(), paths[1].clone()]);
    }

    #[test]
    fn a_second_launch_forwards_paths_and_focus_to_the_owner() {
        let root = std::env::temp_dir().join(format!("vela-instance-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("instance.sock");
        let queue = Arc::new(LaunchQueue::new());
        let guard = match claim(&socket, &[], queue.clone()) {
            Claim::Owner(guard) => guard,
            _ => panic!("first claim must own the socket"),
        };
        let paths = vec![PathBuf::from("/tmp/forwarded.ts")];
        match claim(&socket, &paths, queue.clone()) {
            Claim::Forwarded => {}
            _ => panic!("second claim must forward to the owner"),
        }
        let (received, focus) = queue.take();
        assert_eq!(received, paths);
        assert!(focus);
        drop(guard);
        assert!(!socket.exists(), "the owner removes its socket on exit");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_stale_socket_does_not_block_the_next_owner() {
        let root = std::env::temp_dir().join(format!("vela-stale-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("instance.sock");
        std::fs::write(&socket, "stale").unwrap();
        let queue = Arc::new(LaunchQueue::new());
        let guard = match claim(&socket, &[], queue.clone()) {
            Claim::Owner(guard) => guard,
            _ => panic!("a stale socket must be replaced"),
        };
        drop(guard);
        std::fs::remove_dir_all(&root).ok();
    }
}
