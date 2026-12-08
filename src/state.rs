//! 应用状态：配置、在线用户表、对外提供的文件槽、聊天记录(JSONL) 持久化与事件回调。

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::crypto::KeyPair;
use rsa::{BigUint, RsaPublicKey};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub download_dir: String,
    #[serde(default = "default_encoding")]
    pub encoding: String,
    /// 界面主题：system（跟随系统）/ light / dark
    #[serde(default = "default_theme")]
    pub theme: String,
    /// 界面语言：'zh-CN' / 'en'；空串表示未设置，由前端按系统语言探测
    #[serde(default)]
    pub lang: String,
    /// 端到端加密总开关：默认开启；关闭时消息按官方明文协议发送
    #[serde(default = "default_encrypt")]
    pub encrypt: bool,
    /// 不在模式：开启后 Entry 系报文带 ABSENCEOPT，收到消息自动回不在通知文
    #[serde(default)]
    pub absence_enabled: bool,
    /// 不在通知文（自动应答与 GETABSENCEINFO 的返回内容）
    #[serde(default = "default_absence_text")]
    pub absence_text: String,
    /// 密码功能总开关（官方 PasswordUse）：开启后发送可选「密码」档，
    /// 收到的密码消息必须先输入本机设置的密码才能查看
    #[serde(default)]
    pub password_use: bool,
    /// 本机密码（官方 PasswordStr 语义：双方约定同一口令）
    #[serde(default)]
    pub password: String,
    /// NAT 中继代理地址（AGENT 协议；空 = 不用代理）。格式 "ip:port" 或裸 IP（默认端口）
    #[serde(default)]
    pub agent_addr: String,
    /// 成员主（DIR_MASTER）地址；空 = 不启用目录服务。格式同 agent_addr
    #[serde(default)]
    pub master_addr: String,
    /// 是否允许对方向我们索取主机列表（官方 AllowSendList）
    #[serde(default = "default_true")]
    pub allow_send_list: bool,
    /// 是否声明 IPDict 能力位（v5 并存格式；默认开，协议层无害）
    #[serde(default = "default_true")]
    pub ipdict_enabled: bool,
    /// 成员主目录服务模式：off（关闭）/ user（作为成员，POLL master_addr）/
    /// master（作为成员主，汇总并分发全网列表）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dir_mode: String,
    /// IPv6 组播成员发现（ff15::979/ff02::1）：默认开启；关闭后纯 IPv4，
    /// 供与官方 Windows 客户端混合组网时排查「v4/v6 双条目」互通问题
    #[serde(default = "default_true")]
    pub v6_mcast: bool,
    /// 截图全局热键（规范形，如 "Alt+A"）；Wayland 下作为 portal 的首选触发器
    #[serde(default = "default_shot_hotkey")]
    pub shot_hotkey: String,
    /// 关闭窗口快捷键（**应用内**快捷键，规范形如 "Ctrl+W"）：窗口在前台时按下
    /// 等价于点自绘标题栏的 X（隐藏到托盘，不退出）；空串=禁用。不注册为全局热键。
    #[serde(default = "default_close_hotkey")]
    pub close_hotkey: String,
    /// 打开窗口全局热键（规范形如 "Ctrl+Alt+Z"）：系统任意位置按下即显示并置前
    /// 主窗口；空串=禁用。与截图热键一样，改后需重启应用才生效。
    #[serde(default = "default_open_hotkey")]
    pub open_hotkey: String,
    /// 截图确认后是否自动复制到剪贴板（微信习惯：默认开）
    #[serde(default = "default_true")]
    pub shot_copy_clipboard: bool,
    /// 自动打开封书：收到的**无密码**封书（SECRETOPT）直接按已开封上屏，
    /// 不必再点「开封」。默认开；关闭后恢复「信封占位 + 手动开封」。
    /// 只影响新到的消息，密码锁（PASSWORDOPT）永远要输密码，不受此项影响。
    #[serde(default = "default_true")]
    pub auto_open_secret: bool,
    /// 开机启动：在系统里登记「登录时自动运行本程序」。
    /// 默认关（不自作主张往系统里写自启条目）；真正的登记/取消由
    /// `set_autostart` 命令完成，本字段只保存用户的选择。
    #[serde(default)]
    pub autostart: bool,
    /// 主窗口上次的位置与尺寸 [x, y, w, h]（逻辑像素）；空 = 首次运行用默认尺寸。
    /// 隐藏到托盘再打开、或重启程序，都按它恢复 —— 有些平台 hide/show 之后窗口
    /// 会按默认尺寸重新映射，只靠进程内记忆修不好跨重启的情况。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub win_bounds: Vec<f32>,
    /// 上次关闭窗口时是否最大化
    #[serde(default)]
    pub win_maximized: bool,
}

fn default_absence_text() -> String {
    "我现在不在，有事留言。".into()
}

fn default_shot_hotkey() -> String {
    "Alt+A".into()
}

fn default_close_hotkey() -> String {
    "Ctrl+W".into()
}

fn default_open_hotkey() -> String {
    "Ctrl+Alt+Z".into()
}

fn default_true() -> bool {
    true
}

fn default_theme() -> String {
    "system".into()
}

fn default_encoding() -> String {
    // 默认 UTF-8，出站报文自动携带官方 IPMSG_UTF8OPT 编码协商标志；
    // 与 GBK 方言老客户端互通时可在设置中切换
    "utf8".into()
}

fn default_encrypt() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Config {
            nickname: String::new(),
            group: String::new(),
            download_dir: String::new(),
            encoding: default_encoding(),
            theme: default_theme(),
            lang: String::new(),
            encrypt: default_encrypt(),
            absence_enabled: false,
            absence_text: default_absence_text(),
            password_use: false,
            password: String::new(),
            agent_addr: String::new(),
            master_addr: String::new(),
            allow_send_list: default_true(),
            win_bounds: Vec::new(),
            win_maximized: false,
            ipdict_enabled: default_true(),
            dir_mode: String::new(),
            v6_mcast: default_true(),
            shot_hotkey: default_shot_hotkey(),
            close_hotkey: default_close_hotkey(),
            open_hotkey: default_open_hotkey(),
            shot_copy_clipboard: default_true(),
            auto_open_secret: default_true(),
            autostart: false,
        }
    }
}

// 旧队列没有投递次数，无法判断已投递过多少次；保留记录，暂停自动补投。
fn legacy_pending_attempts() -> u32 {
    crate::net::RETRY_MAX + 1
}

/// 待投递的离线消息（对方上线后自动发送，官方 IPMsg 语义）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PendingOut {
    /// 曾经密封发送的消息必须继续密封，撤钥/关闭加密也不能降级。
    #[serde(default)]
    pub require_encryption: bool,
    /// 跨重启保留投递预算；旧队列保留待用户决定，不重放积压消息。
    #[serde(default = "legacy_pending_attempts")]
    pub attempts: u32,
    #[serde(default)]
    pub last_sent: u64,
    /// 原附件条目：同包号重投必须沿用文件 ID、元数据和贴图属性。
    #[serde(default)]
    pub entries: Vec<crate::protocol::FileEntry>,
    /// 对方会话 key（IP）
    pub key: String,
    /// 原包号：重投用同一包号，对端按 (IP, pkt) 去重
    pub pkt: u32,
    /// 消息正文（不含延迟尾注，投递时现拼）
    pub text: String,
    /// 原始发送时间
    pub ts: u64,
    /// 附件本地路径（离线文件消息也入队；投递时重新校验并登记文件槽）。
    /// 旧版队列 JSON 没有此字段，serde default 保证兼容加载。
    #[serde(default)]
    pub paths: Vec<String>,
    /// 发送时生效的封书标志（SECRETEXOPT）：离线重投时必须原样带上，
    /// 否则「对方不在线时发的封书」上线后会变成普通消息。
    #[serde(default)]
    pub secret: bool,
    /// 发送时生效的密码锁标志（PASSWORDOPT）
    #[serde(default)]
    pub password: bool,
}

/// 历史会话摘要（中栏「离线会话」数据源）
#[derive(Serialize, Clone, Debug)]
pub struct SessionInfo {
    pub key: String,
    /// 会话对端 IP。广播会话（key=255.255.255.255）靠记录内 peer.ip 快照回填，
    /// 否则中栏只能显示主机名、看不出是哪台机器发的。
    #[serde(default)]
    pub ip: String,
    pub nickname: String,
    pub host: String,
    pub group: String,
    /// 置顶常驻（广播信箱）：中栏永远显示在最前，不随时间沉底
    #[serde(default)]
    pub pinned: bool,
    /// 该会话最近一条消息的时间戳
    pub last_ts: u64,
    /// 未读入站消息数（read=false 的 in 记录）。
    ///
    /// 前端启动时用它补回「WebView 监听就绪前被丢弃的 msg-in 事件」：
    /// 对端离线留言在我方上线瞬间重投即属此列——消息已落库，但事件没人
    /// 接，红点/托盘闪烁因此缺失；摘要的未读数就是这个持久化状态的投影。
    pub unread: u32,
    /// 最近一条未读消息的时间戳（决定托盘唤起时跳到哪个会话）
    pub unread_ts: u64,
}

/// 在历史互斥区内原子判定并落库一条入站记录后的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InRecordOutcome {
    Inserted,
    Duplicate,
    ReplacedConflict,
}

/// 局域网内的对端用户
#[derive(Serialize, Clone, Debug)]
pub struct PeerInfo {
    /// 稳定标识：对端 IP。一台主机一个用户（与官方 IPMsg 语义一致）——
    /// NAT 改写或套接字重绑会让同一主机的每次广播来自不同源端口，
    /// 按 ip:port 去重会把同一个人挂成一串重复条目
    pub key: String,
    pub ip: String,
    /// 最近一次报文的源端口，用作投递地址（随报文更新）
    pub port: u16,
    pub nickname: String,
    pub group: String,
    pub host: String,
    pub user: String,
    pub last_seen: u64,
    /// 不在模式（Entry 系报文带 ABSENCEOPT）
    #[serde(default)]
    pub absence: bool,
    /// 对方不在通知文（GETABSENCEINFO 取到后缓存）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absence_text: Option<String>,
    /// 对端最近一次上线类报文是否声明了加密能力（ENCRYPTOPT）。
    /// 预握手重试只看这个标志：宣告了加密却没有公钥，就该补发 GETPUBKEY。
    #[serde(default)]
    pub encrypt_announced: bool,
    /// 对方客户端版本串（Entry ulist 扩展 VS: 行）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vs: Option<String>,
}

/// 我们发出、等待对端来取的文件
pub struct OfferedFile {
    pub path: PathBuf,
    pub size: u64,
    /// 是否为目录（走 GETDIRFILES 流式传输）
    pub is_dir: bool,
    /// 登记时刻，用于过期清理
    pub ts: u64,
}

/// 在线消息的送达重发队列项（官方 §4-12「確認・リトライ」：
/// 带 SENDCHECKOPT 的消息在确认超时后重发同一包号，累计若干次后放弃）。
#[derive(Clone, Debug)]
pub struct RetryOut {
    pub require_encryption: bool,
    pub key: String,
    pub pkt: u32,
    pub text: String,
    pub paths: Vec<String>,
    /// 首次登记的文件条目（ID 必须原样复用，重投公告与首投一致）
    pub entries: Vec<crate::protocol::FileEntry>,
    /// 首投时生效的封书标志（SECRETEXOPT）——重发必须原样带上，
    /// 否则对端会收到同包号的「普通消息」副本，封书被静默降级
    pub secret: bool,
    /// 首投时生效的密码锁标志（PASSWORDOPT，含本机密码开关的判定）
    pub password: bool,
    pub ts: u64,
    pub attempts: u32,
}

/// 成员主（DIR_MASTER）一侧的成员登记：POLL 成员与其代理角色
#[derive(Clone, Debug)]
pub struct DirMember {
    pub key: String,
    /// 成员最近一次 POLL 的源端口（DIR_PACKET 分发目标）
    pub port: u16,
    pub last_poll: u64,
    /// 该成员报告的本段网络（ADDR/MASK，如 "192.168.1.0/24"）
    pub seg: String,
    /// 是否已被任命为代理广播（DIR_BROADCAST 已发出）
    pub is_agent: bool,
}

/// 文件槽保留时长：对端可能延迟很久才来取，但也不能无限累积
pub const OFFER_TTL_SECS: u64 = 24 * 3600;

/// 「广播」会话的固定 key（历史遗留写法，沿用可免迁移）。
///
/// 它是一个**常驻信箱**而不是某个对端：收到的广播与本地发出的广播都落在这里，
/// 中栏因此始终有一个可点进去发广播的条目。历史文件 `logs/255.255.255.255.jsonl`
/// 继续有效；因为该 key 不是合法对端 IP，广播伪条目也不会和真实联系人撞身份。
pub const BROADCAST_SESSION_KEY: &str = "255.255.255.255";

type EventFn = Box<dyn Fn(&str, serde_json::Value) + Send + Sync>;

/// 对端密钥的内存缓存条目：最新公钥（加密/验签首选）+ 上一把（验签备选）。
/// 备选解决多客户端交替/多实例场景：同一 IP 轮流用不同密钥对发言时，
/// 缓存被覆盖导致验签随缓存浮动（2026-08-26 实测场景），保留上一把可

enum PeerKeyPersistenceFailure {
    PreCommit(std::io::Error),
    PostCommit(std::io::Error),
}

impl PeerKeyPersistenceFailure {
    fn into_io_error(self) -> std::io::Error {
        match self {
            Self::PreCommit(error) => std::io::Error::new(
                error.kind(),
                format!("peer-key persistence failed before replace: {error}"),
            ),
            Self::PostCommit(error) => std::io::Error::new(
                error.kind(),
                format!("peer-key persistence durability indeterminate after replace: {error}"),
            ),
        }
    }
}

/// A verified embedded peer key's trust result at the instant it is committed.
/// Cryptographic verification happens before this decision; this type only
/// describes the atomic comparison against the live peer-key cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerifiedPeerKeyDecision {
    TofuStored,
    Current,
    Previous,
    Mismatch,
}

/// peer_keys.json 单条记录：{ip: {capa, n_b64, e_b64}}
#[derive(Serialize, Deserialize)]
struct PeerKeyEntry {
    capa: u32,
    n_b64: String,
    e_b64: String,
}

/// peer_keys.json 容器（rev=2：ANSPUBKEY 线格式改用官方 revendian 后，
/// rev<2 的旧缓存里公钥字节序是错的，必须整体作废重新握手）
#[derive(Serialize, Deserialize)]
struct PeerKeyFile {
    rev: u32,
    keys: HashMap<String, PeerKeyEntry>,
}

const PEER_KEY_FILE_REV: u32 = 2;
static PEER_KEY_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(not(windows))]
fn replace_peer_key_file(temp: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(temp, target)
}

