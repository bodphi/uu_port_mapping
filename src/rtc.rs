use crate::{
    api::JoinData,
    portmap::{Inbox, FILE},
    signal::Signal,
    wire::{self, Shape, CHANNELS},
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::mpsc;
use webrtc::{
    api::{media_engine::MediaEngine, setting_engine::SettingEngine, APIBuilder},
    data_channel::{data_channel_init::RTCDataChannelInit, data_channel_state::RTCDataChannelState, RTCDataChannel},
    ice_transport::{
        ice_credential_type::RTCIceCredentialType, ice_candidate::RTCIceCandidateInit, ice_server::RTCIceServer,
    },
    peer_connection::{
        configuration::RTCConfiguration, peer_connection_state::RTCPeerConnectionState,
        policy::ice_transport_policy::RTCIceTransportPolicy, sdp::session_description::RTCSessionDescription,
        RTCPeerConnection,
    },
};

pub fn configuration(result: &Value) -> Result<RTCConfiguration, String> {
    let list = result
        .get("iceServers")
        .and_then(Value::as_array)
        .ok_or("Control acknowledgement missing iceServers")?;
    let mut servers = Vec::new();
    for server in list {
        let urls = match server.get("urls") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| v.as_str().map(str::to_owned).ok_or("Invalid ICE URL"))
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("Invalid ICE URLs".into()),
        };
        if urls.is_empty()
            || urls
                .iter()
                .any(|u| !["stun:", "stuns:", "turn:", "turns:"].iter().any(|p| u.starts_with(p)))
        {
            return Err("Invalid ICE URL scheme".into());
        }
        let string = |key| match server.get(key) {
            Some(Value::String(s)) => Ok(s.clone()),
            None => Ok(String::new()),
            _ => Err("Invalid ICE authentication"),
        };
        servers.push(RTCIceServer {
            urls,
            username: string("username")?,
            credential: string("credential")?,
            credential_type: RTCIceCredentialType::Password,
        });
    }
    let relay = match result.get("force_relay") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err("Invalid relay policy".into()),
    };
    let has_turn = servers
        .iter()
        .any(|s| s.urls.iter().any(|u| u.starts_with("turn:") || u.starts_with("turns:")));
    if relay && !has_turn {
        return Err("Relay-only session without TURN".into());
    }
    let requested = std::env::var("UU_VIEWER_FORCE_RELAY").is_ok_and(|v| v == "1");
    let force_relay = relay || (requested && has_turn);
    Ok(RTCConfiguration {
        ice_servers: servers,
        ice_transport_policy: if force_relay {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        },
        ..Default::default()
    })
}

#[derive(Default)]
pub struct Observed {
    pub control_open: AtomicBool,
    pub echo_received: AtomicBool,
}

pub struct Peer {
    pub tools: Inbox,
    pub pc: Arc<RTCPeerConnection>,
    pub channels: Vec<Arc<RTCDataChannel>>,
    pub observed: Arc<Observed>,
    answered: bool,
    early: Vec<RTCIceCandidateInit>,
    app_id: String,
    ice_id: String,
    remote_client: String,
}

