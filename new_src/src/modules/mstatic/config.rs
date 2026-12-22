use serde::{Deserialize, Serialize};
use serde_inline_default::serde_inline_default;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::IpAddr,
    path::{Path, PathBuf},
};
use toml::Value;
use tracing::{error, warn};

use crate::core::{
    BindSpec, ConfigValidationResult,
    collision_checker::{BindAddress, Protocol},
};

#[derive(Debug, Clone, Serialize, Deserialize, Hash, PartialEq, Eq)]
pub struct SslConfig {
    pub cert: Option<String>,
    pub key: Option<String>,
    pub acme: Option<bool>,
    pub acme_email: Option<String>,
    pub acme_domains: Option<Vec<String>>,
    pub acme_cache: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Hash, PartialEq, Eq, Clone)]
#[serde(rename_all = "lowercase")]
pub enum HttpVersion {
    #[serde(rename = "http/0.9", alias = "http09")]
    Http09,
    #[serde(rename = "http/1.1", alias = "http1")]
    Http1,
    #[serde(rename = "http/2.0", alias = "http2")]
    Http2,
    Auto,
}

#[serde_inline_default]
#[derive(Debug, Serialize, Deserialize, Hash, PartialEq, Eq, Clone)]
pub struct RootDirConfig {
    pub path: PathBuf,
    #[serde_inline_default("index.html".to_string())]
    pub index_file: String,
    pub fallback_file: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize, Hash, PartialEq, Eq, Clone)]
#[serde(untagged)]
pub enum Files {
    SimpleRootDir(PathBuf),
    RootDir(RootDirConfig),
    Map(BTreeMap<String, PathBuf>),
}

#[derive(Debug, Serialize, Deserialize, Hash, PartialEq, Eq, Clone)]
#[serde(tag = "protocol", rename_all = "lowercase")]
pub enum TransportProtocol {
    Tcp {
        ssl: Option<SslConfig>,
        http_version: HttpVersion,
        files: Files,
    },
    Http3 {
        ssl: SslConfig,
        files: Files,
    },
    RawUdp {
        path: PathBuf,
    },
    RawTcp {
        ssl: Option<SslConfig>,
        path: PathBuf,
    },
}

