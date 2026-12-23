use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::listeners::tls::TlsSettings;
use pingora::prelude::*;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Deserialize, Clone)]
pub struct DeviceConfig {
    pub local_ip: String,
    pub local_port: u16,
    pub api_key: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RouteConfig {
    /// Base URL of the HTTP backend, e.g. "http://client_1:8000"
    pub upstream: String,
    /// Strip the matched path prefix before forwarding (default: true).
    /// e.g. "/auth/login" with prefix "/auth" -> "/login"
    #[serde(default = "default_strip_prefix")]
    pub strip_prefix: bool,
}

fn default_strip_prefix() -> bool {
    true
}

#[derive(Debug, Deserialize, Clone)]
pub struct GatewayConfig {
    pub ingress_https_addr: String,
    pub tls_cert_path: String,
    pub tls_key_path: String,
    pub client_token: String,
    pub egress_http_addr: String,
    pub timeout_secs: u64,
    pub allowed_egress_domains: Vec<String>,
    pub devices: HashMap<String, DeviceConfig>,
    /// Optional path-prefix routes: "/auth" -> "http://client_1:8000"
    #[serde(default)]
    pub routes: HashMap<String, RouteConfig>,
}

/// Helper to apply uniform connect, read, and write timeouts to any HttpPeer
fn apply_timeouts(peer: &mut HttpPeer, secs: u64) {
    let duration = Some(Duration::from_secs(secs));
    peer.options.connection_timeout = Some(Duration::from_secs(10));
    peer.options.total_connection_timeout = Some(Duration::from_secs(15));
    peer.options.read_timeout = duration;
    peer.options.write_timeout = duration;
}

/// Helper to send an empty HTTP error response and terminate early
async fn reject(session: &mut Session, status: u16) -> Result<bool> {
    let mut resp = ResponseHeader::build(status, None)?;
    resp.insert_header("Content-Length", "0")?;
    session.write_response_header(Box::new(resp), true).await?;
    Ok(true)
}

// ============================================================================
// 1. INGRESS PROXY: External Client (HTTPS) -> Route/Device (HTTP)
// ============================================================================
#[derive(Debug, Clone)]
pub struct RouteTarget {
    host: String,
    port: u16,
    use_tls: bool,
    path_prefix: String,
    strip_prefix: bool,
}

#[derive(Debug, Clone)]
pub enum IngressTarget {
    Device(DeviceConfig),
    Route(RouteTarget),
}

/// Parse an upstream base URL such as "http://client_1:8000" or "https://api:443".
fn parse_upstream(url: &str) -> Option<(String, u16, bool)> {
    let (rest, use_tls) = if let Some(r) = url.strip_prefix("http://") {
        (r, false)
    } else if let Some(r) = url.strip_prefix("https://") {
        (r, true)
    } else {
        return None;
    };

    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }

    if authority.starts_with('[') {
        // Bracketed IPv6, e.g. [::1]:8000
        let end = authority.find(']')?;
        let host = authority[..=end].to_string();
        let port = authority[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(if use_tls { 443 } else { 80 });
        Some((host, port, use_tls))
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return None;
        }
        Some((host.to_string(), port.parse::<u16>().ok()?, use_tls))
    } else {
        Some((
            authority.to_string(),
            if use_tls { 443 } else { 80 },
            use_tls,
        ))
    }
}

/// Find the longest matching path-prefix route. Matches on a path segment boundary,
/// so "/auth" matches "/auth" and "/auth/login" but not "/authorize".
fn match_route<'a>(
    routes: &'a HashMap<String, RouteConfig>,
    path: &str,
) -> Option<(&'a str, &'a RouteConfig)> {
    routes
        .iter()
        .filter_map(|(prefix, route)| {
            let p = prefix.trim_end_matches('/');
            let matches = if p.is_empty() {
                true
            } else {
                path == p || path.starts_with(&format!("{p}/"))
            };
            matches.then_some((prefix.as_str(), route))
        })
        .max_by_key(|(prefix, _)| prefix.len())
}

