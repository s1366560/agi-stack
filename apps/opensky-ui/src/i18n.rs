//! 4-locale UI strings (`en`, `zh-CN`, `zh-TW`, `ko`) aligned with
//! `plugins/agistack.opensky/ui/src/locale.ts`.

use agistack_desktop_surface_protocol::HudMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Locale {
    En,
    ZhCn,
    ZhTw,
    Ko,
}

impl Locale {
    /// Normalizes a BCP-47 locale tag to one of the four supported locales.
    pub fn from_tag(tag: &str) -> Self {
        let trimmed = tag.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("zh-tw")
            || lower.starts_with("zh_tw")
            || lower.starts_with("zh-hk")
            || lower.starts_with("zh_hk")
            || lower.starts_with("zh-hant")
            || lower.starts_with("zh_hant")
        {
            Self::ZhTw
        } else if lower.starts_with("zh") {
            Self::ZhCn
        } else if lower.starts_with("ko") {
            Self::Ko
        } else {
            Self::En
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
            Self::ZhTw => "zh-TW",
            Self::Ko => "ko",
        }
    }

    pub const fn strings(self) -> &'static UiStrings {
        match self {
            Self::En => &EN_STRINGS,
            Self::ZhCn => &ZH_CN_STRINGS,
            Self::ZhTw => &ZH_TW_STRINGS,
            Self::Ko => &KO_STRINGS,
        }
    }
}

/// Returns the static localized string table for `locale_tag`.
pub fn strings_for(locale_tag: &str) -> &'static UiStrings {
    Locale::from_tag(locale_tag).strings()
}

/// Static localized copy used across Pill, Quick Panel, Approval Card, and Tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiStrings {
    pub app_title: &'static str,
    pub status_ready: &'static str,
    pub status_listening: &'static str,
    pub status_working: &'static str,
    pub status_reviewing: &'static str,
    pub status_learning: &'static str,
    pub status_done: &'static str,
    pub status_trouble: &'static str,
    pub status_standby: &'static str,
    pub input_placeholder: &'static str,
    pub share_ready: &'static str,
    pub share_stop: &'static str,
    pub share_resume: &'static str,
    pub share_pending: &'static str,
    pub mic_short: &'static str,
    pub mic_start: &'static str,
    pub mic_stop: &'static str,
    pub mic_muted: &'static str,
    pub stop_short: &'static str,
    pub emergency_stop: &'static str,
    pub send_label: &'static str,
    pub window_locked: &'static str,
    pub plugin_enabled_status: &'static str,
    pub plugin_disabled_status: &'static str,
    pub disable_plugin_short: &'static str,
    pub enable_plugin_short: &'static str,
    pub standby_card_title: &'static str,
    pub standby_enable_now: &'static str,
    pub open_main: &'static str,
    pub open_workbench: &'static str,
    pub open_settings: &'static str,
    pub speaker_user: &'static str,
    pub speaker_assistant: &'static str,
    pub empty_transcript_hint: &'static str,
    pub tray_show_hide_pill: &'static str,
    pub tray_voice_start: &'static str,
    pub tray_voice_stop: &'static str,
    pub tray_emergency_stop: &'static str,
    pub tray_disable_plugin: &'static str,
    pub tray_enable_plugin: &'static str,
    pub tray_open_main: &'static str,
    pub tray_open_workbench: &'static str,
    pub tray_open_settings: &'static str,
    pub tray_quit_standby: &'static str,
    pub tray_quit_app: &'static str,
    pub approval_hand_required: &'static str,
    pub approval_allow: &'static str,
    pub approval_deny: &'static str,
    pub approval_scroll_hint: &'static str,
    pub approval_settling: &'static str,
    pub approval_hotkey_hint: &'static str,
}

