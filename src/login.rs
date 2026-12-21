//! Terminal QR login: binds this machine to a UU account and saves credentials
//! to ~/.config/uuremote/config.json (or $UU_CONFIG), mode 0600.

use crate::auth::{Credentials, QrRequestErrorKind, UUAuthClient};
use serde_json::{json, Value};
use std::time::Duration;

fn read(path: &str) -> String {
    std::fs::read_to_string(path).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn random_uuid() -> String {
    let mut b = [0u8; 16];
    let b_rand: [u8; 16] = rand::random();
    b.copy_from_slice(&b_rand);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn machine_guid() -> String {
    let id = read("/etc/machine-id");
    if id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) {
        format!("{}-{}-{}-{}-{}", &id[..8], &id[8..12], &id[12..16], &id[16..20], &id[20..])
    } else {
        random_uuid()
    }
}

fn os_name() -> String {
    #[cfg(windows)]
    {
        "Windows".into()
    }
    #[cfg(not(windows))]
    {
        read("/etc/os-release")
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_string())
            .unwrap_or_else(|| std::env::consts::OS.into())
    }
}

fn cpu_name() -> String {
    read("/proc/cpuinfo")
        .lines()
        .find_map(|l| l.strip_prefix("model name").and_then(|r| r.split_once(':')).map(|(_, v)| v.trim().to_string()))
        .unwrap_or_else(|| std::env::consts::ARCH.into())
}

fn base_board() -> String {
    let v = [read("/sys/class/dmi/id/board_vendor"), read("/sys/class/dmi/id/board_name")].join(" ");
    if v.trim().is_empty() { "Unknown".into() } else { v.trim().to_string() }
}

fn video() -> Vec<String> {
    let mut list = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/sys/class/drm") {
        for e in dir.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("card") && !n.contains('-') {
                let dev = e.path().join("device");
                list.push(format!(
                    "PCI {}:{}",
                    read(&dev.join("vendor").to_string_lossy()).trim_start_matches("0x"),
                    read(&dev.join("device").to_string_lossy()).trim_start_matches("0x")
                ));
            }
        }
    }
    if list.is_empty() {
        list.push("Unknown".into());
    }
    list
}

fn mac() -> String {
    let mut names: Vec<String> = std::fs::read_dir("/sys/class/net")
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().join("device").exists())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
        .iter()
        .map(|n| read(&format!("/sys/class/net/{n}/address")))
        .find(|m| !m.is_empty() && m != "00:00:00:00:00:00")
        .map(|m| m.to_uppercase().replace(':', "-"))
        .unwrap_or_default()
}

fn memory_mb() -> u64 {
    read("/proc/meminfo")
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

fn hostname() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Windows".into())
    }
    #[cfg(not(windows))]
    {
        let h = read("/proc/sys/kernel/hostname");
        if h.is_empty() { "Linux".into() } else { h }
    }
}

fn csrf_from_token(token: &str) -> Option<String> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.get("csrf")?.as_str().map(str::to_owned)
}

fn data<'a>(path: &str, status: u16, body: &'a Value) -> Result<&'a Value, String> {
    let code = body.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    if status == 200 && code == 0 {
        return Ok(body.get("data").unwrap_or(&Value::Null));
    }
    Err(format!(
        "{path}: http {status} code {code} {}",
        body.get("msg").and_then(|m| m.as_str()).unwrap_or("")
    ))
}