fn strip_route_prefix(path: &str, prefix: &str) -> String {
    let p = prefix.trim_end_matches('/');
    if p.is_empty() {
        return path.to_string();
    }
    let rest = &path[p.len()..];
    if rest.is_empty() {
        "/".to_string()
    } else {
        rest.to_string()
    }
}

pub struct IngressProxy {
    config: Arc<GatewayConfig>,
}

#[async_trait]
impl ProxyHttp for IngressProxy {
    type CTX = Option<IngressTarget>;

    fn new_ctx(&self) -> Self::CTX {
        None
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        // 1. Check path-based reverse-proxy routes first.
        let request_path = session.req_header().uri.path().to_string();
        if let Some((prefix, route_cfg)) = match_route(&self.config.routes, &request_path) {
            let Some((host, port, use_tls)) = parse_upstream(&route_cfg.upstream) else {
                return reject(session, 502).await;
            };
            *ctx = Some(IngressTarget::Route(RouteTarget {
                host,
                port,
                use_tls,
                path_prefix: prefix.to_string(),
                strip_prefix: route_cfg.strip_prefix,
            }));
            return Ok(false);
        }

        // 2. Otherwise fall back to the header-based device gateway.
        let headers = &session.req_header().headers;

        let provided_token = headers.get("X-Client-Token").and_then(|v| v.to_str().ok());

        if provided_token != Some(self.config.client_token.as_str()) {
            return reject(session, 401).await;
        }

        let device_id = headers.get("X-Device-ID").and_then(|v| v.to_str().ok());

        match device_id.and_then(|id| self.config.devices.get(id)) {
            Some(dev) => {
                *ctx = Some(IngressTarget::Device(dev.clone()));
                Ok(false)
            }
            None => reject(session, 404).await,
        }
    }

    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        match ctx.as_ref().unwrap() {
            IngressTarget::Device(dev) => {
                let addr = (dev.local_ip.as_str(), dev.local_port);
                let mut peer = HttpPeer::new(addr, false, String::new());

                // Give the IoT device enough time to finish its outbound Cerebras call
                apply_timeouts(&mut peer, self.config.timeout_secs);
                Ok(Box::new(peer))
            }
            IngressTarget::Route(route) => {
                let addr = (route.host.as_str(), route.port);
                let sni = if route.use_tls {
                    route.host.clone()
                } else {
                    String::new()
                };
                let mut peer = HttpPeer::new(addr, route.use_tls, sni);
                apply_timeouts(&mut peer, self.config.timeout_secs);
                Ok(Box::new(peer))
            }
        }
    }

    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        match ctx.as_ref().unwrap() {
            IngressTarget::Device(dev) => {
                upstream_request
                    .insert_header("Host", format!("{}:{}", dev.local_ip, dev.local_port))
                    .unwrap();

                // Strip gateway-only headers before sending payload to the IoT device
                upstream_request.remove_header("X-Client-Token");
                upstream_request.remove_header("X-Device-ID");
            }
            IngressTarget::Route(route) => {
                if route.strip_prefix {
                    let current_path = upstream_request.uri.path().to_string();
                    let new_path = strip_route_prefix(&current_path, &route.path_prefix);
                    let target = match upstream_request.uri.query() {
                        Some(query) => format!("{new_path}?{query}"),
                        None => new_path,
                    };
                    upstream_request.set_uri(target.parse().unwrap());
                }
                upstream_request
                    .insert_header("Host", format!("{}:{}", route.host, route.port))
                    .unwrap();
            }
        }
        Ok(())
    }
}

// ============================================================================
// 2. EGRESS PROXY: IoT Device (HTTP) -> Cerebras API (HTTPS)
// ============================================================================
pub struct EgressCtx {
    device: DeviceConfig,
    target_domain: String,
    target_port: u16,
}