impl UiStrings {
    pub const fn status_label(&self, mode: HudMode, enabled: bool) -> &'static str {
        if !enabled {
            return self.status_standby;
        }
        match mode {
            HudMode::Idle => self.status_ready,
            HudMode::Listening => self.status_listening,
            HudMode::Acting => self.status_working,
            HudMode::Reviewing => self.status_reviewing,
            HudMode::Learning => self.status_learning,
            HudMode::Reply => self.status_done,
            HudMode::Trouble => self.status_trouble,
            HudMode::Standby => self.status_standby,
        }
    }

    pub fn tray_header(&self, mode: HudMode, enabled: bool) -> String {
        format!("Opensky - {}", self.status_label(mode, enabled))
    }
}

pub const APPROVAL_HOTKEY_HINT: &str = if cfg!(target_os = "macos") {
    "⌘⇧↵"
} else {
    "Ctrl+Shift+Enter"
};

pub const EN_STRINGS: UiStrings = UiStrings {
    app_title: "Opensky",
    status_ready: "Ready",
    status_listening: "Listening",
    status_working: "Working",
    status_reviewing: "Approval needed",
    status_learning: "Learning",
    status_done: "Done",
    status_trouble: "Needs attention",
    status_standby: "Standby",
    input_placeholder: "Type a desktop command...",
    share_ready: "Auto share · Stop",
    share_stop: "Sharing · Stop",
    share_resume: "Screen off · Resume",
    share_pending: "Screen · Set up",
    mic_short: "Mic",
    mic_start: "Live voice",
    mic_stop: "Stop voice",
    mic_muted: "Mic muted during approval",
    stop_short: "Stop",
    emergency_stop: "Emergency Stop",
    send_label: "Run",
    window_locked: "Locked to one window",
    plugin_enabled_status: "Opensky: Enabled",
    plugin_disabled_status: "Opensky: Disabled",
    disable_plugin_short: "Disable",
    enable_plugin_short: "Enable",
    standby_card_title: "Opensky plugin disabled",
    standby_enable_now: "Enable now",
    open_main: "Open Main Window",
    open_workbench: "Workbench",
    open_settings: "Open Settings",
    speaker_user: "You",
    speaker_assistant: "Opensky",
    empty_transcript_hint: "Listening or type a desktop command...",
    tray_show_hide_pill: "Show / Hide Floating Bar",
    tray_voice_start: "Start Voice Listening",
    tray_voice_stop: "Stop Voice Listening",
    tray_emergency_stop: "Emergency Stop",
    tray_disable_plugin: "Disable Opensky Plugin",
    tray_enable_plugin: "Enable Opensky Plugin",
    tray_open_main: "Open Main Window",
    tray_open_workbench: "Open Workbench",
    tray_open_settings: "Settings...",
    tray_quit_standby: "Quit Opensky Tray",
    tray_quit_app: "Quit AGI Stack",
    approval_hand_required: "Click Allow to continue. Voice cannot approve this action.",
    approval_allow: "Allow",
    approval_deny: "Deny",
    approval_scroll_hint: "Scroll to bottom to enable Allow",
    approval_settling: "Verifying safety delay...",
    approval_hotkey_hint: APPROVAL_HOTKEY_HINT,
};