impl Peer {
    pub async fn new(
        config: RTCConfiguration,
        app_id: &str,
        ice_id: &str,
        remote_client: &str,
        outbound: mpsc::Sender<Value>,
        settings: SettingEngine,
    ) -> Result<Self, String> {
        let mut engine = MediaEngine::default();
        let registry = webrtc::api::interceptor_registry::register_default_interceptors(
            webrtc::interceptor::registry::Registry::new(),
            &mut engine,
        )
        .map_err(|_| "RTP interceptor initialization failed")?;
        let api = APIBuilder::new()
            .with_media_engine(engine)
            .with_setting_engine(settings)
            .with_interceptor_registry(registry)
            .build();
        let pc = Arc::new(
            api.new_peer_connection(config)
                .await
                .map_err(|e| format!("Peer creation failed: {}", crate::auth::transport_error(&e)))?,
        );
        let tools: Inbox = Arc::new(Mutex::new(None));
        let inbox = tools.clone();
        pc.on_peer_connection_state_change(Box::new(move |state| {
            log::info!("Peer connection state: {state}");
            if matches!(state, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {
                inbox.lock().unwrap().take();
            }
            Box::pin(async {})
        }));
        let observed = Arc::new(Observed::default());
        let (app, ice, client) = (app_id.to_owned(), ice_id.to_owned(), remote_client.to_owned());
        let weak_pc = Arc::downgrade(&pc);
        pc.on_ice_candidate(Box::new(move |candidate| {
            let weak_pc = weak_pc.clone();
            let tx = outbound.clone();
            let (app, ice, client) = (app.clone(), ice.clone(), client.clone());
            Box::pin(async move {
                if let Some(candidate) = candidate {
                    if let Ok(mut value) = candidate.to_json() {
                        if let Some(pc) = weak_pc.upgrade() {
                            if let Some(local) = pc.local_description().await {
                                if let Some(mid) = local.sdp.lines().find_map(|line| line.strip_prefix("a=mid:")) {
                                    value.sdp_mid = Some(mid.trim().into());
                                    value.sdp_mline_index = Some(0);
                                }
                            }
                        }
                        let _ = tx
                            .send(json!({
                                "client_id": client,
                                "data": { "type": "candidate", "candidate": value, "ice_id": ice, "app_control_id": app }
                            }))
                            .await;
                    }
                }
            })
        }));

        let mut channels = Vec::new();
        for label in CHANNELS {
            channels.push(
                pc.create_data_channel(label, Some(RTCDataChannelInit { ordered: Some(true), ..Default::default() }))
                    .await
                    .map_err(|_| "Data channel creation failed")?,
            );
        }

        for (index, channel) in channels.iter().enumerate() {
            if index == 0 {
                let weak = Arc::downgrade(channel);
                let state = observed.clone();
                channel.on_open(Box::new(move || {
                    Box::pin(async move {
                        state.control_open.store(true, Ordering::Release);
                        if let Some(channel) = weak.upgrade() {
                            let _ = channel.send(&bytes::Bytes::from(wire::echo_request(1))).await;
                        }
                    })
                }));
            }
            let closed = tools.clone();
            let state = observed.clone();
            channel.on_close(Box::new(move || {
                let closed = closed.clone();
                let state = state.clone();
                Box::pin(async move {
                    if index == 0 {
                        state.control_open.store(false, Ordering::Release);
                    }
                    if [0, 3, 4].contains(&index) {
                        closed.lock().unwrap().take();
                    }
                })
            }));

            let state = observed.clone();
            let inbox = tools.clone();
            let control_for_echo = if index == 0 { Arc::downgrade(channel) } else { std::sync::Weak::new() };
            channel.on_message(Box::new(move |message| {
                let state = state.clone();
                let inbox = inbox.clone();
                let control_for_echo = control_for_echo.clone();
                Box::pin(async move {
                    if index == 0 {
                        if wire::echo_matches(&message.data, 1) {
                            state.echo_received.store(true, Ordering::Release);
                        }
                        if let Some(request) = wire::echo_request_seq(&message.data) {
                            if let Some(control) = control_for_echo.upgrade() {
                                let _ = control
                                    .send(&bytes::Bytes::from(wire::echo_response(1_000_000 + request, request)))
                                    .await;
                            }
                        }
                    }
                    let has = |n: &[u32]| {
                        crate::protocol::decode_wire(&message.data)
                            .is_ok_and(|f| f.iter().any(|x| n.contains(&x.number)))
                    };
                    let route = if index == 1 && has(&[21, 22, 27]) { FILE } else { index };
                    let wanted = index == FILE || route == FILE;
                    let sender = inbox.lock().unwrap().clone();
                    if let (true, Some(sender)) = (wanted, sender) {
                        if let Err(mpsc::error::TrySendError::Closed(_)) = sender.try_send((route, message.data.to_vec()))
                        {
                            let mut slot = inbox.lock().unwrap();
                            if slot.as_ref().is_some_and(|s| s.same_channel(&sender)) {
                                slot.take();
                            }
                        }
                    }
                })
            }));
        }

        Ok(Self {
            tools,
            pc,
            channels,
            observed,
            answered: false,
            early: Vec::new(),
            app_id: app_id.into(),
            ice_id: ice_id.into(),
            remote_client: remote_client.into(),
        })
    }

    pub async fn offer(&self) -> Result<Value, String> {
        let offer = self.pc.create_offer(None).await.map_err(|_| "Create offer failed")?;
        let mut sdp = offer.sdp.clone();
        self.pc
            .set_local_description(offer)
            .await
            .map_err(|_| "Set local offer failed")?;
        if !sdp.contains("a=x-uuremote-quic") {
            if let Some(i) = sdp.find("a=group:BUNDLE") {
                sdp.insert_str(i, "a=x-uuremote-quic\r\n");
            }
        }
        sdp = with_max_message_size(&sdp);
        Ok(json!({
            "client_id": self.remote_client,
            "data": {
                "type": "offer",
                "sdp": sdp,
                "ice_id": self.ice_id,
                "app_control_id": self.app_id,
                "ice_network_type": 3
            }
        }))
    }

    pub async fn receive(&mut self, event: &Value) -> Result<(), String> {
        let body = event.get("data").unwrap_or(event);
        if !self.matches_route(event) {
            return Ok(());
        }
        match body.get("type").and_then(Value::as_str) {
            Some("answer") => {
                if self.answered {
                    return Ok(());
                }
                let sdp = answer_sdp(body)?;
                let answer = RTCSessionDescription::answer(sdp).map_err(|_| "Invalid answer")?;
                self.pc
                    .set_remote_description(answer)
                    .await
                    .map_err(|_| "Set remote answer failed")?;
                self.answered = true;
                for c in self.early.drain(..) {
                    self.pc
                        .add_ice_candidate(c)
                        .await
                        .map_err(|_| "Queued ICE candidate failed")?;
                }
            }
            Some("candidate") => {
                let value = body.get("candidate").ok_or("Missing candidate")?;
                let candidate = if let Some(s) = value.as_str() {
                    RTCIceCandidateInit {
                        candidate: s.into(),
                        sdp_mid: body.get("sdp_mid").and_then(Value::as_str).map(str::to_owned),
                        sdp_mline_index: body
                            .get("sdp_mline_index")
                            .and_then(Value::as_u64)
                            .and_then(|v| u16::try_from(v).ok()),
                        ..Default::default()
                    }
                } else {
                    serde_json::from_value(value.clone()).map_err(|_| "Invalid candidate")?
                };
                if self.answered {
                    self.pc
                        .add_ice_candidate(candidate)
                        .await
                        .map_err(|_| "ICE candidate failed")?;
                } else {
                    if self.early.len() >= 256 {
                        return Err("Too many early ICE candidates".into());
                    }
                    self.early.push(candidate);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn matches_route(&self, event: &Value) -> bool {
        let body = event.get("data").unwrap_or(event);
        !body
            .get("ice_id")
            .is_some_and(|v| v.as_str() != Some(self.ice_id.as_str()))
            && !body
                .get("app_control_id")
                .is_some_and(|v| v.as_str() != Some(self.app_id.as_str()))
            && !event
                .get("client_id")
                .is_some_and(|v| v.as_str() != Some(self.remote_client.as_str()))
    }

    pub async fn close(&self) {
        self.tools.lock().unwrap().take();
        let _ = self.pc.close().await;
    }
}

fn answer_sdp(body: &Value) -> Result<String, String> {
    if let Some(s) = body.get("sdp").and_then(Value::as_str) {
        if s.len() <= 1024 * 1024 {
            return Ok(s.into());
        }
    }
    if let Some(s) = body.get("gzip_sdp").and_then(Value::as_str) {
        use base64::Engine;
        use std::io::Read;
        if s.len() > 2 * 1024 * 1024 {
            return Err("Compressed answer too large".into());
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(s)
            .map_err(|_| "Invalid compressed answer")?;
        let mut output = String::new();
        flate2::read::GzDecoder::new(data.as_slice())
            .take(1024 * 1024 + 1)
            .read_to_string(&mut output)
            .map_err(|_| "Invalid compressed answer")?;
        if output.len() <= 1024 * 1024 {
            return Ok(output);
        }
    }
    Err("Answer missing or too large".into())
}

pub fn with_max_message_size(sdp: &str) -> String {
    if sdp.contains("a=max-message-size:") {
        return sdp.to_owned();
    }
    let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(sdp.len() + 32);
    for line in sdp.split_inclusive('\n') {
        out.push_str(line);
        if line.trim_end().starts_with("a=sctp-port:") {
            out.push_str("a=max-message-size:262144");
            out.push_str(eol);
        }
    }
    out
}

pub struct Session {
    pub peer: Peer,
    signal: Signal,
    candidates: mpsc::Receiver<Value>,
}

impl Session {
    pub async fn open(room: &JoinData, shape: &Shape, device: &str, timeout: Duration) -> Result<Self, String> {
        shape.validate()?;
        let app = wire::uuid();
        let ice = hex::encode(rand::random::<[u8; 16]>());
        let ws_timeout = if room.ws_connect_timeout_ms > 0 {
            Duration::from_millis(room.ws_connect_timeout_ms as u64)
        } else {
            timeout
        };
        let mut signal = Signal::connect(&room.signaling_list, &room.token, ws_timeout, true).await?;
        let result = async {
            let result = signal
                .control(shape.control(&app)?, shape.connect_options(device)?, timeout)
                .await?;
            if result
                .get("app_control_id")
                .is_some_and(|v| v.as_str() != Some(app.as_str()))
            {
                return Err("Control acknowledgement belongs to another session".into());
            }
            let ice = result
                .get("ice_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .map(str::to_owned)
                .unwrap_or(ice);
            let remote = result
                .get("client_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("Control acknowledgement missing peer route")?;
            let config = configuration(&result)?;
            let (tx, rx) = mpsc::channel(256);
            let peer = Peer::new(config, &app, &ice, remote, tx, SettingEngine::default()).await?;
            match peer.offer().await {
                Ok(offer) => match signal.soac(offer).await {
                    Ok(()) => Ok((peer, rx)),
                    Err(e) => {
                        peer.close().await;
                        Err(e)
                    }
                },
                Err(e) => {
                    peer.close().await;
                    Err(e)
                }
            }
        }
        .await;
        match result {
            Ok((peer, candidates)) => Ok(Self { peer, signal, candidates }),
            Err(e) => {
                signal.close().await;
                Err(e)
            }
        }
    }

    pub async fn wait_ready(&mut self, timeout: Duration) -> Result<(), String> {
        let ready = async {
            loop {
                let control_open = self.peer.channels[0].ready_state() == RTCDataChannelState::Open;
                let file_open = self.peer.channels[FILE].ready_state() == RTCDataChannelState::Open;
                let echo_ok = self.peer.observed.echo_received.load(Ordering::Acquire);
                if control_open && file_open && echo_ok {
                    break;
                }
                tokio::select! {
                    r = self.step() => r?,
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
            Ok::<_, String>(())
        };
        tokio::time::timeout(timeout, ready)
            .await
            .map_err(|_| "Port mapping connection timed out".to_string())?
    }

    pub async fn step(&mut self) -> Result<(), String> {
        tokio::select! {
            candidate = self.candidates.recv() => {
                if let Some(candidate) = candidate {
                    self.signal.soac(candidate).await?;
                }
            }
            event = self.signal.event() => {
                let event = event?;
                match event.get(0).and_then(Value::as_str) {
                    Some("soac") => if let Some(body) = event.get(1) {
                        self.peer.receive(body).await?;
                    },
                    Some("released" | "left" | "leave") => {
                        if self.peer.matches_route(event.get(1).unwrap_or(&Value::Null)) {
                            return Err("Remote session released".into());
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub async fn close(&mut self) {
        self.peer.close().await;
        self.signal.close().await;
    }
}