pub struct EgressProxy {
    config: Arc<GatewayConfig>,
}

#[async_trait]
impl ProxyHttp for EgressProxy {
    type CTX = Option<EgressCtx>;

    fn new_ctx(&self) -> Self::CTX {
        None
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        // 1. Identify the IoT device by its local IP
        let client_ip = session
            .client_addr()
            .and_then(|addr| addr.as_inet())
            .map(|inet| inet.ip().to_string());

        let device = match client_ip.and_then(|ip| {
            self.config
                .devices
                .values()
                .find(|dev| dev.local_ip == ip)
                .cloned()
        }) {
            Some(dev) => dev,
            None => return reject(session, 403).await,
        };

        // 2. Read the target domain dictated by the IoT device
        // Checks X-Target-Host first, then falls back to the standard Host header
        let headers = &session.req_header().headers;
        let raw_host = headers
            .get("X-Target-Host")
            .or_else(|| headers.get("Host"))
            .and_then(|v| v.to_str().ok());

        let (domain, port) = match raw_host {
            Some(h) => match h.split_once(':') {
                Some((d, p)) => (d.to_string(), p.parse::<u16>().unwrap_or(443)),
                None => (h.to_string(), 443),
            },
            None => return reject(session, 400).await, // 400 Bad Request if no host provided
        };

        // 3. Verify the requested domain is on the allowlist
        if !self.config.allowed_egress_domains.contains(&domain) {
            return reject(session, 403).await;
        }

        *ctx = Some(EgressCtx {
            device,
            target_domain: domain,
            target_port: port,
        });
        Ok(false)
    }

    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        let egress = ctx.as_ref().unwrap();
        let addr = (egress.target_domain.as_str(), egress.target_port);
        let mut peer = HttpPeer::new(addr, true, egress.target_domain.clone());

        apply_timeouts(&mut peer, self.config.timeout_secs);
        Ok(Box::new(peer))
    }

    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        let egress = ctx.as_ref().unwrap();

        // Ensure the upstream Host header matches the clean target domain
        upstream_request
            .insert_header("Host", &egress.target_domain)
            .unwrap();
        upstream_request.remove_header("X-Target-Host");

        if let Some(ref key) = egress.device.api_key {
            upstream_request
                .insert_header("Authorization", format!("Bearer {}", key))
                .unwrap();
        }
        Ok(())
    }
}

// ============================================================================
// MAIN: Start Both Proxy Services Together
// ============================================================================
fn main() {
    let config_raw = fs::read_to_string("config.json").expect("Failed to read config.json");
    let config: GatewayConfig =
        serde_json::from_str(&config_raw).expect("Invalid JSON in config.json");
    let config = Arc::new(config);

    let mut my_server = Server::new(None).unwrap();
    my_server.bootstrap();

    // 1. Setup Ingress (HTTPS -> IoT HTTP)
    let mut ingress_service = http_proxy_service(
        &my_server.configuration,
        IngressProxy {
            config: Arc::clone(&config),
        },
    );
    let mut tls_settings =
        TlsSettings::intermediate(&config.tls_cert_path, &config.tls_key_path).unwrap();
    tls_settings.enable_h2();
    ingress_service.add_tls_with_settings(&config.ingress_https_addr, None, tls_settings);

    // 2. Setup Egress (IoT HTTP -> Cerebras HTTPS)
    let mut egress_service = http_proxy_service(
        &my_server.configuration,
        EgressProxy {
            config: Arc::clone(&config),
        },
    );
    egress_service.add_tcp(&config.egress_http_addr);

    println!("Ingress HTTPS listening on {}", config.ingress_https_addr);
    println!("Egress  HTTP  listening on {}", config.egress_http_addr);

    my_server.add_service(ingress_service);
    my_server.add_service(egress_service);
    my_server.run_forever();
}
