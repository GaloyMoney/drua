mod config;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::sleep;
use tracing::instrument;

pub use self::config::LocalSandboxConfig;
use crate::admin_client::AdminClient;
use crate::error::AdminError;
use crate::types::{Sandbox as SandboxView, SandboxSpecs};

const SANDBOXES_DIR_NAME: &str = ".sandboxes";
const READY_POLL_INTERVAL: Duration = Duration::from_millis(100);
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Child is killed on drop (kill_on_drop=true).
struct RunningSandbox {
    child: Child,
    view: SandboxView,
}

/// Spawns sandbox tool server processes locally. Each lives under
/// `<repo_root>/.sandboxes/<id>/` with a `workspace/` mounted as
/// `WORKSPACE_ROOT` and a `secrets/github-token` path.
#[derive(Clone)]
pub struct LocalAdminClient {
    config: LocalSandboxConfig,
    sandboxes_root: PathBuf,
    ready_timeout: Duration,
    sandboxes: Arc<Mutex<HashMap<String, RunningSandbox>>>,
}

impl LocalAdminClient {
    pub fn new(config: LocalSandboxConfig, repo_root: impl AsRef<Path>) -> Self {
        let sandboxes_root = std::fs::canonicalize(repo_root.as_ref())
            .unwrap_or_else(|_| repo_root.as_ref().to_path_buf())
            .join(SANDBOXES_DIR_NAME);
        Self {
            config,
            sandboxes_root,
            ready_timeout: READY_TIMEOUT,
            sandboxes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Default 30s.
    pub fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    pub fn sandboxes_root(&self) -> &Path {
        &self.sandboxes_root
    }

    #[instrument(
        name = "sandbox.admin.local.create_sandbox",
        skip(self, specs),
        fields(%name, cpu = %specs.cpu, memory = %specs.memory, disk_size = %specs.disk_size)
    )]
    pub async fn create_sandbox(
        &self,
        name: &str,
        specs: &SandboxSpecs,
    ) -> Result<SandboxView, AdminError> {
        // Specs are recorded in span fields but not enforced locally.
        let _ = specs;
        {
            let sandboxes = self.sandboxes.lock().await;
            if sandboxes.contains_key(name) {
                return Err(AdminError::AlreadyExists(name.to_string()));
            }
        }

        let sandbox_dir = self.sandboxes_root.join(name);
        let workspace = sandbox_dir.join("workspace");

        create_dir_all(&workspace).await?;

        // Mirror the K8s image entrypoint locally: when DRUA_GIT_PROXY_URL
        // is in the parent (drua-server) env, write a per-sandbox
        // gitconfig that rewrites github.com → proxy and inject an
        // Authorization header from DRUA_DEV_AGENT_TOKEN (matching the
        // dev-mode auth path the proxy accepts when
        // `oauth.dev_mode_agent_tokens=true`). Surfaces as
        // `<sandbox_dir>/gitconfig` so an operator can `cat` it to
        // verify the wiring before driving traffic.
        let proxy_url = std::env::var("DRUA_GIT_PROXY_URL")
            .ok()
            .filter(|s| !s.is_empty());
        let dev_agent_token = std::env::var("DRUA_DEV_AGENT_TOKEN")
            .ok()
            .filter(|s| !s.is_empty());
        let gitconfig_path = if let Some(proxy_url) = proxy_url.as_deref() {
            let proxy_url = proxy_url.trim_end_matches('/');
            let path = sandbox_dir.join("gitconfig");
            let mut body = format!(
                "[user]\n\
                     name = drua[bot]\n\
                     email = drua[bot]@users.noreply.github.com\n\
                 [url \"{proxy_url}/\"]\n\
                     insteadOf = https://github.com/\n\
                     insteadOf = git@github.com:\n"
            );
            if let Some(token) = dev_agent_token.as_deref() {
                body.push_str(&format!(
                    "[http \"{proxy_url}/\"]\n\
                         extraHeader = Authorization: Bearer {token}\n"
                ));
            }
            tokio::fs::write(&path, body)
                .await
                .map_err(|e| AdminError::Io {
                    path: path.display().to_string(),
                    source: e,
                })?;
            tracing::info!(
                sandbox = %name,
                gitconfig = %path.display(),
                proxy_url = %proxy_url,
                token_set = dev_agent_token.is_some(),
                "wrote per-sandbox gitconfig"
            );
            Some(path)
        } else {
            None
        };

        let port = allocate_port()?;
        let base_url = format!("http://127.0.0.1:{port}");

        // Inherit cwd so the default `cargo run -q -p sandbox-tool-server`
        // command finds the Cargo workspace when drua runs from the repo
        // root. The server uses `WORKSPACE_ROOT` env var, not cwd.
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&self.config.sandbox_spawn_cmd)
            .stdin(std::process::Stdio::null())
            .env("PORT", port.to_string())
            .env("WORKSPACE_ROOT", &workspace)
            .kill_on_drop(true);
        if let Some(path) = gitconfig_path.as_deref() {
            cmd.env("GIT_CONFIG_GLOBAL", path);
        }