// Windows 的 std::fs::rename 不能覆盖已有目标。MoveFileExW 用官方
// MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH 同时处理首次写入与覆盖。
#[cfg(windows)]
fn replace_peer_key_file(temp: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(
            existing_file_name: *const u16,
            new_file_name: *const u16,
            flags: u32,
        ) -> i32;
    }

    let mut temp_wide: Vec<u16> = temp.as_os_str().encode_wide().collect();
    temp_wide.push(0);
    let mut target_wide: Vec<u16> = target.as_os_str().encode_wide().collect();
    target_wide.push(0);
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
    let moved = unsafe {
        MoveFileExW(
            temp_wide.as_ptr(),
            target_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn sync_peer_key_parent(parent: &std::path::Path) -> std::io::Result<()> {
    std::fs::File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_peer_key_parent(_parent: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// 读取 hidden_contacts.json（已删除会话 key 列表）；文件缺失/损坏时视为空。

fn b64_encode(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

pub struct AppState {
    pub config: Mutex<Config>,
    /// 对端在线状态（字段、不在文案都在 peers 里）
    pub(crate) peers: peers::PeerStore,
    /// 文件传输的会话级状态（附件槽 + 取文件方言，都在 transfer 里）
    pub(crate) transfer: transfer::TransferStore,
    seen_queue: Mutex<VecDeque<(IpAddr, u32)>>,
    seen_set: Mutex<HashSet<(IpAddr, u32)>>,
    /// 聊天记录、会话可见性与历史文件目录（都在 history 里）
    pub(crate) history: history::HistoryStore,
    on_event: Mutex<Option<EventFn>>,
    /// 对端公钥信任与本机密钥（字段、落盘、不变量都在 trust 里）
    pub(crate) trust: trust::TrustStore,
    /// 未确认重发与离线待投递（字段、落盘、搬运不变量都在 outbox 里）
    pub(crate) outbox: outbox::OutboxStore,
    /// 组见 docs/adr/0003：主机列表与成员主目录
    pub(crate) dir: dir::DirStore,
    /// 组见 docs/adr/0003：NAT 中继与代理任命
    pub(crate) relay: relay::RelayStore,
    pub data_dir: PathBuf,
}

const SEEN_CAP: usize = 8192;
/// 对端公钥缓存条数上限：正常局域网远用不满，防敌意洪泛导致无限膨胀
const PEER_KEY_CAP: usize = 4096;
/// GETPUBKEY 探测预算（spec §5「已标记无能力」的最小实现）：同一 IP 连续
/// 探测达到该次数仍无公钥缓存 → 认定对端不支持加密，标记明文、停止探测。
pub const PLAIN_PROBE_BUDGET: u32 = 3;

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/* ---------- 全局日志开关（--log 运行时参数） ---------- */

/// 日志默认关闭；`--log` 参数启动（lib.rs run() 解析）或单实例回调转发时打开。
/// 同时控制 diag.log 诊断文件（AppState::diag）与全部 stderr 传输日志（oim_log! 宏）。
static LOG_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn log_enabled() -> bool {
    LOG_ENABLED.load(Ordering::Relaxed)
}

pub fn set_log_enabled(on: bool) {
    LOG_ENABLED.store(on, Ordering::Relaxed);
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        AppState {
            config: Mutex::new(Config::default()),
            peers: peers::PeerStore::new(),
            transfer: transfer::TransferStore::new(data_dir.clone()),
            outbox: outbox::OutboxStore::new(data_dir.clone()),
            seen_queue: Mutex::new(VecDeque::new()),
            seen_set: Mutex::new(HashSet::new()),
            history: history::HistoryStore::new(data_dir.clone()),
            on_event: Mutex::new(None),
            trust: trust::TrustStore::new(data_dir.clone()),
            dir: dir::DirStore::new(),
            relay: relay::RelayStore::new(),
            data_dir,
        }
    }

    /* ---------- 配置 ---------- */

    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn set_config(&self, cfg: Config) {
        *self.config.lock().unwrap() = cfg;
    }

    pub fn load_config(&self) {
        let path = self.data_dir.join("config.json");
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(cfg) = serde_json::from_slice::<Config>(&bytes) {
                *self.config.lock().unwrap() = cfg;
                return;
            }
        }
        // 首次运行：昵称留空（前端弹出设置向导），下载目录 = 数据目录/接收文件
        let mut cfg = Config::default();
        if cfg.download_dir.is_empty() {
            cfg.download_dir = self
                .data_dir
                .join("接收文件")
                .to_string_lossy()
                .into_owned();
        }
        *self.config.lock().unwrap() = cfg;
        let _ = self.persist_config();
    }

    pub fn persist_config(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        let bytes = serde_json::to_vec_pretty(&*self.config.lock().unwrap())?;
        std::fs::write(self.data_dir.join("config.json"), bytes)
    }

    /// 线路诊断日志（数据目录/diag.log，超过 512KB 自动截断）。
    /// 记录入站报文摘要与文件传输失败原因，用于远程定位互通问题。
    /// 日志默认关闭：`--log` 参数启动才写（见 LOG_ENABLED）。
    pub fn diag(&self, line: &str) {
        diag_to(&self.data_dir, line);
    }

    /// 按 scope 追加一行诊断日志（`data_dir/logs/<scope>.log`）。
    ///
    /// 与 `diag` 的分工：`diag` 是**线路**诊断，只在 `--log` 下才写；
    /// 这里写的是「用户报的那类偶发问题在线上到底怎么走的」，默认**始终开启**，
    /// 不受 `--log` 影响 —— 偶发问题的现场不会恰好开着调试日志，等用户复现了
    /// 再让他加参数重跑，问题就又不出现了。同一 scope 固定写同一个文件，
    /// 便于用户把 `logs/notify.log` 整份发回来。
    #[cfg(test)]
    fn diag_scope(&self, scope: &str, detail: &str) {
        scope_log_to(&self.data_dir, scope, detail);
    }
}

/* ---------- 分 scope 的诊断日志（默认开启，供线上取证） ---------- */

/// 单个 scope 日志的上限：超过就轮转一次（当前 → .log.1），最多两份。
/// 定这个量级是因为它只为「最近发生了什么」留证据：256KB 够装约几千行通知决策，
/// 再大就变成给用户塞垃圾。
#[cfg(test)]
const SCOPE_LOG_MAX_BYTES: u64 = 256 * 1024;

/// 一行 detail 的上限：诊断行要能被 `grep`/`tail` 一眼看完，也防止把
/// 一整个 JSON 或很长的错误串灌进文件。超了截断（并标注截断）。
#[cfg(test)]
const SCOPE_LOG_MAX_DETAIL_CHARS: usize = 512;

/// 把 scope 名收敛成安全的文件名段：只留小写字母/数字/下划线/减号。
/// 调用方传的是代码里的常量（notify 等），这里做的是「不信任输入」的下限保护 ——
/// 万一哪天后端把外部字符串当 scope 传进来，也不能写穿数据目录。
#[cfg(test)]
fn sanitize_scope(scope: &str) -> String {
    let s: String = scope
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    if s.is_empty() {
        "app".into()
    } else {
        s
    }
}

/// 写一行分 scope 日志。**失败一律吞掉**：诊断日志是取证手段，不能反过来让
/// 主流程失败（磁盘满、目录只读、文件被安全软件锁住都属于「没法写」）。
#[cfg(test)]
fn scope_log_to(data_dir: &std::path::Path, scope: &str, detail: &str) {
    use std::io::Write;
    // 全局串行：多个线程同时 append 同一个文件时，靠这一把锁保证
    // 「一轮转 + 一写入」不交错（单次 append 本身在 Linux 上也是原子的，
    // 但轮转的 rename 与随后的写入必须成对）。
    static SCOPE_LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = match SCOPE_LOG_LOCK.lock() {
        Ok(g) => g,
        Err(_) => return, // 锁中毒：宁可丢一条日志，也不 panic
    };

    let dir = data_dir.join("logs");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!("{}.log", sanitize_scope(scope)));
    let rotated = dir.join(format!("{}.log.1", sanitize_scope(scope)));

    let detail = {
        let mut d: String = detail.chars().take(SCOPE_LOG_MAX_DETAIL_CHARS).collect();
        // 换行会把「一行一条」的结构破坏掉（detail 里有错误串时很可能带换行）
        d = d.replace(['\n', '\r'], " ");
        if d.chars().count() >= SCOPE_LOG_MAX_DETAIL_CHARS {
            d.push('…');
        }
        d
    };
    let line = format!("{} {}\n", now_secs(), detail.trim_end());

    // 超过上限先轮转：当前文件改名成 .log.1（覆盖旧的那份），再写新的一行。
    // 「256KB × 2 份」= 当前 + 上一次，总量有界。
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() >= SCOPE_LOG_MAX_BYTES {
            let _ = std::fs::rename(&path, &rotated);
        }
    }

    // 一次 write_all + O_APPEND：整行要么全在、要么不在，不会出现半行
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 写一行线路诊断（`data_dir/diag.log`）。自由函数：`AppState` 与 trust 组都要写，
/// 而 trust 组不该为了这一件事拿到整个 `AppState`。
fn diag_to(data_dir: &std::path::Path, line: &str) {
    if !log_enabled() {
        return;
    }
    use std::io::Write;
    static DIAG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = DIAG_LOCK.lock().unwrap();
    let path = data_dir.join("diag.log");
    let mut f = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(_) => return,
    };
    if let Ok(meta) = f.metadata() {
        if meta.len() > 512 * 1024 {
            // 截断重开
            drop(f);
            if std::fs::write(&path, b"").is_err() {
                return;
            }
            f = match std::fs::OpenOptions::new().append(true).open(&path) {
                Ok(f) => f,
                Err(_) => return,
            };
        }
    }
    let _ = writeln!(f, "{} {}", now_secs(), line.trim_end());
}

impl AppState {
    /* ---------- 事件桥接 ---------- */

    pub fn set_event(&self, f: EventFn) {
        *self.on_event.lock().unwrap() = Some(f);
    }

    pub fn emit(&self, event: &str, value: serde_json::Value) {
        if let Ok(guard) = self.on_event.lock() {
            if let Some(f) = guard.as_ref() {
                f(event, value);
            }
        }
    }

    /* ---------- 用户表 ---------- */

    /// 插入或刷新用户；返回是否为新增。所有文本字段先清洗控制字符。
    ///
    /// 身份以 IP 为准：key 一律归一化为 `info.ip`，同 IP 的重复广播
    /// （哪怕源端口不同）原地合并；端口仅作为投递地址随最新报文刷新。

    /// 记一次送达确认，返回这是第几次（从 0 开始）。
    /// 对端如果没认我们的确认会重发同一包号，据此可以换一种写法再确认。

    /// 取文件请求方言：把该对端上次成功的那种排到最前面

    /// 记住该对端可用的请求方言

    /// 清理超过 TTL 未被领取的文件槽（每次登记新文件时顺带执行）

    /// 清理超时未刷新的用户（默认 30 分钟），返回被移除的 key 列表

    /* ---------- 去重（UDP 可能重复投递） ---------- */

    /// 返回 true 表示首次出现；false 表示重复包应丢弃
    pub fn mark_seen(&self, ip: IpAddr, pkt_no: u32) -> bool {
        let item = (ip, pkt_no);
        let mut set = self.seen_set.lock().unwrap();
        if !set.insert(item) {
            return false;
        }
        let mut queue = self.seen_queue.lock().unwrap();
        queue.push_back(item);
        while queue.len() > SEEN_CAP {
            if let Some(old) = queue.pop_front() {
                set.remove(&old);
            }
        }
        true
    }

    /* ---------- 端到端加密：本机密钥与对端公钥缓存 ---------- */

    /* ---------- 离线消息待投递队列 ---------- */

    /* ---------- 主机列表窗口（BR_ISGETLIST/OKGETLIST/GETLIST/ANSLIST） ---------- */

    /* ---------- 成员主（DIR_MASTER）全网主机列表 ---------- */

    /// 合并一批评点到的全网主机（按 IPAD 去重替换）；返回变更数

    /* ---------- 成员侧 agent 有效期（DIR_POLLAGENT 的 AGS） ---------- */

    /* ---------- AGENT 中继登记 ---------- */

    /// 客户端侧：记下「与 key 会话的应答要走 agent 中转」

    /// 代理侧：登记发来 AGENT_PACKET 的真实对端地址（转发目标）

    /* ---------- 不在模式 / 密码 ---------- */

    /// 设置不在模式并返回旧值（调用方负责广播 BR_ABSENCE）
    pub fn set_absence(&self, on: bool, text: &str) -> bool {
        let mut cfg = self.config.lock().unwrap();
        let old = cfg.absence_enabled;
        cfg.absence_enabled = on;
        if !text.trim().is_empty() {
            cfg.absence_text = text.trim().to_string();
        }
        drop(cfg);
        let _ = self.persist_config();
        old
    }
}

/* ---------------- 单元测试 ---------------- */

/// 对端公钥信任与本机密钥（架构评审候选 4 的第一组，见 docs/adr/0003）。
///
/// 这组状态**不可分**：字段、落盘文件与不变量一起搬进来。此前它们散在 `AppState` 上——
/// `remember_peer_key` ↔ `peer_key_durability_indeterminate` ↔ 测试钩子的**落盘顺序**
/// 是这一组唯一的硬不变量，而每个调用方都得自己记住它；`peer_keys.json` 的读写、
/// `ipmsg_key.json` 的懒生成与损坏重写也各自散着。
///
/// interface 只有 `pub(crate)` 方法与一个 `data_dir`：组外不需要知道它内部有几把锁、
/// 落盘顺序如何。唯一的外部依赖是 `diag_to`（写 diag.log 的自由函数）。
pub(crate) mod trust {
    use super::*;

    /// 让两个密钥的签名都验证通过。备选不持久化（重启后由自愈重握手重新学习）。
    #[derive(Clone)]
    struct PeerCryptoEntry {
        capa: u32,
        pub_key: RsaPublicKey,
        prev_key: Option<RsaPublicKey>,
    }

    #[cfg(test)]
    /// 落盘失败注入钩子（`#[cfg(test)]`）：字段对测试可见 —— 它们本来就只有测试在用
    #[cfg(test)]
    #[derive(Default)]
    pub(crate) struct PeerKeyPersistenceTestHooks {
        pub(crate) write_count: Option<Arc<std::sync::atomic::AtomicUsize>>,
        pub(crate) before_replace: Option<Arc<dyn Fn() + Send + Sync>>,
        pub(crate) fail_replace: bool,
        pub(crate) fail_parent_sync: bool,
    }

    /// 本机密钥对 + 对端公钥信任（含明文探测与重握手限频的临时状态）
    pub(crate) struct TrustStore {
        /// 落盘根（`ipmsg_key.json` / `peer_keys.json` / `diag.log` 都在它下面）
        data_dir: PathBuf,
        /// 对端 IP → 密钥缓存（最新公钥 + 上一把备选）；持久化到 peer_keys.json（仅最新）
        peer_crypto: Mutex<HashMap<String, PeerCryptoEntry>>,
        /// canonical 已 replace，但 parent directory sync 失败；内存已发布同一
        /// proposed snapshot，后续 trust mutation 必须先修复持久性。
        peer_key_durability_indeterminate: AtomicBool,
        #[cfg(test)]
        pub(crate) peer_key_persistence_test_hooks: Mutex<PeerKeyPersistenceTestHooks>,
        /// 已确认走明文协议的对端 IP（仅内存态：重启后重新协商）
        peer_plain: Mutex<HashSet<String>>,
        /// 对端 IP → 已发出的 GETPUBKEY 探测次数（仅内存态：重启即重置）
        probe_counts: Mutex<HashMap<String, u32>>,
        /// 自愈重握手限频：IP → 最近一次触发时刻（秒）（任一端换钥后自动恢复用）
        rehandshake_at: Mutex<HashMap<String, u64>>,
        /// 预握手**重试**次数：IP → 已补发次数。与 `probe_counts` 分开是刻意的 ——
        /// 那个预算判的是「对端能力」（攒够就把对端标成明文），不该由链路丢包决定；
        /// 这里只数重试，用完就安静停下，等下一次宣告或发消息自然重来。
        handshake_retries: Mutex<HashMap<String, u32>>,
        /// 对端 IP → 上一次「学到/确认这把公钥」的时刻（秒）。钥匙新鲜度判据（ADR-0006）：
        /// 太久没确认、或进程刚起来不知道（缓存是从磁盘读的）→ 值得重新确认一次。
        key_seen_at: Mutex<HashMap<String, u64>>,
        /// 补发 GETPUBKEY 的限频：IP → 上次补发时刻（秒）。快节奏与慢节奏**共用这一张表**
        /// （慢节奏才用它判间隔；快节奏由本轮次数上限兜住）。
        /// 与 `probe_counts` 仍然分开：那条判「对端能力」，攒够会把对端标成明文。
        key_ping_at: Mutex<HashMap<String, u64>>,
        /// 本机密钥对：懒加载生成 + ipmsg_key.json 持久化（进程内只生成一次）
        own_key: OnceLock<Arc<KeyPair>>,
    }

    impl TrustStore {
        pub(crate) fn new(data_dir: PathBuf) -> Self {
            Self {
                data_dir,
                peer_crypto: Mutex::new(HashMap::new()),
                peer_key_durability_indeterminate: AtomicBool::new(false),
                #[cfg(test)]
                peer_key_persistence_test_hooks: Mutex::new(PeerKeyPersistenceTestHooks::default()),
                peer_plain: Mutex::new(HashSet::new()),
                probe_counts: Mutex::new(HashMap::new()),
                rehandshake_at: Mutex::new(HashMap::new()),
                handshake_retries: Mutex::new(HashMap::new()),
                key_seen_at: Mutex::new(HashMap::new()),
                key_ping_at: Mutex::new(HashMap::new()),
                own_key: OnceLock::new(),
            }
        }

        pub(crate) fn own_key_path(&self) -> PathBuf {
            self.data_dir.join("ipmsg_key.json")
        }

        pub(crate) fn peer_keys_path(&self) -> PathBuf {
            self.data_dir.join("peer_keys.json")
        }

        /// 本机 RSA 密钥对（懒加载）：进程内只生成/读取一次。
        /// 首次调用时读 `ipmsg_key.json`，有且合法 → 加载；无 → 生成并落盘；
        /// 文件损坏 → 记 diag 后重新生成并覆盖写回，绝不因坏文件而 panic。
        pub fn own_keypair(&self) -> Arc<KeyPair> {
            self.own_key
                .get_or_init(|| {
                    let path = self.own_key_path();
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        match KeyPair::from_json(&content) {
                            Ok(kp) => return Arc::new(kp),
                            Err(e) => diag_to(
                                &self.data_dir,
                                &format!("own-key 密钥文件损坏，重新生成：{e}"),
                            ),
                        }
                    }
                    let kp = Arc::new(KeyPair::generate().expect("RSA-2048 密钥生成失败"));
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if let Err(e) = std::fs::write(&path, kp.to_json()) {
                        diag_to(&self.data_dir, &format!("own-key 密钥落盘失败：{e}"));
                    }
                    // 私钥文件是未加密 PKCS#8：落盘后立即收紧为属主可读写，
                    // 覆盖 umask 默认（0644 会把私钥暴露给同机其它用户）。
                    // 初次生成与损坏重写共用这一处写入，两条路径都生效。
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ =
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                    }
                    kp
                })
                .clone()
        }

        /// 本机公钥指纹（设置页核对用；get_config 透出）
        pub fn fingerprint(&self) -> String {
            self.own_keypair().fingerprint()
        }

        /// 对端最近一次公告的公钥（未缓存返回 None；发送加密用最新一把）
        pub fn peer_pubkey(&self, ip: &str) -> Option<RsaPublicKey> {
            self.peer_crypto
                .lock()
                .unwrap()
                .get(ip)
                .map(|e| e.pub_key.clone())
        }

        /// 对端最近一次公告的能力位（未缓存返回 0）
        pub fn peer_capa(&self, ip: &str) -> u32 {
            self.peer_crypto
                .lock()
                .unwrap()
                .get(ip)
                .map(|e| e.capa)
                .unwrap_or(0)
        }

        /// 验签候选公钥（最新在前、上一把备选在后）：多客户端交替/多实例场景下
        /// 任一一把命中即验签通过
        pub fn peer_pubkeys(&self, ip: &str) -> Vec<RsaPublicKey> {
            let m = self.peer_crypto.lock().unwrap();
            match m.get(ip) {
                Some(e) => {
                    let mut v = vec![e.pub_key.clone()];
                    if let Some(p) = &e.prev_key {
                        if p != &e.pub_key {
                            v.push(p.clone());
                        }
                    }
                    v
                }
                None => Vec::new(),
            }
        }

        /// Compare a cryptographically verified embedded key against the live
        /// cache and apply the allowed cache update as one atomic operation.
        /// RSA verification must be completed by the caller before entering here.
        /// A pre-replace I/O failure leaves memory unchanged. If replace succeeded
        /// but directory sync failed, proposed is published to match canonical and
        /// the store is marked durability-indeterminate until a later repair.
        pub fn commit_verified_peer_key(
            &self,
            ip: &str,
            capa: u32,
            embedded: &RsaPublicKey,
        ) -> std::io::Result<VerifiedPeerKeyDecision> {
            let mut peers = self.peer_crypto.lock().unwrap();
            self.repair_peer_key_durability_if_needed(&peers)?;
            let decision = match peers.get(ip) {
                None => VerifiedPeerKeyDecision::TofuStored,
                Some(entry) if &entry.pub_key == embedded && entry.capa == capa => {
                    return Ok(VerifiedPeerKeyDecision::Current);
                }
                Some(entry) if &entry.pub_key == embedded => VerifiedPeerKeyDecision::Current,
                Some(entry) if entry.prev_key.as_ref() == Some(embedded) => {
                    return Ok(VerifiedPeerKeyDecision::Previous);
                }
                Some(_) => return Ok(VerifiedPeerKeyDecision::Mismatch),
            };
            // 除 Mismatch 外都算「确认过对端钥匙」（含用缓存钥匙验签成功的 Current/Previous
            // 与首次 TOFU）—— 这正是最强的「新鲜」信号；Mismatch 说明缓存钥匙不对，不算确认。
            self.note_peer_key_seen(ip);
            let mut proposed = peers.clone();
            match decision {
                VerifiedPeerKeyDecision::TofuStored => {
                    proposed.insert(
                        ip.to_string(),
                        PeerCryptoEntry {
                            capa,
                            pub_key: embedded.clone(),
                            prev_key: None,
                        },
                    );
                    if proposed.len() > PEER_KEY_CAP {
                        proposed.clear();
                        proposed.insert(
                            ip.to_string(),
                            PeerCryptoEntry {
                                capa,
                                pub_key: embedded.clone(),
                                prev_key: None,
                            },
                        );
                    }
                }
                VerifiedPeerKeyDecision::Current => {
                    proposed.get_mut(ip).unwrap().capa = capa;
                }
                VerifiedPeerKeyDecision::Previous | VerifiedPeerKeyDecision::Mismatch => {
                    unreachable!()
                }
            }
            self.persist_and_publish_peer_keys(&mut peers, proposed)?;
            Ok(decision)
        }

        /// 缓存对端公钥并持久化到 peer_keys.json（重启不丢）
        pub fn remember_peer_key(
            &self,
            ip: &str,
            capa: u32,
            pubk: &RsaPublicKey,
        ) -> std::io::Result<()> {
            let mut peers = self.peer_crypto.lock().unwrap();
            self.repair_peer_key_durability_if_needed(&peers)?;
            let mut proposed = peers.clone();
            let mut key_change = None;
            match proposed.get_mut(ip) {
                Some(entry) if &entry.pub_key == pubk => {
                    entry.capa = capa;
                }
                Some(entry) => {
                    use rsa::traits::PublicKeyParts;
                    if entry.prev_key.is_none() {
                        let old_fp = entry.pub_key.n().to_bytes_be()[..3].to_vec();
                        let new_fp = pubk.n().to_bytes_be()[..3].to_vec();
                        key_change = Some((old_fp, new_fp));
                        entry.prev_key = Some(entry.pub_key.clone());
                    }
                    entry.capa = capa;
                    entry.pub_key = pubk.clone();
                }
                None => {
                    proposed.insert(
                        ip.to_string(),
                        PeerCryptoEntry {
                            capa,
                            pub_key: pubk.clone(),
                            prev_key: None,
                        },
                    );
                }
            }
            if proposed.len() > PEER_KEY_CAP {
                // 防御性上限：异常洪泛时不无限膨胀。保留当前这条，其余清空，
                // 避免把刚学到的对端也丢掉、或把空表写回磁盘
                let prev_key = proposed.get(ip).and_then(|entry| entry.prev_key.clone());
                proposed.clear();
                proposed.insert(
                    ip.to_string(),
                    PeerCryptoEntry {
                        capa,
                        pub_key: pubk.clone(),
                        prev_key,
                    },
                );
            }
            self.persist_and_publish_peer_keys(&mut peers, proposed)?;
            drop(peers);
            if let Some((old_fp, new_fp)) = key_change {
                diag_to(&self.data_dir, &format!(
                    "peer-key-change {ip} capa={:X} 指纹 {old_fp:02x?} → {new_fp:02x?}（保留旧钥作备选）",
                    capa
                ));
            }
            self.note_peer_key_seen(ip);
            Ok(())
        }

        /// 撤回对端公钥缓存并持久化（能力撤回规则）。
        ///
        /// 先前广告过加密能力的对端重新上线时不再声明 ENCRYPTOPT，说明对方已
        /// 关闭加密 —— 继续持有旧公钥会让我方误发密文、对方永远解不开。
        /// 未缓存的对端是安全空操作；只影响目标 IP，其它缓存原样保留。
        pub fn forget_peer_key(&self, ip: &str) -> std::io::Result<()> {
            let mut peers = self.peer_crypto.lock().unwrap();
            self.repair_peer_key_durability_if_needed(&peers)?;
            if !peers.contains_key(ip) {
                return Ok(());
            }
            let mut proposed = peers.clone();
            proposed.remove(ip);
            self.persist_and_publish_peer_keys(&mut peers, proposed)
        }

        fn repair_peer_key_durability_if_needed(
            &self,
            current: &HashMap<String, PeerCryptoEntry>,
        ) -> std::io::Result<()> {
            if !self
                .peer_key_durability_indeterminate
                .load(Ordering::Acquire)
            {
                return Ok(());
            }
            match self.persist_peer_keys_snapshot(current) {
                Ok(()) => {
                    self.peer_key_durability_indeterminate
                        .store(false, Ordering::Release);
                    Ok(())
                }
                Err(failure) => Err(failure.into_io_error()),
            }
        }

        fn persist_and_publish_peer_keys(
            &self,
            current: &mut HashMap<String, PeerCryptoEntry>,
            proposed: HashMap<String, PeerCryptoEntry>,
        ) -> std::io::Result<()> {
            match self.persist_peer_keys_snapshot(&proposed) {
                Ok(()) => {
                    *current = proposed;
                    self.peer_key_durability_indeterminate
                        .store(false, Ordering::Release);
                    Ok(())
                }
                Err(failure @ PeerKeyPersistenceFailure::PreCommit(_)) => {
                    Err(failure.into_io_error())
                }
                Err(failure @ PeerKeyPersistenceFailure::PostCommit(_)) => {
                    // rename/move 已经把 canonical 换成 proposed；即使 parent fsync
                    // 失败，内存也必须发布同一快照，避免进程内外 trust 分裂。
                    *current = proposed;
                    self.peer_key_durability_indeterminate
                        .store(true, Ordering::Release);
                    Err(failure.into_io_error())
                }
            }
        }

        fn persist_peer_keys_snapshot(
            &self,
            data: &HashMap<String, PeerCryptoEntry>,
        ) -> Result<(), PeerKeyPersistenceFailure> {
            use rsa::traits::PublicKeyParts;
            #[cfg(test)]
            let (write_count, before_replace, fail_replace, fail_parent_sync) = {
                let hooks = self.peer_key_persistence_test_hooks.lock().unwrap();
                (
                    hooks.write_count.clone(),
                    hooks.before_replace.clone(),
                    hooks.fail_replace,
                    hooks.fail_parent_sync,
                )
            };
            #[cfg(test)]
            if let Some(write_count) = write_count {
                write_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let keys: HashMap<String, PeerKeyEntry> = data
                .iter()
                .map(|(ip, e)| {
                    (
                        ip.clone(),
                        PeerKeyEntry {
                            capa: e.capa,
                            n_b64: b64_encode(&e.pub_key.n().to_bytes_be()),
                            e_b64: b64_encode(&e.pub_key.e().to_bytes_be()),
                        },
                    )
                })
                .collect();
            let bytes = serde_json::to_vec(&PeerKeyFile {
                rev: PEER_KEY_FILE_REV,
                keys,
            })
            .map_err(|error| {
                PeerKeyPersistenceFailure::PreCommit(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    error,
                ))
            })?;
            let target = self.peer_keys_path();
            let parent = target.parent().ok_or_else(|| {
                PeerKeyPersistenceFailure::PreCommit(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "peer_keys.json has no parent directory",
                ))
            })?;
            std::fs::create_dir_all(parent).map_err(PeerKeyPersistenceFailure::PreCommit)?;

            let temp = loop {
                let sequence = PEER_KEY_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = parent.join(format!(
                    ".peer_keys.json.{}.{}.tmp",
                    std::process::id(),
                    sequence
                ));
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(mut file) => {
                        use std::io::Write;
                        if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
                            drop(file);
                            let _ = std::fs::remove_file(&candidate);
                            return Err(PeerKeyPersistenceFailure::PreCommit(error));
                        }
                        drop(file);
                        break candidate;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(PeerKeyPersistenceFailure::PreCommit(error)),
                }
            };
            #[cfg(test)]
            if let Some(before_replace) = before_replace {
                before_replace();
            }
            #[cfg(test)]
            if fail_replace {
                let _ = std::fs::remove_file(&temp);
                return Err(PeerKeyPersistenceFailure::PreCommit(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "injected peer-key replacement failure",
                )));
            }
            if let Err(error) = replace_peer_key_file(&temp, &target) {
                let _ = std::fs::remove_file(&temp);
                return Err(PeerKeyPersistenceFailure::PreCommit(error));
            }
            #[cfg(test)]
            if fail_parent_sync {
                return Err(PeerKeyPersistenceFailure::PostCommit(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "injected peer-key parent sync failure",
                )));
            }
            sync_peer_key_parent(parent).map_err(PeerKeyPersistenceFailure::PostCommit)
        }

        #[cfg(test)]
        pub(crate) fn set_peer_key_parent_sync_failure_for_test(&self, fail: bool) {
            self.peer_key_persistence_test_hooks
                .lock()
                .unwrap()
                .fail_parent_sync = fail;
        }

        #[cfg(test)]
        pub(crate) fn peer_key_durability_indeterminate_for_test(&self) -> bool {
            self.peer_key_durability_indeterminate
                .load(Ordering::Acquire)
        }

        /// 启动时从磁盘恢复对端密钥缓存；单条损坏跳过该条，整体损坏视为无缓存。
        /// 版本不符（rev<2，旧公钥字节序错误）时整体作废，等待重新握手。
        pub fn load_peer_keys(&self) {
            let Ok(content) = std::fs::read_to_string(self.peer_keys_path()) else {
                return;
            };
            let Ok(file) = serde_json::from_str::<PeerKeyFile>(&content) else {
                return;
            };
            if file.rev != PEER_KEY_FILE_REV {
                return;
            }
            let map = file.keys;
            let mut out: HashMap<String, (u32, RsaPublicKey)> = HashMap::new();
            for (ip, ent) in map {
                let (Some(n), Some(e)) = (b64_decode(&ent.n_b64), b64_decode(&ent.e_b64)) else {
                    continue;
                };
                if let Ok(pubk) =
                    RsaPublicKey::new(BigUint::from_bytes_be(&n), BigUint::from_bytes_be(&e))
                {
                    out.insert(ip, (ent.capa, pubk));
                }
            }
            let loaded = out
                .into_iter()
                .map(|(ip, (capa, k))| {
                    (
                        ip,
                        PeerCryptoEntry {
                            capa,
                            pub_key: k,
                            prev_key: None,
                        },
                    )
                })
                .collect();
            *self.peer_crypto.lock().unwrap() = loaded;
            self.peer_key_durability_indeterminate
                .store(false, Ordering::Release);
        }

        /// 标记该对端只走明文协议（仅内存态：重启后按报文重新协商）
        pub fn mark_peer_plain(&self, ip: &str) {
            self.peer_plain.lock().unwrap().insert(ip.to_string());
        }

        pub fn peer_marked_plain(&self, ip: &str) -> bool {
            self.peer_plain.lock().unwrap().contains(ip)
        }

        /// 记一次 GETPUBKEY 探测（send_getpubkey 发出时调用），返回含本次的累计次数
        pub fn record_probe(&self, ip: &str) -> u32 {
            let mut m = self.probe_counts.lock().unwrap();
            let c = m.entry(ip.to_string()).or_insert(0);
            *c += 1;
            *c
        }

        /// 该 IP 的历史 GETPUBKEY 探测次数（无记录为 0）
        pub fn probe_count(&self, ip: &str) -> u32 {
            self.probe_counts
                .lock()
                .unwrap()
                .get(ip)
                .copied()
                .unwrap_or(0)
        }

        /// send_message 无缓存分支的探测决策（spec §5）：
        /// - 预算未用尽 → false，调用方继续发 GETPUBKEY；
        /// - 恰在阈值穿越点 → true 并把对端标记为明文（只发生一次），
        ///   此后消息经 peer_marked_plain 静默走明文、不再探测。
        ///
        /// 与规格的偏差：预算是纯内存计数，重启即满血重来；规格原文是
        /// 「对方重新上线广播后重置」。这里放宽为进程生命周期粒度 —— 不持久化
        /// 误标结果，对端真上线后一条 ENCRYPTOPT 报文即可重新握手。
        /// 自愈重握手限频闸门：同 IP 每 REHANDSHAKE_INTERVAL 秒至多一次，
        /// 避免对端换钥/缓存错乱时触发握手风暴
        pub fn try_rehandshake_gate(&self, ip: &str) -> bool {
            const REHANDSHAKE_INTERVAL: u64 = 10;
            let now = now_secs();
            let mut m = self.rehandshake_at.lock().unwrap();
            match m.get(ip) {
                Some(t) if now.saturating_sub(*t) < REHANDSHAKE_INTERVAL => false,
                _ => {
                    m.insert(ip.to_string(), now);
                    true
                }
            }
        }

        /// 记一次预握手重发，返回含本次的累计次数
        /// 读本轮已补发次数（不改状态）：扫描据此决定「快节奏还是慢节奏」。
        pub fn handshake_retry_count(&self, ip: &str) -> u32 {
            self.handshake_retries
                .lock()
                .unwrap()
                .get(ip)
                .copied()
                .unwrap_or(0)
        }

        pub fn note_handshake_retry(&self, ip: &str) -> u32 {
            let mut m = self.handshake_retries.lock().unwrap();
            let c = m.entry(ip.to_string()).or_insert(0);
            *c += 1;
            *c
        }

        /// 对端重新宣告加密（新一轮上线）时把重试计数清零：重试上限是「本轮」的，
        /// 不是「这台对端」的。
        pub fn reset_handshake_retries(&self, ip: &str) {
            self.handshake_retries.lock().unwrap().remove(ip);
        }

        /// 记下「这把缓存公钥是什么时候学到/确认的」（ANSPUBKEY 采纳、上线宣告采纳、
        /// 以及用缓存钥匙验签成功时都算确认）。钥匙新鲜度的判据就是它。
        pub fn note_peer_key_seen(&self, ip: &str) {
            self.key_seen_at
                .lock()
                .unwrap()
                .insert(ip.to_string(), now_secs());
        }

        /// 距上次学到/确认这把公钥过了多少秒；从未记录返回 None。
        ///
        /// None 的含义是「**应当确认**」而不是「刚拿到」：进程重启后缓存是从磁盘读的，
        /// 我们并不知道对端有没有在停机期间换过钥匙 —— 那正是「原版重启过、我们拿着旧
        /// 钥匙每条都发不出去」最容易踩的时刻（ADR-0005 / ADR-0006）。
        pub fn peer_key_age_secs(&self, ip: &str) -> Option<u64> {
            self.key_seen_at
                .lock()
                .unwrap()
                .get(ip)
                .map(|t| now_secs().saturating_sub(*t))
        }

        /// 慢节奏补发的限频：距上次补发不足 `gap_secs` 就返回假（不刷对端）。
        /// 快节奏路径不调它 —— 那条由「本轮次数上限」兜住，与墙钟无关（测试要能连发）。
        pub fn allow_key_ping_at(&self, ip: &str, gap_secs: u64) -> bool {
            let now = now_secs();
            let mut m = self.key_ping_at.lock().unwrap();
            match m.get(ip) {
                Some(t) if now.saturating_sub(*t) < gap_secs => false,
                _ => {
                    m.insert(ip.to_string(), now);
                    true
                }
            }
        }

        /// 测试钩子：抹掉新鲜度记录，模拟「缓存来自磁盘、进程内从未确认过」。
        #[cfg(test)]
        pub fn forget_key_seen_for_test(&self, ip: &str) {
            self.key_seen_at.lock().unwrap().remove(ip);
        }

        pub fn retire_probe_budget(&self, ip: &str) -> bool {
            if self.probe_count(ip) < PLAIN_PROBE_BUDGET {
                return false;
            }
            if !self.peer_marked_plain(ip) {
                self.mark_peer_plain(ip);
            }
            true
        }
    }
}

