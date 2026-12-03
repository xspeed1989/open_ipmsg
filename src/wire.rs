//! Events exchanged by the protocol engine and the native UI.
macro_rules! wire_names {
    ($mod_name:ident, $doc:literal, $($konst:ident => $wire:literal),+ $(,)?) => {
        #[doc = $doc]
        #[allow(dead_code)] // 命令名常量只有 JS/测试按名字取用，Rust 侧不逐个引用（同 protocol::opt 的做法）
        pub mod $mod_name {
            $(pub const $konst: &str = $wire;)+
            /// 全部取值（生成产物与对照测试用）
            pub const ALL: &[&str] = &[$($wire),+];
        }
    };
}

wire_names!(
    evt,
    "后端 → 前端的事件名（Rust `emit` 的那一侧）。",
    ABSENCE_INFO => "absence-info",
    FILE_PROGRESS => "file-progress",
    MSG_DELIVERED => "msg-delivered",
    MSG_IN => "msg-in",
    MSG_OUT => "msg-out",
    MSG_READ => "msg-read",
    MSG_RECALLED => "msg-recalled",
    MSG_UNLOCKED => "msg-unlocked",
    OPEN_CHAT => "open-chat",
    OPEN_UNREAD => "open-unread",
    USERS_UPDATED => "users-updated",
    WINDOW_VISIBILITY => "window-visibility",
);

#[cfg(test)]
pub mod fields {
    pub const ABSENCE_INFO: &[&str] = &["key", "text"];
    pub const FILE_PROGRESS: &[&str] = &[
        "key",
        "pkt",
        "file_id",
        "transferred",
        "total",
        "done",
        "path",
        "error",
        "enc",
    ];
    pub const MSG_DELIVERED: &[&str] = &["key", "pkt"];
    pub const MSG_IN: &[&str] = &["key", "msg", "resend"];
    pub const MSG_OUT: &[&str] = &["key", "msg"];
    pub const MSG_READ: &[&str] = &["key", "pkt"];
    pub const MSG_RECALLED: &[&str] = &["key", "pkt", "peer"];
    pub const MSG_UNLOCKED: &[&str] = &["key", "pkt"];
    /// `open-unread` 只叫人「跳过去」，不带载荷（`emit(…, ())`）
    pub const OPEN_UNREAD: &[&str] = &[];
    pub const OPEN_CHAT: &[&str] = &["key"];
    /// `users-updated` 只表示「列表变了」，不带字段
    pub const USERS_UPDATED: &[&str] = &[];
    /// `window-visibility`：主窗口此刻是否真的摆在屏幕上（由后端窗口动作给出，
    /// 不是前端从焦点事件推断的）
    pub const WINDOW_VISIBILITY: &[&str] = &["visible"];
}

/// 事件名 → payload 字段声明，供协议对照测试使用。
#[cfg(test)]
pub fn declared_fields(event: &str) -> Option<&'static [&'static str]> {
    Some(match event {
        evt::ABSENCE_INFO => fields::ABSENCE_INFO,
        evt::FILE_PROGRESS => fields::FILE_PROGRESS,
        evt::MSG_DELIVERED => fields::MSG_DELIVERED,
        evt::MSG_IN => fields::MSG_IN,
        evt::MSG_OUT => fields::MSG_OUT,
        evt::MSG_READ => fields::MSG_READ,
        evt::MSG_RECALLED => fields::MSG_RECALLED,
        evt::MSG_UNLOCKED => fields::MSG_UNLOCKED,
        evt::OPEN_UNREAD => fields::OPEN_UNREAD,
        evt::OPEN_CHAT => fields::OPEN_CHAT,
        evt::USERS_UPDATED => fields::USERS_UPDATED,
        evt::WINDOW_VISIBILITY => fields::WINDOW_VISIBILITY,
        _ => return None,
    })
}