        let child = cmd.spawn().map_err(AdminError::Spawn)?;

        wait_ready(port, self.ready_timeout)
            .await
            .map_err(|_| AdminError::Timeout(name.to_string()))?;

        let view = SandboxView {
            name: name.to_string(),
            phase: "Ready".to_string(),
            ready: true,
            base_url: Some(base_url),
            service_fqdn: None,
        };

        let mut sandboxes = self.sandboxes.lock().await;
        sandboxes.insert(
            name.to_string(),
            RunningSandbox {
                child,
                view: view.clone(),
            },
        );

        tracing::info!(sandbox = %name, port, "Local sandbox spawned");
        Ok(view)
    }

    #[instrument(name = "sandbox.admin.local.delete_sandbox", skip(self), fields(%name))]
    pub async fn delete_sandbox(&self, name: &str) -> Result<(), AdminError> {
        let mut sandboxes = self.sandboxes.lock().await;
        let mut sb = sandboxes
            .remove(name)
            .ok_or_else(|| AdminError::NotFound(name.to_string()))?;
        let _ = sb.child.kill().await;
        tracing::info!(sandbox = %name, "Local sandbox stopped");
        Ok(())
    }

    /// Local equivalent of the k8s PVC tear-down: removes the per-sandbox
    /// directory under `.sandboxes/<name>/` (workspace + secrets). Missing
    /// dir is a no-op so callers can run delete_sandbox + delete_pvcs
    /// even if the sandbox was never spawned.
    #[instrument(name = "sandbox.admin.local.delete_pvcs", skip(self), fields(%name))]
    pub async fn delete_pvcs(&self, name: &str) -> Result<(), AdminError> {
        let sandbox_dir = self.sandboxes_root.join(name);
        match tokio::fs::remove_dir_all(&sandbox_dir).await {
            Ok(_) => {
                tracing::info!(sandbox = %name, dir = %sandbox_dir.display(), "Local sandbox dir removed");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(AdminError::Io {
                    path: sandbox_dir.display().to_string(),
                    source: e,
                });
            }
        }
        Ok(())
    }

    pub async fn get_sandbox(&self, name: &str) -> Result<SandboxView, AdminError> {
        let sandboxes = self.sandboxes.lock().await;
        sandboxes
            .get(name)
            .map(|s| s.view.clone())
            .ok_or_else(|| AdminError::NotFound(name.to_string()))
    }

    pub async fn list_sandboxes(&self) -> Vec<SandboxView> {
        let sandboxes = self.sandboxes.lock().await;
        sandboxes.values().map(|s| s.view.clone()).collect()
    }
}

#[async_trait]
impl AdminClient for LocalAdminClient {
    async fn create_sandbox(
        &self,
        name: &str,
        specs: &SandboxSpecs,
    ) -> Result<SandboxView, AdminError> {
        LocalAdminClient::create_sandbox(self, name, specs).await
    }

    async fn delete_sandbox(&self, name: &str) -> Result<(), AdminError> {
        LocalAdminClient::delete_sandbox(self, name).await
    }

    async fn delete_pvcs(&self, name: &str) -> Result<(), AdminError> {
        LocalAdminClient::delete_pvcs(self, name).await
    }

    async fn get_sandbox(&self, name: &str) -> Result<SandboxView, AdminError> {
        LocalAdminClient::get_sandbox(self, name).await
    }

    async fn list_sandboxes(&self) -> Result<Vec<SandboxView>, AdminError> {
        Ok(LocalAdminClient::list_sandboxes(self).await)
    }

    /// `create_sandbox` already blocks until ready locally; this is just a lookup.
    async fn wait_sandbox_ready(
        &self,
        name: &str,
        _timeout: Duration,
    ) -> Result<SandboxView, AdminError> {
        self.get_sandbox(name).await
    }

    fn mount_path(&self, name: &str) -> String {
        self.sandboxes_root
            .join(name)
            .join("workspace")
            .to_string_lossy()
            .into_owned()
    }
}

/// Bind to port 0 to claim a free port. Race window between drop and child
/// bind is acceptable for local dev/test.
fn allocate_port() -> Result<u16, AdminError> {
    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").map_err(AdminError::PortAllocation)?;
    let port = listener
        .local_addr()
        .map_err(AdminError::PortAllocation)?
        .port();
    Ok(port)
}

async fn create_dir_all(path: &Path) -> Result<(), AdminError> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|source| AdminError::Io {
            path: path.display().to_string(),
            source,
        })
}

