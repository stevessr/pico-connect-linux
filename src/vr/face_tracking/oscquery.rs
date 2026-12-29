use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::vr::vrcft;

#[derive(Debug, Clone, Default)]
pub struct OscQueryDiscoveryState {
    pub vrchat_osc_target: Option<SocketAddr>,
    /// The worn avatar's parameters bound to VRCFT's parameter set (`None` until OSCQuery
    /// answered for the current avatar).
    pub avatar_params: Option<Arc<vrcft::Binding>>,
}

pub type SharedOscQueryDiscovery = Arc<RwLock<OscQueryDiscoveryState>>;

/// VRChat OSCQuery `/avatar` node: its parameters and whether the avatar uses VRChat native face
/// tracking (`avatarfullfacetracking`), like VRCFT's `OscQueryAvatarInfo`.
pub fn parse_oscquery_avatar(json: &serde_json::Value) -> (Vec<vrcft::AvatarParam>, bool) {
    let contents = json.get("CONTENTS");
    let full_face_tracking = contents
        .and_then(|c| c.get("avatarfullfacetracking"))
        .and_then(|n| n.get("VALUE"))
        .and_then(|v| v.get(0))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // `/avatar` holds `parameters`; a `/avatar/parameters` reply is the parameters node itself.
    let params_node = contents.and_then(|c| c.get("parameters")).unwrap_or(json);
    let params = parse_oscquery_avatar_params(params_node)
        .into_iter()
        .map(|(address, ty)| vrcft::AvatarParam {
            address,
            ty: vrcft::ParamType::from_osc_tag(&ty),
        })
        .collect();
    (params, full_face_tracking)
}

/// Recursively collect `(FULL_PATH, TYPE)` from a VRChat OSCQuery `/avatar/parameters` JSON tree.
pub fn parse_oscquery_avatar_params(json: &serde_json::Value) -> Vec<(String, String)> {
    // Like VRCFT's `OscQueryAvatarInfo`: nodes with `CONTENTS` are folders, every other node
    // with a `TYPE` is a parameter.
    fn walk(node: &serde_json::Value, out: &mut Vec<(String, String)>) {
        if let Some(contents) = node.get("CONTENTS").and_then(|v| v.as_object()) {
            for child in contents.values() {
                walk(child, out);
            }
        } else if let (Some(path), Some(ty)) = (
            node.get("FULL_PATH").and_then(|v| v.as_str()),
            node.get("TYPE").and_then(|v| v.as_str()),
        ) && !ty.is_empty()
        {
            out.push((path.to_string(), ty.to_string()));
        }
    }
    let mut out = Vec::new();
    walk(json, &mut out);
    out
}

/// Perform a minimal HTTP/1.1 GET request against VRChat's local OSCQuery server and parse JSON body.
async fn oscquery_http_get_json(addr: SocketAddr, path: &str) -> Option<serde_json::Value> {
    let mut stream = tokio::time::timeout(Duration::from_millis(800), TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        addr
    );
    tokio::time::timeout(Duration::from_millis(800), stream.write_all(req.as_bytes()))
        .await
        .ok()?
        .ok()?;
    let mut resp = Vec::with_capacity(16 * 1024);
    let _ = tokio::time::timeout(Duration::from_millis(1200), stream.read_to_end(&mut resp)).await;
    let header_end = resp.windows(4).position(|w| w == b"\r\n\r\n")?;
    let body = &resp[header_end + 4..];
    serde_json::from_slice(body).ok()
}

/// The VRChat instance whose OSCQuery server we follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VrchatInstance {
    pub(super) http: SocketAddr,
    /// mDNS instance name (`VRChat-Client-XXXXXX`), or the OSCQuery `NAME` when found by probing.
    pub(super) name: String,
}

/// What one OSCQuery refresh saw.
pub(super) struct RefreshOutcome {
    /// `/?HOST_INFO` answered: VRChat is alive.
    pub(super) alive: bool,
}

/// Fingerprint of an avatar's parameter set, so a periodic refresh only rebinds (and logs) when
/// the avatar actually changed.
fn avatar_fingerprint(params: &[vrcft::AvatarParam], full_face_tracking: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut keys: Vec<(&str, String)> = params
        .iter()
        .map(|p| (p.address.as_str(), format!("{:?}", p.ty)))
        .collect();
    keys.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    keys.hash(&mut h);
    full_face_tracking.hash(&mut h);
    h.finish()
}