/// 未确认重发与离线待投递两条队列（架构评审候选 4 的第二组，见 docs/adr/0003）。
///
/// 两条队列之间只有一个不变量：`demote_retry_to_pending` —— 对端退场时，未确认的**在线
/// 重发**项整体转入**待投递**队列（同包号，对方回来补投）。此外 `pending_out.json` 的
/// 读写与送达确认计数（`ack_count`，同一包号重复确认时换写法再回）也在这组里。
///
/// 组外只要「进队 / 取队 / 确认」这几个动作，不需要知道两条队列各自怎么落盘、
/// 什么时机互相搬运。
pub(crate) mod outbox {
    use super::*;

    /// 未确认重发 + 离线待投递（含送达确认计数）
    pub(crate) struct OutboxStore {
        /// 落盘根（`pending_out.json` 在它下面；两条重发队列只存内存）
        data_dir: PathBuf,
        /// (对端IP, 包编号) → 已回送达确认的次数
        ack_count: Mutex<HashMap<(IpAddr, u32), u32>>,
        /// 待投递的离线消息：会话 key → 队列（FIFO）
        pending_out: Mutex<HashMap<String, Vec<PendingOut>>>,
        /// 在线消息送达重发队列：(会话 key, 包号) → 重发项（RECVMSG 确认后移除）
        retry_out: Mutex<HashMap<(String, u32), RetryOut>>,
    }

    impl OutboxStore {
        pub(crate) fn new(data_dir: PathBuf) -> Self {
            Self {
                data_dir,
                ack_count: Mutex::new(HashMap::new()),
                pending_out: Mutex::new(HashMap::new()),
                retry_out: Mutex::new(HashMap::new()),
            }
        }

        pub fn bump_ack(&self, ip: IpAddr, pkt: u32) -> u32 {
            let mut m = self.ack_count.lock().unwrap();
            if m.len() > 4096 {
                m.clear();
            }
            let e = m.entry((ip, pkt)).or_insert(0);
            let n = *e;
            *e += 1;
            n
        }

        pub(crate) fn pending_path(&self) -> PathBuf {
            self.data_dir.join("pending_out.json")
        }

        fn persist_pending(&self) -> bool {
            let data = self.pending_out.lock().unwrap();
            let Ok(bytes) = serde_json::to_vec(&*data) else {
                return false;
            };
            // 持锁直到写完，避免并发持久化把较旧的投递预算写回。
            if let Some(dir) = self.pending_path().parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            std::fs::write(self.pending_path(), bytes).is_ok()
        }

        /// 启动时从磁盘恢复待投递队列（重启不丢，官方 IPMsg 语义）
        pub fn load_pending(&self) {
            let Ok(content) = std::fs::read_to_string(self.pending_path()) else {
                return;
            };
            if let Ok(map) = serde_json::from_str::<HashMap<String, Vec<PendingOut>>>(&content) {
                *self.pending_out.lock().unwrap() = map;
            }
        }

        /// 入队一条离线消息；同 key 同包号已存在时不重复入队，返回是否新增
        pub fn enqueue_pending(&self, item: PendingOut) -> bool {
            let mut map = self.pending_out.lock().unwrap();
            let q = map.entry(item.key.clone()).or_default();
            if q.iter().any(|p| p.pkt == item.pkt) {
                return false;
            }
            q.push(item);
            drop(map);
            self.persist_pending();
            true
        }

        /// 某会话的待投递列表（副本，FIFO 顺序；投递复查用，不取出）
        pub fn pending_for(&self, key: &str) -> Vec<PendingOut> {
            self.pending_out
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .unwrap_or_default()
        }

        /// 取出某会话全部待投递并清空（当前仅测试用；线上投递走 ack 出队）
        #[cfg(test)] // 只有测试用（生产走 documented 的那条路径）
        pub fn take_pending(&self, key: &str) -> Vec<PendingOut> {
            let mut map = self.pending_out.lock().unwrap();
            let taken = map.remove(key).unwrap_or_default();
            drop(map);
            if !taken.is_empty() {
                self.persist_pending();
            }
            taken
        }

        /// 对端回 RECVMSG（送达确认）：把该会话对应包号的待投递出队，返回是否有变更
        pub fn ack_pending(&self, key: &str, pkt: u32) -> bool {
            let mut map = self.pending_out.lock().unwrap();
            let Some(q) = map.get_mut(key) else {
                return false;
            };
            let before = q.len();
            q.retain(|p| p.pkt != pkt);
            let changed = q.len() != before;
            drop(map);
            if changed {
                self.persist_pending();
            }
            changed
        }

        /* ---------- 在线消息送达重发（官方 §4-12 確認・リトライ） ---------- */

        /// 登记一条在线发送、等待 RECVMSG 确认的消息（文本和附件均保留原包号，
        /// 附件公告与文件槽沿用原文件 ID）。
        pub fn enqueue_retry(&self, item: RetryOut) {
            let mut map = self.retry_out.lock().unwrap();
            map.insert((item.key.clone(), item.pkt), item);
        }

        /// 某会话的所有待确认消息（副本）
        pub fn retry_for(&self, key: &str) -> Vec<RetryOut> {
            self.retry_out
                .lock()
                .unwrap()
                .iter()
                .filter(|((k, _), _)| k == key)
                .map(|(_, v)| v.clone())
                .collect()
        }

        /// RECVMSG 确认：出队重发项，返回是否有变更
        pub fn ack_retry(&self, key: &str, pkt: u32) -> bool {
            let mut map = self.retry_out.lock().unwrap();
            map.remove(&(key.to_string(), pkt)).is_some()
        }

        /// 发包前原子占用一次重发预算；超限出队，不把失败当作送达。
        pub fn claim_retry(&self, key: &str, pkt: u32, now: u64, encrypted: bool) -> bool {
            let mut map = self.retry_out.lock().unwrap();
            let id = (key.to_string(), pkt);
            let Some(item) = map.get_mut(&id) else {
                return false;
            };
            if item.ts.saturating_add(crate::net::RETRY_INTERVAL_SECS) > now {
                return false;
            }
            if item.attempts >= crate::net::RETRY_MAX {
                map.remove(&id);
                return false;
            }
            if item.require_encryption && !encrypted {
                return false;
            }
            item.attempts += 1;
            item.ts = now;
            item.require_encryption |= encrypted;
            true
        }

        /// 离线补投也有总预算和间隔；保留超限消息，只有真 RECVMSG 才确认出队。
        pub fn claim_pending(&self, key: &str, pkt: u32, now: u64, encrypted: bool) -> bool {
            let mut map = self.pending_out.lock().unwrap();
            let Some(item) = map
                .get_mut(key)
                .and_then(|q| q.iter_mut().find(|p| p.pkt == pkt))
            else {
                return false;
            };
            if item.attempts > crate::net::RETRY_MAX
                || item
                    .last_sent
                    .saturating_add(crate::net::RETRY_INTERVAL_SECS)
                    > now
                || (item.require_encryption && !encrypted)
            {
                return false;
            }
            item.attempts += 1;
            item.last_sent = now;
            item.require_encryption |= encrypted;
            drop(map);
            self.persist_pending()
        }

        pub fn requires_encryption(&self, key: &str) -> bool {
            self.retry_for(key)
                .iter()
                .any(|item| item.require_encryption)
                || self
                    .pending_for(key)
                    .iter()
                    .any(|item| item.require_encryption)
        }

        /// DecryptErr 没有原包号，只能为该会话尚未确认的消息锁住加密要求。
        pub fn require_encryption(&self, key: &str) {
            for ((k, _), item) in self.retry_out.lock().unwrap().iter_mut() {
                if k == key {
                    item.require_encryption = true;
                }
            }
            let mut map = self.pending_out.lock().unwrap();
            if let Some(items) = map.get_mut(key) {
                for item in items {
                    item.require_encryption = true;
                }
            }
            drop(map);
            self.persist_pending();
        }

        /// 清理某会话全部重发项（对端离线/退场时）
        pub fn clear_retry(&self, key: &str) {
            let mut map = self.retry_out.lock().unwrap();
            map.retain(|(k, _), _| k != key);
        }

        /// 全部待确认重发项的会话 key（去重）
        pub fn retry_keys(&self) -> Vec<String> {
            let map = self.retry_out.lock().unwrap();
            let mut keys: Vec<String> = map.keys().map(|(k, _)| k.clone()).collect();
            keys.sort();
            keys.dedup();
            keys
        }

        /// 对端离线（BR_EXIT）：未确认的在线消息转入待投递队列（对方回来补投）
        pub fn demote_retry_to_pending(&self, key: &str) {
            let items: Vec<RetryOut> = self.retry_for(key);
            if items.is_empty() {
                return;
            }
            for it in items {
                self.enqueue_pending(PendingOut {
                    require_encryption: it.require_encryption,
                    attempts: it.attempts.saturating_add(1),
                    last_sent: it.ts,
                    entries: it.entries.clone(),
                    key: key.to_string(),
                    pkt: it.pkt,
                    text: it.text.clone(),
                    ts: it.ts,
                    paths: it.paths.clone(),
                    // 转投递也要保住封书/密码锁：对方回来时收到的仍是原来的消息
                    secret: it.secret,
                    password: it.password,
                });
            }
            self.clear_retry(key);
        }
    }
}

/// 对端在线状态（架构评审候选 4 的第三组，见 docs/adr/0003）。
///
/// 这是全仓**裸锁最多**的一处：`net.rs` 里 25 处 `st.peers.lock().unwrap()` 直接伸手进来。
/// 现在字段转私有，组外只能走这里的 interface —— 读一律返回**克隆**（`get` / `snapshot`），
/// 所以锁不会跨 `await`；改一律通过 `with_peer` 闭包，调用方拿不到守卫。
///
/// 不在模式文案（`peer_absence`）是对端状态的一部分，跟着这组走。
pub(crate) mod peers {
    use super::*;

    pub(crate) struct PeerStore {
        pub peers: Mutex<HashMap<String, PeerInfo>>,
        /// 会话 key → 已缓存的对端不在通知文（GETABSENCEINFO 结果；BR_ABSENCE
        /// 重新通告清掉，避免展示过期内容）
        peer_absence: Mutex<HashMap<String, String>>,
    }

    impl PeerStore {
        pub(crate) fn new() -> Self {
            Self {
                peers: Mutex::new(HashMap::new()),
                peer_absence: Mutex::new(HashMap::new()),
            }
        }

        /// 取一个对端的**克隆**（锁不跨 await）
        pub(crate) fn get(&self, key: &str) -> Option<PeerInfo> {
            self.peers.lock().unwrap().get(key).cloned()
        }

        /// 全部对端的克隆快照（遍历用：调用方不必持锁）
        pub(crate) fn snapshot(&self) -> Vec<PeerInfo> {
            self.peers.lock().unwrap().values().cloned().collect()
        }

        /// 测试专用：绕过 `upsert_peer` 的 `last_seen = now` 刷新，直接播种一条记录
        /// （构造「陈旧对端」这类场景；生产路径一律走 upsert_peer）
        #[cfg(test)]
        pub(crate) fn insert_for_test(&self, info: PeerInfo) {
            self.peers.lock().unwrap().insert(info.key.clone(), info);
        }

        pub(crate) fn contains(&self, key: &str) -> bool {
            self.peers.lock().unwrap().contains_key(key)
        }

        /// 全部对端 key 的克隆（遍历/广播目标用）
        pub(crate) fn keys(&self) -> Vec<String> {
            self.peers.lock().unwrap().keys().cloned().collect()
        }

        #[cfg(test)] // 只有测试断言「新状态没有对端」用；生产路径不查空
        pub(crate) fn is_empty(&self) -> bool {
            self.peers.lock().unwrap().is_empty()
        }

        /// 就地改一个对端（守卫不出这层，调用方拿不到锁）。
        /// 返回闭包的结果；对端不存在时为 None。
        pub(crate) fn with_peer<R>(
            &self,
            key: &str,
            f: impl FnOnce(&mut PeerInfo) -> R,
        ) -> Option<R> {
            self.peers.lock().unwrap().get_mut(key).map(f)
        }

        pub fn upsert_peer(&self, mut info: PeerInfo) -> bool {
            use crate::protocol::strip_control;
            info.nickname = strip_control(&info.nickname);
            info.group = strip_control(&info.group);
            info.host = strip_control(&info.host);
            info.user = strip_control(&info.user);
            info.last_seen = now_secs();
            info.key = info.ip.clone();
            let mut peers = self.peers.lock().unwrap();
            match peers.get_mut(&info.key) {
                Some(existing) => {
                    existing.last_seen = info.last_seen;
                    existing.port = info.port;
                    if !info.nickname.is_empty() {
                        existing.nickname = info.nickname;
                    }
                    if !info.group.is_empty() {
                        existing.group = info.group;
                    }
                    if !info.host.is_empty() {
                        existing.host = info.host;
                    }
                    if !info.user.is_empty() {
                        existing.user = info.user;
                    }
                    existing.encrypt_announced = info.encrypt_announced;
                    false
                }
                None => {
                    peers.insert(info.key.clone(), info);
                    true
                }
            }
        }

        pub fn remove_peer(&self, key: &str) -> Option<PeerInfo> {
            self.peers.lock().unwrap().remove(key)
        }

        pub fn prune_stale_peers(&self, timeout_secs: u64) -> Vec<String> {
            let cutoff = now_secs().saturating_sub(timeout_secs);
            let mut peers = self.peers.lock().unwrap();
            let stale: Vec<String> = peers
                .iter()
                .filter(|(_, p)| p.last_seen < cutoff)
                .map(|(k, _)| k.clone())
                .collect();
            for k in &stale {
                peers.remove(k);
            }
            stale
        }

