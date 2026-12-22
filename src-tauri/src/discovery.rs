use crate::connection_url;
use futures_util::{stream, StreamExt};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};
use reqwest::{redirect::Policy, Client, StatusCode};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashSet,
    net::IpAddr,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::mpsc, time::timeout};
use url::Url;

#[cfg(windows)]
mod windows_vpn;

const SERVICE: &str = "_tailremote._tcp.local.";
const WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Serialize)]
pub struct Device {
    origin: String,
    name: String,
    source: &'static str,
    state: &'static str,
    latency: Option<u128>,
}

impl Device {
    fn new(url: Url, name: Option<&str>, source: &'static str) -> Self {
        let host = url.host_str().unwrap_or_default();
        let name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(host);
        Self {
            origin: url.origin().ascii_serialization(),
            name: name.chars().take(80).collect(),
            source,
            state: "offline",
            latency: None,
        }
    }
}

fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || matches!(ip.octets(), [100, 64..=127, _, _]),
        IpAddr::V6(ip) => ip.is_unique_local(),
    }
}

fn direct(ip: IpAddr, port: u16, name: Option<&str>, source: &'static str) -> Option<Device> {
    if !private(ip) || port == 0 {
        return None;
    }
    let address = std::net::SocketAddr::new(ip, port);
    Some(Device::new(
        Url::parse(&format!("http://{address}")).ok()?,
        name,
        source,
    ))
}

fn tailnet(dns: &str, name: Option<&str>) -> Option<Device> {
    let dns = dns.trim_end_matches('.').to_ascii_lowercase();
    if !dns.ends_with(".ts.net")
        || !dns
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
    {
        return None;
    }
    Some(Device::new(connection_url(&dns).ok()?, name, "Tailscale"))
}

fn advertised(info: &ResolvedService) -> Vec<Device> {
    let name = info.get_property_val_str("name");
    if let Some(link) = info.get_property_val_str("url") {
        // TXT is untrusted. Never follow arbitrary URLs, paths or tokens from a broadcast.
        return Url::parse(link)
            .ok()
            .filter(|u| u.scheme() == "https" && u.port() == Some(7443))
            .and_then(|u| tailnet(u.host_str()?, name))
            .into_iter()
            .collect();
    }
    info.get_addresses()
        .iter()
        .filter_map(|ip| direct(ip.to_ip_addr(), info.get_port(), name, "局域网"))
        .collect()
}

async fn browse(tx: &mpsc::Sender<Device>) -> Result<(), &'static str> {
    let daemon = ServiceDaemon::new().map_err(|_| "无法启动局域网发现")?;
    let events = daemon
        .browse(SERVICE)
        .map_err(|_| "无法监听 TailRemote 广播")?;
    let _ = timeout(WAIT, async {
        while let Ok(event) = events.recv_async().await {
            if let ServiceEvent::ServiceResolved(info) = event {
                for device in advertised(&info) {
                    if tx.send(device).await.is_err() {
                        return;
                    }
                }
            }
        }
    })
    .await;
    let _ = daemon.shutdown();
    Ok(())
}

fn peers(program: &str, data: &Value) -> Option<Vec<Device>> {
    match program {
        "tailscale" => Some(
            data["Peer"]
                .as_object()?
                .values()
                .filter_map(|p| {
                    if p["Online"] != true
                        || !matches!(p["OS"].as_str()?, "macOS" | "windows" | "linux")
                    {
                        return None;
                    }
                    let name = p["HostName"].as_str();
                    let dns = p["DNSName"].as_str().unwrap_or_default();
                    if let Some(device) = tailnet(dns, name) {
                        return Some(device);
                    }
                    // A self-hosted coordination server need not provide Tailscale Serve.
                    let ip = p["TailscaleIPs"][0].as_str()?.parse().ok()?;
                    direct(ip, 7444, name, "Headscale")
                })
                .collect(),
        ),
        "netbird" => Some(
            data["peers"]["details"]
                .as_array()?
                .iter()
                .filter_map(|p| {
                    if p["status"] != "Connected" {
                        return None;
                    }
                    let ip = p["netbirdIp"].as_str()?.split('/').next()?.parse().ok()?;
                    direct(ip, 7444, p["fqdn"].as_str(), "NetBird")
                })
                .collect(),
        ),
        "easytier-cli" => Some(
            data.as_array()?
                .iter()
                .flat_map(|row| {
                    row["result"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(std::slice::from_ref(row))
                })
                .filter_map(|p| {
                    if p["cost"] == "Local" {
                        return None;
                    }
                    let ip = p["ipv4"].as_str()?.parse().ok()?;
                    direct(ip, 7444, p["hostname"].as_str(), "EasyTier")
                })
                .collect(),
        ),
        _ => None,
    }
}

// Finder-launched apps usually don't inherit the user's shell PATH.
fn executable(program: &str) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let tailscale = PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
        if program == "tailscale" && tailscale.is_file() {
            return Some(tailscale);
        }
        for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let path = PathBuf::from(dir).join(program);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let filename = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("ProgramFiles") {
        let path = PathBuf::from(root).join(program).join(&filename);
        if path.is_file() {
            return Some(path);
        }
    }
    // Do not let the process loader pick a program in the current directory.
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&filename))
        .find(|path| path.is_file())
}

