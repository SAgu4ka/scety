use crate::{
    core::host_router::HostRouter,
    modules::mstatic::{
        StaticModuleInner,
        config::{Files, HttpVersion, SslConfig, StaticConfig, TransportProtocol},
    },
};
use futures::StreamExt;
use std::{path::Path, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
};
use tokio_rustls::TlsAcceptor;
use tokio_rustls_acme::AcmeConfig;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

impl StaticModuleInner {
    pub async fn start_tcp_port(
        &self,
        port: u16,
        host: &str,
        ssl: &Option<SslConfig>,
        files: &Files,
        http_version: &HttpVersion,
        token: CancellationToken,
    ) {
        if ssl.is_some() {
            self.start_tcp_listener_with_tls(port, host, ssl, files, http_version, token)
                .await;
        } else {
            self.start_tcp_listener_without_tls(port, host, files, http_version, token)
                .await;
        }
    }

    async fn start_tcp_listener_with_tls(
        &self,
        port: u16,
        host: &str,
        ssl: &Option<SslConfig>,
        files: &Files,
        http_version: &HttpVersion,
        token: CancellationToken,
    ) {
        let Some(ssl) = ssl else {
            return;
        };
        let config = make_tcp_config(port, host, Some(ssl.clone()), files, http_version);
        if ssl.acme.unwrap_or(false) {
            self.start_acme_http_port(port, config, ssl, token).await;
            return;
        }
        let Some(acceptor) = self.load_tls_acceptor(ssl) else {
            error!(
                port,
                "Failed to load TLS certificate and key for static listener"
            );
            return;
        };
        let ip = self.get_ip();
        let listener = match TcpListener::bind((ip, port)).await {
            Ok(listener) => listener,
            Err(error) => {
                error!(%error, bind=%ip, port, "TLS static listener bind failed");
                return;
            }
        };
        let router = make_router(std::slice::from_ref(&config));
        let configs = Arc::new(vec![config]);
        info!(address = ?listener.local_addr(), "TLS static listener started");
        accept_tcp(listener, router, configs, Some(acceptor), token).await;
    }

    async fn start_tcp_listener_without_tls(
        &self,
        port: u16,
        host: &str,
        files: &Files,
        http_version: &HttpVersion,
        token: CancellationToken,
    ) {
        let ip = self.get_ip();
        let listener = match TcpListener::bind((ip, port)).await {
            Ok(listener) => listener,
            Err(error) => {
                error!(%error, port, "Static listener bind failed");
                return;
            }
        };
        let config = make_tcp_config(port, host, None, files, http_version);
        let router = make_router(std::slice::from_ref(&config));
        let configs = Arc::new(vec![config]);
        info!(address = ?listener.local_addr(), "Static listener started");
        accept_tcp(listener, router, configs, None, token).await;
    }

    async fn start_acme_http_port(
        &self,
        port: u16,
        config: StaticConfig,
        ssl: &SslConfig,
        token: CancellationToken,
    ) {
        let domains = ssl.acme_domains.clone().unwrap_or_default();
        let email = ssl.acme_email.clone().unwrap_or_default();
        let cache = ssl
            .acme_cache
            .clone()
            .unwrap_or_else(|| format!("{}/acme-cache", crate::MAIN_SCETY_PATH));
        let acme = AcmeConfig::new(domains)
            .contact_push(format!("mailto:{email}"))
            .cache(tokio_rustls_acme::caches::DirCache::new(cache));
        let ip = self.get_ip();
        let listener = match TcpListener::bind((ip, port)).await {
            Ok(listener) => listener,
            Err(error) => {
                error!(%error, bind=%ip, port, "ACME static listener bind failed");
                return;
            }
        };
        let mut incoming = acme.incoming(
            tokio_stream::wrappers::TcpListenerStream::new(listener),
            vec![b"http/1.1".to_vec()],
        );
        let router = make_router(std::slice::from_ref(&config));
        let configs = Arc::new(vec![config]);

        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                result = incoming.next() => match result {
                    Some(Ok(stream)) => {
                        let router = Arc::clone(&router);
                        let configs = Arc::clone(&configs);
                        tokio::spawn(async move {
                            serve_connection(stream, router, configs).await;
                        });
                    }
                    Some(Err(error)) => warn!(%error, port, "ACME static handshake failed"),
                    None => break,
                }
            }
        }
    }

    pub async fn start_tcp_listener(
        &self,
        port: u16,
        configs: Vec<StaticConfig>,
        token: CancellationToken,
    ) {
        if !configs
            .iter()
            .all(|config| matches!(config.mode, TransportProtocol::Tcp { .. }))
        {
            error!(
                port,
                "Only HTTP/TCP services can share a static TCP listener"
            );
            return;
        }
        let ip = self.get_ip();
        let listener = match TcpListener::bind((ip, port)).await {
            Ok(listener) => listener,
            Err(error) => {
                error!(%error, bind=%ip, port, "Static listener bind failed");
                return;
            }
        };
        let router = make_router(&configs);
        info!(address = ?listener.local_addr(), "Static listener started");
        accept_tcp(listener, router, Arc::new(configs), None, token).await;
    }
}

fn make_tcp_config(
    port: u16,
    host: &str,
    ssl: Option<SslConfig>,
    files: &Files,
    http_version: &HttpVersion,
) -> StaticConfig {
    StaticConfig {
        name: host.to_string(),
        host: host.to_string(),
        bind_addr: None,
        port,
        mode: TransportProtocol::Tcp {
            ssl,
            http_version: http_version.clone(),
            files: files.clone(),
        },
    }
}