        pub fn set_peer_absence(&self, key: &str, text: &str) -> Option<String> {
            self.peer_absence
                .lock()
                .unwrap()
                .insert(key.to_string(), text.to_string())
        }

        pub fn clear_peer_absence(&self, key: &str) {
            self.peer_absence.lock().unwrap().remove(key);
        }
    }
}

/// 文件传输的会话级状态（架构评审候选 4 的第四组，见 docs/adr/0003）。
///
/// 两样东西同处一室，因为它们只被「取文件」这一条路径用：
/// - `offered`：**附件槽** —— 发出附件后为对端取文件预留的 (包号, 附件编号) → 本地路径；
/// - `dialect`：**取文件方言** —— 该对端上次成功的请求写法（进制/换行）。
///
/// 与 presence 组零交集（ADR-0003 里把它们列为「归属未定」，这里落定）。原先
/// `net.rs` 直接往这两个 Mutex 里伸手（5 处），现在只走下面这几个动作。
pub(crate) mod transfer {
    use super::*;

    /// 已收到文件的内容索引条目（ADR-0004）：`sha256 → 落在哪`。可丢可重建的缓存。
    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    pub(crate) struct ReceivedEntry {
        pub path: String,
        pub size: u64,
        pub name: String,
        pub ts: u64,
    }

    /// 索引条目上限：超过就按 ts 淘汰最旧的（顺手清掉路径已失效的）
    pub(crate) const RECEIVED_INDEX_MAX: usize = 4096;
    const RECEIVED_INDEX_FILE: &str = "received_files.json";

    fn load_received_index(data_dir: &std::path::Path) -> HashMap<String, ReceivedEntry> {
        let Ok(txt) = std::fs::read(data_dir.join(RECEIVED_INDEX_FILE)) else {
            return HashMap::new();
        };
        serde_json::from_slice::<HashMap<String, ReceivedEntry>>(&txt).unwrap_or_default()
    }

    /// 原子写：先写临时文件再 rename。失败由调用方只记诊断，不阻断交付。
    fn write_received_index(
        data_dir: &std::path::Path,
        m: &HashMap<String, ReceivedEntry>,
    ) -> std::io::Result<()> {
        let path = data_dir.join(RECEIVED_INDEX_FILE);
        let tmp = data_dir.join(format!(".{RECEIVED_INDEX_FILE}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec(m).unwrap_or_default())?;
        std::fs::rename(&tmp, &path)
    }

    pub(crate) struct TransferStore {
        data_dir: PathBuf,
        pub offered: Mutex<HashMap<(u32, u32), OfferedFile>>,
        /// 对端 IP → 上次成功取文件用的请求方言下标（见 net::DIALECTS）
        dialect: Mutex<HashMap<String, usize>>,
        /// 已收到文件的内容索引（ADR-0004）：同内容不再落第二份
        received: Mutex<HashMap<String, ReceivedEntry>>,
    }

    impl TransferStore {
        pub(crate) fn new(data_dir: PathBuf) -> Self {
            let received = load_received_index(&data_dir);
            Self {
                data_dir,
                offered: Mutex::new(HashMap::new()),
                dialect: Mutex::new(HashMap::new()),
                received: Mutex::new(received),
            }
        }

        /// 命中一份已收到的同内容文件：**路径仍存在且大小相符**才算命中 ——
        /// 索引是可丢的缓存，不猜文件被挪到哪去了（ADR-0004）。
        pub(crate) fn received_lookup(&self, hash: &str, size: u64) -> Option<PathBuf> {
            let mut m = self.received.lock().unwrap();
            let hit = m.get(hash).and_then(|e| {
                let p = PathBuf::from(&e.path);
                let ok = std::fs::metadata(&p)
                    .map(|md| md.is_file() && md.len() == size)
                    .unwrap_or(false);
                ok.then_some(p)
            });
            if hit.is_none() {
                m.remove(hash); // 失效条目顺手清掉
            }
            hit
        }

        /// 记一条「这份内容在哪」。写失败只记诊断，不阻断交付（用户拿到文件优先）。
        pub(crate) fn received_insert(
            &self,
            hash: &str,
            path: &std::path::Path,
            size: u64,
            name: &str,
        ) {
            let snapshot = {
                let mut m = self.received.lock().unwrap();
                m.insert(
                    hash.to_string(),
                    ReceivedEntry {
                        path: path.to_string_lossy().into_owned(),
                        size,
                        name: name.to_string(),
                        ts: now_secs(),
                    },
                );
                if m.len() > RECEIVED_INDEX_MAX {
                    let mut by_age: Vec<(String, u64)> =
                        m.iter().map(|(k, e)| (k.clone(), e.ts)).collect();
                    by_age.sort_by_key(|(_, ts)| *ts);
                    let drop_n = m.len() - RECEIVED_INDEX_MAX;
                    for (k, _) in by_age.into_iter().take(drop_n) {
                        m.remove(&k);
                    }
                }
                m.clone()
            };
            if let Err(e) = write_received_index(&self.data_dir, &snapshot) {
                diag_to(
                    &self.data_dir,
                    &format!("received-index 落盘失败（不阻断）: {e}"),
                );
            }
        }

        /// 登记一个附件槽（对端稍后来取）
        pub(crate) fn offer_slot(&self, pkt: u32, file_id: u32, slot: OfferedFile) {
            self.offered.lock().unwrap().insert((pkt, file_id), slot);
        }

        /// 撤销一个附件槽（UDP 发送失败时回滚）
        pub(crate) fn release_slot(&self, pkt: u32, file_id: u32) {
            self.offered.lock().unwrap().remove(&(pkt, file_id));
        }

        /// 取文件请求落槽：包号与附件编号的进制不明，两种解释都试（官方十六进制、
        /// 部分实现十进制）—— 这段匹配逻辑属于本组，所以搬进来而不是留在 serve_getfile。
        pub(crate) fn lookup_slot(
            &self,
            pkt_cands: &[u32],
            fid_cands: &[u32],
        ) -> Option<(PathBuf, u64, bool)> {
            let offered = self.offered.lock().unwrap();
            for p in pkt_cands {
                for f in fid_cands {
                    if let Some(o) = offered.get(&(*p, *f)) {
                        return Some((o.path.clone(), o.size, o.is_dir));
                    }
                }
            }
            None
        }

        /// 对端放弃接收（RELEASEFILES）：撤销该包号下的全部附件槽
        pub(crate) fn release_packets(&self, pkt_cands: &[u32]) {
            self.offered
                .lock()
                .unwrap()
                .retain(|(p, _), _| !pkt_cands.contains(p));
        }

        /// 诊断用：当前已提供槽位的前 n 个 key（不泄露路径）
        pub(crate) fn slot_keys_preview(&self, n: usize) -> Vec<(u32, u32)> {
            self.offered
                .lock()
                .unwrap()
                .keys()
                .copied()
                .take(n)
                .collect()
        }

        pub fn dialect_order(&self, ip: &str, total: usize) -> Vec<usize> {
            let first = self.dialect.lock().unwrap().get(ip).copied();
            let mut out: Vec<usize> = Vec::with_capacity(total);
            if let Some(i) = first.filter(|i| *i < total) {
                out.push(i);
            }
            out.extend((0..total).filter(|i| Some(*i) != first));
            out
        }

        pub fn remember_dialect(&self, ip: &str, idx: usize) {
            self.dialect.lock().unwrap().insert(ip.to_string(), idx);
        }

        pub fn prune_offered(&self) {
            let cutoff = now_secs().saturating_sub(OFFER_TTL_SECS);
            self.offered.lock().unwrap().retain(|_, o| o.ts >= cutoff);
        }
    }
}

/// 聊天记录与会话可见性（架构评审候选 4 的第五组，见 docs/adr/0003）。
///
/// 历史文件是 `logs/<会话 key>.jsonl`，**所有读-改-写都在同一把锁内**做原子替换
/// （`hist_lock`）。锁的出口只有一个：**具名例外** `history_lock_for_merge()`
/// （`ipmsg_import` 的整段归并）—— 原先还预留了一个闭包式出口 `with_history_lock`，
/// 落地后确认没有使用场景，已删（清理 dead_code 那轮）。
///
/// `hidden_contacts` 跟这组走：微信式「删除会话」＝删记录 + 隐藏，是同一条路径上的两个动作，
/// 拆开会让这个语义动作横跨两组。`logs_dir` 也在这里（只被本组用），从 `data_dir` 派生。
pub(crate) mod history {
    use super::*;

    fn load_hidden_contacts(data_dir: &PathBuf) -> HashSet<String> {
        if let Ok(bytes) = std::fs::read(data_dir.join("hidden_contacts.json")) {
            if let Ok(list) = serde_json::from_slice::<Vec<String>>(&bytes) {
                return list.into_iter().collect();
            }
        }
        HashSet::new()
    }

    pub(crate) struct HistoryStore {
        /// 落盘根（`logs/` 与 `hidden_contacts.json` 都在它下面）
        data_dir: PathBuf,
        /// 聊天记录文件的读-改-写互斥（防止并发追加与重写互相覆盖）;
        /// ipmsg_import 的会话归并需要整段持锁做原子合并
        pub(crate) hist_lock: Mutex<()>,
        /// 被用户删除（隐藏）的会话 key 集合：微信式「删除会话」语义——
        /// 删除后从列表消失（记录一并删除），对方再发消息时自动恢复。
        /// 持久化到 hidden_contacts.json，重启不丢。
        hidden_contacts: Mutex<HashSet<String>>,
        pub logs_dir: PathBuf,
    }

    impl HistoryStore {
        pub(crate) fn new(data_dir: PathBuf) -> Self {
            let logs_dir = data_dir.join("logs");
            let hidden = load_hidden_contacts(&data_dir);
            Self {
                data_dir,
                logs_dir,
                hist_lock: Mutex::new(()),
                hidden_contacts: Mutex::new(hidden),
            }
        }

        /// 历史文件所在目录（诊断与可写性探针用）
        #[cfg(test)] // 只有测试用（生产走 documented 的那条路径）
        pub(crate) fn logs_dir(&self) -> &std::path::Path {
            &self.logs_dir
        }

        pub fn migrate_legacy_history_keys(&self) -> usize {
            let _g = self.hist_lock.lock().unwrap();
            let Ok(rd) = std::fs::read_dir(&self.logs_dir) else {
                return 0;
            };
            let mut moved = 0usize;
            for ent in rd.flatten() {
                let path = ent.path();
                if path.extension().map(|e| e != "jsonl").unwrap_or(true) {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                // 仅匹配 `<ipv4>_<port>` 形状；其余命名一律不动
                let Some((ip_part, port_part)) = stem.rsplit_once('_') else {
                    continue;
                };
                if ip_part.parse::<std::net::Ipv4Addr>().is_err()
                    || port_part.parse::<u16>().is_err()
                {
                    continue;
                }
                let target = self.logs_dir.join(format!("{ip_part}.jsonl"));
                if target.exists() {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let prefix = format!("{ip_part}:");
                let mut out = String::with_capacity(content.len());
                for line in content.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<serde_json::Value>(line) {
                        Ok(mut rec) => {
                            if let Some(kv) = rec.get_mut("peer").and_then(|p| p.get_mut("key")) {
                                if kv.as_str().is_some_and(|s| s.starts_with(&prefix)) {
                                    *kv = serde_json::Value::String(ip_part.to_string());
                                }
                            }
                            out.push_str(&rec.to_string());
                            out.push('\n');
                        }
                        // 坏行原样搬运，交给 compact_histories 统一清理
                        Err(_) => {
                            out.push_str(line);
                            out.push('\n');
                        }
                    }
                }
                if std::fs::write(&target, &out).is_ok() {
                    let _ = std::fs::remove_file(&path);
                    moved += 1;
                }
            }
            moved
        }

        /// 会话 key → 聊天记录文件路径（文件名做了安全清洗）
        pub(crate) fn log_path(&self, key: &str) -> PathBuf {
            let safe: String = key
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            self.logs_dir.join(format!("{}.jsonl", safe))
        }

        fn append_record_locked(
            &self,
            path: &std::path::Path,
            rec: &serde_json::Value,
        ) -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            // 整行一次 write_all：writeln! 会把 JSON 拆成多次 write 系统调用，
            // 追加模式下与其它写入者交错就会写出无法解析的坏行。
            file.write_all(format!("{rec}\n").as_bytes())
        }

        fn rewrite_records_locked(
            &self,
            path: &std::path::Path,
            lines: &[String],
        ) -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(path)?;
            if !lines.is_empty() {
                file.write_all(lines.join("\n").as_bytes())?;
                file.write_all(b"\n")?;
            }
            Ok(())
        }

        /// 可失败的追加接口：目录创建、打开和 write_all 全部成功后才算落库。
        pub fn log_record_fallible(
            &self,
            key: &str,
            rec: &serde_json::Value,
        ) -> std::io::Result<()> {
            let _guard = self.hist_lock.lock().unwrap();
            self.append_record_locked(&self.log_path(key), rec)
        }

        /// 兼容旧调用方的便利封装；这些路径沿用忽略历史错误的旧行为。新的入站
        /// 接收代码必须调用上面的可失败接口。
        pub fn log_record(&self, key: &str, rec: &serde_json::Value) {
            let _ = self.log_record_fallible(key, rec);
        }

        /// 落库一条入站记录：同包号的旧记录存在则原地更新，否则追加。
        ///
        /// 对端的"延迟发送/离线重发"会用同一包号反复投递同一条消息（飞秋等实现
        /// 每次我方上线都会重发），逐条追加会让历史无限膨胀，更要命的是每份新副本
        /// 都是未读状态，前端一标记已读就再回一次 READMSG，对端于是反复弹
        /// "消息已被查看"。payload identity 让判断跨进程重启仍有效，并让同一
        /// 临界区里的持久化结果成为并发投递的唯一权威。
        pub fn upsert_in_record_fallible(
            &self,
            key: &str,
            rec: &serde_json::Value,
        ) -> std::io::Result<InRecordOutcome> {
            let _guard = self.hist_lock.lock().unwrap();
            let path = self.log_path(key);
            let pkt = rec.get("pkt").and_then(|v| v.as_u64());
            let Some(pkt) = pkt else {
                self.append_record_locked(&path, rec)?;
                return Ok(InRecordOutcome::Inserted);
            };

            let content = match std::fs::read_to_string(&path) {
                Ok(content) => content,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.append_record_locked(&path, rec)?;
                    return Ok(InRecordOutcome::Inserted);
                }
                Err(error) => return Err(error),
            };
            let identity_field = ["payload_id", "classic_payload_id"]
                .into_iter()
                .find(|field| rec.get(*field).and_then(|value| value.as_str()).is_some());
            let new_identity = identity_field
                .and_then(|field| rec.get(field))
                .and_then(|value| value.as_str());
            let mut parsed_lines: Vec<(String, Option<serde_json::Value>)> = Vec::new();
            let mut matching_indices = Vec::new();
            for line in content.lines() {
                let parsed = serde_json::from_str::<serde_json::Value>(line).ok();
                if parsed.as_ref().is_some_and(|old| {
                    old.get("dir").and_then(|value| value.as_str()) == Some("in")
                        && old.get("pkt").and_then(|value| value.as_u64()) == Some(pkt)
                }) {
                    matching_indices.push(parsed_lines.len());
                }
                parsed_lines.push((line.to_string(), parsed));
            }

            if matching_indices.iter().any(|index| {
                let old_identity = identity_field
                    .and_then(|field| parsed_lines[*index].1.as_ref()?.get(field))
                    .and_then(|value| value.as_str());
                new_identity.is_some() && old_identity == new_identity
            }) {
                return Ok(InRecordOutcome::Duplicate);
            }

            if let Some(first_index) = matching_indices.first().copied() {
                let legacy_without_identity = identity_field.is_none()
                    && parsed_lines[first_index].1.as_ref().is_some_and(|old| {
                        old.get("payload_id").is_none() && old.get("classic_payload_id").is_none()
                    });
                let mut replacement = rec.clone();
                if legacy_without_identity {
                    // 导入记录和旧版无 identity 记录沿用旧封装行为；已认证入站
                    // 报文总会提供 identity，不走此兼容分支。
                    if let Some(timestamp) = parsed_lines[first_index]
                        .1
                        .as_ref()
                        .and_then(|old| old.get("ts"))
                    {
                        replacement["ts"] = timestamp.clone();
                    }
                }
                let matching: HashSet<usize> = matching_indices.into_iter().collect();
                let mut lines = Vec::with_capacity(parsed_lines.len());
                for (index, (original, parsed)) in parsed_lines.into_iter().enumerate() {
                    if index == first_index {
                        lines.push(replacement.to_string());
                    } else if !matching.contains(&index) {
                        lines.push(parsed.map_or(original, |value| value.to_string()));
                    }
                }
                self.rewrite_records_locked(&path, &lines)?;
                return Ok(InRecordOutcome::ReplacedConflict);
            }

            self.append_record_locked(&path, rec)?;
            Ok(InRecordOutcome::Inserted)
        }

        /// 兼容封装：只有新追加包返回 true；需要真实 I/O 状态或冲突详情的调用方
        /// 必须使用可失败接口。
        #[cfg(test)] // 只有测试用（生产走 documented 的那条路径）
        pub fn upsert_in_record(&self, key: &str, rec: &serde_json::Value) -> bool {
            matches!(
                self.upsert_in_record_fallible(key, rec),
                Ok(InRecordOutcome::Inserted)
            )
        }

        /// 全文搜索聊天记录。
        ///
        /// `key` 为 None 时搜索全部会话。匹配正文与附件文件名（大小写不敏感），
        /// 结果按时间倒序返回，最多 `limit` 条。会话 key 取自记录里的 peer.key，
        /// 取不到时退化用文件名（旧记录兜底）。
        pub fn search_history(
            &self,
            query: &str,
            key: Option<&str>,
            limit: usize,
        ) -> Vec<serde_json::Value> {
            let needle = query.trim().to_lowercase();
            if needle.is_empty() {
                return Vec::new();
            }
            let _g = self.hist_lock.lock().unwrap();

            let files: Vec<PathBuf> = match key {
                Some(k) => vec![self.log_path(k)],
                None => match std::fs::read_dir(&self.logs_dir) {
                    Ok(rd) => rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().map(|e| e == "jsonl").unwrap_or(false))
                        .collect(),
                    Err(_) => return Vec::new(),
                },
            };

            let mut hits: Vec<serde_json::Value> = Vec::new();
            for path in files {
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let fallback_key = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                for line in content.lines() {
                    let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    let text = rec.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let file_names: Vec<String> = rec
                        .get("files")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|f| f.get("name").and_then(|v| v.as_str()))
                                .map(|s| s.to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    // 未开封的封书/密码消息：正文与附件名都还在「信里」，既不参与
                    // 匹配、也不回传给中栏命中行 —— 否则搜一下就把收件人还没开封的
                    // 内容印在了列表上（与气泡上的信封占位是同一条规则）。
                    // 开封后（unlocked=true）照常可搜。
                    let sealed = rec.get("dir").and_then(|v| v.as_str()) == Some("in")
                        && rec.get("unlocked").and_then(|v| v.as_bool()) != Some(true)
                        && (rec.get("secret").and_then(|v| v.as_bool()).unwrap_or(false)
                            || rec.get("locked").and_then(|v| v.as_bool()).unwrap_or(false));
                    if sealed {
                        continue;
                    }

                    let in_text = text.to_lowercase().contains(&needle);
                    let in_files = file_names
                        .iter()
                        .any(|n| n.to_lowercase().contains(&needle));
                    if !in_text && !in_files {
                        continue;
                    }

                    let peer = rec.get("peer");
                    let sess = peer
                        .and_then(|p| p.get("key"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| fallback_key.clone());
                    let nickname = peer
                        .and_then(|p| p.get("nickname"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    hits.push(serde_json::json!({
                        "key": sess,
                        "pkt": rec.get("pkt").and_then(|v| v.as_u64()),
                        "ts": rec.get("ts").and_then(|v| v.as_u64()).unwrap_or(0),
                        "dir": rec.get("dir").and_then(|v| v.as_str()).unwrap_or(""),
                        "kind": rec.get("kind").and_then(|v| v.as_str()).unwrap_or("text"),
                        "text": text,
                        "files": file_names,
                        "nickname": nickname,
                        "hit": if in_text { "text" } else { "file" },
                    }));
                }
            }
            // 时间倒序，最近的排前面
            hits.sort_by(|a, b| {
                b["ts"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["ts"].as_u64().unwrap_or(0))
            });
            hits.truncate(limit);
            hits
        }

        /// 遍历历史记录文件，返回全部会话摘要（含离线会话，中栏展示用）。
        ///
        /// key/昵称/群组以记录内 peer 快照为准（迁移后已是纯 IP 键），
        /// 无快照时退化为文件名；时间为该会话最大消息 ts，倒序返回。
        /// 防御性跳过旧版 `<ipv4>_<port>` 命名（迁移遗漏时不当成会话）。
        /// 被用户删除（隐藏）的会话直接排除——文件虽已删除，仍防御性过滤。
        pub fn list_sessions(&self) -> Vec<SessionInfo> {
            let _g = self.hist_lock.lock().unwrap();
            // 广播信箱是常驻条目，与 logs/ 是否存在无关（首启、清空历史后都要能发广播）
            let mut out: Vec<SessionInfo> = vec![SessionInfo {
                key: BROADCAST_SESSION_KEY.to_string(),
                ip: String::new(),
                nickname: String::new(),
                host: String::new(),
                group: String::new(),
                pinned: true,
                last_ts: 0,
                unread: 0,
                unread_ts: 0,
            }];
            let Ok(rd) = std::fs::read_dir(&self.logs_dir) else {
                return out;
            };
            for ent in rd.flatten() {
                let path = ent.path();
                if path.extension().map(|e| e != "jsonl").unwrap_or(true) {
                    continue;
                }
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                if let Some((ip_part, port_part)) = stem.rsplit_once('_') {
                    if ip_part.parse::<std::net::Ipv4Addr>().is_ok()
                        && port_part.parse::<u16>().is_ok()
                    {
                        continue;
                    }
                }
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let mut key = stem.clone();
                let (mut nickname, mut host, mut group) =
                    (String::new(), String::new(), String::new());
                let mut ip = String::new();
                let mut last_ts = 0u64;
                let mut unread = 0u32;
                let mut unread_ts = 0u64;
                for line in content.lines() {
                    let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    let ts = rec.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
                    if ts > last_ts {
                        last_ts = ts;
                    }
                    // 未读统计放在 peer 快照解析之前：旧版缺 peer 字段的记录也参与
                    // 计数（会话归属由文件名确定），保证前端启动补数不遗漏。
                    // out 记录的 read 是「对端已读」，只有 in 记录参与。
                    if rec.get("dir").and_then(|v| v.as_str()) == Some("in")
                        && !rec.get("read").and_then(|v| v.as_bool()).unwrap_or(false)
                    {
                        unread += 1;
                        if ts > unread_ts {
                            unread_ts = ts;
                        }
                    }
                    let Some(peer) = rec.get("peer") else {
                        continue;
                    };
                    if key == stem {
                        if let Some(k) = peer.get("key").and_then(|v| v.as_str()) {
                            if !k.is_empty() {
                                key = k.to_string();
                            }
                        }
                    }
                    // 昵称/群组/主机取最新一条快照的非空值
                    if let Some(n) = peer.get("nickname").and_then(|v| v.as_str()) {
                        if !n.is_empty() {
                            nickname = n.to_string();
                        }
                    }
                    // 对端 IP：记录内快照优先（广播会话只有快照能给出真实发送方），
                    // 旧记录没有该字段时退化为会话 key（单播会话 key 即 IP）
                    if let Some(snapshot) = peer.get("ip").and_then(|v| v.as_str()) {
                        if !snapshot.is_empty() {
                            ip = snapshot.to_string();
                        }
                    }
                    if let Some(h) = peer.get("host").and_then(|v| v.as_str()) {
                        if !h.is_empty() {
                            host = h.to_string();
                        }
                    }
                    if let Some(g) = peer.get("group").and_then(|v| v.as_str()) {
                        if !g.is_empty() {
                            group = g.to_string();
                        }
                    }
                }
                if self.is_hidden(&key) {
                    continue;
                }
                if ip.is_empty() && key.parse::<std::net::IpAddr>().is_ok() {
                    ip = key.clone();
                }
                let pinned = key == BROADCAST_SESSION_KEY;
                if pinned {
                    // 广播信箱是「发给所有人」的公共频道，用某个发送方的昵称/主机
                    // 命名会让条目随最新一条广播改名换姓 —— 这里一律留空，界面统一
                    // 显示为「广播」，发送方身份由每条消息自己的快照承担。
                    nickname.clear();
                    host.clear();
                    group.clear();
                    ip.clear();
                    // 常驻条目已在 out 里，就地补上统计，避免出现两个「广播」
                    if let Some(entry) = out.iter_mut().find(|s| s.key == BROADCAST_SESSION_KEY) {
                        entry.last_ts = last_ts;
                        entry.unread = unread;
                        entry.unread_ts = unread_ts;
                    }
                    continue;
                }
                out.push(SessionInfo {
                    key,
                    ip,
                    nickname,
                    host,
                    group,
                    pinned,
                    last_ts,
                    unread,
                    unread_ts,
                });
            }
            // 广播信箱无历史（或文件被清空）时也要常驻，否则用户找不到发广播的入口；
            // 文件存在时上面已按其记录补出条目，这里只做去重兜底。
            if !out.iter().any(|s| s.key == BROADCAST_SESSION_KEY) {
                out.push(SessionInfo {
                    key: BROADCAST_SESSION_KEY.to_string(),
                    ip: String::new(),
                    nickname: String::new(),
                    host: String::new(),
                    group: String::new(),
                    pinned: true,
                    last_ts: 0,
                    unread: 0,
                    unread_ts: 0,
                });
            }
            // 置顶条目恒在最前，其余按最近消息倒序
            out.sort_by(|a, b| {
                b.pinned
                    .cmp(&a.pinned)
                    .then_with(|| b.last_ts.cmp(&a.last_ts))
            });
            out
        }

        /// 清空某会话的聊天记录（删除对应的 JSONL 文件）。
        /// 返回被删掉的记录条数；文件本就不存在时返回 0。
        pub fn clear_history(&self, key: &str) -> usize {
            let _g = self.hist_lock.lock().unwrap();
            let path = self.log_path(key);
            let n = std::fs::read_to_string(&path)
                .map(|c| c.lines().filter(|l| !l.trim().is_empty()).count())
                .unwrap_or(0);
            let _ = std::fs::remove_file(&path);
            n
        }

        /* ---------- 删除会话（微信式隐藏） ---------- */

        fn hidden_path(&self) -> PathBuf {
            self.data_dir.join("hidden_contacts.json")
        }

        /// 该会话是否已被用户删除（隐藏等待对方再来消息恢复）
        pub fn is_hidden(&self, key: &str) -> bool {
            self.hidden_contacts.lock().unwrap().contains(key)
        }

        fn persist_hidden(&self) {
            let mut keys: Vec<String> = self
                .hidden_contacts
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect();
            keys.sort();
            if let Some(dir) = self.hidden_path().parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(
                self.hidden_path(),
                serde_json::to_vec_pretty(&keys).unwrap_or_default(),
            );
        }

        /// 删除某会话（微信式）：记入隐藏集合并删除本地聊天记录，
        /// 返回删掉的记录条数；对端再发消息时由 unhide_contact 恢复。
        pub fn delete_contact(&self, key: &str) -> usize {
            self.hidden_contacts.lock().unwrap().insert(key.to_string());
            self.persist_hidden();
            self.clear_history(key)
        }

        /// 对端发来新消息：把被删会话从隐藏集合移除并落盘。
        /// 返回是否确实做过恢复（原本就在隐藏集合里）。
        pub fn unhide_contact(&self, key: &str) -> bool {
            let mut hidden = self.hidden_contacts.lock().unwrap();
            if !hidden.remove(key) {
                return false;
            }
            drop(hidden);
            self.persist_hidden();
            true
        }

        /// 启动时整理历史文件：合并同包号的入站重复记录、丢弃无法解析的坏行。
        ///
        /// 早期版本会把对端每次重投的消息逐条追加，且用 `writeln!` 分多次写入，
        /// 并发追加时可能写出交错的坏行；这里做一次性修复。
        /// 返回 (合并掉的重复记录数, 丢弃的坏行数)。
        pub fn compact_histories(&self) -> (usize, usize) {
            let _g = self.hist_lock.lock().unwrap();
            let Ok(rd) = std::fs::read_dir(&self.logs_dir) else {
                return (0, 0);
            };
            let (mut merged, mut dropped) = (0usize, 0usize);
            for ent in rd.flatten() {
                let path = ent.path();
                if path.extension().map(|e| e != "jsonl").unwrap_or(true) {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let mut out: Vec<serde_json::Value> = Vec::new();
                // 入站包号 → 在 out 中的位置
                let mut seen: HashMap<u64, usize> = HashMap::new();
                let (mut file_merged, mut file_dropped) = (0usize, 0usize);
                for line in content.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) else {
                        file_dropped += 1;
                        continue;
                    };
                    let is_in = rec.get("dir").and_then(|v| v.as_str()) == Some("in");
                    let pkt = rec.get("pkt").and_then(|v| v.as_u64());
                    match (is_in, pkt) {
                        (true, Some(pkt)) => match seen.get(&pkt) {
                            Some(&idx) => {
                                // 保留首次的时间戳与已读状态，内容用最新一份
                                let mut merged_rec = rec;
                                if let Some(ts) = out[idx].get("ts") {
                                    merged_rec["ts"] = ts.clone();
                                }
                                if out[idx].get("read").and_then(|v| v.as_bool()) == Some(true) {
                                    merged_rec["read"] = true.into();
                                }
                                out[idx] = merged_rec;
                                file_merged += 1;
                            }
                            None => {
                                seen.insert(pkt, out.len());
                                out.push(rec);
                            }
                        },
                        _ => out.push(rec),
                    }
                }
                if file_merged > 0 || file_dropped > 0 {
                    let body: String = out
                        .iter()
                        .map(|r| r.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if std::fs::write(&path, body + "\n").is_ok() {
                        merged += file_merged;
                        dropped += file_dropped;
                    }
                }
            }
            (merged, dropped)
        }

        /// 过滤出「要求回执且尚未标记已读」的入站包号。
        /// 前端可能因焦点变化重复请求，这里以历史为准，保证一条消息只回执一次。
        pub fn pending_receipts(&self, key: &str, pkts: &[u32]) -> Vec<u32> {
            let want: HashSet<u32> = pkts.iter().copied().collect();
            let _g = self.hist_lock.lock().unwrap();
            let path = self.log_path(key);
            let Ok(content) = std::fs::read_to_string(&path) else {
                return Vec::new();
            };
            let mut out: Vec<u32> = Vec::new();
            for line in content.lines() {
                let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                if rec.get("dir").and_then(|v| v.as_str()) != Some("in") {
                    continue;
                }
                let Some(pkt) = rec.get("pkt").and_then(|v| v.as_u64()).map(|p| p as u32) else {
                    continue;
                };
                let need = rec
                    .get("need_read")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let read = rec.get("read").and_then(|v| v.as_bool()).unwrap_or(false);
                let secret = rec.get("secret").and_then(|v| v.as_bool()).unwrap_or(false);
                let locked = rec.get("locked").and_then(|v| v.as_bool()).unwrap_or(false)
                    || (secret
                        && !rec
                            .get("unlocked")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false));
                // 封书/密码锁未开封的消息不发已读回执（官方 recvdlg 开封才回 READMSG）
                if want.contains(&pkt) && need && !read && !locked && !out.contains(&pkt) {
                    out.push(pkt);
                }
            }
            out
        }

        /// 读取某会话最近 limit 条记录（按时间升序返回）
        pub fn read_history(&self, key: &str, limit: usize) -> Vec<serde_json::Value> {
            let _g = self.hist_lock.lock().unwrap();
            let path = self.log_path(key);
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => return Vec::new(),
            };
            let all: Vec<serde_json::Value> = content
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            let skip = all.len().saturating_sub(limit);
            all[skip..].to_vec()
        }

        /// 通用历史重写：对满足条件的记录执行 mutate，有变更才回写
        fn rewrite_history(
            &self,
            key: &str,
            mut pred: impl FnMut(&serde_json::Value) -> bool,
            mutate: impl Fn(&mut serde_json::Value),
        ) -> bool {
            let _g = self.hist_lock.lock().unwrap();
            let path = self.log_path(key);
            let Ok(content) = std::fs::read_to_string(&path) else {
                return false;
            };
            let mut changed = false;
            let mut lines: Vec<String> = Vec::new();
            for line in content.lines() {
                let mut rec: serde_json::Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => {
                        lines.push(line.to_string());
                        continue;
                    }
                };
                if pred(&rec) {
                    mutate(&mut rec);
                    changed = true;
                }
                lines.push(rec.to_string());
            }
            if changed {
                let _ = std::fs::write(path, lines.join("\n") + "\n");
            }
            changed
        }

