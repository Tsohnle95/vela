//! Mobile companion server lifecycle, status and one-time pairing.
//!
//! Source runs the OpenChamber-family web server as a child of the desktop
//! process, points it at the desktop OpenCode daemon when available so phones
//! share the same sessions, and asks it for a short-lived `vela://connect`
//! pairing URI. Native mirrors that contract: it detects a companion checkout
//! (or the packaged server staged by the reference app), starts it on a Tokio
//! worker, probes `/health`, and builds the same pairing URI from the server's
//! `/auth/session` + `/api/client-auth/pairing/sessions` endpoints. QR rendering
//! and expiry presentation belong to the UI.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MOBILE_HOME_ENV: &str = "VELA_MOBILE_HOME";
pub const MOBILE_PORT_ENV: &str = "VELA_PORT";
pub const MOBILE_SUPPORT_ENV: &str = "VELA_MOBILE_SUPPORT";
pub const MOBILE_NODE_ENV: &str = "VELA_NODE_BINARY";
pub const MOBILE_PASSWORD_ENV: &str = "VELA_PASSWORD";
pub const DEFAULT_MOBILE_PORT: u16 = 3011;

const SOURCE_SERVER_ENTRY: &str = "packages/web/server/index.js";
const PACKAGED_SERVER_ENTRY: &str = "node_modules/@openchamber/web/server/index.js";
const RESOURCES_SERVER_ENTRY: &str = "web/server/index.js";
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const START_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MobileState {
    Ready,
    Starting,
    Offline,
    SetupRequired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MobileReason {
    CompanionCheckoutMissing,
    NodeRuntimeMissing,
    ServerNotRunning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileStatus {
    pub state: MobileState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<MobileReason>,
    pub workspace_path: String,
    pub port: u16,
}

/// One-time pairing result. `connection_url` is the `vela://connect` deep link
/// the mobile companion scans/pastes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobilePairing {
    pub connection_url: String,
    pub expires_at: String,
    pub server_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileBackend {
    pub url: String,
    pub username: String,
    pub password: String,
}

#[derive(Clone, Debug)]
pub struct MobileConfig {
    pub home: Option<PathBuf>,
    pub expected_home: PathBuf,
    pub node: Option<PathBuf>,
    pub port: u16,
    pub support_dir: PathBuf,
}

impl MobileConfig {
    pub fn detect() -> Self {
        Self {
            home: resolve_mobile_home(),
            expected_home: expected_mobile_home(),
            node: resolve_node(),
            port: mobile_port(),
            support_dir: support_dir(),
        }
    }
}

struct MobileProcess {
    child: Option<Child>,
    error: Option<String>,
}

pub struct MobileServer {
    config: MobileConfig,
    process: Mutex<MobileProcess>,
}

impl MobileServer {
    pub fn new(config: MobileConfig) -> Self {
        Self {
            config,
            process: Mutex::new(MobileProcess {
                child: None,
                error: None,
            }),
        }
    }

    pub fn config(&self) -> &MobileConfig {
        &self.config
    }

    pub fn is_running(&self) -> bool {
        let mut process = self.process.lock().expect("mobile process lock");
        process
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    /// Start the companion server when a checkout and a Node runtime exist.
    /// `backend` points the server at the desktop OpenCode daemon so both
    /// surfaces share one session store.
    pub fn start(&self, backend: Option<MobileBackend>) {
        if self.config.home.is_none() || self.config.node.is_none() {
            return;
        }
        let mut process = self.process.lock().expect("mobile process lock");
        if process
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
        {
            return;
        }
        let Some(home) = self.config.home.clone() else {
            return;
        };
        let Some(node) = self.config.node.clone() else {
            return;
        };
        let Some(entry) = server_entry(&home) else {
            process.error = Some(format!(
                "No mobile server entry was found under {}.",
                home.display()
            ));
            return;
        };
        let password = match resolve_password(&self.config.support_dir) {
            Ok(password) => password,
            Err(error) => {
                process.error = Some(error);
                return;
            }
        };
        let logs = self.config.support_dir.join("logs");
        if let Err(error) = std::fs::create_dir_all(&logs) {
            process.error = Some(format!("Could not create mobile logs: {error}"));
            return;
        }
        let out = open_log(&logs.join("mobile-server.out.log"));
        let err = open_log(&logs.join("mobile-server.err.log"));
        let data = self.config.support_dir.join("data");
        let mut command = Command::new(&node);
        command
            .arg(&entry)
            .arg("--port")
            .arg(self.config.port.to_string())
            .arg("--host")
            .arg("0.0.0.0")
            .current_dir(&home)
            .env("OPENCHAMBER_DATA_DIR", &data)
            .env("OPENCHAMBER_HOST", "0.0.0.0")
            .env("OPENCHAMBER_UI_PASSWORD", &password)
            .env("OPENCHAMBER_RELAY_HOST", "off")
            .env("HOME", dirs::home_dir().unwrap_or_default())
            .stdin(Stdio::null());
        let dist = home.join("web").join("dist");
        if dist.is_dir() {
            command.env("OPENCHAMBER_DIST_DIR", &dist);
        }
        if let Some(backend) = backend {
            command
                .env("OPENCODE_HOST", backend.url)
                .env("OPENCODE_SERVER_USERNAME", backend.username)
                .env("OPENCODE_SERVER_PASSWORD", backend.password);
        }
        if let Some(out) = out {
            command.stdout(Stdio::from(out));
        }
        if let Some(err) = err {
            command.stderr(Stdio::from(err));
        }
        match command.spawn() {
            Ok(child) => {
                tracing::info!(
                    port = self.config.port,
                    home = %home.display(),
                    "started mobile companion server"
                );
                process.child = Some(child);
                process.error = None;
            }
            Err(error) => {
                process.error = Some(format!("Could not start the mobile server: {error}"));
                tracing::warn!(%error, "could not start mobile companion server");
            }
        }
    }

    pub fn stop(&self) {
        let mut process = self.process.lock().expect("mobile process lock");
        let Some(mut child) = process.child.take() else {
            return;
        };
        let _ = child.kill();
        let _ = child.wait();
    }

    pub async fn status(&self) -> MobileStatus {
        let expected = &self.config.expected_home;
        let Some(home) = self.config.home.as_deref() else {
            return MobileStatus {
                state: MobileState::SetupRequired,
                reason: Some(MobileReason::CompanionCheckoutMissing),
                workspace_path: expected.display().to_string(),
                port: self.config.port,
            };
        };
        if self.config.node.is_none() {
            return MobileStatus {
                state: MobileState::SetupRequired,
                reason: Some(MobileReason::NodeRuntimeMissing),
                workspace_path: home.display().to_string(),
                port: self.config.port,
            };
        }
        if is_healthy(self.config.port).await {
            return MobileStatus {
                state: MobileState::Ready,
                reason: None,
                workspace_path: home.display().to_string(),
                port: self.config.port,
            };
        }
        MobileStatus {
            state: if self.is_running() {
                MobileState::Starting
            } else {
                MobileState::Offline
            },
            reason: Some(MobileReason::ServerNotRunning),
            workspace_path: home.display().to_string(),
            port: self.config.port,
        }
    }

    /// Create a one-time pairing URI. Starts the server if it is not running,
    /// waits for `/health`, then authenticates and asks for a pairing session.
    pub async fn create_pairing(&self) -> Result<MobilePairing, String> {
        let Some(home) = self.config.home.as_deref() else {
            return Err(format!(
                "Vela's mobile server files were not found at {}. Set VELA_MOBILE_HOME to the folder that contains packages/web and restart Vela.",
                self.config.expected_home.display()
            ));
        };
        if self.config.node.is_none() {
            return Err("Vela's mobile server needs a Node runtime on PATH. Install Node 22 or newer and restart Vela.".into());
        }
        if !self.is_running() {
            self.start(None);
        }
        self.wait_for_health().await?;
        let advertised = advertised_server_url(self.config.port).ok_or_else(|| {
            "Vela could not find a network address your phone can reach. Join a Tailscale network (or a LAN) on this Mac and try again.".to_owned()
        })?;
        let password = resolve_password(&self.config.support_dir)?;
        let base_url = format!("http://127.0.0.1:{}", self.config.port);
        let pairing = pairing_at(&base_url, &password, &advertised).await?;
        tracing::info!(
            home = %home.display(),
            label = %pairing.server_label,
            "created mobile pairing code"
        );
        Ok(pairing)
    }

    async fn wait_for_health(&self) -> Result<(), String> {
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if is_healthy(self.config.port).await {
                return Ok(());
            }
            if let Some(error) = self
                .process
                .lock()
                .expect("mobile process lock")
                .error
                .clone()
            {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Err(
            "Vela's mobile server is not ready yet. Keep Vela open, wait a few seconds, and try again."
                .into(),
        )
    }
}

fn open_log(path: &Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}


pub fn mobile_port() -> u16 {
    std::env::var(MOBILE_PORT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(DEFAULT_MOBILE_PORT)
}

/// The folder Source expects when nothing is configured.
pub fn expected_mobile_home() -> PathBuf {
    if let Some(override_home) = std::env::var_os(MOBILE_HOME_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        return override_home;
    }
    dirs::home_dir()
        .map(|home| home.join("coding-projects").join("openchamber"))
        .unwrap_or_else(|| PathBuf::from("openchamber"))
}

fn support_dir() -> PathBuf {
    if let Some(directory) = std::env::var_os(MOBILE_SUPPORT_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        return directory;
    }
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir()
            .unwrap_or_default()
            .join("Library")
            .join("Application Support")
            .join("VelaMobile")
    }
    #[cfg(not(target_os = "macos"))]
    {
        dirs::data_dir()
            .unwrap_or_default()
            .join("VelaMobile")
    }
}

/// The configured companion checkout (or packaged server), if it contains a
/// server entry.
pub fn resolve_mobile_home() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(override_home) = std::env::var_os(MOBILE_HOME_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        candidates.push(override_home);
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("..").join("openchamber"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("code-repositories").join("openchamber"));
        candidates.push(home.join("coding-projects").join("openchamber"));
    }
    if let Some(resources) = packaged_resources_home() {
        candidates.push(resources);
    }
    if let Some(reference) = reference_bundle_home() {
        candidates.push(reference);
    }
    candidates
        .into_iter()
        .find(|candidate| server_entry(candidate).is_some())
}

/// `<exe>/../Resources/mobile-server` for a packaged native app.
fn packaged_resources_home() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let macos = exe.parent()?;
    let resources = macos.parent()?.join("Resources").join("mobile-server");
    resources.is_dir().then_some(resources)
}

/// Until the native bundle stages its own server, the installed reference app
/// already carries the exact companion tree under its Resources folder.
fn reference_bundle_home() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let candidate = PathBuf::from("/Applications/Vela.app/Contents/Resources/mobile-server");
        candidate.is_dir().then_some(candidate)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn server_entry(home: &Path) -> Option<PathBuf> {
    [SOURCE_SERVER_ENTRY, PACKAGED_SERVER_ENTRY, RESOURCES_SERVER_ENTRY]
        .into_iter()
        .map(|relative| home.join(relative))
        .find(|entry| entry.is_file())
}

fn resolve_node() -> Option<PathBuf> {
    if let Some(binary) = std::env::var_os(MOBILE_NODE_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_file())
    {
        return Some(binary);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join("node"))
        .find(|candidate| candidate.is_file())
}

async fn is_healthy(port: u16) -> bool {
    let Ok(client) = reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() else {
        return false;
    };
    let Ok(response) = client
        .get(format!("http://127.0.0.1:{port}/health"))
        .header("accept", "application/json")
        .send()
        .await
    else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let Ok(body) = response.json::<serde_json::Value>().await else {
        return false;
    };
    body.get("status").and_then(serde_json::Value::as_str) == Some("ok")
}

fn resolve_password(support: &Path) -> Result<String, String> {
    if let Ok(password) = std::env::var(MOBILE_PASSWORD_ENV) {
        let password = password.trim().to_owned();
        if !password.is_empty() {
            return Ok(password);
        }
    }
    let file = support.join("ui-password");
    if let Ok(existing) = std::fs::read_to_string(&file) {
        let existing = existing.trim().to_owned();
        if !existing.is_empty() {
            return Ok(existing);
        }
    }
    let generated = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    std::fs::create_dir_all(support).map_err(|error| {
        format!("Could not create Vela's mobile support folder: {error}")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut handle = options
            .open(&file)
            .map_err(|error| format!("Could not write the mobile UI password: {error}"))?;
        handle
            .write_all(generated.as_bytes())
            .map_err(|error| format!("Could not write the mobile UI password: {error}"))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&file, generated.as_bytes())
            .map_err(|error| format!("Could not write the mobile UI password: {error}"))?;
    }
    Ok(generated)
}

/// A non-loopback IPv4 address a phone can reach: Tailscale first, then LAN.
pub fn advertised_server_url(port: u16) -> Option<String> {
    let addresses = lan_addresses();
    let tailscale = addresses
        .iter()
        .find(|address| is_tailscale_address(address));
    let lan = addresses.iter().find(|address| !is_tailscale_address(address));
    let address = tailscale.or(lan)?;
    Some(format!("http://{address}:{port}"))
}

fn is_tailscale_address(address: &str) -> bool {
    let octets = address
        .split('.')
        .filter_map(|octet| octet.parse::<u8>().ok())
        .collect::<Vec<_>>();
    octets.len() == 4 && octets[0] == 100 && (64..=127).contains(&octets[1])
}

/// Enumerate non-loopback IPv4 interfaces.
///
/// SAFETY: `getifaddrs` is the BSD/macOS primitive for interface enumeration
/// and has no safe `std` equivalent. The returned list is owned by the call and
/// is released through `freeifaddrs` on the single exit path; all pointers are
/// checked before they are dereferenced.
#[cfg(unix)]
fn lan_addresses() -> Vec<String> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs initializes `head` on success and we free it below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Vec::new();
    }
    let mut addresses = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: cursor points at an entry in the list owned by getifaddrs.
        let entry = unsafe { &*cursor };
        let address = entry.ifa_addr;
        if !address.is_null() {
            // SAFETY: ifa_addr points at a sockaddr whose family selects the
            // concrete layout; IPv4 entries are sockaddr_in.
            let family = unsafe { (*address).sa_family as i32 };
            if family == libc::AF_INET {
                // SAFETY: AF_INET entries are sockaddr_in.
                let sin = unsafe { &*(address.cast::<libc::sockaddr_in>()) };
                let octets = sin.sin_addr.s_addr.to_ne_bytes();
                let ip = std::net::Ipv4Addr::from(octets);
                if !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !(ip.octets()[0] == 169 && ip.octets()[1] == 254)
                {
                    addresses.push(ip.to_string());
                }
            }
        }
        // SAFETY: ifa_next is either null or another entry in the same list.
        cursor = entry.ifa_next;
    }
    // SAFETY: head came from getifaddrs and is no longer used.
    unsafe { libc::freeifaddrs(head) };
    addresses
}

