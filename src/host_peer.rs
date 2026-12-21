//! Lightweight WebRTC Answer peer for the port-mapping host (`serve`) mode.
//! Handles SDP Answer + ICE + CONTROL initialization/echo + FILE_DATA_CHANNEL port mapping.

use crate::host_ice::SessionIce;
use crate::host_init;
use crate::host_portmap::HostPortMapSession;
use crate::host_signaling::{HostSignalingClient, SoacMessage};
use crate::protocol::WireValue;
use base64::Engine;
use flate2::read::GzDecoder;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::dtls_transport::dtls_role::DTLSRole;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

#[derive(Default, Clone)]
struct PeerContext {
    client_id: Option<String>,
    ice_id: Option<serde_json::Value>,
    app_control_id: Option<serde_json::Value>,
    bundle_media: Option<(String, u16)>,
}

pub struct HostPeer {
    pub pc: Arc<RTCPeerConnection>,
    context: Arc<Mutex<PeerContext>>,
    port_mapping: Arc<HostPortMapSession>,
}

impl HostPeer {
    pub async fn new(
        signaling: Arc<HostSignalingClient>,
        transport: SessionIce,
        loopback_only: bool,
    ) -> Result<Self, String> {
        let mut m = MediaEngine::default();
        m.register_default_codecs()
            .map_err(|e| format!("Register codecs failed: {e}"))?;
        let registry = webrtc::api::interceptor_registry::register_default_interceptors(
            webrtc::interceptor::registry::Registry::new(),
            &mut m,
        )
        .map_err(|e| format!("Register interceptors failed: {e}"))?;

        let mut se = SettingEngine::default();
        se.set_answering_dtls_role(DTLSRole::Server)
            .map_err(|e| format!("Configure DTLS answer role failed: {e}"))?;
        se.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
        se.set_interface_filter(Box::new(|name: &str| ice_interface_allowed(name)));

        let api = APIBuilder::new()
            .with_media_engine(m)
            .with_setting_engine(se)
            .with_interceptor_registry(registry)
            .build();

        let config = transport.configuration()?;
        let pc = Arc::new(
            api.new_peer_connection(config)
                .await
                .map_err(|e| format!("Create PeerConnection failed: {e}"))?,
        );

        // Register a silent H.264 track so official viewers offering a video m-line negotiate cleanly.
        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: "video/H264".to_owned(),
                ..Default::default()
            },
            "video_0".to_owned(),
            "video_0".to_owned(),
        ));
        let _ = pc.add_track(video_track).await;

        let context = Arc::new(Mutex::new(PeerContext::default()));
        let sequence = Arc::new(AtomicU64::new(1));
        let file_channel: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let port_mapping = HostPortMapSession::new(file_channel.clone(), sequence.clone(), loopback_only);

        let ctx_ice = context.clone();
        let sig_ice = signaling.clone();
        pc.on_ice_candidate(Box::new(move |c: Option<RTCIceCandidate>| {
            let ctx = ctx_ice.clone();
            let sig = sig_ice.clone();
            Box::pin(async move {
                let Some(cand) = c else {
                    log::info!("Local ICE candidate gathering completed.");
                    return;
                };
                if let Ok(init) = cand.to_json() {
                    let lock = ctx.lock().await;
                    if let (Some(cid), Some((mid, mline))) = (&lock.client_id, lock.bundle_media.clone()) {
                        let cand_msg = SoacMessage {
                            msg_type: "candidate".into(),
                            sdp: None,
                            gzip_sdp: None,
                            candidate: Some(serde_json::json!({
                                "candidate": init.candidate,
                                "sdpMid": mid,
                                "sdpMLineIndex": mline,
                            })),
                            ice_id: lock.ice_id.clone(),
                            sdp_mid: None,
                            sdp_mline_index: None,
                            client_id: Some(cid.clone()),
                            app_control_id: lock.app_control_id.clone(),
                        };
                        if let Err(e) = sig.emit_soac(cand_msg).await {
                            log::error!("ICE signaling send failed: {e}");
                        }
                    }
                }
            })
        }));

        let ctx_state = context.clone();
        let sig_state = signaling.clone();
        let pm_state = port_mapping.clone();
        let notified = Arc::new(AtomicBool::new(false));
        pc.on_peer_connection_state_change(Box::new(move |state| {
            let ctx = ctx_state.clone();
            let sig = sig_state.clone();
            let pm = pm_state.clone();
            let notified = notified.clone();
            Box::pin(async move {
                log::info!("Host PeerConnection state: {:?}", state);
                if matches!(state, RTCPeerConnectionState::Closed | RTCPeerConnectionState::Failed) {
                    pm.shutdown();
                }
                if state == RTCPeerConnectionState::Connected && !notified.swap(true, Ordering::AcqRel) {
                    tokio::spawn(async move {
                        let ctx = ctx.lock().await.clone();
                        if let (Some(client), Some(ice)) =
                            (&ctx.client_id, ctx.ice_id.as_ref().and_then(|v| v.as_str()))
                        {
                            let _ = sig
                                .emit_event(
                                    host_init::FORWARD_SETTING_EVENT,
                                    host_init::device_capability(client, ice),
                                )
                                .await;
                            let _ = sig
                                .emit_event(
                                    host_init::FORWARD_SETTING_EVENT,
                                    host_init::sender_para_info(client, ice),
                                )
                                .await;
                            if let Some(control) = ctx.app_control_id.as_ref().and_then(|v| v.as_str()) {
                                let _ = sig
                                    .emit_event(
                                        host_init::ICE_FINISHED_EVENT,
                                        host_init::ice_finished(ice, control),
                                    )
                                    .await;
                            }
                        }
                    });
                }
            })
        }));

        let dc_pm = port_mapping.clone();
        let dc_seq = sequence.clone();
        pc.on_data_channel(Box::new(move |d: Arc<RTCDataChannel>| {
            let label = d.label().to_string();
            log::info!("Host received DataChannel: {}", label);
            if label == "FILE_DATA_CHANNEL" {
                *file_channel.lock().unwrap() = Some(d.clone());
            }
            let pm = dc_pm.clone();
            let seq = dc_seq.clone();
            Box::pin(async move {
                if label == "CONTROL_DATA_CHANNEL" {
                    let ch = d.clone();
                    let open_seq = seq.clone();
                    d.on_open(Box::new(move || {
                        let ch = ch.clone();
                        let open_seq = open_seq.clone();
                        Box::pin(async move {
                            let ts = unix_secs();
                            let next = || open_seq.fetch_add(1, Ordering::Relaxed);
                            let init_msgs = [
                                (8, host_init::encode_capture_change(next(), ts, "Port mapping host")),
                                (13, host_init::encode_system_metrics_allow(next(), ts)),
                                (7, host_init::encode_nominal_screen_sources(next(), ts, "Port mapping host")),
                            ];
                            for (field, msg) in init_msgs {
                                if let Err(e) = ch.send(&bytes::Bytes::from(msg)).await {
                                    log::warn!("CONTROL init field {} send failed: {}", field, e);
                                    return;
                                }
                            }
                            log::info!("CONTROL initialization sent for port-mapping peer");
                        })
                    }));
                } else if label == "TEXT_DATA_CHANNEL" {
                    let ch = d.clone();
                    let open_seq = seq.clone();
                    d.on_open(Box::new(move || {
                        let ch = ch.clone();
                        let open_seq = open_seq.clone();
                        Box::pin(async move {
                            let msg = host_init::encode_system_metrics_allow(
                                open_seq.fetch_add(1, Ordering::Relaxed),
                                unix_secs(),
                            );
                            let _ = ch.send(&bytes::Bytes::from(msg)).await;
                        })
                    }));
                }

                let reply_ch = d.clone();
                let msg_label = label.clone();
                d.on_message(Box::new(move |msg: DataChannelMessage| {
                    let pm = pm.clone();
                    let seq = seq.clone();
                    let reply_ch = reply_ch.clone();
                    let channel_name = msg_label.clone();
                    Box::pin(async move {
                        let Ok(fields) = crate::protocol::decode_wire(&msg.data) else {
                            return;
                        };
                        if pm.handle(&fields, &channel_name) {
                            return;
                        }
                        if channel_name == "CONTROL_DATA_CHANNEL" {
                            // QuerySystemState { 1: SS_ID_SECURE_DESKTOP_STATE = 1 }
                            if let Some(WireValue::Bytes(query)) = fields
                                .iter()
                                .find(|f| f.number == 16)
                                .map(|f| &f.value)
                            {
                                if let Ok(qfields) = crate::protocol::decode_wire(query) {
                                    let id = qfields.iter().find_map(|f| match (f.number, &f.value) {
                                        (1, WireValue::Varint(v)) => Some(*v),
                                        _ => None,
                                    });
                                    if id == Some(1) {
                                        let reply = host_init::encode_secure_desktop_unlocked(
                                            seq.fetch_add(1, Ordering::Relaxed),
                                            unix_secs(),
                                        );
                                        let _ = reply_ch.send(&bytes::Bytes::from(reply)).await;
                                    }
                                }
                            }
                            // SimpleAction { 1: action == 0 (echo_request) }
                            if let Some(WireValue::Bytes(simple)) = fields
                                .iter()
                                .find(|f| f.number == 3)
                                .map(|f| &f.value)
                            {
                                let req_seq = fields
                                    .iter()
                                    .find_map(|f| match (f.number, &f.value) {
                                        (1, WireValue::Varint(v)) => Some(*v),
                                        _ => None,
                                    })
                                    .unwrap_or(0);
                                if let Ok(afields) = crate::protocol::decode_wire(simple) {
                                    let action = afields
                                        .iter()
                                        .find_map(|f| match (f.number, &f.value) {
                                            (1, WireValue::Varint(v)) => Some(*v),
                                            _ => None,
                                        })
                                        .unwrap_or(0);
                                    if action == 0 {
                                        let reply = host_init::encode_echo_response(
                                            seq.fetch_add(1, Ordering::Relaxed),
                                            unix_secs(),
                                            req_seq,
                                        );
                                        if let Err(e) = reply_ch.send(&bytes::Bytes::from(reply)).await {
                                            log::warn!("CONTROL echo response failed: {e}");
                                        }
                                    }
                                }
                            }
                        }
                    })
                }));
            })
        }));

        Ok(Self {
            pc,
            context,
            port_mapping,
        })
    }

    pub async fn handle_offer(&self, soac: &SoacMessage) -> Result<String, String> {
        {
            let mut ctx = self.context.lock().await;
            ctx.client_id = soac.client_id.clone();
            ctx.ice_id = soac.ice_id.clone();
            ctx.app_control_id = soac.app_control_id.clone();
        }
        let mut sdp_str = soac.sdp.clone().unwrap_or_default();
        if sdp_str.is_empty() {
            if let Some(gzip_sdp) = &soac.gzip_sdp {
                if let Ok(compressed) = base64::engine::general_purpose::STANDARD.decode(gzip_sdp) {
                    let mut decoder = GzDecoder::new(&compressed[..]);
                    let mut decompressed = String::new();
                    if decoder.read_to_string(&mut decompressed).is_ok() {
                        sdp_str = decompressed;
                    }
                }
            }
        }
        if sdp_str.is_empty() {
            return Err("Offer SDP is empty".into());
        }

        let offer = RTCSessionDescription::offer(sdp_str)
            .map_err(|e| format!("Invalid offer: {e}"))?;
        self.pc
            .set_remote_description(offer)
            .await
            .map_err(|e| format!("Set remote desc failed: {e}"))?;

        let answer = self
            .pc
            .create_answer(None)
            .await
            .map_err(|e| format!("Create answer failed: {e}"))?;

        let bundle_media = negotiated_bundle_media(&answer.sdp)
            .ok_or("Answer has no active BUNDLE transport")?;
        self.context.lock().await.bundle_media = Some(bundle_media);

        self.pc
            .set_local_description(answer.clone())
            .await
            .map_err(|e| format!("Set local desc failed: {e}"))?;

        Ok(crate::rtc::with_max_message_size(&answer.sdp))
    }

    pub async fn add_candidate(&self, soac: &SoacMessage) -> Result<(), String> {
        let Some(cand_val) = &soac.candidate else {
            return Ok(());
        };
        let (cand_str, sdp_mid, sdp_mline) = if let Some(s) = cand_val.as_str() {
            (
                s.to_string(),
                soac.sdp_mid.clone().or_else(|| Some("0".to_string())),
                soac.sdp_mline_index.map(|i| i as u16).or(Some(0)),
            )
        } else {
            let cs = cand_val
                .get("candidate")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mid = cand_val
                .get("sdpMid")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| soac.sdp_mid.clone())
                .or_else(|| Some("0".to_string()));
            let mline = cand_val
                .get("sdpMLineIndex")
                .and_then(|v| v.as_u64())
                .map(|i| i as u16)
                .or_else(|| soac.sdp_mline_index.map(|i| i as u16))
                .or(Some(0));
            (cs, mid, mline)
        };
        if !cand_str.is_empty() {
            let init = RTCIceCandidateInit {
                candidate: cand_str,
                sdp_mid,
                sdp_mline_index: sdp_mline,
                ..Default::default()
            };
            self.pc
                .add_ice_candidate(init)
                .await
                .map_err(|e| format!("Add candidate error: {e}"))?;
        }
        Ok(())
    }

    pub async fn close(&self) {
        self.port_mapping.shutdown();
        if tokio::time::timeout(std::time::Duration::from_secs(5), self.pc.close())
            .await
            .is_err()
        {
            log::warn!("Host peer close timed out; continuing");
        }
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Skip container/overlay interfaces on Linux while keeping Windows physical names like
/// "Local Area Connection" / "Ethernet" / "Wi-Fi" allowed.
fn ice_interface_allowed(name: &str) -> bool {
    if name == "lo" || name == "lo0" {
        return false;
    }
    !["zt", "docker", "br-", "veth", "virbr"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn negotiated_bundle_media(sdp: &str) -> Option<(String, u16)> {
    let preferred: Vec<&str> = sdp
        .lines()
        .find_map(|l| l.strip_prefix("a=group:BUNDLE "))?
        .split_whitespace()
        .collect();
    let mut sections: Vec<(bool, Option<String>)> = Vec::new();
    for line in sdp.lines() {
        if let Some(media) = line.strip_prefix("m=") {
            let port = media.split_whitespace().nth(1)?;
            sections.push((port != "0", None));
        } else if let Some(mid) = line.strip_prefix("a=mid:") {
            if let Some(section) = sections.last_mut() {
                section.1 = Some(mid.to_string());
            }
        }
    }
    for mid in preferred {
        for (index, (active, section_mid)) in sections.iter().enumerate() {
            if *active && section_mid.as_deref() == Some(mid) {
                return Some((mid.to_string(), index.try_into().ok()?));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portmap::PortMap;
    use crate::rtc::Peer;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use webrtc::api::setting_engine::SettingEngine;
    use webrtc::peer_connection::configuration::RTCConfiguration;

    #[test]
    fn ice_filter_preserves_windows_physical_interfaces() {
        for allowed in ["Ethernet", "Wi-Fi", "Local Area Connection", "eno1", "eth0", "wlp3s0"] {
            assert!(ice_interface_allowed(allowed), "{allowed}");
        }
        for blocked in ["lo", "lo0", "docker0", "br-123", "veth0", "virbr0", "zt0"] {
            assert!(!ice_interface_allowed(blocked), "{blocked}");
        }
    }

    #[tokio::test]
    async fn client_peer_and_host_peer_roundtrip_tcp_port_mapping() {
        // Spin up a local echo TCP server to act as the target behind the host.
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = target.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = target.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(&buf[..n]).await.unwrap();
        });

        let (host_sig, mut host_sig_out) = HostSignalingClient::mock();
        let host = Arc::new(
            HostPeer::new(host_sig, SessionIce::local(), true)
                .await
                .unwrap(),
        );

        let (client_out_tx, mut client_out_rx) = tokio::sync::mpsc::channel(64);
        let mut client = Peer::new(
            RTCConfiguration::default(),
            "app-1",
            "ice-1",
            "host-client",
            client_out_tx,
            SettingEngine::default(),
        )
        .await
        .unwrap();

        let (io, rx) = crate::portmap::attach(&client).unwrap();

        // Offer -> Host Answer
        let offer_val = client.offer().await.unwrap();
        let offer_soac: SoacMessage =
            serde_json::from_value(offer_val["data"].clone()).unwrap();
        let mut offer_soac = offer_soac;
        offer_soac.client_id = Some("viewer-client".into());
        let answer_sdp = host.handle_offer(&offer_soac).await.unwrap();

        client
            .receive(&serde_json::json!({
                "client_id": "host-client",
                "data": {
                    "type": "answer",
                    "sdp": answer_sdp,
                    "ice_id": "ice-1",
                    "app_control_id": "app-1"
                }
            }))
            .await
            .unwrap();

        // Pump ICE candidates in both directions for a moment until CONTROL echo succeeds.
        let host_for_cand = host.clone();
        let client_cand_pump = tokio::spawn(async move {
            while let Some(msg) = client_out_rx.recv().await {
                if let Ok(soac) = serde_json::from_value::<SoacMessage>(msg["data"].clone()) {
                    let _ = host_for_cand.add_candidate(&soac).await;
                }
            }
        });

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !client.observed.echo_received.load(Ordering::Acquire)
            && tokio::time::Instant::now() < deadline
        {
            tokio::select! {
                Some(raw) = host_sig_out.recv() => {
                    if let Some(payload) = raw.strip_prefix("42") {
                        if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(payload) {
                            if arr.first().and_then(|v| v.as_str()) == Some("soac") {
                                if let Some(mut ev) = arr.get(1).cloned() {
                                    // Match client's expected remote_client_id
                                    ev["client_id"] = serde_json::json!("host-client");
                                    let _ = client.receive(&ev).await;
                                }
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
        }
        assert!(
            client.observed.echo_received.load(Ordering::Acquire),
            "client did not receive CONTROL echo from HostPeer"
        );

        // Open a port-mapping rule on the client pointing at target_port on the host.
        let pm = PortMap::new(io, rx);
        let _rule = pm
            .add_rule("loopback-echo", 0, "127.0.0.1", target_port)
            .await
            .unwrap();
        let local_port = pm.status()[0].local_port;

        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", local_port))
            .await
            .unwrap();
        conn.write_all(b"hello-from-client").await.unwrap();
        let mut echoed = [0u8; 17];
        conn.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello-from-client");

        client_cand_pump.abort();
        client.close().await;
        host.close().await;
    }

    #[tokio::test]
    async fn official_av_offer_receives_init_messages_and_enforces_loopback_policy() {
        use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;

        let (host_sig, mut host_sig_out) = HostSignalingClient::mock();
        let host = Arc::new(
            HostPeer::new(host_sig, SessionIce::local(), true)
                .await
                .unwrap(),
        );

        let mut m = MediaEngine::default();
        m.register_default_codecs().unwrap();
        let api = APIBuilder::new().with_media_engine(m).build();
        let viewer_pc = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap(),
        );
        viewer_pc
            .add_transceiver_from_kind(RTPCodecType::Audio, None)
            .await
            .unwrap();
        viewer_pc
            .add_transceiver_from_kind(RTPCodecType::Video, None)
            .await
            .unwrap();

        let control = viewer_pc
            .create_data_channel("CONTROL_DATA_CHANNEL", None)
            .await
            .unwrap();
        let file = viewer_pc
            .create_data_channel("FILE_DATA_CHANNEL", None)
            .await
            .unwrap();

        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        control.on_message(Box::new(move |msg| {
            let ctrl_tx = ctrl_tx.clone();
            Box::pin(async move {
                let _ = ctrl_tx.send(msg.data.to_vec()).await;
            })
        }));

        let (file_tx, mut file_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        file.on_message(Box::new(move |msg| {
            let file_tx = file_tx.clone();
            Box::pin(async move {
                let _ = file_tx.send(msg.data.to_vec()).await;
            })
        }));

        let host_for_cand = host.clone();
        viewer_pc.on_ice_candidate(Box::new(move |c| {
            let host = host_for_cand.clone();
            Box::pin(async move {
                if let Some(c) = c {
                    if let Ok(init) = c.to_json() {
                        let soac = SoacMessage {
                            msg_type: "candidate".into(),
                            sdp: None,
                            gzip_sdp: None,
                            candidate: Some(serde_json::json!({
                                "candidate": init.candidate,
                                "sdpMid": init.sdp_mid,
                                "sdpMLineIndex": init.sdp_mline_index,
                            })),
                            ice_id: Some(serde_json::json!("ice-av")),
                            sdp_mid: None,
                            sdp_mline_index: None,
                            client_id: Some("viewer-av".into()),
                            app_control_id: Some(serde_json::json!("app-av")),
                        };
                        let _ = host.add_candidate(&soac).await;
                    }
                }
            })
        }));

        let offer = viewer_pc.create_offer(None).await.unwrap();
        let offer_sdp = offer.sdp.clone();
        viewer_pc.set_local_description(offer).await.unwrap();

        let answer_sdp = host
            .handle_offer(&SoacMessage {
                msg_type: "offer".into(),
                sdp: Some(offer_sdp),
                gzip_sdp: None,
                candidate: None,
                ice_id: Some(serde_json::json!("ice-av")),
                sdp_mid: None,
                sdp_mline_index: None,
                client_id: Some("viewer-av".into()),
                app_control_id: Some(serde_json::json!("app-av")),
            })
            .await
            .unwrap();
        assert!(answer_sdp.contains("a=max-message-size:262144"));

        viewer_pc
            .set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
            .await
            .unwrap();

        let viewer_for_cand = viewer_pc.clone();
        let pump = tokio::spawn(async move {
            while let Some(raw) = host_sig_out.recv().await {
                if let Some(payload) = raw.strip_prefix("42") {
                    if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(payload) {
                        if arr.first().and_then(|v| v.as_str()) == Some("soac") {
                            if let Some(cand) = arr.get(1).and_then(|v| v.pointer("/data/candidate")) {
                                if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(cand.clone()) {
                                    let _ = viewer_for_cand.add_ice_candidate(init).await;
                                }
                            }
                        }
                    }
                }
            }
        });

        // Verify CONTROL receives init fields 8, 13, 7.
        let mut seen = std::collections::HashSet::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while seen.len() < 3 && tokio::time::Instant::now() < deadline {
            if let Ok(Some(bytes)) = tokio::time::timeout(std::time::Duration::from_secs(2), ctrl_rx.recv()).await {
                if let Ok(fields) = crate::protocol::decode_wire(&bytes) {
                    for f in fields {
                        if matches!(f.number, 7 | 8 | 13) {
                            seen.insert(f.number);
                        }
                    }
                }
            }
        }
        assert_eq!(seen, std::collections::HashSet::from([7, 8, 13]));

        // Send a non-loopback SYN on FILE_DATA_CHANNEL and verify loopback_only rejects it.
        while file.ready_state() != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let syn = crate::portmap::frame(
            1,
            1,
            1,
            0,
            br#"{"version":1,"target_host":"192.0.2.1","target_port":80}"#,
        );
        file.send(&bytes::Bytes::from(syn)).await.unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), file_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let outer = crate::protocol::decode_wire(&reply).unwrap();
        let WireValue::Bytes(inner) = outer.iter().find(|f| f.number == 27).unwrap().value else {
            panic!("expected field 27");
        };
        let frame_fields = crate::protocol::decode_wire(inner).unwrap();
        let WireValue::Bytes(payload) = frame_fields.iter().find(|f| f.number == 5).unwrap().value else {
            panic!("expected SYN_ACK payload");
        };
        let ack: serde_json::Value = serde_json::from_slice(payload).unwrap();
        assert_eq!(ack["ok"], false);
        assert!(ack["error"].as_str().unwrap().contains("non-loopback"));

        pump.abort();
        let _ = viewer_pc.close().await;
        host.close().await;
    }
}