impl TransportProtocol {
    pub fn files(&self) -> Option<&Files> {
        match self {
            Self::Tcp { files, .. } | Self::Http3 { files, .. } => Some(files),
            _ => None,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::RawUdp { path } | Self::RawTcp { path, .. } => Some(path),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Hash, PartialEq, Eq, Clone)]
pub struct StaticConfig {
    pub name: String,
    pub host: String,
    pub bind_addr: Option<IpAddr>,
    pub port: u16,
    pub mode: TransportProtocol,
}

pub fn validate_static_configs(
    configs: &[(PathBuf, Value)],
    _just: bool,
) -> ConfigValidationResult {
    let mut has_errors = false;
    let mut seen_names = HashMap::new();
    let mut binds: Vec<BindSpec> = Vec::new();
    let mut seen_binds: HashMap<(BindAddress, Protocol, u16), bool> = HashMap::new();
    let mut problem_files = HashSet::new();

    let config_values: Vec<_> = configs
        .iter()
        .flat_map(|(path, value)| {
            value.get("configs").and_then(Value::as_array).map_or_else(
                || vec![(path, value)],
                |entries| entries.iter().map(|entry| (path, entry)).collect(),
            )
        })
        .collect();

    for (idx, (path_config, value)) in config_values.into_iter().enumerate() {
        let config: StaticConfig = match StaticConfig::deserialize(value.clone()) {
            Ok(config) => config,
            Err(err) => {
                error!(
                    config_idx = idx,
                    file = %path_config.display(),
                    error = %err,
                    "Failed to deserialize static configuration"
                );
                has_errors = true;
                problem_files.insert(path_config.clone());
                continue;
            }
        };

        if let Some(prev_idx) = seen_names.insert(config.name.clone(), idx) {
            error!(
                config_idx = idx,
                duplicate_name = %config.name,
                "Duplicate 'name' field found. Previously defined at index {}",
                prev_idx
            );
            has_errors = true;
            problem_files.insert(path_config.clone());
        }

        let addr = match config.bind_addr {
            Some(addr) => BindAddress::Specific(addr),
            None => BindAddress::Wildcard,
        };
        let proto = match &config.mode {
            TransportProtocol::Tcp { .. } | TransportProtocol::RawTcp { .. } => Protocol::Tcp,
            TransportProtocol::Http3 { .. } | TransportProtocol::RawUdp { .. } => Protocol::Udp,
        };
        let binding = (addr, proto, config.port);
        let is_http_tcp = matches!(&config.mode, TransportProtocol::Tcp { .. });
        if let Some(previous_is_http_tcp) = seen_binds.get(&binding) {
            if !is_http_tcp || !previous_is_http_tcp {
                error!(
                    config_idx = idx,
                    port = config.port,
                    "Multiple static listeners use the same bind address and protocol"
                );
                has_errors = true;
                problem_files.insert(path_config.clone());
            }
        } else {
            seen_binds.insert(binding, is_http_tcp);
            binds.push(BindSpec {
                addr,
                proto,
                port: config.port,
            });
        }

        if let Some(files) = config.mode.files() {
            let (paths_ok, _) = check_files_exist(files, idx);
            if !paths_ok {
                has_errors = true;
                problem_files.insert(path_config.clone());
            }
        }

        if let Some(path) = config.mode.path()
            && !path.exists()
        {
            warn!(
                config_idx = idx,
                file_path = %path.display(),
                "Path does not exist for raw transport mode"
            );
            problem_files.insert(path_config.clone());
        }

        let acme_unsupported = match &config.mode {
            TransportProtocol::Http3 { ssl, .. }
            | TransportProtocol::RawTcp { ssl: Some(ssl), .. } => ssl.acme.unwrap_or(false),
            _ => false,
        };
        if acme_unsupported {
            error!(
                config_idx = idx,
                service = %config.name,
                "ACME is unsupported for this static transport mode"
            );
            has_errors = true;
            problem_files.insert(path_config.clone());
        }
    }

    ConfigValidationResult {
        success: !has_errors,
        binds,
        problem_files: if problem_files.is_empty() {
            None
        } else {
            Some(problem_files.into_iter().collect())
        },
    }
}

fn check_files_exist(files: &Files, config_idx: usize) -> (bool, u16) {
    let mut has_errors = false;
    let mut warnings = 0;

    let check_path = |path: &Path, key_desc: &str| -> u16 {
        if !path.exists() {
            warn!(
                config_idx = config_idx,
                file_path = %path.display(),
                "File path does not exist for {}",
                key_desc
            );
            1
        } else {
            0
        }
    };

    match files {
        Files::SimpleRootDir(path) => {
            warnings += check_path(path, "root directory");
        }
        Files::RootDir(config) => {
            warnings += check_path(&config.path, "root directory path");
            if let Some(fallback) = &config.fallback_file {
                warnings += check_path(fallback, "fallback file");
            }
        }
        Files::Map(map) => {
            for (key, path) in map {
                if key.trim().is_empty() {
                    error!(
                        config_idx = config_idx,
                        "Empty key found in 'files' map. Keys must be non-empty strings."
                    );
                    has_errors = true;
                }
                warnings += check_path(path, &format!("key '{key}'"));
            }
        }
    }

    (!has_errors, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_wrapped_tcp_configs_and_deduplicates_bindings() {
        let value: Value = toml::from_str(
            r#"
            mode = "static"

            [[configs]]
            name = "first"
            host = "first.example.com"
            port = 8080
            [configs.mode]
            protocol = "tcp"
            http_version = "auto"
            files = "/tmp"

            [[configs]]
            name = "second"
            host = "second.example.com"
            port = 8080
            [configs.mode]
            protocol = "tcp"
            http_version = "auto"
            files = "/tmp"
            "#,
        )
        .unwrap();

        let result = validate_static_configs(&[(PathBuf::from("static.toml"), value)], true);
        assert!(result.success);
        assert_eq!(result.binds.len(), 1);
        assert!(result.problem_files.is_none());
    }
}