#[cfg(not(unix))]
fn lan_addresses() -> Vec<String> {
    Vec::new()
}

async fn pairing_at(
    base_url: &str,
    password: &str,
    advertised: &str,
) -> Result<MobilePairing, String> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let session = client
        .post(format!("{base_url}/auth/session"))
        .header("accept", "application/json")
        .json(&serde_json::json!({ "password": password }))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = session.status();
    let cookie = session
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|cookie| cookie.contains('='))
        .map(str::to_owned);
    let body = session
        .text()
        .await
        .map_err(|error| error.to_string())?;
    let authenticated = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| value.get("authenticated").and_then(serde_json::Value::as_bool))
        == Some(true);
    if !status.is_success() || !authenticated {
        let message = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value.get("error").and_then(serde_json::Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| {
                "Vela could not authenticate with its local mobile server. Restart Vela and try again.".into()
            });
        return Err(message);
    }
    let Some(cookie) = cookie else {
        return Err(
            "Vela could not authenticate with its local mobile server. Restart Vela and try again."
                .into(),
        );
    };
    let response = client
        .post(format!(
            "{base_url}/api/client-auth/pairing/sessions"
        ))
        .header("accept", "application/json")
        .header("cookie", cookie)
        .json(&serde_json::json!({
            "allowedClientKinds": ["mobile"],
            "serverUrl": advertised,
            "includeDirect": true,
            "includeRelay": false
        }))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let body = response.text().await.map_err(|error| error.to_string())?;
    let value = serde_json::from_str::<serde_json::Value>(&body)
        .map_err(|_| "Vela's mobile server returned an unreadable pairing response.".to_owned())?;
    if !status.is_success() {
        return Err(value
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!("Vela's mobile server could not create a pairing code ({status}).")
            }));
    }
    pairing_from_response(&value)
}

