//! Host (controlled / "B" side) room loop for `uu_port_mapping serve`.
//! Registers this machine online in the UU cloud and serves incoming port-mapping connections.

use crate::auth::{Credentials, RoomData, RoomError, UUAuthClient};
use crate::host_ice::SessionIce;
use crate::host_peer::HostPeer;
use crate::host_signaling::{HostSignalingClient, HostSignalingEvent, SoacMessage};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;

fn released_peer_ids<T>(sessions: &HashMap<String, T>, ice: Option<&serde_json::Value>) -> Vec<String> {
    let ice = ice.map(|id| {
        id.as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| id.to_string())
    });
    sessions
        .keys()
        .filter(|id| ice.as_deref().map_or(true, |ice| id.as_str() == ice))
        .cloned()
        .collect()
}

fn signaling_candidates(room: &RoomData) -> Vec<String> {
    let mut urls = Vec::new();
    for raw in std::iter::once(room.signaling_server.as_str())
        .chain(room.signaling_list.iter().flatten().map(String::as_str))
    {
        let trimmed = raw.trim();
        let key = trimmed.trim_end_matches('/');
        if !key.is_empty() && !urls.iter().any(|existing: &String| existing.trim_end_matches('/') == key) {
            urls.push(trimmed.to_owned());
        }
    }
    urls
}

fn endpoint_label(raw: &str) -> String {
    match reqwest::Url::parse(raw.trim()) {
        Ok(url) => match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{}://{}:{}", url.scheme(), host, port),
            (Some(host), None) => format!("{}://{}", url.scheme(), host),
            _ => "<invalid-url>".into(),
        },
        Err(_) => "<invalid-url>".into(),
    }
}

async fn connect_signaling(
    room_data: &RoomData,
    event_sender: mpsc::Sender<HostSignalingEvent>,
) -> Result<HostSignalingClient, String> {
    let candidates = signaling_candidates(room_data);
    if candidates.is_empty() {
        return Err("no signaling server URL returned by cloud".into());
    }
    let total = candidates.len();
    let mut errors = Vec::with_capacity(total);
    for (idx, url) in candidates.iter().enumerate() {
        let label = endpoint_label(url);
        log::info!("Connecting host signaling ({}/{}): {}", idx + 1, total, label);
        match HostSignalingClient::connect(url, &room_data.token, event_sender.clone()).await {
            Ok(cli) => return Ok(cli),
            Err(e) => {
                log::warn!(
                    "Host signaling candidate failed ({}/{}): {}: {}",
                    idx + 1,
                    total,
                    label,
                    e
                );
                errors.push(format!("{label}: {e}"));
            }
        }
    }
    Err(errors.join("; "))
}