async fn vpn(tx: &mpsc::Sender<Device>, program: &str, args: &[&str]) -> Result<(), String> {
    let Some(path) = executable(program) else {
        return Ok(());
    };
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let output = timeout(WAIT, cmd.kill_on_drop(true).args(args).output())
        .await
        .map_err(|_| format!("{program} 响应超时"))?;
    let output = match output {
        Ok(out) if out.status.success() => out,
        _ => return Err(format!("无法读取 {program} 节点")),
    };
    let devices = serde_json::from_slice(&output.stdout)
        .ok()
        .and_then(|data| peers(program, &data))
        .ok_or_else(|| format!("无法识别 {program} 的节点列表"))?;
    for device in devices {
        if tx.send(device).await.is_err() {
            break;
        }
    }
    Ok(())
}

async fn check(client: &Client, mut device: Device) -> Option<Device> {
    let start = Instant::now();
    let response = client
        .get(format!("{}/api/device", device.origin))
        .send()
        .await;
    if let Ok(mut response) = response {
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if bytes.len() + chunk.len() <= 16 * 1024 => {
                    bytes.extend_from_slice(&chunk)
                }
                Ok(None) => break,
                _ => {
                    bytes.clear();
                    break;
                }
            }
        }
        let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        device.state = match response.status() {
            StatusCode::OK if body["service"] == "tailremote" => {
                if let Some(name) = body["name"].as_str().filter(|n| !n.trim().is_empty()) {
                    device.name = name.chars().take(80).collect();
                }
                "online"
            }
            StatusCode::UNAUTHORIZED if body["authRequired"] == true => "auth",
            _ => "unknown",
        };
        device.latency = Some(start.elapsed().as_millis());
    }
    (device.source == "已保存" || matches!(device.state, "online" | "auth")).then_some(device)
}

fn probe_client() -> reqwest::Result<Client> {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(WAIT)
        .build()
}

#[cfg(windows)]
pub fn vpn_http_endpoint(url: &Url) -> Option<std::net::SocketAddr> {
    if url.scheme() != "http" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let ip = match url.host()? {
        url::Host::Ipv4(ip) => IpAddr::V4(ip),
        url::Host::Ipv6(ip) => IpAddr::V6(ip),
        url::Host::Domain(_) => return None,
    };
    (private(ip) && windows_vpn::vpn_route(ip))
        .then_some(std::net::SocketAddr::new(ip, url.port_or_known_default()?))
}

#[cfg(windows)]
pub async fn verified_vpn_endpoint(url: &Url) -> Option<std::net::SocketAddr> {
    // Never infer trust from the launcher label or send a share link to the probe.
    let endpoint = vpn_http_endpoint(url)?;
    let candidate = direct(endpoint.ip(), endpoint.port(), None, "VPN")?;
    check(&probe_client().ok()?, candidate).await?;
    Some(endpoint)
}