async fn wait_ready(port: u16, timeout: Duration) -> Result<(), ()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(());
        }
        sleep(READY_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_specs() -> SandboxSpecs {
        SandboxSpecs {
            cpu: "100m".into(),
            memory: "128Mi".into(),
            disk_size: "1Gi".into(),
        }
    }

    #[tokio::test]
    async fn allocate_port_returns_distinct_ports() {
        let p1 = allocate_port().unwrap();
        let p2 = allocate_port().unwrap();
        assert_ne!(p1, 0);
        assert_ne!(p1, p2);
    }

    #[tokio::test]
    async fn sandboxes_root_is_under_repo_root() {
        let tmp = std::env::temp_dir().join("sandbox-test-root");
        let client = LocalAdminClient::new(
            LocalSandboxConfig {
                sandbox_spawn_cmd: "true".into(),
            },
            &tmp,
        );
        assert_eq!(client.sandboxes_root(), tmp.join(".sandboxes"));
    }

    #[tokio::test]
    async fn create_sandbox_creates_workspace_dir() {
        let tmp = std::env::temp_dir().join("sandbox-test-dirs");
        let _ = tokio::fs::remove_dir_all(&tmp).await;
        let client = LocalAdminClient::new(
            LocalSandboxConfig {
                sandbox_spawn_cmd: "true".into(),
            },
            &tmp,
        )
        .with_ready_timeout(Duration::from_millis(200));

        // `true` exits immediately without binding, so wait_ready times out.
        let err = client
            .create_sandbox("alpha", &test_specs())
            .await
            .expect_err("should time out — `true` never binds a port");
        assert!(matches!(err, AdminError::Timeout(_)));

        // workspace should have been created before the spawn attempt;
        // the prior `secrets/` dir is gone post-M4 (memo `019dfebc`).
        let workspace = tmp.join(".sandboxes/alpha/workspace");
        assert!(workspace.is_dir(), "workspace dir not created");

        let _ = tokio::fs::remove_dir_all(&tmp).await;
    }

    #[tokio::test]
    async fn create_sandbox_rejects_duplicate_id() {
        let tmp = std::env::temp_dir().join("sandbox-test-dup");
        let _ = tokio::fs::remove_dir_all(&tmp).await;
        let client = LocalAdminClient::new(
            LocalSandboxConfig {
                sandbox_spawn_cmd: "sleep 60".into(),
            },
            &tmp,
        )
        .with_ready_timeout(Duration::from_millis(100));

        // First call times out (sleep doesn't bind), but we manually inject the
        // sandbox into the map to simulate one already running.
        let _ = client.create_sandbox("dup", &test_specs()).await;
        {
            let mut map = client.sandboxes.lock().await;
            map.insert(
                "dup".to_string(),
                RunningSandbox {
                    child: Command::new("sleep")
                        .arg("60")
                        .kill_on_drop(true)
                        .spawn()
                        .unwrap(),
                    view: SandboxView {
                        name: "dup".into(),
                        phase: "Ready".into(),
                        ready: true,
                        base_url: Some("http://127.0.0.1:1".into()),
                        service_fqdn: None,
                    },
                },
            );
        }

        let err = client
            .create_sandbox("dup", &test_specs())
            .await
            .expect_err("duplicate");
        assert!(matches!(err, AdminError::AlreadyExists(_)));

        let _ = client.delete_sandbox("dup").await;
        let _ = tokio::fs::remove_dir_all(&tmp).await;
    }

    #[tokio::test]
    async fn delete_pvcs_propagates_directory_removal_errors() {
        let tmp = std::env::temp_dir().join(format!("sandbox-test-cleanup-{}", std::process::id()));
        let client = LocalAdminClient::new(
            LocalSandboxConfig {
                sandbox_spawn_cmd: "true".into(),
            },
            &tmp,
        );
        let path = client.sandboxes_root().join("workspace");
        tokio::fs::create_dir_all(client.sandboxes_root())
            .await
            .unwrap();
        tokio::fs::write(&path, "not a directory").await.unwrap();
        let error = client.delete_pvcs("workspace").await.unwrap_err();
        assert!(matches!(error, AdminError::Io { path: failed, source }
            if failed == path.display().to_string() && source.kind() == std::io::ErrorKind::NotADirectory));
        tokio::fs::remove_file(path).await.unwrap();
        client.delete_pvcs("workspace").await.unwrap();
        tokio::fs::remove_dir_all(tmp).await.unwrap();
    }

    #[tokio::test]
    async fn delete_unknown_sandbox_returns_not_found() {
        let tmp = std::env::temp_dir().join("sandbox-test-unknown");
        let client = LocalAdminClient::new(
            LocalSandboxConfig {
                sandbox_spawn_cmd: "true".into(),
            },
            &tmp,
        );
        let err = client
            .delete_sandbox("missing")
            .await
            .expect_err("not found");
        assert!(matches!(err, AdminError::NotFound(_)));
    }
}