pub async fn serve(creds: Credentials, loopback_only: bool) -> Result<(), String> {
    crate::host_ice::configure_relay_transport();
    let device_id = creds.device_id.clone();
    let auth = Arc::new(UUAuthClient::new(creds));
    let peers: Arc<Mutex<HashMap<String, HostPeer>>> = Arc::new(Mutex::new(HashMap::new()));

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        wait_signal().await;
        let _ = shutdown_tx.send(true);
    });

    eprintln!(
        "Starting UU port-mapping host (device_id={}, loopback_only={})...",
        device_id, loopback_only
    );

    let mut ready_printed = false;
    let mut next_capture_type: Option<(u64, SessionIce)> = None;
    let mut capture_types: HashMap<String, (u64, SessionIce)> = HashMap::new();

    let result: Result<(), String> = loop {
        if *shutdown_rx.borrow() {
            break Ok(());
        }
        log::info!("Requesting fresh room credentials from cloud...");
        let room = tokio::select! {
            res = auth.create_room() => res,
            _ = shutdown_rx.changed() => break Ok(()),
        };
        let room_data = match room {
            Ok(data) => data,
            Err(RoomError::LoginExpired) => {
                break Err("UU login token is invalid or expired; run `uu_port_mapping login` first".into());
            }
            Err(e) => {
                log::error!("Failed to create room: {e}. Retrying in 5s...");
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => continue,
                    _ = shutdown_rx.changed() => break Ok(()),
                }
            }
        };

        let (tx_event, mut rx_event) = mpsc::channel::<HostSignalingEvent>(64);
        let tx_timer = tx_event.clone();
        let connected = tokio::select! {
            res = connect_signaling(&room_data, tx_event) => res,
            _ = shutdown_rx.changed() => break Ok(()),
        };
        let signaling = match connected {
            Ok(cli) => {
                let renewal_peers = peers.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(900)).await;
                    loop {
                        if tx_timer.is_closed() {
                            return;
                        }
                        let active = renewal_peers
                            .lock()
                            .await
                            .values()
                            .any(|p| p.pc.connection_state() == RTCPeerConnectionState::Connected);
                        if !active {
                            log::info!("Idle room renewal timer elapsed; refreshing signaling room");
                            let _ = tx_timer.send(HostSignalingEvent::Disconnected).await;
                            return;
                        }
                        log::info!("Room renewal deferred while port-mapping connection is active");
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    }
                });
                Arc::new(cli)
            }
            Err(e) => {
                log::error!("Failed to connect host signaling; retrying in 5s: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => continue,
                    _ = shutdown_rx.changed() => break Ok(()),
                }
            }
        };

        loop {
            let evt = tokio::select! {
                biased;
                _ = shutdown_rx.changed() => break,
                evt = rx_event.recv() => match evt {
                    Some(e) => e,
                    None => break,
                },
            };

            match evt {
                HostSignalingEvent::Connected => {
                    log::info!("Host signaling handshake established.");
                }
                HostSignalingEvent::RoomInfoAck => {
                    log::info!("RoomInfo acknowledged by cloud server");
                }
                HostSignalingEvent::DeviceInfoChanged(val) => {
                    let status = val
                        .get("data")
                        .and_then(|d| d.get("status"))
                        .and_then(|s| s.as_str());
                    let availability = val
                        .get("data")
                        .and_then(|d| d.get("publisher_availability_status"))
                        .and_then(|s| s.as_str());
                    log::info!(
                        "Device status synchronized: status={:?}, availability={:?}",
                        status,
                        availability
                    );
                    if availability == Some("ready") && !ready_printed {
                        ready_printed = true;
                        eprintln!(
                            "Port-mapping host is online and ready (device_id={}). Press Ctrl+C to stop.",
                            device_id
                        );
                    }
                }
                HostSignalingEvent::ConnectRequest {
                    capture_type,
                    ice_id,
                    transport,
                } => {
                    if capture_types.len() >= 32 {
                        capture_types.clear();
                    }
                    match ice_id {
                        Some(id) => {
                            capture_types.insert(id, (capture_type, transport));
                        }
                        None => next_capture_type = Some((capture_type, transport)),
                    }
                }
                HostSignalingEvent::Soac(soac) => {
                    let ice = soac
                        .ice_id
                        .as_ref()
                        .map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()))
                        .unwrap_or_default();
                    let mut sessions = peers.lock().await;
                    let ended: Vec<String> = sessions
                        .iter()
                        .filter(|(_, p)| {
                            matches!(
                                p.pc.connection_state(),
                                RTCPeerConnectionState::Closed | RTCPeerConnectionState::Failed
                            )
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in ended {
                        if let Some(old) = sessions.remove(&k) {
                            old.close().await;
                        }
                    }

                    if soac.msg_type == "offer" {
                        let (capture_type, transport) = capture_types
                            .remove(&ice)
                            .or_else(|| next_capture_type.take())
                            .unwrap_or((1, SessionIce::default()));
                        // CaptureType: <= 2 is desktop/window; 5 file transfer, 8 terminal, 9 port mapping.
                        if capture_type <= 2 {
                            log::info!(
                                "Desktop connection ignored (capture_type={}): port-mapping host only",
                                capture_type
                            );
                            continue;
                        }
                        log::info!(
                            "Accepting tool connection: capture_type={} active_peers={}",
                            capture_type,
                            sessions.len()
                        );
                        if let Some(old) = sessions.remove(&ice) {
                            old.close().await;
                        }
                        match HostPeer::new(signaling.clone(), transport, loopback_only).await {
                            Ok(peer) => {
                                sessions.insert(ice.clone(), peer);
                                let offer = sessions.get(&ice).expect("registered peer").handle_offer(&soac).await;
                                match offer {
                                    Ok(answer_sdp) => {
                                        let resp = SoacMessage {
                                            msg_type: "answer".into(),
                                            sdp: Some(answer_sdp),
                                            gzip_sdp: None,
                                            candidate: None,
                                            ice_id: soac.ice_id.clone(),
                                            sdp_mid: None,
                                            sdp_mline_index: None,
                                            client_id: soac.client_id.clone(),
                                            app_control_id: soac.app_control_id.clone(),
                                        };
                                        if let Err(e) = signaling.emit_soac(resp).await {
                                            log::error!("Answer signaling send failed: {e}");
                                        }
                                    }
                                    Err(e) => {
                                        log::error!("Failed to handle offer: {e}");
                                        if let Some(p) = sessions.remove(&ice) {
                                            p.close().await;
                                        }
                                    }
                                }
                            }
                            Err(e) => log::error!("Create host peer failed: {e}"),
                        }
                    } else if soac.msg_type == "candidate" {
                        if let Some(peer) = sessions.get(&ice) {
                            if let Err(_) = peer.add_candidate(&soac).await {
                                log::warn!("Remote ICE candidate failed (details omitted)");
                            }
                        }
                    }
                }
                HostSignalingEvent::Released(val) | HostSignalingEvent::Left(val) => {
                    let ice = ["ice_id", "iceId"].iter().find_map(|k| {
                        val.get(*k)
                            .or_else(|| val.get("data").and_then(|d| d.get(*k)))
                    });
                    let mut sessions = peers.lock().await;
                    let targets = released_peer_ids(&sessions, ice);
                    log::info!("Remote controller disconnected: closing={}", targets.len());
                    for k in targets {
                        if let Some(old) = sessions.remove(&k) {
                            old.close().await;
                        }
                    }
                }
                HostSignalingEvent::Disconnected => {
                    capture_types.clear();
                    next_capture_type = None;
                    log::warn!("Host signaling connection lost; reconnecting...");
                    break;
                }
            }
        }

        if *shutdown_rx.borrow() {
            break Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
            _ = shutdown_rx.changed() => break Ok(()),
        }
    };

    for (_, old) in peers.lock().await.drain() {
        old.close().await;
    }
    result
}

