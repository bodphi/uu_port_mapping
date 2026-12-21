mod api;
mod auth;
mod config;
mod host;
mod host_ice;
mod host_init;
mod host_peer;
mod host_portmap;
mod host_signaling;
mod i18n;
mod login;
mod mapping_config;
mod portmap;
mod protocol;
mod rtc;
mod signal;
mod wire;
mod ws_transport;

use api::Api;
use mapping_config::ResolvedRule;
use portmap::PortMap;
use rtc::Session;
use std::path::PathBuf;
use std::time::Duration;
use wire::Shape;

const HELP: &str = "\
uu_port_mapping — Standalone UU Remote port mapping client & host

Usage:
  uu_port_mapping login [--reset]
      Sign in via terminal QR code (use --reset to re-register device identity/name)
  uu_port_mapping devices
      List bound and shared devices on the signed-in account
  uu_port_mapping init [-c PATH | --config PATH]
      Generate an example CSV port mapping config
  uu_port_mapping run [-c PATH | --config PATH]
      Client mode: connect to remote devices and forward ports from the mapping config (CSV or JSON)
  uu_port_mapping portmap <DEVICE_ID> <LOCAL_PORT> <TARGET_HOST> <TARGET_PORT>
      Client mode: single-rule CLI shortcut
  uu_port_mapping serve [--loopback-only]
      Host mode: register this machine online so others can port-map into it (no desktop control)

Environment:
  UU_CONFIG                      Override login config.json path
  UU_PORTMAP_CONFIG              Override portmap.csv / portmap.json path
  UU_VIEWER_FORCE_RELAY=1        Client mode: force TURN relay instead of direct ICE
  UU_PORT_MAPPING=0              Host mode: reject all incoming port-mapping requests
  UU_PORT_MAPPING_LOOPBACK_ONLY=1  Host mode: allow forwarding only to 127.0.0.1/localhost/::1
  UU_USE_PROXY=1                 Honor HTTP/HTTPS proxy environment variables";

fn parse_config_arg(args: &[String], default: PathBuf) -> Result<PathBuf, String> {
    match args {
        [] => Ok(default),
        [flag, path] if flag == "-c" || flag == "--config" => {
            if path.trim().is_empty() {
                return Err("Config path cannot be empty".into());
            }
            Ok(PathBuf::from(path))
        }
        [path] if !path.starts_with('-') => Ok(PathBuf::from(path)),
        _ => Err(HELP.into()),
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Off)
        .filter_module("uu_port_mapping", log::LevelFilter::Info)
        .init();
    if let Err(error) = run(&args).await {
        eprintln!("{error}");
        std::process::exit(2);
    }
}

async fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h" | "help") => {
            println!("{HELP}");
            Ok(())
        }
        Some("login") => match &args[1..] {
            [] => login::run(false).await,
            [flag] if flag == "--reset" => login::run(true).await,
            _ => Err(HELP.into()),
        },
        Some("devices") if args.len() == 1 => list_devices().await,
        Some("init") => {
            let path = parse_config_arg(&args[1..], mapping_config::default_csv_path())?;
            mapping_config::write_template(&path)?;
            println!("Created mapping config template at {}", path.display());
            Ok(())
        }
        Some("run" | "start") => {
            let path = parse_config_arg(&args[1..], mapping_config::default_path())?;
            let rules = mapping_config::load(&path)?;
            run_from_rules(rules).await
        }
        Some("serve") => {
            let loopback_flag = match &args[1..] {
                [] => false,
                [flag] if flag == "--loopback-only" => true,
                _ => return Err(HELP.into()),
            };
            let loopback_env = std::env::var("UU_PORT_MAPPING_LOOPBACK_ONLY")
                .is_ok_and(|v| v.trim() == "1");
            let creds = credentials()?;
            host::serve(creds, loopback_flag || loopback_env).await
        }
        Some("portmap") if args.len() == 5 => {
            let device_id = args[1].trim();
            if device_id.is_empty() {
                return Err("Invalid device ID".into());
            }
            let local_port: u16 = args[2].parse().map_err(|_| "Invalid local port")?;
            let target_host = args[3].trim();
            let target_port: u16 = args[4].parse().map_err(|_| "Invalid target port")?;
            if target_host.is_empty() || target_port == 0 {
                return Err("Invalid forwarding target".into());
            }
            run_from_rules(vec![ResolvedRule {
                alias: "cli".into(),
                device_id: device_id.to_owned(),
                local_port,
                target_host: target_host.to_owned(),
                target_port,
            }])
            .await
        }
        _ => Err(HELP.into()),
    }
}

fn credentials() -> Result<auth::Credentials, String> {
    auth::Credentials::load(
        config::read_fresh()
            .map_err(|_| "Cannot read credential configuration")?
            .as_ref(),
    )
}

