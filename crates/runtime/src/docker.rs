use std::collections::{BTreeMap, HashMap};

use bollard::container::LogOutput;
use bollard::errors::Error as BollardError;
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, HostConfig, PortBinding, RestartPolicy,
    RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, ListContainersOptionsBuilder,
    LogsOptionsBuilder, RemoveContainerOptionsBuilder, StopContainerOptionsBuilder,
};
use futures_util::{StreamExt, TryStreamExt};

use crate::{
    ContainerInfo, ContainerSpec, ContainerState, LABEL_MANAGED, LogLine, LogStream, LogStreamBox,
    Result, Runtime, RuntimeError, RuntimeInfo, normalize_image,
};

#[derive(Clone)]
pub struct Docker {
    inner: Option<bollard::Docker>,
    connect_error: Option<String>,
}

impl Docker {
    /// Honours DOCKER_HOST, otherwise the local socket or named pipe.
    pub fn connect() -> Self {
        match bollard::Docker::connect_with_defaults() {
            Ok(d) => Docker {
                inner: Some(d),
                connect_error: None,
            },
            Err(e) => Docker {
                inner: None,
                connect_error: Some(e.to_string()),
            },
        }
    }

    fn client(&self) -> Result<&bollard::Docker> {
        self.inner.as_ref().ok_or_else(|| {
            RuntimeError::Unavailable(format!(
                "cannot connect to Docker: {}",
                self.connect_error.as_deref().unwrap_or("unknown error")
            ))
        })
    }
}

fn map_err(e: BollardError) -> RuntimeError {
    match e {
        BollardError::DockerResponseServerError {
            status_code: 404,
            message,
        } => RuntimeError::NotFound(message),
        BollardError::DockerResponseServerError { message, .. } => RuntimeError::Failed(message),
        BollardError::DockerStreamError { error } => RuntimeError::Failed(error),
        other => {
            let text = other.to_string();
            if is_connect_error(&text) {
                unavailable()
            } else {
                RuntimeError::Failed(text)
            }
        }
    }
}

fn unavailable() -> RuntimeError {
    RuntimeError::Unavailable("Docker is not reachable. Is the Docker engine running?".into())
}

fn is_connect_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    ["connect", "no such file", "pipe", "refused", "socket"]
        .iter()
        .any(|k| t.contains(k))
}

fn ignore_not_found(r: Result<()>) -> Result<()> {
    match r {
        Err(RuntimeError::NotFound(_)) => Ok(()),
        other => other,
    }
}

impl Runtime for Docker {
    async fn info(&self) -> Result<RuntimeInfo> {
        let v = self.client()?.version().await.map_err(map_err)?;
        Ok(RuntimeInfo {
            driver: "docker",
            version: v.version.unwrap_or_default(),
            os: v.os.unwrap_or_default(),
        })
    }

    async fn pull(&self, image: &str) -> Result<()> {
        let image = normalize_image(image);
        let opts = CreateImageOptionsBuilder::default()
            .from_image(&image)
            .build();
        let mut stream = self.client()?.create_image(Some(opts), None, None);
        while let Some(item) = stream.next().await {
            item.map_err(map_err)?;
        }
        Ok(())
    }

    async fn list(&self) -> Result<Vec<ContainerInfo>> {
        let mut filters = HashMap::new();
        filters.insert("label", vec![format!("{LABEL_MANAGED}=true")]);
        let opts = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();
        let list = self
            .client()?
            .list_containers(Some(opts))
            .await
            .map_err(map_err)?;
        Ok(list
            .into_iter()
            .map(|c| ContainerInfo {
                id: c.id.unwrap_or_default(),
                name: c
                    .names
                    .and_then(|n| n.into_iter().next())
                    .map(|n| n.trim_start_matches('/').to_owned())
                    .unwrap_or_default(),
                image: c.image.unwrap_or_default(),
                labels: c
                    .labels
                    .unwrap_or_default()
                    .into_iter()
                    .collect::<BTreeMap<_, _>>(),
                state: match c.state {
                    Some(ContainerSummaryStateEnum::CREATED) => ContainerState::Created,
                    Some(ContainerSummaryStateEnum::RUNNING) => ContainerState::Running,
                    Some(ContainerSummaryStateEnum::RESTARTING) => ContainerState::Restarting,
                    Some(ContainerSummaryStateEnum::EXITED) => ContainerState::Exited,
                    _ => ContainerState::Other,
                },
                status: c.status.unwrap_or_default(),
            })
            .collect())
    }

    async fn create(&self, spec: &ContainerSpec) -> Result<String> {
        let mut labels: HashMap<String, String> = spec.labels.clone().into_iter().collect();
        labels.insert(LABEL_MANAGED.into(), "true".into());

        let mut host_config = HostConfig {
            restart_policy: Some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                maximum_retry_count: None,
            }),
            ..Default::default()
        };
        let mut exposed = None;
        if let Some(p) = &spec.port {
            let key = format!("{}/tcp", p.container);
            exposed = Some(vec![key.clone()]);
            let mut bindings = HashMap::new();
            bindings.insert(
                key,
                Some(vec![PortBinding {
                    host_ip: Some(p.host_ip.to_string()),
                    host_port: Some(p.host.to_string()),
                }]),
            );
            host_config.port_bindings = Some(bindings);
        }

        let body = ContainerCreateBody {
            image: Some(normalize_image(&spec.image)),
            env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(labels),
            exposed_ports: exposed,
            host_config: Some(host_config),
            ..Default::default()
        };
        let opts = CreateContainerOptionsBuilder::default()
            .name(&spec.name)
            .build();
        let res = self
            .client()?
            .create_container(Some(opts), body)
            .await
            .map_err(map_err)?;
        Ok(res.id)
    }

    async fn start(&self, id: &str) -> Result<()> {
        self.client()?
            .start_container(id, None)
            .await
            .map(|_| ())
            .map_err(map_err)
    }

    async fn stop(&self, id: &str) -> Result<()> {
        let opts = StopContainerOptionsBuilder::default().t(10).build();
        ignore_not_found(
            self.client()?
                .stop_container(id, Some(opts))
                .await
                .map(|_| ())
                .map_err(map_err),
        )
    }

    async fn remove(&self, id: &str) -> Result<()> {
        let opts = RemoveContainerOptionsBuilder::default().force(true).build();
        ignore_not_found(
            self.client()?
                .remove_container(id, Some(opts))
                .await
                .map_err(map_err),
        )
    }

    fn logs(&self, id: &str, follow: bool, tail: usize) -> LogStreamBox {
        let client = match self.client() {
            Ok(c) => c.clone(),
            Err(e) => return Box::pin(futures_util::stream::once(async move { Err(e) })),
        };
        let opts = LogsOptionsBuilder::default()
            .follow(follow)
            .stdout(true)
            .stderr(true)
            .tail(&tail.to_string())
            .build();
        let stream = client
            .logs(id, Some(opts))
            .map_err(map_err)
            .filter_map(|item| async move {
                match item {
                    Ok(LogOutput::StdOut { message }) | Ok(LogOutput::Console { message }) => {
                        Some(Ok(LogLine {
                            stream: LogStream::Stdout,
                            text: String::from_utf8_lossy(&message).into_owned(),
                        }))
                    }
                    Ok(LogOutput::StdErr { message }) => Some(Ok(LogLine {
                        stream: LogStream::Stderr,
                        text: String::from_utf8_lossy(&message).into_owned(),
                    })),
                    Ok(LogOutput::StdIn { .. }) => None,
                    Err(e) => Some(Err(e)),
                }
            });
        Box::pin(stream)
    }
}