fn make_router(configs: &[StaticConfig]) -> Arc<HostRouter> {
    let mut router = HostRouter::new();
    for (index, config) in configs.iter().enumerate() {
        router.add_pattern(&config.host, index);
    }
    Arc::new(router)
}

async fn accept_tcp(
    listener: TcpListener,
    router: Arc<HostRouter>,
    configs: Arc<Vec<StaticConfig>>,
    acceptor: Option<TlsAcceptor>,
    token: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            result = listener.accept() => match result {
                Ok((stream, _)) => {
                    let router = Arc::clone(&router);
                    let configs = Arc::clone(&configs);
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        match acceptor {
                            Some(acceptor) => match acceptor.accept(stream).await {
                                Ok(stream) => serve_connection(stream, router, configs).await,
                                Err(error) => warn!(%error, "Static TLS handshake failed"),
                            },
                            None => serve_connection(stream, router, configs).await,
                        }
                    });
                }
                Err(error) => error!(%error, "Static accept failed"),
            }
        }
    }
}

async fn serve_connection<S>(
    mut stream: S,
    router: Arc<HostRouter>,
    configs: Arc<Vec<StaticConfig>>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut request = [0u8; 16 * 1024];
    let read = match stream.read(&mut request).await {
        Ok(read) => read,
        Err(error) => {
            warn!(%error, "Static request read failed");
            return;
        }
    };
    let Some((method, path, host)) = parse_request(&request[..read]) else {
        write_response(&mut stream, 400, "text/plain", b"Bad Request", true).await;
        return;
    };
    if method != "GET" && method != "HEAD" {
        write_response(&mut stream, 405, "text/plain", b"Method Not Allowed", true).await;
        return;
    }
    let Some(config) = router.matches(host).and_then(|index| configs.get(index)) else {
        write_response(&mut stream, 404, "text/plain", b"Not Found", true).await;
        return;
    };
    let Some((root, relative)) = resolve_file(&config.mode, path) else {
        write_response(&mut stream, 404, "text/plain", b"Not Found", true).await;
        return;
    };
    if relative.split('/').any(|part| part == "..") {
        write_response(&mut stream, 400, "text/plain", b"Bad Request", true).await;
        return;
    }
    let root = match std::fs::canonicalize(root) {
        Ok(root) => root,
        Err(_) => {
            write_response(&mut stream, 404, "text/plain", b"Not Found", true).await;
            return;
        }
    };
    let file = root.join(if relative.is_empty() {
        "index.html"
    } else {
        relative
    });
    let file = match tokio::fs::canonicalize(&file).await {
        Ok(file) if file.starts_with(&root) => file,
        _ => {
            write_response(&mut stream, 404, "text/plain", b"Not Found", true).await;
            return;
        }
    };
    let content = match tokio::fs::read(&file).await {
        Ok(content) => content,
        Err(_) => {
            write_response(&mut stream, 404, "text/plain", b"Not Found", true).await;
            return;
        }
    };
    write_response(
        &mut stream,
        200,
        content_type(&file),
        &content,
        method == "GET",
    )
    .await;
}

fn resolve_file<'a>(
    mode: &'a TransportProtocol,
    request_path: &'a str,
) -> Option<(&'a Path, &'a str)> {
    match mode {
        TransportProtocol::Tcp { files, .. } => match files {
            Files::SimpleRootDir(path) => {
                let relative = request_path.trim_start_matches('/');
                Some((
                    path,
                    if relative.is_empty() {
                        "index.html"
                    } else {
                        relative
                    },
                ))
            }
            Files::RootDir(config) => {
                let relative = request_path.trim_start_matches('/');
                Some((
                    &config.path,
                    if relative.is_empty() {
                        config.index_file.as_str()
                    } else {
                        relative
                    },
                ))
            }
            Files::Map(map) => map.iter().find_map(|(prefix, path)| {
                let relative = request_path.strip_prefix(prefix)?;
                if prefix != "/" && !relative.is_empty() && !relative.starts_with('/') {
                    return None;
                }
                Some((path.as_path(), relative.trim_start_matches('/')))
            }),
        },
        _ => None,
    }
}

fn parse_request(request: &[u8]) -> Option<(&str, &str, &str)> {
    let text = std::str::from_utf8(request).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?;
    let target = first.next()?.split('?').next()?;
    let host = lines
        .find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
                .map(|(_, value)| value)
        })?
        .trim();
    Some((method, target, host.split(':').next().unwrap_or(host)))
}

async fn write_response<S>(
    stream: &mut S,
    code: u16,
    content_type: &str,
    body: &[u8],
    include_body: bool,
) where
    S: AsyncWrite + Unpin,
{
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    if include_body {
        let _ = stream.write_all(body).await;
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::mstatic::config::HttpVersion;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn serves_static_file_for_matching_host() {
        let root = std::env::temp_dir().join(format!(
            "scety_static_tcp_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("index.html"), b"static response").unwrap();
        let config = make_tcp_config(
            8080,
            "example.com",
            None,
            &Files::SimpleRootDir(root.clone()),
            &HttpVersion::Auto,
        );
        let (mut client, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(serve_connection(
            server,
            make_router(std::slice::from_ref(&config)),
            Arc::new(vec![config]),
        ));
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(root);

        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with(b"static response"));
    }
}