#[cfg(windows)]
fn init_windows_console() -> bool {
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    const CP_UTF8: u32 = 65001;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleOutputCP(w_code_page_id: u32) -> i32;
        fn SetConsoleCP(w_code_page_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetConsoleMode(h_console_handle: isize, lp_mode: *mut u32) -> i32;
        fn SetConsoleMode(h_console_handle: isize, dw_mode: u32) -> i32;
    }

    unsafe {
        let _ = SetConsoleOutputCP(CP_UTF8);
        let _ = SetConsoleCP(CP_UTF8);
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle == 0 || handle == -1 {
            return false;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        if (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 {
            return true;
        }
        SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

/// Renders the QR code using pure ASCII spaces with ANSI black/white background colors.
/// Avoids Unicode half-block characters (`▀▄█`) which suffer from East Asian Ambiguous Width
/// misalignment and GBK mojibake in Windows cmd / PowerShell.
fn render_qr_ansi(code: &qrcode::QrCode) -> String {
    const QUIET: usize = 2;
    let w = code.width();
    let total = w + QUIET * 2;
    let mut out = String::with_capacity(total * (total * 8 + 8));
    for y in 0..total {
        let mut prev_dark: Option<bool> = None;
        for x in 0..total {
            let dark = x >= QUIET
                && y >= QUIET
                && x < QUIET + w
                && y < QUIET + w
                && code[(x - QUIET, y - QUIET)] == qrcode::Color::Dark;
            if prev_dark != Some(dark) {
                out.push_str(if dark { "\x1b[40m" } else { "\x1b[107m" });
                prev_dark = Some(dark);
            }
            out.push_str("  ");
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

fn render_qr_ascii(code: &qrcode::QrCode) -> String {
    const QUIET: usize = 2;
    let w = code.width();
    let total = w + QUIET * 2;
    let mut out = String::with_capacity(total * (total * 2 + 1));
    for y in 0..total {
        for x in 0..total {
            let dark = x >= QUIET
                && y >= QUIET
                && x < QUIET + w
                && y < QUIET + w
                && code[(x - QUIET, y - QUIET)] == qrcode::Color::Dark;
            out.push_str(if dark { "##" } else { "  " });
        }
        out.push('\n');
    }
    out
}

fn render_qr_unicode(code: &qrcode::QrCode) -> String {
    code.render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .dark_color(qrcode::render::unicode::Dense1x2::Light)
        .light_color(qrcode::render::unicode::Dense1x2::Dark)
        .build()
}

fn render_qr(content: &str) -> Result<String, String> {
    let code = qrcode::QrCode::new(content.as_bytes()).map_err(|e| format!("QR encode failed: {e}"))?;
    let style = std::env::var("UU_QR_STYLE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase());
    match style.as_deref() {
        Some("unicode") => return Ok(render_qr_unicode(&code)),
        Some("ansi") => return Ok(render_qr_ansi(&code)),
        Some("ascii") => return Ok(render_qr_ascii(&code)),
        _ => {}
    }
    #[cfg(windows)]
    {
        if init_windows_console() {
            Ok(render_qr_ansi(&code))
        } else {
            Ok(render_qr_ascii(&code))
        }
    }
    #[cfg(not(windows))]
    {
        Ok(render_qr_unicode(&code))
    }
}

const QR_EXPIRED: i64 = 1190;

fn qr_data<'a>(stage: &str, status: u16, body: &'a Value) -> Result<&'a Value, String> {
    let code = body.get("code").and_then(Value::as_i64);
    if status == 200 && code == Some(0) {
        return Ok(body.get("data").unwrap_or(&Value::Null));
    }
    Err(format!("{stage}: http_status={status} api_code={code:?}"))
}

#[derive(Debug, PartialEq, Eq)]
enum QrPollAction {
    Wait(i64),
    Scanned,
    Confirmed,
    Refresh(Duration),
    Failed(&'static str),
}

fn qr_poll_action(last_status: i64, http_status: u16, body: &Value) -> QrPollAction {
    if body.get("code").and_then(Value::as_i64) == Some(QR_EXPIRED) {
        return QrPollAction::Failed(crate::i18n::s("二维码已失效", "QR code expired"));
    }
    let Ok(data) = qr_data("qrcode status", http_status, body) else {
        return QrPollAction::Failed(crate::i18n::s("二维码状态查询失败", "QR status check failed"));
    };
    match data.get("status").and_then(Value::as_i64) {
        Some(1) => QrPollAction::Wait(1),
        Some(2) if last_status != 2 => QrPollAction::Scanned,
        Some(2) => QrPollAction::Wait(2),
        Some(0) => QrPollAction::Refresh(Duration::from_millis(350)),
        Some(3) => QrPollAction::Refresh(Duration::ZERO),
        Some(4) => QrPollAction::Confirmed,
        _ => QrPollAction::Failed(crate::i18n::s("二维码状态响应异常", "Unexpected QR status response")),
    }
}

fn write_config(cfg: &Value) -> Result<std::path::PathBuf, String> {
    use std::io::Write;
    let path = crate::config::path();
    let dir = path.parent().ok_or("config path has no parent")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    {
        let mut f = opts.open(&tmp).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        f.write_all(serde_json::to_string_pretty(cfg).unwrap_or_default().as_bytes())
            .map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("replace {}: {e}", path.display()))?;
    Ok(path)
}

fn prepare_identity() -> Result<(Value, Credentials), String> {
    let mut cfg = crate::config::read_fresh()?.unwrap_or_else(|| json!({}));
    let get = |cfg: &Value, k: &str| {
        std::env::var(format!("UU_{}", k.to_uppercase()))
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| cfg.get(k).and_then(|v| v.as_str()).map(str::to_owned))
            .unwrap_or_default()
    };
    let sign_key = Some(get(&cfg, "sign_key"))
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| crate::auth::DEFAULT_SIGN_KEY.into());
    for (key, make) in [
        ("client_id", random_uuid as fn() -> String),
        ("system_id", || random_uuid().to_uppercase()),
        ("machine_guid", machine_guid),
    ] {
        if get(&cfg, key).is_empty() {
            cfg[key] = json!(make());
        }
    }
    let creds = Credentials {
        client_id: get(&cfg, "client_id"),
        system_id: get(&cfg, "system_id"),
        device_id: get(&cfg, "device_id"),
        sign_key,
        base_url: crate::config::custom_base_url_in(Some(&cfg))?,
        ..Default::default()
    };
    write_config(&cfg)?;
    Ok((cfg, creds))
}

async fn prepare_device() -> Result<(Value, Credentials), String> {
    let (mut cfg, mut creds) = prepare_identity()?;
    let get = |cfg: &Value, k: &str| {
        std::env::var(format!("UU_{}", k.to_uppercase()))
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| cfg.get(k).and_then(|v| v.as_str()).map(str::to_owned))
            .unwrap_or_default()
    };
    if get(&cfg, "device_id").is_empty() {
        let body = json!({
            "name": hostname(),
            "client_id": creds.client_id,
            "system_id": creds.system_id,
            "machine_guid": get(&cfg, "machine_guid"),
            "os": os_name(),
            "base_board": base_board(),
            "cpu": cpu_name(),
            "video": video(),
            "mac": mac(),
            "memory": memory_mb(),
            "screen": "1920x1080",
        });
        let (status, resp) = UUAuthClient::new(creds.clone())
            .post_json("/api/v1/device/windows/init", &body)
            .await?;
        let d = data("device init", status, &resp)?;
        let id = d
            .get("device_id")
            .and_then(|v| v.as_str())
            .ok_or("device init returned no device_id")?;
        cfg["device_id"] = json!(id);
        write_config(&cfg)?;
    }
    creds.device_id = get(&cfg, "device_id");
    Ok((cfg, creds))
}

fn qr_ticket(gen: &Value) -> Option<&str> {
    gen.get("status_query_ticket")
        .or_else(|| gen.get("token"))
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty())
}

async fn wait_for_refresh(reason: &str) {
    use std::io::IsTerminal;
    let terminal = std::io::stdin().is_terminal();
    if terminal {
        println!("{reason}. Press Enter to show a new QR code (按回车刷新二维码)");
        let _ = tokio::task::spawn_blocking(|| {
            let mut s = String::new();
            let _ = std::io::stdin().read_line(&mut s);
        })
        .await;
    } else {
        println!("{reason}; a new QR code follows in 60 s");
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

pub async fn run(reset: bool) -> Result<(), String> {
    #[cfg(windows)]
    let _ = init_windows_console();
    crate::config::custom_base_url().map_err(|e| e.to_string())?;
    if reset {
        let path = crate::config::path();
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
            println!("Cleared previous device identity at {}", path.display());
        }
    }
    let (mut cfg, creds) = prepare_device().await?;
    let client = UUAuthClient::new(creds.clone());
    let timeout = Duration::from_secs(60);
    loop {
        let (status, resp) = match client.post_with_timeout("/api/v1/qrcode/gen/login", None, timeout).await {
            Ok(r) => r,
            Err(e) if e.response_received() => {
                eprintln!("QR generation response failed: {e}");
                wait_for_refresh(crate::i18n::s("二维码加载失败", "QR code failed to load")).await;
                continue;
            }
            Err(e) => return Err(format!("QR generation failed: {e}")),
        };
        let d = match qr_data("qrcode gen", status, &resp) {
            Ok(d) => d.clone(),
            Err(e) => {
                println!("QR code could not be loaded ({e})");
                wait_for_refresh(crate::i18n::s("二维码加载失败", "QR code failed to load")).await;
                continue;
            }
        };
        let url = d
            .get("qrcode_jump_url")
            .and_then(|v| v.as_str())
            .ok_or("qrcode gen returned no qrcode_jump_url")?
            .to_string();
        let ticket = qr_ticket(&d).ok_or("qrcode gen returned no status ticket")?.to_string();
        #[cfg(windows)]
        println!(
            "\nScan with the UU Remote mobile app (网易UU远程 App 扫码登录；如画面不全请最大化窗口或 Ctrl+滚轮缩小字体):\n{}",
            render_qr(&url)?
        );
        #[cfg(not(windows))]
        println!(
            "\nScan with the UU Remote mobile app (网易UU远程 App 扫码登录):\n{}",
            render_qr(&url)?
        );
        let mut login_status = 1i64;
        let failure = loop {
            let query = json!({"token": ticket, "qrcode_jump_url": url, "login_status": login_status});
            let (status, resp) = match client
                .post_with_timeout("/api/v1/qrcode/login/status", Some(&query), timeout)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("QR status query failed: {e}; last_status={login_status}");
                    break match e.kind {
                        QrRequestErrorKind::Timeout => crate::i18n::s(
                            "二维码状态查询超时（不代表二维码已失效）",
                            "QR status check timed out (the QR code may still be valid)",
                        ),
                        _ => crate::i18n::s(
                            "二维码状态查询失败（不代表二维码已失效）",
                            "QR status check failed (the QR code may still be valid)",
                        ),
                    };
                }
            };
            match qr_poll_action(login_status, status, &resp) {
                QrPollAction::Wait(st) => login_status = st,
                QrPollAction::Scanned => {
                    login_status = 2;
                    println!("已扫码，请在手机上确认 (scanned, confirm on the phone)");
                }
                QrPollAction::Refresh(delay) => {
                    if delay.is_zero() {
                        println!("QR code expired; generating a new one");
                    } else {
                        tokio::time::sleep(delay).await;
                    }
                    break "";
                }
                QrPollAction::Confirmed => {
                    println!("已确认，正在完成登录 (confirmed, completing login)");
                    let body = json!({"token": ticket, "qrcode_jump_url": url});
                    let (status, resp) = match client
                        .post_with_timeout("/api/v1/login/by_qrcode", Some(&body), timeout)
                        .await
                    {
                        Ok(r) => r,
                        Err(e) if e.response_received() => {
                            eprintln!("QR login exchange response failed: {e}");
                            break crate::i18n::s("登录失败", "Sign-in failed");
                        }
                        Err(e) => return Err(format!("QR login exchange failed: {e}")),
                    };
                    let d = match qr_data("qrcode login", status, &resp) {
                        Ok(d) => d,
                        Err(e) => {
                            println!("QR login not granted ({e})");
                            break crate::i18n::s("登录失败", "Sign-in failed");
                        }
                    };
                    let token = d.get("token").and_then(|v| v.as_str()).ok_or("login returned no token")?;
                    let user = d.get("user_id").and_then(|v| v.as_str()).ok_or("login returned no user_id")?;
                    cfg["token"] = json!(token);
                    cfg["user_id"] = json!(user);
                    cfg["csrf"] = json!(csrf_from_token(token).ok_or("token carries no csrf claim")?);
                    let nickname = d.get("nickname").and_then(|v| v.as_str()).unwrap_or("");
                    if !nickname.is_empty() {
                        cfg["account_name"] = json!(nickname);
                    }
                    cfg["base_url"] = json!(creds.base_url);
                    if let Ok(Some(Value::Object(fresh))) = crate::config::read_fresh() {
                        for (k, v) in fresh {
                            if cfg.get(&k).is_none() {
                                cfg[k] = v;
                            }
                        }
                    }
                    let path = write_config(&cfg)?;
                    println!("Logged in as {} ({}); saved to {}", nickname, user, path.display());
                    return Ok(());
                }
                QrPollAction::Failed(reason) => {
                    eprintln!(
                        "QR status query stopped: http_status={status} api_code={:?} status={:?} last_status={login_status}",
                        resp.get("code").and_then(Value::as_i64),
                        resp.get("data").and_then(|d| d.get("status")).and_then(Value::as_i64)
                    );
                    break reason;
                }
            }
        };
        if !failure.is_empty() {
            wait_for_refresh(failure).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_qr_uses_only_ascii_and_uniform_row_widths() {
        let code = qrcode::QrCode::new(b"https://example.invalid/qr").unwrap();
        let ansi = render_qr_ansi(&code);
        assert!(ansi.is_ascii(), "ANSI QR must not contain wide Unicode block chars");
        assert!(ansi.contains("\x1b[40m") && ansi.contains("\x1b[107m"));
        let lines: Vec<&str> = ansi.lines().collect();
        assert_eq!(lines.len(), code.width() + 4);
        assert!(lines.iter().all(|l| l.ends_with("\x1b[0m")));

        let ascii = render_qr_ascii(&code);
        assert!(ascii.is_ascii());
        let expected_cols = (code.width() + 4) * 2;
        assert!(ascii.lines().all(|l| l.len() == expected_cols));
    }
}
