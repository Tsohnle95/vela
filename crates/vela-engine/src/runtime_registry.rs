//! Runtime registry: the `RuntimeId` → factory mapping the engine consults to
//! decide which adapter to construct.
//!
//! Selection lives in `Settings.harness`; this module is the only place that
//! translates that selection into a concrete adapter. Discovery, CLI service
//! lifecycle, sync/update and adapter construction all run before (or without)
//! an adapter instance, so they belong beside the factory rather than on
//! [`vela_core::runtime::Runtime`], which describes an already-connected
//! harness.
//!
//! Both registered runtimes are first-class: an id without a factory is still a
//! deliberate, non-fatal disconnected state, and it must never silently
//! construct the OpenCode adapter.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use vela_core::runtime::{Runtime, RuntimeCapabilities, RuntimeId};

/// One connected harness behind the seam.
pub type ActiveRuntime = Arc<dyn Runtime>;

/// A runtime this build knows how to connect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeFactory {
    OpenCode,
    DeepSeek,
}

impl RuntimeFactory {
    pub const fn runtime(self) -> RuntimeId {
        match self {
            Self::OpenCode => RuntimeId::OpenCode,
            Self::DeepSeek => RuntimeId::DeepSeek,
        }
    }

    /// Capability manifest declared by this factory, including while its
    /// adapter is not connected yet.
    pub fn capabilities(self, tui: bool) -> RuntimeCapabilities {
        match self {
            Self::OpenCode => RuntimeCapabilities::opencode(tui),
            Self::DeepSeek => RuntimeCapabilities::deepseek(),
        }
    }

    /// OpenCode keeps retrying a missing service; DSH surfaces a spawn/auth
    /// failure as an explicit disconnected state because it owns its child and
    /// cannot discover a separately-started service.
    pub const fn retries_connect(self) -> bool {
        match self {
            Self::OpenCode => true,
            Self::DeepSeek => false,
        }
    }
}

/// Every runtime that can actually connect in this build.
///
/// A `Settings.harness` id is connectable only when it appears here. Adding a
/// factory is the whole registration step for a new adapter.
pub const FACTORIES: [RuntimeFactory; 2] = [RuntimeFactory::OpenCode, RuntimeFactory::DeepSeek];

/// Look up the factory for a selection. `None` means Settings accepts the id
/// but this build has no runtime for it.
pub fn factory(runtime: RuntimeId) -> Option<RuntimeFactory> {
    FACTORIES
        .into_iter()
        .find(|factory| factory.runtime() == runtime)
}

/// Teardown for a runtime whose adapter owns OS resources.
///
/// The trait object cannot be shut down because `Runtime` is transport-only;
/// the registry keeps the concrete adapter alongside it.
pub struct RuntimeShutdown {
    inner: RuntimeShutdownInner,
}

enum RuntimeShutdownInner {
    DeepSeek(Arc<vela_dsh::DshRuntime>),
}

impl RuntimeShutdown {
    /// Stop streams, close the transport and reap the child, if any. Errors are
    /// logged rather than blocking a harness switch or app quit.
    pub async fn shutdown(self) {
        match self.inner {
            RuntimeShutdownInner::DeepSeek(runtime) => {
                if let Err(error) = runtime.shutdown().await {
                    tracing::warn!(%error, "DeepSeek Harness runtime did not shut down cleanly");
                }
            }
        }
    }
}

/// A bootstrapped adapter plus the discovery result it connected to.
pub struct RuntimeConnection {
    pub runtime: ActiveRuntime,
    /// OpenCode publishes an authenticated HTTP endpoint. DSH owns a local
    /// child/mux and has no OpenCode endpoint to publish.
    pub endpoint: Option<vela_opencode::Endpoint>,
    pub shutdown: Option<RuntimeShutdown>,
}

/// Per-runtime bootstrap bound to this engine's CLI configuration.
///
/// The registry is cheap to clone into the connection/reconnect workers.
#[derive(Clone)]
pub struct RuntimeRegistry {
    program: PathBuf,
    dsh_program: PathBuf,
}

impl RuntimeRegistry {
    pub fn new(program: impl Into<PathBuf>, dsh_program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            dsh_program: dsh_program.into(),
        }
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn supports(&self, runtime: RuntimeId) -> bool {
        factory(runtime).is_some()
    }

    /// Manifest for a selection, whether connected or not. A runtime without
    /// a factory publishes the neutral manifest, never another runtime's.
    pub fn capabilities(&self, runtime: RuntimeId, tui: bool) -> RuntimeCapabilities {
        factory(runtime).map_or_else(RuntimeCapabilities::neutral, |factory| {
            factory.capabilities(tui)
        })
    }

    /// The explicit, user-facing reason a selection is not connected. Stable
    /// because Settings displays it verbatim.
    pub fn unavailable_message(runtime: RuntimeId) -> String {
        format!("{} runtime is not connected yet", runtime.label())
    }

