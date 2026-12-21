//! Message 27 port mapping over FILE_DATA_CHANNEL; TCP half-close is unsupported.

use crate::protocol::{decode_wire, WireValue};
use crate::wire;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use webrtc::data_channel::RTCDataChannel;

pub const FILE: usize = 3;
pub type Packet = (usize, Vec<u8>);
pub type Inbox = Arc<Mutex<Option<mpsc::Sender<Packet>>>>;
pub const TIMEOUT: Duration = Duration::from_secs(30);

#[async_trait::async_trait]
pub trait Send: std::marker::Send + Sync {
    async fn send(&self, channel: usize, data: Vec<u8>) -> Result<(), String>;
}

#[derive(Clone)]
pub struct Transport(pub Arc<dyn Send>);

impl Transport {
    pub async fn send(&self, channel: usize, data: Vec<u8>) -> Result<(), String> {
        tokio::time::timeout(TIMEOUT, self.0.send(channel, data))
            .await
            .map_err(|_| "Transport send timeout")?
    }
}

struct Rtc(Vec<Arc<RTCDataChannel>>);

#[async_trait::async_trait]
impl Send for Rtc {
    async fn send(&self, channel: usize, data: Vec<u8>) -> Result<(), String> {
        let dc = self.0.get(channel).ok_or("Unknown channel")?;
        while dc.buffered_amount().await > 1024 * 1024 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        dc.send(&bytes::Bytes::from(data))
            .await
            .map_err(|_| "Data channel send failed")?;
        Ok(())
    }
}

pub fn attach(peer: &crate::rtc::Peer) -> Result<(Transport, mpsc::Receiver<Packet>), String> {
    let (tx, rx) = mpsc::channel(256);
    let mut slot = peer.tools.lock().unwrap();
    if slot.is_some() {
        return Err("Portmap transport already attached".into());
    }
    *slot = Some(tx);
    Ok((Transport(Arc::new(Rtc(peer.channels.clone()))), rx))
}

pub fn uint(data: &[u8], n: u32) -> u64 {
    decode_wire(data)
        .ok()
        .and_then(|f| {
            f.into_iter().find_map(|f| match (f.number, f.value) {
                (k, WireValue::Varint(v)) if k == n => Some(v),
                _ => None,
            })
        })
        .unwrap_or(0)
}

pub fn blob(data: &[u8], n: u32) -> Option<&[u8]> {
    decode_wire(data).ok()?.into_iter().find_map(|f| match (f.number, f.value) {
        (k, WireValue::Bytes(v)) if k == n => Some(v),
        _ => None,
    })
}

pub fn ints(fields: &[(u32, u64)]) -> Vec<u8> {
    let mut b = Vec::new();
    for &(n, v) in fields {
        wire::int(n, v, &mut b);
    }
    b
}

#[derive(Clone, Debug)]
pub struct Status {
    pub id: u64,
    pub name: String,
    pub local_port: u16,
    pub streams: usize,
    pub failures: u64,
}