pub const ZH_CN_STRINGS: UiStrings = UiStrings {
    app_title: "Opensky 桌面助手",
    status_ready: "就绪",
    status_listening: "正在聆听",
    status_working: "正在处理",
    status_reviewing: "等待确认",
    status_learning: "正在学习",
    status_done: "完成",
    status_trouble: "需要处理",
    status_standby: "待机",
    input_placeholder: "输入桌面指令...",
    share_ready: "自动共享 · 停止",
    share_stop: "共享中 · 停止",
    share_resume: "已停止 · 恢复共享",
    share_pending: "屏幕共享 · 设置",
    mic_short: "语音",
    mic_start: "实时语音",
    mic_stop: "停止语音",
    mic_muted: "确认期间已静音",
    stop_short: "停止",
    emergency_stop: "紧急停止",
    send_label: "执行",
    window_locked: "已锁定单个窗口",
    plugin_enabled_status: "Opensky: 已启用",
    plugin_disabled_status: "Opensky: 已停用",
    disable_plugin_short: "停用插件",
    enable_plugin_short: "启用插件",
    standby_card_title: "Opensky 插件已停用",
    standby_enable_now: "一键启用",
    open_main: "打开主界面",
    open_workbench: "工作台",
    open_settings: "打开设置",
    speaker_user: "你",
    speaker_assistant: "Opensky",
    empty_transcript_hint: "正在聆听或输入桌面指令...",
    tray_show_hide_pill: "显示 / 隐藏悬浮指令栏",
    tray_voice_start: "开始实时语音",
    tray_voice_stop: "停止实时语音",
    tray_emergency_stop: "紧急停止",
    tray_disable_plugin: "停用 Opensky 插件",
    tray_enable_plugin: "启用 Opensky 插件",
    tray_open_main: "打开主窗口",
    tray_open_workbench: "打开工作台",
    tray_open_settings: "设置...",
    tray_quit_standby: "退出 Opensky 托盘",
    tray_quit_app: "退出 AGI Stack",
    approval_hand_required: "请点击允许继续。此操作不能通过语音确认。",
    approval_allow: "允许",
    approval_deny: "拒绝",
    approval_scroll_hint: "请滚动到底部以启用允许按钮",
    approval_settling: "正在等待安全确认延迟...",
    approval_hotkey_hint: APPROVAL_HOTKEY_HINT,
};

pub const ZH_TW_STRINGS: UiStrings = UiStrings {
    app_title: "Opensky 桌面助手",
    status_ready: "就緒",
    status_listening: "正在聆聽",
    status_working: "正在處理",
    status_reviewing: "等待確認",
    status_learning: "正在學習",
    status_done: "完成",
    status_trouble: "需要處理",
    status_standby: "待機",
    input_placeholder: "輸入桌面指令...",
    share_ready: "自動分享 · 停止",
    share_stop: "分享中 · 停止",
    share_resume: "已停止 · 繼續分享",
    share_pending: "螢幕分享 · 設定",
    mic_short: "語音",
    mic_start: "即時語音",
    mic_stop: "停止語音",
    mic_muted: "確認期間已靜音",
    stop_short: "停止",
    emergency_stop: "緊急停止",
    send_label: "執行",
    window_locked: "已鎖定單一視窗",
    plugin_enabled_status: "Opensky: 已啟用",
    plugin_disabled_status: "Opensky: 已停用",
    disable_plugin_short: "停用外掛",
    enable_plugin_short: "啟用外掛",
    standby_card_title: "Opensky 外掛已停用",
    standby_enable_now: "一鍵啟用",
    open_main: "開啟主視窗",
    open_workbench: "工作台",
    open_settings: "開啟設定",
    speaker_user: "你",
    speaker_assistant: "Opensky",
    empty_transcript_hint: "正在聆聽或輸入桌面指令...",
    tray_show_hide_pill: "顯示 / 隱藏懸浮指令列",
    tray_voice_start: "開始即時語音",
    tray_voice_stop: "停止即時語音",
    tray_emergency_stop: "緊急停止",
    tray_disable_plugin: "停用 Opensky 外掛",
    tray_enable_plugin: "啟用 Opensky 外掛",
    tray_open_main: "開啟主視窗",
    tray_open_workbench: "開啟工作台",
    tray_open_settings: "設定...",
    tray_quit_standby: "結束 Opensky 系統列",
    tray_quit_app: "結束 AGI Stack",
    approval_hand_required: "請點擊允許繼續。此操作無法透過語音確認。",
    approval_allow: "允許",
    approval_deny: "拒絕",
    approval_scroll_hint: "請捲動到底部以啟用允許按鈕",
    approval_settling: "正在等待安全確認延遲...",
    approval_hotkey_hint: APPROVAL_HOTKEY_HINT,
};