    /// Discover (or start) the runtime's service and construct its adapter.
    /// Runs inside the engine's async connect worker, never on the GPUI thread.
    pub async fn connect(
        &self,
        runtime: RuntimeId,
        service_file: &Path,
    ) -> Result<RuntimeConnection, String> {
        let factory = factory(runtime).ok_or_else(|| Self::unavailable_message(runtime))?;
        match factory {
            RuntimeFactory::OpenCode => {
                let connecting = vela_opencode::service::connect_at_with_program(
                    service_file,
                    &self.program,
                );
                let (client, endpoint) =
                    tokio::time::timeout(Duration::from_secs(70), connecting)
                        .await
                        .map_err(|_| "The OpenCode connection timed out.".to_owned())?
                        .map_err(|error| error.to_string())?;
                Ok(RuntimeConnection {
                    runtime: Arc::new(client),
                    endpoint: Some(endpoint),
                    shutdown: None,
                })
            }
            RuntimeFactory::DeepSeek => {
                // DSH owns its child process and mux; `connect_with` is the
                // async construction seam (tests use `attach` directly).
                let runtime = vela_dsh::DshRuntime::connect_with(vela_dsh::DshProcessConfig {
                    binary: self.dsh_program.clone(),
                    ..Default::default()
                })
                .await
                .map_err(|error| error.to_string())?;
                let concrete = Arc::new(runtime);
                Ok(RuntimeConnection {
                    runtime: concrete.clone(),
                    endpoint: None,
                    shutdown: Some(RuntimeShutdown {
                        inner: RuntimeShutdownInner::DeepSeek(concrete),
                    }),
                })
            }
        }
    }

    /// Construct the adapter for an OpenCode endpoint discovery already
    /// produced (the sync/update path). DSH has no OpenCode endpoint: it is
    /// constructed asynchronously by [`Self::connect`].
    pub fn connect_adapter(
        &self,
        runtime: RuntimeId,
        endpoint: &vela_opencode::Endpoint,
    ) -> Result<ActiveRuntime, String> {
        match factory(runtime).ok_or_else(|| Self::unavailable_message(runtime))? {
            RuntimeFactory::OpenCode => vela_opencode::Client::new(endpoint.clone())
                .map(|client| Arc::new(client) as ActiveRuntime)
                .map_err(|error| error.to_string()),
            RuntimeFactory::DeepSeek => {
                Err("The DeepSeek Harness runtime is constructed asynchronously.".to_owned())
            }
        }
    }

    /// Re-discover the runtime's service for a reconnect attempt. `None` means
    /// the runtime has no separately-discoverable service (DSH owns its child
    /// and reconnects inside its own adapter).
    pub async fn reconnect(
        &self,
        runtime: RuntimeId,
        service_file: &Path,
    ) -> Option<Result<RuntimeConnection, String>> {
        match factory(runtime)? {
            RuntimeFactory::OpenCode => {
                let endpoint = vela_opencode::service::discover_at(service_file).await?;
                Some(self.connect_adapter(runtime, &endpoint).map(|runtime| {
                    RuntimeConnection {
                        runtime,
                        endpoint: Some(endpoint),
                        shutdown: None,
                    }
                }))
            }
            RuntimeFactory::DeepSeek => None,
        }
    }

    /// Sync/update the runtime's installed CLI and shared service. This runs
    /// before an adapter instance exists, which is why it is not a `Runtime`
    /// method.
    pub async fn manage(
        &self,
        runtime: RuntimeId,
        action: crate::runtime::RuntimeAction,
        service_file: PathBuf,
    ) -> Result<crate::runtime::RuntimeSync, String> {
        match factory(runtime).ok_or_else(|| Self::unavailable_message(runtime))? {
            RuntimeFactory::OpenCode => {
                crate::runtime::manage(&self.program, action, service_file).await
            }
            RuntimeFactory::DeepSeek => {
                Err("DeepSeek Harness does not use Vela-managed sync or update.".to_owned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vela_core::runtime::RuntimeError;

    #[test]
    fn every_supported_harness_registers_its_own_manifest() {
        for runtime in RuntimeId::ALL {
            assert!(factory(runtime).is_some(), "{runtime:?} has no factory");
        }
        let registry = RuntimeRegistry::new("opencode", "dsh");
        assert_eq!(
            registry.capabilities(RuntimeId::DeepSeek, true),
            RuntimeCapabilities::deepseek()
        );
        let dsh = registry.capabilities(RuntimeId::DeepSeek, true);
        assert!(dsh.models && dsh.permissions && dsh.session_resume);
        assert!(!dsh.attachments && !dsh.commands && !dsh.agents && !dsh.tui);
        assert!(!dsh.provider_credentials && !dsh.session_fork && !dsh.steering);
        assert_eq!(
            registry.capabilities(RuntimeId::OpenCode, true),
            RuntimeCapabilities::opencode(true)
        );
    }

    #[test]
    fn connect_retry_policy_and_typed_unsupported_errors_are_distinct() {
        assert!(RuntimeFactory::OpenCode.retries_connect());
        assert!(!RuntimeFactory::DeepSeek.retries_connect());
        assert_eq!(factory(RuntimeId::DeepSeek), Some(RuntimeFactory::DeepSeek));
        assert!(!RuntimeCapabilities::deepseek().tui);
        assert!(RuntimeError::unsupported("x").is_unsupported());
        assert!(!RuntimeError::new("boom").is_unsupported());
    }

    #[tokio::test]
    async fn dsh_spawn_failure_is_a_clear_error_and_never_builds_opencode() {
        let registry = RuntimeRegistry::new("opencode", "/nonexistent/vela-dsh-fixture");
        let error = match registry
            .connect(RuntimeId::DeepSeek, Path::new("/nonexistent/service.json"))
            .await
        {
            Ok(_) => panic!("a missing dsh binary must not connect"),
            Err(error) => error,
        };
        assert!(
            error.contains("DeepSeek Harness"),
            "the error must name the selected runtime: {error}"
        );
    }
}