/// Stream verified devices to the launcher as each source responds. No subnet sweep.
pub async fn discover(
    saved: Vec<String>,
    include_vpn: bool,
    emit: impl Fn(Device),
) -> Result<Vec<String>, String> {
    let client = probe_client().map_err(|_| "无法初始化连接检测")?;
    let (tx, mut rx) = mpsc::channel(32);
    let sources = async move {
        for address in saved {
            if let Ok(url) = connection_url(&address) {
                let _ = tx.send(Device::new(url, None, "已保存")).await;
            }
        }
        let mut warnings = Vec::new();
        let networks = async {
            if include_vpn {
                #[cfg(windows)]
                match windows_vpn::devices() {
                    Ok(devices) => {
                        for device in devices {
                            if tx.send(device).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => warnings.push(format!("无法读取 Windows VPN 网络：{err}")),
                }
                let (ts, et, nb) = tokio::join!(
                    vpn(&tx, "tailscale", &["status", "--json"]),
                    vpn(&tx, "easytier-cli", &["-o", "json", "peer"]),
                    vpn(&tx, "netbird", &["status", "--json"]),
                );
                warnings.extend([ts, et, nb].into_iter().filter_map(Result::err));
            }
        };
        let (lan, _) = tokio::join!(browse(&tx), networks);
        if let Err(message) = lan {
            warnings.push(message.into());
        }
        warnings
    };
    let verify = async {
        let mut seen = HashSet::new();
        let mut devices = stream::poll_fn(|cx| rx.poll_recv(cx))
            .filter(|d| std::future::ready(seen.insert(d.origin.clone())))
            .map(|d| check(&client, d))
            .buffer_unordered(6);
        while let Some(result) = devices.next().await {
            if let Some(device) = result {
                emit(device);
            }
        }
    };
    let (warnings, ()) = tokio::join!(sources, verify);
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn absent_optional_cli_is_silent() {
        let (tx, mut rx) = mpsc::channel(1);
        vpn(&tx, "tailremote-nonexistent-cli-fixture", &[])
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn mdns_uses_resolved_addresses_or_the_tailnet_origin() {
        fn resolve(txt: &[(&str, &str)]) -> Vec<Device> {
            let info =
                mdns_sd::ServiceInfo::new(SERVICE, "Mac", "mini.local.", "192.168.1.22", 8090, txt)
                    .unwrap();
            advertised(&info.as_resolved_service())
        }
        let lan = resolve(&[("name", "Studio"), ("host", "169.254.169.254")]);
        assert_eq!(lan[0].name, "Studio");
        assert_eq!(lan[0].origin, "http://192.168.1.22:8090");
        let ts = resolve(&[("url", "https://mini.lab.ts.net:7443/?token=private")]);
        assert_eq!(ts[0].origin, "https://mini.lab.ts.net:7443");
        assert!(resolve(&[("url", "https://external.example:7443")]).is_empty());
    }

    #[test]
    fn tailscale_uses_cert_name_and_excludes_offline_and_mobile() {
        let data = json!({"Peer": {
            "1": {"DNSName": "mini.tail.ts.net.", "Online": true, "OS": "macOS"},
            "2": {"DNSName": "phone.tail.ts.net.", "Online": true, "OS": "iOS"},
            "3": {"DNSName": "old.tail.ts.net.", "Online": false, "OS": "windows"},
            "4": {"DNSName": "host.mesh", "Online": true, "OS": "linux", "TailscaleIPs": ["100.72.0.4"]}
        }});
        let mut found: Vec<_> = peers("tailscale", &data)
            .unwrap()
            .into_iter()
            .map(|d| d.origin)
            .collect();
        found.sort();
        assert_eq!(
            found,
            ["http://100.72.0.4:7444", "https://mini.tail.ts.net:7443"]
        );
        assert!(tailnet("user@mac.ts.net", None).is_none());
    }

    #[test]
    fn only_private_peer_addresses_and_not_self() {
        let nb = json!({"peers":{"details":[
            {"status":"Connected","netbirdIp":"100.99.2.1/16"},
            {"status":"Connected","netbirdIp":"8.8.8.8"},
            {"status":"Disconnected","netbirdIp":"100.99.2.2"}
        ]}});
        let et = json!([{"result":[{"cost":"Local","ipv4":"10.1.2.3"}, {"cost":"p2p","ipv4":"10.1.2.4"}]}]);
        let nb = peers("netbird", &nb).unwrap();
        assert_eq!(nb.len(), 1);
        assert_eq!(nb[0].origin, "http://100.99.2.1:7444");
        let et = peers("easytier-cli", &et).unwrap();
        assert_eq!(et.len(), 1);
        assert_eq!(et[0].origin, "http://10.1.2.4:7444");
        for ip in ["100.128.0.1", "127.0.0.1", "169.254.169.254", "::1"] {
            assert!(direct(ip.parse().unwrap(), 7444, None, "局域网").is_none());
        }
    }

    #[tokio::test]
    async fn identify_service_not_just_open_port() {
        use std::io::{Read, Write};
        let client = probe_client().unwrap();
        for (status, body, expected) in [
            (
                "200 OK",
                r#"{"service":"tailremote","name":"Mac"}"#,
                Some("online"),
            ),
            ("401 Unauthorized", r#"{"authRequired":true}"#, Some("auth")),
            ("401 Unauthorized", "{}", None),
            ("200 OK", "<html></html>", None),
        ] {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url =
                Url::parse(&format!("http://{}/t/secret", server.local_addr().unwrap())).unwrap();
            let task = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                let mut request = [0; 4096];
                let len = stream.read(&mut request).unwrap();
                assert!(request[..len].starts_with(b"GET /api/device HTTP/"));
                assert!(!String::from_utf8_lossy(&request[..len]).contains("secret"));
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });
            let result = check(&client, Device::new(url, None, "局域网")).await;
            task.join().unwrap();
            assert_eq!(result.map(|d| d.state), expected);
        }
    }
}
