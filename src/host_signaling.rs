//! Engine.IO v4 / Socket.IO host-side (controlled) signaling client.
//! Mirrors `uu-remote-linux/src/signaling.rs` for room presence, reconnect-key refresh,
//! binary `be-controlled` ConnectOptions, and `soac` offer/answer/candidate exchange.

use crate::host_ice::SessionIce;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

const SEND_STALL_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const WATCHDOG_TICK: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoacMessage {
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gzip_sdp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ice_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdp_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdp_mline_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_control_id: Option<Value>,
}

pub enum HostSignalingEvent {
    Connected,
    RoomInfoAck,
    DeviceInfoChanged(Value),
    ConnectRequest {
        capture_type: u64,
        ice_id: Option<String>,
        transport: SessionIce,
    },
    Soac(SoacMessage),
    Released(Value),
    Left(Value),
    Disconnected,
}

pub struct HostSignalingClient {
    tx_outgoing: mpsc::Sender<String>,
    _reconnect_key: Arc<std::sync::Mutex<Option<String>>>,
}

#[cfg(test)]
impl HostSignalingClient {
    pub fn mock() -> (Arc<Self>, mpsc::Receiver<String>) {
        let (tx_outgoing, rx) = mpsc::channel(64);
        (
            Arc::new(Self {
                tx_outgoing,
                _reconnect_key: Arc::new(std::sync::Mutex::new(None)),
            }),
            rx,
        )
    }
}

fn refreshed_key(ack: &Value) -> Option<String> {
    let values = ack.as_array()?;
    if values.first()?.as_str()? != "success" {
        return None;
    }
    let key = values.get(1)?.get("reconnect_key")?.as_str()?;
    (!key.is_empty() && key.len() <= 16384).then(|| key.to_owned())
}

async fn send_event(sender: &mpsc::Sender<HostSignalingEvent>, event: HostSignalingEvent) -> bool {
    matches!(
        tokio::time::timeout(SEND_STALL_TIMEOUT, sender.send(event)).await,
        Ok(Ok(()))
    )
}