#[cfg(unix)]
async fn wait_signal() {
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = term.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(not(unix))]
async fn wait_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_release_only_closes_matching_peer() {
        let peers = HashMap::from([("p1".to_owned(), ()), ("p2".to_owned(), ())]);
        assert_eq!(released_peer_ids(&peers, Some(&serde_json::json!("p1"))), ["p1"]);
        assert!(released_peer_ids(&peers, Some(&serde_json::json!("p3"))).is_empty());
        let mut all = released_peer_ids(&peers, None);
        all.sort();
        assert_eq!(all, ["p1", "p2"]);
    }

    #[test]
    fn signaling_candidates_preserve_primary_and_deduplicate() {
        let room = RoomData {
            signaling_server: " wss://primary.example.com/ ".into(),
            token: "tok".into(),
            signaling_list: Some(vec![
                "wss://primary.example.com".into(),
                " ".into(),
                "wss://backup1.example.com:8443".into(),
                "wss://backup1.example.com:8443/".into(),
                "wss://backup2.example.com".into(),
            ]),
            ws_connect_timeout_ms: None,
        };
        assert_eq!(
            signaling_candidates(&room),
            vec![
                "wss://primary.example.com/",
                "wss://backup1.example.com:8443",
                "wss://backup2.example.com",
            ]
        );
    }

    #[test]
    fn endpoint_label_strips_credentials_path_and_query() {
        assert_eq!(
            endpoint_label("wss://user:pass@sig.example.com:8443/socket.io/?token=secret#x"),
            "wss://sig.example.com:8443"
        );
        assert_eq!(
            endpoint_label("wss://[::1]:9000/path"),
            "wss://[::1]:9000"
        );
        assert_eq!(endpoint_label("not a url"), "<invalid-url>");
    }
}
