use std::collections::{BTreeMap, HashMap};

use bollard::container::LogOutput;
use bollard::errors::Error as BollardError;
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, EndpointSettings, HostConfig,
    NetworkCreateRequest, NetworkingConfig, PortBinding, RestartPolicy, RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    BuildImageOptionsBuilder, CreateContainerOptionsBuilder, CreateImageOptionsBuilder,
    InspectContainerOptions, InspectImageOptions, InspectNetworkOptions,
    ListContainersOptionsBuilder, ListImagesOptionsBuilder, ListVolumesOptions, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, RemoveImageOptions, RemoveVolumeOptions,
    RenameContainerOptionsBuilder, StopContainerOptionsBuilder, TagImageOptionsBuilder,
};
use futures_util::{StreamExt, TryStreamExt};

use crate::{
    BuildRequest, ContainerInfo, ContainerSpec, ContainerState, LABEL_MANAGED, LogLine, LogStream,
    LogStreamBox, Result, Runtime, RuntimeError, RuntimeInfo, normalize_image,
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
                image_id: c.image_id.unwrap_or_default(),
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
        if !spec.ports.is_empty() {
            let mut bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
            for p in &spec.ports {
                let key = format!("{}/{}", p.container, if p.udp { "udp" } else { "tcp" });
                let binding = PortBinding {
                    host_ip: p.host_ip.map(|ip| ip.to_string()),
                    host_port: Some(p.host.to_string()),
                };
                bindings
                    .entry(key)
                    .or_default()
                    .get_or_insert_default()
                    .push(binding);
            }
            exposed = Some(bindings.keys().cloned().collect());
            host_config.port_bindings = Some(bindings);
        }
        if !spec.mounts.is_empty() {
            host_config.binds = Some(
                spec.mounts
                    .iter()
                    .map(|(vol, path)| format!("{vol}:{path}"))
                    .collect(),
            );
        }
        host_config.memory = spec.memory;
        host_config.nano_cpus = spec.nano_cpus;
        let mut networking = None;
        if let Some(net) = &spec.network {
            host_config.network_mode = Some(net.name.clone());
            networking = Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    net.name.clone(),
                    EndpointSettings {
                        aliases: Some(vec![net.alias.clone()]),
                        ..Default::default()
                    },
                )])),
            });
        }

        let body = ContainerCreateBody {
            image: Some(normalize_image(&spec.image)),
            env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(labels),
            cmd: spec.command.clone(),
            exposed_ports: exposed,
            host_config: Some(host_config),
            networking_config: networking,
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

    async fn rename(&self, id: &str, name: &str) -> Result<()> {
        let opts = RenameContainerOptionsBuilder::default().name(name).build();
        self.client()?
            .rename_container(id, opts)
            .await
            .map_err(map_err)
    }

    async fn restarts(&self, id: &str) -> Result<i64> {
        let c = self
            .client()?
            .inspect_container(id, None::<InspectContainerOptions>)
            .await
            .map_err(map_err)?;
        Ok(c.restart_count.unwrap_or_default())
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

    async fn image_id(&self, image: &str) -> Result<Option<String>> {
        match self
            .client()?
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .map_err(map_err)
        {
            Ok(i) => Ok(i.id),
            Err(RuntimeError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn tag(&self, image: &str, repo: &str, tag: &str) -> Result<()> {
        let opts = TagImageOptionsBuilder::default()
            .repo(repo)
            .tag(tag)
            .build();
        self.client()?
            .tag_image(image, Some(opts))
            .await
            .map_err(map_err)
    }

    async fn tags(&self, repo: &str) -> Result<Vec<String>> {
        let filters = HashMap::from([("reference", vec![repo.to_owned()])]);
        let opts = ListImagesOptionsBuilder::default()
            .filters(&filters)
            .build();
        let images = self.client()?.list_images(Some(opts)).await;
        Ok(images
            .map_err(map_err)?
            .iter()
            .flat_map(|i| &i.repo_tags)
            .filter_map(|t| t.strip_prefix(repo)?.strip_prefix(':'))
            .map(str::to_owned)
            .collect())
    }

    async fn untag(&self, name: &str) -> Result<()> {
        self.client()?
            .remove_image(name, None::<RemoveImageOptions>, None)
            .await
            .map(|_| ())
            .map_err(map_err)
    }

    async fn digests(&self, image: &str) -> Result<Vec<String>> {
        let found = self
            .client()?
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .map_err(map_err);
        match found {
            Ok(i) => Ok(i
                .repo_digests
                .unwrap_or_default()
                .iter()
                .filter_map(|d| d.split_once('@').map(|(_, d)| d.to_owned()))
                .collect()),
            Err(RuntimeError::NotFound(_)) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    async fn registry_digest(&self, image: &str) -> Result<String> {
        self.client()?
            .inspect_registry_image(&normalize_image(image), None)
            .await
            .map_err(map_err)?
            .descriptor
            .digest
            .ok_or_else(|| RuntimeError::Failed("the registry gave no digest".into()))
    }

    async fn build(&self, req: BuildRequest, log: &(dyn Fn(&str) + Send + Sync)) -> Result<String> {
        let args: HashMap<String, String> = req.args.into_iter().collect();
        let opts = BuildImageOptionsBuilder::default()
            .dockerfile(&req.dockerfile)
            .t(&req.tag)
            .rm(true)
            .forcerm(true)
            .buildargs(&args)
            .build();
        let client = self.client()?;
        let mut stream = client.build_image(
            opts,
            None,
            Some(bollard::body_full(bytes::Bytes::from(req.context))),
        );
        let mut partial = String::new();
        let mut built = None;
        while let Some(item) = stream.next().await {
            let info = item.map_err(map_err)?;
            if let Some(id) = info.aux.and_then(|a| a.id) {
                built = Some(id);
            }
            if let Some(detail) = info.error_detail {
                return Err(RuntimeError::Failed(
                    detail.message.unwrap_or_else(|| "build failed".into()),
                ));
            }
            let text = info.stream.or(info.status).unwrap_or_default();
            partial.push_str(&text);
            while let Some(i) = partial.find('\n') {
                let line: String = partial.drain(..=i).collect();
                let line = line.trim_end();
                if !line.is_empty() {
                    log(line);
                }
            }
        }
        if !partial.trim().is_empty() {
            log(partial.trim_end());
        }
        // The tag can move if another build of the same app finishes first; the stream's id cannot.
        if let Some(id) = built {
            return Ok(id);
        }
        self.image_id(&req.tag)
            .await?
            .ok_or_else(|| RuntimeError::Failed("the build finished without an image".into()))
    }

    async fn ensure_network(&self, name: &str) -> Result<()> {
        let client = self.client()?;
        match client
            .inspect_network(name, None::<InspectNetworkOptions>)
            .await
            .map_err(map_err)
        {
            Ok(_) => return Ok(()),
            Err(RuntimeError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        client
            .create_network(NetworkCreateRequest {
                name: name.to_owned(),
                driver: Some("bridge".into()),
                labels: Some(HashMap::from([(
                    LABEL_MANAGED.to_owned(),
                    "true".to_owned(),
                )])),
                ..Default::default()
            })
            .await
            .map(|_| ())
            .map_err(map_err)
    }

    async fn remove_network(&self, name: &str) -> Result<()> {
        ignore_not_found(self.client()?.remove_network(name).await.map_err(map_err))
    }

    async fn remove_volume(&self, name: &str) -> Result<()> {
        ignore_not_found(
            self.client()?
                .remove_volume(name, None::<RemoveVolumeOptions>)
                .await
                .map_err(map_err),
        )
    }

    async fn volumes(&self, prefix: &str) -> Result<Vec<String>> {
        let filters = HashMap::from([("name".to_owned(), vec![prefix.to_owned()])]);
        let res = self
            .client()?
            .list_volumes(Some(ListVolumesOptions {
                filters: Some(filters),
            }))
            .await
            .map_err(map_err)?;
        Ok(res
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(|v| v.name)
            .filter(|n| n.starts_with(prefix))
            .collect())
    }
}