impl HostSignalingClient {
    pub async fn connect(
        url: &str,
        room_token: &str,
        event_sender: mpsc::Sender<HostSignalingEvent>,
    ) -> Result<Self, String> {
        let ws_url = format!("{}/socket.io/?transport=websocket&EIO=4", url.trim_end_matches('/'));
        let mut req = ws_url
            .into_client_request()
            .map_err(|_| "Invalid WS request".to_string())?;
        req.headers_mut().insert(
            "X-NRD-AUTH",
            room_token.parse().map_err(|_| "Invalid token header")?,
        );

        let ws_stream = crate::ws_transport::connect(req, CONNECT_TIMEOUT).await?;
        log::info!("Host signaling connected to Engine.IO / Socket.IO");
        let (mut write, mut read) = ws_stream.split();
        let (tx_outgoing, mut rx_outgoing) = mpsc::channel::<String>(32);
        let started = Instant::now();
        let last_rx = Arc::new(AtomicU64::new(0));
        let ping_window_ms = Arc::new(AtomicU64::new(45_000));
        let receiver_done = Arc::new(AtomicBool::new(false));

        let writer = tokio::spawn(async move {
            while let Some(msg) = rx_outgoing.recv().await {
                match tokio::time::timeout(SEND_STALL_TIMEOUT, write.send(Message::Text(msg))).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) | Err(_) => {
                        log::warn!("Host signaling send failed or stalled");
                        break;
                    }
                }
            }
        });
        let writer_abort = writer.abort_handle();

        let tx_out_clone = tx_outgoing.clone();
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        let reconnect_key = Arc::new(std::sync::Mutex::new(None));
        let refreshed = reconnect_key.clone();

        let watchdog_events = event_sender.clone();
        let watchdog_last_rx = last_rx.clone();
        let watchdog_ping_window_ms = ping_window_ms.clone();
        let watchdog_done = receiver_done.clone();

        let receiver = tokio::spawn(async move {
            let mut req_counter = 10u64;
            let mut last_ping = started;
            let mut pings = 0u64;
            let mut connected = false;
            let mut next_refresh = tokio::time::Instant::now() + Duration::from_secs(30);
            let mut refresh_acks = std::collections::VecDeque::new();
            let mut accepted_refresh = 0u64;
            let mut pending_binary: Option<(String, Value)> = None;
            let mut ping_window = Duration::from_secs(45);
            let mut ping_deadline = tokio::time::Instant::now() + ping_window;

            loop {
                let msg_res = tokio::select! {
                    _ = event_sender.closed() => break,
                    _ = tokio::time::sleep_until(ping_deadline) => {
                        log::warn!("Host signaling heartbeat lost: generation={} age_s={} pings={}", generation, started.elapsed().as_secs(), pings);
                        let _ = send_event(&event_sender, HostSignalingEvent::Disconnected).await;
                        break;
                    }
                    _ = tokio::time::sleep_until(next_refresh), if connected => {
                        req_counter += 1;
                        refresh_acks.push_back(req_counter);
                        if refresh_acks.len() > 16 {
                            refresh_acks.pop_front();
                        }
                        let packet = format!("42{}[\"refresh_reconnect_key\"]", req_counter);
                        if tx_out_clone.try_send(packet).is_err() {
                            let _ = send_event(&event_sender, HostSignalingEvent::Disconnected).await;
                            break;
                        }
                        next_refresh = tokio::time::Instant::now() + Duration::from_secs(30);
                        continue;
                    }
                    msg = read.next() => match msg {
                        Some(msg) => msg,
                        None => {
                            let _ = send_event(&event_sender, HostSignalingEvent::Disconnected).await;
                            break;
                        }
                    }
                };
                if msg_res.is_ok() {
                    last_rx.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
                match msg_res {
                    Ok(Message::Text(txt)) => {
                        if txt.starts_with('0') {
                            if let Ok(open) = serde_json::from_str::<Value>(&txt[1..]) {
                                if let (Some(interval), Some(timeout)) = (
                                    open.get("pingInterval").and_then(Value::as_u64),
                                    open.get("pingTimeout").and_then(Value::as_u64),
                                ) {
                                    ping_window = Duration::from_millis(
                                        interval.saturating_add(timeout).clamp(5_000, 300_000),
                                    );
                                    ping_window_ms.store(ping_window.as_millis() as u64, Ordering::Relaxed);
                                    ping_deadline = tokio::time::Instant::now() + ping_window;
                                }
                            }
                            if tx_out_clone.try_send("40".into()).is_err() {
                                let _ = send_event(&event_sender, HostSignalingEvent::Disconnected).await;
                                break;
                            }
                        } else if txt == "2" {
                            last_ping = Instant::now();
                            pings += 1;
                            ping_deadline = tokio::time::Instant::now() + ping_window;
                            if tx_out_clone.try_send("3".into()).is_err() {
                                let _ = send_event(&event_sender, HostSignalingEvent::Disconnected).await;
                                break;
                            }
                        } else if txt.starts_with("40") {
                            connected = true;
                            next_refresh = tokio::time::Instant::now() + Duration::from_secs(30);
                            req_counter += 1;
                            let room_req = format!("42{}[\"room_info\"]", req_counter);
                            if tx_out_clone.try_send(room_req).is_err() {
                                let _ = send_event(&event_sender, HostSignalingEvent::Disconnected).await;
                                break;
                            }
                            if !send_event(&event_sender, HostSignalingEvent::Connected).await {
                                break;
                            }
                        } else if txt.starts_with("43") {
                            let begin = txt.find('[').unwrap_or(2);
                            let ack_id = txt[2..begin].parse::<u64>().ok();
                            if let Ok(v) = serde_json::from_str::<Value>(&txt[begin..]) {
                                if let Some(id) = ack_id.filter(|id| refresh_acks.contains(id)) {
                                    refresh_acks.retain(|pending| *pending != id);
                                    let key = refreshed_key(&v);
                                    let success = key.is_some();
                                    if success && id > accepted_refresh {
                                        accepted_refresh = id;
                                        *refreshed.lock().unwrap() = key;
                                        next_refresh = tokio::time::Instant::now() + Duration::from_secs(300);
                                    }
                                    log::info!("Signaling reconnect-key refresh: success={success}");
                                } else if !send_event(&event_sender, HostSignalingEvent::RoomInfoAck).await {
                                    break;
                                }
                            }
                        } else if txt.starts_with("45") || txt.starts_with("46") {
                            let body = txt.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-');
                            let parsed = serde_json::from_str::<Value>(body).ok();
                            let name = parsed
                                .as_ref()
                                .and_then(|v| v.get(0).and_then(Value::as_str))
                                .unwrap_or_default()
                                .chars()
                                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                                .take(48)
                                .collect::<String>();
                            let header = parsed
                                .and_then(|v| v.get(1).cloned())
                                .unwrap_or(Value::Null);
                            pending_binary = Some((name, header));
                        } else if txt.starts_with("42") {
                            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&txt[2..]) {
                                if arr.len() >= 2 {
                                    let event_name = arr[0].as_str().unwrap_or_default();
                                    let data = &arr[1];
                                    match event_name {
                                        "bmsg_push" => {
                                            if !send_event(
                                                &event_sender,
                                                HostSignalingEvent::DeviceInfoChanged(data.clone()),
                                            )
                                            .await
                                            {
                                                break;
                                            }
                                        }
                                        "be-controlled" => {
                                            log::info!("Incoming remote control session request; awaiting offer");
                                        }
                                        "soac" => {
                                            let (target_val, client_id_opt) = if let Some(inner) = data.get("data") {
                                                (
                                                    inner.clone(),
                                                    data.get("client_id").and_then(Value::as_str).map(str::to_owned),
                                                )
                                            } else {
                                                (data.clone(), None)
                                            };
                                            match serde_json::from_value::<SoacMessage>(target_val) {
                                                Ok(mut soac) => {
                                                    if soac.client_id.is_none() {
                                                        soac.client_id = client_id_opt;
                                                    }
                                                    if !send_event(&event_sender, HostSignalingEvent::Soac(soac)).await
                                                    {
                                                        break;
                                                    }
                                                }
                                                Err(_) => {
                                                    log::error!("Failed to deserialize SoacMessage (payload omitted)");
                                                }
                                            }
                                        }
                                        "released" => {
                                            if !send_event(
                                                &event_sender,
                                                HostSignalingEvent::Released(data.clone()),
                                            )
                                            .await
                                            {
                                                break;
                                            }
                                        }
                                        "left" | "leave" => {
                                            let ice_id = data.get("ice_id").and_then(Value::as_str).unwrap_or("");
                                            if ice_id.is_empty() {
                                                log::warn!("Cloud room leave without peer identifier; renewing room");
                                                if !send_event(&event_sender, HostSignalingEvent::Disconnected).await {
                                                    break;
                                                }
                                            } else if !send_event(
                                                &event_sender,
                                                HostSignalingEvent::Left(data.clone()),
                                            )
                                            .await
                                            {
                                                break;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    Ok(Message::Binary(data)) => {
                        let data: &[u8] = if data.first() == Some(&4) && crate::protocol::decode_wire(&data).is_err() {
                            &data[1..]
                        } else {
                            &data
                        };
                        let fields = crate::protocol::decode_wire(data).ok();
                        let capture_type = fields
                            .as_deref()
                            .and_then(|f| {
                                f.iter().find_map(|x| match (x.number, &x.value) {
                                    (1, crate::protocol::WireValue::Varint(v)) => Some(*v),
                                    _ => None,
                                })
                            })
                            .unwrap_or(0);
                        if let Some((name, header)) = pending_binary.take() {
                            if name == "be-controlled" {
                                let ice_id = ["ice_id", "iceId"]
                                    .iter()
                                    .find_map(|k| header.get(*k).or_else(|| header.get("data").and_then(|d| d.get(*k))))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                log::info!(
                                    "be-controlled connect request: capture_type={} ice_id_present={}",
                                    capture_type,
                                    ice_id.is_some()
                                );
                                if !send_event(
                                    &event_sender,
                                    HostSignalingEvent::ConnectRequest {
                                        capture_type,
                                        ice_id,
                                        transport: SessionIce::from_header(&header),
                                    },
                                )
                                .await
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => {
                        log::warn!(
                            "Host signaling closed: generation={} age_s={} last_ping_gap_s={}",
                            generation,
                            started.elapsed().as_secs(),
                            last_ping.elapsed().as_secs()
                        );
                        let _ = send_event(&event_sender, HostSignalingEvent::Disconnected).await;
                        break;
                    }
                    _ => {}
                }
            }
            let events = event_sender.clone();
            tokio::spawn(async move {
                let _ = events.send(HostSignalingEvent::Disconnected).await;
            });
            receiver_done.store(true, Ordering::Relaxed);
            writer.abort();
        });
        let receiver_abort = receiver.abort_handle();

        tokio::spawn(async move {
            let mut tick = tokio::time::interval(WATCHDOG_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if watchdog_done.load(Ordering::Relaxed) || watchdog_events.is_closed() {
                    return;
                }
                let window_ms = watchdog_ping_window_ms.load(Ordering::Relaxed);
                let idle_ms = (started.elapsed().as_millis() as u64)
                    .saturating_sub(watchdog_last_rx.load(Ordering::Relaxed));
                if idle_ms <= window_ms {
                    continue;
                }
                log::warn!("Host signaling heartbeat lost (watchdog): idle_s={}", idle_ms / 1000);
                let events = watchdog_events.clone();
                tokio::spawn(async move {
                    let _ = events.send(HostSignalingEvent::Disconnected).await;
                });
                receiver_abort.abort();
                writer_abort.abort();
                return;
            }
        });

        Ok(Self {
            tx_outgoing,
            _reconnect_key: reconnect_key,
        })
    }

    pub async fn emit_event(&self, event: &str, payload: Value) -> Result<(), String> {
        let packet = format!("42{}", serde_json::json!([event, payload]));
        tokio::time::timeout(SEND_STALL_TIMEOUT, self.tx_outgoing.send(packet))
            .await
            .map_err(|_| "signaling send stalled".to_string())?
            .map_err(|e| e.to_string())
    }

    pub async fn emit_soac(&self, soac: SoacMessage) -> Result<(), String> {
        let payload = if let Some(cid) = &soac.client_id {
            serde_json::json!({ "client_id": cid, "data": soac }).to_string()
        } else {
            serde_json::to_string(&soac).map_err(|e| e.to_string())?
        };
        let msg = format!("42[\"soac\",{}]", payload);
        log::info!("Emitting host soac packet: type={}", soac.msg_type);
        tokio::time::timeout(SEND_STALL_TIMEOUT, self.tx_outgoing.send(msg))
            .await
            .map_err(|_| "Send soac timed out".to_string())?
            .map_err(|e| format!("Send soac error: {}", e))
    }
}