        /// 更新某条消息中指定文件的状态（下载完成等）
        pub fn update_history_file(
            &self,
            key: &str,
            pkt: u32,
            file_id: u32,
            mutate: impl Fn(&mut serde_json::Value),
        ) {
            self.rewrite_history(
                key,
                |rec| {
                    rec.get("pkt").and_then(|v| v.as_u64()) == Some(pkt as u64)
                        && rec
                            .get("files")
                            .and_then(|f| f.as_array())
                            .map(|files| {
                                files.iter().any(|f| {
                                    f.get("id").and_then(|v| v.as_u64()) == Some(file_id as u64)
                                })
                            })
                            .unwrap_or(false)
                },
                move |rec| {
                    if let Some(files) = rec.get_mut("files").and_then(|f| f.as_array_mut()) {
                        for f in files.iter_mut() {
                            if f.get("id").and_then(|v| v.as_u64()) == Some(file_id as u64) {
                                mutate(f);
                            }
                        }
                    }
                },
            );
        }

        /// 按包号定位某条记录并就地改写（撤回标记、开封/解锁标记等）
        pub fn update_history_pkt(
            &self,
            key: &str,
            pkt: u32,
            mutate: impl Fn(&mut serde_json::Value),
        ) -> bool {
            self.rewrite_history(
                key,
                |rec| rec.get("pkt").and_then(|v| v.as_u64()) == Some(pkt as u64),
                mutate,
            )
        }

        /// 读取一条记录里需要回执的标记（撤回/封书/密码锁等展示用）
        pub fn find_history_pkt(&self, key: &str, pkt: u32) -> Option<serde_json::Value> {
            self.find_in_record(key, pkt)
        }

        /// 历史读写锁的**具名例外**：交出守卫，供 `ipmsg_import` 的会话归并跨整段持锁。
        ///
        /// ADR-0003 定的口径是「守卫不外流、用闭包」；这一处例外是刻意留的 ——
        /// 归并要在锁内做 100 行「读源 / 写目标 / 删源」的直接文件 I/O，把它们塞进闭包
        /// 只为了不交守卫，收益不抵重排缩进的风险。**除这里之外不要再新增使用者**：
        /// 其它路径一律走各自的接口方法（它们内部自己取锁）。
        pub(crate) fn history_lock_for_merge(&self) -> std::sync::MutexGuard<'_, ()> {
            self.hist_lock.lock().unwrap()
        }

        /// 历史里是否存在包含指定文本的记录（自检断言用）
        pub fn history_contains_text(&self, key: &str, text: &str) -> bool {
            self.read_history(key, 500).iter().any(|r| {
                r.get("text")
                    .and_then(|v| v.as_str())
                    .map(|t| t.contains(text))
                    .unwrap_or(false)
            })
        }

        /// 标记入站消息为已读（本地状态）
        pub fn mark_in_read(&self, key: &str, pkts: &[u32]) {
            let set: std::collections::HashSet<u32> = pkts.iter().copied().collect();
            self.rewrite_history(
                key,
                |rec| {
                    rec.get("dir").and_then(|v| v.as_str()) == Some("in")
                        && rec
                            .get("pkt")
                            .and_then(|v| v.as_u64())
                            .map(|p| set.contains(&(p as u32)))
                            .unwrap_or(false)
                },
                |rec| {
                    rec["read"] = true.into();
                },
            );
        }

        /// 查找该会话中指定包号的最近一条入站记录（用于状态继承）
        pub fn find_in_record(&self, key: &str, pkt: u32) -> Option<serde_json::Value> {
            use std::io::BufRead;
            let path = self.log_path(key);
            let f = std::fs::File::open(&path).ok()?;
            let last = std::io::BufReader::new(f)
                .lines()
                .map_while(Result::ok)
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
                .filter(|rec| {
                    rec.get("dir").and_then(|v| v.as_str()) == Some("in")
                        && rec.get("pkt").and_then(|v| v.as_u64()) == Some(pkt as u64)
                })
                .last()?;
            Some(last)
        }

        /// 按包号查任意方向记录（撤回/开封等校验用；find_in_record 只查入站）
        pub fn find_history_any(&self, key: &str, pkt: u32) -> Option<serde_json::Value> {
            use std::io::BufRead;
            let path = self.log_path(key);
            let f = std::fs::File::open(&path).ok()?;
            std::io::BufReader::new(f)
                .lines()
                .map_while(Result::ok)
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
                .filter(|rec| rec.get("pkt").and_then(|v| v.as_u64()) == Some(pkt as u64))
                .last()
        }

        /// 标记出站消息已被对端已读（收到 READMSG 回执），返回是否有变更。
        ///
        /// 顺带置 `delivered`：已读必然意味着已送达，不能让历史里出现
        /// 「已读但未送达」这种自相矛盾的记录。
        pub fn mark_out_read(&self, key: &str, pkt: u32) -> bool {
            self.rewrite_history(
                key,
                |rec| {
                    rec.get("dir").and_then(|v| v.as_str()) == Some("out")
                        && rec.get("pkt").and_then(|v| v.as_u64()) == Some(pkt as u64)
                },
                |rec| {
                    rec["read"] = true.into();
                    rec["delivered"] = true.into();
                },
            )
        }

        /// 兼容不回 READMSG 的客户端：收到对方回复时，只确认已经发出且要求回执的消息。
        pub fn mark_replied_to(&self, key: &str) {
            self.rewrite_history(
                key,
                |m| {
                    m["dir"] == "out"
                        && m["rcpt"] == true
                        && m["read"] != true
                        && m["queued"] != true
                },
                |m| {
                    m["read"] = true.into();
                    m["delivered"] = true.into();
                },
            );
        }

        /// 标记出站消息已被对端客户端收下（收到 RECVMSG 送达确认），返回是否翻转。
        ///
        /// 「已送达」与「已读」是两个状态。官方 Windows 客户端对普通消息**只回
        /// RECVMSG、从不回 READMSG**（`recvdlg.cpp` 的 READMSG 只在封书开封时发），
        /// 没有这个中间态，气泡就会一直挂在「未读」，只能等对方回话走
        /// 「对方回话即视为已读」兜底 —— 表现为「无法及时已读」。
        /// 已置位的记录不再算变更，调用方据此只推一次事件。
        pub fn mark_out_delivered(&self, key: &str, pkt: u32) -> bool {
            self.rewrite_history(
                key,
                |rec| {
                    rec.get("dir").and_then(|v| v.as_str()) == Some("out")
                        && rec.get("pkt").and_then(|v| v.as_u64()) == Some(pkt as u64)
                        && rec.get("delivered").and_then(|v| v.as_bool()) != Some(true)
                },
                |rec| {
                    rec["delivered"] = true.into();
                },
            )
        }
    }
}

/// 成员主目录服务与主机列表窗口（架构评审候选 4 的第六组，见 docs/adr/0003）。
/// 两个成员表（POLL 登记 + 成员主合并来的全网主机）与「主机列表获取窗口」都在这里；
/// 组外只要几个动作（登记 / 快照 / 清理 / 开关窗口）。
pub(crate) mod dir {
    use super::*;

    pub(crate) struct DirStore {
        /// 成员主登记（DIR_MASTER 服务端一侧）：成员 IP → 登记
        dir_members: Mutex<HashMap<String, DirMember>>,
        /// 主机列表获取窗口（unix 秒截止）：窗口内收到 OKGETLIST 才发起 GETLIST
        /// （官方 entryStartTime 窗口同款节流；启动与手动刷新时重开窗口）
        hostlist_window: Mutex<Option<u64>>,
        /// 成员主（DIR_MASTER）维护的全网主机列表（IPDict 主机字典条目）
        master_hosts: Mutex<Vec<crate::ipdict::Dict>>,
    }

    impl DirStore {
        pub(crate) fn new() -> Self {
            Self {
                dir_members: Mutex::new(HashMap::new()),

                hostlist_window: Mutex::new(None),

                master_hosts: Mutex::new(Vec::new()),
            }
        }

        pub fn open_hostlist_window(&self, secs: u64) {
            *self.hostlist_window.lock().unwrap() = Some(now_secs() + secs);
        }

        pub fn hostlist_window_open(&self) -> bool {
            match *self.hostlist_window.lock().unwrap() {
                Some(until) => now_secs() < until,
                None => false,
            }
        }

        pub fn master_hosts(&self) -> Vec<crate::ipdict::Dict> {
            self.master_hosts.lock().unwrap().clone()
        }

        pub fn merge_master_hosts(&self, hosts: &[crate::ipdict::Dict]) -> usize {
            let mut map = self.master_hosts.lock().unwrap();
            let mut changed = 0;
            for h in hosts {
                let ip = h
                    .get_str(crate::ipdict::DICT_IPAD)
                    .unwrap_or("")
                    .to_string();
                if ip.is_empty() {
                    continue;
                }
                let before = map.len();
                map.retain(|m| m.get_str(crate::ipdict::DICT_IPAD) != Some(ip.as_str()));
                map.push(h.clone());
                if map.len() != before || !map.iter().any(|m| m == h) {
                    changed += 1;
                }
            }
            changed
        }

        pub fn upsert_dir_member(&self, m: DirMember) {
            self.dir_members.lock().unwrap().insert(m.key.clone(), m);
        }

        pub fn dir_members_snapshot(&self) -> Vec<DirMember> {
            self.dir_members.lock().unwrap().values().cloned().collect()
        }

        pub fn prune_dir_members(&self, timeout_secs: u64) -> Vec<String> {
            let now = now_secs();
            let mut map = self.dir_members.lock().unwrap();
            let stale: Vec<String> = map
                .iter()
                .filter(|(_, m)| now.saturating_sub(m.last_poll) > timeout_secs)
                .map(|(k, _)| k.clone())
                .collect();
            for k in &stale {
                map.remove(k);
            }
            stale
        }
    }
}

/// NAT 中继代理的登记与被任命状态（架构评审候选 4 的第七组，见 docs/adr/0003）。
/// 三个表都很小：被任命为代理的截止时间、本会话的中继代理、对端作为中继的地址。
pub(crate) mod relay {
    use super::*;

    pub(crate) struct RelayStore {
        /// 成员侧：作为代理（agent）的有效期截止（master IP → unix 秒；
        /// DIR_POLLAGENT 的 AGS 秒数；期间本段 entry 事件转发 master）
        agent_until: Mutex<HashMap<String, u64>>,
        /// 中继代理（AGENT 协议）两侧登记：
        /// - 客户端侧：会话 key（NAT 对端 ip）→ 我方向其发应答所用代理地址
        relay_agent: Mutex<HashMap<String, std::net::SocketAddr>>,
        /// - 代理侧：来源 ip → 真实对端地址（转发 AGENT_PACKET 的目标）
        relay_peers: Mutex<HashMap<String, std::net::SocketAddr>>,
    }