async fn list_devices() -> Result<(), String> {
    let creds = credentials()?;
    let api = Api::new(auth::UUAuthClient::new(creds.clone()), creds.api_base());
    let data = api.device_list().await.map_err(|e| e.to_string())?;
    let current = data.pointer("/current_device/device_id").and_then(serde_json::Value::as_str);
    let mut seen_current = false;
    let print_dev = |section: &str, dev: &serde_json::Value, is_current: bool| {
        let id = dev
            .get("device_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let name = dev
            .get("alias")
            .or_else(|| dev.get("device_name"))
            .or_else(|| dev.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let platform = dev
            .get("platform")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let status = dev.get("status").and_then(serde_json::Value::as_str);
        let online = status.map(|s| s == "CONNECTED").or_else(|| {
            dev.get("online")
                .or_else(|| dev.get("is_online"))
                .and_then(serde_json::Value::as_bool)
        });
        println!(
            "{}",
            serde_json::json!({
                "group": section,
                "device_id": id,
                "name": name,
                "platform": platform,
                "online": online,
                "status": status,
                "current": is_current,
            })
        );
    };
    for (section, key) in [
        ("my_binded_devices", "my_binded_devices"),
        ("others_shared_devices", "others_shared_devices"),
    ] {
        let Some(arr) = data.get(key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for dev in arr {
            let id = dev.get("device_id").and_then(serde_json::Value::as_str);
            let is_current = current.is_some() && current == id;
            if is_current {
                seen_current = true;
            }
            print_dev(section, dev, is_current);
        }
    }
    if !seen_current {
        if let Some(cur) = data.get("current_device").filter(|v| v.is_object()) {
            print_dev("current_device", cur, true);
        }
    }
    Ok(())
}

async fn run_from_rules(rules: Vec<ResolvedRule>) -> Result<(), String> {
    let creds = credentials()?;
    let grouped = mapping_config::group_by_device(rules);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let mut tasks = tokio::task::JoinSet::new();
    for (device_id, dev_rules) in grouped {
        let creds = creds.clone();
        let rx = shutdown_rx.clone();
        tasks.spawn(async move { run_device_session(creds, &device_id, &dev_rules, rx).await });
    }

    let result = wait_for_shutdown(&mut tasks).await;

    let _ = shutdown_tx.send(true);
    while tasks.join_next().await.is_some() {}
    result
}

#[cfg(unix)]
async fn wait_for_shutdown(tasks: &mut tokio::task::JoinSet<Result<(), String>>) -> Result<(), String> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| "Cannot watch termination")?;

    tokio::select! {
        res = tasks.join_next() => match res {
            Some(Ok(r)) => r,
            Some(Err(_)) => Err("Device session task panicked".into()),
            None => Ok(()),
        },
        _ = terminate.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown(tasks: &mut tokio::task::JoinSet<Result<(), String>>) -> Result<(), String> {
    tokio::select! {
        res = tasks.join_next() => match res {
            Some(Ok(r)) => r,
            Some(Err(_)) => Err("Device session task panicked".into()),
            None => Ok(()),
        },
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

async fn run_device_session(
    creds: auth::Credentials,
    device_id: &str,
    rules: &[ResolvedRule],
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let api = Api::new(auth::UUAuthClient::new(creds.clone()), creds.api_base());
    let room = api
        .join(device_id, false, true)
        .await
        .map_err(|e| format!("[{device_id}] {e}"))?;
    let shape = Shape::portmap();
    let mut session = Session::open(&room, &shape, &creds.device_id, Duration::from_secs(12))
        .await
        .map_err(|e| format!("[{device_id}] {e}"))?;

    let result = async {
        let (io, rx) = portmap::attach(&session.peer)?;
        session
            .wait_ready(Duration::from_secs(30))
            .await
            .map_err(|e| format!("[{device_id}] {e}"))?;
        let pm = PortMap::new(io, rx);
        let mut rule_ids = Vec::with_capacity(rules.len());
        for rule in rules {
            let id = pm
                .add_rule(&rule.alias, rule.local_port, &rule.target_host, rule.target_port)
                .await
                .map_err(|e| format!("[{}] {e}", rule.alias))?;
            rule_ids.push(id);
        }
        for st in pm.status() {
            if let Some(rule) = rules.iter().find(|r| r.alias == st.name) {
                eprintln!(
                    "[{}] 127.0.0.1:{} -> {}:{} (device={})",
                    st.name, st.local_port, rule.target_host, rule.target_port, rule.device_id
                );
            }
        }
        let run_res = loop {
            tokio::select! {
                r = session.step() => if let Err(e) = r { break Err(format!("[{device_id}] {e}")); },
                _ = pm.closed() => break Err(format!("[{device_id}] Forwarding transport closed")),
                _ = shutdown.changed() => break Ok(()),
            }
        };
        for id in rule_ids {
            let _ = pm.remove_rule(id).await;
        }
        run_res
    }
    .await;

    session.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_arg_variants() {
        let def = mapping_config::default_csv_path();
        assert_eq!(parse_config_arg(&[], def.clone()).unwrap(), def);
        assert_eq!(
            parse_config_arg(&["-c".into(), "/tmp/pm.json".into()], def.clone()).unwrap(),
            PathBuf::from("/tmp/pm.json")
        );
        assert_eq!(
            parse_config_arg(&["--config".into(), "/tmp/pm.json".into()], def.clone()).unwrap(),
            PathBuf::from("/tmp/pm.json")
        );
        assert_eq!(
            parse_config_arg(&["/tmp/pm.json".into()], def.clone()).unwrap(),
            PathBuf::from("/tmp/pm.json")
        );
        assert!(parse_config_arg(&["-c".into(), "".into()], def).is_err());
    }
}
