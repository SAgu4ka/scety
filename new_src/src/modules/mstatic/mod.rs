use crate::{
    DynResult,
    core::{ConfigValidationResult, Module, collision_checker::Protocol},
    modules::mstatic::config::{StaticConfig, TransportProtocol, validate_static_configs},
};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use toml::Value;
use tracing::{error, warn};

pub mod config;
pub mod listeners;
pub mod read_configs;

pub struct StaticModule {
    inner: Arc<StaticModuleInner>,
    configs: Mutex<Vec<StaticConfig>>,
}

pub struct StaticModuleInner {
    ip: IpAddr,
}

impl StaticModuleInner {
    pub fn new(ip: IpAddr) -> Self {
        Self { ip }
    }

    pub async fn start_port(
        &self,
        port: u16,
        configs: Vec<StaticConfig>,
        token: CancellationToken,
    ) {
        if configs.len() == 1 {
            match &configs[0].mode {
                TransportProtocol::RawTcp { ssl, path } => {
                    self.start_raw_tcp_port(port, ssl, path, token).await;
                    return;
                }
                TransportProtocol::RawUdp { path } => {
                    self.start_raw_udp_port(port, path, token).await;
                    return;
                }
                TransportProtocol::Http3 { ssl, files } => {
                    self.start_http3_port(port, ssl, files, token).await;
                    return;
                }
                TransportProtocol::Tcp {
                    ssl,
                    http_version,
                    files,
                } => {
                    self.start_tcp_port(port, &configs[0].host, ssl, files, http_version, token)
                        .await;
                    return;
                }
            }
        } else {
            self.start_tcp_listener(port, configs, token).await;
        }
    }

    pub fn get_ip(&self) -> IpAddr {
        self.ip
    }
}

impl StaticModule {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StaticModuleInner::new([0, 0, 0, 0].into())),
            configs: Mutex::new(Vec::new()),
        }
    }

    fn start(&self, token: CancellationToken) -> JoinSet<()> {
        let configs = match self.configs.lock() {
            Ok(configs) => configs.clone(),
            Err(error) => {
                error!(%error, "Static configuration lock is poisoned");
                return JoinSet::new();
            }
        };
        if configs.is_empty() {
            warn!("No valid static configurations remain after validation");
            return JoinSet::new();
        }
        let mut by_bind: HashMap<(IpAddr, u16, Protocol), Vec<StaticConfig>> = HashMap::new();
        for config in configs {
            let ip = config.bind_addr.unwrap_or_else(|| self.inner.get_ip());
            let protocol = match &config.mode {
                TransportProtocol::Tcp { .. } | TransportProtocol::RawTcp { .. } => Protocol::Tcp,
                TransportProtocol::Http3 { .. } | TransportProtocol::RawUdp { .. } => Protocol::Udp,
            };
            by_bind
                .entry((ip, config.port, protocol))
                .or_default()
                .push(config);
        }

        let mut listeners = JoinSet::new();
        for ((ip, port, _), configs) in by_bind {
            let listener_token = token.child_token();
            let inner = Arc::new(StaticModuleInner::new(ip));
            listeners.spawn(async move { inner.start_port(port, configs, listener_token).await });
        }
        listeners
    }
}

#[async_trait::async_trait]
impl Module for StaticModule {
    fn config_type_name(&self) -> &str {
        "static"
    }

    fn check_config(&self, configs: &[(PathBuf, Value)], just: bool) -> ConfigValidationResult {
        let result = validate_static_configs(configs, just);
        if !just && result.success {
            let parsed = configs
                .iter()
                .flat_map(|(_, value)| {
                    value
                        .get("configs")
                        .and_then(Value::as_array)
                        .map_or_else(|| vec![value], |entries| entries.iter().collect())
                })
                .map(|value| StaticConfig::deserialize(value.clone()))
                .collect::<Result<Vec<_>, _>>();
            match parsed {
                Ok(parsed) => match self.configs.lock() {
                    Ok(mut stored) => *stored = parsed,
                    Err(error) => {
                        error!(%error, "Failed to save static configurations");
                        return ConfigValidationResult {
                            success: false,
                            binds: result.binds,
                            problem_files: Some(
                                configs.iter().map(|(path, _)| path.clone()).collect(),
                            ),
                        };
                    }
                },
                Err(error) => {
                    error!(%error, "Failed to deserialize static configurations after validation");
                    return ConfigValidationResult {
                        success: false,
                        binds: result.binds,
                        problem_files: Some(configs.iter().map(|(path, _)| path.clone()).collect()),
                    };
                }
            }
        }
        result
    }

    async fn run(
        &mut self,
        token: CancellationToken,
        reload_rx: tokio::sync::mpsc::Receiver<Vec<(PathBuf, Value)>>,
    ) -> DynResult<()> {
        let mut listeners_token = token.child_token();
        let mut listeners = self.start(listeners_token.clone());
        let mut reload_rx = reload_rx;

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    listeners_token.cancel();
                    while listeners.join_next().await.is_some() {}
                    return Ok(());
                }
                configs = reload_rx.recv() => match configs {
                    Some(configs) => {
                        let result = self.check_config(&configs, false);
                        if !result.success {
                            if let Some(paths) = result.problem_files {
                                for path in paths {
                                    error!(file = ?path, "Rejected invalid static configuration during reload");
                                }
                            }
                            continue;
                        }
                        listeners_token.cancel();
                        while listeners.join_next().await.is_some() {}
                        listeners_token = token.child_token();
                        listeners = self.start(listeners_token.clone());
                    }
                    None => {
                        listeners_token.cancel();
                        while listeners.join_next().await.is_some() {}
                        return Ok(());
                    }
                },
                result = listeners.join_next(), if !listeners.is_empty() => {
                    if let Some(Err(error)) = result {
                        return Err(error.into());
                    }
                }
            }
        }
    }
}