    impl RelayStore {
        pub(crate) fn new() -> Self {
            Self {
                agent_until: Mutex::new(HashMap::new()),

                relay_agent: Mutex::new(HashMap::new()),

                relay_peers: Mutex::new(HashMap::new()),
            }
        }

        pub fn set_agent_until(&self, master_ip: &str, secs_from_now: u64) {
            self.agent_until
                .lock()
                .unwrap()
                .insert(master_ip.to_string(), now_secs() + secs_from_now);
        }

        pub fn agent_active(&self, master_ip: &str) -> bool {
            match self.agent_until.lock().unwrap().get(master_ip) {
                Some(until) => now_secs() < *until,
                None => false,
            }
        }

        pub fn remember_relay_agent(&self, key: &str, agent: std::net::SocketAddr) {
            self.relay_agent
                .lock()
                .unwrap()
                .insert(key.to_string(), agent);
        }

        pub fn relay_agent(&self, key: &str) -> Option<std::net::SocketAddr> {
            self.relay_agent.lock().unwrap().get(key).copied()
        }

        pub fn remember_relay_peer(&self, ip: &str, addr: std::net::SocketAddr) {
            self.relay_peers
                .lock()
                .unwrap()
                .insert(ip.to_string(), addr);
        }

        pub fn relay_peer(&self, ip: &str) -> Option<std::net::SocketAddr> {
            self.relay_peers.lock().unwrap().get(ip).copied()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state(tag: &str) -> AppState {
        let dir =
            std::env::temp_dir().join(format!("oim-state-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        AppState::new(dir)
    }

    /// 中栏可见的**对端**会话（滤掉常驻的广播信箱）——断言"某个会话在不在列表里"
    /// 时用它，避免每个用例都要手动跳过置顶条目。
    fn visible_sessions(st: &AppState) -> Vec<SessionInfo> {
        st.history
            .list_sessions()
            .into_iter()
            .filter(|s| s.key != super::BROADCAST_SESSION_KEY)
            .collect()
    }

    /// 日志开关（--log 运行时参数）：
    /// - 默认关闭：diag() 不创建、不写入诊断文件
    /// - 打开后：diag() 写入 diag.log
    /// - 再关闭：不再追加
    #[test]
    fn diag_respects_log_switch() {
        let st = temp_state("diag");
        std::fs::create_dir_all(&st.data_dir).unwrap();

        // 默认关闭（与 --log 缺省一致）：不落盘
        set_log_enabled(false);
        st.diag("should-not-appear");
        assert!(
            !st.data_dir.join("diag.log").exists(),
            "默认关闭时 diag.log 不应被创建"
        );

        // --log 打开：写入
        set_log_enabled(true);
        st.diag("hello-diag");
        let content = std::fs::read_to_string(st.data_dir.join("diag.log")).unwrap();
        assert!(content.contains("hello-diag"), "打开开关后记录应落盘");

        // 关闭后不再追加
        set_log_enabled(false);
        st.diag("should-not-appear-2");
        let content2 = std::fs::read_to_string(st.data_dir.join("diag.log")).unwrap();
        assert!(!content2.contains("should-not-appear-2"), "关闭后不应再写");
    }

    /// 分 scope 的取证日志：**默认开启**（不受 --log 影响）、按 scope 分文件、
    /// 超上限轮转成 .log.1（总量 256KB × 2 份有界）、不写穿数据目录。
    ///
    /// 这些性质决定了它能不能用来取证：「偶发几条不弹通知」只能靠事后翻
    /// logs/notify.log，如果它跟着 --log 一起关着，现场就永远没有证据。
    #[test]
    fn scope_log_is_on_by_default_and_rotates() {
        use super::{sanitize_scope, scope_log_to, SCOPE_LOG_MAX_BYTES};

        let st = temp_state("scopelog");
        std::fs::create_dir_all(&st.data_dir).unwrap();
        // 显式关掉 --log：scope 日志不该受它影响
        set_log_enabled(false);
        st.diag_scope("notify", "notified key=10.0.0.9 pkt=101");
        let path = st.data_dir.join("logs/notify.log");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("notified key=10.0.0.9 pkt=101"),
            "--log 关着也要写：{content}"
        );
        // 一行一条 + 时间戳前缀
        let line = content.lines().next().unwrap();
        let ts = line.split(' ').next().unwrap();
        assert!(ts.parse::<i64>().is_ok(), "行首是 unix 秒：{line}");

        // 换行不能把「一行一条」结构破坏掉（错误串里常带换行符）
        st.diag_scope("notify", "failed err=a\nb\r\nc");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.lines().count() == 2, "换行被压平：{content}");
        assert!(content.contains("err=a b  c"), "{content}");

        // 超上限轮转：当前 → .log.1，最多两份
        let rotated = st.data_dir.join("logs/notify.log.1");
        let big = "x".repeat(super::SCOPE_LOG_MAX_DETAIL_CHARS);
        for _ in 0..1000 {
            st.diag_scope("notify", &big);
            if rotated.exists() {
                break;
            }
        }
        assert!(rotated.exists(), "超过 256KB 要轮转出 .log.1");
        assert!(
            std::fs::metadata(&path).unwrap().len() <= SCOPE_LOG_MAX_BYTES + 4096,
            "轮转后当前文件回到上限之内"
        );
        assert!(
            !st.data_dir.join("logs/notify.log.2").exists(),
            "只保留两份（当前 + 一份旧的）"
        );

        // detail 超长要截断（不能让一条日志吃掉整个文件）
        st.diag_scope("notify", &"y".repeat(4096));
        let last = std::fs::read_to_string(&path).unwrap();
        let last_line = last.lines().last().unwrap();
        assert!(
            last_line.chars().count() <= super::SCOPE_LOG_MAX_DETAIL_CHARS + 32,
            "超长 detail 要截断：{} 字符",
            last_line.chars().count()
        );

        // scope 名不能写穿数据目录
        assert_eq!(sanitize_scope("../../etc/passwd"), "etcpasswd");
        assert_eq!(sanitize_scope(""), "app");
        assert_eq!(sanitize_scope("Notify_Input-1"), "notify_input-1");
        scope_log_to(&st.data_dir, "../x", "escape-attempt");
        assert!(
            st.data_dir.join("logs/x.log").exists(),
            "sanitize 后仍落在 logs/ 里"
        );

        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn config_defaults_keep_screenshot_settings() {
        let c = crate::state::Config::default();
        assert_eq!(c.shot_hotkey, "Alt+A");
        assert!(c.shot_copy_clipboard);
        // 窗口快捷键默认值：关闭=应用内 Ctrl+W，打开=全局 Ctrl+Alt+Z
        assert_eq!(c.close_hotkey, "Ctrl+W");
        assert_eq!(c.open_hotkey, "Ctrl+Alt+Z");
    }

    #[test]
    fn config_persist_roundtrip() {
        let st = temp_state("config");
        std::fs::create_dir_all(&st.data_dir).unwrap();
        st.load_config();
        assert!(
            st.config().nickname.is_empty(),
            "首次运行昵称留空，由设置向导填写"
        );
        assert!(!st.config().download_dir.is_empty(), "下载目录有默认值");
        let mut cfg = st.config();
        cfg.nickname = "测试昵称".into();
        cfg.group = "G1".into();
        cfg.lang = "en".into();
        cfg.shot_hotkey = "Ctrl+Shift+X".into();
        cfg.close_hotkey = "Ctrl+Shift+W".into();
        cfg.open_hotkey = "Ctrl+Shift+Z".into();
        cfg.shot_copy_clipboard = false;
        st.set_config(cfg);
        st.persist_config().unwrap();

        let st2 = AppState::new(st.data_dir.clone());
        st2.load_config();
        assert_eq!(st2.config().nickname, "测试昵称");
        assert_eq!(st2.config().group, "G1");
        assert_eq!(st2.config().lang, "en", "界面语言持久化");
        assert_eq!(st2.config().shot_hotkey, "Ctrl+Shift+X", "截图热键持久化");
        assert_eq!(
            st2.config().close_hotkey,
            "Ctrl+Shift+W",
            "关闭窗口快捷键持久化"
        );
        assert_eq!(
            st2.config().open_hotkey,
            "Ctrl+Shift+Z",
            "打开窗口热键持久化"
        );
        assert!(!st2.config().shot_copy_clipboard, "截图自动复制开关持久化");

        // 空串是「禁用」的有效值（设置页 Esc 清空）：原样落盘，
        // 不能被 serde 默认值顶回 "Ctrl+W" / "Ctrl+Alt+Z"
        let mut cleared = st2.config();
        cleared.shot_hotkey = String::new();
        cleared.close_hotkey = String::new();
        cleared.open_hotkey = String::new();
        st2.set_config(cleared);
        st2.persist_config().unwrap();
        let st4 = AppState::new(st.data_dir.clone());
        st4.load_config();
        assert!(
            st4.config().shot_hotkey.is_empty(),
            "空热键原样持久化（= 不注册全局热键）"
        );
        assert!(
            st4.config().close_hotkey.is_empty(),
            "空关闭快捷键原样持久化（= 禁用）"
        );
        assert!(
            st4.config().open_hotkey.is_empty(),
            "空打开热键原样持久化（= 禁用）"
        );

        // 旧版配置文件没有 lang 字段：回落空串（前端按系统语言探测）
        let path = st.data_dir.join("config.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("lang");
        // 截图字段同理：老配置里没有它们，必须回落默认值（Alt+A / 开启自动复制），
        // 而不是变成空串或关闭 —— 跨版本升级的行为契约
        v.as_object_mut().unwrap().remove("shot_hotkey");
        v.as_object_mut().unwrap().remove("shot_copy_clipboard");
        // 窗口快捷键同理：老配置缺字段必须回落默认（Ctrl+W / Ctrl+Alt+Z）
        v.as_object_mut().unwrap().remove("close_hotkey");
        v.as_object_mut().unwrap().remove("open_hotkey");
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let st3 = AppState::new(st.data_dir.clone());
        st3.load_config();
        assert!(st3.config().lang.is_empty(), "缺失字段回落空串（跟随系统）");
        assert_eq!(st3.config().shot_hotkey, "Alt+A", "缺失字段回落默认热键");
        assert!(st3.config().shot_copy_clipboard, "缺失字段回落默认开启");
        assert_eq!(
            st3.config().close_hotkey,
            "Ctrl+W",
            "缺失字段回落默认关闭快捷键"
        );
        assert_eq!(
            st3.config().open_hotkey,
            "Ctrl+Alt+Z",
            "缺失字段回落默认打开热键"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn seen_dedup() {
        let st = temp_state("seen");
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(st.mark_seen(ip, 1));
        assert!(!st.mark_seen(ip, 1));
        assert!(st.mark_seen(ip, 2));
        assert!(st.mark_seen("127.0.0.2".parse().unwrap(), 1));
    }

    #[test]
    fn seen_dedup_is_atomic_under_concurrent_insert() {
        let st = Arc::new(temp_state("seen-race"));
        let ip: IpAddr = "127.0.0.9".parse().unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(32));
        let handles: Vec<_> = (0..32)
            .map(|_| {
                let st = st.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    st.mark_seen(ip, 77)
                })
            })
            .collect();
        let winners = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|winner| *winner)
            .count();

        assert_eq!(winners, 1, "同一个 (IP, PKT) 只能有一个首次插入者");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn history_append_read_update() {
        let st = temp_state("hist");
        let rec = serde_json::json!({
            "dir": "in", "kind": "file", "text": "hi", "pkt": 100, "ts": 1,
            "files": [{"id": 3, "name": "a.zip", "size": 5, "state": "pending"}]
        });
        st.history.log_record("192.168.1.9:2425", &rec);
        st.history.log_record(
            "192.168.1.9:2425",
            &serde_json::json!({"dir":"out","text":"x","pkt":101,"ts":2}),
        );
        let hist = st.history.read_history("192.168.1.9:2425", 10);
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0]["pkt"], 100);

        st.history
            .update_history_file("192.168.1.9:2425", 100, 3, |f| {
                f["state"] = "done".into();
                f["path"] = "/tmp/a.zip".into();
            });
        let hist = st.history.read_history("192.168.1.9:2425", 10);
        assert_eq!(hist[0]["files"][0]["state"], "done");
        assert_eq!(hist[0]["files"][0]["path"], "/tmp/a.zip");

        // limit 生效：只取最后 1 条
        let hist = st.history.read_history("192.168.1.9:2425", 1);
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["pkt"], 101);

        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn replies_acknowledge_only_sent_receipt_requests() {
        let st = temp_state("replied");
        for (dir, rcpt, queued) in [
            ("in", true, false),
            ("out", false, false),
            ("out", true, true),
            ("out", true, false),
        ] {
            st.history.log_record(
                "peer",
                &serde_json::json!({"dir":dir,"rcpt":rcpt,"queued":queued}),
            );
        }
        st.history.mark_replied_to("peer");
        let h = st.history.read_history("peer", 4);
        assert_eq!(
            h.iter().map(|m| m["read"] == true).collect::<Vec<_>>(),
            [false, false, false, true]
        );
        assert_eq!(h[3]["delivered"], true);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn search_history_matches_text_and_filenames() {
        let st = temp_state("search");
        let a = "10.0.0.1:2425";
        let b = "10.0.0.2:2425";
        st.history.log_record(
            a,
            &serde_json::json!({
                "dir":"in","kind":"text","text":"明天下午开会","pkt":1,"ts":100,
                "peer":{"key":a,"nickname":"老王"}
            }),
        );
        st.history.log_record(
            a,
            &serde_json::json!({
                "dir":"out","kind":"file","text":"","pkt":2,"ts":200,
                "files":[{"id":1,"name":"会议纪要.docx","size":10}],
                "peer":{"key":a,"nickname":"老王"}
            }),
        );
        st.history.log_record(
            b,
            &serde_json::json!({
                "dir":"in","kind":"text","text":"Hello World","pkt":3,"ts":300,
                "peer":{"key":b,"nickname":"Tom"}
            }),
        );

        // 全局搜索：命中正文
        let r = st.history.search_history("开会", None, 50);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["key"], a);
        assert_eq!(r[0]["hit"], "text");
        assert_eq!(r[0]["nickname"], "老王");

        // 命中附件名
        let r = st.history.search_history("纪要", None, 50);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["hit"], "file");
        assert_eq!(r[0]["pkt"], 2);

        // 大小写不敏感
        assert_eq!(st.history.search_history("hello", None, 50).len(), 1);
        assert_eq!(st.history.search_history("HELLO", None, 50).len(), 1);

        // 限定会话
        assert!(st.history.search_history("hello", Some(a), 50).is_empty());
        assert_eq!(st.history.search_history("hello", Some(b), 50).len(), 1);

        // 多条命中按时间倒序 + limit 生效
        let r = st.history.search_history("会", None, 50);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["ts"], 200, "最近的排前面");
        assert_eq!(st.history.search_history("会", None, 1).len(), 1);

        // 空查询不返回结果，避免把整个历史倒出来
        assert!(st.history.search_history("   ", None, 50).is_empty());
        assert!(st.history.search_history("找不到的词", None, 50).is_empty());
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 未开封的封书/密码消息不参与检索：命中行会直接把「信里」的正文印在中栏上。
    #[test]
    fn search_history_hides_unopened_sealed_messages() {
        let st = temp_state("search-sealed");
        let a = "10.0.0.7:2425";
        let peer = serde_json::json!({"key":a,"nickname":"老王"});
        // 未开封封书（无密码）
        st.history.log_record(
            a,
            &serde_json::json!({
                "dir":"in","kind":"file","text":"未拆封的密信正文","pkt":1,"ts":100,
                "secret":true,"locked":false,"unlocked":false,
                "files":[{"id":1,"name":"密件.pdf","size":10}],
                "peer":peer
            }),
        );
        // 未开封密码锁
        st.history.log_record(
            a,
            &serde_json::json!({
                "dir":"in","kind":"text","text":"口令内容","pkt":2,"ts":200,
                "secret":false,"locked":true,"unlocked":false,
                "peer":peer
            }),
        );
        // 已开封的封书：照常可搜
        st.history.log_record(
            a,
            &serde_json::json!({
                "dir":"in","kind":"text","text":"开封后的密信正文","pkt":3,"ts":300,
                "secret":true,"locked":false,"unlocked":true,
                "peer":peer
            }),
        );
        // 自己发出的封书：正文本来就是自己写的
        st.history.log_record(
            a,
            &serde_json::json!({
                "dir":"out","kind":"text","text":"我发出去的封书","pkt":4,"ts":400,
                "secret":true,
                "peer":peer
            }),
        );

        assert!(
            st.history.search_history("未拆封", None, 50).is_empty(),
            "未开封的正文不可搜"
        );
        assert!(
            st.history.search_history("密件", None, 50).is_empty(),
            "未开封的附件名也不可搜"
        );
        assert!(
            st.history.search_history("口令", None, 50).is_empty(),
            "未开封的密码消息不可搜"
        );
        let opened = st.history.search_history("开封后", None, 50);
        assert_eq!(opened.len(), 1, "开封后照常可搜");
        assert_eq!(opened[0]["pkt"], 3);
        // 同一个词：只命中已开封的那条，未开封的仍然不出现
        let sealed_word = st.history.search_history("密信", None, 50);
        assert_eq!(sealed_word.len(), 1);
        assert_eq!(sealed_word[0]["pkt"], 3);
        assert_eq!(
            st.history.search_history("我发出去", None, 50).len(),
            1,
            "出站封书不受影响"
        );
    }