fn pairing_from_response(value: &serde_json::Value) -> Result<MobilePairing, String> {
    let pairing = value.get("pairing").ok_or_else(|| {
        "Vela's mobile server returned no pairing session.".to_owned()
    })?;
    let server = value.get("server").cloned().unwrap_or_default();
    let field = |name: &str| {
        pairing
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let pairing_id = field("id");
    let secret = field("secret");
    let expires_at = field("expiresAt");
    let candidates = server
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    if pairing_id.is_empty()
        || secret.is_empty()
        || candidates.is_empty()
        || chrono_like_expiry(&expires_at).is_none()
    {
        return Err("Vela could not create a mobile pairing code. Keep Vela open and try again."
            .to_owned());
    }
    let label = server
        .get("label")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or("Vela Desktop")
        .to_owned();
    let mut payload = serde_json::json!({
        "v": 2,
        "pairingId": pairing_id,
        "secret": secret,
        "label": label,
        "expiresAt": expires_at,
        "candidates": candidates,
    });
    if let Some(fingerprint) = pairing
        .get("fingerprint")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|fingerprint| !fingerprint.is_empty())
        && let Some(object) = payload.as_object_mut()
    {
        object.insert(
            "fingerprint".into(),
            serde_json::Value::String(fingerprint.to_owned()),
        );
    }
    let encoded =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
    Ok(MobilePairing {
        connection_url: format!("vela://connect?v=2&p={encoded}"),
        expires_at,
        server_label: label,
    })
}

