//! Per-connection cloud ICE configuration for the host (controlled) side.
//! Never derive Debug or log TURN credentials.

use serde_json::Value;
use webrtc::ice_transport::ice_credential_type::RTCIceCredentialType;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::{
    configuration::RTCConfiguration, policy::ice_transport_policy::RTCIceTransportPolicy,
};

#[derive(Clone, Default)]
pub struct SessionIce {
    servers: Vec<RTCIceServer>,
    relay_only: bool,
}

impl SessionIce {
    #[cfg(test)]
    pub fn local() -> Self {
        Self {
            servers: vec![RTCIceServer::default()],
            relay_only: false,
        }
    }

    pub fn from_header(header: &Value) -> Self {
        let data = header.get("data").unwrap_or(header);
        let field = |name: &str| header.get(name).or_else(|| data.get(name));
        let mut result = Self {
            relay_only: field("force_relay").and_then(Value::as_bool).unwrap_or(false),
            ..Default::default()
        };
        if let Some(servers) = field("iceServers").and_then(Value::as_array) {
            for server in servers.iter().take(16) {
                let urls = server.get("urls").or_else(|| server.get("url"));
                let urls: Vec<String> = match urls {
                    Some(Value::String(url)) => vec![url.clone()],
                    Some(Value::Array(urls)) => urls
                        .iter()
                        .filter_map(Value::as_str)
                        .take(16)
                        .map(str::to_owned)
                        .collect(),
                    _ => Vec::new(),
                }
                .into_iter()
                .filter(|url| {
                    url.len() <= 2048
                        && ["stun:", "stuns:", "turn:", "turns:"]
                            .iter()
                            .any(|prefix| url.starts_with(prefix))
                })
                .collect();
                if urls.is_empty() {
                    continue;
                }
                let string = |name| {
                    server
                        .get(name)
                        .and_then(Value::as_str)
                        .filter(|s| s.len() <= 4096)
                        .unwrap_or("")
                        .to_owned()
                };
                result.servers.push(RTCIceServer {
                    urls,
                    username: string("username"),
                    credential: string("credential"),
                    credential_type: RTCIceCredentialType::Password,
                });
            }
        }
        result
    }

    pub fn configuration(self) -> Result<RTCConfiguration, String> {
        let has_turn = self.servers.iter().any(|server| {
            server
                .urls
                .iter()
                .any(|url| url.starts_with("turn:") || url.starts_with("turns:"))
        });
        if self.relay_only && !has_turn {
            return Err("Relay-only session requested without usable TURN configuration".into());
        }
        let supplied = !self.servers.is_empty();
        let servers = if supplied {
            self.servers
        } else {
            vec![RTCIceServer {
                urls: vec![
                    "stun:stun.l.google.com:19302".into(),
                    "stun:stun1.l.google.com:19302".into(),
                    "stun:stun.miwifi.com:3478".into(),
                ],
                ..Default::default()
            }]
        };
        log::info!(
            "Session ICE configuration: cloud_supplied={} server_count={} turn_available={} relay_only={}",
            supplied,
            servers.len(),
            has_turn,
            self.relay_only
        );
        Ok(RTCConfiguration {
            ice_servers: servers,
            ice_transport_policy: if self.relay_only {
                RTCIceTransportPolicy::Relay
            } else {
                RTCIceTransportPolicy::All
            },
            ..Default::default()
        })
    }
}

/// With `UU_USE_PROXY=1`, also gather TURN relays over TCP/TLS (through the HTTP proxy when
/// one is configured).
pub fn configure_relay_transport() {
    if !crate::auth::proxy_enabled() {
        return;
    }
    let value = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .filter(|v| !v.is_empty());
    let proxy = match value.as_deref().map(relay_proxy) {
        Some(Ok(proxy)) => Some(proxy),
        Some(Err(reason)) => {
            log::warn!("TURN over TCP/TLS disabled: {reason}");
            return;
        }
        None => None,
    };
    log::info!("TURN over TCP/TLS enabled: via_http_proxy={}", proxy.is_some());
    webrtc::ice::agent::turn_tcp::set_relay_transport(webrtc::ice::agent::turn_tcp::RelayTransport {
        http_proxy: proxy,
    });
}

fn relay_proxy(value: &str) -> Result<String, &'static str> {
    let url = reqwest::Url::parse(&if value.contains("://") {
        value.to_owned()
    } else {
        format!("http://{value}")
    })
    .map_err(|_| "invalid proxy URL")?;
    if url.scheme() != "http" {
        return Err("only http:// proxies are supported for TURN");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("proxy authentication is not supported for TURN");
    }
    let host = url.host_str().ok_or("invalid proxy URL")?;
    let port = url.port_or_known_default().ok_or("invalid proxy URL")?;
    Ok(format!("{host}:{port}"))
}