pub(super) async fn refresh_vrchat_oscquery(
    http_addr: SocketAddr,
    discovery: &SharedOscQueryDiscovery,
    gen_counter: &mut u64,
    fingerprint: &mut Option<u64>,
) -> RefreshOutcome {
    // 1. Fetch HOST_INFO for VRChat's exact OSC UDP port
    let Some(hi) = oscquery_http_get_json(http_addr, "/?HOST_INFO").await else {
        return RefreshOutcome { alive: false };
    };
    let osc_ip = hi
        .get("OSC_IP")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<IpAddr>().ok())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    if let Some(osc_port) = hi.get("OSC_PORT").and_then(|v| v.as_u64())
        && osc_port > 0
        && osc_port <= 65535
    {
        let target = SocketAddr::new(osc_ip, osc_port as u16);
        let changed = {
            let mut d = discovery.write().unwrap();
            let changed = d.vrchat_osc_target != Some(target);
            d.vrchat_osc_target = Some(target);
            changed
        };
        if changed {
            info!(vrchat_osc = %target, oscquery = %http_addr, "{}", crate::i18n::tr("discovered VRChat OSC endpoint via OSCQuery", "通过 OSCQuery 发现 VRChat OSC 端点"));
            log_osc_port_conflicts(target.port()).await;
        }
    }

    // 2. The worn avatar, read in parts like VRCFT's `OscQueryAvatarReader` (VRChat sends a
    //    wrong length for `/avatar` when the avatar name has non-ASCII characters).
    let Some(tree) = oscquery_http_get_json(http_addr, "/avatar/parameters").await else {
        debug!(oscquery = %http_addr, "{}", crate::i18n::tr("VRChat OSCQuery has no avatar parameters yet", "VRChat OSCQuery 暂无虚拟形象参数"));
        return RefreshOutcome { alive: true };
    };
    let (params, _) = parse_oscquery_avatar(&tree);
    if params.is_empty() {
        debug!(oscquery = %http_addr, "{}", crate::i18n::tr("VRChat OSCQuery avatar parameter list is empty (avatar loading?)", "VRChat OSCQuery 虚拟形象参数列表为空（可能仍在加载）"));
        return RefreshOutcome { alive: true };
    }
    let full_face_tracking = oscquery_http_get_json(http_addr, "/avatar/avatarfullfacetracking")
        .await
        .and_then(|n| n.get("VALUE")?.get(0)?.as_bool())
        .unwrap_or(false);
    let fp = avatar_fingerprint(&params, full_face_tracking);
    let bound = discovery.read().unwrap().avatar_params.is_some();
    if bound && *fingerprint == Some(fp) {
        return RefreshOutcome { alive: true };
    }
    *fingerprint = Some(fp);
    *gen_counter = gen_counter.wrapping_add(1).max(1);
    let binding = vrcft::Binding::compile(&params, full_face_tracking, *gen_counter);
    debug!(
        oscquery = %http_addr,
        avatar_params = params.len(),
        bound = binding.bound_count(),
        full_face_tracking,
        native_eye_gaze = binding.native_gaze,
        native_eye_lid = binding.native_lid,
        "{}", crate::i18n::tr("VRCFT OSCQuery synced live VRChat avatar parameters", "VRCFT OSCQuery 已同步当前 VRChat 虚拟形象参数")
    );
    debug!(params = %binding.bound_names().join(","), "{}", crate::i18n::tr("VRCFT parameters the avatar takes", "虚拟形象支持的 VRCFT 参数"));
    discovery.write().unwrap().avatar_params = Some(Arc::new(binding));
    RefreshOutcome { alive: true }
}

/// `(pid, comm)` of every process holding a socket whose inode is in `inodes`.
/// When `comm_filter` is set, `/proc/<pid>/comm` is checked before opening `fd/`.
fn socket_owners(
    inodes: &std::collections::HashSet<u64>,
    comm_filter: Option<fn(&str) -> bool>,
) -> Vec<(u32, String, u64)> {
    let mut out = Vec::new();
    if inodes.is_empty() {
        return out;
    }
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let path = p.path();
        let mut cached_comm = None;
        if let Some(keep) = comm_filter {
            let Ok(raw) = std::fs::read_to_string(path.join("comm")) else {
                continue;
            };
            let trimmed = raw.trim_end();
            if !keep(trimmed) {
                continue;
            }
            cached_comm = Some(trimmed.to_string());
        }
        let Ok(fds) = std::fs::read_dir(path.join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(link) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let Some(inode) = link
                .to_str()
                .and_then(|l| l.strip_prefix("socket:["))
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|l| l.parse::<u64>().ok())
            else {
                continue;
            };
            if inodes.contains(&inode) {
                let comm = cached_comm.get_or_insert_with(|| {
                    std::fs::read_to_string(path.join("comm"))
                        .map(|c| c.trim_end().to_string())
                        .unwrap_or_default()
                });
                out.push((pid, comm.clone(), inode));
            }
        }
    }
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0 && a.2 == b.2);
    out
}

