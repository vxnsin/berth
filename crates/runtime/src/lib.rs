use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;

use futures_util::Stream;

mod docker;

pub use docker::Docker;

pub const LABEL_MANAGED: &str = "berth.managed";
pub const LABEL_APP: &str = "berth.app";
pub const LABEL_SPEC: &str = "berth.spec";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMap {
    pub container: u16,
    pub host: u16,
    /// None is every address of the machine.
    pub host_ip: Option<IpAddr>,
    pub udp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub command: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    pub ports: Vec<PortMap>,
    /// Named volume and the path it is mounted at.
    pub mounts: Vec<(String, String)>,
    pub network: Option<NetworkAttach>,
    pub memory: Option<i64>,
    pub nano_cpus: Option<i64>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkAttach {
    pub name: String,
    pub alias: String,
}

#[derive(Debug, Clone)]
pub struct BuildRequest {
    /// A tar archive of the build context.
    pub context: Vec<u8>,
    pub dockerfile: String,
    pub tag: String,
    pub args: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerState {
    Created,
    Running,
    Restarting,
    Exited,
    Other,
}

#[derive(Debug, Clone)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub labels: BTreeMap<String, String>,
    pub state: ContainerState,
    pub status: String,
}

impl ContainerInfo {
    pub fn app(&self) -> Option<&str> {
        self.labels.get(LABEL_APP).map(String::as_str)
    }

    pub fn spec_hash(&self) -> Option<&str> {
        self.labels.get(LABEL_SPEC).map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeInfo {
    pub driver: &'static str,
    pub version: String,
    pub os: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub stream: LogStream,
    pub text: String,
}

#[derive(Debug)]
pub enum RuntimeError {
    Unavailable(String),
    NotFound(String),
    Failed(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::Unavailable(m) => f.write_str(m),
            RuntimeError::NotFound(m) => write!(f, "not found: {m}"),
            RuntimeError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for RuntimeError {}

pub type Result<T> = std::result::Result<T, RuntimeError>;
pub type LogStreamBox = Pin<Box<dyn Stream<Item = Result<LogLine>> + Send>>;

pub trait Runtime: Send + Sync + 'static {
    fn info(&self) -> impl Future<Output = Result<RuntimeInfo>> + Send;
    fn pull(&self, image: &str) -> impl Future<Output = Result<()>> + Send;
    /// Only containers carrying the berth.managed label.
    fn list(&self) -> impl Future<Output = Result<Vec<ContainerInfo>>> + Send;
    fn create(&self, spec: &ContainerSpec) -> impl Future<Output = Result<String>> + Send;
    fn start(&self, id: &str) -> impl Future<Output = Result<()>> + Send;
    fn stop(&self, id: &str) -> impl Future<Output = Result<()>> + Send;
    fn remove(&self, id: &str) -> impl Future<Output = Result<()>> + Send;
    fn rename(&self, id: &str, name: &str) -> impl Future<Output = Result<()>> + Send;
    /// How often the engine has started the container again after it exited.
    fn restarts(&self, id: &str) -> impl Future<Output = Result<i64>> + Send;
    fn logs(&self, id: &str, follow: bool, tail: usize) -> LogStreamBox;
    /// The image id, or None if the image is not on this machine.
    fn image_id(&self, image: &str) -> impl Future<Output = Result<Option<String>>> + Send;
    /// Gives an image another name.
    fn tag(&self, image: &str, repo: &str, tag: &str) -> impl Future<Output = Result<()>> + Send;
    /// Tags on this machine in a repository.
    fn tags(&self, repo: &str) -> impl Future<Output = Result<Vec<String>>> + Send;
    /// Takes a name away; the image goes with its last one.
    fn untag(&self, name: &str) -> impl Future<Output = Result<()>> + Send;
    /// Digests the image was pulled under; empty when it is not on this machine.
    fn digests(&self, image: &str) -> impl Future<Output = Result<Vec<String>>> + Send;
    /// Digest the registry has for this name now. Pulls nothing.
    fn registry_digest(&self, image: &str) -> impl Future<Output = Result<String>> + Send;
    /// Builds an image and returns its id. Every line of build output goes to `log`.
    fn build(
        &self,
        req: BuildRequest,
        log: &(dyn Fn(&str) + Send + Sync),
    ) -> impl Future<Output = Result<String>> + Send;
    fn ensure_network(&self, name: &str) -> impl Future<Output = Result<()>> + Send;
    fn remove_network(&self, name: &str) -> impl Future<Output = Result<()>> + Send;
    fn remove_volume(&self, name: &str) -> impl Future<Output = Result<()>> + Send;
    /// Names of the volumes that start with `prefix`.
    fn volumes(&self, prefix: &str) -> impl Future<Output = Result<Vec<String>>> + Send;
}

/// Docker pulls every tag of an image when none is given, so default to latest.
pub fn normalize_image(image: &str) -> String {
    let last = image.rsplit('/').next().unwrap_or(image);
    if last.contains(':') || last.contains('@') {
        image.to_owned()
    } else {
        format!("{image}:latest")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_gets_latest_only_without_tag() {
        assert_eq!(normalize_image("nginx"), "nginx:latest");
        assert_eq!(normalize_image("nginx:alpine"), "nginx:alpine");
        assert_eq!(
            normalize_image("localhost:5000/app"),
            "localhost:5000/app:latest"
        );
        assert_eq!(
            normalize_image("ghcr.io/a/b@sha256:abc"),
            "ghcr.io/a/b@sha256:abc"
        );
    }
}
