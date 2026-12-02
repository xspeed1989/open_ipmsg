//! 网络层：UDP(2425) 用户发现与消息收发，TCP(2425) 文件传输服务与下载。
//!
//! 所有出站报文都从同一个绑定在协议端口上的主 socket 发出，
//! 保证对端看到的 (ip, port) 身份稳定。

use crate::crypto;
use crate::dirwire::{self, attr as dirattr};
use crate::ipdict::{self as ipd};
use crate::protocol::{self as proto, cmd, fileattr, opt};
use crate::state::{
    now_secs, AppState, Config, DirMember, InRecordOutcome, OfferedFile, PeerInfo, PendingOut,
    RetryOut, VerifiedPeerKeyDecision,
};
use crate::wire;
use serde_json::{json, Value};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

/// 共享网络上下文
pub struct NetCtx {
    pub st: Arc<AppState>,
    pub sock: Arc<UdpSocket>,
    /// IPv6 组播套接字（ff15::979 / ff02::1 成员发现；本机无 IPv6 时为 None）
    pub v6_sock: tokio::sync::Mutex<Option<Arc<UdpSocket>>>,
    pub port: u16,
}

/// IPv6 站点组播地址（官方 §3-1：ff15::979）
const IPV6_MCAST_SITE: Ipv6Addr = Ipv6Addr::new(0xff15, 0, 0, 0, 0, 0, 0, 0x0979);
/// IPv6 链路组播地址（官方 §3-1：ff02::1，localhost）
const IPV6_MCAST_LINK: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);

/// 枚举本机 IPv6 接口（scope_id ≥ 1 才可用）：返回 (scope_id, 全局地址集合)。
/// 用于组播加入与按接口发送（链路组播需要接口作用域）。
#[cfg(unix)]
fn v6_ifaces() -> Vec<(u32, Ipv6Addr)> {
    let mut out = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ia = &*cur;
            if !ia.ifa_addr.is_null() && (*ia.ifa_addr).sa_family as i32 == libc::AF_INET6 {
                let sin6 = &*(ia.ifa_addr as *const libc::sockaddr_in6);
                let addr = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                if sin6.sin6_scope_id != 0
                    && !addr.is_unspecified()
                    && !addr.is_loopback()
                    && !out
                        .iter()
                        .any(|(s, a)| *s == sin6.sin6_scope_id && a == &addr)
                {
                    out.push((sin6.sin6_scope_id, addr));
                }
            }
            cur = ia.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

/// Windows 没有 `getifaddrs`；通过 IP Helper API 读取 IPv6 地址及接口索引。
#[cfg(windows)]
fn v6_ifaces() -> Vec<(u32, Ipv6Addr)> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET6, SOCKADDR_IN6};

    // GetAdaptersAddresses 文档建议先给 15 KiB，若不足则按返回尺寸重试。
    let mut buffer_size = 15_000_u32;
    loop {
        // 用 usize 作为存储单元，保证转换后的结构体指针满足对齐要求。
        let words = (buffer_size as usize).div_ceil(size_of::<usize>());
        let mut buffer = vec![0_usize; words];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let result = unsafe {
            GetAdaptersAddresses(
                AF_INET6 as u32,
                0,
                std::ptr::null(),
                first,
                &mut buffer_size,
            )
        };
        if result == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if result != ERROR_SUCCESS {
            return Vec::new();
        }

        let mut out = Vec::new();
        let mut adapter = first;
        unsafe {
            while !adapter.is_null() {
                let scope = (*adapter).Ipv6IfIndex;
                let mut unicast = (*adapter).FirstUnicastAddress;
                while scope != 0 && !unicast.is_null() {
                    let sockaddr = (*unicast).Address.lpSockaddr;
                    if !sockaddr.is_null() && (*sockaddr).sa_family == AF_INET6 {
                        let sin6 = &*sockaddr.cast::<SOCKADDR_IN6>();
                        let addr = Ipv6Addr::from(sin6.sin6_addr.u.Byte);
                        if !addr.is_unspecified()
                            && !addr.is_loopback()
                            && !out.iter().any(|(s, a)| *s == scope && a == &addr)
                        {
                            out.push((scope, addr));
                        }
                    }
                    unicast = (*unicast).Next;
                }
                adapter = (*adapter).Next;
            }
        }
        return out;
    }
}

/// 创建 IPv6 组播套接字：绑定 [::]:端口，逐接口加入 ff15::979 与 ff02::1。
/// 失败（本机无 IPv6/被禁用）返回 None，调用方记 diag 后静默降级。
/// `hermetic`（测试模式的 quiet/loopback 启动）：只加入回环接口的组，
/// 避免真实局域网的 ff02::1 全节点组播（其它机器上的 IPMsg 实例）污染自检。
fn create_v6_multicast_sock(port: u16, hermetic: bool) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_only_v6(true)?;
    sock.set_reuse_address(true)?;
    // 组播回环：同一主机多实例互见（自检双实例依赖）
    sock.set_multicast_loop_v6(true)?;
    sock.bind(&SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0).into())?;
    if !hermetic {
        // 生产模式：逐接口加入站点/链路组播组
        for (scope, _addr) in v6_ifaces() {
            let _ = sock.join_multicast_v6(&IPV6_MCAST_SITE, scope);
            let _ = sock.join_multicast_v6(&IPV6_MCAST_LINK, scope);
        }
    }
    // 测试模式（hermetic）：不加入任何组 —— 自检全程单播互达，
    // 避免真实局域网的 ff02::1 全节点组播（其它 IPMsg 实例）污染断言
    let std_sock: std::net::UdpSocket = sock.into();
    std_sock.set_nonblocking(true)?;
    UdpSocket::from_std(std_sock)
}

static DL_SEQ: AtomicU32 = AtomicU32::new(1);

/// 全局递增的公告文件 ID（模拟真实客户端的全局大数风格，
/// 避免每条消息从 1 重计被对端按 ID 追踪时忽略）
static FILE_ID_SEQ: AtomicU32 = AtomicU32::new(0x1000_0000);

fn my_host() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            hostname::get()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "localhost".into())
        })
        .clone()
}

fn my_user(cfg: &Config) -> String {
    if cfg.nickname.is_empty() {
        my_host()
    } else {
        cfg.nickname.clone()
    }
}

/// 本机所有地址（IPv4 + IPv6 + 回环，用于过滤自身广播/组播回声）
fn local_ip_set() -> &'static std::collections::HashSet<IpAddr> {
    static SET: std::sync::OnceLock<std::collections::HashSet<IpAddr>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        let mut set: std::collections::HashSet<IpAddr> = local_ip_address::list_afinet_netifas()
            .map(|v| v.into_iter().map(|(_, ip)| ip).collect())
            .unwrap_or_default();
        set.insert(IpAddr::V4(Ipv4Addr::LOCALHOST));
        set.insert(IpAddr::V6(Ipv6Addr::LOCALHOST));
        set
    })
}

/* ================= 能力广告与上线通告 ================= */

/// 上线类报文的能力位。
/// 广播/单播通告、ANSENTRY 应答、预握手 GETPUBKEY 扩展部共用这一口径（spec §5/§7）。
///
/// - FILEATTACHOPT / CLIPBOARDOPT：与加密无关，只要 TCP 服务可用就声明
///   （与官方 HostStatus() 一致）。官方 senddlg.cpp SendMsgSetUsers 只有在对端
///   声明 CLIPBOARDOPT 时才把「粘贴图片」作为附件发出；不声明则撤销
///   FILEATTACHOPT，图片丢失只剩空格占位——粘图互发必须声明。
/// - ENCRYPTOPT / CAPFILEENCOPT / ENCEXTMSGOPT：受加密总开关控制（开 → 声明）。
fn entry_caps(cfg: &Config) -> u32 {
    let mut caps = opt::FILEATTACHOPT | opt::CLIPBOARDOPT;
    if cfg.encrypt {
        // ENCEXTMSGOPT：官方 Entry 恒带（0x0fe40003 实测），声明支持加密扩展消息
        caps |= opt::ENCRYPTOPT | opt::CAPFILEENCOPT | opt::ENCEXTMSGOPT;
    }
    if cfg.ipdict_enabled {
        // v5 并存格式能力位（官方 HostStatus 同款）
        caps |= opt::CAPIPDICTOPT;
    }
    if cfg.dir_mode == "master" {
        // 成员主角色：官方 HostStatus 在 DIRMODE_MASTER 时带 DIR_MASTER|DIALUPOPT
        caps |= opt::DIR_MASTER | opt::DIALUPOPT;
    }
    caps
}

/// 我方线上版本串（官方 `VS:` 行/`CVER` 键的 hex 元组布局）
pub fn my_ver_hex_info() -> String {
    proto::ver_hex_info()
}

/* ================= 广播目标计算 ================= */

/// 全局广播 + 各网卡的定向广播(/24 推断)；Linux 上补充精确广播地址
pub fn broadcast_targets() -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = vec![Ipv4Addr::BROADCAST.into()];
    let push = |ip: IpAddr, out: &mut Vec<IpAddr>| {
        if !out.contains(&ip) {
            out.push(ip);
        }
    };
    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        for (_, ip) in ifaces {
            if let IpAddr::V4(v4) = ip {
                if v4.is_loopback() || v4.is_unspecified() {
                    continue;
                }
                let o = v4.octets();
                push(IpAddr::V4(Ipv4Addr::new(o[0], o[1], o[2], 255)), &mut out);
            }
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(b) = local_ip_address::linux::local_broadcast_ip() {
        if let IpAddr::V4(b4) = b {
            push(IpAddr::V4(b4), &mut out);
        }
    }
    out
}

/* ================= 启动 ================= */

pub async fn start_network(st: Arc<AppState>, port: u16) -> io::Result<Arc<NetCtx>> {
    start_network_impl(st, None, port, true).await
}

/// 测试用：与 `start_network` 相同，但跳过启动时对 2425 端口的上线广播。
///
/// 无人值守自检在同一台机器上并跑多个实例；若各实例启动即广播，本机/局域网
/// 真实运行的 open-ipmsg（2425 端口）会应答这些广播，用相同的会话键（对端 IP）
/// 抢先注册、甚至先于被测对端完成公钥握手 —— 公钥缓存一旦被真实客户端占据，
/// 握手守护（有缓存不握手）就会跳过与被测对端的握手，造成环境性抖动。
pub(crate) async fn start_network_quiet(st: Arc<AppState>, port: u16) -> io::Result<Arc<NetCtx>> {
    start_network_impl(st, None, port, false).await
}

/// 测试用：绑定到指定 IP 的静默启动（多实例自检的隔离手段）。
///
/// 自检的 A/B/C 三个实例若都绑 0.0.0.0，会话键全是 127.0.0.1，任何一台
/// 本机/局域网真实 open-ipmsg 的应答都能混进它们各自的会话（见 start_network_quiet
/// 注释）；把 B 绑到独占的 127.0.0.2 后，A↔B 会话的键（127.0.0.2）不受
/// 127.0.0.1 上任何外来流量影响，预握手断言才确定。C 保留 127.0.0.1，因为
/// 撤回场景的语义就是「同一 IP 换新实例」。
pub(crate) async fn start_network_loopback(
    st: Arc<AppState>,
    bind: Ipv4Addr,
    port: u16,
) -> io::Result<Arc<NetCtx>> {
    start_network_impl(st, Some(bind), port, false).await
}

async fn start_network_impl(
    st: Arc<AppState>,
    bind: Option<Ipv4Addr>,
    port: u16,
    announce_start: bool,
) -> io::Result<Arc<NetCtx>> {
    let sock = Arc::new(match bind {
        Some(ip) => UdpSocket::bind(SocketAddr::from((ip, port))).await?,
        None => UdpSocket::bind(("0.0.0.0", port)).await?,
    });
    sock.set_broadcast(true)?;

    // IPv6 组播通道：尽力创建（无 IPv6 环境静默降级；v6_mcast 关闭时跳过）；
    // quiet/loopback 启动（自检）走回环节点，隔离真实局域网
    let cfg_start = st.config();
    let v6_sock = if !cfg_start.v6_mcast {
        oim_log!("[udp6] IPv6 组播已按配置关闭（纯 IPv4）");
        None
    } else {
        let hermetic = !announce_start;
        match create_v6_multicast_sock(port, hermetic) {
            Ok(s) => {
                oim_log!("[udp6] IPv6 组播已启用（ff15::979 / ff02::1）");
                Some(s)
            }
            Err(e) => {
                oim_log!("[udp6] IPv6 组播不可用（降级纯 IPv4）: {e}");
                None
            }
        }
    };

    let ctx = Arc::new(NetCtx {
        st,
        sock,
        v6_sock: tokio::sync::Mutex::new(v6_sock.map(Arc::new)),
        port,
    });

    if announce_start {
        announce(&ctx).await;
        // 启动 2 分钟的主机列表获取窗口（官方 entryStartTime 语义）
        ctx.st.dir.open_hostlist_window(120);
    }
    spawn_udp_loop(ctx.clone());
    spawn_v6_udp_loop(ctx.clone());
    spawn_tcp_server(ctx.clone());
    spawn_ticker(ctx.clone());
    spawn_retry_loop(ctx.clone());
    spawn_handshake_loop(ctx.clone());
    spawn_dir_loop(ctx.clone());
    Ok(ctx)
}

fn spawn_udp_loop(ctx: Arc<NetCtx>) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        loop {
            match ctx.sock.recv_from(&mut buf).await {
                Ok((n, from)) => {
                    if n == 0 {
                        continue;
                    }
                    let data = buf[..n].to_vec();
                    let ctx2 = ctx.clone();
                    tokio::spawn(async move {
                        handle_datagram(&ctx2, &data, from).await;
                    });
                }
                Err(e) => {
                    oim_log!("[udp] recv error: {e}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    });
}

/// IPv6 组播接收循环：与 v4 主循环走同一 handle_datagram（身份键仍为源 IP 字符串）
fn spawn_v6_udp_loop(ctx: Arc<NetCtx>) {
    tokio::spawn(async move {
        let sock = {
            let guard = ctx.v6_sock.lock().await;
            match guard.as_ref() {
                Some(s) => Some(s.clone()),
                None => None,
            }
        };
        let Some(sock) = sock else { return };
        let mut buf = vec![0u8; 65535];
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((n, from)) => {
                    if n == 0 {
                        continue;
                    }
                    let data = buf[..n].to_vec();
                    let ctx2 = ctx.clone();
                    tokio::spawn(async move {
                        handle_datagram(&ctx2, &data, from).await;
                    });
                }
                Err(e) => {
                    oim_log!("[udp6] recv error: {e}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    });
}

/// 在线消息送达重发循环（官方 §4-12 確認・リトライ）：每秒检查重发队列，
/// 过期未确认（RETRY_INTERVAL_SECS）的重发同一包号，超过 RETRY_MAX 次放弃。
/// 预握手**快节奏**的次数上限（本轮）：用完之后**不是停下**，而是降到慢节奏继续 ——
/// 「丢一个包就等到下一轮 45s 宣告」当年表现为「首条消息明文发出、加密要等下一轮」。
/// 与 `PLAIN_PROBE_BUDGET` 是两件事：那个判「对端能力」，这个只决定补发节奏。
const HANDSHAKE_RETRY_MAX: u32 = 5;
/// 快节奏（秒）：也是扫描周期本身
const HANDSHAKE_RETRY_INTERVAL_SECS: u64 = 2;
/// 慢节奏（秒）：预握手用满快节奏上限之后，以及「已有钥匙待确认」那条
const PEER_KEY_SLOW_RETRY_SECS: u64 = 60;

/// 一次补发的节奏（纯计算，便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyPing {
    /// 快节奏：跟扫描周期走，不加墙钟限频（由本轮次数上限兜住）
    Fast,
    /// 慢节奏：`PEER_KEY_SLOW_RETRY_SECS` 内不重复发
    Slow,
}

/// 「该不该给这个对端补发 GETPUBKEY」—— **合并后唯一的判据处**（ADR-0006）。
///
/// - 还没有公钥（预握手）：本轮前 `HANDSHAKE_RETRY_MAX` 次快节奏，之后慢节奏；
/// - 已有公钥：只有「太久没确认」（`KEY_REFRESH_INTERVAL_SECS`）或「从未确认」
///   （进程刚起来、缓存来自磁盘）才确认一次，且走慢节奏。
///
/// 返回 None = 这次不发。
fn key_ping_plan(has_key: bool, retries: u32, age_secs: Option<u64>) -> Option<KeyPing> {
    if has_key {
        return key_needs_refresh(age_secs).then_some(KeyPing::Slow);
    }
    Some(if retries < HANDSHAKE_RETRY_MAX {
        KeyPing::Fast
    } else {
        KeyPing::Slow
    })
}

/// 补发一次 GETPUBKEY。**不计入** `PLAIN_PROBE_BUDGET`：那条线判的是「对端不支持加密」，
/// 不该由链路丢包或「我方缓存新不新」决定（计入的话 2s×3 就能把支持加密的对端误标成明文）。
/// `note` 只进日志，说明这次是快节奏、慢节奏还是周期性确认。
async fn send_getpubkey_ping(ctx: &NetCtx, target: SocketAddr, cfg: &Config, note: &str) {
    let capa = entry_caps(cfg) | crypto::CAPA_OUR_SEND;
    let mut g = proto::Packet::new(cmd::GETPUBKEY);
    g.extra = format!("{capa:x}").into_bytes();
    let bytes = g.encode(&my_user(cfg), &my_host());
    let _ = ctx.sock.send_to(&bytes, target).await;
    ctx.st
        .diag(&format!("-> {target} GETPUBKEY {note}（不计探测预算）"));
}

/// 缓存公钥的**周期性确认**间隔（秒，ADR-0006 第 3 条）：多久没确认算「太久」。
///
/// 为什么需要它：对端换了密钥对、而它的上线宣告在 LAN 上丢了（UDP 丢包很常见）时，我方
/// 无从得知 —— 要等「每条都发不出去」才会由对端的 DecryptErr 兜回来（ADR-0005）。这里用
/// **一个 UDP 小包**把「我方缓存是否还新」变成周期性验证。判据只看「多久没确认过」。
const KEY_REFRESH_INTERVAL_SECS: u64 = 300;

/// 是否该重新确认这把缓存公钥。None = 从未记录（进程刚起来，缓存来自磁盘）→ 该确认。
fn key_needs_refresh(age_secs: Option<u64>) -> bool {
    age_secs.map_or(true, |age| age >= KEY_REFRESH_INTERVAL_SECS)
}

/// 对端公钥的维护扫描（每 `HANDSHAKE_RETRY_INTERVAL_SECS` 一次），返回补发条数。
///
/// 一次扫描处理两件事，判据都在 `key_ping_plan` 里（合并前是两遍独立扫描、两套限频、
/// 两份判据）：**还没有公钥**（预握手，快节奏到上限后转慢节奏）与**已有公钥但该确认了**
/// （周期性确认）。
///
/// 历史：预握手原本是**单发无重试** —— GETPUBKEY 或 ANSPUBKEY 丢一个包，就只剩「下一轮 45s
/// 宣告」与「下一次发消息」两条兜底，真机上表现为「首条消息明文发出、加密要等下一轮」，
/// 自检那条断言也因此偶发红（约 10–20%）。后来补了快节奏重试，但那版「到上限就彻底停下」；
/// 现在到上限改走慢节奏 —— 丢掉的是频率，不是这件事本身。
pub(crate) async fn handshake_sweep(ctx: &NetCtx) -> usize {
    let cfg = ctx.st.config();
    if !cfg.encrypt {
        return 0;
    }
    let targets: Vec<(String, SocketAddr, KeyPing, Option<u64>)> = ctx
        .st
        .peers
        .snapshot()
        .iter()
        .filter(|p| p.encrypt_announced)
        .filter(|p| !ctx.st.trust.peer_marked_plain(&p.key))
        .filter_map(|p| {
            let has_key = ctx.st.trust.peer_pubkey(&p.key).is_some();
            let age = ctx.st.trust.peer_key_age_secs(&p.key);
            let retries = ctx.st.trust.handshake_retry_count(&p.key);
            let plan = key_ping_plan(has_key, retries, age)?;
            let target = peer_addr(p)?;
            Some((p.key.clone(), target, plan, age))
        })
        .collect();

    let mut sent = 0usize;
    for (key, target, plan, age) in targets {
        // 两种节奏都记一次补发时刻（fast 的间隔是 0 = 不看墙钟，由次数上限兜住；
        // 记下来是为了「快节奏用满之后」的第一次慢节奏会等满 gap，而不是紧接着再来一发）
        let gap = match plan {
            KeyPing::Fast => 0,
            KeyPing::Slow => PEER_KEY_SLOW_RETRY_SECS,
        };
        if !ctx.st.trust.allow_key_ping_at(&key, gap) {
            continue; // 慢节奏限频：别把不回应的对端刷爆
        }
        let note = match plan {
            KeyPing::Fast => {
                let n = ctx.st.trust.note_handshake_retry(&key);
                format!("预握手补发（第 {n} 次，快节奏）")
            }
            KeyPing::Slow => {
                let age = age.map_or("从未确认".to_string(), |a| format!("距上次确认 {a}s"));
                format!("慢节奏补发（{age}）")
            }
        };
        send_getpubkey_ping(ctx, target, &cfg, &note).await;
        sent += 1;
    }
    sent
}

/// 预握手重试循环：每 `HANDSHAKE_RETRY_INTERVAL_SECS` 扫一遍（见 `handshake_sweep`）。
fn spawn_handshake_loop(ctx: Arc<NetCtx>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(HANDSHAKE_RETRY_INTERVAL_SECS));
        tick.tick().await;
        loop {
            tick.tick().await;
            handshake_sweep(&ctx).await;
        }
    });
}

fn spawn_retry_loop(ctx: Arc<NetCtx>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.tick().await;
        loop {
            tick.tick().await;
            let keys = ctx.st.outbox.retry_keys();
            for k in keys {
                retry_pending_for(ctx.clone(), &k).await;
            }
        }
    });
}

/// 成员主目录服务循环（DIR_MASTER）：成员侧定期 POLL，主侧定期发 DIR_PACKET。
fn spawn_dir_loop(ctx: Arc<NetCtx>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(45));
        tick.tick().await;
        loop {
            tick.tick().await;
            dir_tick(&ctx).await;
        }
    });
}

fn spawn_ticker(ctx: Arc<NetCtx>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(45));
        tick.tick().await; // 第一次立即返回，跳过（启动时已 announce）
        loop {
            tick.tick().await;
            announce(&ctx).await;
            // 离线消息复查：对方在线就重投（送达以 RECVMSG 确认为准，
            // 这里只负责「还在线就再发一遍」，失败消息由对端按包号去重）
            let keys: Vec<String> = { ctx.st.peers.keys() };
            for k in keys {
                flush_pending_for(&ctx, &k).await;
            }
            let stale = ctx.st.peers.prune_stale_peers(30 * 60);
            if !stale.is_empty() {
                ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
            }
            // 成员主侧：清理超时未 POLL 的成员
            let cfg = ctx.st.config();
            if cfg.dir_mode == "master" {
                let gone = ctx.st.dir.prune_dir_members(3 * 60);
                for g in &gone {
                    ctx.st
                        .diag(&format!("dir-master: 成员 {g} 停止 POLL，移除"));
                }
                if !gone.is_empty() {
                    push_dir_packet(&ctx, "成员离线").await;
                }
            }
        }
    });
}

/* ================= 在线消息送达重发（官方 §4-12 確認・リトライ） ================= */

/// 送达重发间隔（秒）：首次发送后每 4s 一重发
pub const RETRY_INTERVAL_SECS: u64 = 4;
/// 最长重发次数（含首次共发送 1+RETRY_MAX 次）
pub const RETRY_MAX: u32 = 4;

/// 重发某个会话到期的未确认消息（同一包号、同一文件 ID）。
async fn retry_pending_for(ctx: Arc<NetCtx>, key: &str) {
    let now = now_secs();
    for item in ctx.st.outbox.retry_for(key) {
        if item.ts + RETRY_INTERVAL_SECS > now {
            continue; // 未到重发点
        }
        if item.attempts >= RETRY_MAX {
            ctx.st.outbox.claim_retry(key, item.pkt, now, false);
            ctx.st.diag(&format!(
                "-> {key} pkt={} 重发达到上限，停止自动投递",
                item.pkt
            ));
            continue;
        }
        // 旧公钥撤回期间等待新钥匙，不得退回明文。
        if item.require_encryption
            && (!ctx.st.config().encrypt || ctx.st.trust.peer_pubkey(key).is_none())
        {
            continue;
        }
        // 对方离线：整体转入待投递队列（对方回来时补投）
        let peer = ctx.st.peers.get(key);
        let Some(peer) = peer else {
            ctx.st.outbox.demote_retry_to_pending(key);
            return;
        };
        let Some(target) = peer_addr(&peer) else {
            continue;
        };
        // 附件路径复查：文件已丢失 → 放弃重发（气泡保持原状）
        let mut ok = true;
        for (p, e) in item.paths.iter().zip(item.entries.iter()) {
            let meta = match std::fs::metadata(p) {
                Ok(m) => m,
                Err(_) => {
                    ok = false;
                    ctx.st.diag(&format!(
                        "-> {key} pkt={} 附件丢失，放弃重发：{p}",
                        item.pkt
                    ));
                    break;
                }
            };
            let want_dir = e.attr & 0xFF == fileattr::DIR;
            if meta.is_dir() != want_dir {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        // 重登记文件槽（ID 必须与公告一致，直接使用条目里的 ID）
        let cfg = ctx.st.config();
        let utf8 = proto::is_utf8_mode(&cfg.encoding);
        for (p, e) in item.paths.iter().zip(item.entries.iter()) {
            ctx.st.transfer.prune_offered();
            ctx.st.transfer.offer_slot(
                item.pkt,
                e.id,
                OfferedFile {
                    path: PathBuf::from(p),
                    size: e.size,
                    is_dir: e.attr & 0xFF == fileattr::DIR,
                    ts: now_secs(),
                },
            );
        }
        // 重组公告（与 send_message 相同的拼接）
        let mut extra = proto::encode_out(&item.text, &cfg.encoding);
        if !item.entries.is_empty() {
            extra.push(0);
            let joined: Vec<String> = item
                .entries
                .iter()
                .map(|e| e.serialize(&cfg.encoding))
                .collect();
            extra.extend_from_slice(joined.join("\u{7}").as_bytes());
            extra.push(0x07);
        }
        let want_rcpt = item.entries.is_empty();
        // 出站加密决策与 send_message 一致
        let mut enc = false;
        let mut wire_extra = extra.clone();
        if cfg.encrypt {
            if let Some(pubk) = ctx.st.trust.peer_pubkey(key) {
                match crypto::seal_message(
                    &pubk,
                    &ctx.st.trust.own_keypair(),
                    &plain_payload(&extra),
                ) {
                    Ok(sealed) => {
                        wire_extra = sealed.into_bytes();
                        enc = true;
                    }
                    Err(e) => {
                        ctx.st.diag(&format!(
                            "-> {key} 重发加密失败（pkt={}），放弃：{e}",
                            item.pkt
                        ));
                        continue;
                    }
                }
            }
        }
        let command = cmd::SENDMSG
            | opt::SENDCHECKOPT
            | if want_rcpt { opt::READCHECKOPT } else { 0 }
            | if item.entries.is_empty() {
                0
            } else {
                opt::FILEATTACHOPT
            }
            | if utf8 { opt::UTF8OPT } else { 0 }
            | if enc && !item.entries.is_empty() {
                opt::ENCEXTMSGOPT
            } else {
                0
            }
            // 封书/密码锁：重发与首投同标志（否则几秒后对端收到的是普通消息）
            | if item.secret { opt::SECRETEXOPT } else { 0 }
            | if item.password { opt::PASSWORDOPT } else { 0 }
            | if enc { opt::ENCRYPTOPT } else { 0 };
        let mut pkt = proto::Packet::new(command).with_pkt_no(item.pkt);
        pkt.extra = wire_extra;
        let bytes = pkt.encode(&my_user(&cfg), &my_host());
        // 中继会话/配置代理时重发也走 AGENT 包裹（与 send_message 同策）
        let origin_ip: IpAddr = ctx
            .sock
            .local_addr()
            .map(|a| a.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let inner_ip: IpAddr = peer.ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let (wire, send_to) = match ctx.st.relay.relay_agent(key) {
            Some(agent) => (
                wrap_agent_packet(&cfg, &inner_ip, &origin_ip, &bytes),
                agent,
            ),
            None => match parse_agent_addr(&cfg.agent_addr) {
                Some(agent) => (
                    wrap_agent_packet(&cfg, &inner_ip, &origin_ip, &bytes),
                    agent,
                ),
                None => (bytes, target),
            },
        };
        // 发送前复查：并发刷新/确认/重发不能绕过预算或把已加密消息降级。
        if !ctx.st.outbox.claim_retry(key, item.pkt, now, enc) {
            continue;
        }
        if ctx.sock.send_to(&wire, send_to).await.is_ok() {
            ctx.st.diag(&format!(
                "-> {key} 在线消息重发 pkt={}（第 {} 次）",
                item.pkt,
                item.attempts + 1
            ));
        }
    }
}

/// 出站加密的明文输入：完整扩展部 + 恰好一个尾部 \0。
/// 官方加密报文的密文对象是含 \0 的完整明文（对端解密后由 crypto::OpenMsg.plain
/// 剥掉这个尾部 \0），而本端明文扩展部本身不带尾部 \0。
fn plain_payload(extra: &[u8]) -> Vec<u8> {
    let mut p = extra.to_vec();
    p.push(0);
    p
}

/// 把某会话的待投递离线消息重发给对方（对方已在线时）。
/// 不删除队列：以对端 RECVMSG 送达确认为准（见 ack_pending），
/// 否则对方离线期间的重发会静默丢包。
async fn flush_pending_for(ctx: &NetCtx, key: &str) {
    // 守卫只在块内存活，绝不跨 await
    let peer = {
        match ctx.st.peers.get(key) {
            Some(p) => p,
            None => return,
        }
    };
    let Some(target) = peer_addr(&peer) else {
        return;
    };
    let cfg = ctx.st.config();
    let utf8 = proto::is_utf8_mode(&cfg.encoding);
    for item in ctx.st.outbox.pending_for(key) {
        let now = now_secs();
        if item.attempts > RETRY_MAX || item.last_sent.saturating_add(RETRY_INTERVAL_SECS) > now {
            continue;
        }
        if item.require_encryption && (!cfg.encrypt || ctx.st.trust.peer_pubkey(key).is_none()) {
            continue;
        }
        // 附件消息：重投前重新校验文件并登记文件槽（复用直发路径）。
        // 文件已丢失/不可读 → 该条无法投递，出队并记诊断（否则无限重试）。
        let mut entries: Vec<proto::FileEntry> = Vec::new();
        if !item.paths.is_empty() {
            match stat_file_entries(&item.paths) {
                Ok(stats) if stats.len() == item.entries.len() => {
                    entries = item.entries.clone();
                    for (entry, path) in entries.iter().zip(&item.paths) {
                        ctx.st.transfer.offer_slot(
                            item.pkt,
                            entry.id,
                            OfferedFile {
                                path: PathBuf::from(path),
                                size: entry.size,
                                is_dir: entry.attr & 0xff == fileattr::DIR,
                                ts: now,
                            },
                        );
                    }
                }
                Ok(_) => continue,
                Err(e) => {
                    ctx.st.diag(&format!(
                        "-> {key} 离线附件消息 pkt={} 文件不可用，丢弃：{e}",
                        item.pkt
                    ));
                    ctx.st.outbox.ack_pending(key, item.pkt);
                    continue;
                }
            }
        }
        let note = proto::fmt_delayed(item.ts);
        // 官方尾注：对端（含本客户端）据此显示「离线留言 · 原发送时间」
        let body = format!("{}\n----\n(IPMsg Delayed Send: {note} )", item.text);
        let mut plain = proto::encode_out(&body, &cfg.encoding);
        if !entries.is_empty() {
            // 附件段与直发同构：\0 分隔 + \a 连接 + 尾部 \a
            plain.push(0);
            let joined: Vec<String> = entries.iter().map(|e| e.serialize(&cfg.encoding)).collect();
            plain.extend_from_slice(joined.join("\u{7}").as_bytes());
            plain.push(0x07);
        }
        // 重新按当前公钥密封；加密失败或等待换钥时保留待发，不降级明文。
        let mut enc = false;
        let wire_extra = match if cfg.encrypt {
            ctx.st.trust.peer_pubkey(key)
        } else {
            None
        } {
            Some(pubk) => {
                match crypto::seal_message(
                    &pubk,
                    &ctx.st.trust.own_keypair(),
                    &plain_payload(&plain),
                ) {
                    Ok(sealed) => {
                        enc = true;
                        sealed.into_bytes()
                    }
                    Err(e) => {
                        ctx.st.diag(&format!(
                            "-> {key} 离线重投加密失败（pkt={}），保留待发：{e}",
                            item.pkt
                        ));
                        continue;
                    }
                }
            }
            None => plain,
        };
        let command = cmd::SENDMSG
            | opt::SENDCHECKOPT
            | if entries.is_empty() { opt::READCHECKOPT } else { 0 }
            | if entries.is_empty() { 0 } else { opt::FILEATTACHOPT }
            | if utf8 { opt::UTF8OPT } else { 0 }
            // 加密附件公告需带 ENCEXTMSGOPT，与直发保持一致
            | if enc && !entries.is_empty() { opt::ENCEXTMSGOPT } else { 0 }
            // 封书/密码锁：离线重投与首投同标志（否则上线后收到的是普通消息）
            | if item.secret { opt::SECRETEXOPT } else { 0 }
            | if item.password { opt::PASSWORDOPT } else { 0 }
            | if enc { opt::ENCRYPTOPT } else { 0 };
        let pkt = proto::Packet::new(command).with_pkt_no(item.pkt);
        let pkt = proto::Packet {
            extra: wire_extra,
            ..pkt
        };
        let bytes = pkt.encode(&my_user(&cfg), &my_host());
        if !ctx.st.outbox.claim_pending(key, item.pkt, now, enc) {
            continue;
        }
        if ctx.sock.send_to(&bytes, target).await.is_ok() {
            ctx.st.diag(&format!(
                "-> {key} 离线消息重投 pkt={}（{} 附件项，待 RECVMSG 确认）",
                item.pkt,
                entries.len()
            ));
        }
    }
}

/// 构造上线类报文（BR_ENTRY/BR_ABSENCE 共用）：
/// - 附加数据走官方 §3-9：UTF-8 模式下昵称/群组放传统字段 + `\0\nUN:/HN:/NN:/GN:/VS:`
///   扩展行；**不置 UTF8OPT**（官方规范：BR 系报文禁用该位，官方客户端按扩展行取
///   UTF-8 名字；GBK 模式下保持纯本地码页字节、不加扩展行）
/// - ABSENCEOPT 随不在模式开关
fn build_entry_packet(cfg: &Config, cmd: u32) -> proto::Packet {
    proto::Packet {
        extra: proto::build_entry_extra_ex(
            &cfg.nickname,
            &cfg.group,
            &my_user(cfg),
            &my_host(),
            &cfg.encoding,
        ),
        command: cmd
            | opt::CAPUTF8OPT
            | if cfg.absence_enabled {
                opt::ABSENCEOPT
            } else {
                0
            }
            | entry_caps(cfg),
        ..proto::Packet::new(0)
    }
}

/// 向所有广播地址发送上线/下线通告
pub async fn announce(ctx: &NetCtx) {
    let cfg = ctx.st.config();
    let pkt = build_entry_packet(&cfg, cmd::BR_ENTRY);
    let bytes = pkt.encode(&my_user(&cfg), &my_host());
    let targets: Vec<SocketAddr> = broadcast_targets()
        .into_iter()
        .map(|ip| SocketAddr::from((ip, ctx.port)))
        .collect();
    for t in targets {
        let _ = ctx.sock.send_to(&bytes, t).await;
    }
    // IPv6 组播通道（ff15::979 站点组播 + ff02::1 链路组播，逐接口带 scope）
    let cfg_v6ok = ctx.st.config().v6_mcast;
    let v6 = ctx.v6_sock.lock().await;
    if cfg_v6ok {
        if let Some(s) = v6.as_ref() {
            for (scope, _) in v6_ifaces() {
                let _ = s
                    .send_to(
                        &bytes,
                        SocketAddr::V6(SocketAddrV6::new(IPV6_MCAST_SITE, ctx.port, 0, scope)),
                    )
                    .await;
                let _ = s
                    .send_to(
                        &bytes,
                        SocketAddr::V6(SocketAddrV6::new(IPV6_MCAST_LINK, ctx.port, 0, scope)),
                    )
                    .await;
            }
        }
    }
}

/// 向指定地址单播上线通告（自检/定向刷新用）
pub async fn announce_unicast(ctx: &NetCtx, addrs: &[SocketAddr]) {
    let cfg = ctx.st.config();
    let pkt = build_entry_packet(&cfg, cmd::BR_ENTRY);
    let bytes = pkt.encode(&my_user(&cfg), &my_host());
    for a in addrs {
        let _ = ctx.sock.send_to(&bytes, *a).await;
    }
}

/// 不在模式开关广播（官方 MENU_ABSENCE 语义：BR_ABSENCE + ABSENCEOPT，
/// 接收方不应答 ANSENTRY；能力位/扩展行与 BR_ENTRY 同构）
pub async fn announce_absence(ctx: &NetCtx) {
    let cfg = ctx.st.config();
    let pkt = build_entry_packet(&cfg, cmd::BR_ABSENCE);
    let bytes = pkt.encode(&my_user(&cfg), &my_host());
    let mut targets: Vec<SocketAddr> = broadcast_targets()
        .into_iter()
        .map(|ip| SocketAddr::from((ip, ctx.port)))
        .collect();
    {
        let peers = ctx.st.peers.snapshot();
        targets.extend(peers.iter().filter_map(peer_addr));
    } // 守卫在此释放，之后才 await
    for t in targets {
        let _ = ctx.sock.send_to(&bytes, t).await;
    }
    ctx.st.diag(&format!(
        "-> 广播 BR_ABSENCE（不在模式 {}）",
        cfg.absence_enabled
    ));
}

/// 进程退出时尽力广播 BR_EXIT（同步阻塞，短暂）
pub fn announce_exit_blocking(st: &AppState, port: u16) {
    let cfg = st.config();
    let pkt = proto::Packet::new(cmd::BR_EXIT);
    let bytes = pkt.encode(&my_user(&cfg), &my_host());
    if let Ok(sock) = std::net::UdpSocket::bind(("0.0.0.0", 0)) {
        let _ = sock.set_broadcast(true);
        for ip in broadcast_targets() {
            let _ = sock.send_to(&bytes, SocketAddr::from((ip, port)));
        }
        let targets: Vec<SocketAddr> = st.peers.snapshot().iter().filter_map(peer_addr).collect();
        for addr in targets {
            let _ = sock.send_to(&bytes, addr);
        }
    }
}

/// 对端投递地址：IP 身份 + 最近一次报文的源端口。
/// 端口不能假定是对端监听的固定端口 —— NAT 改写/临时端口发包时
/// 只有最新报文里的源端口保证可达。
fn peer_addr(peer: &PeerInfo) -> Option<SocketAddr> {
    Some(SocketAddr::from((
        peer.ip.parse::<IpAddr>().ok()?,
        peer.port,
    )))
}

/// 发现即预握手（spec §5）：对端上线类报文声明 ENCRYPTOPT、我方开关开启、
/// 尚未缓存对方公钥且对方未被标明文 → 立刻索取公钥，避免首条消息明文发送。
async fn maybe_start_handshake(
    ctx: &NetCtx,
    from: SocketAddr,
    pkt: &proto::Packet,
    key: &str,
    cfg: &Config,
) {
    if !cfg.encrypt
        || pkt.command & opt::ENCRYPTOPT == 0
        || ctx.st.trust.peer_pubkey(key).is_some()
        || ctx.st.trust.peer_marked_plain(key)
    {
        return;
    }
    // 对端这一轮重新宣告了加密：重试计数按「本轮」重来
    ctx.st.trust.reset_handshake_retries(key);
    send_getpubkey(ctx, from, cfg).await;
}

/// 原版 IPMsg 解不开我方密文时的自动回复判据。
///
/// 匹配**完整包装** `AutoReply(DecryptErr)` 而不是裸 token `DecryptErr`：后者对「用户
/// 自己在聊天里打出这串字」也成立。这是**后端唯一**的判据来源 —— 自愈（撤缓存 + 重取公钥）
/// 与记录标记（`key_rotated`）都用它，前端不再做文本判断（见 ChatWindow 的 isPeerKeyRotated）。
fn is_decrypt_err_autoreply(text: &str) -> bool {
    text.contains("AutoReply(DecryptErr)")
}

/// 对端密钥轮换后的自愈（实测驱动，spec 之外）：原版 IPMsg 在「对端换了密钥、解不开
/// 你发去的密文」时会回一条正文含 `DecryptErr` 的自动回复（协议级 token 嵌在人类可读
/// 文本里）。我方**还持有旧公钥缓存**时，会变成每条都发不出去 —— 这比「缓存为空」更糟，
/// 因为预握手只在缓存为空时才跑（见 maybe_start_handshake）。
///
/// 所以把这条回复当作结构化信号处理：撤回过期缓存 + 立刻重新取公钥；并把
/// `encrypt_announced` 置回真，让预握手重试（HANDSHAKE_RETRY_MAX）继续兜丢包。
/// 撤过一次后 `peer_pubkey()` 为空，后续再来 DecryptErr 不会重复动作。
async fn maybe_recover_stale_peer_key(
    ctx: &NetCtx,
    from: SocketAddr,
    key: &str,
    text: &str,
    cfg: &Config,
) {
    // 匹配**完整包装** `AutoReply(DecryptErr)` 而不是裸 token `DecryptErr`：
    // 后者对「用户自己在聊天里打出这串字」也成立（后端会白跑一次撤缓存 + 重取，
    // 前端还会把人家的话替换成提示）。原版发的是 `==== AutoReply(DecryptErr) ====`。
    if !cfg.encrypt || !is_decrypt_err_autoreply(text) {
        return;
    }
    ctx.st.outbox.require_encryption(key);
    if ctx.st.trust.peer_pubkey(key).is_none() {
        // 本来就没缓存（或上一轮已撤过）：不重复动作
        return;
    }
    ctx.st.peers.with_peer(key, |p| p.encrypt_announced = true);
    match ctx.st.trust.forget_peer_key(key) {
        Ok(()) => {
            ctx.st.diag(&format!(
                "<- {from} 对端回 DecryptErr：我方缓存公钥已过期，撤回并重新取公钥"
            ));
            ctx.st.trust.reset_handshake_retries(key);
            send_getpubkey(ctx, from, cfg).await;
        }
        Err(error) => ctx
            .st
            .diag(&format!("<- {from} 撤回过期公钥缓存失败：{error}")),
    }
}

/// 能力撤回（与 maybe_start_handshake 互补，spec §7 补充）：对端此前广告过
/// 加密能力、我方已缓存其公钥，如今上线类报文却不再声明 ENCRYPTOPT ——
/// 说明对方已关闭加密。继续持有缓存会让我方向它发送密文（永远解不开），
/// 必须立刻丢弃缓存；之后的出站消息自然回退明文并重新触发握手探测。
fn maybe_withdraw_peer_key(
    ctx: &NetCtx,
    from: SocketAddr,
    pkt: &proto::Packet,
    key: &str,
    cfg: &Config,
) {
    if cfg.encrypt && pkt.command & opt::ENCRYPTOPT == 0 && ctx.st.trust.peer_pubkey(key).is_some()
    {
        // 对端这轮不再声明加密：连「宣告过」的标志一起撤，预握手重试不再盯它
        ctx.st.peers.with_peer(key, |p| p.encrypt_announced = false);
        match ctx.st.trust.forget_peer_key(key) {
            Ok(()) => ctx.st.diag(&format!(
                "<- {from} 上线通告未声明 ENCRYPTOPT，撤回该对端公钥缓存"
            )),
            Err(error) => ctx.st.diag(&format!(
                "<- {from} 上线通告未声明 ENCRYPTOPT，撤回该对端公钥缓存失败：{error}"
            )),
        }
    }
}

/// GETPUBKEY 构造与发送（Task 6 口径）：扩展部 = 我方能力位小写 hex
/// （与 entry_caps 一致，另带 CAPA_OUR_SEND 声明我方也会加密）。
/// 发出即返回，不等对方 ANSPUBKEY —— 调用方各自决定是否继续本次明文投递。
/// 每次发出都计入该 IP 的探测预算（会话键即对端 IP，见 handle_datagram 注释）；
/// 预算语义见 AppState::retire_probe_budget。
async fn send_getpubkey(ctx: &NetCtx, target: SocketAddr, cfg: &Config) {
    let n = ctx.st.trust.record_probe(&target.ip().to_string());
    let capa = entry_caps(cfg) | crypto::CAPA_OUR_SEND;
    let mut g = proto::Packet::new(cmd::GETPUBKEY);
    g.extra = format!("{capa:x}").into_bytes();
    let bytes = g.encode(&my_user(cfg), &my_host());
    let _ = ctx.sock.send_to(&bytes, target).await;
    ctx.st.diag(&format!(
        "-> {target} GETPUBKEY 预握手 capa={capa:x} 第 {n} 次探测"
    ));
}

/// 密钥自愈：任一端换了密钥对（更新/重装程序后 ipmsg_key.json 重新生成，
/// 而对方缓存了旧公钥、且「有缓存不握手」导致持续用旧钥）时，入站消息
/// 会出现「验签失败（我方缓存旧）」或「会话钥解不开（对方持我方旧钥）」。
/// 此处双向刷新：GETPUBKEY 索取对方最新公钥更新我方缓存；主动 ANSPUBKEY
/// 把我方最新公钥推给对方（官方协议应答报，对端按普通应答缓存，无害）。
/// 限频由 AppState::try_rehandshake_gate（10s/IP）兜底。
async fn crypto_rehandshake(ctx: &NetCtx, from: SocketAddr, key: &str, reason: &str) {
    if !ctx.st.trust.try_rehandshake_gate(key) {
        return;
    }
    let cfg = ctx.st.config();
    let capa = entry_caps(&cfg) | crypto::CAPA_OUR_SEND;
    // 1) 索取对方最新公钥
    let mut g = proto::Packet::new(cmd::GETPUBKEY);
    g.extra = format!("{capa:x}").into_bytes();
    let _ = ctx
        .sock
        .send_to(&g.encode(&my_user(&cfg), &my_host()), from)
        .await;
    // 2) 主动推送我方最新公钥（对方换钥后其缓存里可能还是我的旧钥）
    let mut a = proto::Packet::new(cmd::ANSPUBKEY);
    a.extra = crypto::build_anspubkey(capa, &ctx.st.trust.own_keypair()).into_bytes();
    let _ = ctx
        .sock
        .send_to(&a.encode(&my_user(&cfg), &my_host()), from)
        .await;
    ctx.st.diag(&format!(
        "-> {from} 密钥自愈重握手（{reason}）：GETPUBKEY + ANSPUBKEY"
    ));
}

/* ================= 入站处理 ================= */

fn parse_ipdict_datagram(data: &[u8]) -> Result<Option<(crate::ipdict::Dict, usize)>, String> {
    if !data.starts_with(crate::ipdict::IPDICT_HEAD.as_bytes()) {
        return Ok(None);
    }
    let (dict, used) =
        crate::ipdict::Dict::unpack(data).ok_or_else(|| "IP2 外壳或内容长度无效".to_string())?;
    let suffix = &data[used..];
    if suffix.is_empty() {
        return Ok(Some((dict, 0)));
    }
    if suffix.len() == 64 && suffix.iter().all(|byte| *byte == 0) {
        return Ok(Some((dict, 64)));
    }
    Err(format!("IP2 非法尾随数据：{}B", suffix.len()))
}

#[derive(Clone, Debug, Default)]
struct ResolvedPeerMetadata {
    nickname: Option<String>,
    group: Option<String>,
    client_version: Option<String>,
    status: Option<u32>,
}

#[derive(Clone, Debug)]
struct ResolvedIpDict {
    packet: proto::Packet,
    peer: ResolvedPeerMetadata,
}

fn optional_ipdict_string(dict: &crate::ipdict::Dict, key: &str) -> Result<Option<String>, String> {
    if !dict.has(key) {
        return Ok(None);
    }
    dict.get_str(key)
        .map(str::to_string)
        .map(Some)
        .ok_or_else(|| format!("{key} 不是合法 UTF-8 字符串"))
}

fn resolve_ipdict_files(
    d: &crate::ipdict::Dict,
    command: u32,
) -> Result<Vec<proto::FileEntry>, String> {
    let has_flag = command & opt::FILEATTACHOPT != 0;
    let has_list = d.has(ipd::DICT_FILE);
    match (has_flag, has_list) {
        (true, false) => return Err("FILEATTACHOPT 缺少 FILE 列表".into()),
        (false, true) => return Err("FILE 列表存在但未声明 FILEATTACHOPT".into()),
        (false, false) => return Ok(Vec::new()),
        (true, true) => {}
    }
    let files = match d.try_get_dict_list(ipd::DICT_FILE)? {
        None => unreachable!("FILE presence checked above"),
        Some(files) if files.is_empty() => return Err("FILE 列表为空".into()),
        Some(files) => files,
    };
    files
        .into_iter()
        .map(|file| {
            let id = u32::try_from(file.get_int(ipd::DICT_FID).ok_or("FILE 缺 FI")?)
                .map_err(|_| "FILE FI 超出 u32")?;
            let name = file
                .get_str(ipd::DICT_FNAME)
                .ok_or("FILE 缺 FN 或 FN 不是合法 UTF-8")?
                .to_string();
            if name.is_empty() {
                return Err("FILE FN 不能为空".into());
            }
            let size = u64::try_from(
                file.get_int(ipd::DICT_FSIZE)
                    .ok_or("FILE 缺 FS 或 FS 无效")?,
            )
            .map_err(|_| "FILE FS 超出 u64")?;
            let mtime = u64::try_from(
                file.get_int(ipd::DICT_MTIME)
                    .ok_or("FILE 缺 MT 或 MT 无效")?,
            )
            .map_err(|_| "FILE MT 超出 u64")?;
            let attr = match file.get_int(ipd::DICT_FATTR) {
                Some(value) => u32::try_from(value).map_err(|_| "FILE FA 超出 u32")?,
                None if file.has(ipd::DICT_FATTR) => return Err("FILE FA 无效".into()),
                None => fileattr::REGULAR,
            };
            let mut ext_attrs = Vec::new();
            match file.get_int(ipd::DICT_CLIPPOS) {
                Some(value) => {
                    let clippos = u32::try_from(value).map_err(|_| "FILE CP 超出 u32")?;
                    ext_attrs.push((proto::extattr::CLIPBOARDPOS, clippos.to_string()));
                }
                None if file.has(ipd::DICT_CLIPPOS) => return Err("FILE CP 无效".into()),
                None => {}
            }
            Ok(proto::FileEntry {
                id,
                raw_id: format!("{id:x}"),
                name,
                size,
                mtime,
                attr,
                ext_attrs,
            })
        })
        .collect()
}

fn resolve_ipdict_message(d: &crate::ipdict::Dict) -> Result<ResolvedIpDict, String> {
    if d.get_int(ipd::DICT_VER) != Some(3) {
        return Err("VER 不是 IPMSG_NEW_VERSION(3)".into());
    }
    let pkt_no =
        u32::try_from(d.get_int(ipd::DICT_PKT).ok_or("缺 PKT")?).map_err(|_| "PKT 超出 u32")?;
    let user = d.get_str(ipd::DICT_UID).ok_or("缺 UID")?.to_string();
    let host = d.get_str(ipd::DICT_HID).ok_or("缺 HID")?.to_string();
    let mode =
        u32::try_from(d.get_int(ipd::DICT_CMD).ok_or("缺 CMD")?).map_err(|_| "CMD 超出 u32")?;
    let flags =
        u32::try_from(d.get_int(ipd::DICT_FLG).ok_or("缺 FLG")?).map_err(|_| "FLG 超出 u32")?;
    let body = match d.get_str(ipd::DICT_BODY) {
        Some(body) => body,
        None if d.has(ipd::DICT_BODY) => return Err("BODY 不是合法 UTF-8 字符串".into()),
        None => "",
    };
    let mut extra = body.as_bytes().to_vec();

    let command = mode | flags;
    let files = resolve_ipdict_files(d, command)?;
    if !files.is_empty() {
        extra.push(0);
        let encoded: Vec<String> = files.iter().map(|file| file.serialize("utf8")).collect();
        extra.extend_from_slice(encoded.join("\u{7}").as_bytes());
        extra.push(0x07);
    }
    let status = match d.get_int(ipd::DICT_STAT) {
        Some(value) => Some(u32::try_from(value).map_err(|_| "STAT 超出 u32")?),
        None if d.has(ipd::DICT_STAT) => return Err("STAT 无效".into()),
        None => None,
    };
    Ok(ResolvedIpDict {
        packet: proto::Packet {
            pkt_no,
            user,
            host,
            command,
            extra,
        },
        peer: ResolvedPeerMetadata {
            nickname: optional_ipdict_string(d, ipd::DICT_NCK)?,
            group: optional_ipdict_string(d, ipd::DICT_GRP)?,
            client_version: optional_ipdict_string(d, ipd::DICT_CVER)?,
            status,
        },
    })
}

async fn ack_classic_sendmsg(
    ctx: &NetCtx,
    from: SocketAddr,
    key: &str,
    packet: &proto::Packet,
) -> bool {
    if packet.command & opt::SENDCHECKOPT == 0 {
        return true;
    }
    let count = ctx.st.outbox.bump_ack(from.ip(), packet.pkt_no);
    let body = if count % 2 == 0 {
        packet.pkt_no.to_string()
    } else {
        format!("{:x}", packet.pkt_no)
    };
    let config = ctx.st.config();
    let mut reply = proto::Packet::new(cmd::RECVMSG | opt::AUTORETOPT);
    reply.extra = body.clone().into_bytes();
    let bytes = reply.encode(&my_user(&config), &my_host());
    if reply_send(ctx, key, from, &bytes).await {
        ctx.st.diag(&format!(
            "-> {from} RECVMSG 送达确认 pkt={body}（第 {} 次）",
            count + 1
        ));
        true
    } else {
        ctx.st.diag(&format!(
            "-> {from} RECVMSG ACK 发送失败 pkt={body}（第 {} 次）",
            count + 1
        ));
        false
    }
}

/* ================= 入站处理：每个命令一个 handler ================= */

/// 一次入站报文的处理者（架构评审候选 3 的拆分，见 docs/adr/0002）。
///
/// 拆分前这些逻辑都挤在 `handle_datagram` 的 569 行里：解析、去重、解密、命令分发、
/// 回执、事件、自动应答、自动下载 spawn 全在一个 body —— 任何一处协议行为改动都落在
/// 同一个函数里，无法局部验证，78 个用例也只能从文件底部伸手进来。现在 dispatcher 只
/// 留所有命令共享的 preamble + 一张路由表，行为按命令分家。
///
/// 接口统一为 `(ctx, from, pkt, key)`：报文已由 dispatcher 解析好、去重过；回执与事件
/// 由 handler 用拿到的 `ctx` 自己发（Rust 侧的问题是 locality 不是可测性，所以不像前端
/// 的事件迁移那样返回 effect 清单 —— 见 ADR-0002 的 Considered Options）。
mod inbound {
    use super::*;
    /// 上线通告（BR_ENTRY）：注册对端 + 回应 ANSENTRY + 预握手 + 重投离线消息。
    pub(crate) mod entry {
        use super::*;

        pub(crate) async fn br_entry(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            key: &str,
        ) {
            // dispatcher 里算好的 base（pkt 已被解析过）
            let base = pkt.command & 0xFF;
            let info = proto::parse_entry_extra(&pkt.extra, pkt.command);
            let added = ctx.st.peers.upsert_peer(PeerInfo {
                key: key.to_string(),
                ip: from.ip().to_string(),
                port: from.port(),
                nickname: info.nick,
                group: info.group,
                host: pkt.host.clone(),
                user: pkt.user.clone(),
                last_seen: now_secs(),
                absence: pkt.command & opt::ABSENCEOPT != 0,
                absence_text: None,
                vs: info.vs,
                encrypt_announced: pkt.command & opt::ENCRYPTOPT != 0,
            });
            // 回应 ANSENTRY（单播），携带自己的昵称\0群组；能力位随总开关一起广告。
            // BR 应答遵循官方：不带 UTF8OPT（BR 系禁用），UTF-8 走 \0\nNN:/GN: 扩展
            let cfg = ctx.st.config();
            let ans = proto::Packet {
                extra: proto::build_entry_extra_ex(
                    &cfg.nickname,
                    &cfg.group,
                    &my_user(&cfg),
                    &my_host(),
                    &cfg.encoding,
                ),
                command: cmd::ANSENTRY
                    | opt::CAPUTF8OPT
                    // BR 系报文规范禁用 UTF8OPT（官方 HostStatus 同款），
                    // UTF-8 名字走上面 build_entry_extra_ex 的 \nNN:/GN: 扩展
                    | entry_caps(&cfg),
                ..proto::Packet::new(0)
            };
            let bytes = ans.encode(&my_user(&cfg), &my_host());
            let _ = ctx.sock.send_to(&bytes, from).await;
            if added {
                ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
            }
            maybe_start_handshake(ctx, from, &pkt, &key, &cfg).await;
            maybe_withdraw_peer_key(ctx, from, &pkt, &key, &cfg);
            // 对方刚上线（BR_ENTRY）：立即重投此前的离线消息
            flush_pending_for(ctx, &key).await;
            // 代理窗口内：把本段 entry 事件转发给 master（DIR_EVBROAD）
            maybe_forward_entry_event(ctx, &pkt, &key, base).await;
        }
    }
    /// 对端上线应答与不在模式通告：注册/更新对端，触发预握手与离线重投。
    pub(crate) mod ansentry {
        use super::*;

        pub(crate) async fn ans_entry(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            key: &str,
        ) {
            // dispatcher 里算好的 base（pkt 已被解析过）
            let base = pkt.command & 0xFF;
            let info = proto::parse_entry_extra(&pkt.extra, pkt.command);
            let absence = pkt.command & opt::ABSENCEOPT != 0;
            ctx.st.peers.upsert_peer(PeerInfo {
                key: key.to_string(),
                ip: from.ip().to_string(),
                port: from.port(),
                nickname: info.nick,
                group: info.group,
                host: pkt.host.clone(),
                user: pkt.user.clone(),
                last_seen: now_secs(),
                absence,
                absence_text: None,
                vs: info.vs,
                encrypt_announced: pkt.command & opt::ENCRYPTOPT != 0,
            });
            ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
            // 不在模式通告（BR_ABSENCE）说明对方状态切换：旧缓存的不在通知文作废
            if base == cmd::BR_ABSENCE {
                ctx.st.peers.clear_peer_absence(&key);
            }
            // 对端应答里若声明加密能力，同样触发预握手（对方可能没收到我们的 BR_ENTRY）
            let cfg = ctx.st.config();
            maybe_start_handshake(ctx, from, &pkt, &key, &cfg).await;
            // 撤回只认 ANSENTRY：第三方客户端的下线通告（BR_ABSENCE）常不带
            // 能力位，若据此撤回会把仍在线、支持加密的对端公钥误丢 ——
            // 虽然下次上线会自愈，但表现为反复横跳的加解密抖动。
            if base == cmd::ANSENTRY {
                maybe_withdraw_peer_key(ctx, from, &pkt, &key, &cfg);
            }
            // ANSENTRY 通常是对我们上线通告的应答：对方在线，重投离线消息
            flush_pending_for(ctx, &key).await;
            maybe_forward_entry_event(ctx, &pkt, &key, base).await;
        }
    }
    /// 退出通告（BR_EXIT）：按 IP 清理会话，未确认消息转入待投递。
    pub(crate) mod exit {
        use super::*;

        pub(crate) async fn br_exit(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            key: &str,
        ) {
            // dispatcher 里算好的 base（pkt 已被解析过）
            let base = pkt.command & 0xFF;
            // 退出广播可能来自临时端口（进程收尾时无法复用主 socket），
            // 因此按 IP 清理该主机的所有会话条目，而不是只按 ip:port 精确匹配
            let ip = from.ip().to_string();
            let removed: Vec<String> = {
                let hit: Vec<String> = ctx
                    .st
                    .peers
                    .snapshot()
                    .iter()
                    .filter(|p| p.ip == ip)
                    .map(|p| p.key.to_string())
                    .collect();
                for k in &hit {
                    ctx.st.peers.remove_peer(k);
                    // 未确认的在线消息转入待投递（对方回来补投）
                    ctx.st.outbox.demote_retry_to_pending(k);
                    ctx.st.peers.clear_peer_absence(k);
                }
                hit
            };
            if !removed.is_empty() {
                ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
            }
            maybe_forward_entry_event(ctx, &pkt, &key, base).await;
        }
    }
    /// 「收到就回一条 / 只做记录」类命令：各自 interface 相同，合在一个 module 里；
    /// 拆成十几个 module 只会得到十几个 shallow module。
    pub(crate) mod ack {
        use super::*;

        pub(crate) async fn recvmsg(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 对方确认送达（我们发 SENDCHECKOPT 时对方回 RECVMSG，附加数据是包号）：
            // 把对应的待投递离线消息出队，避免对方在线时每 45s 无限重投；
            // 同时移除在线重发队列项（官方 §4-12 確認・リトライ闭环）
            let first = pkt.extra.split(|&b| b == b':').next().unwrap_or(b"");
            let no = String::from_utf8_lossy(first).trim().to_string();
            if let Some(k) = resolve_session_key(ctx, from.ip()) {
                for c in id_candidates(&no) {
                    let acked_offline = ctx.st.outbox.ack_pending(&k, c);
                    let acked_retry = ctx.st.outbox.ack_retry(&k, c);
                    if acked_offline || acked_retry {
                        ctx.st
                            .diag(&format!("<- {from} RECVMSG 送达确认 pkt={c}（离线:{acked_offline} 重发:{acked_retry}）已送达"));
                    }
                    // 送达确认同时落一条「已送达」：官方 Windows 客户端对普通消息
                    // 只回 RECVMSG、从不回 READMSG（recvdlg 的 READMSG 只在封书
                    // 开封时发），不记这个中间态，气泡就永远停在「未读」。
                    if ctx.st.history.mark_out_delivered(&k, c) {
                        ctx.st
                            .emit(wire::evt::MSG_DELIVERED, json!({"key": k, "pkt": c}));
                    }
                }
            }
        }

        pub(crate) async fn readmsg(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 对端已读回执：extra = 原消息包编号，把对应出站消息标记为已读
            let no = String::from_utf8_lossy(&pkt.extra)
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .parse::<u32>()
                .ok();
            #[cfg(feature = "net_debug")]
            oim_log!("[read] READMSG from {from} no={no:?}");
            if let Some(no) = no {
                if let Some(key) = resolve_session_key(ctx, from.ip()) {
                    let changed = ctx.st.history.mark_out_read(&key, no);
                    #[cfg(feature = "net_debug")]
                    oim_log!("[read] key={key} changed={changed}");
                    if changed {
                        ctx.st
                            .emit(wire::evt::MSG_READ, json!({"key": key, "pkt": no}));
                    }
                }
            }
        }

        pub(crate) async fn delmsg(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 封书破弃/消息撤回通知（官方语义：recvdlg 的「破弃」按钮；
            // 本客户端扩展：对方撤回我方会话里的消息）
            let no = String::from_utf8_lossy(&pkt.extra)
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .parse::<u32>();
            if let Some(no) = no.ok() {
                let k = match resolve_session_key(ctx, from.ip()) {
                    Some(k) => k,
                    None => from.ip().to_string(), // 离线会话也可能被撤回
                };
                if ctx.st.history.update_history_pkt(&k, no, |rec| {
                    rec["recalled"] = json!(true);
                }) {
                    ctx.st.emit(
                        wire::evt::MSG_RECALLED,
                        json!({"key": k, "pkt": no, "peer": pkt.user}),
                    );
                    ctx.st
                        .diag(&format!("<- {from} DELMSG 撤回 pkt={no}（会话 {k}）"));
                }
            }
        }

        pub(crate) async fn ansreadmsg(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // READMSG 带 READCHECKOPT 时的确认（8 版协议）：我方出站消息视为已读
            let no = String::from_utf8_lossy(&pkt.extra)
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .parse::<u32>()
                .ok();
            if let Some(no) = no {
                if let Some(k) = resolve_session_key(ctx, from.ip()) {
                    if ctx.st.history.mark_out_read(&k, no) {
                        ctx.st
                            .emit(wire::evt::MSG_READ, json!({"key": k, "pkt": no}));
                    }
                }
            }
        }

        pub(crate) async fn get_absence_info(
            ctx: &NetCtx,
            from: SocketAddr,
            _pkt: &proto::Packet,
            _key: &str,
        ) {
            // 官方 §3-11：不在模式成员返回不在通知文；非不在模式回占位串
            let cfg = ctx.st.config();
            let text = if cfg.absence_enabled && !cfg.absence_text.trim().is_empty() {
                cfg.absence_text.clone()
            } else {
                "Not absence mode".to_string()
            };
            let utf8 = proto::is_utf8_mode(&cfg.encoding);
            let mut r = proto::Packet::new(
                cmd::SENDABSENCEINFO | opt::AUTORETOPT | if utf8 { opt::UTF8OPT } else { 0 },
            );
            r.extra = proto::encode_out(&text, &cfg.encoding);
            let bytes = r.encode(&my_user(&cfg), &my_host());
            let _ = ctx.sock.send_to(&bytes, from).await;
        }

        pub(crate) async fn send_absence_info(
            ctx: &NetCtx,
            _from: SocketAddr,
            pkt: &proto::Packet,
            key: &str,
        ) {
            // 对端的不在通知文：缓存到会话，供前端展示
            let text = proto::text_of(&pkt);
            ctx.st.peers.set_peer_absence(&key, &text);
            ctx.st
                .emit(wire::evt::ABSENCE_INFO, json!({"key": key, "text": text}));
        }

        pub(crate) async fn br_isgetlist(
            ctx: &NetCtx,
            from: SocketAddr,
            _pkt: &proto::Packet,
            _key: &str,
        ) {
            // 主机列表能力探索：我方允许就回 OKGETLIST（官方 MsgBrIsGetList 同款）
            let cfg = ctx.st.config();
            if cfg.allow_send_list {
                let r = proto::Packet::new(cmd::OKGETLIST);
                let bytes = r.encode(&my_user(&cfg), &my_host());
                let _ = ctx.sock.send_to(&bytes, from).await;
            }
        }

        pub(crate) async fn okgetlist(
            ctx: &NetCtx,
            from: SocketAddr,
            _pkt: &proto::Packet,
            _key: &str,
        ) {
            // 对方可回主机列表：窗口期（启动/手动刷新后）内发起 GETLIST
            if ctx.st.dir.hostlist_window_open() {
                let cfg = ctx.st.config();
                let mut r = proto::Packet::new(cmd::GETLIST);
                r.extra = b"0".to_vec(); // 起始索引
                let bytes = r.encode(&my_user(&cfg), &my_host());
                let _ = ctx.sock.send_to(&bytes, from).await;
            }
        }

        pub(crate) async fn anslist_dict(
            _ctx: &NetCtx,
            _from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // IPDict 版主机列表（v5）：纯 IPDict 报文，实际走 handle_dict_datagram；
            // 经典报文路径出现该命令时按普通 ANSLIST 语义忽略
            let _ = &pkt;
        }

        pub(crate) async fn agent_req(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 代理侧：有人在找通向某目标的路由 —— 我们能否送到？
            let targ = String::from_utf8_lossy(&pkt.extra)
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let reachable = targ
                .parse::<IpAddr>()
                .map(|ip| ctx.st.peers.contains(&ip.to_string()) || local_ip_set().contains(&ip))
                .unwrap_or(false);
            let cfg = ctx.st.config();
            let mut r = proto::Packet::new(cmd::AGENT_ANSREQ);
            r.extra = format!("{targ}:{}", if reachable { 1 } else { 0 }).into_bytes();
            let bytes = r.encode(&my_user(&cfg), &my_host());
            let _ = ctx.sock.send_to(&bytes, from).await;
            ctx.st.diag(&format!(
                "<- {from} AGENT_REQ {targ} → {}",
                if reachable { "可达" } else { "不可达" }
            ));
        }

        pub(crate) async fn agent_ansreq(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 代理能力应答：仅记录
            ctx.st.diag(&format!(
                "<- {from} AGENT_ANSREQ {}",
                String::from_utf8_lossy(&pkt.extra)
            ));
        }

        pub(crate) async fn agent_packet(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            handle_agent_packet(ctx, &pkt, from).await;
        }

        pub(crate) async fn getinfo(
            ctx: &NetCtx,
            from: SocketAddr,
            _pkt: &proto::Packet,
            _key: &str,
        ) {
            let cfg = ctx.st.config();
            let utf8 = proto::is_utf8_mode(&cfg.encoding);
            let reply = proto::Packet::new(
                cmd::SENDINFO | opt::AUTORETOPT | if utf8 { opt::UTF8OPT } else { 0 },
            );
            let mut r = reply;
            r.extra = proto::encode_out(
                concat!("OpenIPMsg v", env!("CARGO_PKG_VERSION")),
                &cfg.encoding,
            );
            let bytes = r.encode(&my_user(&cfg), &my_host());
            let _ = ctx.sock.send_to(&bytes, from).await;
        }

        pub(crate) async fn getpubkey(
            ctx: &NetCtx,
            from: SocketAddr,
            _pkt: &proto::Packet,
            _key: &str,
        ) {
            // 公钥握手请求（spec §5）：我方开关关闭时不广告、不应答，对端会回退明文
            let cfg = ctx.st.config();
            if cfg.encrypt {
                let capa = entry_caps(&cfg) | crypto::CAPA_OUR_SEND;
                let mut r = proto::Packet::new(cmd::ANSPUBKEY);
                r.extra = crypto::build_anspubkey(capa, &ctx.st.trust.own_keypair()).into_bytes();
                let bytes = r.encode(&my_user(&cfg), &my_host());
                let _ = ctx.sock.send_to(&bytes, from).await;
                ctx.st.diag(&format!("-> {from} ANSPUBKEY capa={capa:X}"));
            } else {
                ctx.st
                    .diag(&format!("<- {from} GETPUBKEY 忽略：本机加密已关闭"));
            }
        }

        pub(crate) async fn anspubkey(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            key: &str,
        ) {
            // 对端公钥应答：宽容解析后缓存能力位与公钥（持久化，重启免握手）
            // 「解析失败」时附上长度与冒号/连字符位置，便于定位官方 revendian
            // 或非标长度模数等互通格式差异（2026-08 现场排查用）
            match crypto::parse_anspubkey(&String::from_utf8_lossy(&pkt.extra)) {
                Some((capa, pubk)) => match ctx.st.trust.remember_peer_key(&key, capa, &pubk) {
                    Ok(()) => ctx
                        .st
                        .diag(&format!("<- {from} ANSPUBKEY 已缓存 capa={capa:X}")),
                    Err(error) => ctx.st.diag(&format!(
                        "<- {from} ANSPUBKEY 缓存失败 capa={capa:X}：{error}"
                    )),
                },
                None => {
                    let s = String::from_utf8_lossy(&pkt.extra);
                    let colon = s.find(':').map(|i| i.to_string()).unwrap_or("-".into());
                    let dash = s.find('-').map(|i| i.to_string()).unwrap_or("-".into());
                    ctx.st.diag(&format!(
                        "<- {from} ANSPUBKEY 解析失败，忽略 len={} colon@{colon} dash@{dash} head={}",
                        s.len(),
                        s.chars().take(24).collect::<String>()
                    ));
                }
            }
        }

        pub(crate) async fn releasefiles(
            ctx: &NetCtx,
            _from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 对端放弃接收：释放对应的文件槽。包编号的进制约定各家不一，两种都试
            let first = pkt.extra.split(|&b| b == b':').next().unwrap_or(b"");
            let cands = id_candidates(&String::from_utf8_lossy(first));
            if !cands.is_empty() {
                ctx.st.transfer.release_packets(&cands);
            }
        }
    }
    /// 文本与附件消息（SENDMSG）：解密 + 去重 + 落库 + 事件 + 自动接收，最重的一条。
    pub(crate) mod sendmsg {
        use super::*;

        pub(crate) async fn send_msg(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            key: &str,
        ) {
            // 入站加密消息拦截：在进入普通明文处理路径前还原报文。
            // 只拦 base==SENDMSG 且带 ENCRYPTOPT 的包；其余报文零开销直通。
            let mut pkt = pkt.clone(); // 解密后要改写 command/extra，取得所有权
            let mut enc_meta: Option<bool> = None; // Some(sig_ok)：该消息曾加密
            if pkt.command & opt::ENCRYPTOPT != 0 {
                let cfg = ctx.st.config();
                if cfg.encrypt {
                    let peer_pubs = ctx.st.trust.peer_pubkeys(&key);
                    match crypto::open_message(
                        &ctx.st.trust.own_keypair(),
                        &String::from_utf8_lossy(&pkt.extra),
                        &peer_pubs,
                        pkt.pkt_no,
                    ) {
                        Ok(m) => {
                            // 解包明文已剥掉密封时附加的尾部 \0（crypto::OpenMsg.plain），
                            // 直接换回原扩展部并清掉 ENCRYPTOPT，重构出等价明文报文；
                            // 其余命令标志（READCHECKOPT 等）原样保留，下游按普通
                            // 明文路径处理。
                            let capa_head = String::from_utf8_lossy(&pkt.extra)
                                .split(':')
                                .next()
                                .unwrap_or("")
                                .to_string();
                            let head = String::from_utf8_lossy(&m.plain[..m.plain.len().min(16)])
                                .into_owned();
                            ctx.st.diag(&format!(
                                "dec-msg {from} pkt={} capa={capa_head} len={} sig={} head={head:?}",
                                pkt.pkt_no,
                                m.plain.len(),
                                m.sig_ok
                            ));
                            // 验签失败但解密成功：最常见于对端换过密钥而缓存仍是旧钥
                            // （「有缓存不握手」从不刷新）。触发双向自愈重握手。
                            if !m.sig_ok && !peer_pubs.is_empty() {
                                crypto_rehandshake(ctx, from, &key, "sig=false").await;
                            }
                            pkt.extra = m.plain;
                            pkt.command &= !opt::ENCRYPTOPT;
                            enc_meta = Some(m.sig_ok);
                        }
                        Err(e) => {
                            // 无法解密的报文按垃圾丢弃（对端会重发或回退明文）；
                            // 会话钥解不开 = 对方持我方的旧公钥签发——主动推送新钥
                            // 并索取对方新钥（双向自愈）
                            ctx.st.diag(&format!("decrypt-fail {from}: {e}"));
                            crypto_rehandshake(ctx, from, &key, "decrypt-fail").await;
                            return;
                        }
                    }
                } else {
                    // 加密关闭但收到密文：以占位文本入会话，避免静默丢消息；
                    // 清掉 ENCRYPTOPT 让它走普通明文路径。sig 无法核验 → Some(false)
                    // 占位文案按界面语言（config.lang）取简中/英文
                    let lang = ctx.st.config().lang;
                    pkt.extra = if lang.eq_ignore_ascii_case("en") {
                        "🔒 Cannot decrypt (encryption is off)".as_bytes().to_vec()
                    } else {
                        "🔒 无法解密（加密已关闭）".as_bytes().to_vec()
                    };
                    pkt.command &= !opt::ENCRYPTOPT;
                    enc_meta = Some(false);
                }
            }
            let identity = classic_payload_identity(&pkt);
            match inbound::sendmsg::handle_sendmsg(
                ctx, from, &pkt, &key, enc_meta, &identity, false, None,
            )
            .await
            {
                Ok(_) => {
                    let _ = ack_classic_sendmsg(ctx, from, &key, &pkt).await;
                }
                Err(error) => {
                    ctx.st.diag(&format!(
                        "<- {from} SENDMSG stage=persist pkt={} command={:#010x} 失败：{error}",
                        pkt.pkt_no, pkt.command
                    ));
                }
            }
        }

        pub(crate) async fn handle_sendmsg(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            key: &str,
            enc_meta: Option<bool>,
            identity: &str,
            verified_payload: bool,
            peer_metadata: Option<&ResolvedPeerMetadata>,
        ) -> Result<InRecordOutcome, String> {
            // 广播群发消息（BROADCASTOPT）：统一进「广播」会话（key=__broadcast__），
            // 不回任何确认、不触发不在自动应答（官方 MsgSendMsg 同款门控）
            let is_broadcast = pkt.command & opt::BROADCASTOPT != 0;
            let session_key = if is_broadcast { "255.255.255.255" } else { key };
            let attach = pkt.command & opt::FILEATTACHOPT != 0;
            let files = if attach {
                proto::parse_file_entries(&pkt.extra)
            } else {
                Vec::new()
            };
            let text_end = pkt
                .extra
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(pkt.extra.len());
            let text = proto::decode_for_command(&pkt.extra[..text_end], pkt.command);
            let prior = ctx.st.history.find_in_record(session_key, pkt.pkt_no);
            let prior = prior.filter(|record| {
                let field = if verified_payload {
                    "payload_id"
                } else {
                    "classic_payload_id"
                };
                record.get(field).and_then(Value::as_str) == Some(identity)
            });
            let prior_files: Vec<Value> = prior
                .as_ref()
                .and_then(|record| record.get("files").and_then(Value::as_array).cloned())
                .unwrap_or_default();
            let prior_file = |id: u32| -> Option<Value> {
                prior_files
                    .iter()
                    .find(|file| file.get("id").and_then(Value::as_u64) == Some(id as u64))
                    .cloned()
            };

            let mut auto_ids = Vec::new();
            let mut file_jsons = Vec::new();
            for file in &files {
                let is_dir = file.attr & 0xff == fileattr::DIR;
                let auto =
                    !is_dir && file.size <= 30 * 1024 * 1024 && is_inline_media_name(&file.name);
                let previous = prior_file(file.id);
                let inherited = previous
                    .as_ref()
                    .and_then(|value| value.get("state"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if auto && matches!(inherited.as_deref(), None | Some("pending")) {
                    auto_ids.push(file.id);
                }
                let mut object = json!({
                    "id": file.id,
                    "rid": file.raw_id,
                    "name": file.name,
                    "size": file.size,
                    "mtime": file.mtime,
                    "attr": file.attr,
                    "ext_attrs": file.ext_attrs,
                    "dir_entry": is_dir,
                    "state": inherited.unwrap_or_else(|| if auto { "downloading" } else { "pending" }.into()),
                });
                if let Some(previous) = previous.as_ref() {
                    if previous.get("state").and_then(Value::as_str) == Some("done") {
                        if let Some(path) = previous.get("path") {
                            object["path"] = path.clone();
                        }
                    }
                    if let Some(error) = previous.get("error") {
                        object["error"] = error.clone();
                    }
                }
                file_jsons.push(object);
            }

            let already_read = prior
                .as_ref()
                .and_then(|record| record.get("read").and_then(Value::as_bool))
                .unwrap_or(false);
            let secret = pkt.command & opt::SECRETOPT != 0;
            let password_protected = pkt.command & opt::PASSWORDOPT != 0;
            let prior_unlocked = prior
                .as_ref()
                .and_then(|record| record.get("unlocked").and_then(Value::as_bool))
                .unwrap_or(false);
            // 入站封书/密码锁的「未开封」状态：
            // - 密码锁（PASSWORDOPT）一律保持未开封 —— 必须收件人输口令才能看，
            //   自动打开也不能绕过这道门；
            // - 无密码封书按设置项 `auto_open_secret`（默认开）处理：开启时等价于
            //   收件人一收到就点了「开封」，正文直接上屏、回执随之走常规已读流程；
            //   关闭时保持信封占位、不回 READMSG，由收件人手动开封。
            //   曾经这里写死「一律未开封」，理由是无条件自动开封会让封书在接收端
            //   退化成普通消息；现在这是用户可选的开关，关掉即回到那个语义。
            // 同一 payload 的重投沿用既有开封状态（用户开过的信不必再开一次）。
            let auto_open = secret && !password_protected && ctx.st.config().auto_open_secret;
            let unlocked = prior_unlocked || auto_open;

            // key 是真实发送方 IP，不是广播信箱 key；广播同样复用已知昵称。
            let existing_peer = ctx.st.peers.get(key);
            let metadata_nickname = peer_metadata
                .and_then(|metadata| metadata.nickname.as_deref())
                .filter(|nickname| !nickname.is_empty());
            let metadata_group = peer_metadata
                .and_then(|metadata| metadata.group.as_deref())
                .filter(|group| !group.is_empty());
            let display = metadata_nickname
                .map(str::to_string)
                .or_else(|| {
                    existing_peer
                        .as_ref()
                        .map(|peer| peer.nickname.clone())
                        .filter(|name| !name.is_empty())
                })
                .unwrap_or_else(|| pkt.user.clone());
            let group = metadata_group
                .map(str::to_string)
                .or_else(|| {
                    existing_peer
                        .as_ref()
                        .map(|peer| peer.group.clone())
                        .filter(|group| !group.is_empty())
                })
                .unwrap_or_default();

            let mut record = json!({
                "dir": "in",
                "kind": if files.is_empty() { "text" } else { "file" },
                "text": text,
                "files": file_jsons,
                "ts": now_secs(),
                "pkt": pkt.pkt_no,
                // ip = 本次报文的真实来源地址。单播时会话 key 就等于它，冗余但无害；
                // 广播会话（key=255.255.255.255）没有它就只能显示昵称/主机 —— 界面上
                // 就成了「一个没有 IP 的离线联系人」，而这台机器其实是活的。
                "peer": {"key": session_key, "ip": from.ip().to_string(), "nickname": display, "host": pkt.host, "group": group},
                "need_read": pkt.command & opt::READCHECKOPT != 0,
                "read": already_read,
                "enc": enc_meta.is_some(),
                "sig_ok": enc_meta.unwrap_or(true),
                "secret": secret,
                "locked": password_protected && !unlocked,
                "unlocked": unlocked,
                "broadcast": is_broadcast,
                "key_rotated": is_decrypt_err_autoreply(&text),
            });
            if verified_payload {
                record["payload_id"] = json!(identity);
            } else {
                record["classic_payload_id"] = json!(identity);
            }

            let outcome = ctx
                .st
                .history
                .upsert_in_record_fallible(session_key, &record)
                .map_err(|error| format!("E_PERSIST_FAILED|{error}"))?;
            if outcome == InRecordOutcome::Duplicate {
                return Ok(outcome);
            }

            // 从这里往后持久化已确认成功；UI、自动下载、联系人恢复和自动应答等副作用
            // 一律放在这个边界之后。
            // 去重并持久化之后才处理换钥；重传的旧错误回复不能撤销刚取回的新公钥。
            if !is_broadcast {
                maybe_recover_stale_peer_key(ctx, from, key, &text, &ctx.st.config()).await;
            }
            let was_unhidden = !is_broadcast && ctx.st.history.unhide_contact(key);

            if !is_broadcast {
                let no_add_list = pkt.command & opt::NOADDLISTOPT != 0;
                let metadata_changed = if existing_peer.is_some() {
                    let nickname = metadata_nickname.map(proto::strip_control);
                    let group = metadata_group.map(proto::strip_control);
                    let version = peer_metadata
                        .and_then(|metadata| metadata.client_version.as_deref())
                        .map(proto::strip_control);
                    let absence = peer_metadata
                        .and_then(|metadata| metadata.status)
                        .map(|status| status & opt::ABSENCEOPT != 0);
                    ctx.st
                        .peers
                        .with_peer(key, |existing| {
                            existing.last_seen = now_secs();
                            let mut changed = false;
                            if peer_metadata.is_some() {
                                existing.host = pkt.host.clone();
                                existing.user = pkt.user.clone();
                                if let Some(nickname) = nickname {
                                    changed |= existing.nickname != nickname;
                                    existing.nickname = nickname;
                                }
                                if let Some(group) = group {
                                    changed |= existing.group != group;
                                    existing.group = group;
                                }
                                if let Some(version) = version {
                                    changed |= existing.vs.as_deref() != Some(version.as_str());
                                    existing.vs = Some(version);
                                }
                                if let Some(absence) = absence {
                                    changed |= existing.absence != absence;
                                    existing.absence = absence;
                                }
                            }
                            changed
                        })
                        .unwrap_or(false)
                } else if !no_add_list {
                    let metadata = peer_metadata.cloned().unwrap_or_default();
                    let added = ctx.st.peers.upsert_peer(PeerInfo {
                        key: key.to_string(),
                        ip: from.ip().to_string(),
                        port: from.port(),
                        nickname: metadata
                            .nickname
                            .filter(|nickname| !nickname.is_empty())
                            .unwrap_or_else(|| pkt.user.clone()),
                        group: metadata.group.unwrap_or_default(),
                        host: pkt.host.clone(),
                        user: pkt.user.clone(),
                        last_seen: now_secs(),
                        absence: metadata.status.unwrap_or(0) & opt::ABSENCEOPT != 0,
                        absence_text: None,
                        vs: metadata.client_version,
                        encrypt_announced: enc_meta.is_some(),
                    });
                    added
                } else {
                    false
                };
                if was_unhidden || metadata_changed {
                    ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
                }
            }

            if !is_broadcast && pkt.command & opt::AUTORETOPT == 0 {
                let config = ctx.st.config();
                if config.absence_enabled && !config.absence_text.trim().is_empty() {
                    let utf8 = proto::is_utf8_mode(&config.encoding);
                    let mut reply = proto::Packet::new(
                        cmd::SENDMSG | opt::AUTORETOPT | if utf8 { opt::UTF8OPT } else { 0 },
                    );
                    reply.extra = proto::encode_out(&config.absence_text, &config.encoding);
                    let bytes = reply.encode(&my_user(&config), &my_host());
                    let _ = ctx.sock.send_to(&bytes, from).await;
                    ctx.st
                        .diag(&format!("-> {from} 不在模式自动应答（AUTORETOPT）"));
                }
            }

            // 对端密钥轮换标记：前端据此渲染本地化提示，不再自己判文本（判据在上面的
            // is_decrypt_err_autoreply）。记录是 serde_json::Value、msg 嵌套在 payload 里，
            // 所以加这个字段既不动线上契约也不需要迁移（老记录没有 = 假）。
            if !is_broadcast
                && pkt.command & opt::AUTORETOPT == 0
                && !is_decrypt_err_autoreply(&text)
            {
                ctx.st.history.mark_replied_to(key);
            }
            ctx.st.emit(
                wire::evt::MSG_IN,
                json!({"key": session_key, "msg": record, "resend": false}),
            );

            if !is_broadcast {
                for file in files.iter().filter(|file| auto_ids.contains(&file.id)) {
                    let state = ctx.st.clone();
                    let socket = ctx.sock.clone();
                    let port = ctx.port;
                    let key = key.to_string();
                    let name = file.name.clone();
                    let raw_id = file.raw_id.clone();
                    let id = file.id;
                    let size = file.size;
                    let packet_no = pkt.pkt_no;
                    tokio::spawn(async move {
                        let context = NetCtx {
                            st: state,
                            sock: socket,
                            v6_sock: tokio::sync::Mutex::new(None),
                            port,
                        };
                        if let Err(error) = download_file_task(
                            &context, &key, packet_no, id, &name, &raw_id, size, false,
                        )
                        .await
                        {
                            oim_log!("[auto-dl] {key} #{id} {name}: {error}");
                        }
                    });
                }
            }
            Ok(outcome)
        }
    }
    /// 主机列表协议（GETLIST 请求 / ANSLIST 回包）：请求方与应答方都在这一个 module 里。
    pub(crate) mod roster {
        use super::*;

        pub(crate) async fn get_list(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 对方请求主机列表：官方 ANSLIST 结构（分页续传）
            let cfg = ctx.st.config();
            if !cfg.allow_send_list {
                return;
            }
            let start = String::from_utf8_lossy(&pkt.extra)
                .trim()
                .parse::<usize>()
                .unwrap_or(0);
            let hosts: Vec<proto::HostListEntry> = {
                let peers = ctx.st.peers.snapshot();
                peers
                    .iter()
                    .map(|p| proto::HostListEntry {
                        user: p.user.clone(),
                        host: p.host.clone(),
                        status: cmd::BR_ENTRY | if p.absence { opt::ABSENCEOPT } else { 0 },
                        ip: p.ip.clone(),
                        port: p.port,
                        nick: p.nickname.clone(),
                        group: p.group.clone(),
                    })
                    .collect()
            };
            let (wire, _n) = proto::build_anslist(&hosts, start, 4000, &cfg.encoding);
            let utf8 = proto::is_utf8_mode(&cfg.encoding);
            let mut r = proto::Packet::new(
                cmd::ANSLIST | opt::AUTORETOPT | if utf8 { opt::UTF8OPT } else { 0 },
            );
            r.extra = wire;
            let bytes = r.encode(&my_user(&cfg), &my_host());
            let _ = ctx.sock.send_to(&bytes, from).await;
        }

        pub(crate) async fn ans_list(
            ctx: &NetCtx,
            from: SocketAddr,
            pkt: &proto::Packet,
            _key: &str,
        ) {
            // 主机列表回包：并入用户表；续传索引非 0 则继续取下一批
            let (cont, hosts) = proto::parse_anslist(&pkt.extra, pkt.command);
            let mut changed = false;
            for h in hosts {
                let ip = match h.ip.parse::<IpAddr>() {
                    Ok(ip) => ip,
                    Err(_) => continue,
                };
                if h.status & 0xFF == cmd::BR_EXIT {
                    if ctx.st.peers.remove_peer(ip.to_string().as_str()).is_some() {
                        changed = true;
                    }
                    continue;
                }
                let add = ctx.st.peers.upsert_peer(PeerInfo {
                    key: ip.to_string(),
                    ip: ip.to_string(),
                    port: if h.port == 0 { 2425 } else { h.port },
                    nickname: if h.nick.is_empty() {
                        h.user.clone()
                    } else {
                        h.nick.clone()
                    },
                    group: h.group.clone(),
                    host: h.host.clone(),
                    user: h.user.clone(),
                    last_seen: now_secs(),
                    absence: h.status & opt::ABSENCEOPT != 0,
                    absence_text: None,
                    vs: None,
                    encrypt_announced: h.status & opt::ENCRYPTOPT != 0,
                });
                changed |= add;
            }
            if changed {
                ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
            }
            if cont != 0 {
                let cfg = ctx.st.config();
                let mut r = proto::Packet::new(cmd::GETLIST);
                r.extra = cont.to_string().into_bytes();
                let bytes = r.encode(&my_user(&cfg), &my_host());
                let _ = ctx.sock.send_to(&bytes, from).await;
            }
        }
    }
}

async fn handle_datagram(ctx: &NetCtx, data: &[u8], from: SocketAddr) {
    // 自身回声先过滤（IPDict 与经典解析共用同一口径）
    if from.port() == ctx.port && is_self_ip(ctx, from.ip()) {
        return;
    }
    match parse_ipdict_datagram(data) {
        Ok(Some((dict, padding))) => {
            ctx.st.diag(&format!(
                "<- {from} IP2 stage=datagram len={} padding={}B keys={} pkt=? command=?",
                data.len(),
                padding,
                dict.items.len()
            ));
            if dict.has(ipd::DICT_ENCBODY) {
                handle_encipdict(ctx, &dict, from).await;
            } else {
                handle_dict_datagram(ctx, &dict, from).await;
            }
            return;
        }
        Err(error) => {
            ctx.st.diag(&format!(
                "<- {from} IP2 stage=datagram len={} keys=? pkt=? command=? 拒绝：{error}",
                data.len()
            ));
            return;
        }
        Ok(None) => {}
    }
    let Some(pkt) = proto::parse(data) else {
        return;
    };
    #[cfg(feature = "net_debug")]
    oim_log!(
        "[udp] <- {from} cmd={:#010x} user={:?} extra_len={}",
        pkt.command,
        pkt.user,
        pkt.extra.len()
    );
    // 基本命令取低 8 位（官方规范：所有选项标志位于 bit8 以上）
    let base = pkt.command & 0xFF;
    // 会话身份 = 对端 IP（同 IP 不同源端口是同一台主机，见 upsert_peer 注释）
    let key = from.ip().to_string();

    // SENDMSG 不能只按 (IP, PKT) 做内存去重：同一包号可能承载新的 payload。
    // 它必须先完成解密与 identity 计算，再由持久化历史原子判定 duplicate/conflict。
    if base != cmd::SENDMSG && !ctx.st.mark_seen(from.ip(), pkt.pkt_no) {
        return; // 重复包
    }

    // 线路诊断：记录入站报文摘要（含原始附加数据十六进制，便于定位互通格式差异）
    {
        use std::fmt::Write as _;
        let raw = &pkt.extra[..pkt.extra.len().min(1600)];
        let mut hexs = String::with_capacity(raw.len() * 3);
        for b in raw {
            let _ = write!(hexs, "{b:02x} ");
        }
        ctx.st.diag(&format!(
            "<- {from} cmd={:#010x} len={} user={:?} host={:?} extra[0..{}]={hexs}",
            pkt.command,
            data.len(),
            pkt.user,
            pkt.host,
            raw.len()
        ));
    }

    match base {
        cmd::BR_ENTRY => inbound::entry::br_entry(ctx, from, &pkt, &key).await,
        cmd::ANSENTRY | cmd::BR_ABSENCE => {
            inbound::ansentry::ans_entry(ctx, from, &pkt, &key).await
        }
        cmd::BR_EXIT => inbound::exit::br_exit(ctx, from, &pkt, &key).await,
        cmd::RECVMSG => inbound::ack::recvmsg(ctx, from, &pkt, &key).await,
        cmd::SENDMSG => inbound::sendmsg::send_msg(ctx, from, &pkt, &key).await,
        cmd::READMSG => inbound::ack::readmsg(ctx, from, &pkt, &key).await,
        cmd::DELMSG => inbound::ack::delmsg(ctx, from, &pkt, &key).await,
        cmd::ANSREADMSG => inbound::ack::ansreadmsg(ctx, from, &pkt, &key).await,
        cmd::GETABSENCEINFO => inbound::ack::get_absence_info(ctx, from, &pkt, &key).await,
        cmd::SENDABSENCEINFO => inbound::ack::send_absence_info(ctx, from, &pkt, &key).await,
        cmd::BR_ISGETLIST => inbound::ack::br_isgetlist(ctx, from, &pkt, &key).await,
        cmd::OKGETLIST => inbound::ack::okgetlist(ctx, from, &pkt, &key).await,
        cmd::GETLIST => inbound::roster::get_list(ctx, from, &pkt, &key).await,
        cmd::ANSLIST => inbound::roster::ans_list(ctx, from, &pkt, &key).await,
        cmd::ANSLIST_DICT => inbound::ack::anslist_dict(ctx, from, &pkt, &key).await,
        cmd::AGENT_REQ | cmd::AGENT_PROXYREQ => {
            inbound::ack::agent_req(ctx, from, &pkt, &key).await
        }
        cmd::AGENT_ANSREQ => inbound::ack::agent_ansreq(ctx, from, &pkt, &key).await,
        cmd::AGENT_PACKET => inbound::ack::agent_packet(ctx, from, &pkt, &key).await,
        cmd::GETINFO => inbound::ack::getinfo(ctx, from, &pkt, &key).await,
        cmd::GETPUBKEY => inbound::ack::getpubkey(ctx, from, &pkt, &key).await,
        cmd::ANSPUBKEY => inbound::ack::anspubkey(ctx, from, &pkt, &key).await,
        cmd::RELEASEFILES => inbound::ack::releasefiles(ctx, from, &pkt, &key).await,
        _ => {}
    }
}

fn sha256_identity(prefix: &[u8], parts: &[&[u8]]) -> String {
    use sha2::{Digest, Sha256};

    let mut digest = Sha256::new();
    digest.update(prefix);
    for part in parts {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    let bytes = digest.finalize();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

/// Remove only the complete footer emitted by `flush_pending_for`. A marker in
/// normal message content is not transport metadata and must stay in the hash.
fn strip_official_delayed_suffix(body: &[u8]) -> &[u8] {
    const PREFIX: &[u8] = b"\n----\n(IPMsg Delayed Send: ";

    let Some(without_close) = body.strip_suffix(b" )") else {
        return body;
    };
    let Some(start) = without_close
        .windows(PREFIX.len())
        .rposition(|window| window == PREFIX)
    else {
        return body;
    };
    let timestamp = &without_close[start + PREFIX.len()..];
    if timestamp.is_empty()
        || timestamp
            .iter()
            .any(|byte| matches!(*byte, b'\r' | b'\n' | b')'))
    {
        return body;
    }
    &body[..start]
}

fn push_classic_identity_field(encoded: &mut Vec<u8>, domain: &[u8], value: &[u8]) {
    encoded.extend_from_slice(&(domain.len() as u64).to_be_bytes());
    encoded.extend_from_slice(domain);
    encoded.extend_from_slice(&(value.len() as u64).to_be_bytes());
    encoded.extend_from_slice(value);
}

/// 经典报文的稳定 identity。延迟发送尾注属于传输元数据，计算时剔除；正文与
/// 文件元数据仍参与摘要。
fn classic_payload_identity(pkt: &proto::Packet) -> String {
    let text_end = pkt
        .extra
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(pkt.extra.len());
    let text = strip_official_delayed_suffix(&pkt.extra[..text_end]);

    // SENDCHECK/RETRY/ENCRYPT describe delivery mechanics, not the delivered
    // payload. Every other known or future bit remains identity-bearing so a
    // semantic flag cannot accidentally inherit state from another message.
    let semantic_command = pkt.command & !(opt::SENDCHECKOPT | opt::RETRYOPT | opt::ENCRYPTOPT);
    let mut encoded = Vec::new();
    push_classic_identity_field(
        &mut encoded,
        b"semantic-command",
        &semantic_command.to_be_bytes(),
    );
    push_classic_identity_field(&mut encoded, b"user", pkt.user.as_bytes());
    push_classic_identity_field(&mut encoded, b"host", pkt.host.as_bytes());
    push_classic_identity_field(&mut encoded, b"body", text);

    let files = if pkt.command & opt::FILEATTACHOPT != 0 {
        proto::parse_file_entries(&pkt.extra)
    } else {
        Vec::new()
    };
    push_classic_identity_field(
        &mut encoded,
        b"file-count",
        &(files.len() as u64).to_be_bytes(),
    );
    for (file_index, file) in files.iter().enumerate() {
        push_classic_identity_field(
            &mut encoded,
            b"file-index",
            &(file_index as u64).to_be_bytes(),
        );
        push_classic_identity_field(&mut encoded, b"file-id", &file.id.to_be_bytes());
        push_classic_identity_field(&mut encoded, b"file-raw-id", file.raw_id.as_bytes());
        push_classic_identity_field(&mut encoded, b"file-name", file.name.as_bytes());
        push_classic_identity_field(&mut encoded, b"file-size", &file.size.to_be_bytes());
        push_classic_identity_field(&mut encoded, b"file-mtime", &file.mtime.to_be_bytes());
        push_classic_identity_field(&mut encoded, b"file-attr", &file.attr.to_be_bytes());
        push_classic_identity_field(
            &mut encoded,
            b"ext-count",
            &(file.ext_attrs.len() as u64).to_be_bytes(),
        );
        for (ext_index, (key, value)) in file.ext_attrs.iter().enumerate() {
            push_classic_identity_field(
                &mut encoded,
                b"ext-index",
                &(ext_index as u64).to_be_bytes(),
            );
            push_classic_identity_field(&mut encoded, b"ext-key", &key.to_be_bytes());
            push_classic_identity_field(&mut encoded, b"ext-value", value.as_bytes());
        }
    }
    sha256_identity(b"classic-v2", &[&encoded])
}

fn verified_ipdict_payload_identity(inner: &crate::ipdict::Dict) -> String {
    sha256_identity(b"verified-ipdict-v1", &[&inner.pack()])
}

/* ================= 剪贴板图片 ================= */

/// 把剪贴板图片（base64）落盘到数据目录下的缓存目录，返回可发送的路径。
///
/// 按官方「粘贴图片」的命名约定 `ipmsgclip_s_<id>_<pos>.png` 落盘：
/// 发送时公告带 FILE_CLIPBOARD(0x20)+CLIPBOARDPOS（见 send_clipboard_image），
/// 官方对端据 attr 内嵌显示（share.cpp 同款格式）；本端接收方向本就兼容。
pub fn stage_clipboard_image(
    data_dir: &std::path::Path,
    b64: &str,
    mime: &str,
) -> Result<PathBuf, String> {
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/webp" => "webp",
        other => return Err(format!("E_IMAGE_UNSUPPORTED|{other}")),
    };
    let id = FILE_ID_SEQ.fetch_add(1, Ordering::Relaxed).max(1);
    stage_blob(
        data_dir,
        "剪贴板图片",
        &format!("ipmsgclip_s_{id}_0.{ext}"),
        b64,
        32 * 1024 * 1024,
    )
}

/// 把剪贴板里"只有内容没有路径"的文件落盘后再发送。
///
/// Windows 资源管理器复制的文件粘贴进来时，webview 只给得到文件名与内容，
/// 拿不到原始路径，只能先写进缓存目录再按普通附件公告。
pub fn stage_clipboard_file(
    data_dir: &std::path::Path,
    name: &str,
    b64: &str,
) -> Result<PathBuf, String> {
    // 文件名只取最后一段并清洗，杜绝 ../ 之类的路径穿越
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .replace(':', "_");
    let base = base.trim();
    let safe = if base.is_empty() || base.trim_matches('.').is_empty() {
        format!("粘贴文件_{}", clipboard_stamp())
    } else {
        base.to_string()
    };
    stage_blob(data_dir, "剪贴板文件", &safe, b64, 256 * 1024 * 1024)
}

/// 落盘一份 base64 内容到数据目录下的缓存目录，返回可发送的路径
fn stage_blob(
    data_dir: &std::path::Path,
    sub_dir: &str,
    file_name: &str,
    b64: &str,
    max_bytes: usize,
) -> Result<PathBuf, String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| format!("剪贴板数据无法解码: {e}"))?;
    if bytes.is_empty() {
        return Err("剪贴板内容为空".into());
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "内容超过 {}MB，请改用拖放或「发送文件」",
            max_bytes / 1024 / 1024
        ));
    }

    // 发出的内容要一直可读（对端可能延后来取），只清理 7 天前的旧缓存
    let dir = data_dir.join(sub_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建缓存目录失败: {e}"))?;
    prune_clipboard_cache(&dir);

    // 同名/同秒多次粘贴也不能互相覆盖
    let path = unique_path(&dir.join(file_name));
    std::fs::write(&path, &bytes).map_err(|e| format!("写入缓存失败: {e}"))?;
    Ok(path)
}

/// 缓存文件名时间戳 yyyymmdd-hhmmss（UTC，避免引入日期库依赖）
fn clipboard_stamp() -> String {
    let secs = now_secs();
    let tod = secs % 86_400;
    // 民用历法换算（Howard Hinnant 的 civil_from_days）
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// 清理 7 天前的剪贴板缓存图片
fn prune_clipboard_cache(dir: &std::path::Path) {
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(7 * 86_400);
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if e.metadata()
            .and_then(|m| m.modified())
            .map(|t| t < cutoff)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// 常见图片/WebM 扩展名判断（用于聊天内联预览与自动接收，调用方仍限制体积）
fn is_inline_media_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".bmp", ".webp", ".webm"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/* ================= 出站消息 ================= */

/// 校验本地路径并生成公告条目（不登记文件槽，id 由调用方分配）。
/// 目录体积递归计算（仅供展示与进度分母）；直发、离线入队共用。
fn stat_file_entries(paths: &[String]) -> Result<Vec<proto::FileEntry>, String> {
    let mut entries = Vec::with_capacity(paths.len());
    for p in paths.iter() {
        let path = PathBuf::from(p);
        let meta = std::fs::metadata(&path)
            .map_err(|e| format!("无法读取文件 {}: {e}", path.display()))?;
        let is_dir = meta.is_dir();
        if !meta.is_file() && !is_dir {
            return Err(format!("不支持的文件类型：{}", path.display()));
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // 目录公告体积 = 递归总字节数（仅供对端展示进度，实际以流内容为准）
        let size = if is_dir {
            dir_total_size(&path)
        } else {
            meta.len()
        };
        entries.push(proto::FileEntry {
            id: 0, // 调用方分配
            raw_id: String::new(),
            name,
            size,
            mtime,
            attr: if is_dir {
                fileattr::DIR
            } else {
                fileattr::REGULAR
            },
            ext_attrs: vec![],
        });
    }
    Ok(entries)
}

/// 把一条附件条目改写成官方「粘贴图片」形态：低 8 位**整个替换**为
/// `IPMSG_FILE_CLIPBOARD(0x20)`，并带上 `CLIPBOARDPOS=位置` 扩展段。
///
/// 官方 5.8.6 实测样本是 `id:ipmsgclip_s_<id>_<pos>.png:size:mtime:20:8=0:` ——
/// attr 恰好等于 0x20，**没有 REGULAR(0x01) 位**。官方客户端按低 8 位的
/// 文件类型值判定（`GET_FILE_TYPE(attr)` 与类型常量比较），`0x21` 不等于
/// 0x20，于是它把图片当普通文件走下载流程：对端只看到一条空消息 + 一个文件，
/// 图片不会内嵌显示（2026-09 真机实测：官方 Windows 客户端收到的正是「文件」）。
/// 因此这里必须替换而不是按位或。
fn stamp_clipboard_entry(e: &mut proto::FileEntry, pos: u32) {
    e.attr = (e.attr & !0xFF) | fileattr::CLIPBOARD;
    e.ext_attrs = vec![(proto::extattr::CLIPBOARDPOS, pos.to_string())];
}

/// 校验路径、分配文件 ID 并登记文件槽（直发与离线重投共用，必须在发包前完成，
/// 对端可能立刻来取）。返回公告条目与已登记槽位（UDP 发送失败时回滚用）。
/// `utf8`：公告是否按 UTF-8 发出（对端取文件请求与目录流文件名的编码依据）。
fn register_offer_files(
    ctx: &NetCtx,
    pkt_no: u32,
    paths: &[String],
) -> Result<(Vec<proto::FileEntry>, Vec<(u32, u32)>), String> {
    let stats = stat_file_entries(paths)?;
    ctx.st.transfer.prune_offered();
    let mut entries = Vec::with_capacity(stats.len());
    let mut inserted = Vec::with_capacity(stats.len());
    for (s, p) in stats.iter().zip(paths.iter()) {
        let id = FILE_ID_SEQ.fetch_add(1, Ordering::Relaxed).max(1);
        let mut e = s.clone();
        e.id = id;
        ctx.st.transfer.offer_slot(
            pkt_no,
            id,
            OfferedFile {
                path: PathBuf::from(p),
                size: e.size,
                is_dir: e.attr & 0xFF == fileattr::DIR,
                ts: now_secs(),
            },
        );
        entries.push(e);
        inserted.push((pkt_no, id));
    }
    Ok((entries, inserted))
}

/// 对方离线时组装本地记录并入待投递队列（文本/附件通用）。
/// 附件路径此刻校验存在性；文件槽与公告 ID 在重投时登记分配。
fn offline_enqueue_record(
    ctx: &NetCtx,
    key: &str,
    pkt_no: u32,
    ts: u64,
    text: &str,
    paths: &[String],
    flags: MsgFlags,
) -> Result<serde_json::Value, String> {
    let mut entries = Vec::new();
    if !paths.is_empty() {
        let stats = stat_file_entries(paths)?;
        for mut e in stats {
            e.id = FILE_ID_SEQ.fetch_add(1, Ordering::Relaxed).max(1);
            entries.push(e);
        }
    }
    if ctx.st.outbox.enqueue_pending(PendingOut {
        require_encryption: ctx.st.config().encrypt && ctx.st.trust.peer_pubkey(key).is_some(),
        attempts: 0,
        last_sent: 0,
        entries: entries.clone(),
        key: key.to_string(),
        pkt: pkt_no,
        text: text.to_string(),
        ts,
        paths: paths.to_vec(),
        secret: flags.secret,
        password: flags.password,
    }) {
        ctx.st.diag(&format!(
            "-> {key} 离线消息入队 pkt={pkt_no}（附件 {} 项）",
            paths.len()
        ));
    }
    let kind = if entries.is_empty() { "text" } else { "file" };
    let rec = json!({
        "dir": "out",
        "kind": kind,
        "text": text,
        "files": entries.iter().zip(paths.iter()).map(|(e, p)| json!({
            "id": e.id, "name": e.name, "size": e.size, "path": p, "state": "queued",
            "dir_entry": e.attr & 0xFF == fileattr::DIR,
        })).collect::<Vec<_>>(),
        "pkt": pkt_no,
        "ts": ts,
        "peer": {"key": key, "nickname": "", "host": "", "group": ""},
        // 文件消息不请求已读回执（与直发一致）；文本保留回执
        "rcpt": entries.is_empty(),
        "read": false,
        // 送达/已读由重投后的回执回填（见 mark_out_delivered / mark_out_read）
        "delivered": false,
        "queued": true,
        // 入队时必然明文暂存；实际是否加密由重投时的 flush_pending_for 决定
        "enc": false, "sig_ok": true,
        // 封书/密码锁语义随消息一起等待重投（否则界面上也看不出是封书）
        "secret": flags.secret,
        "locked": flags.password,
    });
    ctx.st.history.log_record(key, &rec);
    Ok(rec)
}

/// 发送文本/附件消息（加密模式长文本自动分段）。
///
/// 密封报文有明文预算上限（3400B，见 crypto::MAX_PLAIN_FOR_SEAL）：单条
/// 消息超出时不再整体失败，而是按字符边界切成多段、逐段独立发送（各自
/// 包号/已读回执/气泡）。
/// - 纯文本：每段 ≤ CHUNK_PLAIN_BUDGET；
/// - 带附件：首段文本预算再扣掉文件条目段（attachment_text_budget），
///   附件只挂在首段，其余段纯文本。
/// 只在「加密开关开启 + 已缓存对方公钥」时切分——此时 `send_message`
/// 必然走密封路径、存在预算约束；其余情况保持单条原样。
/// 返回每条发送记录组成的数组（未分段时长度为 1），调用方（send_text /
/// send_files / send_clipboard_image 命令）原样透传给前端逐条上屏。
pub async fn send_message_multi(
    ctx: &NetCtx,
    key: &str,
    text: &str,
    paths: Vec<String>,
) -> Result<Vec<Value>, String> {
    let cfg = ctx.st.config();
    // 与 send_message 的出站加密决策一致：encrypt 开启且已缓存对端公钥才会密封
    let will_seal = cfg.encrypt && ctx.st.trust.peer_pubkey(key).is_some();
    let parts: Vec<String> = if !will_seal {
        vec![text.to_string()]
    } else if paths.is_empty() {
        split_text_for_seal(text, &cfg.encoding).unwrap_or_else(|| vec![text.to_string()])
    } else {
        // 附件公告：条目段也占密封预算；先校验路径并据条目开销算出文本预算，
        // 再按预算切分（首段带附件）。预算地板 64B：条目过大时退化为
        // 「首段仅 64B 文本 + 附件」，避免无意义的一堆纯文本段。
        let stats = stat_file_entries(&paths)?;
        let budget = attachment_text_budget(&stats, &cfg.encoding).max(64);
        let all = chunk_by_budget(text, &cfg.encoding, budget);
        // 首段装得下全部文本就不拆（与纯文本路径一致：单条发出）
        if all.len() <= 1 {
            vec![text.to_string()]
        } else {
            all
        }
    };

    let mut recs = Vec::with_capacity(parts.len());
    for (i, part) in parts.iter().enumerate() {
        let p = if i == 0 { paths.clone() } else { vec![] };
        recs.push(send_message_opts(ctx, key, part, p, MsgSendOpts::default()).await?);
    }
    Ok(recs)
}

/// 带机密/群发标志的发送（前端封书/密码/群发按钮走这里；各段逐条上屏）
pub async fn send_message_multi_opts(
    ctx: &NetCtx,
    key: &str,
    text: &str,
    paths: Vec<String>,
    opts: MsgSendOpts,
) -> Result<Vec<Value>, String> {
    let cfg = ctx.st.config();
    // 与 send_message 的出站加密决策一致：encrypt 开启且已缓存对方公钥才会密封
    let will_seal = cfg.encrypt && ctx.st.trust.peer_pubkey(key).is_some();
    let parts: Vec<String> = if !will_seal {
        vec![text.to_string()]
    } else if paths.is_empty() {
        split_text_for_seal(text, &cfg.encoding).unwrap_or_else(|| vec![text.to_string()])
    } else {
        // 附件公告：条目段也占密封预算；先校验路径并据条目开销算出文本预算，
        // 再按预算切分（首段带附件）。预算地板 64B：条目过大时退化为
        // 「首段仅 64B 文本 + 附件」，避免无意义的一堆纯文本段。
        let stats = stat_file_entries(&paths)?;
        let budget = attachment_text_budget(&stats, &cfg.encoding).max(64);
        let all = chunk_by_budget(text, &cfg.encoding, budget);
        // 首段装得下全部文本就不拆（与纯文本路径一致：单条发出）
        if all.len() <= 1 {
            vec![text.to_string()]
        } else {
            all
        }
    };

    let mut recs = Vec::with_capacity(parts.len());
    for (i, part) in parts.iter().enumerate() {
        let p = if i == 0 { paths.clone() } else { vec![] };
        recs.push(send_message_opts(ctx, key, part, p, opts).await?);
    }
    Ok(recs)
}

/// 发送选项（机密性/群发标志；均由前端按钮决定）
#[derive(Clone, Copy, Debug, Default)]
pub struct MsgSendOpts {
    /// 封书（SECRETOPT|READCHECKOPT = SECRETEXOPT，官方 senddlg 同款）
    pub secret: bool,
    /// 密码锁（PASSWORDOPT；仅本机启用密码功能时生效）
    pub password: bool,
    /// 剪贴板贴图插入位置（官方「粘贴图片」语义）：设置后公告首条附件
    /// 带 FILE_CLIPBOARD(0x20) 属性与 CLIPBOARDPOS 扩展段，官方对端内嵌显示
    pub clip_pos: Option<u32>,
}

/// 一条出站消息**实际生效**的机密标志（含「本机密码功能是否开启」的判定）。
///
/// 与 [`MsgSendOpts`] 的区别：那是前端按钮的瞬时状态，这里是「这条消息究竟
/// 以什么身份发出去了」。送达重发与离线重投必须原样复用，否则封书会在几秒
/// 后（或对方上线后）被静默降级成普通消息，密码锁更是直接失效。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MsgFlags {
    pub secret: bool,
    pub password: bool,
}

/// 发送文本/文件消息。paths 为空则纯文本。
pub async fn send_message(
    ctx: &NetCtx,
    key: &str,
    text: &str,
    paths: Vec<String>,
) -> Result<serde_json::Value, String> {
    send_message_opts(ctx, key, text, paths, MsgSendOpts::default()).await
}

pub async fn send_message_opts(
    ctx: &NetCtx,
    key: &str,
    text: &str,
    paths: Vec<String>,
    opts: MsgSendOpts,
) -> Result<serde_json::Value, String> {
    let cfg = ctx.st.config();
    let pkt_no = proto::next_packet_no();
    let ts = now_secs();
    // 本次实际生效的机密标志：密码锁还要看本机密码功能是否开启
    let flags = MsgFlags {
        secret: opts.secret,
        password: opts.password && cfg.password_use,
    };

    let peer = ctx.st.peers.get(key);
    let Some(peer) = peer else {
        // 对方不在线：文本与附件都进待投递队列（官方 IPMsg 语义，上线后自动
        // 重投，以原包号发送并带延迟尾注）。队列保留路径与公告条目，
        // 重投复用原文件 ID 并重新登记槽位（flush_pending_for）。
        return offline_enqueue_record(ctx, key, pkt_no, ts, text, &paths, flags);
    };
    let target = peer_addr(&peer).ok_or("无效的对方地址")?;

    // UTF-8 编码模式决定公告字节序与取文件请求标志（官方 §3-9）
    let utf8 = proto::is_utf8_mode(&cfg.encoding);

    // 注册文件槽必须在发包前完成（对端可能立刻来取）
    let (mut entries, inserted) = if paths.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        register_offer_files(ctx, pkt_no, &paths)?
    };
    // 官方「粘贴图片」公告格式：首条附件 attr=FILE_CLIPBOARD(0x20) +
    // CLIPBOARDPOS=插入位置 扩展段（官方 share.cpp EncodeMsg 同款）
    if let Some(pos) = opts.clip_pos {
        if let Some(e) = entries.first_mut() {
            stamp_clipboard_entry(e, pos);
        }
    }

    let mut extra = proto::encode_out(text, &cfg.encoding);
    if !entries.is_empty() {
        extra.push(0);
        let joined: Vec<String> = entries.iter().map(|e| e.serialize(&cfg.encoding)).collect();
        extra.extend_from_slice(joined.join("\u{7}").as_bytes());
        // 与真实客户端样本一致：公告末尾保留一个尾部 \a 分隔符
        extra.push(0x07);
    }

    let peer_key = if cfg.encrypt {
        ctx.st.trust.peer_pubkey(key)
    } else {
        None
    };
    if cfg.encrypt && peer_key.is_none() && ctx.st.outbox.requires_encryption(key) {
        for slot in &inserted {
            ctx.st.transfer.release_slot(slot.0, slot.1);
        }
        return Err("对端公钥正在刷新，请稍后重发".into());
    }

    // 出站加密决策（spec §5/§6）：开关开启且已缓存对方公钥 → 密封完整扩展部
    // （含尾部 \0）。seal_message 内置 UDP 上限保护，超限错误直接抛给前端分段。
    // 尚无缓存且对方未被标明文 → 本次仍明文发送，同时后台触发 GETPUBKEY
    // （发出即返回、不等应答），对方上线后预握手通常已完成，下条消息自然加密。
    // 探测不是无限的：retire_probe_budget 在第 PLAIN_PROBE_BUDGET 次探测后
    // 的首次评估时把对端标记为明文（spec §5「已标记无能力」），此后静默明文、
    // 不再对每个不支持加密的客户端永远反复 GETPUBKEY。
    let mut enc = false;
    let mut wire_extra = extra.clone();
    if cfg.encrypt {
        if let Some(pubk) = peer_key {
            // 现场诊断（2026-08 官方客户端互通排查）：出站加密前落盘实际
            // 公告明文（含分隔与尾部 \0），用于与官方规范逐字节比对
            let plain = plain_payload(&extra);
            let plain_dbg: String = plain
                .iter()
                .map(|&b| {
                    if b == 0 {
                        '·'.to_string()
                    } else if b == 7 {
                        "\\a".to_string()
                    } else {
                        (b as char).to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("");
            ctx.st.diag(&format!(
                "send-plain {key} enc len={} body={plain_dbg}",
                plain.len()
            ));
            match crypto::seal_message(&pubk, &ctx.st.trust.own_keypair(), &plain) {
                Ok(sealed) => {
                    wire_extra = sealed.into_bytes();
                    enc = true;
                }
                Err(e) => return Err(e), // 「消息过长…」等直接抛给前端
            }
        } else if ctx.st.trust.retire_probe_budget(key) {
            // 预算用尽：内部恰在阈值穿越点 mark_peer_plain 一次，本条起走明文
        } else {
            send_getpubkey(ctx, target, &cfg).await;
        }
    }

    // SENDCHECKOPT（送达确认）与 READCHECKOPT（已读回执）是两件事：
    // - SENDCHECKOPT（送达确认，对端收到即回 RECVMSG）：所有消息都要。附件公告
    //   同样只有一次 UDP 投递机会，不带它就没有任何丢包检测手段——公告丢掉时
    //   对端连气泡都没有，只能靠人手再发一次（文本一直有重发兜底，附件原先没有）。
    //   带上它以后未确认的公告会按 4s 重发同一包号（官方 §4-12）。
    // - READCHECKOPT（已读回执）：仍只给纯文本。界面上的「已读/未读」标签只对
    //   文本有意义，附件保持既有语义（不在气泡上加标签）。
    let want_read = entries.is_empty();

    let command = cmd::SENDMSG
        // 官方默认语义：在线消息带 SENDCHECKOPT，未确认超时重发（§4-12）
        | opt::SENDCHECKOPT
        | if want_read { opt::READCHECKOPT } else { 0 }
        | if entries.is_empty() { 0 } else { opt::FILEATTACHOPT }
        | if utf8 { opt::UTF8OPT } else { 0 }
        // 封书 = SECRET|READCHECK（官方 SECRETEXOPT）；密码锁 = PASSWORDOPT
        | if flags.secret { opt::SECRETEXOPT } else { 0 }
        | if flags.password { opt::PASSWORDOPT } else { 0 }
        // 加密公告必须带 ENCEXTMSGOPT：官方解密后只在此位下拆分附件段（spec §5），
        // 缺位则对面只见文字、文件条目丢失（2026-08-26 官方客户端实测）
        | if enc && !entries.is_empty() { opt::ENCEXTMSGOPT } else { 0 }
        | if enc { opt::ENCRYPTOPT } else { 0 };
    let mut pkt = proto::Packet::new(command).with_pkt_no(pkt_no);
    pkt.extra = wire_extra;
    let bytes = pkt.encode(&my_user(&cfg), &my_host());

    // 线路诊断：记录我方出站公告原始字节（与 diag.log 入站样本对照用）
    {
        use std::fmt::Write as _;
        let raw = &pkt.extra[..pkt.extra.len().min(1600)];
        let mut hexs = String::with_capacity(raw.len() * 3);
        for b in raw {
            let _ = write!(hexs, "{b:02x} ");
        }
        ctx.st.diag(&format!(
            "-> {target} cmd={command:#010x} len={} extra[0..{}]={hexs}",
            bytes.len(),
            raw.len()
        ));
    }

    // 出站投递：中继会话（relay_agent 命中）或配置了代理时，把完整报文包成
    // AGENT_PACKET 发给代理，由代理转发；
    // 否则直发目标。
    let origin_ip: IpAddr = ctx
        .sock
        .local_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let inner_ip: IpAddr = peer.ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let (wire, send_to) = match ctx.st.relay.relay_agent(key) {
        Some(agent) => (
            wrap_agent_packet(&cfg, &inner_ip, &origin_ip, &bytes),
            agent,
        ),
        None => match parse_agent_addr(&cfg.agent_addr) {
            Some(agent) => (
                wrap_agent_packet(&cfg, &inner_ip, &origin_ip, &bytes),
                agent,
            ),
            None => (bytes.clone(), target),
        },
    };
    if let Err(e) = ctx.sock.send_to(&wire, send_to).await {
        // 发送失败：回滚文件槽
        for k in &inserted {
            ctx.st.transfer.release_slot(k.0, k.1);
        }
        return Err(format!("UDP 发送失败: {e}"));
    }
    let kind = if entries.is_empty() { "text" } else { "file" };
    let rec = json!({
        "dir": "out",
        "kind": kind,
        "text": text,
        "files": entries.iter().zip(paths.iter()).map(|(e, p)| json!({
            "id": e.id, "name": e.name, "size": e.size, "path": p, "state": "sent",
            "dir_entry": e.attr & 0xFF == fileattr::DIR,
        })).collect::<Vec<_>>(),
        "ts": ts,
        "pkt": pkt_no,
        "peer": {"key": peer.key, "nickname": peer.nickname, "host": peer.host, "group": peer.group},
        "rcpt": want_read,
        "read": false,
        // 送达确认（RECVMSG）落成的中间态：官方客户端下气泡会从「未读」翻到
        // 「已送达」而不再等一个永远不会来的 READMSG（见 state::mark_out_delivered）
        "delivered": false,
        // 本次实际是否加密发出；我方发出的消息签名恒可核验
        "enc": enc, "sig_ok": true,
        "secret": flags.secret,
        "locked": flags.password,
    });
    ctx.st.history.log_record(key, &rec);

    // 在线消息登记送达重发（官方 §4-12）：无 RECVMSG 时按 4s 间隔重发同一包号，
    // 累计 RETRY_MAX 次放弃。附件与纯文本一视同仁：公告丢包、对端换钥解密失败
    // 都能在下一轮重发自愈（重发会重新登记文件槽、按当前公钥重新密封）。
    ctx.st.outbox.enqueue_retry(RetryOut {
        require_encryption: enc,
        key: key.to_string(),
        pkt: pkt_no,
        text: text.to_string(),
        paths,
        entries,
        secret: flags.secret,
        password: flags.password,
        ts,
        attempts: 0,
    });
    Ok(rec)
}

/* ================= 已读回执 ================= */

/// 解析 READMSG 来源对应的会话 key：会话身份即 IP，在线表里查得到就返回
fn resolve_session_key(ctx: &NetCtx, ip: IpAddr) -> Option<String> {
    let key = ip.to_string();
    if ctx.st.peers.contains(&key) {
        Some(key)
    } else {
        None
    }
}

/// 标记入站消息为已读，并对要求回执的消息向对端发送 READMSG。
/// 返回成功发出的回执数（对方离线时本地仍然标记为已读）。
pub async fn mark_read_and_receipt(ctx: &NetCtx, key: &str, pkts: &[u32]) -> Result<usize, String> {
    if pkts.is_empty() {
        return Ok(0);
    }
    // 只对「要求回执且历史里仍未读」的消息发回执：前端可能因窗口焦点变化
    // 反复请求，对端的重发副本也会再次触发，这里做最后一道去重
    let todo = ctx.st.history.pending_receipts(key, pkts);
    ctx.st.history.mark_in_read(key, pkts);
    if todo.is_empty() {
        return Ok(0);
    }
    let pkts = &todo[..];

    let peer = ctx.st.peers.get(key);
    let Some(peer) = peer else {
        return Ok(0); // 对方不在线：仅本地标记
    };
    let Some(target) = peer_addr(&peer) else {
        return Ok(0);
    };

    let cfg = ctx.st.config();
    let mut sent = 0;
    for p in pkts {
        let mut r = proto::Packet::new(cmd::READMSG | opt::AUTORETOPT);
        r.extra = p.to_string().into_bytes();
        let bytes = r.encode(&my_user(&cfg), &my_host());
        if ctx.sock.send_to(&bytes, target).await.is_ok() {
            sent += 1;
        }
    }
    Ok(sent)
}

/* ================= 撤回 / 广播 / 群发 / 开封解锁 / 不在信息 ================= */

/// 撤回我方发出的某条消息（DELMSG，官方封书破弃语义的扩展用途）。
///
/// 能撤回什么：我方发出的、任何类型（文本 / 文件 / 图片 / 贴图 / 表情 / 文件夹）
/// 且未撤回的消息。附件消息额外做两件事，让它「真的取不到」：
///
/// 1. 先撤销**本机**的附件槽（`release_packets`）—— 对端之后再来 GETFILEDATA
///    就查不到槽，连接直接断开、零字节；
/// 2. 再给对端发 RELEASEFILES(原包号)：告诉对方这几个槽不会再有数据，
///    别再排队/续传（收端 releasefiles 按包号释放槽，正是给这种场景留的入口）；
/// 3. 最后才发 DELMSG，让对端把气泡换成「对方撤回了一条消息」。
///
/// 顺序是刻意的：先撤槽、后通知。反过来（先 DELMSG）会给对端留一个时间窗，
/// 在收到撤回之前抢先把文件取走。
///
/// **撤不回什么**（协议事实，别在界面上承诺）：已经下载到对端的文件收不回来，
/// 对端从本地复制/转存/截图的内容也收不回来。DELMSG 只是一个「请把这条标记为
/// 已撤回」的礼貌通知，官方客户端甚至可以忽略它。详见 docs/adr/0010。
///
/// 广播信箱不支持撤回：一次发给多人，DELMSG 只能逐个会话发，广播地址上也没有
/// 会话可回执，所以直接拒绝而不是「看起来成功、其实一个人都没撤回」。
pub async fn recall_message(ctx: &NetCtx, key: &str, pkt: u32) -> Result<(), String> {
    // 只允许撤回我方发出的消息（对端的消息要由对端自己撤回）
    let rec = ctx.st.history.find_history_any(key, pkt);
    let Some(rec) = rec else {
        return Err("E_RECALL_NOT_FOUND|找不到该消息".into());
    };
    if rec.get("dir").and_then(|v| v.as_str()) != Some("out") {
        return Err("E_RECALL_NOT_MINE|只能撤回自己发出的消息".into());
    }
    // 广播：一次发给多人，没有单一对端可发 DELMSG/RELEASEFILES，撤回语义不成立
    if key == crate::state::BROADCAST_SESSION_KEY || rec["broadcast"].as_bool() == Some(true) {
        return Err("E_RECALL_BROADCAST|广播消息不支持撤回（一次发给多人，无法逐一通知）".into());
    }
    // 附件消息（文件/图片/贴图/表情/文件夹）落库的 kind 统一是 "file"
    let is_file = rec.get("kind").and_then(|v| v.as_str()) == Some("file");
    let target = ctx.st.peers.get(key).and_then(|peer| peer_addr(&peer));

    // 1) 先拆掉我方自己的取件通道。
    //    ack_retry / ack_pending 必须在这里做：出站消息还挂在「等待送达确认」或
    //    「离线待投递」队列里时，几秒后那次重发会把附件槽重新登记回来
    //    （retry_pending_for / flush_pending_for 都会 offer_slot），
    //    于是「撤回」变成「过一会儿又能下载」。
    let _ = ctx.st.outbox.ack_retry(key, pkt);
    let _ = ctx.st.outbox.ack_pending(key, pkt);
    if is_file {
        // 该包号下的全部附件槽一起撤（一条消息可能有多个附件/一个文件夹）
        ctx.st.transfer.release_packets(&[pkt]);
    }

    if let Some(target) = target {
        let cfg = ctx.st.config();
        // 2) 通知对端「这些槽不再提供数据」：它那边排队中的取件可以就此作废，
        //    而不是等到连接被我们关掉才发现取不到（已取走的部分仍然收不回）
        if is_file {
            let mut r = proto::Packet::new(cmd::RELEASEFILES);
            // 包号按十进制写；收端 id_candidates 十进制/十六进制都试，
            // 与 GETFILEDATA 请求行的宽容度保持一致（不新造进制约定）
            r.extra = pkt.to_string().into_bytes();
            let bytes = r.encode(&my_user(&cfg), &my_host());
            let _ = ctx.sock.send_to(&bytes, target).await;
        }
        // 3) 撤回通知本身
        let mut p = proto::Packet::new(cmd::DELMSG);
        p.extra = pkt.to_string().into_bytes();
        let bytes = p.encode(&my_user(&cfg), &my_host());
        let _ = ctx.sock.send_to(&bytes, target).await;
    }

    // 对端离线也要落到「已撤回」：本地语义是「我撤回了」，不是「对端确认收到撤回」。
    // 重复撤回是幂等操作（前端已撤回的消息不再给入口，这里只兜住并发/旧界面）。
    ctx.st.history.update_history_pkt(key, pkt, |r| {
        r["recalled"] = json!(true);
    });
    ctx.st.emit(
        wire::evt::MSG_RECALLED,
        json!({"key": key, "pkt": pkt, "peer": ""}),
    );
    Ok(())
}

/// 广播群发（BROADCASTOPT 同报）：发给广播地址与所有在线成员，
/// 不回执、不触发对方不在自动应答（官方 MsgSendMsg 门控一致）。
///
/// 收发都进同一间「广播」信箱（`BROADCAST_SESSION_KEY`）：自己发的也落一条
/// `dir:"out"`，中栏那个常驻条目里就能看到完整的广播往来；因为发送方身份由
/// 每条记录的快照承担，落库不发 `msg-in`（那是入站事件），改发 `msg-out`，
/// 否则前端会把广播气泡当对端消息渲染。
pub async fn broadcast_message(ctx: &NetCtx, text: &str) -> Result<(), String> {
    let cfg = ctx.st.config();
    let utf8 = proto::is_utf8_mode(&cfg.encoding);
    let mut pkt =
        proto::Packet::new(cmd::SENDMSG | opt::BROADCASTOPT | if utf8 { opt::UTF8OPT } else { 0 });
    pkt.extra = proto::encode_out(text, &cfg.encoding);
    let bytes = pkt.encode(&my_user(&cfg), &my_host());
    let mut targets: Vec<SocketAddr> = broadcast_targets()
        .into_iter()
        .map(|ip| SocketAddr::from((ip, ctx.port)))
        .collect();
    {
        targets.extend(ctx.st.peers.snapshot().iter().filter_map(peer_addr));
    } // 守卫在此释放，之后才 await
    let mut sent = 0;
    for t in targets {
        if ctx.sock.send_to(&bytes, t).await.is_ok() {
            sent += 1;
        }
    }
    // 落库：广播信箱里每条消息自带发送方快照（对端侧同名收件箱所见一致）
    let record = json!({
        "dir": "out",
        "kind": "text",
        "text": text,
        "files": [],
        "ts": now_secs(),
        "pkt": pkt.pkt_no,
        "peer": {"key": crate::state::BROADCAST_SESSION_KEY, "nickname": cfg.nickname.clone(),
                 "host": my_host(), "group": cfg.group.clone()},
        "need_read": false,
        "read": false,
        "enc": false,
        "sig_ok": true,
        "secret": false,
        "locked": false,
        "unlocked": false,
        "broadcast": true,
        "broadcast_targets": sent,
    });
    if let Err(error) = ctx
        .st
        .history
        .log_record_fallible(crate::state::BROADCAST_SESSION_KEY, &record)
    {
        // 发包已经成功：落库失败只影响本机留痕，不能让整个发送报错
        ctx.st
            .diag(&format!("-> 广播群发已发出，但本地留痕失败：{error}"));
    } else {
        ctx.st.emit(
            wire::evt::MSG_OUT,
            json!({"key": crate::state::BROADCAST_SESSION_KEY, "msg": record}),
        );
    }
    ctx.st
        .diag(&format!("-> 广播群发「{}」到 {} 个目标", text.trim(), sent));
    Ok(())
}
/// 封书/密码锁开封：校验密码（密码锁场景）后把记录标记 unlocked，
/// 并补发已读回执（官方 recvdlg 开封即回 READMSG）。
/// 返回是否成功开封（密码错/不满足条件返回 Err）。
pub async fn unlock_message(
    ctx: &NetCtx,
    key: &str,
    pkt: u32,
    password: Option<String>,
) -> Result<(), String> {
    let Some(rec) = ctx.st.history.find_history_pkt(key, pkt) else {
        // 只有入站消息才有「开封」一说：自己的记录没有 unlocked 字段，
        // 旧版前端把出站封书也画成信封并来点这里 —— 记录明明在本地，
        // 却回「找不到该消息」是误导。出站直接当已开封（正文本来就是我写的）。
        return match ctx.st.history.find_history_any(key, pkt) {
            Some(rec) if rec.get("dir").and_then(|v| v.as_str()) == Some("out") => Ok(()),
            _ => Err("E_UNLOCK_NOT_FOUND|找不到该消息".into()),
        };
    };
    let is_locked = rec.get("locked").and_then(|v| v.as_bool()).unwrap_or(false);
    let is_secret = rec.get("secret").and_then(|v| v.as_bool()).unwrap_or(false);
    if !is_locked && !is_secret {
        return Ok(()); // 无需解锁
    }
    if is_locked {
        let cfg = ctx.st.config();
        if !cfg.password_use || cfg.password.is_empty() {
            return Err("E_UNLOCK_DISABLED|本机未启用密码验证，无法解锁密码消息".into());
        }
        let pw = password.unwrap_or_default();
        if !pw.eq(&cfg.password) {
            return Err("E_UNLOCK_BAD_PASSWORD|密码错误".into());
        }
    }
    ctx.st.history.update_history_pkt(key, pkt, |r| {
        r["unlocked"] = json!(true);
        r["locked"] = json!(false);
        // 开封才计已读：清掉旧标记，让补发回执走 standard 去重通道
        if r.get("need_read")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            r["read"] = json!(false);
        }
    });
    // 开封后补已读回执（此前 pending_receipts 已把未开封消息排除）
    let _ = mark_read_and_receipt(ctx, key, &[pkt]).await;
    ctx.st
        .emit(wire::evt::MSG_UNLOCKED, json!({"key": key, "pkt": pkt}));
    Ok(())
}

/// 主动索取对端不在通知文（GETABSENCEINFO → SENDABSENCEINFO）
pub async fn request_absence_info(ctx: &NetCtx, key: &str) -> Result<(), String> {
    let peer = ctx.st.peers.get(key).ok_or("对方不在线")?;
    let Some(target) = peer_addr(&peer) else {
        return Ok(());
    };
    let cfg = ctx.st.config();
    let p = proto::Packet::new(cmd::GETABSENCEINFO);
    let bytes = p.encode(&my_user(&cfg), &my_host());
    let _ = ctx.sock.send_to(&bytes, target).await;
    ctx.st.diag(&format!("-> {key} GETABSENCEINFO"));
    Ok(())
}

/// 主动发起主机列表交换：广播 BR_ISGETLIST 并打开获取窗口
pub async fn request_hostlist(ctx: &NetCtx) -> Result<(), String> {
    ctx.st.dir.open_hostlist_window(30);
    let cfg = ctx.st.config();
    let p = proto::Packet::new(cmd::BR_ISGETLIST | opt::RETRYOPT);
    let bytes = p.encode(&my_user(&cfg), &my_host());
    for ip in broadcast_targets() {
        let _ = ctx
            .sock
            .send_to(&bytes, SocketAddr::from((ip, ctx.port)))
            .await;
    }
    ctx.st.diag("-> 广播 BR_ISGETLIST（主机列表交换）");
    Ok(())
}

/* ================= 成员主目录服务（DIR_MASTER / IPDict） ================= */

/// 组装 IPDict 报文的公共字段（官方 InitIPDict 同款：VER/PKT/DATE/UID/HID/
/// CMD/FLG/CVER/GRP/NCK/STAT）
fn dict_init(cfg: &Config, cmd: u32, flags: u32, user: &str, host: &str) -> crate::ipdict::Dict {
    use crate::ipdict::*;
    let mut d = Dict::new();
    d.put_int(DICT_VER, 3)
        .put_int(DICT_PKT, proto::next_packet_no() as i64)
        .put_int(DICT_DATE, now_secs() as i64)
        .put_str(DICT_UID, user)
        .put_str(DICT_HID, host)
        .put_int(DICT_CMD, cmd as i64)
        .put_int(DICT_FLG, flags as i64)
        .put_str(DICT_CVER, &my_ver_hex_info())
        .put_str(DICT_GRP, &cfg.group)
        .put_str(DICT_NCK, &cfg.nickname)
        .put_int(DICT_STAT, entry_caps(cfg) as i64);
    d
}

/// 签名 IPDict（官方 SignIPDict 同款）：PUB_E/PUB_N/EF/EC，SIGN = RSA-SHA256
/// 覆盖除 SIGN 外的全部打包字节。官方内部字节序怪癖（swap_s）在真实互通
/// 中已被推翻（见 crypto.rs 注释），这里按标准大端实现，解析端宽容。
fn dict_sign(ctx: &NetCtx, d: &mut crate::ipdict::Dict) -> Result<(), String> {
    let capa = entry_caps(&ctx.st.config()) | crypto::CAPA_OUR_SEND;
    crypto::sign_ipdict(d, &ctx.st.trust.own_keypair(), capa)
}

/// 校验 IPDict 签名：从 PUB_E/PUB_N/SIGN 重建公钥核验（SHA-256）。
/// 无 SIGN（我方的未签名报文）返回 Ok(false)；解析失败按校验失败处理。
fn dict_verify(d: &crate::ipdict::Dict) -> Result<bool, String> {
    crypto::verify_ipdict(d).map(|verified| verified.is_some())
}

/// 一台主机 → IPDict 主机字典（官方 MakeHostDict 同款字段：
/// IPAD/PORT/STAT/NCK/GRP/UID/HID）
fn make_host_dict(p: &PeerInfo) -> crate::ipdict::Dict {
    use crate::ipdict::*;
    let mut d = Dict::new();
    d.put_str(DICT_IPAD, &p.ip)
        .put_int(DICT_PORT, p.port as i64)
        .put_int(
            DICT_STAT,
            (cmd::BR_ENTRY | if p.absence { opt::ABSENCEOPT } else { 0 }) as i64,
        )
        .put_str(DICT_UID, &p.user)
        .put_str(DICT_HID, &p.host)
        .put_str(DICT_NCK, &p.nickname)
        .put_str(DICT_GRP, &p.group);
    d
}

/// 从 IPDict 主机字典还原 PeerInfo（DIR_PACKET/ANSLIST_DICT/ANSBROAD 共用）
fn peer_from_host_dict(d: &crate::ipdict::Dict) -> Option<PeerInfo> {
    use crate::ipdict::*;
    let ip = d.get_str(DICT_IPAD)?.to_string();
    ip.parse::<IpAddr>().ok()?;
    let status = d.get_int(DICT_STAT).unwrap_or(0) as u32;
    let nick = d.get_str(DICT_NCK).unwrap_or("").to_string();
    let group = d.get_str(DICT_GRP).unwrap_or("").to_string();
    let user = d.get_str(DICT_UID).unwrap_or("").to_string();
    let host = d.get_str(DICT_HID).unwrap_or("").to_string();
    let port = d.get_int(DICT_PORT).unwrap_or(2425) as u16;
    Some(PeerInfo {
        key: ip.clone(),
        ip,
        port,
        nickname: if nick.is_empty() { user.clone() } else { nick },
        group,
        host,
        user,
        last_seen: now_secs(),
        absence: status & opt::ABSENCEOPT != 0,
        absence_text: None,
        vs: None,
        encrypt_announced: false,
    })
}

/* ================= 官方 v5 密文消息（EncIPDict） ================= */

#[cfg(test)]
#[derive(Default)]
struct EncipdictAfterVerifyHook {
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[cfg(test)]
fn encipdict_after_verify_hooks(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<EncipdictAfterVerifyHook>>> {
    static HOOKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<EncipdictAfterVerifyHook>>>,
    > = std::sync::OnceLock::new();
    HOOKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn set_encipdict_after_verify_hook(
    data_dir: &std::path::Path,
    hook: Option<Arc<EncipdictAfterVerifyHook>>,
) {
    let mut hooks = encipdict_after_verify_hooks().lock().unwrap();
    match hook {
        Some(hook) => {
            hooks.insert(data_dir.to_path_buf(), hook);
        }
        None => {
            hooks.remove(data_dir);
        }
    }
}

#[cfg(test)]
async fn wait_for_encipdict_after_verify_hook(data_dir: &std::path::Path) {
    let hook = encipdict_after_verify_hooks()
        .lock()
        .unwrap()
        .get(data_dir)
        .cloned();
    if let Some(hook) = hook {
        hook.reached.notify_one();
        hook.resume.notified().await;
    }
}

/// Final trust gate for a key whose signature has already been verified.
/// Cache comparison/mutation is atomic in AppState; a stale snapshot mismatch
/// must re-handshake and stop before receive-side business effects.
async fn commit_verified_encipdict_key(
    ctx: &NetCtx,
    from: SocketAddr,
    key: &str,
    capa: u32,
    public: &rsa::RsaPublicKey,
    inner_len: usize,
    key_count: usize,
) -> bool {
    match ctx.st.trust.commit_verified_peer_key(key, capa, public) {
        Ok(
            VerifiedPeerKeyDecision::TofuStored
            | VerifiedPeerKeyDecision::Current
            | VerifiedPeerKeyDecision::Previous,
        ) => true,
        Ok(VerifiedPeerKeyDecision::Mismatch) => {
            ctx.st.diag(&format!(
                "<- {from} EncIPDict stage=trust len={inner_len} keys={key_count} pkt=? command=? 失败：已验签公钥不再是当前或备选密钥"
            ));
            crypto_rehandshake(ctx, from, key, "encipdict-key-mismatch").await;
            false
        }
        Err(error) => {
            ctx.st.diag(&format!(
                "<- {from} EncIPDict stage=trust len={inner_len} keys={key_count} pkt=? command=? 失败：公钥缓存持久化失败：{error}"
            ));
            false
        }
    }
}

/// 处理一封官方 v5 IPDict 密文消息（完整 `IP2:...:Z` 外层含 EF/EI/EK/EB）。
async fn handle_encipdict(ctx: &NetCtx, outer: &crate::ipdict::Dict, from: SocketAddr) {
    let key = from.ip().to_string();
    if !ctx.st.config().encrypt {
        ctx.st.diag(&format!(
            "<- {from} EncIPDict stage=config len={} keys={} pkt=? command=? 被拒绝：本机加密已关闭",
            outer.pack().len(),
            outer.items.len()
        ));
        return;
    }
    let inner = match crypto::open_encipdict(&ctx.st.trust.own_keypair(), outer) {
        Ok(inner) => inner,
        Err(error) => {
            ctx.st.diag(&format!(
                "<- {from} EncIPDict stage=decrypt len={} keys={} pkt=? command=? 失败：{error}",
                outer.pack().len(),
                outer.items.len()
            ));
            crypto_rehandshake(ctx, from, &key, "encipdict-decrypt-fail").await;
            return;
        }
    };
    let inner_len = inner.pack().len();
    let candidates = ctx.st.trust.peer_pubkeys(&key);
    let (verified_public, verified_capa) = if candidates.is_empty() {
        match crypto::verify_ipdict(&inner) {
            Ok(Some((public, capa))) => (public, capa),
            Ok(None) => {
                ctx.st.diag(&format!(
                    "<- {from} EncIPDict stage=verify len={inner_len} keys={} pkt=? command=? 缺 SIGN",
                    inner.items.len()
                ));
                return;
            }
            Err(error) => {
                ctx.st.diag(&format!(
                    "<- {from} EncIPDict stage=verify len={inner_len} keys={} pkt=? command=? 失败：{error}",
                    inner.items.len()
                ));
                return;
            }
        }
    } else {
        let mut matched = None;
        let mut failure = None;
        for candidate in &candidates {
            match crypto::verify_ipdict_with_key(&inner, candidate) {
                Ok(Some(capa)) => {
                    matched = Some((candidate.clone(), capa));
                    break;
                }
                Ok(None) => {
                    failure = Some("缺 SIGN".to_string());
                    break;
                }
                Err(error) => {
                    if !error.contains("不匹配") {
                        failure = Some(error);
                    } else if failure.is_none() {
                        failure = Some(error);
                    }
                }
            }
        }
        match matched {
            Some(trust) => trust,
            None => {
                let error = failure.unwrap_or_else(|| "没有匹配的缓存公钥".into());
                ctx.st.diag(&format!(
                    "<- {from} EncIPDict stage=trust len={inner_len} keys={} pkt=? command=? 失败：{error}",
                    inner.items.len()
                ));
                crypto_rehandshake(ctx, from, &key, "encipdict-key-mismatch").await;
                return;
            }
        }
    };
    #[cfg(test)]
    wait_for_encipdict_after_verify_hook(&ctx.st.data_dir).await;
    let resolved = match resolve_ipdict_message(&inner) {
        Ok(resolved) => resolved,
        Err(error) => {
            ctx.st.diag(&format!(
                "<- {from} EncIPDict stage=resolve len={inner_len} keys={} pkt=? command=? 失败：{error}",
                inner.items.len()
            ));
            return;
        }
    };
    if !commit_verified_encipdict_key(
        ctx,
        from,
        &key,
        verified_capa,
        &verified_public,
        inner_len,
        inner.items.len(),
    )
    .await
    {
        return;
    }
    let packet = &resolved.packet;
    ctx.st.diag(&format!(
        "<- {from} EncIPDict stage=verified len={inner_len} keys={} pkt={} command={:#010x}",
        inner.items.len(),
        packet.pkt_no,
        packet.command
    ));

    if packet.command & 0xff != cmd::SENDMSG {
        ctx.st.diag(&format!(
            "<- {from} EncIPDict stage=dispatch len={inner_len} keys={} pkt={} command={:#010x} 非 SENDMSG",
            inner.items.len(),
            packet.pkt_no,
            packet.command
        ));
        return;
    }
    let identity = verified_ipdict_payload_identity(&inner);
    match inbound::sendmsg::handle_sendmsg(
        ctx,
        from,
        packet,
        &key,
        Some(true),
        &identity,
        true,
        Some(&resolved.peer),
    )
    .await
    {
        Ok(_) => {
            let _ = ack_encipdict(ctx, from, packet.command, packet.pkt_no).await;
        }
        Err(error) => {
            ctx.st.diag(&format!(
                "<- {from} EncIPDict stage=persist len={inner_len} keys={} pkt={} command={:#010x} 失败：{error}",
                inner.items.len(),
                packet.pkt_no,
                packet.command
            ));
        }
    }
}

/// EncIPDict 送达确认（RECVMSG，包号取消息字典 PKT —— 官方应答口径）
async fn ack_encipdict(ctx: &NetCtx, from: SocketAddr, command: u32, pkt_no: u32) -> bool {
    if command & opt::SENDCHECKOPT == 0 || command & (opt::BROADCASTOPT | opt::AUTORETOPT) != 0 {
        return true;
    }
    let cfg = ctx.st.config();
    let mut r = proto::Packet::new(cmd::RECVMSG | opt::AUTORETOPT);
    r.extra = pkt_no.to_string().into_bytes();
    let bytes = r.encode(&my_user(&cfg), &my_host());
    if reply_send(ctx, &from.ip().to_string(), from, &bytes).await {
        ctx.st.diag(&format!(
            "-> {from} EncIPDict RECVMSG 送达确认 pkt={pkt_no}"
        ));
        true
    } else {
        ctx.st.diag(&format!(
            "-> {from} EncIPDict RECVMSG ACK 发送失败 pkt={pkt_no}"
        ));
        false
    }
}

/// 纯 IPDict 报文分发（官方 ResolveDictMsg 同款）：DIR_* 与 ANSLIST_DICT
async fn handle_dict_datagram(ctx: &NetCtx, dict: &crate::ipdict::Dict, from: SocketAddr) {
    use crate::ipdict::*;
    if from.port() == ctx.port && local_ip_set().contains(&from.ip()) {
        return;
    }
    let Some(cmd_val) = dict.get_int(DICT_CMD) else {
        return;
    };
    let base = cmd_val as u32 & 0xFF;
    let key = from.ip().to_string();
    match base {
        cmd::DIR_POLL => {
            // 成员主侧：登记成员 → 按网段选举代理（POLLAGENT + BROADCAST）
            let cfg = ctx.st.config();
            if cfg.dir_mode != "master" {
                return;
            }
            let seg = {
                poll_networks(dict)
                    .iter()
                    .filter_map(|d| {
                        let addr = d.get_str(DICT_ADDR)?;
                        let mask = d.get_int(DICT_MASK).unwrap_or(24);
                        Some(format!("{addr}/{mask}"))
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            };
            // 该网段已有代理就不重复任命；否则给新 POLL 成员发 POLLAGENT+BROADCAST
            let already_agent = ctx
                .st
                .dir
                .dir_members_snapshot()
                .iter()
                .any(|m| m.seg == seg && m.is_agent);
            ctx.st.dir.upsert_dir_member(DirMember {
                key: key.clone(),
                port: from.port(),
                last_poll: now_secs(),
                seg,
                is_agent: !already_agent,
            });
            if !already_agent {
                let mut d = dict_init(&cfg, cmd::DIR_POLLAGENT, 0, &my_user(&cfg), &my_host());
                d.put_int(DICT_AGS, 300);
                d.put_str(DICT_TARG, &key);
                let _ = dict_sign(ctx, &mut d);
                // 回执目标必须用成员的源端口（成员可能不在 2425）
                let member_addr = SocketAddr::from((from.ip(), from.port()));
                let dbytes = d.pack();
                let _ = ctx.sock.send_to(&dbytes, member_addr).await;
                let mut b = dict_init(&cfg, cmd::DIR_BROADCAST, 0, &my_user(&cfg), &my_host());
                b.put_int(DICT_AGS, 300);
                let _ = dict_sign(ctx, &mut b);
                let bbytes = b.pack();
                let _ = ctx.sock.send_to(&bbytes, member_addr).await;
                ctx.st.diag(&format!(
                    "dir-master: 任命 {key} 为代理（POLLAGENT+BROADCAST）"
                ));
            }
            // 成员自身也并入全网列表
            let mut hd = crate::ipdict::Dict::new();
            hd.put_str(DICT_IPAD, &key)
                .put_int(DICT_PORT, 2425)
                .put_int(DICT_STAT, (cmd::BR_ENTRY | entry_caps(&cfg)) as i64)
                .put_str(DICT_UID, dict.get_str(DICT_UID).unwrap_or(""))
                .put_str(DICT_HID, dict.get_str(DICT_HID).unwrap_or(""))
                .put_str(DICT_NCK, dict.get_str(DICT_NCK).unwrap_or(""))
                .put_str(DICT_GRP, dict.get_str(DICT_GRP).unwrap_or(""));
            ctx.st.dir.merge_master_hosts(&[hd]);
            push_dir_packet(ctx, "成员 POLL 后广播").await;
        }
        cmd::DIR_POLLAGENT => {
            // 成员侧：自己被任命代理（AGS 生效窗口）
            let ags = dict.get_int(DICT_AGS).unwrap_or(60).max(10) as u64;
            ctx.st.relay.set_agent_until(&from.ip().to_string(), ags);
            ctx.st
                .diag(&format!("<- {from} DIR_POLLAGENT：本机成为代理（{ags}s）"));
        }
        cmd::DIR_BROADCAST => {
            // 成员侧（代理）：立即在本段广播 BR_ENTRY，收集成员列表后经
            // DIR_ANSBROAD 回报 master；期间 entry 事件也转发 master（EVBROAD）
            let cfg = ctx.st.config();
            let ags = dict.get_int(DICT_AGS).unwrap_or(60).max(10) as u64;
            ctx.st.relay.set_agent_until(&from.ip().to_string(), ags);
            announce(ctx).await;
            tokio::time::sleep(Duration::from_millis(4000)).await;
            let hosts: Vec<crate::ipdict::Dict> = {
                let peers = ctx.st.peers.snapshot();
                peers.iter().map(make_host_dict).collect()
            };
            if let Some(master) = cfg_master_addr(&cfg) {
                let mut d = dict_init(&cfg, cmd::DIR_ANSBROAD, 0, &my_user(&cfg), &my_host());
                d.put_dict_list(DICT_HLST, &hosts);
                d.put_int(DICT_DIRECT, 1);
                let _ = dict_sign(ctx, &mut d);
                let dbytes = d.pack();
                let _ = ctx.sock.send_to(&dbytes, master).await;
                ctx.st.diag(&format!(
                    "-> {master} DIR_ANSBROAD：回报 {} 台成员",
                    hosts.len()
                ));
            }
        }
        cmd::DIR_ANSBROAD | cmd::DIR_EVBROAD => {
            // 成员主侧：合并代理回报的成员列表并重发 DIR_PACKET
            let cfg = ctx.st.config();
            if cfg.dir_mode != "master" {
                return;
            }
            let hosts: Vec<crate::ipdict::Dict> = dict.get_dict_list(DICT_HLST);
            let changed = ctx.st.dir.merge_master_hosts(&hosts);
            ctx.st.diag(&format!(
                "<- {from} {}：并入 {}/{} 台（净增 {changed}）",
                if base == cmd::DIR_ANSBROAD {
                    "DIR_ANSBROAD"
                } else {
                    "DIR_EVBROAD"
                },
                hosts.len(),
                hosts.len()
            ));
            push_dir_packet(ctx, "代理回报").await;
        }
        cmd::DIR_PACKET => {
            // 成员侧：master 全网列表分发 → 并入用户表
            let hosts: Vec<crate::ipdict::Dict> = dict.get_dict_list(DICT_HLST);
            // 验签（master 报文自嵌公钥；无签名/验签失败仅记诊断，不阻断展示）
            match dict_verify(dict) {
                Ok(true) => {}
                Ok(false) => ctx
                    .st
                    .diag(&format!("<- {from} DIR_PACKET 无签名（忽略校验）")),
                Err(e) => ctx.st.diag(&format!("<- {from} DIR_PACKET 验签失败：{e}")),
            }
            let mut changed = false;
            for h in &hosts {
                if let Some(p) = peer_from_host_dict(h) {
                    // 过滤自身条目（主侧列表中会包含本机）
                    if p.ip
                        .parse::<IpAddr>()
                        .map(|ip| is_self_ip(ctx, ip))
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    changed |= ctx.st.peers.upsert_peer(p);
                }
            }
            if changed {
                ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
            }
            ctx.st
                .diag(&format!("<- {from} DIR_PACKET：并入 {} 台", hosts.len()));
        }
        cmd::DIR_REQUEST | cmd::DIR_AGENTPACKET => {
            // 成员主协议的包中转（官方 DIR_REQUEST/AGENTPACKET）：我方作代理时
            // 把指向本段成员的请求原样转交；成员侧收到即按普通 IPDict 处理。
            // 极简实现：DIAG 记录并丢弃（官方 Win 客户端同样未完成该链路）
            ctx.st.diag(&format!(
                "<- {from} DIR_REQUEST/AGENTPACKET 忽略（中继链路未启用）"
            ));
        }
        cmd::DIR_AGENTREJECT => {
            ctx.st
                .diag(&format!("<- {from} DIR_AGENTREJECT：代理任命被拒"));
        }
        cmd::ANSLIST_DICT => {
            // IPDict 版主机列表（v5）：并入用户表
            let hosts: Vec<crate::ipdict::Dict> = dict.get_dict_list(DICT_HLST);
            let mut changed = false;
            for h in &hosts {
                if let Some(p) = peer_from_host_dict(h) {
                    changed |= ctx.st.peers.upsert_peer(p);
                }
            }
            if changed {
                ctx.st.emit(wire::evt::USERS_UPDATED, json!({}));
            }
            ctx.st
                .diag(&format!("<- {from} ANSLIST_DICT：并入 {} 台", hosts.len()));
        }
        _ => {}
    }
}

/// DIR_POLL 的 NADRS 可按官方 list 发送，也兼容旧单 dict 形态。
fn poll_networks(dict: &crate::ipdict::Dict) -> Vec<crate::ipdict::Dict> {
    let nets = dict.get_dict_list(crate::ipdict::DICT_NADDRS);
    if nets.is_empty() {
        dict.get_dict(crate::ipdict::DICT_NADDRS)
            .into_iter()
            .collect()
    } else {
        nets
    }
}

/// 成员主周期任务（spawn_dir_loop）：成员侧发 POLL；主侧定期 push 全网列表
pub(crate) async fn dir_tick(ctx: &NetCtx) {
    let cfg = ctx.st.config();
    match cfg.dir_mode.as_str() {
        "user" => {
            // 成员侧：向 master 发 DIR_POLL（官方 PollSend 同款，含本机网段）
            let Some(master) = cfg_master_addr(&cfg) else {
                return;
            };
            let mut d = dict_init(&cfg, cmd::DIR_POLL, 0, &my_user(&cfg), &my_host());
            let mut list: Vec<crate::ipdict::Dict> = Vec::new();
            if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
                for (_, ip) in ifaces {
                    let IpAddr::V4(v4) = ip else { continue };
                    if v4.is_loopback() || v4.is_unspecified() {
                        continue;
                    }
                    let o = v4.octets();
                    let mut nd = crate::ipdict::Dict::new();
                    nd.put_str(
                        crate::ipdict::DICT_ADDR,
                        &format!("{}.{}.{}.0", o[0], o[1], o[2]),
                    )
                    .put_int(crate::ipdict::DICT_MASK, 24);
                    list.push(nd);
                }
            }
            d.put_dict_list(crate::ipdict::DICT_NADDRS, &list);
            let _ = dict_sign(ctx, &mut d);
            let dbytes = d.pack();
            let _ = ctx.sock.send_to(&dbytes, master).await;
            ctx.st
                .diag(&format!("-> {master} DIR_POLL（{} 段网段）", list.len()));
        }
        "master" => {
            // 主侧：周期 push 全网列表 + 清理离线成员
            let gone = ctx.st.dir.prune_dir_members(3 * 60);
            if !gone.is_empty() {
                ctx.st.diag(&format!("dir-master: 清理离线成员 {gone:?}"));
            }
            push_dir_packet(ctx, "周期广播").await;
        }
        _ => {}
    }
}

/// 成员主侧：把所有成员列表以 DIR_PACKET 分发（签名）
pub(crate) async fn push_dir_packet(ctx: &NetCtx, reason: &str) {
    let cfg = ctx.st.config();
    if cfg.dir_mode != "master" {
        return;
    }
    let members = ctx.st.dir.dir_members_snapshot();
    if members.is_empty() {
        return;
    }
    let mut hosts = ctx.st.dir.master_hosts();
    // 主侧自身恒在列表首位（成员侧据此发现主；自检回环下也用得到真实端口）
    if let Ok(la) = ctx.sock.local_addr() {
        let mut hd = crate::ipdict::Dict::new();
        hd.put_str(ipd::DICT_IPAD, &la.ip().to_string())
            .put_int(ipd::DICT_PORT, la.port() as i64)
            .put_int(ipd::DICT_STAT, (cmd::BR_ENTRY | entry_caps(&cfg)) as i64)
            .put_str(ipd::DICT_UID, &my_user(&cfg))
            .put_str(ipd::DICT_HID, &my_host())
            .put_str(ipd::DICT_NCK, &cfg.nickname)
            .put_str(ipd::DICT_GRP, &cfg.group);
        hosts.insert(0, hd);
    }
    let mut d = dict_init(&cfg, cmd::DIR_PACKET, 0, &my_user(&cfg), &my_host());
    d.put_int(crate::ipdict::DICT_START, 0)
        .put_int(crate::ipdict::DICT_NUM, hosts.len() as i64)
        .put_int(crate::ipdict::DICT_TOTAL, hosts.len() as i64);
    d.put_dict_list(crate::ipdict::DICT_HLST, &hosts);
    if let Err(e) = dict_sign(ctx, &mut d) {
        ctx.st
            .diag(&format!("dir-master: DIR_PACKET 签名失败：{e}"));
        return;
    }
    let bytes = d.pack();
    for m in &members {
        let ip = match m.key.parse::<IpAddr>() {
            Ok(ip) => ip,
            Err(_) => continue,
        };
        let port = if m.port != 0 {
            m.port
        } else {
            proto::DEFAULT_PORT
        };
        let _ = ctx.sock.send_to(&bytes, SocketAddr::from((ip, port))).await;
    }
    ctx.st.diag(&format!(
        "dir-master: DIR_PACKET 分发 {reason}（{} 台，{} 成员）",
        hosts.len(),
        members.len()
    ));
}

/* ================= NAT 中继代理（AGENT 协议，自洽设计） ================= */

/// AGENT_PACKET 附加数据布局（本实现的自洽约定，官方未定义线格式）：
/// `<目标IP>:<来源IP>:<被包裹的完整经典报文>`
/// - 代理收到后转发给目标IP（代理用 relay_peers 记录的真实地址）；
/// - 目的地解包后按「来源IP」建会话，应答包回包成 AGENT_PACKET 走代理。

/// 把一条完整报文包成 AGENT_PACKET 发给代理（目标=对端 IP）
fn wrap_agent_packet(
    cfg: &Config,
    target_ip: &IpAddr,
    origin_ip: &IpAddr,
    inner: &[u8],
) -> Vec<u8> {
    let mut w = proto::Packet::new(cmd::AGENT_PACKET);
    w.extra = format!("{target_ip}:{origin_ip}:").into_bytes();
    w.extra.extend_from_slice(inner);
    w.encode(&my_user(cfg), &my_host())
}

/// 解包 AGENT_PACKET：返回 (目标IP, 来源IP, 内层报文字节)
fn unwrap_agent_packet(extra: &[u8]) -> Option<(IpAddr, IpAddr, Vec<u8>)> {
    let s = String::from_utf8_lossy(extra);
    let (targ, rest) = s.split_once(':')?;
    let (orig, inner) = rest.split_once(':')?;
    let targ = targ.parse::<IpAddr>().ok()?;
    let orig = orig.parse::<IpAddr>().ok()?;
    if inner.len() > 64000 {
        return None;
    }
    // 内层可能是「带 NUL 的消息体」之外的任意字节——但包头必须是 ASCII，
    // 这里按原始字节截取（split_once 已在字符串上做过，含校验和的边界
    // 以字符串形式存在；NUL 字节可能被丢弃——对本协议自洽实现可接受）
    Some((targ, orig, inner.as_bytes().to_vec()))
}

/// 成员侧配置的 master 地址（"ip[:port]"；端口缺省 2425）
fn cfg_master_addr(cfg: &Config) -> Option<SocketAddr> {
    let s = cfg.master_addr.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Some(a);
    }
    s.parse::<IpAddr>()
        .ok()
        .map(|ip| SocketAddr::from((ip, proto::DEFAULT_PORT)))
}

/// 代理地址解析："ip:port" 或裸 ip（默认 2425）
fn parse_agent_addr(s: &str) -> Option<SocketAddr> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Some(a);
    }
    s.parse::<IpAddr>()
        .ok()
        .map(|ip| SocketAddr::from((ip, proto::DEFAULT_PORT)))
}

/// 本机身份判定：绑定了具体 IP 的套接字（自检多实例 127.0.0.x、NAT 中继
/// 目标识别）以绑定地址为准；绑定 0.0.0.0 时按网卡枚举地址集（含 127.0.0.1）。
fn is_self_ip(ctx: &NetCtx, ip: IpAddr) -> bool {
    let l = ctx
        .sock
        .local_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    if l.is_unspecified() {
        local_ip_set().contains(&ip)
    } else {
        l == ip
    }
}

/// 应答投递：对端是经代理中继的会话（relay_agent 命中）时把应答也包成
/// AGENT_PACKET 走代理；否则直发。
async fn reply_send(ctx: &NetCtx, key: &str, from: SocketAddr, bytes: &[u8]) -> bool {
    if let Some(agent) = ctx.st.relay.relay_agent(key) {
        let target: IpAddr = match key.parse() {
            Ok(ip) => ip,
            Err(_) => return false,
        };
        // origin = 回包者自身（对端据它建立返回会话）；from 仍是代理地址
        let origin: IpAddr = ctx
            .sock
            .local_addr()
            .map(|a| a.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let cfg = ctx.st.config();
        let w = wrap_agent_packet(&cfg, &target, &origin, bytes);
        return ctx.sock.send_to(&w, agent).await.is_ok();
    }
    ctx.sock.send_to(bytes, from).await.is_ok()
}

/// 我方作为代理：收到 AGENT_PACKET 时的转发/本地投递决策
async fn handle_agent_packet(ctx: &NetCtx, pkt: &proto::Packet, from: SocketAddr) {
    let Some((target, origin, inner)) = unwrap_agent_packet(&pkt.extra) else {
        ctx.st.diag(&format!("<- {from} AGENT_PACKET 解析失败"));
        return;
    };
    ctx.st.diag(&format!(
        "<- {from} AGENT_PACKET target={target} origin={origin} len={}",
        inner.len()
    ));
    // 登记来源对端的真实地址（转发目标）
    ctx.st.relay.remember_relay_peer(&origin.to_string(), from);
    // 目标是本机 → 本地解包投递（会话键=来源 IP；应答回包走代理）。
    // 递归经 Box::pin 打破（async 递归限制）
    if is_self_ip(ctx, target) {
        ctx.st.relay.remember_relay_agent(&origin.to_string(), from);
        let orig_addr = SocketAddr::from((origin, 2425));
        Box::pin(handle_datagram(ctx, &inner, orig_addr)).await;
        return;
    }
    // 目标是已知的代理对端 → 用其真实地址转发（AGENT_PACKET 原样第二跳）
    if let Some(real) = ctx.st.relay.relay_peer(&target.to_string()) {
        let cfg = ctx.st.config();
        let bytes = pkt.encode(&my_user(&cfg), &my_host());
        let _ = ctx.sock.send_to(&bytes, real).await;
        ctx.st
            .diag(&format!("-> {real} AGENT_PACKET 转发（目标 {target}）"));
        return;
    }
    // 目标是局域网内普通成员 → 直发其 2425
    if !target.is_loopback() {
        let cfg = ctx.st.config();
        let bytes = pkt.encode(&my_user(&cfg), &my_host());
        let _ = ctx
            .sock
            .send_to(&bytes, SocketAddr::from((target, ctx.port)))
            .await;
    }
    ctx.st.diag(&format!(
        "<- {from} AGENT_PACKET 目标 {target} 未知，尽力直发"
    ));
}

/// 代理窗口内：本段 entry 事件（BR_ENTRY/BR_EXIT/BR_ABSENCE）转发给 master
/// （官方 AgentDirHost 同款，DIR_EVBROAD + HLST 单条主机字典 + DRCT=1）
async fn maybe_forward_entry_event(ctx: &NetCtx, pkt: &proto::Packet, key: &str, base: u32) {
    let cfg = ctx.st.config();
    if cfg.dir_mode != "user" {
        return;
    }
    let Some(master) = cfg_master_addr(&cfg) else {
        return;
    };
    if !ctx.st.relay.agent_active(&master.ip().to_string()) {
        return;
    }
    // 自身回声与 master 自身的 entry 不转发
    let ip: IpAddr = match key.parse() {
        Ok(ip) => ip,
        Err(_) => return,
    };
    if is_self_ip(ctx, ip) || key == master.ip().to_string() {
        return;
    }
    let mut hd = crate::ipdict::Dict::new();
    hd.put_str(ipd::DICT_IPAD, key)
        .put_int(ipd::DICT_PORT, 2425)
        .put_int(ipd::DICT_STAT, base as i64)
        .put_str(ipd::DICT_UID, &pkt.user)
        .put_str(ipd::DICT_HID, &pkt.host)
        .put_str(ipd::DICT_NCK, &pkt.user);
    let mut d = dict_init(&cfg, cmd::DIR_EVBROAD, 0, &my_user(&cfg), &my_host());
    d.put_dict_list(ipd::DICT_HLST, &[hd]);
    d.put_int(ipd::DICT_DIRECT, 1);
    let _ = dict_sign(ctx, &mut d);
    let dbytes = d.pack();
    let _ = ctx.sock.send_to(&dbytes, master).await;
    ctx.st.diag(&format!(
        "-> {master} DIR_EVBROAD：转发 {key} 的 entry 事件（cmd={base:#x}）"
    ));
}

/* ================= 单元测试 ================= */

// ---------------------------------------------------------------------------
// 加密长文本自动分段
// ---------------------------------------------------------------------------

/// 单段文本按当前发送编码编码后的最大字节数。
/// `seal_message` 的明文预算为 3400 字节（含尾部 \0，见 crypto::MAX_PLAIN_FOR_SEAL）；
/// 这里留出离线延迟重投时官方尾注（约 45B）的余量，保证分段后的每一条在
/// 离线补投追加尾注后仍能保持加密（不会降级明文）。
pub const CHUNK_PLAIN_BUDGET: usize = 3300;

/// 文本按当前发送编码超出密封预算时，返回按**字符边界**切好的分段
/// （每段编码后 ≤ CHUNK_PLAIN_BUDGET 字节，拼接还原原文），否则返回 None。
pub fn split_text_for_seal(text: &str, encoding: &str) -> Option<Vec<String>> {
    // 逐字符编码：UTF-8 与 GBK 都是变长编码，必须按实际编码字节数累计，
    // 且切分点只落在字符边界（绝不劈开多字节字符）。
    let total: usize = text
        .chars()
        .map(|c| proto::encode_out(&c.to_string(), encoding).len())
        .sum();
    if total <= CHUNK_PLAIN_BUDGET {
        return None;
    }
    Some(chunk_by_budget(text, encoding, CHUNK_PLAIN_BUDGET))
}

/// 离线延迟重投官方尾注的最大编码字节数
/// （"\n----\n(IPMsg Delayed Send: MM/DD HH:MM )"，ASCII 各单位 1B，留余量）。
pub const DELAYED_NOTE_BUDGET: usize = 48;

/// 附件公告里条目段的编码字节数上界：Σ(条目序列化长度 + 1 条目间分隔符 \a)。
/// 条目 id 按登记方 FILE_ID_SEQ 风格的 10 位十进制最坏情况估算（实际通常 9 位，
/// 多算的 1 位就是余量）。
pub fn entries_wire_bytes_upper(entries: &[proto::FileEntry], encoding: &str) -> usize {
    let mut total = 0;
    for e in entries {
        let mut w = e.clone();
        w.id = 1_000_000_000;
        total += w.serialize(encoding).len() + 1;
    }
    total
}

/// 附件公告中**文本段**的最大字节数：密封明文预算（CHUNK_PLAIN_BUDGET）减去
/// 条目段、正文/条目分隔符（正文后 \0 + 尾部 \a + 整体尾部 \0 共 3B）
/// 与离线尾注余量；条目过大时饱和到 0。
pub fn attachment_text_budget(entries: &[proto::FileEntry], encoding: &str) -> usize {
    CHUNK_PLAIN_BUDGET
        .saturating_sub(entries_wire_bytes_upper(entries, encoding) + 3 + DELAYED_NOTE_BUDGET)
}

/// 按任意字节预算把文本切成段（字符边界；每段编码后 ≤ budget，拼接还原原文）。
/// 装得下时返回单元素；空文本返回空数组。
pub fn chunk_by_budget(text: &str, encoding: &str, budget: usize) -> Vec<String> {
    let encoded: Vec<Vec<u8>> = text
        .chars()
        .map(|c| proto::encode_out(&c.to_string(), encoding))
        .collect();
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for (ch, bytes) in text.chars().zip(encoded) {
        if cur_len > 0 && cur_len + bytes.len() > budget {
            chunks.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        cur.push(ch);
        cur_len += bytes.len();
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_data_dir(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "open-ipmsg-net-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    async fn encipdict_test_ctx(
        label: &str,
    ) -> (NetCtx, Arc<AppState>, Arc<std::net::UdpSocket>, PathBuf) {
        let data_dir = test_data_dir(label);
        let st = Arc::new(AppState::new(data_dir.clone()));
        let sock = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let peer = Arc::new(std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        peer.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let ctx = NetCtx {
            st: st.clone(),
            sock,
            v6_sock: tokio::sync::Mutex::new(None),
            port,
        };
        (ctx, st, peer, data_dir)
    }

    fn seal_raw_ipdict(
        peer_pub: &rsa::RsaPublicKey,
        inner: &crate::ipdict::Dict,
    ) -> crate::ipdict::Dict {
        use ctr::cipher::{KeyIvInit, StreamCipher};
        use rand::RngCore as _;

        let mut key = [0u8; 32];
        let mut iv = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut key);
        rand::thread_rng().fill_bytes(&mut iv);
        let mut body = inner.pack();
        let mut cipher = ctr::Ctr128BE::<aes::Aes256>::new_from_slices(&key, &iv).unwrap();
        cipher.apply_keystream(&mut body);
        let encrypted_key = peer_pub
            .encrypt(&mut rand::thread_rng(), rsa::Pkcs1v15Encrypt, &key)
            .unwrap();
        let mut outer = crate::ipdict::Dict::new();
        outer
            .put_int(crate::ipdict::DICT_EF, crate::ipdict::ENCIPDICT_EF)
            .put_bytes(crate::ipdict::DICT_ENCIV, &iv)
            .put_bytes(crate::ipdict::DICT_ENCKEY, &encrypted_key)
            .put_bytes(crate::ipdict::DICT_ENCBODY, &body);
        outer
    }

    fn official_sendmsg_dict(body: &str, flags: u32) -> crate::ipdict::Dict {
        let mut d = crate::ipdict::Dict::new();
        d.put_int(crate::ipdict::DICT_VER, 3)
            .put_int(crate::ipdict::DICT_PKT, 665500)
            .put_str(crate::ipdict::DICT_UID, "sender")
            .put_str(crate::ipdict::DICT_HID, "win-host")
            .put_int(
                crate::ipdict::DICT_CMD,
                crate::protocol::cmd::SENDMSG as i64,
            )
            .put_int(crate::ipdict::DICT_FLG, flags as i64)
            .put_str(crate::ipdict::DICT_BODY, body);
        d
    }

    fn recv_test_packets(peer: &std::net::UdpSocket) -> Vec<crate::protocol::Packet> {
        let mut packets = Vec::new();
        loop {
            let mut buf = [0u8; 4096];
            match peer.recv_from(&mut buf) {
                Ok((len, _)) => {
                    if let Some(packet) = crate::protocol::parse(&buf[..len]) {
                        packets.push(packet);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(error) => panic!("test UDP receive failed: {error}"),
            }
        }
        packets
    }

    #[test]
    fn resolve_ipdict_packet_preserves_numeric_body_and_flags() {
        let flags = crate::protocol::opt::SENDCHECKOPT
            | crate::protocol::opt::SECRETOPT
            | crate::protocol::opt::ENCRYPTOPT
            | crate::protocol::opt::UTF8OPT;
        let wire = official_sendmsg_dict("1111111", flags).pack();
        let (parsed, _) = crate::ipdict::Dict::unpack(&wire).unwrap();
        let packet = super::resolve_ipdict_message(&parsed).unwrap().packet;

        assert_eq!(packet.pkt_no, 665500);
        assert_eq!(packet.extra, b"1111111");
        assert_eq!(packet.command, crate::protocol::cmd::SENDMSG | flags);
    }

    #[test]
    fn resolve_ipdict_packet_rejects_missing_required_fields() {
        for missing in ["VER", "PKT", "UID", "HID", "CMD", "FLG"] {
            let mut d = official_sendmsg_dict("body", 0);
            d.items.retain(|(key, _)| key != missing);
            assert!(
                super::resolve_ipdict_message(&d).is_err(),
                "missing {missing}"
            );
        }
    }

    #[test]
    fn resolve_ipdict_packet_rejects_file_without_id_or_name() {
        for missing in [crate::ipdict::DICT_FID, crate::ipdict::DICT_FNAME] {
            let mut file = crate::ipdict::Dict::new();
            file.put_int(crate::ipdict::DICT_FID, 7)
                .put_str(crate::ipdict::DICT_FNAME, "report.txt");
            file.items.retain(|(key, _)| key != missing);
            let mut d = official_sendmsg_dict("body", crate::protocol::opt::FILEATTACHOPT);
            d.put_dict_list(crate::ipdict::DICT_FILE, &[file]);

            assert!(
                super::resolve_ipdict_message(&d).is_err(),
                "missing {missing}"
            );
        }
    }

    #[test]
    fn resolve_ipdict_packet_rejects_malformed_or_empty_file_list() {
        for raw in [&b"not-a-list"[..], &b""[..]] {
            let mut d = official_sendmsg_dict("body", crate::protocol::opt::FILEATTACHOPT);
            d.put_bytes(crate::ipdict::DICT_FILE, raw);

            assert!(
                super::resolve_ipdict_message(&d).is_err(),
                "FILE raw={raw:?}"
            );
        }
    }

    #[test]
    fn resolve_ipdict_packet_rejects_incomplete_or_inconsistent_file_semantics() {
        let mut empty_name = crate::ipdict::Dict::new();
        empty_name
            .put_int(crate::ipdict::DICT_FID, 7)
            .put_str(crate::ipdict::DICT_FNAME, "")
            .put_int(crate::ipdict::DICT_FSIZE, 42)
            .put_int(crate::ipdict::DICT_MTIME, 123);
        let mut with_empty_name =
            official_sendmsg_dict("body", crate::protocol::opt::FILEATTACHOPT);
        with_empty_name.put_dict_list(crate::ipdict::DICT_FILE, &[empty_name]);
        assert!(
            super::resolve_ipdict_message(&with_empty_name).is_err(),
            "empty FN"
        );

        let mut invalid_name = crate::ipdict::Dict::new();
        invalid_name
            .put_int(crate::ipdict::DICT_FID, 7)
            .put_bytes(crate::ipdict::DICT_FNAME, b"\xff")
            .put_int(crate::ipdict::DICT_FSIZE, 42)
            .put_int(crate::ipdict::DICT_MTIME, 123);
        let mut with_invalid_name =
            official_sendmsg_dict("body", crate::protocol::opt::FILEATTACHOPT);
        with_invalid_name.put_dict_list(crate::ipdict::DICT_FILE, &[invalid_name]);
        assert!(
            super::resolve_ipdict_message(&with_invalid_name).is_err(),
            "non-UTF-8 FN"
        );

        let without_file = official_sendmsg_dict("body", crate::protocol::opt::FILEATTACHOPT);
        assert!(
            super::resolve_ipdict_message(&without_file).is_err(),
            "flag without FILE"
        );

        let mut malformed = crate::ipdict::Dict::new();
        malformed
            .put_int(crate::ipdict::DICT_FID, 7)
            .put_str(crate::ipdict::DICT_FNAME, "report.txt")
            .put_str(crate::ipdict::DICT_FSIZE, "not-an-int")
            .put_int(crate::ipdict::DICT_MTIME, 123);
        let mut malformed_item = official_sendmsg_dict("body", crate::protocol::opt::FILEATTACHOPT);
        malformed_item.put_dict_list(crate::ipdict::DICT_FILE, &[malformed]);
        assert!(
            super::resolve_ipdict_message(&malformed_item).is_err(),
            "malformed FILE item"
        );

        let mut valid = crate::ipdict::Dict::new();
        valid
            .put_int(crate::ipdict::DICT_FID, 7)
            .put_str(crate::ipdict::DICT_FNAME, "report.txt")
            .put_int(crate::ipdict::DICT_FSIZE, 42)
            .put_int(crate::ipdict::DICT_MTIME, 123);
        let mut file_without_flag = official_sendmsg_dict("body", 0);
        file_without_flag.put_dict_list(crate::ipdict::DICT_FILE, &[valid]);
        assert!(
            super::resolve_ipdict_message(&file_without_flag).is_err(),
            "FILE without flag"
        );
    }

    #[tokio::test]
    async fn encipdict_missing_signature_has_no_side_effects() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("unsigned").await;
        let receiver = st.trust.own_keypair();
        let inner = official_sendmsg_dict("unsigned", crate::protocol::opt::SENDCHECKOPT);
        let outer = seal_raw_ipdict(&receiver.public_key(), &inner);
        let from = peer.local_addr().unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;

        assert!(st
            .history
            .find_in_record(&from.ip().to_string(), 665500)
            .is_none());
        assert!(st.trust.peer_pubkey(&from.ip().to_string()).is_none());
        assert!(peer.recv_from(&mut [0u8; 2048]).is_err(), "不能回 ACK");
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_invalid_signature_has_no_side_effects() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("bad-signature").await;
        let receiver = st.trust.own_keypair();
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let mut inner = official_sendmsg_dict("signed", crate::protocol::opt::SENDCHECKOPT);
        crate::crypto::sign_ipdict(&mut inner, &sender, crate::crypto::CAPA_OUR_SEND).unwrap();
        inner.put_str(crate::ipdict::DICT_BODY, "tampered");
        let outer = seal_raw_ipdict(&receiver.public_key(), &inner);
        let from = peer.local_addr().unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;

        assert!(st
            .history
            .find_in_record(&from.ip().to_string(), 665500)
            .is_none());
        assert!(st.trust.peer_pubkey(&from.ip().to_string()).is_none());
        assert!(peer.recv_from(&mut [0u8; 2048]).is_err(), "不能回 ACK");
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_tofu_accepts_valid_rsa2048_signature_and_caches_key() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("tofu").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let inner = official_sendmsg_dict("tofu", 0);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();
        let from = peer.local_addr().unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;

        assert_eq!(
            st.trust.peer_pubkey(&from.ip().to_string()),
            Some(sender.public_key())
        );
        assert_eq!(
            st.history
                .find_in_record(&from.ip().to_string(), 665500)
                .unwrap()["text"],
            "tofu"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_tofu_persistence_failure_has_no_memory_or_business_side_effects() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("tofu-persist-failure").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let inner = official_sendmsg_dict("must-not-dispatch", crate::protocol::opt::SENDCHECKOPT);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();
        std::fs::create_dir_all(st.history.logs_dir()).unwrap();
        std::fs::write(st.history.logs_dir().join("writable-probe"), b"ok").unwrap();
        std::fs::create_dir(data_dir.join("peer_keys.json")).unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        super::handle_encipdict(&ctx, &outer, from).await;

        assert!(
            st.trust.peer_pubkey(&key).is_none(),
            "failed TOFU must not publish memory state"
        );
        assert!(st.history.find_in_record(&key, 665500).is_none());
        assert_eq!(emitted.load(Ordering::SeqCst), 0);
        assert!(recv_test_packets(&peer)
            .iter()
            .all(|packet| packet.command & 0xff != crate::protocol::cmd::RECVMSG));
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn encipdict_parent_sync_failure_keeps_trust_consistent_without_business_side_effects() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("tofu-parent-sync-failure").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let sender_public = sender.public_key();
        let inner = official_sendmsg_dict("must-not-dispatch", crate::protocol::opt::SENDCHECKOPT);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));
        st.trust.set_peer_key_parent_sync_failure_for_test(true);

        super::handle_encipdict(&ctx, &outer, from).await;

        assert_eq!(st.trust.peer_pubkey(&key), Some(sender_public.clone()));
        assert!(st.trust.peer_key_durability_indeterminate_for_test());
        let reloaded = AppState::new(data_dir.clone());
        reloaded.trust.load_peer_keys();
        assert_eq!(reloaded.trust.peer_pubkey(&key), Some(sender_public));
        assert!(st.history.find_in_record(&key, 665500).is_none());
        assert_eq!(emitted.load(Ordering::SeqCst), 0);
        assert!(recv_test_packets(&peer)
            .iter()
            .all(|packet| packet.command & 0xff != crate::protocol::cmd::RECVMSG));
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_known_current_key_verifies_without_rotating_cache() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("known-current").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &sender.public_key())
            .unwrap();
        let inner = official_sendmsg_dict("known-current", 0);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;

        assert_eq!(st.trust.peer_pubkey(&key), Some(sender.public_key()));
        assert_eq!(
            st.history.find_in_record(&key, 665500).unwrap()["text"],
            "known-current"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_rejects_self_signed_key_replacement_for_known_peer() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("known-key-mismatch").await;
        let trusted = crate::crypto::KeyPair::generate().unwrap();
        let attacker = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &trusted.public_key())
            .unwrap();
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let attacker_inner = official_sendmsg_dict("attacker", crate::protocol::opt::SENDCHECKOPT);
        let attacker_outer = crate::crypto::seal_encipdict(
            &st.trust.own_keypair().public_key(),
            &attacker,
            &attacker_inner,
        )
        .unwrap();
        super::handle_encipdict(&ctx, &attacker_outer, from).await;

        assert_eq!(st.trust.peer_pubkey(&key), Some(trusted.public_key()));
        assert!(st.history.find_in_record(&key, 665500).is_none());
        assert_eq!(emitted.load(Ordering::SeqCst), 0);
        let responses = recv_test_packets(&peer);
        assert!(responses
            .iter()
            .any(|p| p.command & 0xff == crate::protocol::cmd::GETPUBKEY));
        assert!(responses
            .iter()
            .all(|p| p.command & 0xff != crate::protocol::cmd::RECVMSG));

        let trusted_inner = official_sendmsg_dict("trusted", 0);
        let trusted_outer = crate::crypto::seal_encipdict(
            &st.trust.own_keypair().public_key(),
            &trusted,
            &trusted_inner,
        )
        .unwrap();
        super::handle_encipdict(&ctx, &trusted_outer, from).await;
        assert_eq!(
            st.history.find_in_record(&key, 665500).unwrap()["text"],
            "trusted"
        );
        assert_eq!(
            emitted.load(Ordering::SeqCst),
            1,
            "mismatch must not mark PKT seen"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_atomic_trust_mismatch_rehandshakes_without_business_side_effects() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("atomic-trust-mismatch").await;
        let trusted = crate::crypto::KeyPair::generate().unwrap().public_key();
        let stale_verified = crate::crypto::KeyPair::generate().unwrap().public_key();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &trusted)
            .unwrap();
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        assert!(
            !super::commit_verified_encipdict_key(
                &ctx,
                from,
                &key,
                crate::crypto::CAPA_OUR_SEND,
                &stale_verified,
                123,
                9,
            )
            .await,
            "a verified snapshot key that is no longer cached must stop receive dispatch"
        );

        assert_eq!(st.trust.peer_pubkey(&key), Some(trusted));
        assert!(st.history.find_in_record(&key, 665500).is_none());
        assert_eq!(emitted.load(Ordering::SeqCst), 0);
        let responses = recv_test_packets(&peer);
        assert!(responses
            .iter()
            .any(|packet| packet.command & 0xff == crate::protocol::cmd::GETPUBKEY));
        assert!(responses
            .iter()
            .all(|packet| packet.command & 0xff != crate::protocol::cmd::RECVMSG));
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_previous_key_can_verify_without_becoming_current_again() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("known-previous").await;
        let previous = crate::crypto::KeyPair::generate().unwrap();
        let current = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &previous.public_key())
            .unwrap();
        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &current.public_key())
            .unwrap();
        assert_eq!(
            st.trust.peer_pubkeys(&key),
            vec![current.public_key(), previous.public_key()]
        );
        let inner = official_sendmsg_dict("previous-key", 0);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &previous, &inner)
                .unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;

        assert_eq!(
            st.history.find_in_record(&key, 665500).unwrap()["text"],
            "previous-key"
        );
        assert_eq!(st.trust.peer_pubkey(&key), Some(current.public_key()));
        assert_eq!(
            st.trust.peer_pubkeys(&key),
            vec![current.public_key(), previous.public_key()]
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_real_handle_stale_verified_current_becomes_previous_without_rollback() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("real-stale-current").await;
        let formerly_current = crate::crypto::KeyPair::generate().unwrap();
        let rotated_current = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        st.trust
            .remember_peer_key(&key, 0x11, &formerly_current.public_key())
            .unwrap();
        let inner = official_sendmsg_dict("stale-current", 0);
        let outer = crate::crypto::seal_encipdict(
            &st.trust.own_keypair().public_key(),
            &formerly_current,
            &inner,
        )
        .unwrap();
        let hook = Arc::new(super::EncipdictAfterVerifyHook::default());
        super::set_encipdict_after_verify_hook(&data_dir, Some(hook.clone()));

        let rotate_after_verify = async {
            hook.reached.notified().await;
            let rotated = st
                .trust
                .remember_peer_key(&key, 0x22, &rotated_current.public_key());
            hook.resume.notify_one();
            rotated.unwrap();
        };
        tokio::join!(
            super::handle_encipdict(&ctx, &outer, from),
            rotate_after_verify
        );
        super::set_encipdict_after_verify_hook(&data_dir, None);

        assert_eq!(
            st.history.find_in_record(&key, 665500).unwrap()["text"],
            "stale-current"
        );
        assert_eq!(
            st.trust.peer_pubkey(&key),
            Some(rotated_current.public_key())
        );
        assert_eq!(
            st.trust.peer_pubkeys(&key),
            vec![rotated_current.public_key(), formerly_current.public_key()]
        );
        assert_eq!(st.trust.peer_capa(&key), 0x22);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_persists_before_ack_and_dedups_by_inner_packet() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("ack-order").await;
        let receiver = st.trust.own_keypair();
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let flags = crate::protocol::opt::SENDCHECKOPT
            | crate::protocol::opt::SECRETOPT
            | crate::protocol::opt::ENCRYPTOPT
            | crate::protocol::opt::UTF8OPT;
        let inner = official_sendmsg_dict("signed-body", flags);
        let outer = crate::crypto::seal_encipdict(&receiver.public_key(), &sender, &inner).unwrap();
        let from = peer.local_addr().unwrap();
        let observations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observations_in_event = observations.clone();
        let st_in_event = st.clone();
        let peer_in_event = peer.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                let persisted = st_in_event
                    .history
                    .find_in_record(&from.ip().to_string(), 665500)
                    .is_some();
                let ack_absent = peer_in_event.recv_from(&mut [0u8; 2048]).is_err();
                observations_in_event
                    .lock()
                    .unwrap()
                    .push((persisted, ack_absent));
            }
        }));

        super::handle_encipdict(&ctx, &outer, from).await;

        assert_eq!(&*observations.lock().unwrap(), &[(true, true)]);
        assert!(st.trust.peer_pubkey(&from.ip().to_string()).is_some());
        let mut ack = [0u8; 2048];
        let (len, _) = peer.recv_from(&mut ack).expect("ACK timeout");
        let ack = crate::protocol::parse(&ack[..len]).unwrap();
        assert_eq!(ack.command & 0xff, crate::protocol::cmd::RECVMSG);
        assert_eq!(ack.extra, b"665500");

        super::handle_encipdict(&ctx, &outer, from).await;

        assert_eq!(
            observations.lock().unwrap().len(),
            1,
            "相同 inner PKT 只持久化和 emit 一次"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_persistent_duplicate_is_not_emitted_after_state_restart() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("restart-dedup").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let inner = official_sendmsg_dict("restart-duplicate", crate::protocol::opt::SENDCHECKOPT);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;
        assert_eq!(
            recv_test_packets(&peer)
                .iter()
                .filter(|p| p.command & 0xff == crate::protocol::cmd::RECVMSG)
                .count(),
            1
        );
        drop(ctx);
        drop(st);

        let restarted = Arc::new(AppState::new(data_dir.clone()));
        restarted.trust.load_peer_keys();
        let restarted_sock = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let restarted_ctx = NetCtx {
            st: restarted.clone(),
            port: restarted_sock.local_addr().unwrap().port(),
            sock: restarted_sock,
            v6_sock: tokio::sync::Mutex::new(None),
        };
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        restarted.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        super::handle_encipdict(&restarted_ctx, &outer, from).await;

        assert_eq!(emitted.load(Ordering::SeqCst), 0);
        assert_eq!(restarted.history.read_history(&key, 50).len(), 1);
        assert_eq!(
            recv_test_packets(&peer)
                .iter()
                .filter(|p| p.command & 0xff == crate::protocol::cmd::RECVMSG)
                .count(),
            1,
            "persistent duplicate still needs a fresh ACK"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn concurrent_identical_encipdict_delivery_persists_and_emits_once_but_acks_both() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, _, data_dir) = encipdict_test_ctx("concurrent-dedup").await;
        // Windows may reserve different port ranges for TCP and UDP. Keep both
        // sockets bound from the start: the peer receives ACKs and serves files on one port.
        let (peer, listener) = (0..64)
            .find_map(|_| {
                let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                let udp = std::net::UdpSocket::bind(tcp.local_addr().unwrap()).ok()?;
                tcp.set_nonblocking(true).unwrap();
                Some((udp, TcpListener::from_std(tcp).unwrap()))
            })
            .expect("no loopback port available for both TCP and UDP");
        peer.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let flags = crate::protocol::opt::SENDCHECKOPT
            | crate::protocol::opt::FILEATTACHOPT
            | crate::protocol::opt::ENCRYPTOPT
            | crate::protocol::opt::UTF8OPT;
        let mut file = crate::ipdict::Dict::new();
        file.put_int(crate::ipdict::DICT_FID, 9)
            .put_str(crate::ipdict::DICT_FNAME, "one-pixel.png")
            .put_int(crate::ipdict::DICT_FSIZE, 1)
            .put_int(crate::ipdict::DICT_MTIME, 123)
            .put_int(
                crate::ipdict::DICT_FATTR,
                crate::protocol::fileattr::REGULAR as i64,
            );
        let mut inner = official_sendmsg_dict("concurrent", flags);
        inner.put_dict_list(crate::ipdict::DICT_FILE, &[file]);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();
        let download_connections = Arc::new(AtomicUsize::new(0));
        let download_connections_in_server = download_connections.clone();
        let server = tokio::spawn(async move {
            while let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(Duration::from_millis(700), listener.accept()).await
            {
                download_connections_in_server.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 2048];
                let _ =
                    tokio::time::timeout(Duration::from_secs(1), stream.read(&mut request)).await;
                stream.write_all(&[0x89]).await.unwrap();
            }
        });
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        tokio::join!(
            super::handle_encipdict(&ctx, &outer, from),
            super::handle_encipdict(&ctx, &outer, from),
        );

        assert_eq!(st.history.read_history(&key, 50).len(), 1);
        assert_eq!(emitted.load(Ordering::SeqCst), 1);
        server.await.unwrap();
        assert_eq!(
            download_connections.load(Ordering::SeqCst),
            1,
            "duplicate delivery must start one automatic attachment download"
        );
        assert_eq!(
            recv_test_packets(&peer)
                .iter()
                .filter(|p| p.command & 0xff == crate::protocol::cmd::RECVMSG)
                .count(),
            2
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_same_packet_with_different_verified_payload_is_new() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("pkt-conflict").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let first = official_sendmsg_dict("payload-one", 0);
        let second = official_sendmsg_dict("payload-two", 0);
        let first_outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &first)
                .unwrap();
        let second_outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &second)
                .unwrap();
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        super::handle_encipdict(&ctx, &first_outer, from).await;
        super::handle_encipdict(&ctx, &second_outer, from).await;

        let record = st.history.find_in_record(&key, 665500).unwrap();
        assert_eq!(record["text"], "payload-two");
        assert!(record["payload_id"].as_str().is_some());
        assert_eq!(record["read"], false);
        assert_eq!(emitted.load(Ordering::SeqCst), 2);
        assert_eq!(st.history.read_history(&key, 50).len(), 1);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn handle_datagram_dispatches_full_ip2_encbody() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("dispatch").await;
        let receiver = st.trust.own_keypair();
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let inner = official_sendmsg_dict("official", 0);
        let outer = crate::crypto::seal_encipdict(&receiver.public_key(), &sender, &inner).unwrap();
        let from = peer.local_addr().unwrap();

        super::handle_datagram(&ctx, &outer.pack(), from).await;

        assert!(st
            .history
            .find_in_record(&from.ip().to_string(), 665500)
            .is_some());
        let _ = std::fs::remove_dir_all(data_dir);
    }

    fn classic_identity_packet(extra: &[u8], command: u32) -> crate::protocol::Packet {
        crate::protocol::Packet {
            pkt_no: 665503,
            user: "sender".into(),
            host: "classic-host".into(),
            command,
            extra: extra.to_vec(),
        }
    }

    #[test]
    fn classic_identity_does_not_strip_delayed_marker_from_body_middle() {
        let command = crate::protocol::cmd::SENDMSG | crate::protocol::opt::UTF8OPT;
        let plain = classic_identity_packet(b"message", command);
        let marker_in_body = classic_identity_packet(
            b"message\n----\n(IPMsg Delayed Send: 09/04 10:15 )\nstill body",
            command,
        );

        assert_ne!(
            super::classic_payload_identity(&plain),
            super::classic_payload_identity(&marker_in_body),
            "a delayed marker inside BODY is message content, not a removable footer"
        );
    }

    #[test]
    fn classic_identity_only_strips_complete_official_delayed_suffix() {
        let command = crate::protocol::cmd::SENDMSG | crate::protocol::opt::UTF8OPT;
        let plain = classic_identity_packet(b"message", command);
        let valid = classic_identity_packet(
            b"message\n----\n(IPMsg Delayed Send: 09/04 10:15 )",
            command,
        );
        assert_eq!(
            super::classic_payload_identity(&plain),
            super::classic_payload_identity(&valid),
            "a genuine official delayed retry must retain its original identity"
        );

        for malformed in [
            &b"message\n----\n(IPMsg Delayed Send: 09/04 10:15 "[..],
            &b"message\n----\n(IPMsg Delayed Send:  )"[..],
            &b"message\n----\n(IPMsg Delayed Send: 09/04 10:15 )tail"[..],
        ] {
            let packet = classic_identity_packet(malformed, command);
            assert_ne!(
                super::classic_payload_identity(&plain),
                super::classic_payload_identity(&packet),
                "malformed footer must remain part of BODY: {:?}",
                String::from_utf8_lossy(malformed)
            );
        }
    }

    #[test]
    fn classic_identity_includes_raw_and_canonical_file_id() {
        let command = crate::protocol::cmd::SENDMSG
            | crate::protocol::opt::UTF8OPT
            | crate::protocol::opt::FILEATTACHOPT;
        let decimal_id =
            classic_identity_packet(b"file\x0010:same.txt:20:1234:1:8=0:\x07", command);
        let hexadecimal_id =
            classic_identity_packet(b"file\x000a:same.txt:20:1234:1:8=0:\x07", command);
        let different_canonical_id =
            classic_identity_packet(b"file\x0011:same.txt:20:1234:1:8=0:\x07", command);
        let decimal_file = crate::protocol::parse_file_entries(&decimal_id.extra);
        let hexadecimal_file = crate::protocol::parse_file_entries(&hexadecimal_id.extra);
        let different_canonical_file =
            crate::protocol::parse_file_entries(&different_canonical_id.extra);
        assert_eq!(decimal_file[0].id, hexadecimal_file[0].id);
        assert_ne!(decimal_file[0].raw_id, hexadecimal_file[0].raw_id);
        assert_ne!(decimal_file[0].id, different_canonical_file[0].id);

        assert_ne!(
            super::classic_payload_identity(&decimal_id),
            super::classic_payload_identity(&hexadecimal_id),
            "different wire file IDs must not collide even when all other metadata matches"
        );
        assert_ne!(
            super::classic_payload_identity(&decimal_id),
            super::classic_payload_identity(&different_canonical_id),
            "different canonical file IDs must not collide even when all other metadata matches"
        );

        let whitespace_raw_id =
            classic_identity_packet(b"file\x00 10 :same.txt:20:1234:1:8=0:\x07", command);
        assert_eq!(
            crate::protocol::parse_file_entries(&whitespace_raw_id.extra)[0].id,
            decimal_file[0].id
        );
        assert_ne!(
            super::classic_payload_identity(&decimal_id),
            super::classic_payload_identity(&whitespace_raw_id),
            "distinct raw file-ID spelling must remain identity-bearing"
        );
    }

    #[test]
    fn classic_identity_covers_attachment_order_metadata_and_semantic_flags() {
        let command = crate::protocol::cmd::SENDMSG
            | crate::protocol::opt::UTF8OPT
            | crate::protocol::opt::FILEATTACHOPT;
        let base_extra = b"file\x0010:a.txt:20:1234:1:8=0:9=x:\x0711:b.txt:30:1235:1:8=1:\x07";
        let base = classic_identity_packet(base_extra, command);
        let base_identity = super::classic_payload_identity(&base);
        let variants: &[(&str, &[u8], u32)] = &[
            (
                "file order",
                b"file\x0011:b.txt:30:1235:1:8=1:\x0710:a.txt:20:1234:1:8=0:9=x:\x07",
                command,
            ),
            (
                "extension order",
                b"file\x0010:a.txt:20:1234:1:9=x:8=0:\x0711:b.txt:30:1235:1:8=1:\x07",
                command,
            ),
            (
                "name",
                b"file\x0010:c.txt:20:1234:1:8=0:9=x:\x0711:b.txt:30:1235:1:8=1:\x07",
                command,
            ),
            (
                "size",
                b"file\x0010:a.txt:21:1234:1:8=0:9=x:\x0711:b.txt:30:1235:1:8=1:\x07",
                command,
            ),
            (
                "mtime",
                b"file\x0010:a.txt:20:1236:1:8=0:9=x:\x0711:b.txt:30:1235:1:8=1:\x07",
                command,
            ),
            (
                "attr",
                b"file\x0010:a.txt:20:1234:2:8=0:9=x:\x0711:b.txt:30:1235:1:8=1:\x07",
                command,
            ),
            (
                "READCHECKOPT",
                base_extra,
                command | crate::protocol::opt::READCHECKOPT,
            ),
        ];

        for (label, extra, variant_command) in variants {
            let variant = classic_identity_packet(extra, *variant_command);
            assert_ne!(
                base_identity,
                super::classic_payload_identity(&variant),
                "{label} must change classic payload identity"
            );
        }
    }

    #[tokio::test]
    async fn classic_datagram_same_packet_different_payload_is_persisted_and_emitted() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("classic-entry-conflict").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, value| {
            if event == "msg-in" {
                emitted_in_event.lock().unwrap().push(value);
            }
        }));
        let pkt_no = 665505;
        let mut first = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG | crate::protocol::opt::SENDCHECKOPT,
        )
        .with_pkt_no(pkt_no);
        first.extra = b"first payload".to_vec();
        let mut replacement = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG
                | crate::protocol::opt::SENDCHECKOPT
                | crate::protocol::opt::SECRETOPT
                | crate::protocol::opt::PASSWORDOPT,
        )
        .with_pkt_no(pkt_no);
        replacement.extra = b"replacement password payload".to_vec();

        super::handle_datagram(&ctx, &first.encode("sender", "classic-host"), from).await;
        st.history.mark_in_read(&key, &[pkt_no]);
        super::handle_datagram(&ctx, &replacement.encode("sender", "classic-host"), from).await;

        let record = st.history.find_in_record(&key, pkt_no).unwrap();
        assert_eq!(record["text"], "replacement password payload");
        assert_eq!(record["read"], false);
        assert_eq!(record["locked"], true);
        assert_eq!(record["unlocked"], false);
        let emitted = emitted.lock().unwrap();
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[1]["msg"]["text"], "replacement password payload");
        assert_eq!(emitted[1]["resend"], false);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn classic_datagram_exact_retry_emits_once_and_acks_every_delivery() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("classic-entry-duplicate").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));
        let mut packet = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG | crate::protocol::opt::SENDCHECKOPT,
        )
        .with_pkt_no(665506);
        packet.extra = b"same payload".to_vec();
        let wire = packet.encode("sender", "classic-host");

        super::handle_datagram(&ctx, &wire, from).await;
        super::handle_datagram(&ctx, &wire, from).await;

        assert_eq!(st.history.read_history(&key, 50).len(), 1);
        assert_eq!(emitted.load(Ordering::SeqCst), 1);
        assert_eq!(
            recv_test_packets(&peer)
                .iter()
                .filter(|packet| packet.command & 0xff == crate::protocol::cmd::RECVMSG)
                .count(),
            2,
            "an exact persistent duplicate still needs a fresh ACK"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn classic_decrypt_failure_does_not_poison_same_packet_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("classic-decrypt-retry").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let pkt_no = 665507;
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let mut invalid = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG
                | crate::protocol::opt::ENCRYPTOPT
                | crate::protocol::opt::SENDCHECKOPT,
        )
        .with_pkt_no(pkt_no);
        invalid.extra = b"not-a-classic-encrypted-message".to_vec();
        super::handle_datagram(&ctx, &invalid.encode("sender", "classic-host"), from).await;
        assert!(st.history.find_in_record(&key, pkt_no).is_none());
        let _ = recv_test_packets(&peer);

        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &sender.public_key())
            .unwrap();
        let mut valid = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG
                | crate::protocol::opt::ENCRYPTOPT
                | crate::protocol::opt::SENDCHECKOPT,
        )
        .with_pkt_no(pkt_no);
        valid.extra = crate::crypto::seal_message(
            &st.trust.own_keypair().public_key(),
            &sender,
            &super::plain_payload(b"valid retry"),
        )
        .unwrap()
        .into_bytes();

        super::handle_datagram(&ctx, &valid.encode("sender", "classic-host"), from).await;

        assert_eq!(
            st.history.find_in_record(&key, pkt_no).unwrap()["text"],
            "valid retry"
        );
        assert_eq!(emitted.load(Ordering::SeqCst), 1);
        assert_eq!(
            recv_test_packets(&peer)
                .iter()
                .filter(|packet| packet.command & 0xff == crate::protocol::cmd::RECVMSG)
                .count(),
            1,
            "the successful retry must receive its SENDCHECK ACK"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 端到端回归：A 用「封书」按钮发一条加密消息（SENDMSG|SECRETEXOPT|ENCRYPTOPT），
    /// B（另一个实例）必须真的收到、落库并经 msg-in 上屏；在**关掉「自动打开封书」**
    /// 的设置下**保持未开封**：收件人看到的是信封占位，正文要等「打开（开封）」才可见。
    ///（默认开启时入站即已开封，那条路径由
    /// `inbound_sealed_message_is_unsealed_on_arrival_by_default` 覆盖。）
    ///
    /// 这条路径此前没有任何测试覆盖：既有用例要么只断言「发出的报文带 SECRETOPT」
    /// （假对端），要么只用手工明文报文构造入站封书，两边都不碰真实密封载荷。
    /// 已读回执同样以开封为界：未开封时 A 只该收到送达确认（RECVMSG），
    /// 开封后才补 READMSG。
    #[tokio::test]
    async fn sealed_message_reaches_a_second_instance_end_to_end() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir_a = test_data_dir("seal-e2e-a");
        let dir_b = test_data_dir("seal-e2e-b");
        let st_a = Arc::new(AppState::new(dir_a.clone()));
        let st_b = Arc::new(AppState::new(dir_b.clone()));
        let sock_a = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let sock_b = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let port_a = sock_a.local_addr().unwrap().port();
        let port_b = sock_b.local_addr().unwrap().port();

        let mut cfg = Config::default();
        cfg.encrypt = true;
        // 这条用例守的是「信封占位 + 手动开封」那条路径，所以显式关掉
        // 默认开启的「自动打开封书」（开关默认值由
        // `auto_open_secret_survives_reopen_and_resave` 与入站用例各自守住）
        cfg.auto_open_secret = false;
        st_a.set_config(cfg.clone());
        st_b.set_config(cfg);

        let ctx_a = NetCtx {
            st: st_a.clone(),
            // A 的套接字留一份给测试自己收包：开封后要断言 A 收到的确实是 READMSG
            sock: sock_a.clone(),
            v6_sock: tokio::sync::Mutex::new(None),
            port: port_a,
        };
        let ctx_b = NetCtx {
            st: st_b.clone(),
            sock: sock_b.clone(),
            v6_sock: tokio::sync::Mutex::new(None),
            port: port_b,
        };

        // 两台机器都绑定回环：会话 key 就是来源 IP，注册时给真实端口
        let key = "127.0.0.1";
        for (st, port) in [(&st_a, port_b), (&st_b, port_a)] {
            st.peers.upsert_peer(PeerInfo {
                key: key.into(),
                ip: key.into(),
                port,
                nickname: "peer".into(),
                group: String::new(),
                host: "peer-host".into(),
                user: "peer".into(),
                last_seen: now_secs(),
                absence: false,
                absence_text: None,
                vs: None,
                encrypt_announced: false,
            });
        }
        // 等价于双方已完成 GETPUBKEY/ANSPUBKEY：各自缓存对方公钥
        st_a.trust
            .remember_peer_key(
                key,
                crate::crypto::CAPA_OUR_SEND,
                &st_b.trust.own_keypair().public_key(),
            )
            .unwrap();
        st_b.trust
            .remember_peer_key(
                key,
                crate::crypto::CAPA_OUR_SEND,
                &st_a.trust.own_keypair().public_key(),
            )
            .unwrap();

        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_b = emitted.clone();
        st_b.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_b.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let records = super::send_message_multi_opts(
            &ctx_a,
            key,
            "封书正文",
            vec![],
            MsgSendOpts {
                secret: true,
                ..Default::default()
            },
        )
        .await
        .expect("发送封书");
        let pkt_no = records[0]["pkt"].as_u64().unwrap() as u32;
        assert_eq!(records[0]["secret"], true);

        let mut buf = [0u8; 8192];
        let (n, from) = tokio::time::timeout(Duration::from_secs(2), sock_b.recv_from(&mut buf))
            .await
            .expect("B 必须收到封书报文")
            .unwrap();
        super::handle_datagram(&ctx_b, &buf[..n], from).await;

        let rec = st_b
            .history
            .find_in_record(key, pkt_no)
            .expect("B 应把封书落库（这正是「对方没收到」会失败的地方）");
        assert_eq!(rec["text"], "封书正文");
        assert_eq!(rec["secret"], true);
        assert_eq!(rec["locked"], false);
        assert_eq!(
            rec["unlocked"], false,
            "关掉「自动打开封书」后无密码封书保持未开封：接收端渲染信封占位而不是正文"
        );
        assert_eq!(rec["read"], false);
        assert_eq!(emitted.load(Ordering::SeqCst), 1, "B 应上屏一条 msg-in");

        // 未开封期间 A 只该收到 SENDCHECK 的送达确认，不能收到已读回执：
        // 官方 recvdlg 也是「开封才回 READMSG」，否则寄件人会看到「已读」，
        // 而对方其实只是收到了一封还没拆的信。
        let mut buf = [0u8; 8192];
        while let Ok(Ok((n, _))) =
            tokio::time::timeout(Duration::from_millis(300), sock_a.recv_from(&mut buf)).await
        {
            let packet = crate::protocol::parse(&buf[..n]).expect("A 收到的报文应可解析");
            assert_ne!(
                packet.command & 0xff,
                crate::protocol::cmd::READMSG,
                "未开封的封书不得回 READMSG"
            );
        }

        // 收件人点「打开（开封）」：正文可见，且到这时才补发这一条 READMSG
        super::unlock_message(&ctx_b, key, pkt_no, None)
            .await
            .expect("无密码封书应可直接开封");
        let rec = st_b
            .history
            .find_in_record(key, pkt_no)
            .expect("开封后记录仍在");
        assert_eq!(rec["unlocked"], true, "开封后正文可见");
        assert_eq!(rec["read"], true, "开封即视为已读");

        let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock_a.recv_from(&mut buf))
            .await
            .expect("开封后 A 应收到 READMSG")
            .unwrap();
        let packet = crate::protocol::parse(&buf[..n]).expect("READMSG 应可解析");
        assert_eq!(
            packet.command & 0xff,
            crate::protocol::cmd::READMSG,
            "开封后补发的必须是这一条已读回执"
        );
        assert_eq!(
            String::from_utf8_lossy(&packet.extra),
            pkt_no.to_string(),
            "READMSG 的附加数据是原 SENDMSG 包编号"
        );

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// 「自动打开封书」（设置项，默认开）：无密码的封书一到就按已开封落库 ——
    /// 收件人不点「开封」也能直接看到正文；`secret` 仍是 true，时间行照旧标
    /// 「封书」，不会退化成一条看不出是封书的普通消息。
    #[tokio::test]
    async fn inbound_sealed_message_is_unsealed_on_arrival_by_default() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("auto-open-secret").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let pkt_no = 665510;
        let mut packet = classic_identity_packet(
            "自动打开的封书".as_bytes(),
            crate::protocol::cmd::SENDMSG
                | crate::protocol::opt::SECRETOPT
                | crate::protocol::opt::READCHECKOPT
                | crate::protocol::opt::UTF8OPT,
        );
        packet.pkt_no = pkt_no;
        let identity = super::classic_payload_identity(&packet);

        super::inbound::sendmsg::handle_sendmsg(
            &ctx, from, &packet, &key, None, &identity, false, None,
        )
        .await
        .unwrap();

        let record = st.history.find_in_record(&key, pkt_no).expect("封书应落库");
        assert_eq!(
            record["unlocked"], true,
            "默认开启自动打开：入站封书落库时就该是已开封"
        );
        assert_eq!(record["locked"], false);
        assert_eq!(
            record["secret"], true,
            "自动打开不改变「这条是封书」的属性（时间行仍要标出来）"
        );
        assert_eq!(record["text"].as_str(), Some("自动打开的封书"));
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 「密码锁」在**本应用的收发两端**是一条真实生效的契约：A 勾选密码锁直发，
    /// 线上报文带 PASSWORDOPT，B 落库时 `locked=true` / `unlocked=false`，
    /// 于是 B 的前端渲染成未开封信封，必须输入口令才能看。
    ///
    /// 注意这条契约的边界：`locked` 只是**收件人客户端**的展示门控，正文本身
    /// 仍是明文（既在线上，也在 B 的 history/*.jsonl 里）。对不认这个标志的
    /// 客户端（官方 IPMsg 在 v3.x 之后移除了 Lock UI、飞秋等）就是直接可见。
    #[tokio::test]
    async fn password_locked_message_arrives_locked_e2e() {
        let dir_a = test_data_dir("pwd-e2e-a");
        let dir_b = test_data_dir("pwd-e2e-b");
        let st_a = Arc::new(AppState::new(dir_a.clone()));
        let st_b = Arc::new(AppState::new(dir_b.clone()));
        let sock_a = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let sock_b = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let port_a = sock_a.local_addr().unwrap().port();
        let port_b = sock_b.local_addr().unwrap().port();

        // A 打开密码功能并设了口令；B 也设了同一口令（双方约定同一口令）
        let mut cfg = Config::default();
        cfg.password_use = true;
        cfg.password = "opensesame".into();
        st_a.set_config(cfg.clone());
        st_b.set_config(cfg);

        let ctx_a = NetCtx {
            st: st_a.clone(),
            sock: sock_a,
            v6_sock: tokio::sync::Mutex::new(None),
            port: port_a,
        };
        let ctx_b = NetCtx {
            st: st_b.clone(),
            sock: sock_b.clone(),
            v6_sock: tokio::sync::Mutex::new(None),
            port: port_b,
        };

        let key = "127.0.0.1";
        for (st, port) in [(&st_a, port_b), (&st_b, port_a)] {
            st.peers.upsert_peer(PeerInfo {
                key: key.into(),
                ip: key.into(),
                port,
                nickname: "peer".into(),
                group: String::new(),
                host: "peer-host".into(),
                user: "peer".into(),
                last_seen: now_secs(),
                absence: false,
                absence_text: None,
                vs: None,
                encrypt_announced: false,
            });
        }
        // 等价于双方已完成 GETPUBKEY/ANSPUBKEY（加密路径下标志位同样要保住）
        st_a.trust
            .remember_peer_key(
                key,
                crate::crypto::CAPA_OUR_SEND,
                &st_b.trust.own_keypair().public_key(),
            )
            .unwrap();
        st_b.trust
            .remember_peer_key(
                key,
                crate::crypto::CAPA_OUR_SEND,
                &st_a.trust.own_keypair().public_key(),
            )
            .unwrap();

        let records = super::send_message_multi_opts(
            &ctx_a,
            key,
            "机密正文",
            vec![],
            MsgSendOpts {
                password: true,
                ..Default::default()
            },
        )
        .await
        .expect("发送密码锁消息");
        let pkt_no = records[0]["pkt"].as_u64().unwrap() as u32;

        let mut buf = [0u8; 8192];
        let (n, from) = tokio::time::timeout(Duration::from_secs(2), sock_b.recv_from(&mut buf))
            .await
            .expect("B 必须收到密码锁报文")
            .unwrap();
        let wire = crate::protocol::parse(&buf[..n]).expect("报文可解析");
        assert_ne!(
            wire.command & crate::protocol::opt::PASSWORDOPT,
            0,
            "密码锁必须真的写到线上报文里"
        );
        super::handle_datagram(&ctx_b, &buf[..n], from).await;

        let rec = st_b.history.find_in_record(key, pkt_no).expect("B 应落库");
        assert_eq!(
            rec["locked"], true,
            "密码锁消息在收件人侧必须是未开封状态，否则对方直接能看"
        );
        assert_eq!(rec["unlocked"], false);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    /// 登记一台回环上的「在线对端」，直发路径才会走网络而不是离线队列。
    fn register_loopback_peer(st: &AppState, port: u16) {
        st.peers.upsert_peer(PeerInfo {
            key: "127.0.0.1".into(),
            ip: "127.0.0.1".into(),
            port,
            nickname: "peer".into(),
            group: String::new(),
            host: "peer-host".into(),
            user: "peer".into(),
            last_seen: now_secs(),
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: false,
        });
    }

    fn sent_sendmsg(peer: &std::net::UdpSocket) -> Vec<crate::protocol::Packet> {
        recv_test_packets(peer)
            .into_iter()
            .filter(|p| p.command & 0xff == crate::protocol::cmd::SENDMSG)
            .collect()
    }

    /// 自己的封书消息不该被当成「对端发来的信封」：点开封必须成功（空操作），
    /// 而不是报「找不到该消息」——出站记录只有 secret、没有 unlocked，
    /// 而 unlock_message 过去只查入站记录。
    #[tokio::test]
    async fn unlock_on_own_sealed_message_is_not_an_error() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("unlock-own-secret").await;
        register_loopback_peer(&st, peer.local_addr().unwrap().port());
        let records = super::send_message_multi_opts(
            &ctx,
            "127.0.0.1",
            "自己发出的封书",
            vec![],
            MsgSendOpts {
                secret: true,
                ..Default::default()
            },
        )
        .await
        .expect("发送封书");
        let pkt = records[0]["pkt"].as_u64().unwrap() as u32;
        assert_eq!(records[0]["secret"], true);
        assert!(
            st.history.find_history_any("127.0.0.1", pkt).is_some(),
            "记录确实在本地历史里"
        );

        super::unlock_message(&ctx, "127.0.0.1", pkt, None)
            .await
            .expect("自己的封书记录不该报「找不到该消息」");
        // 真的不存在的包号仍然要报错，别把「找不到」一并吞掉
        assert!(
            super::unlock_message(&ctx, "127.0.0.1", pkt.wrapping_add(12345), None)
                .await
                .is_err()
        );

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 送达重发（SENDCHECKOPT 未确认，每 4s 一次）必须原样保留封书标志：
    /// 否则对端会在几秒后收到同包号的「普通消息」副本，封书语义被静默降级。
    #[tokio::test]
    async fn retry_resends_sealed_message_with_secretopt() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("retry-secret").await;
        register_loopback_peer(&st, peer.local_addr().unwrap().port());
        let records = super::send_message_multi_opts(
            &ctx,
            "127.0.0.1",
            "重发也要是封书",
            vec![],
            MsgSendOpts {
                secret: true,
                ..Default::default()
            },
        )
        .await
        .expect("发送封书");
        let pkt = records[0]["pkt"].as_u64().unwrap() as u32;
        let first = sent_sendmsg(&peer);
        assert_eq!(first.len(), 1, "首投只有一条 SENDMSG");
        assert_ne!(first[0].command & crate::protocol::opt::SECRETOPT, 0);

        // 队列里登记的重发项必须记住封书标志，并且到期重发仍带 SECRETEXOPT
        let mut item = st
            .outbox
            .retry_for("127.0.0.1")
            .into_iter()
            .find(|i| i.pkt == pkt)
            .expect("纯文本消息应登记送达重发");
        assert!(item.secret, "重发项必须记住封书标志");
        item.ts = item.ts.saturating_sub(super::RETRY_INTERVAL_SECS + 1);
        st.outbox.enqueue_retry(item);
        super::retry_pending_for(Arc::new(ctx), "127.0.0.1").await;

        let resent = sent_sendmsg(&peer);
        assert_eq!(resent.len(), 1, "应重发一条 SENDMSG");
        assert_eq!(resent[0].pkt_no, pkt, "重发沿用原包号");
        assert_ne!(
            resent[0].command & crate::protocol::opt::SECRETOPT,
            0,
            "重发不能把封书降级成普通消息"
        );

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 附件公告同样要送达确认 + 超时重发。
    ///
    /// 这里守的是评审发现的缺口：附件公告只有一次 UDP 投递机会。纯文本带
    /// SENDCHECKOPT，未确认时每 4s 重发同一包号；附件当时既不带 SENDCHECKOPT
    /// （对端不回 RECVMSG，发送端也无从发现丢包）、也不登记重发项，丢一个包就
    /// 永久丢失，对端表现为「连图片气泡都没有，再发一次就好」。
    #[tokio::test]
    async fn attachment_announcement_is_acked_and_retried() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("attach-retry").await;
        register_loopback_peer(&st, peer.local_addr().unwrap().port());

        let send_dir = data_dir.join("send");
        std::fs::create_dir_all(&send_dir).unwrap();
        let img = send_dir.join("剪贴板图片.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let rec = super::send_message(
            &ctx,
            "127.0.0.1",
            "带图的消息",
            vec![img.to_string_lossy().into_owned()],
        )
        .await
        .expect("发送附件");
        let pkt = rec["pkt"].as_u64().unwrap() as u32;
        // 交付可靠性不该顺手给附件加上「已读回执」标签（界面语义保持不变）
        assert_eq!(rec["rcpt"], false, "附件仍不请求已读回执");

        // 1) 公告必须请求送达确认，否则对端不会回 RECVMSG，发送端也无从发现丢包
        let first = sent_sendmsg(&peer);
        assert_eq!(first.len(), 1, "首投只有一条 SENDMSG");
        assert_ne!(
            first[0].command & opt::SENDCHECKOPT,
            0,
            "附件公告也要带 SENDCHECKOPT，对端才会回 RECVMSG"
        );
        assert_ne!(first[0].command & opt::FILEATTACHOPT, 0);
        assert_eq!(
            first[0].command & opt::READCHECKOPT,
            0,
            "附件不请求已读回执"
        );

        // 2) 这一包假设在网络上丢了（测试里不投递给对端）：必须登记了重发项
        let mut item = st
            .outbox
            .retry_for("127.0.0.1")
            .into_iter()
            .find(|i| i.pkt == pkt)
            .expect("附件公告必须登记送达重发，否则丢包后对端永远收不到");
        assert_eq!(item.entries.len(), 1, "重发项要带着附件条目");

        // 3) 到期重发：同包号、同文件 ID、仍然声明 FILEATTACHOPT
        item.ts = item.ts.saturating_sub(super::RETRY_INTERVAL_SECS + 1);
        st.outbox.enqueue_retry(item);
        super::retry_pending_for(Arc::new(ctx), "127.0.0.1").await;

        let resent = sent_sendmsg(&peer);
        assert_eq!(resent.len(), 1, "丢包后必须自动补发一条公告");
        assert_eq!(resent[0].pkt_no, pkt, "重发沿用原包号（对端据此去重）");
        assert_ne!(resent[0].command & opt::FILEATTACHOPT, 0);
        assert_ne!(resent[0].command & opt::SENDCHECKOPT, 0);

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 接收去重（ADR-0004）：同内容只留一份数据、不同内容各留一份、索引失效当未命中。
    #[test]
    fn settle_download_dedups_by_content() {
        let base = test_data_dir("settle-dedup");
        let dir = base.join("dl");
        std::fs::create_dir_all(&dir).unwrap();
        let transfer = crate::state::transfer::TransferStore::new(base.clone());

        let write_tmp = |name: &str, bytes: &[u8]| {
            let p = base.join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };

        // 1) 同内容、不同名 → 共享同一份数据（硬链接同 inode；不支持硬链接的回落是同一路径）
        let a = super::settle_download(
            &dir,
            &write_tmp("a.tmp", b"same-bytes"),
            "one.png",
            &transfer,
        )
        .unwrap();
        let b = super::settle_download(
            &dir,
            &write_tmp("b.tmp", b"same-bytes"),
            "two.png",
            &transfer,
        )
        .unwrap();
        assert!(a.exists());
        assert_eq!(
            a, b,
            "同内容应复用同一路径，不再新建目录入口（跨平台，不依赖硬链接）"
        );
        assert_eq!(std::fs::read(&a).unwrap(), b"same-bytes");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "同内容、同扩展名发两次：接收目录里只该有一个入口"
        );

        // 1b) 同内容但扩展名不同 → 不复用（内联预览按扩展名判 MIME，必须保住）
        let b2 = super::settle_download(
            &dir,
            &write_tmp("b2.tmp", b"same-bytes"),
            "two.bin",
            &transfer,
        )
        .unwrap();
        assert_ne!(b2, a, "扩展名不同不能复用，否则图片/文本按错的类型渲染");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "扩展名不同的那份另存一个入口"
        );

        // 2) 不同内容 → 各留一份
        let c = super::settle_download(&dir, &write_tmp("c.tmp", b"other"), "three.png", &transfer)
            .unwrap();
        assert_ne!(std::fs::read(&c).unwrap(), std::fs::read(&a).unwrap());

        // 3) 索引里的路径失效（用户删了文件）→ 当未命中，重新落一份
        std::fs::remove_file(&a).unwrap();
        let d = super::settle_download(
            &dir,
            &write_tmp("d.tmp", b"same-bytes"),
            "four.png",
            &transfer,
        )
        .unwrap();
        assert!(
            d.exists(),
            "索引失效后应重新落盘，而不是返回一个不存在的路径"
        );
        assert_eq!(std::fs::read(&d).unwrap(), b"same-bytes");

        // 4) 索引确实落盘了（可重建的缓存，但要真的写上）
        assert!(base.join("received_files.json").exists());

        let _ = std::fs::remove_dir_all(&base);
    }
    /// 收件「删了本地那份就再也下不回来」的后端那一半：重复下载必须被允许，
    /// 且历史里的 path 要跟着指向**这一次**落盘的那份。
    ///
    /// 真机问题（2026-10）：对端发来的文件下载过，用户把接收目录里那份删掉之后，
    /// 界面上既没有入口、卡片还显示「已保存」—— 前端那一半是 store.js 的
    /// refreshLocalFiles 与 ChatWindow 里的重新下载链接。后端本来就没有「下过一次
    /// 就拒绝」的门（`download_file_task` 不看历史里的 state），这条用例把它钉住：
    /// 同一（包号, 附件编号）再下第二次要成功，且不造副本（ADR-0004 的内容索引）。
    #[tokio::test]
    async fn redownload_after_local_copy_deleted_succeeds() {
        const BODY: &[u8] = b"quarter-report-v1";
        let (ctx, st, _peer, data_dir) = encipdict_test_ctx("redownload").await;
        let key = "127.0.0.1";

        // 假对端：每接一个连接就吐整份内容再关写端（方言重试可能多连几次）
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut req = [0u8; 2048];
                let _ = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut req)).await;
                let _ = stream.write_all(BODY).await;
                let _ = stream.shutdown().await;
            }
        });

        register_loopback_peer(&st, target.port());
        st.history.log_record(
            key,
            &json!({
                "dir": "in", "kind": "file", "text": "", "ts": now_secs(), "pkt": 601,
                "peer": {"key": key}, "need_read": false, "read": false,
                "files": [{"id": 7, "name": "报表.txt", "size": BODY.len(), "state": "downloading"}],
            }),
        );

        // 1) 第一次下载：落盘 + 历史回写 path
        let first =
            super::download_file_task(&ctx, key, 601, 7, "报表.txt", "7", BODY.len() as u64, false)
                .await
                .expect("第一次下载应当成功");
        assert_eq!(std::fs::read(&first).unwrap(), BODY);
        let rec = st
            .history
            .find_history_pkt(key, 601)
            .expect("历史里应有这条收件记录");
        assert_eq!(rec["files"][0]["state"], json!("done"));
        assert_eq!(
            rec["files"][0]["path"].as_str(),
            Some(first.to_string_lossy().as_ref())
        );

        // 2) 用户把接收目录里那份删掉（界面上就变成了「本地文件已删除」）
        std::fs::remove_file(&first).unwrap();
        assert!(!first.exists());

        // 3) 再下一遍：必须成功，历史 path 指向新落盘的那份
        let second =
            super::download_file_task(&ctx, key, 601, 7, "报表.txt", "7", BODY.len() as u64, false)
                .await
                .expect("删掉本地那份之后必须还能再下一次");
        assert!(second.exists(), "重新下载要真的落盘");
        assert_eq!(std::fs::read(&second).unwrap(), BODY);
        let rec = st.history.find_history_pkt(key, 601).unwrap();
        assert_eq!(rec["files"][0]["state"], json!("done"));
        assert_eq!(
            rec["files"][0]["path"].as_str(),
            Some(second.to_string_lossy().as_ref()),
            "历史要指向新文件，否则卡片会指回那条死路径"
        );
        assert_eq!(
            std::fs::read_dir(data_dir.join("接收文件"))
                .unwrap()
                .count(),
            1,
            "重复下载不该造副本：同内容复用同一份（ADR-0004）"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 对端不在线时点重新下载：后端必须推一条 file-progress 失败事件，并把历史
    /// 回写成 failed —— 否则前端卡片会永远停在「下载中」（那两个早退分支以前只写
    /// 日志就 return Err，界面既没有失败提示、也没有重试入口）。
    #[tokio::test]
    async fn download_failure_when_peer_offline_reaches_frontend() {
        use std::sync::Mutex;

        let (ctx, st, _peer, data_dir) = encipdict_test_ctx("dl-offline").await;
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_in = seen.clone();
        st.set_event(Box::new(move |e, v| {
            seen_in.lock().unwrap().push((e.to_string(), v));
        }));

        let key = "192.0.2.77"; // 从没上线过的对端
        st.history.log_record(
            key,
            &json!({
                "dir": "in", "kind": "file", "text": "", "ts": now_secs(), "pkt": 702,
                "peer": {"key": key}, "need_read": false, "read": false,
                "files": [{"id": 8, "name": "x.txt", "size": 10, "state": "downloading"}],
            }),
        );

        let err = super::download_file_task(&ctx, key, 702, 8, "x.txt", "8", 10, false)
            .await
            .expect_err("对端不在线必须报错");
        assert_eq!(err, "对方不在线");

        let events = std::mem::take(&mut *seen.lock().unwrap());
        let failed: Vec<&Value> = events
            .iter()
            .filter(|(e, _)| e == wire::evt::FILE_PROGRESS)
            .map(|(_, v)| v)
            .collect();
        assert_eq!(
            failed.len(),
            1,
            "必须推一条失败事件：前端卡片据此落到 failed + 可重试"
        );
        assert_eq!(failed[0]["error"], json!("对方不在线"));
        assert_eq!(failed[0]["done"], json!(false));
        assert_eq!(failed[0]["pkt"], json!(702));
        assert_eq!(failed[0]["file_id"], json!(8));

        let rec = st.history.find_history_pkt(key, 702).unwrap();
        assert_eq!(
            rec["files"][0]["state"],
            json!("failed"),
            "历史也要落到 failed，重开会话不能又显示下载中"
        );

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 「接收目录建不出来」同样要收尾：卡片落到 failed，不是挂在下载中。
    #[tokio::test]
    async fn download_failure_when_download_dir_unusable_reaches_frontend() {
        use std::sync::Mutex;

        let (ctx, st, _peer, data_dir) = encipdict_test_ctx("dl-nodir").await;
        std::fs::create_dir_all(&data_dir).unwrap();
        // 让 mkdir 必然失败：下载目录的父路径是一个普通文件
        let blocker = data_dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let mut cfg = st.config();
        cfg.download_dir = blocker.join("dl").to_string_lossy().into_owned();
        st.set_config(cfg);

        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_in = seen.clone();
        st.set_event(Box::new(move |e, v| {
            seen_in.lock().unwrap().push((e.to_string(), v));
        }));
        register_loopback_peer(&st, 2425); // 对端有地址：失败点只在建目录

        let err = super::download_file_task(&ctx, "127.0.0.1", 703, 9, "y.txt", "9", 5, false)
            .await
            .expect_err("目录建不出来必须报错");
        assert!(
            err.contains("创建接收目录失败"),
            "失败原因要原样带出来，实际：{err}"
        );

        let events = std::mem::take(&mut *seen.lock().unwrap());
        let failed: Vec<&Value> = events
            .iter()
            .filter(|(e, _)| e == wire::evt::FILE_PROGRESS)
            .map(|(_, v)| v)
            .collect();
        assert_eq!(failed.len(), 1, "建不出目录也要推失败事件");
        assert_eq!(failed[0]["done"], json!(false));
        assert!(failed[0]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("创建接收目录失败"));

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 补发节奏的判据（合并后唯一一处）：预握手快节奏到上限转慢节奏、已有钥匙只在
    /// 「太久没确认/从未确认」时慢节奏确认一次。纯函数，覆盖得快也改得放心。
    #[test]
    fn key_ping_plan_covers_fast_slow_and_refresh() {
        use super::{key_ping_plan, KeyPing, HANDSHAKE_RETRY_MAX, KEY_REFRESH_INTERVAL_SECS};

        // 还没有钥匙：前 MAX 次快节奏，之后慢节奏（不是停下）
        for n in 0..HANDSHAKE_RETRY_MAX {
            assert_eq!(
                key_ping_plan(false, n, None),
                Some(KeyPing::Fast),
                "第 {n} 次应快节奏"
            );
        }
        assert_eq!(
            key_ping_plan(false, HANDSHAKE_RETRY_MAX, None),
            Some(KeyPing::Slow),
            "用满上限后转慢节奏，不再彻底停下"
        );

        // 已有钥匙：只有「太久没确认」或「从未确认」才确认一次
        assert_eq!(
            key_ping_plan(true, 99, None),
            Some(KeyPing::Slow),
            "从未确认 → 该确认"
        );
        assert_eq!(key_ping_plan(true, 99, Some(0)), None, "刚确认过 → 不动");
        assert_eq!(
            key_ping_plan(true, 99, Some(KEY_REFRESH_INTERVAL_SECS - 1)),
            None
        );
        assert_eq!(
            key_ping_plan(true, 99, Some(KEY_REFRESH_INTERVAL_SECS)),
            Some(KeyPing::Slow)
        );
    }

    #[tokio::test]
    async fn decrypt_err_pending_attachment_reencrypts_with_stable_packet_and_file_id() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("decrypt-err-offline").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let mut cfg = st.config();
        cfg.encrypt = true;
        st.set_config(cfg);
        let old = st.trust.own_keypair();
        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &old.public_key())
            .unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let attachment = data_dir.join("note.txt");
        std::fs::write(&attachment, b"test attachment").unwrap();
        let record = super::send_message(
            &ctx,
            &key,
            "offline private",
            vec![attachment.to_string_lossy().into_owned()],
        )
        .await
        .unwrap();
        let packet_no = record["pkt"].as_u64().unwrap() as u32;
        register_loopback_peer(&st, from.port());
        super::flush_pending_for(&ctx, &key).await;
        let first = sent_sendmsg(&peer).pop().unwrap();
        let first_plain = crate::crypto::open_message(
            &old,
            std::str::from_utf8(&first.extra).unwrap(),
            &[old.public_key()],
            packet_no,
        )
        .unwrap()
        .plain;
        assert_eq!(st.outbox.pending_for(&key)[0].attempts, 1);
        // Repeated presence announcements cannot immediately duplicate a delivery.
        super::flush_pending_for(&ctx, &key).await;
        assert!(sent_sendmsg(&peer).is_empty());
        let mut error = crate::protocol::Packet::new(crate::protocol::cmd::SENDMSG);
        error.extra = b"==== AutoReply(DecryptErr) ====\nMy PubKey is updated".to_vec();
        handle_datagram(&ctx, &error.encode("peer", "peer-host"), from).await;
        recv_test_packets(&peer);
        let mut item = st.outbox.take_pending(&key).pop().unwrap();
        item.last_sent = 0;
        st.outbox.enqueue_pending(item);
        super::flush_pending_for(&ctx, &key).await;
        assert!(
            sent_sendmsg(&peer).is_empty(),
            "pending encrypted messages must wait for the replacement key"
        );
        // Reload persisted state to cover restart during the handshake.
        st.outbox.load_pending();
        assert!(st.outbox.pending_for(&key)[0].require_encryption);
        let fresh = crate::crypto::KeyPair::generate().unwrap();
        let mut answer = crate::protocol::Packet::new(crate::protocol::cmd::ANSPUBKEY);
        answer.extra =
            crate::crypto::build_anspubkey(crate::crypto::CAPA_OUR_SEND, &fresh).into_bytes();
        handle_datagram(&ctx, &answer.encode("peer", "peer-host"), from).await;
        super::flush_pending_for(&ctx, &key).await;
        let second = sent_sendmsg(&peer).pop().unwrap();
        assert_eq!(second.pkt_no, packet_no);
        let second_plain = crate::crypto::open_message(
            &fresh,
            std::str::from_utf8(&second.extra).unwrap(),
            &[old.public_key()],
            packet_no,
        )
        .unwrap()
        .plain;
        assert_eq!(
            first_plain, second_plain,
            "attachment IDs and delayed footer must remain stable through rotation and restart"
        );
        assert_ne!(
            st.history.find_history_any(&key, packet_no).unwrap()["delivered"],
            true
        );
        let mut ack = crate::protocol::Packet::new(crate::protocol::cmd::RECVMSG);
        ack.extra = packet_no.to_string().into_bytes();
        handle_datagram(&ctx, &ack.encode("peer", "peer-host"), from).await;
        assert!(st.outbox.pending_for(&key).is_empty());
        assert_eq!(
            st.history.find_history_any(&key, packet_no).unwrap()["delivered"],
            true
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn offline_sealing_failure_keeps_pending_without_plaintext_fallback() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("offline-seal-fail").await;
        let key = "127.0.0.1";
        let mut cfg = st.config();
        cfg.encrypt = true;
        st.set_config(cfg);
        st.trust
            .remember_peer_key(
                key,
                crate::crypto::CAPA_OUR_SEND,
                &st.trust.own_keypair().public_key(),
            )
            .unwrap();
        super::send_message(&ctx, key, &"private".repeat(1000), vec![])
            .await
            .unwrap();
        register_loopback_peer(&st, peer.local_addr().unwrap().port());
        super::flush_pending_for(&ctx, key).await;
        assert!(sent_sendmsg(&peer).is_empty());
        assert_eq!(st.outbox.pending_for(key).len(), 1);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn exhausted_online_retry_stops_without_false_delivery_or_offline_requeue() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("retry-exhausted").await;
        let key = "127.0.0.1";
        register_loopback_peer(&st, peer.local_addr().unwrap().port());
        let record = super::send_message(&ctx, key, "unacknowledged", vec![])
            .await
            .unwrap();
        sent_sendmsg(&peer);
        let mut item = st.outbox.retry_for(key).pop().unwrap();
        item.attempts = super::RETRY_MAX;
        item.ts = 0;
        st.outbox.enqueue_retry(item);
        super::retry_pending_for(Arc::new(ctx), key).await;
        assert!(sent_sendmsg(&peer).is_empty());
        assert!(st.outbox.retry_for(key).is_empty());
        st.outbox.demote_retry_to_pending(key);
        assert!(st.outbox.pending_for(key).is_empty());
        assert_ne!(
            st.history
                .find_history_any(key, record["pkt"].as_u64().unwrap() as u32)
                .unwrap()["delivered"],
            true
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn decrypt_err_retry_waits_for_new_key_without_plaintext_or_false_delivery() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("decrypt-err-outbox").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        register_loopback_peer(&st, from.port());
        let mut cfg = st.config();
        cfg.encrypt = true;
        st.set_config(cfg);
        st.trust
            .remember_peer_key(
                &key,
                crate::crypto::CAPA_OUR_SEND,
                &st.trust.own_keypair().public_key(),
            )
            .unwrap();
        let record = super::send_message(&ctx, &key, "private retry", vec![])
            .await
            .unwrap();
        let packet_no = record["pkt"].as_u64().unwrap() as u32;
        assert_ne!(
            sent_sendmsg(&peer)[0].command & crate::protocol::opt::ENCRYPTOPT,
            0
        );
        let mut error = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG | crate::protocol::opt::SENDCHECKOPT,
        );
        error.extra = b"==== AutoReply(DecryptErr) ====\nMy PubKey is updated".to_vec();
        let wire = error.encode("peer", "peer-host");
        handle_datagram(&ctx, &wire, from).await;
        recv_test_packets(&peer);
        assert!(st.trust.peer_pubkey(&key).is_none());
        let mut item = st.outbox.retry_for(&key).pop().unwrap();
        item.ts = 0;
        st.outbox.enqueue_retry(item);
        let ctx = Arc::new(ctx);
        super::retry_pending_for(ctx.clone(), &key).await;
        assert!(
            sent_sendmsg(&peer).is_empty(),
            "missing replacement key must never expose plaintext"
        );
        assert!(
            super::send_message(&ctx, &key, "another private message", vec![])
                .await
                .is_err()
        );
        assert!(
            sent_sendmsg(&peer).is_empty(),
            "new messages must not bypass an active key refresh"
        );
        assert_ne!(
            st.history.find_history_any(&key, packet_no).unwrap()["delivered"],
            true
        );
        let fresh = crate::crypto::KeyPair::generate().unwrap();
        let mut answer = crate::protocol::Packet::new(crate::protocol::cmd::ANSPUBKEY);
        answer.extra =
            crate::crypto::build_anspubkey(crate::crypto::CAPA_OUR_SEND, &fresh).into_bytes();
        handle_datagram(&ctx, &answer.encode("peer", "peer-host"), from).await;
        // A retransmitted error report must not evict the replacement key.
        handle_datagram(&ctx, &wire, from).await;
        assert_eq!(st.trust.peer_pubkey(&key), Some(fresh.public_key()));
        let mut item = st.outbox.retry_for(&key).pop().unwrap();
        item.ts = 0;
        st.outbox.enqueue_retry(item);
        super::retry_pending_for(ctx.clone(), &key).await;
        let resent = sent_sendmsg(&peer);
        assert_eq!(resent.len(), 1);
        assert_eq!(resent[0].pkt_no, packet_no);
        assert_ne!(resent[0].command & crate::protocol::opt::ENCRYPTOPT, 0);
        let opened = crate::crypto::open_message(
            &fresh,
            std::str::from_utf8(&resent[0].extra).unwrap(),
            &[st.trust.own_keypair().public_key()],
            packet_no,
        )
        .unwrap();
        assert_eq!(opened.plain, b"private retry");
        assert_ne!(
            st.history.find_history_any(&key, packet_no).unwrap()["delivered"],
            true
        );
        let mut ack = crate::protocol::Packet::new(crate::protocol::cmd::RECVMSG);
        ack.extra = packet_no.to_string().into_bytes();
        handle_datagram(&ctx, &ack.encode("peer", "peer-host"), from).await;
        assert!(st.outbox.retry_for(&key).is_empty());
        assert_eq!(
            st.history.find_history_any(&key, packet_no).unwrap()["delivered"],
            true
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 对端密钥轮换的自愈（实测驱动）：原版 IPMsg 解不开密文时会回一条正文含
    /// `AutoReply(DecryptErr)` 的自动回复。我方若还持有**过期**公钥缓存，预握手就不会再跑
    /// （它只挑 peer_pubkey 为空的对端），于是变成「每条都发不出去」。
    /// 断言：收到该回复 → 撤掉缓存 + 补发 GETPUBKEY；同时不误伤、且幂等。
    #[tokio::test]
    async fn decrypt_err_autoreply_withdraws_stale_key_and_refetches() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("decrypt-err-recover").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let mut cfg = crate::state::Config::default();
        cfg.encrypt = true;
        st.set_config(cfg.clone());

        // 前置：缓存里有一把（过期的）对端公钥
        let (capa, pubk) = crate::crypto::parse_anspubkey(&crate::crypto::build_anspubkey(
            0,
            &st.trust.own_keypair(),
        ))
        .expect("构造公钥");
        st.trust.remember_peer_key(&key, capa, &pubk).unwrap();
        assert!(st.trust.peer_pubkey(&key).is_some(), "前置：缓存里有钥匙");

        let getpubkeys = |peer: &std::net::UdpSocket| {
            recv_test_packets(peer)
                .iter()
                .filter(|p| p.command & 0xff == crate::protocol::cmd::GETPUBKEY)
                .count()
        };

        // 1) 普通正文：不动缓存
        super::maybe_recover_stale_peer_key(&ctx, from, &key, "hello", &cfg).await;
        assert!(st.trust.peer_pubkey(&key).is_some(), "普通正文不该撤缓存");
        assert_eq!(getpubkeys(&peer), 0, "普通正文不该发 GETPUBKEY");

        // 2) 裸 token（用户可能自己打出来）：也不动
        super::maybe_recover_stale_peer_key(&ctx, from, &key, "DecryptErr", &cfg).await;
        assert!(st.trust.peer_pubkey(&key).is_some(), "裸 token 不构成判据");

        // 3) 真正的自动回复：撤缓存 + 补发 GETPUBKEY
        super::maybe_recover_stale_peer_key(
            &ctx,
            from,
            &key,
            " ==== AutoReply(DecryptErr) ====\n  My PubKey is updated, I can't",
            &cfg,
        )
        .await;
        assert!(st.trust.peer_pubkey(&key).is_none(), "过期公钥缓存必须撤掉");
        assert_eq!(getpubkeys(&peer), 1, "要立刻补发一条 GETPUBKEY 去取新钥匙");

        // 4) 幂等：缓存已空，再来一条不会重复取（避免被对端刷包）
        super::maybe_recover_stale_peer_key(&ctx, from, &key, "AutoReply(DecryptErr)", &cfg).await;
        assert_eq!(getpubkeys(&peer), 0, "撤过一次后不再重复取公钥");

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 周期性确认（ADR-0006 第 3 条）：缓存里有钥匙、但**很久没确认或从未确认**（进程刚起来、
    /// 缓存来自磁盘）的对端，会被补发 GETPUBKEY 重新确认；有独立限频（不刷爆对端）；
    /// 并且**不**消耗 PLAIN_PROBE_BUDGET（那条预算判「对端能力」，会把对端标成明文）。
    #[test]
    fn key_needs_refresh_only_when_never_confirmed_or_too_old() {
        assert!(super::key_needs_refresh(None), "从未确认 → 该确认");
        assert!(!super::key_needs_refresh(Some(0)), "刚确认过 → 不动");
        assert!(
            !super::key_needs_refresh(Some(super::KEY_REFRESH_INTERVAL_SECS - 1)),
            "还没到间隔 → 不动"
        );
        assert!(
            super::key_needs_refresh(Some(super::KEY_REFRESH_INTERVAL_SECS)),
            "到间隔 → 该确认"
        );
    }

    #[tokio::test]
    async fn stale_cached_peer_key_is_refreshed_without_touching_probe_budget() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("key-refresh").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let mut cfg = crate::state::Config::default();
        cfg.encrypt = true;
        st.set_config(cfg);
        st.peers.upsert_peer(PeerInfo {
            key: key.clone(),
            ip: key.clone(),
            port: from.port(),
            nickname: "peer".into(),
            group: String::new(),
            host: "h".into(),
            user: "u".into(),
            last_seen: now_secs(),
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: true,
        });

        let (capa, pubk) = crate::crypto::parse_anspubkey(&crate::crypto::build_anspubkey(
            0,
            &st.trust.own_keypair(),
        ))
        .expect("构造公钥");

        // 1) 钥匙是新鲜的（刚采纳）→ 不该补发（别刷对端）
        st.trust.remember_peer_key(&key, capa, &pubk).unwrap();
        assert_eq!(
            super::handshake_sweep(&ctx).await,
            0,
            "刚确认过的钥匙不重取"
        );
        assert!(recv_test_packets(&peer).is_empty(), "没有包发出去");

        // 2) 抹掉新鲜度记录（= 缓存来自磁盘、进程内从未确认）→ 补发一条确认
        st.trust.forget_key_seen_for_test(&key);
        assert_eq!(
            super::handshake_sweep(&ctx).await,
            1,
            "未知新鲜度就该确认一次"
        );
        let got = recv_test_packets(&peer);
        assert_eq!(
            got.iter()
                .filter(|p| p.command & 0xff == crate::protocol::cmd::GETPUBKEY)
                .count(),
            1,
            "补发的正是 GETPUBKEY"
        );
        assert_eq!(st.trust.probe_count(&key), 0, "周期确认不消耗探测预算");
        assert!(
            !st.trust.peer_marked_plain(&key),
            "周期确认不该把支持加密的对端标记成明文"
        );

        // 3) 独立限频：紧接着再扫不会重复补发（避免被不回应的对端刷爆）
        assert_eq!(super::handshake_sweep(&ctx).await, 0, "限频生效");
        assert!(recv_test_packets(&peer).is_empty(), "限频后没有新包");

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 预握手重试：宣告了加密却没有公钥的对端，会被 sweep 补发 GETPUBKEY；到上限后
    /// 停下（等下一轮宣告/下一条消息按本轮重来），并且**不**消耗探测预算、**不**把对端
    /// 标记成明文 —— 那条线判的是「对端能力」，不该由链路丢包决定。
    #[tokio::test]
    async fn handshake_sweep_retries_until_capped_without_marking_plain() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("handshake-retry").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let mut cfg = crate::state::Config::default();
        cfg.encrypt = true;
        st.set_config(cfg);
        st.peers.upsert_peer(PeerInfo {
            key: key.clone(),
            ip: key.clone(),
            port: from.port(),
            nickname: "peer".into(),
            group: String::new(),
            host: "h".into(),
            user: "u".into(),
            last_seen: now_secs(),
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: true,
        });

        let mut sent = 0usize;
        for _ in 0..HANDSHAKE_RETRY_MAX + 3 {
            sent += super::handshake_sweep(&ctx).await;
        }
        assert_eq!(
            sent, HANDSHAKE_RETRY_MAX as usize,
            "补发到上限就停，不无限探测"
        );
        assert_eq!(
            st.trust.probe_count(&key),
            0,
            "重试不消耗 PLAIN_PROBE_BUDGET"
        );
        assert!(
            !st.trust.peer_marked_plain(&key),
            "重试不该把支持加密的对端标记成明文"
        );

        let got = recv_test_packets(&peer)
            .iter()
            .filter(|p| p.command & 0xff == crate::protocol::cmd::GETPUBKEY)
            .count();
        assert_eq!(got, HANDSHAKE_RETRY_MAX as usize, "GETPUBKEY 真的发出去了");

        // 对端下一轮宣告（或下一条消息）之后按本轮重新计
        st.trust.reset_handshake_retries(&key);
        assert_eq!(
            super::handshake_sweep(&ctx).await,
            1,
            "重新宣告后可以再来一轮"
        );

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 送达确认（RECVMSG）落成「已送达」中间态，已读仍只由 READMSG 翻转。
    ///
    /// 官方 Windows 客户端对普通消息只回 RECVMSG、从不回 READMSG（`recvdlg.cpp`
    /// 的 READMSG 只在封书开封时发），没有这个中间态，气泡就永远挂在「未读」——
    /// 真机表现为「给原生客户端发消息，本端无法及时已读」。

    /// 每个事件真实发出来的 payload 键，必须落在 `wire::fields` 的声明里（候选 1 下半）。
    ///
    /// 载荷是 `json!` 手拼的，形状没法由类型保证；这条对着**真实 emitter** 抓一次：
    /// 改名的键会落到声明之外被抓住，而 file-progress 的可选字段（path/error/enc）
    /// 因为声明取并集、测试只查 ⊆ 而不受影响。
    ///
    /// 覆盖 9/11：`open-unread` / `open-chat` 由 lib.rs 的托盘与原生通知路径发出
    /// （要 AppHandle），单元测试驱动不到 —— 那两条的形状由前端的 characterization 网守着。
    #[tokio::test]
    async fn event_payload_keys_are_declared() {
        use std::sync::Mutex;

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("wire-payload").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        // 不预先注册对端：BR_ENTRY 只在**新**对端时才发 users-updated，
        // 让它自己走一遍「首见注册 + 通知列表变了」
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_in = seen.clone();
        st.set_event(Box::new(move |e, v| {
            seen_in.lock().unwrap().push((e.to_string(), v));
        }));

        /// 抓到的某事件载荷里，每个键都必须声明过；没抓到算失败
        fn check(seen: &Arc<Mutex<Vec<(String, Value)>>>, event: &str) {
            let taken = std::mem::take(&mut *seen.lock().unwrap());
            let payloads: Vec<Value> = taken
                .into_iter()
                .filter(|(e, _)| e == event)
                .map(|(_, v)| v)
                .collect();
            assert!(
                !payloads.is_empty(),
                "没抓到「{event}」的事件，驱动路径失效了"
            );
            let declared = crate::wire::declared_fields(event).expect("事件未声明字段");
            for v in payloads {
                if let Some(obj) = v.as_object() {
                    for k in obj.keys() {
                        assert!(
                            declared.contains(&k.as_str()),
                            "「{event}」的载荷里有未声明的键 {k}（改名了？同步 wire::fields）"
                        );
                    }
                }
            }
        }

        // 1) users-updated：有人上线
        let mut entry = crate::protocol::Packet::new(crate::protocol::cmd::BR_ENTRY);
        entry.extra = crate::protocol::build_entry_extra("peer", "grp", "utf8");
        handle_datagram(&ctx, &entry.encode("peer", "peer-host"), from).await;
        check(&seen, wire::evt::USERS_UPDATED);

        // 2) msg-in：收到一条文本
        let mut sendmsg = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG | crate::protocol::opt::UTF8OPT,
        );
        sendmsg.extra = b"hi".to_vec();
        let identity = super::classic_payload_identity(&sendmsg);
        super::inbound::sendmsg::handle_sendmsg(
            &ctx, from, &sendmsg, &key, None, &identity, false, None,
        )
        .await
        .unwrap();
        check(&seen, wire::evt::MSG_IN);

        // 3) msg-out：广播（本地也进广播信箱）
        super::broadcast_message(&ctx, "hi").await.unwrap();
        check(&seen, wire::evt::MSG_OUT);

        // 4~7) 回执与撤回都要求历史里有对应记录。**一条记录只喂一种回执**：
        // READMSG 会顺带把 delivered 置上，共用一条会让后面的 RECVMSG 不再翻转、不发事件。
        for pkt in [501u32, 502, 503] {
            st.history.log_record(
                &key,
                &json!({"dir": "out", "kind": "text", "text": "x", "files": [], "ts": now_secs(),
                        "pkt": pkt, "peer": {"key": key}, "rcpt": true, "read": false,
                        "delivered": false, "secret": true, "locked": false}),
            );
        }
        for (cmd_name, pkt, expect) in [
            (crate::protocol::cmd::READMSG, 501u32, wire::evt::MSG_READ),
            (crate::protocol::cmd::RECVMSG, 502, wire::evt::MSG_DELIVERED),
            (crate::protocol::cmd::DELMSG, 503, wire::evt::MSG_RECALLED),
        ] {
            let mut p = crate::protocol::Packet::new(cmd_name);
            p.extra = pkt.to_string().into_bytes();
            handle_datagram(&ctx, &p.encode("peer", "peer-host"), from).await;
            check(&seen, expect);
        }
        // 开封只轮得到入站消息（自己的记录没有「开封」一说）
        st.history.log_record(
            &key,
            &json!({"dir": "in", "kind": "text", "text": "x", "files": [], "ts": now_secs(),
                    "pkt": 504, "peer": {"key": key}, "need_read": false, "read": false,
                    "secret": true, "locked": false, "unlocked": false}),
        );
        super::unlock_message(&ctx, &key, 504, None).await.unwrap();
        check(&seen, wire::evt::MSG_UNLOCKED);

        // 8) absence-info：对端的不在通知文
        let mut absence = crate::protocol::Packet::new(crate::protocol::cmd::SENDABSENCEINFO);
        absence.extra = b"busy".to_vec();
        handle_datagram(&ctx, &absence.encode("peer", "peer-host"), from).await;
        check(&seen, wire::evt::ABSENCE_INFO);

        // 9) file-progress：下载完成与失败两种发法（进度/加密流那三种共用同一份并集）
        super::emit_download_done(&ctx, &key, 601, 7, std::path::Path::new("/tmp/x.png"), 12);
        check(&seen, wire::evt::FILE_PROGRESS);
        super::fail_download(&ctx, &key, 602, 8, "boom");
        check(&seen, wire::evt::FILE_PROGRESS);

        // 声明表覆盖全部 11 个事件（新增事件时别忘了同时在 fields 里声明）
        for name in wire::evt::ALL {
            assert!(
                crate::wire::declared_fields(name).is_some(),
                "{name} 没有字段声明"
            );
        }

        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// 对方离线时入队、上线后重投的封书消息同样要保持封书语义
    /// （本地留痕 + 线上标志都不能降级）。
    #[tokio::test]
    async fn offline_sealed_message_keeps_secret_when_flushed() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("offline-secret").await;
        // 对端尚不在线：走待投递队列
        let records = super::send_message_multi_opts(
            &ctx,
            "127.0.0.1",
            "离线封书",
            vec![],
            MsgSendOpts {
                secret: true,
                ..Default::default()
            },
        )
        .await
        .expect("离线入队");
        let pkt = records[0]["pkt"].as_u64().unwrap() as u32;
        assert_eq!(records[0]["queued"], true);
        assert_eq!(records[0]["secret"], true, "离线留痕也要保住封书语义");

        register_loopback_peer(&st, peer.local_addr().unwrap().port());
        super::flush_pending_for(&ctx, "127.0.0.1").await;

        let flushed = sent_sendmsg(&peer);
        assert_eq!(flushed.len(), 1, "应重投一条 SENDMSG");
        assert_eq!(flushed[0].pkt_no, pkt);
        assert_ne!(
            flushed[0].command & crate::protocol::opt::SECRETOPT,
            0,
            "离线重投不能把封书降级成普通消息"
        );

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn classic_passwordopt_identity_conflict_resets_read_unlock_and_file_state() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("classic-password-conflict").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let pkt_no = 665504;
        let extra = b"protected file\x0010:report.txt:20:1234:1:\x07";
        let base_command = crate::protocol::cmd::SENDMSG
            | crate::protocol::opt::SECRETOPT
            | crate::protocol::opt::FILEATTACHOPT
            | crate::protocol::opt::UTF8OPT;
        let mut first = classic_identity_packet(extra, base_command);
        first.pkt_no = pkt_no;
        let first_identity = super::classic_payload_identity(&first);
        super::inbound::sendmsg::handle_sendmsg(
            &ctx,
            from,
            &first,
            &key,
            None,
            &first_identity,
            false,
            None,
        )
        .await
        .unwrap();
        st.history.mark_in_read(&key, &[pkt_no]);
        st.history.update_history_file(&key, pkt_no, 10, |file| {
            file["state"] = "done".into();
            file["path"] = "/tmp/old-report.txt".into();
            file["error"] = "old runtime error".into();
        });
        // 显式开封：无密码封书入站后不再自动解锁（正文要等收件人点开封），
        // 这里先把记录造成「已读 + 已开封」，下面才验证身份冲突会把它重置回去
        super::unlock_message(&ctx, &key, pkt_no, None)
            .await
            .unwrap();
        assert_eq!(
            st.history.find_in_record(&key, pkt_no).unwrap()["unlocked"],
            true
        );

        let mut replacement = first.clone();
        replacement.command |= crate::protocol::opt::PASSWORDOPT;
        let replacement_identity = super::classic_payload_identity(&replacement);
        assert_ne!(first_identity, replacement_identity);
        super::inbound::sendmsg::handle_sendmsg(
            &ctx,
            from,
            &replacement,
            &key,
            None,
            &replacement_identity,
            false,
            None,
        )
        .await
        .unwrap();

        let record = st.history.find_in_record(&key, pkt_no).unwrap();
        assert_eq!(record["read"], false);
        assert_eq!(record["locked"], true);
        assert_eq!(record["unlocked"], false);
        assert_eq!(record["files"][0]["state"], "pending");
        assert!(record["files"][0].get("path").is_none());
        assert!(record["files"][0].get("error").is_none());
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn broadcast_message_lands_in_the_mailbox_as_sent() {
        let (ctx, st, _peer, data_dir) = encipdict_test_ctx("broadcast-out").await;
        // 广播只发往广播地址与在线成员：这里登记一个本机 UDP 接收端当成员，
        // 才能既验证真发出去了、又不依赖真实网卡
        let listener = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let listen_addr = listener.local_addr().unwrap();
        st.peers.upsert_peer(PeerInfo {
            key: "127.0.0.1".into(),
            ip: "127.0.0.1".into(),
            port: listen_addr.port(),
            nickname: "peer".into(),
            group: String::new(),
            host: "peer-host".into(),
            user: "peer".into(),
            last_seen: now_secs(),
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: false,
        });
        let mut cfg = crate::state::Config::default();
        cfg.nickname = "daye".into();
        st.set_config(cfg);

        let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let emitted_out = emitted.clone();
        st.set_event(Box::new(move |event, value| {
            if event == "msg-out" {
                emitted_out.lock().unwrap().push(value);
            }
        }));

        super::broadcast_message(&ctx, "全体注意").await.unwrap();

        // 真的发出去了
        let mut buf = [0u8; 1024];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), listener.recv_from(&mut buf))
            .await
            .expect("广播应到达在线成员")
            .unwrap();
        let pkt = crate::protocol::parse(&buf[..n]).expect("可解析的 IPMsg 报文");
        assert_ne!(pkt.command & crate::protocol::opt::BROADCASTOPT, 0);

        // 且落进「广播」信箱，方向是 out、带着自己的身份，界面才能显示在右侧
        let record = st
            .history
            .find_history_any(crate::state::BROADCAST_SESSION_KEY, pkt.pkt_no)
            .expect("自己发的广播也要留在广播信箱里");
        assert_eq!(record["dir"].as_str(), Some("out"));
        assert_eq!(record["broadcast"].as_bool(), Some(true));
        assert_eq!(record["text"].as_str(), Some("全体注意"));
        assert_eq!(record["peer"]["nickname"].as_str(), Some("daye"));
        // 走 msg-out 而不是 msg-in：否则前端会把广播气泡当对端消息渲染
        let events = emitted.lock().unwrap();
        assert_eq!(events.len(), 1, "应发出一条出站事件");
        assert_eq!(
            events[0]["key"].as_str(),
            Some(crate::state::BROADCAST_SESSION_KEY)
        );
        let session = st
            .history
            .list_sessions()
            .into_iter()
            .find(|s| s.key == crate::state::BROADCAST_SESSION_KEY)
            .expect("广播信箱常驻");
        assert!(session.pinned);
        assert!(session.last_ts > 0, "发完广播，信箱时间要刷新");

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn broadcast_sendmsg_keeps_sender_identity_in_the_mailbox() {
        let (ctx, st, _peer, data_dir) = encipdict_test_ctx("broadcast-sender-ip").await;
        let pkt_no = 771001;
        let mut packet = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG | crate::protocol::opt::BROADCASTOPT,
        )
        .with_pkt_no(pkt_no);
        packet.user = "ubuntu".into();
        packet.host = "john-VMware-Virtual-Platform".into();
        packet.extra = b"Hello".to_vec();
        let from: std::net::SocketAddr = "192.168.2.115:2425".parse().unwrap();
        let key = from.ip().to_string();

        let identity = super::classic_payload_identity(&packet);
        super::inbound::sendmsg::handle_sendmsg(
            &ctx, from, &packet, &key, None, &identity, false, None,
        )
        .await
        .unwrap();

        // 进「广播」信箱，但记录里留着真实发送方，气泡才显示得出是谁发的
        let record = st
            .history
            .find_history_pkt(crate::state::BROADCAST_SESSION_KEY, pkt_no)
            .expect("广播记录应落在广播信箱");
        assert_eq!(record["broadcast"].as_bool(), Some(true));
        assert_eq!(record["peer"]["ip"].as_str(), Some("192.168.2.115"));
        assert_eq!(record["peer"]["nickname"].as_str(), Some("ubuntu"));
        // 广播发送方不因此进入在线名单（存在性只由上线类报文维护）
        assert!(st.peers.get(&key).is_none());

        // 中栏：广播信箱常驻且置顶，但条目本身不挂发送方身份（固定显示「广播」）
        let session = st
            .history
            .list_sessions()
            .into_iter()
            .find(|s| s.key == crate::state::BROADCAST_SESSION_KEY)
            .expect("广播信箱常驻");
        assert!(session.pinned, "置顶常驻");
        assert_eq!(session.nickname, "", "不随发送方改名");
        assert_eq!(session.last_ts, record["ts"].as_u64().unwrap());

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn broadcast_sendmsg_uses_known_sender_nickname() {
        let (ctx, st, _peer, data_dir) = encipdict_test_ctx("broadcast-known-name").await;
        let from: std::net::SocketAddr = "192.168.2.115:2425".parse().unwrap();
        let key = from.ip().to_string();
        st.peers.insert_for_test(crate::state::PeerInfo {
            key: key.clone(),
            ip: key.clone(),
            port: from.port(),
            nickname: "张三".into(),
            group: "开发".into(),
            host: "workstation".into(),
            user: "ubuntu".into(),
            last_seen: 1,
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: false,
        });
        let mut packet = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG | crate::protocol::opt::BROADCASTOPT,
        )
        .with_pkt_no(771002);
        packet.user = "ubuntu".into();
        packet.extra = b"Hello".to_vec();
        let identity = super::classic_payload_identity(&packet);
        super::inbound::sendmsg::handle_sendmsg(
            &ctx, from, &packet, &key, None, &identity, false, None,
        )
        .await
        .unwrap();
        let record = st
            .history
            .find_history_pkt(crate::state::BROADCAST_SESSION_KEY, 771002)
            .expect("广播记录应落在广播信箱");
        assert_eq!(record["peer"]["nickname"].as_str(), Some("张三"));
        assert_eq!(record["peer"]["ip"].as_str(), Some(key.as_str()));
        assert_eq!(st.peers.get(&key).unwrap().last_seen, 1);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn passwordopt_stays_locked_when_local_password_is_disabled() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("password-disabled").await;
        let mut cfg = crate::state::Config::default();
        cfg.password_use = false;
        cfg.password.clear();
        st.set_config(cfg);
        let pkt_no = 665501;
        let mut packet = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG
                | crate::protocol::opt::SECRETOPT
                | crate::protocol::opt::PASSWORDOPT,
        )
        .with_pkt_no(pkt_no);
        packet.extra = b"protected".to_vec();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();

        let identity = super::classic_payload_identity(&packet);
        super::inbound::sendmsg::handle_sendmsg(
            &ctx, from, &packet, &key, None, &identity, false, None,
        )
        .await
        .unwrap();

        let record = st
            .history
            .find_history_pkt(&key, pkt_no)
            .expect("password record");
        assert_eq!(record["secret"].as_bool(), Some(true));
        assert_eq!(record["locked"].as_bool(), Some(true));
        assert_eq!(record["unlocked"].as_bool(), Some(false));
        let err = super::unlock_message(&ctx, &key, pkt_no, Some("secret123".into()))
            .await
            .expect_err("disabled local password verification must not unlock PASSWORDOPT");
        assert!(err.contains("未启用密码验证"));
        let record = st
            .history
            .find_history_pkt(&key, pkt_no)
            .expect("password record remains");
        assert_eq!(record["locked"].as_bool(), Some(true));
        assert_eq!(record["unlocked"].as_bool(), Some(false));
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn passwordopt_stays_locked_when_password_use_has_empty_password() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("password-empty").await;
        let mut cfg = crate::state::Config::default();
        cfg.password_use = true;
        cfg.password.clear();
        st.set_config(cfg);
        let pkt_no = 665502;
        let mut packet = crate::protocol::Packet::new(
            crate::protocol::cmd::SENDMSG
                | crate::protocol::opt::SECRETOPT
                | crate::protocol::opt::PASSWORDOPT,
        )
        .with_pkt_no(pkt_no);
        packet.extra = b"protected".to_vec();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();

        let identity = super::classic_payload_identity(&packet);
        super::inbound::sendmsg::handle_sendmsg(
            &ctx, from, &packet, &key, None, &identity, false, None,
        )
        .await
        .unwrap();

        let err = super::unlock_message(&ctx, &key, pkt_no, Some(String::new()))
            .await
            .expect_err("empty configured password must not unlock PASSWORDOPT");
        assert!(err.contains("未启用密码验证"));
        let record = st.history.find_history_pkt(&key, pkt_no).unwrap();
        assert_eq!(record["locked"], true);
        assert_eq!(record["unlocked"], false);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn different_passwordopt_payload_reusing_packet_does_not_inherit_unlock() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("password-pkt-conflict").await;
        let mut cfg = crate::state::Config::default();
        cfg.password_use = true;
        cfg.password = "local-secret".into();
        st.set_config(cfg);
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, value| {
            if event == "msg-in" {
                emitted_in_event.lock().unwrap().push(value);
            }
        }));
        let flags = crate::protocol::opt::SECRETOPT | crate::protocol::opt::PASSWORDOPT;
        let first = official_sendmsg_dict("first password payload", flags);
        let second = official_sendmsg_dict("second password payload", flags);
        let first_outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &first)
                .unwrap();
        let second_outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &second)
                .unwrap();

        super::handle_encipdict(&ctx, &first_outer, from).await;
        super::unlock_message(&ctx, &key, 665500, Some("local-secret".into()))
            .await
            .unwrap();
        assert_eq!(
            st.history.find_in_record(&key, 665500).unwrap()["unlocked"],
            true
        );

        super::handle_encipdict(&ctx, &second_outer, from).await;

        let replacement = st.history.find_in_record(&key, 665500).unwrap();
        assert_eq!(replacement["text"], "second password payload");
        assert_eq!(replacement["read"], false);
        assert_eq!(replacement["locked"], true);
        assert_eq!(replacement["unlocked"], false);
        let emitted = emitted.lock().unwrap();
        let replacement_event = emitted
            .iter()
            .find(|value| value["msg"]["text"] == "second password payload")
            .expect("replacement msg-in event");
        assert_eq!(replacement_event["msg"]["locked"], true);
        assert_eq!(replacement_event["msg"]["unlocked"], false);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_persistence_failure_has_no_emit_or_ack() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let data_dir = test_data_dir("history-not-directory");
        std::fs::write(&data_dir, b"this path is deliberately a file").unwrap();
        let st = Arc::new(AppState::new(data_dir.clone()));
        let sock = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let port = sock.local_addr().unwrap().port();
        let ctx = NetCtx {
            st: st.clone(),
            sock,
            v6_sock: tokio::sync::Mutex::new(None),
            port,
        };
        let peer = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let from = peer.local_addr().unwrap();
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let inner = official_sendmsg_dict(
            "must not escape persistence failure",
            crate::protocol::opt::SENDCHECKOPT,
        );
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_in_event = emitted.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "msg-in" {
                emitted_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        super::handle_encipdict(&ctx, &outer, from).await;

        assert_eq!(emitted.load(Ordering::SeqCst), 0);
        assert!(st
            .history
            .find_in_record(&from.ip().to_string(), 665500)
            .is_none());
        assert!(recv_test_packets(&peer)
            .iter()
            .all(|packet| packet.command & 0xff != crate::protocol::cmd::RECVMSG));
        std::fs::remove_file(data_dir).unwrap();
    }

    #[tokio::test]
    async fn encipdict_ack_reports_transport_failure() {
        let (ctx, st, _peer, data_dir) = encipdict_test_ctx("ack-failure").await;
        let from = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        st.relay.remember_relay_agent(
            &from.ip().to_string(),
            "[::1]:9".parse().expect("IPv6 relay address"),
        );

        let sent = super::ack_encipdict(
            &ctx,
            from,
            crate::protocol::cmd::SENDMSG | crate::protocol::opt::SENDCHECKOPT,
            665500,
        )
        .await;

        assert!(!sent, "IPv4 socket cannot send the relay wrapper to IPv6");
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_uses_optional_metadata_for_allowed_unknown_peer() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("optional-metadata").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let mut inner = official_sendmsg_dict("metadata", 0);
        inner
            .put_str(crate::ipdict::DICT_NCK, "Display Name")
            .put_str(crate::ipdict::DICT_GRP, "Research")
            .put_str(crate::ipdict::DICT_CVER, "05080006")
            .put_int(
                crate::ipdict::DICT_STAT,
                crate::protocol::opt::ABSENCEOPT as i64,
            );
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;

        let peers = st.peers.snapshot();
        let peer_info = peers
            .iter()
            .find(|p| p.key == key)
            .expect("allowed unknown peer should be added");
        assert_eq!(peer_info.nickname, "Display Name");
        assert_eq!(peer_info.group, "Research");
        assert_eq!(peer_info.vs.as_deref(), Some("05080006"));
        assert!(peer_info.absence);
        drop(peers);
        let record = st.history.find_in_record(&key, 665500).unwrap();
        assert_eq!(record["peer"]["nickname"], "Display Name");
        assert_eq!(record["peer"]["group"], "Research");
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn trusted_encipdict_metadata_change_notifies_once_without_replacing_peer_port() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (ctx, st, peer, data_dir) = encipdict_test_ctx("metadata-users-updated").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        st.peers.upsert_peer(PeerInfo {
            key: key.clone(),
            ip: key.clone(),
            port: 2425,
            nickname: "Old Nick".into(),
            group: "Old Group".into(),
            host: "win-host".into(),
            user: "sender".into(),
            last_seen: 0,
            absence: false,
            absence_text: None,
            vs: Some("05070000".into()),
            encrypt_announced: false,
        });
        st.trust
            .remember_peer_key(&key, crate::crypto::CAPA_OUR_SEND, &sender.public_key())
            .unwrap();
        st.history.delete_contact(&key);
        assert!(st.history.is_hidden(&key));
        let users_updated = Arc::new(AtomicUsize::new(0));
        let users_updated_in_event = users_updated.clone();
        st.set_event(Box::new(move |event, _| {
            if event == "users-updated" {
                users_updated_in_event.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let mut changed = official_sendmsg_dict("metadata changed", 0);
        changed
            .put_int(crate::ipdict::DICT_PKT, 665508)
            .put_str(crate::ipdict::DICT_NCK, "Refreshed Nick")
            .put_str(crate::ipdict::DICT_GRP, "Refreshed Group")
            .put_str(crate::ipdict::DICT_CVER, "05080006")
            .put_int(
                crate::ipdict::DICT_STAT,
                crate::protocol::opt::ABSENCEOPT as i64,
            );
        let changed =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &changed)
                .unwrap();

        super::handle_encipdict(&ctx, &changed, from).await;

        {
            let peers = st.peers.snapshot();
            let refreshed = peers.iter().find(|p| p.key == key).unwrap();
            assert_eq!(refreshed.nickname, "Refreshed Nick");
            assert_eq!(refreshed.group, "Refreshed Group");
            assert_eq!(refreshed.vs.as_deref(), Some("05080006"));
            assert!(refreshed.absence);
            assert_eq!(
                refreshed.port, 2425,
                "one-shot IP2 source port is not a delivery port"
            );
        }
        assert!(!st.history.is_hidden(&key));
        assert_eq!(users_updated.load(Ordering::SeqCst), 1);
        users_updated.store(0, Ordering::SeqCst);

        let mut identical = official_sendmsg_dict("metadata unchanged", 0);
        identical
            .put_int(crate::ipdict::DICT_PKT, 665509)
            .put_str(crate::ipdict::DICT_NCK, "Refreshed Nick")
            .put_str(crate::ipdict::DICT_GRP, "Refreshed Group")
            .put_str(crate::ipdict::DICT_CVER, "05080006")
            .put_int(
                crate::ipdict::DICT_STAT,
                crate::protocol::opt::ABSENCEOPT as i64,
            );
        let identical = crate::crypto::seal_encipdict(
            &st.trust.own_keypair().public_key(),
            &sender,
            &identical,
        )
        .unwrap();

        super::handle_encipdict(&ctx, &identical, from).await;

        assert_eq!(users_updated.load(Ordering::SeqCst), 0);
        assert_eq!(st.peers.get(&key).unwrap().port, 2425);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn encipdict_noaddlist_does_not_create_unknown_peer() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("optional-metadata-noadd").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let mut inner = official_sendmsg_dict("metadata", crate::protocol::opt::NOADDLISTOPT);
        inner.put_str(crate::ipdict::DICT_NCK, "Must Not Add");
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();

        super::handle_encipdict(&ctx, &outer, from).await;

        assert!(!st.peers.contains(&key));
        assert!(st.history.find_in_record(&key, 665500).is_some());
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn signed_full_ip2_attachment_persists_metadata_and_acks_inner_packet() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("attachment-e2e").await;
        let sender = crate::crypto::KeyPair::generate().unwrap();
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        let flags = crate::protocol::opt::FILEATTACHOPT
            | crate::protocol::opt::SENDCHECKOPT
            | crate::protocol::opt::ENCRYPTOPT
            | crate::protocol::opt::UTF8OPT;
        let mut file = crate::ipdict::Dict::new();
        file.put_int(crate::ipdict::DICT_FID, 7)
            .put_str(crate::ipdict::DICT_FNAME, "report.txt")
            .put_int(crate::ipdict::DICT_FSIZE, 42)
            .put_int(crate::ipdict::DICT_MTIME, 123)
            .put_int(
                crate::ipdict::DICT_FATTR,
                crate::protocol::fileattr::REGULAR as i64,
            );
        let mut inner = official_sendmsg_dict("attachment", flags);
        inner.put_dict_list(crate::ipdict::DICT_FILE, &[file]);
        let outer =
            crate::crypto::seal_encipdict(&st.trust.own_keypair().public_key(), &sender, &inner)
                .unwrap();

        super::handle_datagram(&ctx, &outer.pack(), from).await;

        let record = st.history.find_in_record(&key, 665500).unwrap();
        assert_eq!(record["kind"], "file");
        assert_eq!(record["files"][0]["id"], 7);
        assert_eq!(record["files"][0]["name"], "report.txt");
        assert_eq!(record["files"][0]["size"], 42);
        assert_eq!(record["files"][0]["mtime"], 123);
        assert_eq!(
            record["files"][0]["attr"],
            crate::protocol::fileattr::REGULAR
        );
        let ack = recv_test_packets(&peer)
            .into_iter()
            .find(|packet| packet.command & 0xff == crate::protocol::cmd::RECVMSG)
            .expect("inner packet ACK");
        assert_eq!(ack.extra, b"665500");
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn ipdict_datagram_accepts_exact_official_retry_padding() {
        let mut d = crate::ipdict::Dict::new();
        d.put_int(crate::ipdict::DICT_EF, crate::ipdict::ENCIPDICT_EF);
        let wire = d.pack();

        let (_, pad0) = super::parse_ipdict_datagram(&wire).unwrap().unwrap();
        assert_eq!(pad0, 0);

        let mut retry = wire;
        retry.extend_from_slice(&[0; 64]);
        let (_, pad64) = super::parse_ipdict_datagram(&retry).unwrap().unwrap();
        assert_eq!(pad64, 64);
    }

    #[test]
    fn ipdict_datagram_rejects_partial_or_wrong_suffix_without_classic_fallback() {
        let wire = crate::ipdict::Dict::new().put_int("A", 1).pack();
        for suffix in [&[0u8; 63][..], &[0u8; 65][..], &[1u8][..]] {
            let mut bad = wire.clone();
            bad.extend_from_slice(suffix);
            assert!(super::parse_ipdict_datagram(&bad).is_err());
        }
        assert!(super::parse_ipdict_datagram(b"IP2:5:bad:Z").is_err());
    }

    #[test]
    fn ipdict_datagram_leaves_classic_packets_untouched() {
        let classic = b"1:42:user:host:32:hello";
        assert!(super::parse_ipdict_datagram(classic).unwrap().is_none());
        assert_eq!(crate::protocol::parse(classic).unwrap().extra, b"hello");
    }

    #[test]
    fn poll_networks_accept_a_single_nadrs_dict() {
        let mut network = crate::ipdict::Dict::new();
        network
            .put_str(crate::ipdict::DICT_ADDR, "192.168.10.0")
            .put_int(crate::ipdict::DICT_MASK, 24);
        let mut poll = crate::ipdict::Dict::new();
        poll.put_dict(crate::ipdict::DICT_NADDRS, &network);

        let networks = poll_networks(&poll);

        assert_eq!(networks.len(), 1);
        assert_eq!(
            networks[0].get_str(crate::ipdict::DICT_ADDR),
            Some("192.168.10.0")
        );
        assert_eq!(networks[0].get_int(crate::ipdict::DICT_MASK), Some(24));
    }

    #[test]
    fn peer_addr_uses_ip_and_latest_port() {
        let p = PeerInfo {
            key: "10.0.0.3".into(),
            ip: "10.0.0.3".into(),
            port: 50000,
            nickname: String::new(),
            group: String::new(),
            host: String::new(),
            user: String::new(),
            last_seen: 0,
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: false,
        };
        assert_eq!(
            peer_addr(&p).expect("addr").to_string(),
            "10.0.0.3:50000",
            "投递地址 = 对端 IP + 最新一次报文的源端口，而不是假定对端监听固定端口"
        );
    }

    #[test]
    fn stat_file_entries_checks_and_annotates_paths() {
        let dir = std::env::temp_dir().join(format!("oim-stat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("sub/b.bin"), vec![0u8; 8]).unwrap();

        let entries = stat_file_entries(&[
            dir.join("a.txt").to_string_lossy().into_owned(),
            dir.join("sub").to_string_lossy().into_owned(),
        ])
        .expect("存在即通过");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].size, 5);
        assert_eq!(entries[0].attr & 0xFF, fileattr::REGULAR);
        assert_eq!(entries[1].name, "sub");
        assert_eq!(entries[1].size, 8, "目录体积 = 递归字节总数");
        assert_eq!(entries[1].attr & 0xFF, fileattr::DIR);

        // 不存在的路径必须报错（离线入队/重投前都会先校验）
        assert!(stat_file_entries(&[dir.join("missing").to_string_lossy().into_owned()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 粘贴图片公告必须与官方 5.8.6 实测样本同形：
    /// `id:ipmsgclip_s_<id>_<pos>.png:size:mtime:20:8=<pos>:`
    ///
    /// 回归背景（2026-09 真机实测）：官方 Windows 客户端把我们的贴图当**文件**
    /// 收下，图片不内嵌显示。原因是当时写成 `attr |= CLIPBOARD`，普通文件本就带
    /// `REGULAR(0x01)`，于是线上 attr=0x21；官方客户端按低 8 位的类型值判定，
    /// 0x21 不等于 IPMSG_FILE_CLIPBOARD(0x20)，走了普通文件分支。
    #[test]
    fn clipboard_entry_matches_official_attr_exactly() {
        let mut e = proto::FileEntry {
            id: 0x0e,
            raw_id: String::new(),
            name: "ipmsgclip_s_14_0.png".into(),
            size: 0x55,
            mtime: 0x7b,
            attr: fileattr::REGULAR, // 普通文件挂上来的原始属性
            ext_attrs: vec![],
        };
        stamp_clipboard_entry(&mut e, 0);

        assert_eq!(
            e.attr & 0xFF,
            fileattr::CLIPBOARD,
            "低 8 位必须恰好是 CLIPBOARD(0x20)，不能带 REGULAR(0x01)"
        );
        assert_eq!(e.attr, 0x20, "官方样本 attr=20");
        assert_eq!(
            e.serialize("utf-8"),
            "14:ipmsgclip_s_14_0.png:55:7b:20:8=0:",
            "必须与官方 share.cpp EncodeMsg 样本逐字节一致"
        );

        // 高位属性位（只读/隐藏等）不能被贴图标记清掉
        let mut e2 = proto::FileEntry {
            attr: fileattr::REGULAR | fileattr::HIDDENOPT,
            ..e.clone()
        };
        stamp_clipboard_entry(&mut e2, 3);
        assert_eq!(e2.attr & 0xFF, fileattr::CLIPBOARD);
        assert_eq!(e2.attr & fileattr::HIDDENOPT, fileattr::HIDDENOPT);
        assert_eq!(e2.ext(proto::extattr::CLIPBOARDPOS), Some("3"));
    }

    /// 失败判定前的抢救：落盘文件完整时必须采用，不能判失败更不能删
    /// （2026-09 真机：官方客户端发来的剪贴板图完整落盘却记成 failed）
    #[test]
    fn adopt_completed_download_uses_complete_files_only() {
        let dir = std::env::temp_dir().join(format!("oim-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let name = "ipmsgclip_s_1_0.png";

        // 1) 本次的临时文件完整 → 改名采用
        let tmp = dir.join(".oim-1-0.part");
        std::fs::write(&tmp, b"0123456789").unwrap();
        let got = adopt_completed_download_pure(&tmp, &dir, name, 10).expect("完整临时文件要采用");
        assert_eq!(got, dir.join(name));
        assert!(got.is_file(), "临时文件应被改名到最终路径");
        assert!(!tmp.exists());
        std::fs::remove_file(&got).unwrap();

        // 2) 目标文件本身已完整（上一次其实传完了）→ 直接采用，绝不删
        let done = dir.join(name);
        std::fs::write(&done, b"0123456789").unwrap();
        let got2 = adopt_completed_download_pure(&dir.join(".oim-2-0.part"), &dir, name, 10)
            .expect("已完整的落盘文件要采用");
        assert_eq!(got2, done);
        assert!(done.is_file(), "完整文件不能被删掉");

        // 3) 半截文件 → 不采用（走正常失败清理）
        std::fs::write(&done, b"0123").unwrap();
        assert!(
            adopt_completed_download_pure(&dir.join(".oim-3-0.part"), &dir, name, 10).is_none()
        );

        // 4) 公告大小为 0（空文件）不走这条路
        assert!(adopt_completed_download_pure(&dir.join(".oim-4-0.part"), &dir, name, 0).is_none());

        // 5) 目标同名但大小不符时，完整临时文件仍应被采用（改成 name(1)）
        std::fs::write(&done, b"short").unwrap();
        let tmp5 = dir.join(".oim-5-0.part");
        std::fs::write(&tmp5, b"0123456789").unwrap();
        let got5 =
            adopt_completed_download_pure(&tmp5, &dir, name, 10).expect("临时文件完整即采用");
        assert_ne!(got5, done, "不能覆盖已有文件");
        assert_eq!(
            got5.file_name().unwrap().to_string_lossy(),
            "ipmsgclip_s_1_0(1).png"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn id_candidates_both_bases() {
        assert_eq!(id_candidates("10"), vec![10, 16]); // 十进制优先，十六进制兜底
        assert_eq!(id_candidates("a"), vec![10]); // 纯十六进制
        assert_eq!(id_candidates("1"), vec![1]); // 两进制同值去重
        assert_eq!(id_candidates("0x1f"), vec![31]);
        assert!(id_candidates("").is_empty());
        assert!(id_candidates("zz").is_empty());
    }

    #[test]
    fn entry_caps_follow_switch() {
        let mut cfg = crate::state::Config::default();
        // FILEATTACHOPT|CLIPBOARDOPT 恒声明（TCP 服务可达即声明，与官方 HostStatus
        // 一致）；加密位随开关。CLIPBOARDOPT 是官方发送「粘贴图片」附件的先决条件
        //（senddlg.cpp SendMsgSetUsers 对方无此位 → 撤销 FILEATTACHOPT）
        assert_eq!(
            super::entry_caps(&cfg),
            opt::ENCRYPTOPT
                | opt::CAPFILEENCOPT
                | opt::ENCEXTMSGOPT
                | opt::FILEATTACHOPT
                | opt::CLIPBOARDOPT
                | opt::CAPIPDICTOPT
        );
        cfg.encrypt = false;
        assert_eq!(
            super::entry_caps(&cfg),
            opt::FILEATTACHOPT | opt::CLIPBOARDOPT | opt::CAPIPDICTOPT
        );
        // 成员主模式额外声明 DIR_MASTER|DIALUPOPT（官方 HostStatus 同款）
        cfg.dir_mode = "master".into();
        assert!(super::entry_caps(&cfg) & opt::DIR_MASTER != 0);
        assert!(super::entry_caps(&cfg) & opt::DIALUPOPT != 0);
    }

    /// 线上常量钉死：官方 ipmsg.h L119 ENCFILEOPT=0x800（与 MULTICASTOPT
    /// 按命令类别复用）。曾误写 0x20000000（SIGN_SHA1 位）导致真机互通必败。
    #[test]
    fn encfileopt_matches_official_wire_value() {
        assert_eq!(opt::ENCFILEOPT, 0x0000_0800);
    }

    #[tokio::test]
    async fn recvmsg_marks_out_record_delivered_and_hex_body_is_accepted() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("recvmsg-delivered").await;
        let from = peer.local_addr().unwrap();
        let key = from.ip().to_string();
        register_loopback_peer(&st, from.port());

        // 每次调用都取新包号：handle_datagram 对非 SENDMSG 报文按包号去重，
        // 复用同一报头会直接被当成重复包丢掉，测不出「重复确认不再推事件」。
        fn recvmsg(body: &str) -> crate::protocol::Packet {
            let mut p = crate::protocol::Packet::new(
                crate::protocol::cmd::RECVMSG | crate::protocol::opt::AUTORETOPT,
            );
            p.extra = body.as_bytes().to_vec();
            p
        }

        let events = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let events_in = events.clone();
        st.set_event(Box::new(move |event, value| {
            events_in.lock().unwrap().push((event.to_string(), value));
        }));
        let count = |name: &str| {
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|(n, _)| n == name)
                .count()
        };

        let rec = super::send_message(&ctx, &key, "等送达确认", vec![])
            .await
            .expect("发送文本");
        let pkt = rec["pkt"].as_u64().unwrap() as u32;
        assert_eq!(rec["delivered"], false, "刚发出时既未送达也未读");
        assert_eq!(rec["rcpt"], true, "文本消息要请求已读回执");

        // 1) 十进制包号的 RECVMSG（官方 %ld/%d 写法）
        super::handle_datagram(
            &ctx,
            &recvmsg(&pkt.to_string()).encode("peer", "peer-host"),
            from,
        )
        .await;
        let after = st.history.find_history_any(&key, pkt).unwrap();
        assert_eq!(after["delivered"], true, "RECVMSG 要落成已送达");
        assert_eq!(after["read"], false, "送达不等于已读");
        assert_eq!(
            count("msg-delivered"),
            1,
            "要推一条 msg-delivered 供前端翻状态"
        );
        assert_eq!(count("msg-read"), 0);

        // 2) 重复的送达确认不再推事件（记录已置位 → mark_out_delivered 返回 false）
        super::handle_datagram(
            &ctx,
            &recvmsg(&pkt.to_string()).encode("peer", "peer-host"),
            from,
        )
        .await;
        assert_eq!(count("msg-delivered"), 1, "重复确认不得重复推事件");

        // 3) 十六进制包号也要认（部分中文客户端用十六进制书写回执）
        let rec2 = super::send_message(&ctx, &key, "十六进制回执", vec![])
            .await
            .unwrap();
        let pkt2 = rec2["pkt"].as_u64().unwrap() as u32;
        super::handle_datagram(
            &ctx,
            &recvmsg(&format!("{pkt2:x}")).encode("peer", "peer-host"),
            from,
        )
        .await;
        assert_eq!(
            st.history.find_history_any(&key, pkt2).unwrap()["delivered"],
            true,
            "十六进制包号的送达确认也要认"
        );

        // 4) READMSG 才是已读；已读反过来也把 delivered 置上，两者不自相矛盾
        let mut read = crate::protocol::Packet::new(
            crate::protocol::cmd::READMSG | crate::protocol::opt::AUTORETOPT,
        );
        read.extra = pkt.to_string().into_bytes();
        super::handle_datagram(&ctx, &read.encode("peer", "peer-host"), from).await;
        let after_read = st.history.find_history_any(&key, pkt).unwrap();
        assert_eq!(after_read["read"], true, "READMSG 落已读");
        assert_eq!(after_read["delivered"], true);
        assert_eq!(count("msg-read"), 1);

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn plain_payload_appends_single_nul() {
        assert_eq!(super::plain_payload(b"hi"), b"hi\0");
        // 文件公告尾部 \a 分隔符（Rust 字节串写作 \x07）之后补且仅补一个 \0
        assert_eq!(
            super::plain_payload(b"a\0f.zip:1:1:1:\x07"),
            b"a\0f.zip:1:1:1:\x07\0"
        );
    }

    #[test]
    fn split_short_text_stays_single() {
        assert_eq!(super::split_text_for_seal("你好 world", "utf8"), None);
        assert_eq!(super::split_text_for_seal("", "gbk"), None);
        // 恰好占满预算（单字节字符）也不拆
        assert_eq!(
            super::split_text_for_seal(&"a".repeat(super::CHUNK_PLAIN_BUDGET), "utf8"),
            None
        );
    }

    #[test]
    fn split_long_text_preserves_content_and_budget() {
        // 🌍=4B + 密=3B + a=1B + b=1B + c=1B → 10B/组 × 800 = 8000B > 3300
        let s = "🌍密abc".repeat(800);
        let chunks = super::split_text_for_seal(&s, "utf8").expect("超预算应自动分段");
        assert!(chunks.len() >= 2, "应拆成至少两段");
        assert_eq!(chunks.concat(), s, "分段拼接必须完整还原原文");
        for c in &chunks {
            assert!(
                proto::encode_out(c, "utf8").len() <= super::CHUNK_PLAIN_BUDGET,
                "每段编码后不得超过预算"
            );
        }
    }

    #[test]
    fn split_never_splits_multi_byte_char() {
        // 中文字符 3B：3300 不是 3 的倍数，切分不能劈开汉字
        let s = "密".repeat(1200); // 3600B > 3300
        let chunks = super::split_text_for_seal(&s, "utf8").expect("应分段");
        assert_eq!(chunks.concat(), s);
        assert!(
            chunks.iter().all(|c| c.chars().all(|ch| ch == '密')),
            "禁止从多字节字符中间切开"
        );
    }

    #[test]
    fn split_gbk_uses_encoded_byte_budget() {
        // GBK 下汉字 2B/字：4000B > 3300，须按 GBK 字节数切分
        let s = "密".repeat(2000);
        let chunks = super::split_text_for_seal(&s, "gbk").expect("应分段");
        assert!(chunks.len() >= 2);
        assert_eq!(chunks.concat(), s);
        for c in &chunks {
            assert!(proto::encode_out(c, "gbk").len() <= super::CHUNK_PLAIN_BUDGET);
        }
    }

    #[test]
    fn chunk_by_budget_respects_custom_budget() {
        // 逐字符按预算切分、不劈字符
        assert_eq!(
            super::chunk_by_budget("abcd", "utf8", 3),
            vec!["abc".to_string(), "d".to_string()]
        );
        // 中文 3B：预算 3 → 每段恰一字
        assert_eq!(
            super::chunk_by_budget("密密密", "utf8", 3),
            vec!["密".to_string(), "密".to_string(), "密".to_string()]
        );
        // 装得下 → 单段
        assert_eq!(
            super::chunk_by_budget("你好", "gbk", 4),
            vec!["你好".to_string()]
        );
        // 空文本 → 空数组
        assert!(super::chunk_by_budget("", "utf8", 3300).is_empty());
    }

    #[test]
    fn entries_wire_bytes_upper_counts_serialize_plus_sep() {
        let e = proto::FileEntry {
            id: 0,
            raw_id: String::new(),
            name: "a.txt".into(),
            size: 0,
            mtime: 0,
            attr: 0,
            ext_attrs: vec![],
        };
        // id 按 10 位十进制占位：1000000000:a.txt:0:0:0: = 23B + 1 分隔符
        assert_eq!(super::entries_wire_bytes_upper(&[e.clone()], "utf8"), 24);
        assert_eq!(super::entries_wire_bytes_upper(&[e.clone(), e], "utf8"), 48);
    }

    #[test]
    fn attachment_text_budget_accounts_overhead() {
        // 无条目：3300 − 3 分隔符 − 48 尾注余量
        assert_eq!(super::attachment_text_budget(&[], "utf8"), 3300 - 51);
        let e = proto::FileEntry {
            id: 0,
            raw_id: String::new(),
            name: "a.txt".into(),
            size: 0,
            mtime: 0,
            attr: 0,
            ext_attrs: vec![],
        };
        assert_eq!(super::attachment_text_budget(&[e], "utf8"), 3300 - 51 - 24);
    }

    #[test]
    fn attachment_text_budget_saturates_when_entries_oversize() {
        let e = proto::FileEntry {
            id: 0,
            raw_id: String::new(),
            name: "x".repeat(100_000),
            size: 0,
            mtime: 0,
            attr: 0,
            ext_attrs: vec![],
        };
        assert_eq!(super::attachment_text_budget(&[e], "utf8"), 0);
    }

    #[test]
    fn clipboard_image_staging() {
        use base64::Engine as _;
        let dir = std::env::temp_dir().join(format!("oim-clip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = b"\x89PNG\r\n\x1a\n-fake-image-bytes";
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);

        let p1 = stage_clipboard_image(&dir, &b64, "image/png").expect("stage");
        assert_eq!(std::fs::read(&p1).unwrap(), png);
        assert_eq!(p1.extension().unwrap(), "png");
        // 扩展名要能被内联预览识别，否则对端收到也不会直接显示
        assert!(is_inline_media_name(
            &p1.file_name().unwrap().to_string_lossy()
        ));

        // 同一秒内连续粘贴不能互相覆盖
        let p2 = stage_clipboard_image(&dir, &b64, "image/png").expect("stage 2");
        assert_ne!(p1, p2);
        assert!(p1.exists() && p2.exists());

        assert!(stage_clipboard_image(&dir, &b64, "image/tiff").is_err());
        assert!(stage_clipboard_image(&dir, "", "image/png").is_err());
        assert!(stage_clipboard_image(&dir, "@@not-base64@@", "image/png").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_stickers_are_inline_media_but_webm_is_a_regular_attachment() {
        for name in [
            "static.webp",
            "ANIMATED.WEBP",
            "sticker.webm",
            "STICKER.WEBM",
        ] {
            assert!(is_inline_media_name(name), "{name}");
        }
        for name in ["clip.mp4", "clip.mkv", "fake.webm.exe", "x.wbem", ""] {
            assert!(!is_inline_media_name(name), "{name}");
        }
        use base64::Engine as _;
        let dir = std::env::temp_dir().join(format!("oim-webm-offer-{}", std::process::id()));
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("../tests/fixtures/sticker.webm"));
        let path = stage_clipboard_file(&dir, "sticker.webm", &b64).unwrap();
        let entries = stat_file_entries(&[path.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(entries[0].attr, fileattr::REGULAR);
        assert!(entries[0].ext_attrs.is_empty());
        assert!(stage_clipboard_image(&dir, &b64, "video/webm").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_file_staging_sanitizes_name() {
        use base64::Engine as _;
        let dir = std::env::temp_dir().join(format!("oim-clipfile-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"hello");

        let p = stage_clipboard_file(&dir, "报告.docx", &b64).expect("stage");
        assert_eq!(p.file_name().unwrap(), "报告.docx");
        assert_eq!(std::fs::read(&p).unwrap(), b"hello");
        // 同名再粘一次不能覆盖
        let p2 = stage_clipboard_file(&dir, "报告.docx", &b64).expect("stage 2");
        assert_ne!(p, p2);
        assert!(p.exists() && p2.exists());

        // 路径穿越必须被挡住：只取最后一段，且不能落到缓存目录之外
        let evil = stage_clipboard_file(&dir, "../../evil.sh", &b64).expect("stage evil");
        assert_eq!(evil.file_name().unwrap(), "evil.sh");
        assert!(evil.starts_with(dir.join("剪贴板文件")));
        let evil2 = stage_clipboard_file(&dir, "..", &b64).expect("stage dots");
        assert!(evil2
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("粘贴文件_"));

        assert!(stage_clipboard_file(&dir, "a.bin", "").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_stamp_format() {
        let s = clipboard_stamp();
        assert_eq!(s.len(), 15, "yyyymmdd-hhmmss");
        assert_eq!(&s[8..9], "-");
        assert!(s.chars().filter(|c| c.is_ascii_digit()).count() == 14);
        assert!(s.starts_with("20"));
    }

    #[test]
    fn safe_component_blocks_traversal() {
        assert_eq!(safe_component("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(safe_component(".."), "unnamed");
        assert_eq!(safe_component("  "), "unnamed");
        assert_eq!(safe_component("C:\\win\\evil"), "C__win_evil");
        assert_eq!(safe_component("正常.txt"), "正常.txt");
    }

    #[test]
    fn num_flex_dec_first_prefers_decimal() {
        assert_eq!(num_flex_dec_first("10"), Some(10));
        assert_eq!(num_flex_dec_first("0x1f"), Some(31));
        assert_eq!(num_flex_dec_first("ff"), Some(255));
    }

    /// spec §2.3 钉死：密封内层的续传偏移是 **十进制** `<offset_dec>`。
    /// 777 的十六进制是 309，全数字 —— 若误用 {offset:x} 渲染成 ":309:"，
    /// 我方服务端 num_flex_dec_first 会按十进制读成 309，静默从错误位置续传。
    #[test]
    fn file_request_inner_offset_is_decimal() {
        let key_hex = "00".repeat(32);
        let inner = file_request_inner("1f", "2a", 777, &key_hex);
        assert!(
            inner.contains(":777:"),
            "偏移必须按十进制渲染（spec §2.3 offset_dec），实际内层：{inner}"
        );
        assert!(!inner.contains(":309:"), "不得按十六进制渲染偏移：{inner}");
        assert_eq!(inner, format!("1f:2a:777:900000:{key_hex}"));
    }

    /// 无续传（offset=0）时内层不携带偏移段 —— 保持既有线上格式
    #[test]
    fn file_request_inner_omits_offset_when_zero() {
        let inner = file_request_inner("1f", "2a", 0, &"ab".repeat(32));
        assert_eq!(inner, format!("1f:2a:900000:{}", "ab".repeat(32)));
    }

    #[tokio::test]
    async fn plaintext_getfile_request_echoes_raw_file_id_exactly() {
        let (ctx, _st, _peer, data_dir) = encipdict_test_ctx("raw-file-id-request").await;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 2048];
            let len = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut request))
                .await
                .unwrap()
                .unwrap();
            request.truncate(len);
            request
        });

        let pkt_no = 665507;
        let (stream, encrypted) = super::open_transfer(
            &ctx,
            target,
            pkt_no,
            10,
            " 10 ",
            crate::protocol::cmd::GETFILEDATA,
            super::DIALECTS[0],
            0,
        )
        .await
        .unwrap();
        let request = server.await.unwrap();
        drop(stream);

        assert!(!encrypted);
        assert!(
            request.ends_with(format!(":{pkt_no}: 10 :0\n").as_bytes()),
            "GETFILEDATA must echo the advertised raw ID bytes: {:?}",
            String::from_utf8_lossy(&request)
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /* ============ 撤回：文本之外的消息也要真的撤得回 ============ */

    /// 某个包号下是否还有本机的附件槽（serve_getfile 就是靠它决定发不发数据）
    fn slot_alive(st: &AppState, pkt: u32) -> bool {
        let keys = st.transfer.slot_keys_preview(64);
        keys.iter().any(|(p, _)| *p == pkt)
    }

    /// 真的走一遍 serve_getfile：把一条明文取文件请求喂给本机服务端，读回内容。
    /// 槽已释放时 serve_getfile 在 lookup_slot 未命中处直接 return（连接关闭、零字节），
    /// 所以「读到 0 字节」就是「对端再也取不到这份文件」的线上证据。
    async fn fetch_via_serve_getfile(
        ctx: &NetCtx,
        pkt: u32,
        file_id: u32,
        command: u32,
    ) -> Vec<u8> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = listener.local_addr().unwrap();
        let (client, srv) =
            tokio::join!(async { TcpStream::connect(target).await.unwrap() }, async {
                listener.accept().await.unwrap()
            });
        let mut client = client;
        // 与 open_transfer 的明文请求同形：头部五段 + extra = pkt:id:offset + 换行
        let request = format!("1:1:me:host:{command}:{pkt}:{file_id}:0\n");
        client.write_all(request.as_bytes()).await.unwrap();
        super::serve_getfile(ctx, srv.0, srv.1).await;
        let mut got = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(3), client.read_to_end(&mut got)).await;
        got
    }

    /// 造一个「在线 + 有历史」的发送场景，返回 (pkt, 附件条目 id 列表)
    async fn send_file_message(
        ctx: &NetCtx,
        st: &AppState,
        peer: &std::net::UdpSocket,
        key: &str,
        path: &std::path::Path,
        text: &str,
    ) -> (u32, Vec<u32>) {
        register_loopback_peer(st, peer.local_addr().unwrap().port());
        let recs = super::send_message_multi_opts(
            ctx,
            key,
            text,
            vec![path.to_string_lossy().into_owned()],
            MsgSendOpts::default(),
        )
        .await
        .expect("发送附件消息");
        let rec = &recs[0];
        assert_eq!(rec["kind"], "file", "带附件的消息落库 kind 必须是 file");
        let pkt = rec["pkt"].as_u64().unwrap() as u32;
        let ids = rec["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_u64().unwrap() as u32)
            .collect();
        // 撤回前的正常投递确实发生了：假对端先收到一条带附件公告（FILEATTACHOPT）的 SENDMSG
        let first = recv_test_packets(peer);
        assert!(
            first
                .iter()
                .any(|p| p.command & 0xff == crate::protocol::cmd::SENDMSG
                    && p.command & crate::protocol::opt::FILEATTACHOPT != 0),
            "撤回前应先发出带附件公告的 SENDMSG，实际：{first:?}"
        );
        // 清掉首投（SENDMSG / GETPUBKEY 之类）产生的报文，后面的断言只看撤回阶段
        let _ = recv_test_packets(peer);
        (pkt, ids)
    }

    /// ① 文本消息撤回照旧（回归）：只发 DELMSG，不发 RELEASEFILES。
    #[tokio::test]
    async fn recall_text_message_sends_only_delmsg() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("recall-text").await;
        register_loopback_peer(&st, peer.local_addr().unwrap().port());
        let rec = super::send_message(&ctx, "127.0.0.1", "要撤回的文字", vec![])
            .await
            .expect("发送文本");
        let pkt = rec["pkt"].as_u64().unwrap() as u32;
        let _ = recv_test_packets(&peer);

        super::recall_message(&ctx, "127.0.0.1", pkt)
            .await
            .expect("文本撤回");
        let sent = recv_test_packets(&peer);
        let delmsg: Vec<_> = sent
            .iter()
            .filter(|p| p.command & 0xff == crate::protocol::cmd::DELMSG)
            .collect();
        assert_eq!(delmsg.len(), 1, "撤回要发一条 DELMSG");
        assert_eq!(delmsg[0].extra, pkt.to_string().into_bytes());
        assert!(
            !sent
                .iter()
                .any(|p| p.command & 0xff == crate::protocol::cmd::RELEASEFILES),
            "文本消息没有附件槽，不该发 RELEASEFILES"
        );
        let after = st.history.find_history_any("127.0.0.1", pkt).unwrap();
        assert_eq!(after["recalled"], true, "本地记录必须标成已撤回");
        assert!(
            !st.outbox
                .retry_for("127.0.0.1")
                .iter()
                .any(|i| i.pkt == pkt),
            "撤回后不能再挂在送达重发队列里"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// ② 文件消息撤回：先释放本机附件槽 → 再发 RELEASEFILES → 最后 DELMSG。
    /// 释放的判据不是「内部状态改了」，而是「对端真的取不到字节」：
    /// 撤回前请求能拿到文件内容，撤回后同一条请求读到 0 字节。
    #[tokio::test]
    async fn recall_file_message_releases_slot_then_notifies_peer() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("recall-file").await;
        std::fs::create_dir_all(&data_dir).unwrap();
        let path = data_dir.join("report.txt");
        std::fs::write(&path, b"hello-recall").unwrap();

        let (pkt, ids) =
            send_file_message(&ctx, &st, &peer, "127.0.0.1", &path, "附件要撤回").await;
        assert_eq!(ids.len(), 1, "一条附件消息一个条目");
        let fid = ids[0];
        assert!(slot_alive(&st, pkt), "刚发出时槽必须在（对端随时可能来取）");

        // 撤回前：对端能取到内容（证明下面的「取不到」不是测试环境本身取不到）
        let before =
            fetch_via_serve_getfile(&ctx, pkt, fid, crate::protocol::cmd::GETFILEDATA).await;
        assert_eq!(before, b"hello-recall", "撤回前必须能取到文件内容");

        super::recall_message(&ctx, "127.0.0.1", pkt)
            .await
            .expect("附件撤回");

        // 顺序：RELEASEFILES 必须早于 DELMSG（先断掉取件通道，再通知撤回）
        let sent = recv_test_packets(&peer);
        let reindex = sent
            .iter()
            .position(|p| p.command & 0xff == crate::protocol::cmd::RELEASEFILES)
            .expect("附件撤回必须发 RELEASEFILES 让对方丢掉待取清单");
        let delindex = sent
            .iter()
            .position(|p| p.command & 0xff == crate::protocol::cmd::DELMSG)
            .expect("撤回必须发 DELMSG");
        assert!(
            reindex < delindex,
            "必须先 RELEASEFILES 再 DELMSG，实际顺序：{sent:?}"
        );
        assert_eq!(sent[reindex].extra, pkt.to_string().into_bytes());
        assert_eq!(sent[delindex].extra, pkt.to_string().into_bytes());

        // 本机槽已释放 → 对端再取就是零字节
        assert!(!slot_alive(&st, pkt), "撤回后该包号的附件槽必须全部撤销");
        let after =
            fetch_via_serve_getfile(&ctx, pkt, fid, crate::protocol::cmd::GETFILEDATA).await;
        assert!(
            after.is_empty(),
            "撤回后再取必须拿不到数据，实际拿到 {} 字节",
            after.len()
        );

        let rec = st.history.find_history_any("127.0.0.1", pkt).unwrap();
        assert_eq!(rec["recalled"], true);
        assert!(
            !st.outbox
                .retry_for("127.0.0.1")
                .iter()
                .any(|i| i.pkt == pkt),
            "撤回后若还挂在重发队列，几秒后会把槽重新登记回来"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// ③ 文件夹（dir_entry）同样能撤回：槽释放 + RELEASEFILES + DELMSG，
    /// 且撤回后 GETDIRFILES 也取不到目录树。
    #[tokio::test]
    async fn recall_folder_message_releases_dir_slot() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("recall-dir").await;
        let folder = data_dir.join("待撤回的文件夹");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), b"inside").unwrap();

        let (pkt, ids) =
            send_file_message(&ctx, &st, &peer, "127.0.0.1", &folder, "文件夹要撤回").await;
        let fid = ids[0];
        let rec = st.history.find_history_any("127.0.0.1", pkt).unwrap();
        assert_eq!(rec["files"][0]["dir_entry"], true, "落库要标出这是文件夹");
        assert!(slot_alive(&st, pkt));

        let before =
            fetch_via_serve_getfile(&ctx, pkt, fid, crate::protocol::cmd::GETDIRFILES).await;
        assert!(!before.is_empty(), "撤回前目录流必须能取到");

        super::recall_message(&ctx, "127.0.0.1", pkt)
            .await
            .expect("文件夹撤回");

        let sent = recv_test_packets(&peer);
        assert!(sent
            .iter()
            .any(|p| p.command & 0xff == crate::protocol::cmd::RELEASEFILES));
        assert!(sent
            .iter()
            .any(|p| p.command & 0xff == crate::protocol::cmd::DELMSG));
        assert!(!slot_alive(&st, pkt), "目录槽也必须撤销");
        let after =
            fetch_via_serve_getfile(&ctx, pkt, fid, crate::protocol::cmd::GETDIRFILES).await;
        assert!(after.is_empty(), "撤回后目录树不该再发得出去");
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// ④ 广播信箱不支持撤回：返回专用错误码，且不发任何报文、不改记录。
    #[tokio::test]
    async fn recall_broadcast_is_rejected_with_dedicated_code() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("recall-broadcast").await;
        let pkt = 660001u32;
        st.history.log_record(
            crate::state::BROADCAST_SESSION_KEY,
            &json!({"dir": "out", "kind": "text", "text": "全体注意", "files": [],
                    "ts": now_secs(), "pkt": pkt, "broadcast": true,
                    "peer": {"key": crate::state::BROADCAST_SESSION_KEY}, "rcpt": false,
                    "read": false, "delivered": false, "secret": false, "locked": false}),
        );
        let err = super::recall_message(&ctx, crate::state::BROADCAST_SESSION_KEY, pkt)
            .await
            .expect_err("广播不能撤回");
        assert!(
            err.starts_with("E_RECALL_BROADCAST|"),
            "广播撤回要返回专用错误码，实际：{err}"
        );
        assert_eq!(
            st.history
                .find_history_any(crate::state::BROADCAST_SESSION_KEY, pkt)
                .unwrap()["recalled"]
                .as_bool(),
            None,
            "被拒绝的撤回不能改动记录"
        );
        assert!(
            recv_test_packets(&peer).is_empty(),
            "拒绝时不该发出任何报文"
        );

        // 记录上带 broadcast 标记的同样拒绝（历史导入的旧记录可能不在广播信箱里）
        let lone = 660002u32;
        st.history.log_record(
            "127.0.0.1",
            &json!({"dir": "out", "kind": "text", "text": "x", "files": [], "ts": now_secs(),
                    "pkt": lone, "broadcast": true, "peer": {"key": "127.0.0.1"}}),
        );
        let err = super::recall_message(&ctx, "127.0.0.1", lone)
            .await
            .expect_err("带 broadcast 标记的记录也不能撤回");
        assert!(err.starts_with("E_RECALL_BROADCAST|"), "实际：{err}");
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// ⑤ 对端掉线时撤回不报错：本地照样标 recalled、槽照样释放（只是没人收报文）。
    /// 这条最容易漏：撤回是「我的意图」，不该依赖对方在线。
    #[tokio::test]
    async fn recall_while_peer_offline_still_marks_and_releases() {
        let (ctx, st, peer, data_dir) = encipdict_test_ctx("recall-offline").await;
        std::fs::create_dir_all(&data_dir).unwrap();
        let path = data_dir.join("gone.txt");
        std::fs::write(&path, b"bye").unwrap();

        let (pkt, ids) =
            send_file_message(&ctx, &st, &peer, "127.0.0.1", &path, "对方随后掉线").await;
        assert!(slot_alive(&st, pkt));
        // 对端掉线：从在线表里摘掉
        st.peers.remove_peer("127.0.0.1");
        assert!(st.peers.get("127.0.0.1").is_none());

        super::recall_message(&ctx, "127.0.0.1", pkt)
            .await
            .expect("对端离线时撤回不该报错");

        assert_eq!(
            st.history.find_history_any("127.0.0.1", pkt).unwrap()["recalled"],
            true,
            "本地语义是「我撤回了」，不等对端确认"
        );
        assert!(!slot_alive(&st, pkt), "离线也要释放附件槽");
        let after =
            fetch_via_serve_getfile(&ctx, pkt, ids[0], crate::protocol::cmd::GETFILEDATA).await;
        assert!(after.is_empty(), "离线撤回后再取同样取不到");
        assert!(
            recv_test_packets(&peer).is_empty(),
            "对方不在线，不该有任何报文发出"
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }
}

/* ================= TCP 文件传输 ================= */

fn spawn_tcp_server(ctx: Arc<NetCtx>) {
    tokio::spawn(async move {
        let listener = match TcpListener::bind(("0.0.0.0", ctx.port)).await {
            Ok(l) => l,
            Err(e) => {
                oim_log!("[tcp] bind {} failed: {e}", ctx.port);
                return;
            }
        };
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    let ctx2 = ctx.clone();
                    tokio::spawn(async move {
                        serve_getfile(&ctx2, stream, peer).await;
                    });
                }
                Err(e) => {
                    oim_log!("[tcp] accept error: {e}");
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
    });
}

/// 服务端：解析 GETFILEDATA 请求并回传文件字节流
async fn serve_getfile(ctx: &NetCtx, mut stream: TcpStream, peer: std::net::SocketAddr) {
    // 读请求行：容忍有无结尾换行。上限按加密封包预算放宽（spec §2：
    // MAX_ENCRYPTED_PACKET=8000）——加密的取文件请求扩展部约 1.2KB，
    // 明文请求几十字节就完成解析，不会多等。
    //
    // 完整性判定（2026-08 现场故障根因）：proto::parse 只校验头部五个冒号，
    // 扩展部截断也会"解析成功"。加密请求 ~1.3KB 在真实网络上被 TCP 拆包后，
    // 服务端把截断的密封串当完整请求处理 → 解封失败 → 静默断开 → 对端 10054
    // （环回单包送达故自检永不复现；明文请求过短也永远安全）。
    // 因此：解析成功后若带 '\n'（我方加密/新方言请求恒以换行收尾）→ 立即
    // 视为完整；否则进入 80ms 安静确认期，仍无新数据才确定完整（兼容无
    // 换行的老明文方言）；总时限 3s 兜底网络慢/重传。
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = vec![0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut req_pkt = None;
    loop {
        if buf.len() >= crypto::MAX_ENCRYPTED_PACKET || Instant::now() > deadline {
            break;
        }
        // 已解析成功：带 \n 立即完成；否则给一小段安静期确认没有后续分段
        if req_pkt.is_some() {
            if buf.ends_with(b"\n") {
                break;
            }
            match tokio::time::timeout(Duration::from_millis(80), stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) => break,
                Ok(Ok(n)) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = proto::parse(&buf) {
                        req_pkt = Some(p);
                    }
                    continue;
                }
                Err(_) => break, // 安静期无新数据：请求完整
            }
        }
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(p) = proto::parse(&buf) {
                    req_pkt = Some(p);
                }
            }
            Ok(_) => break, // EOF / 读错误
            Err(_) => {
                if req_pkt.is_some() {
                    break; // 总时间内头部已齐且无更多数据
                }
                // 头部未齐：继续等待剩余分段（总时限兜底）
            }
        }
    }
    let Some(req) = req_pkt else { return };
    let base = req.command & 0xFF;
    if base != cmd::GETFILEDATA && base != cmd::GETDIRFILES {
        return;
    }
    // extra: pkt_id:file_id[:offset]（GETDIRFILES 无断点续传，offset 可缺省）。
    // 带 ENCRYPTOPT 时扩展部是密封的取文件请求（spec §7）：先解封再取字段，
    // 槽位查找放在解封之后 —— 未解开的请求连槽位都不该探到。
    // 加密请求是方言无关的：内层数字按官方约定写十六进制；
    // id_candidates 十进制/十六进制都试，保持既有宽容度。
    let mut ctr_key: Option<[u8; 32]> = None;
    let parts: Vec<String>;
    if req.command & opt::ENCRYPTOPT != 0 {
        let inner = match crypto::open_file_request(
            &ctx.st.trust.own_keypair(),
            &String::from_utf8_lossy(&req.extra),
            req.pkt_no,
        ) {
            Ok((inner, true)) => {
                // enc_body：内层倒数第二段恒为 900000，末段是 64 位 hex 的 AES-256 钥
                let segs: Vec<&str> = inner.split(':').collect();
                match crypto::hex_decode_loose(segs[segs.len() - 1]) {
                    Some(k) if k.len() == 32 => {
                        ctr_key = Some(k.try_into().expect("长度已在上一行校验为 32"));
                    }
                    _ => {
                        ctx.st
                            .diag("tcp-enc-bad-key 文件请求的 CTR 钥不是 32 字节，断开");
                        return;
                    }
                }
                inner
            }
            Ok((inner, false)) => inner, // NOENC_FILEBODY：验证通过，回明文流
            Err(e) => {
                // 解不开的请求直接断开不给任何反馈：可能是敌意探测，也可能
                // 是对方还持着已被我们撤换的旧公钥
                oim_log!("[tcp] {peer} 加密取文件请求解封失败: {e}");
                ctx.st.diag(&format!("tcp-enc-open-fail {peer}: {e}"));
                return;
            }
        };
        // Task 10 自检依赖此标记确认加密路径被真实执行（而非回退明文）。
        // enc=1 表示正文确定走密钥流；绝不记录内层原文 —— 它的末段就是本次
        // 会话的 CTR 钥。
        ctx.st.diag(&format!(
            "tcp-hit enc={} {peer}",
            u8::from(ctr_key.is_some())
        ));
        let segs: Vec<String> = inner.split(':').map(|s| s.trim().to_string()).collect();
        // 掐掉尾部的加密参数段（enc: "900000"+"key" 两段；noenc: "4000000" 一段），
        // 剩下的才是 pkt:id[:offset]
        let body_len = if ctr_key.is_some() {
            segs.len().saturating_sub(2)
        } else {
            segs.len().saturating_sub(1)
        };
        parts = segs[..body_len.min(segs.len())].to_vec();
    } else {
        parts = String::from_utf8_lossy(&req.extra)
            .split(':')
            .map(|s| s.trim().to_string())
            .collect();
    }
    if parts.len() < 2 {
        return;
    }
    let offset = parts
        .get(2)
        .and_then(|s| num_flex_dec_first(s))
        .unwrap_or(0);

    // 各客户端对 ID 字段的进制约定不一（官方十六进制、部分实现十进制），
    // 对两种解释都尝试匹配，最大化兼容
    let pkt_cands = id_candidates(&parts[0]);
    let fid_cands = id_candidates(&parts[1]);
    let slot = ctx.st.transfer.lookup_slot(&pkt_cands, &fid_cands);
    let Some((path, size, is_dir)) = slot else {
        oim_log!(
            "[tcp] GETFILEDATA 未命中: from={peer} extra={:?} 候选pkt={pkt_cands:?} 候选id={fid_cands:?} 已提供={:?}",
            req.extra,
            ctx.st.transfer.slot_keys_preview(8)
        );
        ctx.st.diag(&format!(
            "tcp-miss {peer} extra={:?} pkt候选={pkt_cands:?} id候选={fid_cands:?}",
            String::from_utf8_lossy(&req.extra)
        ));
        return;
    };
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    oim_log!(
        "[tcp] {peer} 请求{} {fname} (offset {offset})",
        if is_dir { "目录" } else { "文件" }
    );
    ctx.st.diag(&format!(
        "tcp-hit {peer} file={fname} dir={is_dir} offset={offset}"
    ));

    if is_dir {
        // 目录必须走 GETDIRFILES 流；对端若误用 GETFILEDATA 则无法解析，直接断开
        if base != cmd::GETDIRFILES {
            ctx.st.diag(&format!(
                "tcp-dir-wrong-cmd {peer} file={fname} cmd={:#x}",
                req.command
            ));
            return;
        }
        // 整条目录流（头部+内容）统一过密钥流：包装在 writer 抽象上，
        // serve_dir_stream 对加密与否无感知。目录无断点续传，密钥流从流头起步
        // （显式传 0：GETDIRFILES 请求内层不含偏移）。
        let mut w: Box<dyn AsyncWrite + Unpin + Send> = match ctr_key {
            Some(k) => Box::new(crypto::EncStream::new(stream, &k, req.pkt_no, 0)),
            None => Box::new(stream),
        };
        let sent = serve_dir_stream(&mut w, &path, &fname).await;
        let _ = w.flush().await;
        let _ = w.shutdown().await;
        oim_log!("[tcp] 已向 {peer} 发送目录 {fname}: {sent} 字节");
        ctx.st.diag(&format!(
            "tcp-sent-dir {peer} dir={fname} bytes={sent} enc={}",
            ctr_key.is_some()
        ));
        return;
    }
    if base == cmd::GETDIRFILES {
        // 普通文件被按目录请求：拒绝，避免对端解析出乱七八糟的目录树
        ctx.st
            .diag(&format!("tcp-file-wrong-cmd {peer} file={fname}"));
        return;
    }

    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            ctx.st
                .diag(&format!("tcp-open-fail {}: {e}", path.display()));
            return;
        }
    };
    if offset > 0 {
        if offset >= size {
            // 断点续传请求越界：直接关连接，别把整个文件重发一遍
            ctx.st.diag(&format!(
                "tcp-bad-offset {peer} file={fname} offset={offset} size={size}"
            ));
            return;
        }
        if file.seek(io::SeekFrom::Start(offset)).await.is_err() {
            return;
        }
    }
    // 正文写出统一走 writer 抽象：加密请求时整条流过 AES-CTR 密钥流，
    // 密钥流位置 = 文件绝对偏移（EncStream::new 内部 seek），与对端读端对齐。
    let mut w: Box<dyn AsyncWrite + Unpin + Send> = match ctr_key {
        Some(k) => Box::new(crypto::EncStream::new(stream, &k, req.pkt_no, offset)),
        None => Box::new(stream),
    };
    // 只发公告时声明的字节数：文件在公告后被追加写入时，多发的部分会让
    // 对端按大小校验失败
    let mut remain = size.saturating_sub(offset);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut sent: u64 = 0;
    while remain > 0 {
        let want = (remain as usize).min(chunk.len());
        match file.read(&mut chunk[..want]).await {
            Ok(0) => break,
            Ok(n) => {
                if w.write_all(&chunk[..n]).await.is_err() {
                    break;
                }
                sent += n as u64;
                remain -= n as u64;
            }
            Err(_) => break,
        }
    }
    let _ = w.flush().await;
    // 主动关闭写端：对端据此判断传输结束
    let _ = w.shutdown().await;
    oim_log!("[tcp] 已向 {peer} 发送 {fname}: {sent} 字节");
    ctx.st
        .diag(&format!("tcp-sent {peer} file={fname} bytes={sent}"));
}

/* ---------- 目录传输（GETDIRFILES 流） ----------

官方格式：头部 `<头部长度16进制>:<名称>:<大小16进制>:<属性16进制>:`，
紧跟 <大小> 字节的内容。属性取值：1=普通文件，2=进入目录，3=返回上级
（此时名称固定为 "."，无内容）。目录树按深度优先展开。 */

/// 目录流内的条目属性
/// 一次目录传输最多接收的条目数，防御异常/恶意对端把磁盘写满
const DIR_MAX_ENTRIES: usize = 50_000;

/// 目录递归遍历上限，防御符号链接环与超深目录
const DIR_MAX_DEPTH: usize = 64;

/// 目录递归总字节数（用于公告体积/进度分母）
fn dir_total_size(root: &std::path::Path) -> u64 {
    fn walk(dir: &std::path::Path, depth: usize, acc: &mut u64) {
        if depth > DIR_MAX_DEPTH {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for ent in rd.flatten() {
            // 不跟随符号链接（symlink_metadata）
            let Ok(meta) = ent.metadata() else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk(&ent.path(), depth + 1, acc);
            } else if meta.is_file() {
                *acc += meta.len();
            }
        }
    }
    let mut acc = 0;
    walk(root, 0, &mut acc);
    acc
}

/// 目录流的一个操作
enum DirOp {
    Enter(String),
    File(PathBuf, String, u64),
    Ret,
}

/// 深度优先展开目录树为流操作序列
fn collect_dir_ops(root: &std::path::Path, root_name: &str) -> Vec<DirOp> {
    fn walk(dir: &std::path::Path, depth: usize, out: &mut Vec<DirOp>) {
        if depth > DIR_MAX_DEPTH {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut items: Vec<_> = rd.flatten().collect();
        items.sort_by_key(|e| e.file_name());
        for ent in items {
            let Ok(meta) = ent.metadata() else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().into_owned();
            if meta.is_dir() {
                out.push(DirOp::Enter(name));
                walk(&ent.path(), depth + 1, out);
                out.push(DirOp::Ret);
            } else if meta.is_file() {
                out.push(DirOp::File(ent.path(), name, meta.len()));
            }
        }
    }
    let mut out = vec![DirOp::Enter(root_name.to_string())];
    walk(root, 0, &mut out);
    out.push(DirOp::Ret);
    out
}

/// 服务端：把目录树按流发给对端，返回发出的内容字节数。
/// writer 用泛型抽象：明文传 TcpStream，加密时传 EncStream<TcpStream>，
/// 整条流（头部+内容）无差别过密钥流。
async fn serve_dir_stream<W: AsyncWrite + Unpin>(
    w: &mut W,
    root: &std::path::Path,
    root_name: &str,
) -> u64 {
    let mut sent = 0u64;
    let mut chunk = vec![0u8; 64 * 1024];
    for op in collect_dir_ops(root, root_name) {
        match op {
            DirOp::Enter(name) => {
                if w.write_all(&dirwire::header(&name, 0, dirattr::ENTER))
                    .await
                    .is_err()
                {
                    return sent;
                }
            }
            DirOp::Ret => {
                if w.write_all(&dirwire::header(".", 0, dirattr::RETPARENT))
                    .await
                    .is_err()
                {
                    return sent;
                }
            }
            DirOp::File(path, name, size) => {
                // 以登记时的大小为准：发送期间文件被改写也要保证头部与内容一致
                if w.write_all(&dirwire::header(&name, size, dirattr::REGULAR))
                    .await
                    .is_err()
                {
                    return sent;
                }
                let Ok(mut f) = tokio::fs::File::open(&path).await else {
                    // 打开失败：内容按 0 字节补齐，流结构不能错位
                    if !write_zeros(w, size, &mut chunk).await {
                        return sent;
                    }
                    sent += size;
                    continue;
                };
                let mut remain = size;
                while remain > 0 {
                    let want = (remain as usize).min(chunk.len());
                    match f.read(&mut chunk[..want]).await {
                        Ok(0) => break,
                        Ok(n) => {
                            if w.write_all(&chunk[..n]).await.is_err() {
                                return sent;
                            }
                            sent += n as u64;
                            remain -= n as u64;
                        }
                        Err(_) => break,
                    }
                }
                // 文件变短：补零到头部声明的长度，避免对端错位解析后续条目
                if remain > 0 {
                    if !write_zeros(w, remain, &mut chunk).await {
                        return sent;
                    }
                    sent += remain;
                }
            }
        }
    }
    sent
}

async fn write_zeros<W: AsyncWrite + Unpin>(w: &mut W, mut n: u64, buf: &mut [u8]) -> bool {
    for b in buf.iter_mut() {
        *b = 0;
    }
    while n > 0 {
        let wr = (n as usize).min(buf.len());
        if w.write_all(&buf[..wr]).await.is_err() {
            return false;
        }
        n -= wr as u64;
    }
    true
}

fn num_flex_dec_first(t: &str) -> Option<u64> {
    let t = t.trim();
    if let Ok(v) = t.parse::<u64>() {
        return Some(v);
    }
    u64::from_str_radix(t.trim_start_matches("0x"), 16).ok()
}

/// ID 字段的所有可能数值解释：十进制与十六进制（去重）
fn id_candidates(s: &str) -> Vec<u32> {
    let t = s.trim();
    let mut out = Vec::new();
    if t.is_empty() {
        return out;
    }
    if let Ok(d) = t.parse::<u32>() {
        out.push(d);
    }
    if let Ok(h) = u32::from_str_radix(t.trim_start_matches("0x").trim_start_matches("0X"), 16) {
        if !out.contains(&h) {
            out.push(h);
        }
    }
    out
}

/// 客户端：从对端下载一个附件到配置的接收目录（后台任务，进度走事件）。
/// `rid` 为对端公告中的原始 ID 字符串（进制不明，必须原样回传）；
/// 为空时回退用 file_id 的十六进制形式（兼容旧记录）。
/// `expect_size` 为公告中的字节数，用于进度百分比与截断校验（0 表示未知）。
#[allow(clippy::too_many_arguments)]
pub async fn download_file_task(
    ctx: &NetCtx,
    key: &str,
    pkt_no: u32,
    file_id: u32,
    name: &str,
    rid: &str,
    expect_size: u64,
    is_dir: bool,
) -> Result<PathBuf, String> {
    // 三个早退分支以前直接 `?` 返回：只有 command 层记一条日志，没有 file-progress
    // 失败事件 —— 而前端在点下载的那一刻就把卡片置成了「下载中」。于是「对端不在线」
    // 时点重新下载，卡片会永远挂在「下载中」：既看不到失败提示，也没有重试入口。
    // 走 fail_download 才让界面落到 failed + 可重试。
    let Some(peer) = ctx.st.peers.get(key) else {
        return fail_download_early(ctx, key, pkt_no, file_id, "对方不在线");
    };
    let Some(target) = peer_addr(&peer) else {
        return fail_download_early(ctx, key, pkt_no, file_id, "无效的对方地址");
    };

    let cfg = ctx.st.config();
    let dir = PathBuf::from(if cfg.download_dir.is_empty() {
        ctx.st
            .data_dir
            .join("接收文件")
            .to_string_lossy()
            .into_owned()
    } else {
        cfg.download_dir.clone()
    });
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return fail_download_early(ctx, key, pkt_no, file_id, &format!("创建接收目录失败: {e}"));
    }

    let mut safe_name: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' {
                '_'
            } else {
                c
            }
        })
        .collect();
    // 防御对端构造的路径穿越/空名
    if safe_name.trim().is_empty() || safe_name.trim_matches('.').is_empty() {
        safe_name = format!("file-{file_id:x}");
    }
    // 临时文件/目录与最终目标同级、独立命名（不能用 with_extension，会吃掉真实扩展名）
    let tmp_path = dir.join(format!(
        ".oim-{:x}-{}.part",
        file_id,
        DL_SEQ.fetch_add(1, Ordering::Relaxed)
    ));

    if is_dir {
        return download_dir_task(
            ctx,
            key,
            target,
            pkt_no,
            file_id,
            rid,
            expect_size,
            &dir,
            &safe_name,
            &tmp_path,
        )
        .await;
    }

    // 对端接受连接却不回数据，多半是请求里数字字段的进制不合它的口味：
    // 换一种方言重试，命中后记住，后续下载不再多花往返。
    //
    // 例外：公告大小就是 0（空文件）——空文件的完整传输恰好也是 0 字节，
    // 与「对端不认方言」在字节层面无法区分。此时收到 0 字节就是完整成功，
    // 立即收工，不再花往返试其余方言（结果不会因方言而不同），否则 4 种
    // 方言全部返回 0 字节后会被误判成「对方未返回文件数据」而失败。
    let mut result: Result<(u64, bool), String> = Ok((0, false));
    for idx in ctx.st.transfer.dialect_order(&peer.ip, DIALECTS.len()) {
        let d = DIALECTS[idx];
        result = fetch_to_file(
            ctx,
            key,
            target,
            pkt_no,
            file_id,
            rid,
            expect_size,
            d,
            &tmp_path,
        )
        .await;
        match &result {
            Ok(_) if expect_size == 0 => break, // 空文件：0 字节即完整传输
            Ok((0, _)) => {
                ctx.st.diag(&format!(
                    "dl-try {key} pkt={pkt_no} id={file_id:x} 方言#{idx}({d:?}) -> 0 字节，换下一种"
                ));
                let _ = tokio::fs::remove_file(&tmp_path).await;
                continue;
            }
            Ok((n, _)) => {
                ctx.st.transfer.remember_dialect(&peer.ip, idx);
                ctx.st
                    .diag(&format!("dl-try {key} 方言#{idx} 命中，收到 {n} 字节"));
                break;
            }
            // 连接层面的失败换方言也没用，直接报错
            Err(_) => break,
        }
    }
    match result {
        Ok((0, _)) if expect_size > 0 => {
            // 对端接受了连接但没有回数据，而公告大小非 0。
            //
            // 但「判失败」之前必须先看落盘结果：真机上出现过「数据其实完整落盘，
            // 追踪却记成 failed」的矛盾记录（2026-09），界面上既显示失败、又不敢
            // 用这个文件。所以这里先尝试采用已完成的文件，只有确实不完整才判失败。
            if let Some(path) =
                adopt_completed_download(ctx, &tmp_path, &dir, &safe_name, expect_size)
            {
                // 抢救路径同样要去重：这份内容可能早就有一份了（ADR-0004）
                let path = dedup_adopted_download(path, &ctx.st.transfer);
                ctx.st.diag(&format!(
                    "dl-adopt {key} pkt={pkt_no} id={file_id:x} -> {} ({expect_size}B，对端未回结束信号但文件已完整)",
                    path.display()
                ));
                emit_download_done(ctx, key, pkt_no, file_id, &path, expect_size);
                return Ok(path);
            }
            let _ = tokio::fs::remove_file(&tmp_path).await;
            ctx.st.diag(&format!(
                "dl-empty {key} pkt={pkt_no} id={file_id:x}: 对端未返回数据"
            ));
            let e = "对方未返回文件数据：文件可能已被对方撤回或过期，\
                     也可能是对方客户端不兼容（已尝试全部请求方言）"
                .to_string();
            fail_download(ctx, key, pkt_no, file_id, &e);
            Err(e)
        }
        Ok((total, _)) if expect_size > 0 && total < expect_size => {
            // 连接中途断开：落盘半截文件会静默损坏，按失败处理
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let e = format!("传输中断：只收到 {total}/{expect_size} 字节");
            ctx.st
                .diag(&format!("dl-short {key} pkt={pkt_no} id={file_id:x}: {e}"));
            fail_download(ctx, key, pkt_no, file_id, &e);
            Err(e)
        }
        Ok((total, enc)) => {
            // 重名判定推迟到落盘瞬间，避免并发下载抢同一个目标名；
            // 先按内容去重（同内容不再落第二份，ADR-0004）
            let Some(final_path) = settle_download(&dir, &tmp_path, &safe_name, &ctx.st.transfer)
            else {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                let e = "保存文件失败".to_string();
                fail_download(ctx, key, pkt_no, file_id, &e);
                return Err(e);
            };
            ctx.st.diag(&format!(
                "dl-done {key} pkt={pkt_no} id={file_id:x} -> {} ({total}B) enc={enc}",
                final_path.display()
            ));
            emit_download_done(ctx, key, pkt_no, file_id, &final_path, total);
            Ok(final_path)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            ctx.st
                .diag(&format!("dl-fail {key} pkt={pkt_no} id={file_id:x}: {e}"));
            fail_download(ctx, key, pkt_no, file_id, &e);
            Err(e)
        }
    }
}

/// 前端把「下载完成」落到消息与界面上（进度条收尾 + 历史记录 state=done + path）
fn emit_download_done(
    ctx: &NetCtx,
    key: &str,
    pkt_no: u32,
    file_id: u32,
    path: &std::path::Path,
    total: u64,
) {
    ctx.st.emit(
        wire::evt::FILE_PROGRESS,
        json!({"key": key, "pkt": pkt_no, "file_id": file_id,
               "transferred": total, "total": total, "done": true,
               "path": path.to_string_lossy()}),
    );
    ctx.st
        .history
        .update_history_file(key, pkt_no, file_id, |f| {
            f["state"] = "done".into();
            f["path"] = Value::String(path.to_string_lossy().into_owned());
        });
}

/// 失败之前先抢救：数据其实已经完整落盘、只是没拿到对端的结束信号时，
/// 把这份完整文件认下来（改名到最终路径并返回），不要判失败。
///
/// 真机依据（2026-09）：官方客户端发来的剪贴板图，`接收文件/` 里躺着字节数与
/// 公告完全一致、PNG 以 IEND+CRC 正常收尾的完整文件，而记录却是 failed —— 既
/// 不敢被「添加到表情」使用，界面上还显示红字失败。
fn adopt_completed_download(
    _ctx: &NetCtx,
    tmp_path: &std::path::Path,
    dir: &std::path::Path,
    safe_name: &str,
    expect_size: u64,
) -> Option<PathBuf> {
    adopt_completed_download_pure(tmp_path, dir, safe_name, expect_size)
}

/// adopt_completed_download 的纯逻辑（不依赖 ctx，便于单测）：
/// 1) 本次尝试的临时文件已完整 → 改名到最终路径采用；
/// 2) 目标文件本身已是一份完整文件 → 直接采用（绝不删）。
/// 拿不出完整文件才返回 None，交给正常失败流程。
fn adopt_completed_download_pure(
    tmp_path: &std::path::Path,
    dir: &std::path::Path,
    safe_name: &str,
    expect_size: u64,
) -> Option<PathBuf> {
    if expect_size == 0 {
        return None;
    }
    // 1) 本次尝试的临时文件已经完整
    if file_size(tmp_path) == Some(expect_size) {
        let final_path = unique_path(&dir.join(safe_name));
        if std::fs::rename(tmp_path, &final_path).is_ok() {
            return Some(final_path);
        }
    }
    // 2) 目标文件本身已是一份完整文件（例如上一次尝试其实传完了，只是记录被后来的
    //    失败覆盖）。这时直接采用它，绝不能再当成失败去删。
    let candidate = dir.join(safe_name);
    if file_size(&candidate) == Some(expect_size) {
        return Some(candidate);
    }
    None
}

/// 文件大小；不存在返回 None
fn file_size(p: &std::path::Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.len())
}

/// 客户端：以 GETDIRFILES 流方式接收整个目录树
#[allow(clippy::too_many_arguments)]
async fn download_dir_task(
    ctx: &NetCtx,
    key: &str,
    target: SocketAddr,
    pkt_no: u32,
    file_id: u32,
    rid: &str,
    expect_size: u64,
    parent: &std::path::Path,
    safe_name: &str,
    tmp_root: &std::path::Path,
) -> Result<PathBuf, String> {
    // 与取文件同理：对端不认我方请求方言时换一种重试
    let peer_ip = target.ip().to_string();
    let mut res: Result<Option<u64>, String> = Ok(None);
    for idx in ctx.st.transfer.dialect_order(&peer_ip, DIALECTS.len()) {
        res = fetch_dir_tree(
            ctx,
            key,
            target,
            pkt_no,
            file_id,
            rid,
            expect_size,
            DIALECTS[idx],
            tmp_root,
        )
        .await;
        match &res {
            Ok(None) => {
                ctx.st.diag(&format!(
                    "dl-dir-try {key} pkt={pkt_no} id={file_id:x} 方言#{idx} -> 无数据，换下一种"
                ));
                let _ = tokio::fs::remove_dir_all(tmp_root).await;
                continue;
            }
            Ok(Some(_)) => {
                ctx.st.transfer.remember_dialect(&peer_ip, idx);
                break;
            }
            // 目录流解析出错说明对端确实在回数据，只是内容有问题，换方言无益
            Err(_) => break,
        }
    }
    match res {
        Ok(None) => {
            let _ = tokio::fs::remove_dir_all(tmp_root).await;
            let e = "对方未返回目录数据：可能已被撤回，或对方客户端不兼容\
                     （已尝试全部请求方言）"
                .to_string();
            ctx.st
                .diag(&format!("dl-dir-empty {key} pkt={pkt_no} id={file_id:x}"));
            fail_download(ctx, key, pkt_no, file_id, &e);
            Err(e)
        }
        Ok(Some(total)) => {
            // 落盘瞬间才定名，避免并发接收抢同一个目录名
            let final_path = unique_path(&parent.join(safe_name));
            // 同款收尾：改名失败（目标被占、跨设备、权限）也必须推失败事件，
            // 否则目录卡片同样会永远停在「下载中」
            if let Err(e) = std::fs::rename(tmp_root, &final_path) {
                return fail_download_early(
                    ctx,
                    key,
                    pkt_no,
                    file_id,
                    &format!("保存目录失败: {e}"),
                );
            }
            ctx.st.diag(&format!(
                "dl-dir-done {key} pkt={pkt_no} id={file_id:x} -> {} ({total}B)",
                final_path.display()
            ));
            ctx.st.emit(
                wire::evt::FILE_PROGRESS,
                json!({"key": key, "pkt": pkt_no, "file_id": file_id,
                       "transferred": total, "total": total, "done": true,
                       "path": final_path.to_string_lossy()}),
            );
            ctx.st
                .history
                .update_history_file(key, pkt_no, file_id, |f| {
                    f["state"] = "done".into();
                    f["path"] = Value::String(final_path.to_string_lossy().into_owned());
                });
            Ok(final_path)
        }
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(tmp_root).await;
            ctx.st.diag(&format!(
                "dl-dir-fail {key} pkt={pkt_no} id={file_id:x}: {e}"
            ));
            fail_download(ctx, key, pkt_no, file_id, &e);
            Err(e)
        }
    }
}

/// 目录流接收：解析头部序列并按深度重建目录树，返回写入的内容字节数
#[allow(clippy::too_many_arguments)]
async fn fetch_dir_tree(
    ctx: &NetCtx,
    key: &str,
    target: SocketAddr,
    pkt_no: u32,
    file_id: u32,
    rid: &str,
    expect_size: u64,
    d: Dialect,
    tmp_root: &std::path::Path,
) -> Result<Option<u64>, String> {
    let (mut stream, _enc) =
        open_transfer(ctx, target, pkt_no, file_id, rid, cmd::GETDIRFILES, d, 0).await?;
    std::fs::create_dir_all(tmp_root).map_err(|e| format!("创建临时目录失败: {e}"))?;

    let mut rd = StreamReader::new(stream_timeout());
    let mut cur = tmp_root.to_path_buf();
    let mut depth: usize = 0;
    let mut total = 0u64;
    let mut got_root = false;
    let mut entries = 0usize;
    let mut last_emit = Instant::now();

    loop {
        let Some(head) = rd.read_header(&mut stream).await? else {
            break; // 流正常结束
        };
        let (name, size, attr) = head;
        entries += 1;
        if entries > DIR_MAX_ENTRIES {
            return Err(format!("目录条目超过 {DIR_MAX_ENTRIES} 个，已中止"));
        }
        // 扩展位不参与类型判断（官方类型值在低 8 位）
        match attr & 0xFF {
            dirattr::ENTER => {
                if depth > DIR_MAX_DEPTH {
                    return Err("目录层级过深，已中止".into());
                }
                if !got_root {
                    // 首个 ENTER 是目录自身，直接落在临时根上，不再嵌套一层
                    got_root = true;
                    depth += 1;
                    continue;
                }
                cur = cur.join(safe_component(&name));
                depth += 1;
                std::fs::create_dir_all(&cur).map_err(|e| format!("创建子目录失败: {e}"))?;
            }
            dirattr::RETPARENT => {
                if depth == 0 {
                    return Err("目录流结构异常（多余的返回上级）".into());
                }
                depth -= 1;
                if depth == 0 {
                    break; // 根目录结束
                }
                cur = cur
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| tmp_root.to_path_buf());
                // 越界保护：任何情况下都不能爬到临时根之上
                if !cur.starts_with(tmp_root) {
                    return Err("目录流试图越出接收目录".into());
                }
            }
            dirattr::REGULAR => {
                if !got_root {
                    return Err("目录流未以目录条目开始".into());
                }
                let path = cur.join(safe_component(&name));
                let mut f = tokio::fs::File::create(&path)
                    .await
                    .map_err(|e| format!("创建文件失败: {e}"))?;
                let written = rd.copy_exact(&mut stream, &mut f, size).await?;
                f.flush().await.map_err(|e| format!("写入失败: {e}"))?;
                total += written;
                if written < size {
                    return Err(format!("传输中断：{name} 只收到 {written}/{size} 字节"));
                }
                if last_emit.elapsed() >= Duration::from_millis(150) {
                    last_emit = Instant::now();
                    ctx.st.emit(
                        wire::evt::FILE_PROGRESS,
                        json!({"key": key, "pkt": pkt_no, "file_id": file_id,
                               "transferred": total, "total": expect_size, "done": false}),
                    );
                }
            }
            // 符号链接/设备文件/资源分支等：不落盘，但内容必须读掉以免流错位
            other => {
                let skipped = rd.skip_exact(&mut stream, size).await?;
                ctx.st.diag(&format!(
                    "dl-dir-skip {key} 跳过非常规条目 {name}（类型 {other}，{skipped} 字节）"
                ));
                if skipped < size {
                    return Err(format!("传输中断：{name} 只收到 {skipped}/{size} 字节"));
                }
            }
        }
    }
    if !got_root {
        // 一条头部都没读到：交给上层换方言重试
        return Ok(None);
    }
    Ok(Some(total))
}

/// 目录名/文件名逐段清洗：拒绝路径分隔符与 `..`，防止流内容写到接收目录之外
fn safe_component(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '\0' => '_',
            _ => c,
        })
        .collect();
    let t = cleaned.trim();
    if t.is_empty() || t.trim_matches('.').is_empty() {
        return "unnamed".into();
    }
    t.to_string()
}

fn stream_timeout() -> Duration {
    Duration::from_secs(60)
}

/// 带缓冲的目录流读取器（头部与内容在同一 TCP 流里交错）
struct StreamReader {
    buf: Vec<u8>,
    pos: usize,
    timeout: Duration,
}

impl StreamReader {
    fn new(timeout: Duration) -> Self {
        StreamReader {
            buf: Vec::new(),
            pos: 0,
            timeout,
        }
    }

    fn avail(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// 补充至少 1 字节；返回 false 表示对端已关闭
    async fn fill<R: AsyncRead + Unpin>(&mut self, stream: &mut R) -> Result<bool, String> {
        if self.pos > 0 && self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        let mut chunk = [0u8; 64 * 1024];
        let n = match tokio::time::timeout(self.timeout, stream.read(&mut chunk)).await {
            Ok(r) => r.map_err(|e| format!("接收数据失败: {e}"))?,
            Err(_) => return Err("接收超时（对方长时间无数据）".into()),
        };
        if n == 0 {
            return Ok(false);
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(true)
    }

    /// 读一个条目头部：`<总长16进制>:<名称>:<大小16进制>:<属性16进制>:`
    async fn read_header<R: AsyncRead + Unpin>(
        &mut self,
        stream: &mut R,
    ) -> Result<Option<(String, u64, u32)>, String> {
        // 先取长度字段（第一个冒号之前）
        let colon;
        loop {
            if let Some(i) = self.buf[self.pos..].iter().position(|&b| b == b':') {
                colon = i;
                break;
            }
            if self.avail() > 64 {
                return Err("目录流头部异常（长度字段过长）".into());
            }
            if !self.fill(stream).await? {
                return if self.avail() == 0 {
                    Ok(None) // 干净结束
                } else {
                    Err("目录流在头部中途中断".into())
                };
            }
        }
        let len_str = String::from_utf8_lossy(&self.buf[self.pos..self.pos + colon])
            .trim()
            .to_string();
        let head_len = u64::from_str_radix(len_str.trim_start_matches("0x"), 16)
            .map_err(|_| format!("目录流头部长度无法解析: {len_str:?}"))?
            as usize;
        if head_len <= len_str.len() || head_len > 4096 {
            return Err(format!("目录流头部长度不合理: {head_len}"));
        }
        while self.avail() < head_len {
            if !self.fill(stream).await? {
                return Err("目录流在头部中途中断".into());
            }
        }
        let head = self.buf[self.pos..self.pos + head_len].to_vec();
        self.pos += head_len;
        // 解析规则与写端/假对端同源（dirwire::parse_header）：名称里的冒号、扩展段都在这边处理
        dirwire::parse_header(&head)
            .map(Some)
            .ok_or_else(|| "目录流头部字段不足或无法解析".into())
    }

    /// 丢弃接下来的 want 字节（用于跳过不落盘的条目），返回实际跳过量
    async fn skip_exact<R: AsyncRead + Unpin>(
        &mut self,
        stream: &mut R,
        want: u64,
    ) -> Result<u64, String> {
        let mut left = want;
        while left > 0 {
            if self.avail() == 0 && !self.fill(stream).await? {
                break;
            }
            let take = (left as usize).min(self.avail());
            self.pos += take;
            left -= take as u64;
        }
        Ok(want - left)
    }

    /// 把接下来的 want 字节写入文件，返回实际写入量（不足即为对端提前断流）
    async fn copy_exact<R: AsyncRead + Unpin>(
        &mut self,
        stream: &mut R,
        out: &mut tokio::fs::File,
        want: u64,
    ) -> Result<u64, String> {
        let mut left = want;
        while left > 0 {
            if self.avail() == 0 && !self.fill(stream).await? {
                break;
            }
            let take = (left as usize).min(self.avail());
            out.write_all(&self.buf[self.pos..self.pos + take])
                .await
                .map_err(|e| format!("写入文件失败: {e}"))?;
            self.pos += take;
            left -= take as u64;
        }
        Ok(want - left)
    }
}

/* ---------- 取文件请求的方言 ----------

GETFILEDATA/GETDIRFILES 的附加数据是 `包编号:文件ID:偏移`，但各实现对这三个
数字用什么进制书写并不一致：官方 IP Messenger 用十六进制，部分中文客户端沿用
公告里的十进制。我方服务端两种都认（见 id_candidates），但请求方向只能二选一，
之前固定发十进制 —— 对按官方约定解析的对端（飞秋等）就永远对不上号，
表现为"连接成功但一个字节都收不到"。

这里改成按方言表依次尝试：只有在对端接受连接却返回 0 字节时才换下一种，
命中后记住该对端的方言，后续下载直接用对的那种。 */

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dialect {
    /// 包编号用十六进制书写
    hex_pkt: bool,
    /// 文件 ID 用十六进制书写（否则原样回传对端公告里的字符串）
    hex_id: bool,
    /// 请求行以换行结尾
    newline: bool,
}

pub const DIALECTS: [Dialect; 4] = [
    // 1) 现状：包编号十进制 + ID 原样回显（本客户端与部分实现）
    Dialect {
        hex_pkt: false,
        hex_id: false,
        newline: true,
    },
    // 2) 官方包编号十六进制 + ID 仍按对端公告原样
    Dialect {
        hex_pkt: true,
        hex_id: false,
        newline: false,
    },
    // 3) 全按官方约定：包编号与 ID 都是十六进制
    Dialect {
        hex_pkt: true,
        hex_id: true,
        newline: false,
    },
    // 4) 包编号十进制 + ID 十六进制
    Dialect {
        hex_pkt: false,
        hex_id: true,
        newline: true,
    },
];

/// 密封取文件请求的内层串（spec §2.3）：
/// `<pkt_hex>:<fileid_hex>[:<offset_dec>]:900000:<key_hex>`。
/// 偏移只在断点续传（offset > 0）时携带，且按 **十进制** 书写 —— 官方口径，
/// 我们的服务端也以 num_flex_dec_first 十进制优先解析该字段；若误写十六进制，
/// 全数字的偏移（如 777=0x309）会被静默读错、从错误位置续传。
fn file_request_inner(pkt_field: &str, id_field: &str, offset: u64, key_hex: &str) -> String {
    let mut inner = format!("{pkt_field}:{id_field}");
    if offset > 0 {
        inner.push_str(&format!(":{offset}")); // 断点续传才带偏移（十进制，spec §2.3）
    }
    inner.push_str(":900000:");
    inner.push_str(key_hex);
    inner
}

/// 建立传输连接并发出取文件/取目录请求，返回供下载循环读取的流。
///
/// 加密路径（spec §7）：对端声明 CAPFILEENC 且我方加密开关开启时，扩展部改为
/// 密封的内层 `{pkt:x}:{id:x}[:{offset:x}]:900000:{key_hex}`（随机会话钥，
/// 请求方言无关），命令追加 ENCRYPTOPT|ENCFILEOPT；返回的读取端用同一把钥
/// 包上 EncStream —— 密钥流位置 = 流绝对偏移，断点续传时 seek(offset) 免费对齐。
/// 返回类型用 trait object 而非 TcpStream/枚举：两个调用点只读不写，
/// 统一读端让下载循环零分支。
/// pub(crate)：selftest 的断点续传腿直接以非零偏移调用本下载路径做回归验证。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_transfer(
    ctx: &NetCtx,
    target: SocketAddr,
    pkt_no: u32,
    file_id: u32,
    rid: &str,
    command: u32,
    d: Dialect,
    offset: u64,
) -> Result<(Box<dyn AsyncRead + Unpin + Send>, bool), String> {
    let cfg = ctx.st.config();
    let mut stream = tokio::time::timeout(Duration::from_secs(6), TcpStream::connect(target))
        .await
        .map_err(|_| "连接超时".to_string())?
        .map_err(|e| format!("连接失败: {e}"))?;
    let pkt_field = if d.hex_pkt {
        format!("{pkt_no:x}")
    } else {
        pkt_no.to_string()
    };
    let id_field = if d.hex_id || rid.is_empty() {
        format!("{file_id:x}")
    } else {
        rid.to_string()
    };
    // CTR nonce 由 TCP 请求行的包号派生：收发双方都拿它当密钥流种子（spec §7）
    let req_pkt_no = proto::next_packet_no();

    let peer_ip = target.ip().to_string();
    // 密封失败（如公钥缺失）直接报错而不是回退明文：
    // 对端既然广告了文件流加密能力，静默明文会让用户误以为传输是加密的
    let enc = if cfg.encrypt && ctx.st.trust.peer_capa(&peer_ip) & crypto::CAPA_CAPFILEENC != 0 {
        let peer_pub =
            ctx.st.trust.peer_pubkey(&peer_ip).ok_or_else(|| {
                format!("{peer_ip} 广告了文件流加密能力但缺少公钥缓存，拒绝明文回退")
            })?;
        let key: [u8; 32] = rand::random();
        let inner = file_request_inner(
            &format!("{pkt_no:x}"),
            &format!("{file_id:x}"),
            offset,
            &crypto::hex_lower(&key),
        );
        let sealed =
            crypto::seal_file_request(&peer_pub, &ctx.st.trust.own_keypair(), req_pkt_no, &inner)?;
        Some((key, sealed))
    } else {
        None
    };

    // 加密请求在命令位上声明：ENCRYPTOPT（扩展部密封）| ENCFILEOPT（正文走密钥流）
    let command = if enc.is_some() {
        command | opt::ENCRYPTOPT | opt::ENCFILEOPT
    } else {
        command
    };
    // 明文请求保持既有线上字节（extra = pkt:id + 终止符 0）；
    // 加密请求的扩展部整体是密封串，绝不能再拼 ":0" —— 那会被当成
    // 内层最后一个段，破坏解封。
    let mut req = format!(
        "1:{}:{}:{}:{}:",
        req_pkt_no,
        my_user(&cfg),
        my_host(),
        command
    );
    match &enc {
        Some((_, sealed)) => {
            // 加密请求方言无关：恒以换行收尾
            req.push_str(sealed);
            req.push('\n');
        }
        None => {
            req.push_str(&dirwire::request_line(&pkt_field, &id_field, 0));
            if d.newline {
                req.push('\n');
            }
        }
    }
    oim_log!(
        "[download] 连接 {target} 请求 cmd={command:#x} pkt={pkt_field} id={id_field} enc={}",
        enc.is_some()
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("发送请求失败: {e}"))?;
    Ok((
        match enc {
            Some((key, _)) => Box::new(crypto::EncStream::new(stream, &key, req_pkt_no, offset)),
            None => Box::new(stream),
        },
        enc.is_some(), // 是否加密流（UI 区分「下载/解密」状态）
    ))
}

/// 早退分支出错时的收尾：先 `fail_download`，再返回同一个原因的 Err。
///
/// 与 `?` 的差别就是那个事件：`fail_download` 让前端卡片落到 failed（可重试），
/// 只写日志的 Err 会让卡片永远停在「下载中」—— 真机上「对端离线时点重新下载，
/// 一直转圈」就是这么来的。
fn fail_download_early<T>(
    ctx: &NetCtx,
    key: &str,
    pkt_no: u32,
    file_id: u32,
    err: &str,
) -> Result<T, String> {
    fail_download(ctx, key, pkt_no, file_id, err);
    Err(err.to_string())
}

/// 下载失败的统一收尾：推事件 + 回写历史，避免卡片永远停在"下载中"
fn fail_download(ctx: &NetCtx, key: &str, pkt_no: u32, file_id: u32, err: &str) {
    ctx.st.emit(
        wire::evt::FILE_PROGRESS,
        json!({"key": key, "pkt": pkt_no, "file_id": file_id,
               "transferred": 0, "total": 0, "done": false, "error": err}),
    );
    ctx.st
        .history
        .update_history_file(key, pkt_no, file_id, |f| {
            // 半截文件不留：曾经出现过「追踪状态 failed，但文件其实完整躺在下载目录里」
            // 的自相矛盾记录（2026-09 真机），界面上既看不到重试入口、又不敢用这个文件。
            // 清掉落盘结果后，重试下载会重新拉一份完整文件。
            //
            // 只在「文件大小与公告不一致」时删：极端时序下（同一路径被别的下载抢先完成
            // 并改名进来）不误删别人的完整文件。
            let path = f.get("path").and_then(|p| p.as_str()).map(str::to_string);
            let expect = f.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            if let Some(p) = path {
                let actual = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                if actual != expect {
                    let _ = std::fs::remove_file(&p);
                    f["path"] = Value::Null;
                }
            }
            f["state"] = "failed".into();
            f["error"] = Value::String(err.to_string());
        });
}

#[allow(clippy::too_many_arguments)]
async fn fetch_to_file(
    ctx: &NetCtx,
    key: &str,
    target: SocketAddr,
    pkt_no: u32,
    file_id: u32,
    rid: &str,
    expect_size: u64,
    d: Dialect,
    tmp: &std::path::Path,
) -> Result<(u64, bool), String> {
    // 读取端可能是 TcpStream 或解密包装（open_transfer 决定）；enc 用于
    // 前端区分「下载中（加密流）」与「解密完成」两个状态
    let (mut stream, enc) =
        open_transfer(ctx, target, pkt_no, file_id, rid, cmd::GETFILEDATA, d, 0).await?;

    let mut file = tokio::fs::File::create(tmp)
        .await
        .map_err(|e| format!("创建临时文件失败: {e}"))?;
    let mut total: u64 = 0;
    let mut last_emit = Instant::now();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        // 已收满公告字节数就停：部分实现收完不主动关连接，读到 EOF 会一直阻塞
        if expect_size > 0 && total >= expect_size {
            break;
        }
        let want = if expect_size > 0 {
            ((expect_size - total) as usize).min(chunk.len())
        } else {
            chunk.len()
        };
        // 长时间无数据视为对端异常，避免任务永久挂起
        let n = match tokio::time::timeout(Duration::from_secs(60), stream.read(&mut chunk[..want]))
            .await
        {
            Ok(r) => r.map_err(|e| format!("接收数据失败: {e}"))?,
            Err(_) => return Err("接收超时（对方长时间无数据）".into()),
        };
        if n == 0 {
            break;
        }
        file.write_all(&chunk[..n])
            .await
            .map_err(|e| format!("写入文件失败: {e}"))?;
        total += n as u64;
        if last_emit.elapsed() >= Duration::from_millis(150) {
            last_emit = Instant::now();
            ctx.st.emit(
                wire::evt::FILE_PROGRESS,
                json!({"key": key, "pkt": pkt_no, "file_id": file_id,
                       "transferred": total, "total": expect_size, "done": false,
                       "enc": enc}),
            );
        }
    }
    file.flush().await.map_err(|e| format!("写入失败: {e}"))?;
    drop(file);
    oim_log!("[download] 从 {target} 接收完成: {total} 字节 enc={enc}");
    Ok((total, enc))
}

/// 流式算一份文件的 SHA-256：大文件不能整块读进内存（ADR-0004 的判据）
fn file_sha256(path: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(crypto::hex_lower(&hasher.finalize()))
}

/// `adopt_completed_download` 之后补一步去重：它已经把文件落到最终名字了，
/// 若同内容已有一份，就把刚落的这份删掉、复用老的（ADR-0004）。
fn dedup_adopted_download(
    path: PathBuf,
    transfer: &crate::state::transfer::TransferStore,
) -> PathBuf {
    let Ok(size) = std::fs::metadata(&path).map(|m| m.len()) else {
        return path;
    };
    let Some(hash) = file_sha256(&path) else {
        return path;
    };
    if let Some(existing) = transfer.received_lookup(&hash, size) {
        let _ = std::fs::remove_file(&path);
        return existing;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    transfer.received_insert(&hash, &path, size, &name);
    path
}

/// 两者的扩展名是否一致（大小写不敏感）—— 复用已有文件的前提。
fn same_ext(existing: &std::path::Path, announced_name: &str) -> bool {
    let a = existing
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let b = std::path::Path::new(announced_name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    a == b
}

/// 接收收尾：**先按内容判重，再决定怎么落地**（ADR-0004）。
///
/// 命中已有同内容 → **复用那份的路径**（不新建名字、不做硬链接）：目录入口不增加，
/// 这才是「下载目录文件过多」的根源；硬链接/inode 不是跨平台的东西（exFAT/FAT32、
/// 部分网络盘不支持），所以只认路径。
/// 未命中 → 照旧 `unique_path` + rename，并记进内容索引。
/// 返回 `None` 表示落盘失败（调用方按失败收尾）。
fn settle_download(
    dir: &std::path::Path,
    tmp: &std::path::Path,
    safe_name: &str,
    transfer: &crate::state::transfer::TransferStore,
) -> Option<PathBuf> {
    let size = std::fs::metadata(tmp).ok()?.len();
    let hash = file_sha256(tmp);
    if let Some(h) = hash.as_deref() {
        if let Some(existing) = transfer.received_lookup(h, size) {
            // 扩展名一致才复用：内联预览（read_image_data）按**路径的扩展名**判 MIME，
            // 同内容的 `.bin` 与 `.png` 撞一起会让图片不预览 —— 这条保证优先于极限去重。
            if same_ext(&existing, safe_name) {
                let _ = std::fs::remove_file(tmp);
                return Some(existing);
            }
        }
    }
    let target = unique_path(&dir.join(safe_name));
    std::fs::rename(tmp, &target).ok()?;
    if let Some(h) = hash.as_deref() {
        transfer.received_insert(h, &target, size, safe_name);
    }
    Some(target)
}

/// 目标路径已存在时追加 (1)/(2)…
fn unique_path(path: &std::path::Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    for i in 1..10000u32 {
        let candidate = if ext.is_empty() {
            path.with_file_name(format!("{stem}({i})"))
        } else {
            path.with_file_name(format!("{stem}({i}).{ext}"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_file_name(format!("{}-{}.bin", stem, proto::next_packet_no()))
}