/// `(local port, inode)` of `/proc/net/{tcp,udp}{,6}` entries, optionally only in `state`
/// (`0A` = TCP LISTEN).
fn proc_net_sockets(kind: &str, state: Option<&str>) -> Vec<(u16, u64)> {
    let mut out = Vec::new();
    for file in [format!("/proc/net/{kind}"), format!("/proc/net/{kind}6")] {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 || state.is_some_and(|st| cols[3] != st) {
                continue;
            }
            let Some(port) = cols[1]
                .rsplit_once(':')
                .and_then(|(_, p)| u16::from_str_radix(p, 16).ok())
            else {
                continue;
            };
            if let Ok(inode) = cols[9].parse::<u64>()
                && inode != 0
            {
                out.push((port, inode));
            }
        }
    }
    out
}

fn is_vrchat_process(comm: &str) -> bool {
    comm.starts_with("VRChat") || comm.starts_with("wine")
}

/// Warn when other programs hold the UDP port VRChat receives OSC on (they would steal or race
/// for the face tracking packets), or the default 9000 when VRChat had to use another port.
async fn log_osc_port_conflicts(vrchat_port: u16) {
    let owners = tokio::task::spawn_blocking(move || {
        let socks = proc_net_sockets("udp", None);
        let mut by_port = Vec::new();
        for port in [vrchat_port, 9000] {
            let inodes = socks
                .iter()
                .filter(|(p, _)| *p == port)
                .map(|(_, i)| *i)
                .collect();
            by_port.push((port, socket_owners(&inodes, None)));
        }
        by_port
    })
    .await
    .unwrap_or_default();
    for (port, procs) in owners {
        let others: Vec<String> = procs
            .iter()
            .filter(|(_, comm, _)| !is_vrchat_process(comm))
            .map(|(pid, comm, _)| format!("{comm}({pid})"))
            .collect();
        if port == vrchat_port && !others.is_empty() {
            warn!(port, holders = %others.join(","), "{}", crate::i18n::tr("OSC port conflict: other programs also bound VRChat's OSC receive port", "OSC 端口冲突：其他程序也绑定了 VRChat 的 OSC 接收端口"));
        } else if port == 9000 && vrchat_port != 9000 {
            warn!(
                vrchat_port,
                holders = %others.join(","),
                "{}", crate::i18n::tr("VRChat is not receiving OSC on 9000 (port taken?); sending to the port its OSCQuery reports", "VRChat 未在 9000 端口接收 OSC（端口可能被占用），改用 OSCQuery 报告的端口")
            );
        }
    }
}

/// Find VRChat's OSCQuery server without mDNS: probe the TCP ports the VRChat / Wine processes
/// listen on and keep the one whose `HOST_INFO` names a VRChat client. Negative-caches non-VRChat
/// ports for 60s to avoid repeatedly probing Wine's internal RPC sockets.
pub(super) async fn probe_local_vrchat_oscquery(
    neg_cache: &mut std::collections::HashMap<u16, std::time::Instant>,
) -> Option<VrchatInstance> {
    let now = std::time::Instant::now();
    neg_cache.retain(|_, until| *until > now);
    let ports = tokio::task::spawn_blocking(|| {
        let listening = proc_net_sockets("tcp", Some("0A"));
        let inodes = listening.iter().map(|(_, i)| *i).collect();
        let owners = socket_owners(&inodes, Some(is_vrchat_process));
        let mut ports: Vec<u16> = listening
            .iter()
            .filter(|(_, inode)| {
                owners
                    .iter()
                    .any(|(_, comm, i)| i == inode && is_vrchat_process(comm))
            })
            .map(|(p, _)| *p)
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports.truncate(64);
        ports
    })
    .await
    .unwrap_or_default();
    for port in ports {
        if neg_cache.contains_key(&port) {
            continue;
        }
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        if let Some(hi) = oscquery_http_get_json(addr, "/?HOST_INFO").await
            && let Some(name) = hi.get("NAME").and_then(|n| n.as_str())
            && name.starts_with("VRChat-Client")
        {
            return Some(VrchatInstance {
                http: addr,
                name: name.to_string(),
            });
        }
        neg_cache.insert(port, now + Duration::from_secs(60));
    }
    None
}

/// Switch to `inst` if it is a different VRChat instance than the one followed: the old avatar
/// binding and OSC target belong to the previous instance and are dropped.
pub(super) fn follow_vrchat(
    slot: &RwLock<Option<VrchatInstance>>,
    discovery: &SharedOscQueryDiscovery,
    inst: VrchatInstance,
    via: &str,
) {
    let mut cur = slot.write().unwrap();
    if cur.as_ref().map(|c| c.http) == Some(inst.http) {
        return;
    }
    info!(instance = %inst.name, oscquery = %inst.http, via, "{}", crate::i18n::tr("following VRChat OSCQuery instance", "正在跟踪 VRChat OSCQuery 实例"));
    *cur = Some(inst);
    let mut d = discovery.write().unwrap();
    d.vrchat_osc_target = None;
    d.avatar_params = None;
}