    #[test]
    fn clear_history_removes_records() {
        let st = temp_state("clear");
        st.history.log_record(
            "k:9",
            &serde_json::json!({"dir":"in","pkt":1,"ts":1,"text":"a"}),
        );
        st.history.log_record(
            "k:9",
            &serde_json::json!({"dir":"out","pkt":2,"ts":2,"text":"b"}),
        );
        assert_eq!(st.history.read_history("k:9", 10).len(), 2);
        assert_eq!(st.history.clear_history("k:9"), 2);
        assert!(st.history.read_history("k:9", 10).is_empty());
        // 清空后仍可继续记录新消息
        st.history.log_record(
            "k:9",
            &serde_json::json!({"dir":"in","pkt":3,"ts":3,"text":"c"}),
        );
        assert_eq!(st.history.read_history("k:9", 10).len(), 1);
        // 没有历史的会话：清空是幂等的空操作
        assert_eq!(st.history.clear_history("k:none"), 0);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn delete_contact_hides_and_removes_history() {
        let st = temp_state("del-contact");
        st.history.log_record(
            "10.0.0.9",
            &serde_json::json!({"dir":"in","pkt":1,"ts":1,"text":"a"}),
        );
        st.history.log_record(
            "10.0.0.9",
            &serde_json::json!({"dir":"out","pkt":2,"ts":2,"text":"b"}),
        );
        assert_eq!(visible_sessions(&st).len(), 1);
        assert!(!st.history.is_hidden("10.0.0.9"));

        assert_eq!(
            st.history.delete_contact("10.0.0.9"),
            2,
            "返回被删掉的记录条数"
        );
        assert!(st.history.is_hidden("10.0.0.9"));
        assert!(visible_sessions(&st).is_empty(), "删除后会话不再出现在列表");
        assert!(
            st.history.read_history("10.0.0.9", 10).is_empty(),
            "记录文件已删除"
        );

        // 对方重新发消息：历史重建，但列表仍隐藏（等待 unhide 恢复）
        st.history.log_record(
            "10.0.0.9",
            &serde_json::json!({"dir":"in","pkt":3,"ts":3,"text":"c"}),
        );
        assert!(visible_sessions(&st).is_empty(), "恢复前仍隐藏");

        // 收到对方消息（unhide_contact）后会话重新出现
        assert!(st.history.unhide_contact("10.0.0.9"));
        assert!(
            !st.history.unhide_contact("10.0.0.9"),
            "未隐藏的会话恢复是空操作"
        );
        assert!(!st.history.is_hidden("10.0.0.9"));
        assert_eq!(visible_sessions(&st).len(), 1, "恢复后重新出现在列表");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn hidden_contacts_persist_across_reload() {
        let dir = std::env::temp_dir().join(format!("oim-hidden-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = AppState::new(dir.clone());
        st.history.log_record(
            "192.168.1.5",
            &serde_json::json!({"dir":"in","pkt":1,"ts":1,"text":"a"}),
        );
        st.history.delete_contact("192.168.1.5");
        assert!(st.history.is_hidden("192.168.1.5"));
        drop(st);

        // 重启：hidden_contacts.json 落盘，隐藏集合原样恢复
        let st2 = AppState::new(dir.clone());
        assert!(st2.history.is_hidden("192.168.1.5"));
        assert!(visible_sessions(&st2).is_empty());
        assert!(
            !st2.history.is_hidden("192.168.1.6"),
            "未删除的 key 不受影响"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_record_upsert_dedups_resends() {
        let st = temp_state("resend");
        let rec = serde_json::json!({
            "dir": "in", "kind": "text", "text": "原文", "pkt": 500, "ts": 100,
            "need_read": true, "read": false
        });
        assert!(st.history.upsert_in_record("k:1", &rec), "首次落库");
        assert_eq!(st.history.pending_receipts("k:1", &[500]), vec![500]);
        st.history.mark_in_read("k:1", &[500]);
        assert!(
            st.history.pending_receipts("k:1", &[500]).is_empty(),
            "已读后不再回执"
        );

        // 对端重投：正文带尾注、状态继承已读
        let resend = serde_json::json!({
            "dir": "in", "kind": "text", "text": "原文\n(IPMsg Delayed Send)", "pkt": 500,
            "ts": 999, "need_read": true, "read": true
        });
        assert!(
            !st.history.upsert_in_record("k:1", &resend),
            "重投不算新消息"
        );
        let hist = st.history.read_history("k:1", 50);
        assert_eq!(hist.len(), 1, "重投不追加新记录");
        assert_eq!(hist[0]["ts"], 100, "保留首次收到时间");
        assert!(hist[0]["text"].as_str().unwrap().contains("Delayed Send"));
        assert!(
            st.history.pending_receipts("k:1", &[500]).is_empty(),
            "重投不再回执"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn exact_payload_identity_duplicate_does_not_rewrite_persisted_state() {
        let st = temp_state("payload-id-duplicate");
        let first = serde_json::json!({
            "dir": "in", "kind": "file", "text": "same", "pkt": 501, "ts": 100,
            "payload_id": "sha256:abc", "read": true, "unlocked": true,
            "files": [{"id": 7, "state": "done", "path": "/kept/file.png"}]
        });
        assert!(st.history.upsert_in_record("k:payload", &first));
        let before = std::fs::read(st.history.log_path("k:payload")).unwrap();

        let retry = serde_json::json!({
            "dir": "in", "kind": "file", "text": "same", "pkt": 501, "ts": 999,
            "payload_id": "sha256:abc", "read": false, "unlocked": false,
            "files": [{"id": 7, "state": "downloading"}]
        });
        assert!(!st.history.upsert_in_record("k:payload", &retry));

        assert_eq!(
            std::fs::read(st.history.log_path("k:payload")).unwrap(),
            before
        );
        assert_eq!(
            st.history.find_in_record("k:payload", 501).unwrap()["read"],
            true
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn inbound_history_outcomes_survive_restart_and_distinguish_conflicts() {
        let dir =
            std::env::temp_dir().join(format!("oim-state-outcome-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = AppState::new(dir.clone());
        let original = serde_json::json!({
            "dir": "in", "kind": "text", "text": "one", "pkt": 700, "ts": 1,
            "payload_id": "sha256:one", "read": true, "locked": false, "unlocked": true
        });
        assert_eq!(
            first
                .history
                .upsert_in_record_fallible("10.0.0.7", &original)
                .unwrap(),
            InRecordOutcome::Inserted
        );
        drop(first);

        let restarted = AppState::new(dir.clone());
        let duplicate = serde_json::json!({
            "dir": "in", "kind": "text", "text": "one", "pkt": 700, "ts": 999,
            "payload_id": "sha256:one", "read": false, "locked": true, "unlocked": false
        });
        assert_eq!(
            restarted
                .history
                .upsert_in_record_fallible("10.0.0.7", &duplicate)
                .unwrap(),
            InRecordOutcome::Duplicate
        );
        assert_eq!(
            restarted.history.find_in_record("10.0.0.7", 700).unwrap()["read"],
            true
        );

        let conflict = serde_json::json!({
            "dir": "in", "kind": "text", "text": "two", "pkt": 700, "ts": 2,
            "payload_id": "sha256:two", "read": false, "locked": true, "unlocked": false
        });
        assert_eq!(
            restarted
                .history
                .upsert_in_record_fallible("10.0.0.7", &conflict)
                .unwrap(),
            InRecordOutcome::ReplacedConflict
        );
        let stored = restarted.history.find_in_record("10.0.0.7", 700).unwrap();
        assert_eq!(stored["text"], "two");
        assert_eq!(stored["ts"], 2);
        assert_eq!(stored["read"], false);
        assert_eq!(stored["locked"], true);
        assert_eq!(stored["unlocked"], false);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fallible_history_apis_report_invalid_directory_path() {
        let dir = std::env::temp_dir().join(format!(
            "oim-state-invalid-history-dir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::write(&dir, b"not a directory").unwrap();
        let st = AppState::new(dir.clone());
        let record = serde_json::json!({
            "dir": "in", "pkt": 1, "payload_id": "sha256:x"
        });

        assert!(st.history.log_record_fallible("10.0.0.1", &record).is_err());
        assert!(st
            .history
            .upsert_in_record_fallible("10.0.0.1", &record)
            .is_err());
        std::fs::remove_file(dir).unwrap();
    }

    /// 会话摘要未读统计：in 且 read=false 计数；out 记录、已读记录不计；
    /// 无 read 字段的旧记录按未读处理（与前端 !m.read 语义一致）。
    #[test]
    fn session_summary_counts_unread_in_records() {
        let st = temp_state("sesssum");
        let rec = |pkt: u32, ts: u64, read: bool| {
            serde_json::json!({
                "dir": "in", "kind": "text", "pkt": pkt, "ts": ts, "read": read,
                "peer": {"key": "10.0.0.9", "nickname": "阿九", "host": "h9"}
            })
        };
        st.history.log_record("10.0.0.9", &rec(1, 100, false));
        st.history.log_record("10.0.0.9", &rec(2, 200, false));
        st.history.log_record("10.0.0.9", &rec(3, 300, true)); // 已读：不计
        st.history.log_record(
            "10.0.0.9",
            &serde_json::json!({
                "dir": "out", "kind": "text", "pkt": 9, "ts": 400, "read": false,
                "peer": {"key": "10.0.0.9", "nickname": "阿九", "host": "h9"}
            }),
        );
        // 旧版记录没有 read 字段：视为未读
        st.history.log_record(
            "10.0.0.9",
            &serde_json::json!({
                "dir": "in", "kind": "text", "pkt": 4, "ts": 250,
                "peer": {"key": "10.0.0.9", "nickname": "阿九", "host": "h9"}
            }),
        );
        let sess = st
            .history
            .list_sessions()
            .into_iter()
            .find(|s| s.key == "10.0.0.9")
            .expect("会话摘要存在");
        assert_eq!(sess.unread, 3, "入站未读 3 条（1、2、4），已读与出站不计");
        assert_eq!(sess.unread_ts, 250, "未读时间戳取最新未读记录的 ts");
        assert_eq!(sess.last_ts, 400, "last_ts 仍取全部记录最大 ts");

        // 标记已读后摘要回落
        st.history.mark_in_read("10.0.0.9", &[2, 4]);
        let sess = st
            .history
            .list_sessions()
            .into_iter()
            .find(|s| s.key == "10.0.0.9")
            .expect("会话摘要存在");
        assert_eq!(sess.unread, 1, "标记已读后仅剩包号 1 未读");
        assert_eq!(sess.unread_ts, 100);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn compact_histories_repairs_old_logs() {
        let st = temp_state("compact");
        std::fs::create_dir_all(st.history.logs_dir()).unwrap();
        let path = st.history.logs_dir().join("k_1.jsonl");
        // 旧版本遗留：同包号 3 份副本 + 一行交错坏行 + 一条正常出站记录
        let body = concat!(
            r#"{"dir":"in","pkt":7,"ts":1,"text":"a","read":true,"need_read":true}"#,
            "\n",
            r#"{"dir":"in","pkt":7,"ts":2,"text":"a+","read":false,"need_read":true}"#,
            "\n",
            r#"{"dir":"in","pkt":"#,
            "\n",
            r#"{"dir":"in","pkt":7,"ts":3,"text":"a++","read":false,"need_read":true}"#,
            "\n",
            r#"{"dir":"out","pkt":8,"ts":4,"text":"b"}"#,
            "\n",
        );
        std::fs::write(&path, body).unwrap();
        let (merged, dropped) = st.history.compact_histories();
        assert_eq!((merged, dropped), (2, 1));
        let hist = st.history.read_history("k:1", 50);
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0]["ts"], 1, "保留首次时间戳");
        assert_eq!(hist[0]["text"], "a++", "内容取最新一份");
        assert_eq!(hist[0]["read"], true, "已读状态不被重投覆盖");
        assert_eq!(hist[1]["pkt"], 8);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn pending_delivery_budget_survives_restart_and_plaintext_is_rejected() {
        let st = temp_state("pending-budget");
        let key = "10.0.0.9";
        st.outbox.enqueue_pending(PendingOut {
            key: key.into(),
            pkt: 99,
            text: "private".into(),
            ts: 1,
            paths: vec![],
            secret: false,
            password: false,
            entries: vec![],
            require_encryption: true,
            attempts: 0,
            last_sent: 0,
        });
        assert!(!st.outbox.claim_pending(key, 99, 100, false));
        for i in 0..=crate::net::RETRY_MAX {
            let now = 100 + u64::from(i) * crate::net::RETRY_INTERVAL_SECS;
            assert!(st.outbox.claim_pending(key, 99, now, true));
            assert!(
                !st.outbox.claim_pending(key, 99, now, true),
                "concurrent announcements share the same budget"
            );
            st.outbox.load_pending();
        }
        assert!(!st.outbox.claim_pending(key, 99, 1000, true));
        st.outbox.load_pending();
        assert!(!st.outbox.claim_pending(key, 99, 2000, true));
        assert_eq!(
            st.outbox.pending_for(key).len(),
            1,
            "exhaustion retains the unsent record"
        );
        assert!(
            st.outbox.ack_pending(key, 99),
            "only a real acknowledgement removes the record"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn online_delivery_budget_is_preserved_when_demoted_to_pending() {
        let st = temp_state("demote-budget");
        let key = "10.0.0.9";
        st.outbox.enqueue_retry(RetryOut {
            key: key.into(),
            pkt: 100,
            text: "private".into(),
            paths: vec![],
            entries: vec![],
            require_encryption: true,
            secret: true,
            password: false,
            ts: 1,
            attempts: 0,
        });
        assert!(!st.outbox.claim_retry(key, 100, 100, false));
        assert!(st.outbox.claim_retry(key, 100, 100, true));
        assert!(!st.outbox.claim_retry(key, 100, 100, true));
        st.outbox.demote_retry_to_pending(key);
        st.outbox.load_pending();
        let pending = st.outbox.pending_for(key).pop().unwrap();
        assert!(pending.require_encryption && pending.secret);
        assert_eq!(
            pending.attempts, 2,
            "initial delivery and retry both count toward the lifetime limit"
        );
        assert_eq!(pending.last_sent, 100);
        assert!(st.outbox.retry_for(key).is_empty());
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn pending_out_queue_roundtrip_and_ack() {
        let st = temp_state("pending");
        // 离线人发消息：入队并持久化
        assert!(st.outbox.enqueue_pending(PendingOut {
            require_encryption: false,
            attempts: 0,
            last_sent: 0,
            entries: vec![],
            key: "10.0.0.9".into(),
            pkt: 777,
            text: "等你上线".into(),
            ts: 100,
            paths: vec!["/tmp/a.zip".into(), "/tmp/docs".into()],
            secret: true,
            password: false,
        }));
        let list = st.outbox.pending_for("10.0.0.9");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].pkt, 777);
        assert_eq!(
            list[0].paths,
            vec!["/tmp/a.zip", "/tmp/docs"],
            "附件路径随队列持久化"
        );
        assert!(st.outbox.pending_for("10.0.0.8").is_empty());

        // 重启（新实例读同一数据目录）后队列仍在
        let st2 = AppState::new(st.data_dir.clone());
        st2.outbox.load_pending();
        let list2 = st2.outbox.pending_for("10.0.0.9");
        assert_eq!(list2.len(), 1, "重启不丢待投递");
        assert_eq!(list2[0].text, "等你上线");
        assert_eq!(list2[0].paths.len(), 2, "重启后附件路径仍在");
        assert!(list2[0].secret, "重启后封书标志仍在");

        // 收到 RECVMSG 确认后出队
        assert!(st2.outbox.ack_pending("10.0.0.9", 777));
        assert!(st2.outbox.pending_for("10.0.0.9").is_empty());
        let st3 = AppState::new(st.data_dir.clone());
        st3.outbox.load_pending();
        assert!(
            st3.outbox.pending_for("10.0.0.9").is_empty(),
            "确认后持久化移除"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn pending_out_legacy_format_without_paths_loads() {
        let st = temp_state("pending-legacy");
        // 旧版队列 JSON 没有 paths 字段：必须能兼容加载（serde default 补空）
        std::fs::create_dir_all(&st.data_dir).unwrap();
        std::fs::write(
            st.outbox.pending_path(),
            r#"{"10.0.0.9":[{"key":"10.0.0.9","pkt":1,"text":"旧版","ts":1}]}"#,
        )
        .unwrap();
        st.outbox.load_pending();
        let list = st.outbox.pending_for("10.0.0.9");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].pkt, 1);
        assert!(list[0].paths.is_empty(), "旧记录无附件字段，补空");
        assert_eq!(list[0].attempts, crate::net::RETRY_MAX + 1);
        assert!(
            !st.outbox.claim_pending("10.0.0.9", 1, now_secs(), true),
            "legacy backlog must not be replayed on upgrade"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn pending_out_can_drop_all_for_key() {
        let st = temp_state("pending-drop");
        for pkt in [1u32, 2, 3] {
            st.outbox.enqueue_pending(PendingOut {
                require_encryption: false,
                attempts: 0,
                last_sent: 0,
                entries: vec![],
                key: "10.0.0.9".into(),
                pkt,
                text: "x".into(),
                ts: 1,
                paths: vec![],
                secret: false,
                password: false,
            });
        }
        let taken = st.outbox.take_pending("10.0.0.9");
        assert_eq!(taken.len(), 3);
        assert!(st.outbox.pending_for("10.0.0.9").is_empty(), "取出后即清空");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn session_summary_keeps_broadcast_mailbox_identity_free() {
        let st = temp_state("sessions-ip");
        std::fs::create_dir_all(&st.history.logs_dir()).unwrap();
        // 广播伪会话：会话 key 是 255.255.255.255，真实发送方只能靠快照给
        st.history.log_record(
            "255.255.255.255",
            &serde_json::json!({
                "dir": "in", "pkt": 7, "ts": 200, "text": "Hello", "broadcast": true,
                "peer": {"key": "255.255.255.255", "ip": "192.168.2.115",
                         "nickname": "ubuntu", "host": "john-VMware-Virtual-Platform"}
            }),
        );
        // 旧记录（本次修复前落库）没有 peer.ip：退化为会话 key，老会话不因此丢 IP
        st.history.log_record(
            "10.0.0.5",
            &serde_json::json!({
                "dir": "in", "pkt": 8, "ts": 100, "text": "old",
                "peer": {"key": "10.0.0.5", "nickname": "小王", "host": "pc-wang"}
            }),
        );
        let by_key: std::collections::HashMap<_, _> = st
            .history
            .list_sessions()
            .into_iter()
            .map(|s| (s.key.clone(), s))
            .collect();
        // 广播信箱是全网络共用的一个条目：名字固定叫「广播」，不挂任何发送方身份
        let broadcast = &by_key[super::BROADCAST_SESSION_KEY];
        assert!(broadcast.pinned, "广播信箱置顶常驻");
        assert_eq!(broadcast.nickname, "", "不随最新一条广播改名换姓");
        assert_eq!(broadcast.host, "");
        assert_eq!(broadcast.ip, "");
        assert_eq!(broadcast.last_ts, 200, "但时间/未读仍随广播刷新");
        // 发送方身份改由记录快照承担（界面按每条消息显示）
        let rec = st
            .history
            .find_history_pkt(super::BROADCAST_SESSION_KEY, 7)
            .expect("广播记录");
        assert_eq!(rec["peer"]["ip"].as_str(), Some("192.168.2.115"));
        assert_eq!(rec["peer"]["nickname"].as_str(), Some("ubuntu"));
        // 普通会话照旧带上自己的 IP（旧记录没有快照则退化为会话 key）
        assert_eq!(by_key["10.0.0.5"].ip, "10.0.0.5");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn list_sessions_returns_history_chats() {
        let st = temp_state("sessions");
        std::fs::create_dir_all(&st.history.logs_dir()).unwrap();
        // 两个会话：一个在线时会话（peer 快照完整），一个只靠文件名兜底
        let a = "10.0.0.5";
        let b = "192.168.1.8";
        st.history.log_record(
            a,
            &serde_json::json!({
                "dir": "in", "pkt": 1, "ts": 100, "text": "hi",
                "peer": {"key": a, "nickname": "小王", "host": "pc-wang", "group": "财务"}
            }),
        );
        st.history.log_record(
            b,
            &serde_json::json!({
                "dir": "out", "pkt": 2, "ts": 300, "text": "yo"
            }),
        );
        let list = st.history.list_sessions();
        // 广播信箱是常驻条目（pinned），不计入"有历史的会话"
        let chats: Vec<_> = list.iter().filter(|s| !s.pinned).collect();
        assert_eq!(chats.len(), 2, "两个有历史的会话都列出");
        let by_key: std::collections::HashMap<_, _> =
            list.iter().map(|s| (s.key.as_str(), s)).collect();
        assert_eq!(by_key[a].nickname, "小王");
        assert_eq!(by_key[a].group, "财务");
        assert_eq!(by_key[a].last_ts, 100);
        assert_eq!(
            by_key[b].last_ts, 300,
            "无 peer 快照时按文件名校出 key，时间取最大"
        );
        assert_eq!(by_key[b].key, b);
        // 置顶的广播信箱在最前，其余按最近时间倒序
        assert_eq!(list[0].key, super::BROADCAST_SESSION_KEY);
        assert_eq!(chats[0].key, b);
        // 无历史时也常驻广播信箱（否则没有发广播的入口），且再无别的会话
        let st2 = temp_state("sessions2");
        let list2 = st2.history.list_sessions();
        assert_eq!(list2.len(), 1);
        assert_eq!(list2[0].key, super::BROADCAST_SESSION_KEY);
        assert!(list2[0].pinned, "广播信箱置顶");
        assert_eq!(list2[0].last_ts, 0, "无历史时时间为 0，排在最前但不冒泡");
        let _ = std::fs::remove_dir_all(&st.data_dir);
        let _ = std::fs::remove_dir_all(&st2.data_dir);
    }

    #[test]
    fn list_sessions_skips_legacy_ip_port_files() {
        let st = temp_state("sessions-legacy");
        std::fs::create_dir_all(&st.history.logs_dir()).unwrap();
        // 迁移遗漏的旧命名文件（防御性跳过，不当作两个会话）
        std::fs::write(st.history.logs_dir().join("10.0.0.6_2425.jsonl"), "{}\n").unwrap();
        let list = st.history.list_sessions();
        assert_eq!(list.len(), 1, "旧命名文件不当会话，只剩常驻的广播信箱");
        assert_eq!(list[0].key, super::BROADCAST_SESSION_KEY);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn peer_upsert_merges_same_ip_across_ports() {
        let st = temp_state("peers");
        // 同一主机先从固定端口 :2425 上线；NAT 改写/套接字重绑后，
        // 后续广播可能来自任意临时端口 —— 必须识别为同一个用户
        assert!(st.peers.upsert_peer(PeerInfo {
            key: "10.0.0.3:2425".into(),
            ip: "10.0.0.3".into(),
            port: 2425,
            nickname: "老王".into(),
            group: "财务".into(),
            host: "pc-wang".into(),
            user: "wang".into(),
            last_seen: 0,
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: false,
        }));
        let t0 = now_secs();
        assert!(!st.peers.upsert_peer(PeerInfo {
            key: "10.0.0.3:50000".into(),
            ip: "10.0.0.3".into(),
            port: 50000,
            nickname: String::new(),
            group: String::new(),
            host: String::new(),
            user: String::new(),
            // last_seen 由 upsert 统一盖为当前时间，注入值会被覆盖
            last_seen: 5,
            absence: false,
            absence_text: None,
            vs: None,
            encrypt_announced: false,
        }));
        let peers = st.peers.snapshot();
        assert_eq!(peers.len(), 1, "同 IP 不同源端口只允许一条记录");
        let p = peers.iter().find(|p| p.key == "10.0.0.3").unwrap();
        assert_eq!(p.nickname, "老王", "新报文字段为空时保留既有昵称");
        assert_eq!(p.group, "财务");
        assert_eq!(p.port, 50000, "端口随最新报文更新，否则回包发往失效地址");
        assert!(p.last_seen >= t0, "活跃时间随最新报文刷新");
        drop(peers);
        assert!(st.peers.prune_stale_peers(u64::MAX).is_empty());
        // 手动回拨时间戳，模拟长时间未刷新
        st.peers.with_peer("10.0.0.3", |p| p.last_seen = 1);
        assert_eq!(st.peers.prune_stale_peers(60).len(), 1);
        assert!(st.peers.is_empty());
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn legacy_history_files_migrate_to_ip_keys() {
        let st = temp_state("migrate");
        std::fs::create_dir_all(&st.history.logs_dir()).unwrap();
        // 旧版会话文件以 `ip_端口.jsonl` 命名，记录内 peer.key 也是 ip:port
        let legacy = st.history.logs_dir().join("10.0.0.3_2425.jsonl");
        let body = concat!(
            r#"{"dir":"in","pkt":1,"ts":1,"text":"hi","peer":{"key":"10.0.0.3:2425","nickname":"老王"}}"#,
            "\n",
            r#"{"dir":"out","pkt":2,"ts":2,"text":"yo","peer":{"key":"10.0.0.3:2425","nickname":"老王"}}"#,
            "\n",
        );
        std::fs::write(&legacy, body).unwrap();
        // 无关文件不受影响；目标已存在时不吞掉旧文件
        std::fs::write(st.history.logs_dir().join("notes.jsonl"), "{}\n").unwrap();
        std::fs::write(st.history.logs_dir().join("10.0.0.9.jsonl"), "{}\n").unwrap();
        std::fs::write(st.history.logs_dir().join("10.0.0.9_2425.jsonl"), "{}\n").unwrap();

        let n = st.history.migrate_legacy_history_keys();
        assert_eq!(n, 1);
        assert!(!legacy.exists(), "旧命名文件应已迁移");
        let hist = st.history.read_history("10.0.0.3", 50);
        assert_eq!(hist.len(), 2, "迁移后按 IP 键可读到全部历史");
        assert_eq!(
            hist[0]["peer"]["key"], "10.0.0.3",
            "记录内快照的会话键同步归一化，搜索跳转才找得到会话"
        );
        assert_eq!(hist[0]["peer"]["nickname"], "老王", "其余字段原样保留");
        assert!(
            st.history.logs_dir().join("notes.jsonl").exists(),
            "非会话命名不受影响"
        );
        assert!(st.history.logs_dir().join("10.0.0.9.jsonl").exists());
        assert!(
            st.history.logs_dir().join("10.0.0.9_2425.jsonl").exists(),
            "目标已存在时保留旧文件，不做有损合并"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn peer_key_cache_persists_across_reload() {
        use crate::crypto::KeyPair;
        use rsa::traits::PublicKeyParts;
        let st = temp_state("pcrypt");
        let kp = KeyPair::generate().unwrap();
        st.trust
            .remember_peer_key("10.0.0.9", 0x40100004, &kp.public_key())
            .unwrap();
        assert!(st.trust.peer_pubkey("10.0.0.9").is_some());
        assert_eq!(st.trust.peer_capa("10.0.0.9") & 0x40100004, 0x40100004);
        // 未缓存的对端：公钥 None、能力位 0
        assert!(st.trust.peer_pubkey("10.0.0.99").is_none());
        assert_eq!(st.trust.peer_capa("10.0.0.99"), 0);

        // 新建同目录实例模拟重启
        let st2 = AppState::new(st.data_dir.clone());
        st2.trust.load_peer_keys();
        assert!(
            st2.trust.peer_pubkey("10.0.0.9").is_some(),
            "重启后密钥仍在"
        );
        assert_eq!(
            st2.trust.peer_pubkey("10.0.0.9").unwrap().n().to_bytes_be(),
            kp.public_key().n().to_bytes_be()
        );
        assert_eq!(
            st2.trust.peer_capa("10.0.0.9"),
            0x40100004,
            "能力位随密钥一起恢复"
        );

        // 明文标记是内存态，不跨实例
        st.trust.mark_peer_plain("10.0.0.8");
        assert!(st.trust.peer_marked_plain("10.0.0.8"));
        assert!(!st.trust.peer_marked_plain("10.0.0.9"));
        assert!(!st2.trust.peer_marked_plain("10.0.0.8"), "明文标记不持久化");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn concurrent_verified_tofu_commits_choose_one_key_without_overwrite() {
        use std::sync::Barrier;

        let st = Arc::new(temp_state("concurrent-verified-tofu"));
        let first = KeyPair::generate().unwrap().public_key();
        let second = KeyPair::generate().unwrap().public_key();
        let barrier = Arc::new(Barrier::new(3));

        let spawn_commit = |public: RsaPublicKey, capa| {
            let st = st.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let decision = st
                    .trust
                    .commit_verified_peer_key("10.0.0.77", capa, &public)
                    .unwrap();
                (decision, public)
            })
        };
        let a = spawn_commit(first, 0x11);
        let b = spawn_commit(second, 0x22);
        barrier.wait();

        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(
            results
                .iter()
                .filter(|(decision, _)| *decision == VerifiedPeerKeyDecision::TofuStored)
                .count(),
            1,
            "empty-cache TOFU race must have exactly one winner"
        );
        assert_eq!(
            results
                .iter()
                .filter(|(decision, _)| *decision == VerifiedPeerKeyDecision::Mismatch)
                .count(),
            1,
            "the losing verified key must be rejected rather than overwrite the winner"
        );
        let winner = results
            .iter()
            .find(|(decision, _)| *decision == VerifiedPeerKeyDecision::TofuStored)
            .unwrap();
        assert_eq!(st.trust.peer_pubkey("10.0.0.77"), Some(winner.1.clone()));
        assert_eq!(
            st.trust.peer_capa("10.0.0.77"),
            if winner.1 == results[0].1 { 0x11 } else { 0x22 },
            "stored capability must belong to the winning key"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn concurrent_verified_tofu_for_different_ips_persists_both() {
        use std::sync::Barrier;

        let st = Arc::new(temp_state("concurrent-verified-tofu-different-ips"));
        let first = KeyPair::generate().unwrap().public_key();
        let second = KeyPair::generate().unwrap().public_key();
        let barrier = Arc::new(Barrier::new(3));

        let spawn_commit = |ip: &'static str, public: RsaPublicKey, capa| {
            let st = st.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                st.trust
                    .commit_verified_peer_key(ip, capa, &public)
                    .unwrap()
            })
        };
        let a = spawn_commit("10.0.0.71", first.clone(), 0x11);
        let b = spawn_commit("10.0.0.72", second.clone(), 0x22);
        barrier.wait();

        assert_eq!(a.join().unwrap(), VerifiedPeerKeyDecision::TofuStored);
        assert_eq!(b.join().unwrap(), VerifiedPeerKeyDecision::TofuStored);
        let reloaded = AppState::new(st.data_dir.clone());
        reloaded.trust.load_peer_keys();
        assert_eq!(reloaded.trust.peer_pubkey("10.0.0.71"), Some(first));
        assert_eq!(reloaded.trust.peer_capa("10.0.0.71"), 0x11);
        assert_eq!(reloaded.trust.peer_pubkey("10.0.0.72"), Some(second));
        assert_eq!(reloaded.trust.peer_capa("10.0.0.72"), 0x22);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn failed_current_capability_persistence_keeps_old_memory_state() {
        let st = temp_state("failed-current-capability-persistence");
        let key = KeyPair::generate().unwrap().public_key();
        st.trust.remember_peer_key("10.0.0.73", 0x11, &key).unwrap();
        std::fs::remove_file(st.trust.peer_keys_path()).unwrap();
        std::fs::create_dir(st.trust.peer_keys_path()).unwrap();

        assert!(st
            .trust
            .commit_verified_peer_key("10.0.0.73", 0x22, &key)
            .is_err());
        assert_eq!(st.trust.peer_pubkey("10.0.0.73"), Some(key));
        assert_eq!(
            st.trust.peer_capa("10.0.0.73"),
            0x11,
            "failed persistence must not publish the proposed capability"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn current_with_unchanged_capability_skips_persistence_write() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let st = temp_state("current-noop-skips-persistence");
        let key = KeyPair::generate().unwrap().public_key();
        st.trust.remember_peer_key("10.0.0.79", 0x11, &key).unwrap();
        let writes = Arc::new(AtomicUsize::new(0));
        st.trust
            .peer_key_persistence_test_hooks
            .lock()
            .unwrap()
            .write_count = Some(writes.clone());

        assert_eq!(
            st.trust
                .commit_verified_peer_key("10.0.0.79", 0x11, &key)
                .unwrap(),
            VerifiedPeerKeyDecision::Current
        );
        assert_eq!(writes.load(Ordering::SeqCst), 0);

        assert_eq!(
            st.trust
                .commit_verified_peer_key("10.0.0.79", 0x22, &key)
                .unwrap(),
            VerifiedPeerKeyDecision::Current
        );
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert_eq!(st.trust.peer_capa("10.0.0.79"), 0x22);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn replacement_failure_preserves_canonical_file_and_memory_trust() {
        let st = temp_state("replacement-failure-preserves-canonical");
        let key = KeyPair::generate().unwrap().public_key();
        st.trust.remember_peer_key("10.0.0.80", 0x11, &key).unwrap();
        let canonical_before = std::fs::read(st.trust.peer_keys_path()).unwrap();
        st.trust
            .peer_key_persistence_test_hooks
            .lock()
            .unwrap()
            .fail_replace = true;

        assert!(st
            .trust
            .commit_verified_peer_key("10.0.0.80", 0x22, &key)
            .is_err());
        assert_eq!(
            std::fs::read(st.trust.peer_keys_path()).unwrap(),
            canonical_before
        );
        assert_eq!(st.trust.peer_pubkey("10.0.0.80"), Some(key));
        assert_eq!(st.trust.peer_capa("10.0.0.80"), 0x11);
        assert!(std::fs::read_dir(&st.data_dir).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".peer_keys.json.")));
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[cfg(unix)]
    #[test]
    fn parent_directory_sync_failure_publishes_committed_state_and_marks_poisoned() {
        let st = temp_state("parent-sync-failure");
        let key = KeyPair::generate().unwrap().public_key();
        st.trust.remember_peer_key("10.0.0.81", 0x11, &key).unwrap();
        st.trust
            .peer_key_persistence_test_hooks
            .lock()
            .unwrap()
            .fail_parent_sync = true;

        assert!(st
            .trust
            .commit_verified_peer_key("10.0.0.81", 0x22, &key)
            .is_err());
        assert_eq!(st.trust.peer_pubkey("10.0.0.81"), Some(key.clone()));
        assert_eq!(
            st.trust.peer_capa("10.0.0.81"),
            0x22,
            "rename committed proposed state, so memory must match canonical despite Err"
        );
        assert!(st.trust.peer_key_durability_indeterminate_for_test());
        let reloaded = AppState::new(st.data_dir.clone());
        reloaded.trust.load_peer_keys();
        assert_eq!(reloaded.trust.peer_pubkey("10.0.0.81"), Some(key));
        assert_eq!(reloaded.trust.peer_capa("10.0.0.81"), 0x22);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[cfg(unix)]
    #[test]
    fn poisoned_store_blocks_changes_until_repair_then_recovers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let st = temp_state("poisoned-store-recovery");
        let key = KeyPair::generate().unwrap().public_key();
        st.trust.remember_peer_key("10.0.0.84", 0x11, &key).unwrap();
        let writes = Arc::new(AtomicUsize::new(0));
        {
            let mut hooks = st.trust.peer_key_persistence_test_hooks.lock().unwrap();
            hooks.write_count = Some(writes.clone());
            hooks.fail_parent_sync = true;
        }

        assert!(st
            .trust
            .commit_verified_peer_key("10.0.0.84", 0x22, &key)
            .is_err());
        assert_eq!(st.trust.peer_capa("10.0.0.84"), 0x22);
        assert!(st.trust.peer_key_durability_indeterminate_for_test());

        assert!(st
            .trust
            .commit_verified_peer_key("10.0.0.84", 0x33, &key)
            .is_err());
        assert_eq!(
            st.trust.peer_capa("10.0.0.84"),
            0x22,
            "failed poison repair must block the requested new capability"
        );
        assert!(st.trust.peer_key_durability_indeterminate_for_test());

        st.trust
            .peer_key_persistence_test_hooks
            .lock()
            .unwrap()
            .fail_parent_sync = false;
        assert_eq!(
            st.trust
                .commit_verified_peer_key("10.0.0.84", 0x33, &key)
                .unwrap(),
            VerifiedPeerKeyDecision::Current
        );
        assert_eq!(st.trust.peer_capa("10.0.0.84"), 0x33);
        assert!(!st.trust.peer_key_durability_indeterminate_for_test());
        assert_eq!(
            writes.load(Ordering::SeqCst),
            4,
            "initial indeterminate write, failed repair, successful repair, then new change"
        );
        let reloaded = AppState::new(st.data_dir.clone());
        reloaded.trust.load_peer_keys();
        assert_eq!(reloaded.trust.peer_capa("10.0.0.84"), 0x33);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn peer_key_transaction_lock_blocks_stale_writer_before_replace() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Barrier};
        use std::time::Duration;

        let st = Arc::new(temp_state("transaction-lock-before-replace"));
        let first = KeyPair::generate().unwrap().public_key();
        let second = KeyPair::generate().unwrap().public_key();
        let reached_replace = Arc::new(Barrier::new(2));
        let release_replace = Arc::new(Barrier::new(2));
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let reached_in_hook = reached_replace.clone();
        let release_in_hook = release_replace.clone();
        let calls_in_hook = hook_calls.clone();
        st.trust
            .peer_key_persistence_test_hooks
            .lock()
            .unwrap()
            .before_replace = Some(Arc::new(move || {
            if calls_in_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                reached_in_hook.wait();
                release_in_hook.wait();
            }
        }));

        let (done_tx, done_rx) = mpsc::channel();
        let first_state = st.clone();
        let first_done = done_tx.clone();
        let first_thread = std::thread::spawn(move || {
            let result = first_state
                .trust
                .commit_verified_peer_key("10.0.0.82", 0x82, &first);
            first_done.send(result).unwrap();
        });
        reached_replace.wait();

        let second_state = st.clone();
        let second_thread = std::thread::spawn(move || {
            let result = second_state
                .trust
                .commit_verified_peer_key("10.0.0.83", 0x83, &second);
            done_tx.send(result).unwrap();
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "second writer must remain blocked while the first proposed snapshot awaits replace"
        );
        release_replace.wait();

        for _ in 0..2 {
            assert_eq!(
                done_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap(),
                VerifiedPeerKeyDecision::TofuStored
            );
        }
        first_thread.join().unwrap();
        second_thread.join().unwrap();
        assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
        let reloaded = AppState::new(st.data_dir.clone());
        reloaded.trust.load_peer_keys();
        assert!(reloaded.trust.peer_pubkey("10.0.0.82").is_some());
        assert!(reloaded.trust.peer_pubkey("10.0.0.83").is_some());
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn failed_tofu_persistence_returns_error_without_publishing_memory_state() {
        let st = temp_state("failed-tofu-persistence");
        let key = KeyPair::generate().unwrap().public_key();
        std::fs::create_dir_all(&st.data_dir).unwrap();
        std::fs::create_dir(st.trust.peer_keys_path()).unwrap();

        assert!(st
            .trust
            .commit_verified_peer_key("10.0.0.76", 0x66, &key)
            .is_err());
        assert!(st.trust.peer_pubkey("10.0.0.76").is_none());
        assert_eq!(st.trust.peer_capa("10.0.0.76"), 0);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn remember_and_forget_transactions_reload_exactly_the_published_cache() {
        let st = temp_state("remember-forget-transaction-reload");
        let kept = KeyPair::generate().unwrap().public_key();
        let removed = KeyPair::generate().unwrap().public_key();
        st.trust
            .remember_peer_key("10.0.0.74", 0x44, &kept)
            .unwrap();
        st.trust
            .remember_peer_key("10.0.0.75", 0x55, &removed)
            .unwrap();
        st.trust.forget_peer_key("10.0.0.75").unwrap();

        let reloaded = AppState::new(st.data_dir.clone());
        reloaded.trust.load_peer_keys();
        assert_eq!(st.trust.peer_pubkey("10.0.0.74"), Some(kept.clone()));
        assert_eq!(reloaded.trust.peer_pubkey("10.0.0.74"), Some(kept));
        assert_eq!(reloaded.trust.peer_capa("10.0.0.74"), 0x44);
        assert!(st.trust.peer_pubkey("10.0.0.75").is_none());
        assert!(reloaded.trust.peer_pubkey("10.0.0.75").is_none());
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn verified_stale_current_commit_accepts_previous_without_rollback() {
        let st = temp_state("verified-stale-current");
        let formerly_current = KeyPair::generate().unwrap().public_key();
        let rotated_current = KeyPair::generate().unwrap().public_key();
        st.trust
            .remember_peer_key("10.0.0.78", 0x11, &formerly_current)
            .unwrap();

        let verified_snapshot = st.trust.peer_pubkeys("10.0.0.78");
        assert_eq!(verified_snapshot, vec![formerly_current.clone()]);
        st.trust
            .remember_peer_key("10.0.0.78", 0x22, &rotated_current)
            .unwrap();

        assert_eq!(
            st.trust
                .commit_verified_peer_key("10.0.0.78", 0x33, &verified_snapshot[0])
                .unwrap(),
            VerifiedPeerKeyDecision::Previous
        );
        assert_eq!(
            st.trust.peer_pubkey("10.0.0.78"),
            Some(rotated_current.clone())
        );
        assert_eq!(
            st.trust.peer_pubkeys("10.0.0.78"),
            vec![rotated_current, formerly_current],
            "accepting a stale verified snapshot must not rotate it back to current"
        );
        assert_eq!(
            st.trust.peer_capa("10.0.0.78"),
            0x22,
            "Previous must not update the current key's capability"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// GETPUBKEY 探测预算（spec §5「已标记无能力」的最小实现）：
    /// 同一 IP 累计探测达阈值时，无缓存分支必须把对端标记为明文 ——
    /// 否则对每个不支持加密的客户端永远反复探测。
    #[test]
    fn probe_budget_crossing_marks_peer_plain() {
        let st = temp_state("probe");
        let ip = "10.9.9.9";
        // 每发一次 GETPUBKEY 计一次数；未达阈值时分支继续探测、不标记
        for sent in 1..PLAIN_PROBE_BUDGET {
            assert_eq!(st.trust.record_probe(ip), sent, "计数按发送次数累加");
            assert!(
                !st.trust.retire_probe_budget(ip),
                "预算未用尽前应返回「继续探测」"
            );
            assert!(!st.trust.peer_marked_plain(ip), "穿越前不得标记明文");
        }
        // 第 3 次：恰在此刻穿越阈值 → 分支把对端标记为明文
        st.trust.record_probe(ip);
        assert!(
            st.trust.retire_probe_budget(ip),
            "第 {PLAIN_PROBE_BUDGET} 次探测后预算用尽，应触发明文标记"
        );
        assert!(
            st.trust.peer_marked_plain(ip),
            "阈值穿越后 peer_marked_plain 必须翻转，后续消息静默走明文"
        );
        // 幂等：已标记后再评估不产生副作用，计数不受影响
        assert!(st.trust.retire_probe_budget(ip));
        assert_eq!(st.trust.probe_count(ip), PLAIN_PROBE_BUDGET);
        // 计数按 IP 相互独立
        st.trust.record_probe("10.9.9.10");
        assert_eq!(st.trust.probe_count("10.9.9.10"), 1);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn forget_peer_key_drops_cache_and_persists_withdrawal() {
        let st = temp_state("forget");
        let kp = KeyPair::generate().unwrap();
        st.trust
            .remember_peer_key("10.0.0.9", 0x40100004, &kp.public_key())
            .unwrap();
        assert!(st.trust.peer_pubkey("10.0.0.9").is_some());

        // 能力撤回：对端重新上线却不再声明 ENCRYPTOPT 时必须清掉其公钥缓存，
        // 否则我方会继续向已关闭加密的对端发送密文（对方永远解不开）
        st.trust.forget_peer_key("10.0.0.9").unwrap();
        assert!(
            st.trust.peer_pubkey("10.0.0.9").is_none(),
            "撤回后内存缓存立即失效"
        );
        // 撤回必须持久化：重启（新实例读盘）后旧公钥不得复活
        let st2 = AppState::new(st.data_dir.clone());
        st2.trust.load_peer_keys();
        assert!(
            st2.trust.peer_pubkey("10.0.0.9").is_none(),
            "撤回写盘，重启不复活"
        );

        // 未缓存的对端撤回是安全空操作；其它对端的缓存不受影响
        st.trust.forget_peer_key("10.0.0.99").unwrap();
        st.trust
            .remember_peer_key("10.0.0.8", 1, &kp.public_key())
            .unwrap();
        st.trust.forget_peer_key("10.0.0.9").unwrap();
        assert!(st.trust.peer_pubkey("10.0.0.8").is_some(), "只撤回目标对端");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn own_keypair_lazy_generates_and_persists() {
        let st = temp_state("ownkey");
        let fp1 = st.trust.own_keypair().fingerprint();
        assert!(st.data_dir.join("ipmsg_key.json").exists(), "生成即落盘");
        // 幂等：同一实例反复取是同一把钥匙
        assert_eq!(st.trust.own_keypair().fingerprint(), fp1);

        // 重启（新实例读同一数据目录）后仍是同一把钥匙
        let st2 = AppState::new(st.data_dir.clone());
        assert_eq!(st2.trust.own_keypair().fingerprint(), fp1);
        assert_eq!(st.trust.fingerprint(), fp1);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn own_keypair_regenerates_on_corrupt_file() {
        let st = temp_state("ownkey-corrupt");
        std::fs::create_dir_all(&st.data_dir).unwrap();
        std::fs::write(st.data_dir.join("ipmsg_key.json"), "{{{不是JSON").unwrap();
        // 损坏文件不能让进程崩：重新生成一把并覆盖写回
        let kp = st.trust.own_keypair();
        assert_eq!(kp.modulus_be().len(), crate::crypto::RSA_BITS / 8);
        let fp = kp.fingerprint();
        let st2 = AppState::new(st.data_dir.clone());
        assert_eq!(
            st2.trust.own_keypair().fingerprint(),
            fp,
            "重生的钥匙已落盘"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[test]
    fn encrypt_flag_defaults_true_and_persists() {
        let st = temp_state("encflag");
        std::fs::create_dir_all(&st.data_dir).unwrap();
        st.load_config();
        assert!(st.config().encrypt, "默认开启加密");

        let mut cfg = st.config();
        cfg.encrypt = false;
        st.set_config(cfg);
        st.persist_config().unwrap();

        let st2 = AppState::new(st.data_dir.clone());
        st2.load_config();
        assert!(!st2.config().encrypt, "关闭状态重启后保留");

        // 旧版本配置文件没有 encrypt 字段时按默认值补齐（serde default）
        let path = st.data_dir.join("config.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("encrypt");
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let st3 = AppState::new(st.data_dir.clone());
        st3.load_config();
        assert!(st3.config().encrypt, "缺失字段回落 serde 默认值 true");
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 私钥文件存的是未加密 PKCS#8（含全部私钥成分），落盘必须收紧为
    /// 属主可读写（0o600），不能带着 umask 默认的组/其他人可读权限躺在磁盘上。
    #[cfg(unix)]
    #[test]
    fn own_key_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode_of = |dir: &std::path::Path| -> u32 {
            std::fs::metadata(dir.join("ipmsg_key.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        // 1) 首次生成路径
        let st = temp_state("keymode");
        std::fs::create_dir_all(&st.data_dir).unwrap();
        let _ = st.trust.own_keypair();
        assert_eq!(mode_of(&st.data_dir), 0o600, "初次生成的私钥文件应为 0o600");

        // 2) 损坏后重写路径（重新生成并覆盖写回，同样要收紧）
        std::fs::write(st.data_dir.join("ipmsg_key.json"), "{{{不是JSON").unwrap();
        let st2 = AppState::new(st.data_dir.clone());
        let _ = st2.trust.own_keypair();
        assert_eq!(
            mode_of(&st.data_dir),
            0o600,
            "损坏重写后的私钥文件也应为 0o600"
        );
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }
}