struct Rule {
    status: Arc<Mutex<Status>>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

type Routes = Arc<Mutex<HashMap<(u64, u64), mpsc::Sender<(u64, Vec<u8>)>>>>;

pub struct PortMap {
    io: Transport,
    session: u64,
    next: Arc<AtomicU64>,
    routes: Routes,
    rules: Mutex<HashMap<u64, Rule>>,
    alive: watch::Receiver<()>,
    worker: tokio::task::JoinHandle<()>,
}

pub fn frame(session: u64, rule: u64, stream: u64, kind: u64, payload: &[u8]) -> Vec<u8> {
    let mut b = ints(&[(1, session), (2, rule), (3, stream), (4, kind)]);
    wire::bytes(5, payload, &mut b);
    wire::envelope(0, 27, &b)
}

struct Route {
    routes: Routes,
    key: (u64, u64),
    status: Arc<Mutex<Status>>,
}

impl Drop for Route {
    fn drop(&mut self) {
        self.routes.lock().unwrap().remove(&self.key);
        self.status.lock().unwrap().streams -= 1;
    }
}

impl Drop for PortMap {
    fn drop(&mut self) {
        self.worker.abort();
        for (_, r) in self.rules.lock().unwrap().drain() {
            let _ = r.stop.send(true);
        }
        self.routes.lock().unwrap().clear();
    }
}

impl PortMap {
    pub fn new(io: Transport, mut rx: mpsc::Receiver<Packet>) -> Self {
        let session = 1u64;
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        let route = routes.clone();
        let (life, alive) = watch::channel(());
        let worker = tokio::spawn(async move {
            let _life = life;
            while let Some((channel, b)) = rx.recv().await {
                if channel != FILE {
                    continue;
                }
                let Some(f) = blob(&b, 27) else { continue };
                let key = (uint(f, 2), uint(f, 3));
                let sender = route.lock().unwrap().get(&key).cloned();
                if uint(f, 1) != session || sender.is_none() {
                    let kinds = decode_wire(f)
                        .map(|x| {
                            x.iter()
                                .map(|w| {
                                    (
                                        w.number,
                                        match w.value {
                                            WireValue::Varint(_) => "varint",
                                            WireValue::Bytes(_) => "bytes",
                                            _ => "fixed",
                                        },
                                    )
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    log::warn!(
                        "Port mapping frame unmatched: fields={kinds:?} session_match={} route_match={} type={}",
                        uint(f, 1) == session,
                        sender.is_some(),
                        uint(f, 4)
                    );
                    continue;
                }
                if let Some(tx) = sender {
                    if tx
                        .try_send((uint(f, 4), blob(f, 5).unwrap_or_default().to_vec()))
                        .is_err()
                    {
                        route.lock().unwrap().remove(&key);
                    }
                }
            }
            route.lock().unwrap().clear();
        });
        Self {
            io,
            session,
            next: Arc::new(AtomicU64::new(1)),
            routes,
            rules: Mutex::new(HashMap::new()),
            alive,
            worker,
        }
    }

    pub async fn closed(&self) {
        let mut alive = self.alive.clone();
        let _ = alive.changed().await;
    }

    pub fn status(&self) -> Vec<Status> {
        self.rules
            .lock()
            .unwrap()
            .values()
            .map(|r| r.status.lock().unwrap().clone())
            .collect()
    }

    pub async fn add_rule(
        &self,
        name: impl Into<String>,
        local_port: u16,
        target_host: impl Into<String>,
        target_port: u16,
    ) -> Result<u64, String> {
        if self.worker.is_finished() {
            return Err("Forwarding transport closed".into());
        }
        let host = target_host.into();
        if host.trim().is_empty() || target_port == 0 {
            return Err("Invalid forwarding target".into());
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, local_port))
            .await
            .map_err(|_| format!("Cannot bind local forwarding port 127.0.0.1:{local_port}"))?;
        let port = listener
            .local_addr()
            .map_err(|_| "Cannot inspect local forwarding port")?
            .port();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let status = Arc::new(Mutex::new(Status {
            id,
            name: name.into(),
            local_port: port,
            streams: 0,
            failures: 0,
        }));
        let (stopper, mut stop) = watch::channel(false);
        let st = status.clone();
        let io = self.io.clone();
        let routes = self.routes.clone();
        let next = self.next.clone();
        let session = self.session;
        let mut disconnected = self.alive.clone();
        let task = tokio::spawn(async move {
            let mut streams = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = disconnected.changed() => break,
                    _ = streams.join_next(), if !streams.is_empty() => {}
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { break };
                        if st.lock().unwrap().streams >= 128 { continue; }
                        let stream = next.fetch_add(1, Ordering::Relaxed);
                        let (tx, rx) = mpsc::channel(64);
                        routes.lock().unwrap().insert((id, stream), tx);
                        st.lock().unwrap().streams += 1;
                        let guard = Route { routes: routes.clone(), key: (id, stream), status: st.clone() };
                        let io = io.clone();
                        let host = host.clone();
                        let mut cancel = stop.clone();
                        let mut transport_closed = disconnected.clone();
                        streams.spawn(async move {
                            let result = tokio::select! {
                                r = forward(&io, session, id, stream, socket, rx, &host, target_port) => r,
                                _ = cancel.changed() => Ok(()),
                                _ = transport_closed.changed() => Err("Forwarding transport closed".into()),
                            };
                            if let Err(reason) = &result {
                                guard.status.lock().unwrap().failures += 1;
                                log::warn!("Port mapping stream ended: {reason}");
                            }
                            let _ = io.send(FILE, frame(session, id, stream, 1, &[])).await;
                            drop(guard);
                        });
                    }
                }
            }
            drop(listener);
            while streams.join_next().await.is_some() {}
        });
        self.rules.lock().unwrap().insert(id, Rule { status, stop: stopper, task });
        Ok(id)
    }