pub const KO_STRINGS: UiStrings = UiStrings {
    app_title: "Opensky",
    status_ready: "준비됨",
    status_listening: "듣는 중",
    status_working: "작업 중",
    status_reviewing: "승인 필요",
    status_learning: "학습 중",
    status_done: "완료",
    status_trouble: "확인 필요",
    status_standby: "대기",
    input_placeholder: "데스크톱 명령을 입력하세요...",
    share_ready: "자동 공유 · 중지",
    share_stop: "공유 중 · 중지",
    share_resume: "공유 꺼짐 · 재개",
    share_pending: "화면 공유 · 설정",
    mic_short: "음성",
    mic_start: "실시간 음성",
    mic_stop: "음성 중지",
    mic_muted: "승인 중 마이크 음소거됨",
    stop_short: "중지",
    emergency_stop: "긴급 중지",
    send_label: "실행",
    window_locked: "한 창으로 잠금됨",
    plugin_enabled_status: "Opensky: 활성화됨",
    plugin_disabled_status: "Opensky: 비활성화됨",
    disable_plugin_short: "비활성화",
    enable_plugin_short: "활성화",
    standby_card_title: "Opensky 플러그인 비활성화됨",
    standby_enable_now: "지금 활성화",
    open_main: "메인 창 열기",
    open_workbench: "워크벤치",
    open_settings: "설정 열기",
    speaker_user: "나",
    speaker_assistant: "Opensky",
    empty_transcript_hint: "음성 입력 또는 데스크톱 명령...",
    tray_show_hide_pill: "플로팅 바 표시 / 숨기기",
    tray_voice_start: "실시간 음성 시작",
    tray_voice_stop: "실시간 음성 중지",
    tray_emergency_stop: "긴급 중지",
    tray_disable_plugin: "Opensky 플러그인 비활성화",
    tray_enable_plugin: "Opensky 플러그인 활성화",
    tray_open_main: "메인 창 열기",
    tray_open_workbench: "워크벤치 열기",
    tray_open_settings: "설정...",
    tray_quit_standby: "Opensky 트레이 종료",
    tray_quit_app: "AGI Stack 종료",
    approval_hand_required: "계속하려면 허용을 클릭하세요. 이 작업은 음성으로 승인할 수 없습니다.",
    approval_allow: "허용",
    approval_deny: "거부",
    approval_scroll_hint: "허용을 활성화하려면 아래로 스크롤하세요",
    approval_settling: "안전 확인 대기 중...",
    approval_hotkey_hint: APPROVAL_HOTKEY_HINT,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_four_supported_locales_and_fallbacks() {
        assert_eq!(Locale::from_tag("en-US"), Locale::En);
        assert_eq!(Locale::from_tag("zh-CN"), Locale::ZhCn);
        assert_eq!(Locale::from_tag("zh_Hans"), Locale::ZhCn);
        assert_eq!(Locale::from_tag("zh-TW"), Locale::ZhTw);
        assert_eq!(Locale::from_tag("zh-HK"), Locale::ZhTw);
        assert_eq!(Locale::from_tag("ko-KR"), Locale::Ko);
        assert_eq!(Locale::from_tag("fr-FR"), Locale::En);

        assert_eq!(strings_for("en").tray_quit_app, "Quit AGI Stack");
        assert_eq!(strings_for("en").tray_quit_standby, "Quit Opensky Tray");
        assert_eq!(strings_for("zh-CN").standby_enable_now, "一键启用");
        assert_eq!(strings_for("zh-TW").standby_enable_now, "一鍵啟用");
        assert_eq!(strings_for("ko").emergency_stop, "긴급 중지");
        assert_eq!(Locale::ZhCn.code(), "zh-CN");
        for tag in ["en", "zh-CN", "zh-TW", "ko"] {
            assert_eq!(strings_for(tag).approval_hotkey_hint, APPROVAL_HOTKEY_HINT);
        }
    }
}