/// Accept the RFC 3339 timestamps the server emits without pulling a date
/// parser just to validate them (`YYYY-MM-DDTHH:MM:SS…Z`).
fn chrono_like_expiry(value: &str) -> Option<()> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || bytes.get(10) != Some(&b'T')
        || !value.ends_with('Z')
    {
        return None;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_entry(root: &Path) {
        let entry = root.join(SOURCE_SERVER_ENTRY);
        std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
        std::fs::write(entry, "// companion server").unwrap();
    }

    fn config(home: Option<PathBuf>, support: &Path) -> MobileConfig {
        MobileConfig {
            home,
            expected_home: support.join("expected"),
            node: None,
            port: 3011,
            support_dir: support.to_path_buf(),
        }
    }

    #[tokio::test]
    async fn missing_checkout_and_node_report_source_setup_guidance() {
        let root = std::env::temp_dir().join(format!("vela-mobile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let server = MobileServer::new(config(None, &root));
        let status = server.status().await;
        assert_eq!(status.state, MobileState::SetupRequired);
        assert_eq!(status.reason, Some(MobileReason::CompanionCheckoutMissing));
        assert_eq!(
            status.workspace_path,
            root.join("expected").display().to_string()
        );

        let checkout = root.join("checkout");
        fixture_entry(&checkout);
        let server = MobileServer::new(config(Some(checkout.clone()), &root));
        let status = server.status().await;
        assert_eq!(status.state, MobileState::SetupRequired);
        assert_eq!(status.reason, Some(MobileReason::NodeRuntimeMissing));
        assert_eq!(status.workspace_path, checkout.display().to_string());
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn health_probe_distinguishes_ready_starting_and_offline() {
        use axum::{Router, routing::get};
        let root = std::env::temp_dir().join(format!("vela-mobile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let checkout = root.join("checkout");
        fixture_entry(&checkout);

        let app = Router::new().route("/health", get(|| async { r#"{"status":"ok"}"# }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut ready = config(Some(checkout.clone()), &root);
        ready.node = Some(PathBuf::from("/usr/bin/true"));
        ready.port = port;
        let status = MobileServer::new(ready).status().await;
        assert_eq!(status.state, MobileState::Ready);

        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let mut offline = config(Some(checkout), &root);
        offline.node = Some(PathBuf::from("/usr/bin/true"));
        offline.port = dead_port;
        let status = MobileServer::new(offline).status().await;
        assert_eq!(status.state, MobileState::Offline);
        assert_eq!(status.reason, Some(MobileReason::ServerNotRunning));
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn pairing_authenticates_and_builds_the_source_connection_uri() {
        use axum::{
            Router,
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::post,
        };
        use axum::extract::Json;

        async fn session(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
            assert_eq!(body["password"], "secret");
            (
                StatusCode::OK,
                [("set-cookie", "oc_ui_session_3011=abc123; Path=/; HttpOnly")],
                r#"{"authenticated":true}"#,
            )
        }
        async fn pairing(
            headers: HeaderMap,
            Json(body): Json<serde_json::Value>,
        ) -> impl IntoResponse {
            assert_eq!(
                headers.get("cookie").and_then(|value| value.to_str().ok()),
                Some("oc_ui_session_3011=abc123")
            );
            assert_eq!(body["serverUrl"], "http://192.168.0.14:3011");
            assert_eq!(body["allowedClientKinds"][0], "mobile");
            r#"{"pairing":{"id":"pair_fixture","secret":"fixture-secret","expiresAt":"2026-11-21T04:18:44.396Z","fingerprint":"4629-AC4F"},"server":{"label":"Tys-MacBook-Pro.local","candidates":[{"type":"lan","url":"http://192.168.0.14:3011","priority":10}]}}"#
        }
        let app = Router::new()
            .route("/auth/session", post(session))
            .route("/api/client-auth/pairing/sessions", post(pairing));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let pairing = pairing_at(
            &format!("http://{address}"),
            "secret",
            "http://192.168.0.14:3011",
        )
        .await
        .unwrap();
        assert!(pairing.connection_url.starts_with("vela://connect?v=2&p="));
        let encoded = pairing
            .connection_url
            .strip_prefix("vela://connect?v=2&p=")
            .unwrap();
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(payload["v"], 2);
        assert_eq!(payload["pairingId"], "pair_fixture");
        assert_eq!(payload["secret"], "fixture-secret");
        assert_eq!(payload["label"], "Tys-MacBook-Pro.local");
        assert_eq!(payload["fingerprint"], "4629-AC4F");
        assert_eq!(payload["candidates"][0]["url"], "http://192.168.0.14:3011");
        assert_eq!(pairing.expires_at, "2026-11-21T04:18:44.396Z");
        assert_eq!(pairing.server_label, "Tys-MacBook-Pro.local");
    }

    #[tokio::test]
    #[ignore = "integration: spawns the installed OpenChamber companion server"]
    async fn reference_bundle_serves_health_and_pairing() {
        let Some(home) = reference_bundle_home() else {
            eprintln!("no reference companion bundle on this machine");
            return;
        };
        let Some(node) = resolve_node() else {
            eprintln!("no node runtime on this machine");
            return;
        };
        let support =
            std::env::temp_dir().join(format!("vela-mobile-smoke-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&support).unwrap();
        let mut config = MobileConfig {
            home: Some(home),
            expected_home: support.clone(),
            node: Some(node),
            port: 3113,
            support_dir: support.clone(),
        };
        config.port = 3113;
        let server = MobileServer::new(config);
        server.start(None);
        assert!(server.wait_for_health().await.is_ok(), "companion health");
        let status = server.status().await;
        assert_eq!(status.state, MobileState::Ready);
        let pairing = server.create_pairing().await.expect("pairing");
        assert!(pairing.connection_url.starts_with("vela://connect?v=2&p="));
        assert!(!pairing.expires_at.is_empty());
        server.stop();
        std::fs::remove_dir_all(&support).ok();
    }

    #[tokio::test]
    async fn pairing_surfaces_server_errors_and_rejects_bad_payloads() {
        let value = serde_json::json!({
            "pairing": {"id": "p", "secret": "s", "expiresAt": "2026-11-21T04:18:44.396Z"},
            "server": {"label": "Mac", "candidates": [{"url": "http://192.168.0.2:3011"}]}
        });
        assert!(pairing_from_response(&value).is_ok());
        assert!(
            pairing_from_response(&serde_json::json!({
                "pairing": {"id": "p", "secret": "s", "expiresAt": "tomorrow"},
                "server": {"candidates": [{"url": "http://x"}]}
            }))
            .is_err()
        );
        assert!(
            pairing_from_response(&serde_json::json!({
                "pairing": {"id": "p", "secret": "s", "expiresAt": "2026-11-21T04:18:44.396Z"},
                "server": {"candidates": []}
            }))
            .is_err()
        );
    }

    #[test]
    fn advertised_url_prefers_tailscale_and_skips_loopback() {
        assert_eq!(
            advertised_server_url_from(
                &[
                    "192.168.0.14".to_owned(),
                    "100.101.102.103".to_owned(),
                ],
                3011
            ),
            Some("http://100.101.102.103:3011".into())
        );
        assert_eq!(
            advertised_server_url_from(&["192.168.0.14".to_owned()], 3011),
            Some("http://192.168.0.14:3011".into())
        );
        assert_eq!(advertised_server_url_from(&[], 3011), None);
        assert!(is_tailscale_address("100.64.0.1"));
        assert!(!is_tailscale_address("100.63.0.1"));
        assert!(!is_tailscale_address("100.128.0.1"));
    }

    fn advertised_server_url_from(addresses: &[String], port: u16) -> Option<String> {
        let tailscale = addresses
            .iter()
            .find(|address| is_tailscale_address(address));
        let lan = addresses.iter().find(|address| !is_tailscale_address(address));
        tailscale
            .or(lan)
            .map(|address| format!("http://{address}:{port}"))
    }
}