    pub async fn remove_rule(&self, id: u64) -> Result<(), String> {
        let rule = self.rules.lock().unwrap().remove(&id).ok_or("Unknown forwarding rule")?;
        let _ = rule.stop.send(true);
        let mut task = rule.task;
        if tokio::time::timeout(TIMEOUT + Duration::from_secs(1), &mut task)
            .await
            .is_err()
        {
            task.abort();
            return Err("Forwarding shutdown timed out".into());
        }
        Ok(())
    }
}

async fn forward(
    io: &Transport,
    session: u64,
    rule: u64,
    stream: u64,
    mut socket: TcpStream,
    mut rx: mpsc::Receiver<(u64, Vec<u8>)>,
    host: &str,
    port: u16,
) -> Result<(), String> {
    let syn = serde_json::json!({ "version": 1, "target_host": host, "target_port": port }).to_string();
    io.send(FILE, frame(session, rule, stream, 0, syn.as_bytes())).await?;
    let ack = tokio::time::timeout(Duration::from_secs(12), rx.recv())
        .await
        .map_err(|_| "Forwarding SYN timeout")?
        .ok_or("Forwarding channel closed")?;
    if ack.0 != 3 {
        return Err(format!("Forwarding SYN answered with frame type {}", ack.0));
    }
    if serde_json::from_slice::<serde_json::Value>(&ack.1)
        .ok()
        .and_then(|v| v["ok"].as_bool())
        != Some(true)
    {
        return Err("Forwarding target rejected".into());
    }
    let mut buf = vec![0; 16 * 1024];
    loop {
        tokio::select! {
            r = socket.read(&mut buf) => {
                let n = r.map_err(|_| "Forwarding read failed")?;
                if n == 0 { break; }
                io.send(FILE, frame(session, rule, stream, 2, &buf[..n])).await?;
            }
            f = rx.recv() => match f {
                Some((2, b)) => if socket.write_all(&b).await.is_err() { break; },
                Some((1, _)) | None => break,
                Some((4, _)) => {},
                _ => return Err("Unexpected forwarding frame".into()),
            },
        }
    }
    let _ = socket.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    struct Loop(mpsc::Sender<Packet>);
    #[async_trait::async_trait]
    impl Send for Loop {
        async fn send(&self, channel: usize, data: Vec<u8>) -> Result<(), String> {
            self.0.send((channel, data)).await.map_err(|_| "closed".into())
        }
    }

    fn pair() -> (Transport, mpsc::Receiver<Packet>, mpsc::Sender<Packet>, mpsc::Receiver<Packet>) {
        let (tx_in, rx_in) = mpsc::channel(64);
        let (tx_out, rx_out) = mpsc::channel(64);
        (Transport(Arc::new(Loop(tx_out))), rx_in, tx_in, rx_out)
    }

    #[tokio::test]
    async fn port_mapping_roundtrips_tcp_stream_over_message_27() {
        let (io, rx, input, mut out) = pair();
        let p = PortMap::new(io, rx);
        let id = p.add_rule("ssh", 0, "127.0.0.1", 22).await.unwrap();
        let local_port = p.status()[0].local_port;

        let echo_server = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let echo_port = echo_server.local_addr().unwrap().port();

        let peer = tokio::spawn(async move {
            let mut tcp: Option<TcpStream> = None;
            while let Some((ch, pkt)) = out.recv().await {
                assert_eq!(ch, FILE);
                let f = blob(&pkt, 27).unwrap();
                let (s, r, t, k) = (uint(f, 1), uint(f, 2), uint(f, 3), uint(f, 4));
                match k {
                    0 => {
                        let req: serde_json::Value = serde_json::from_slice(blob(f, 5).unwrap()).unwrap();
                        assert_eq!(req["target_host"], "127.0.0.1");
                        assert_eq!(req["target_port"], 22);
                        let (stream, _) = echo_server.accept().await.unwrap();
                        tcp = Some(stream);
                        input
                            .send((FILE, frame(s, r, t, 3, br#"{"version":1,"ok":true}"#)))
                            .await
                            .unwrap();
                    }
                    2 => {
                        let payload = blob(f, 5).unwrap();
                        let sock = tcp.as_mut().unwrap();
                        sock.write_all(payload).await.unwrap();
                        let mut buf = vec![0; payload.len()];
                        sock.read_exact(&mut buf).await.unwrap();
                        input.send((FILE, frame(s, r, t, 2, &buf))).await.unwrap();
                    }
                    1 => break,
                    _ => {}
                }
            }
        });

        // Connect to local forwarded port, verify data round-trips via the mock peer.
        let mut client = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, local_port))
            .await
            .unwrap();
        // Also connect the echo server side by having the mock peer connect to echo_port?
        // In the mock above, echo_server.accept() awaits a connection; let's connect to it so it unblocks.
        let _server_side = tokio::spawn(async move {
            let mut s = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, echo_port)).await.unwrap();
            let mut b = [0u8; 5];
            s.read_exact(&mut b).await.unwrap();
            s.write_all(&b).await.unwrap();
        });

        client.write_all(b"hello").await.unwrap();
        let mut reply = [0u8; 5];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"hello");
        drop(client);

        p.remove_rule(id).await.unwrap();
        peer.await.unwrap();
        let _ = StdMutex::new(());
    }
}
