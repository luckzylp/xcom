//! Application state, the serial/timer pump, and the top-level view.
//!
//! The UI framework is gpui-kit: this entity is the retained application model,
//! `render` composes the panels, and a background tick drives serial polling,
//! timed sends, the multi-send sequence and the protocol state machine.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::color_picker::{ColorPickerEvent, ColorPickerState};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, Subscription, Task, Window, div, px,
};
use gpui_kit::{KeyBinding, actions};

use crate::encoding::{AutoDetector, EncodingChoice, EncodingId};
use crate::engine::{
    Command, EngineHandle, Event as EngineEvent, FileEnd, Finish, Inputs, MultiPlan, PlannedEntry,
    TimedSend, WriteKind,
};
use crate::i18n::tr;
use crate::logfile::LogFile;
use crate::logstore::LogStore;
use crate::protocol::{ProtocolConfig, ProtocolEvent, TaskKind};
use crate::serial::{PortDesc, PortWatcher, SerialEvent, SerialLink, Signals};
use crate::settings::Settings;
use crate::theme::ThemeMode;
use crate::ui::log_view::LogViewState;

actions!(
    xcom,
    [
        Send,
        TogglePort,
        RefreshPorts,
        SaveLog,
        SaveRawLog,
        QuitApp,
        CopyLog,
        SelectAllLog
    ]
);

/// Key context for the window-level shortcuts.
pub(crate) const APP_CONTEXT: &str = "Xcom";
/// Key context for the receive log, which owns copy/select-all while focused.
pub(crate) const LOG_CONTEXT: &str = "XcomLog";

/// Bind the application's keyboard shortcuts.
pub fn init(cx: &mut App) {
    // GPUI's key parser does not accept the `secondary-` alias; spell the
    // platform's command key out.  Cmd on macOS, Ctrl elsewhere.
    cx.bind_keys([
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-enter"
            } else {
                "ctrl-enter"
            },
            Send,
            Some(APP_CONTEXT),
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-o"
            } else {
                "ctrl-o"
            },
            TogglePort,
            Some(APP_CONTEXT),
        ),
        KeyBinding::new("f5", RefreshPorts, Some(APP_CONTEXT)),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-s"
            } else {
                "ctrl-s"
            },
            SaveLog,
            Some(APP_CONTEXT),
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-s"
            } else {
                "ctrl-shift-s"
            },
            SaveRawLog,
            Some(APP_CONTEXT),
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-q"
            } else {
                "ctrl-q"
            },
            QuitApp,
            Some(APP_CONTEXT),
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-c"
            } else {
                "ctrl-c"
            },
            CopyLog,
            Some(LOG_CONTEXT),
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            },
            SelectAllLog,
            Some(LOG_CONTEXT),
        ),
    ]);
}

/// Severity of a status message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Info,
    Success,
    Warning,
    Error,
}

/// A transient status message shown in the status bar.
#[derive(Debug, Clone)]
pub(crate) struct Message {
    pub level: Level,
    pub text: String,
    pub at: Instant,
}

/// Which tab the right-hand panel is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SideTab {
    #[default]
    Multi,
    Protocol,
}

/// What the engine is doing with a file, for the panel.
///
/// The bytes live in the engine thread; the UI only needs enough to draw the
/// progress bar and the abort button.
pub(crate) struct FileSendView {
    pub path: String,
    /// Bytes handed to the writer so far.
    pub sent: usize,
    pub total: usize,
}

impl FileSendView {
    pub fn remaining(&self) -> usize {
        self.total.saturating_sub(self.sent)
    }

    pub fn progress(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            self.sent as f32 / self.total as f32
        }
    }
}

/// A line in the protocol transfer log.
pub(crate) struct ProtocolLogLine {
    pub level: Level,
    pub text: String,
    pub stamp: String,
}

/// What [`XcomApp::send_multi_entry`] did with one entry.
pub(crate) enum MultiSendOutcome {
    Sent,
    Skipped,
    Refused,
}

/// The per-entry delay the running multi-send is waiting out.
pub(crate) struct DelayWait {
    index: usize,
    started_at: Instant,
}

/// The entry a running multi-send sent most recently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SentEntry {
    pub index: usize,
    pub ordinal: usize,
    pub round_len: usize,
}

/// A delay countdown the multi-send panel can draw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MultiCountdown {
    pub index: usize,
    pub remaining: f32,
    pub remaining_ms: u64,
}

/// Text inputs owned by one multi-send row.
pub(crate) struct MultiRowInputs {
    pub text: Entity<InputState>,
    pub note: Entity<InputState>,
    pub delay: Entity<InputState>,
}

/// Text inputs owned by one keyword-highlighting rule.
pub(crate) struct HighlightRowInputs {
    pub text: Entity<InputState>,
    /// The rule's colour, picked with a colour picker rather than typed as hex.
    pub color: Entity<ColorPickerState>,
}

/// Numeric and short text inputs shared by the panels.
pub(crate) struct UiInputs {
    pub send_period: Entity<InputState>,
    pub loop_count: Entity<InputState>,
    pub protocol_address: Entity<InputState>,
    pub protocol_function: Entity<InputState>,
    pub protocol_period: Entity<InputState>,
    pub protocol_retries: Entity<InputState>,
    pub protocol_data_len: Entity<InputState>,
    pub max_rows: Entity<InputState>,
    pub max_raw_mb: Entity<InputState>,
    pub custom_baud: Entity<InputState>,
    pub log_fg: Entity<InputState>,
    pub log_bg: Entity<InputState>,
    pub log_dir: Entity<InputState>,
    pub log_pattern: Entity<InputState>,
}

/// A menu or toolbar command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    TogglePort,
    RefreshPorts,
    SaveReceived,
    SaveRaw,
    Quit,
    CopySelection,
    SelectAll,
    ClearReceive,
    ClearSend,
    ResetSettings,
    ToggleConfigPanel,
    ToggleToolPanel,
    ToggleSendArea,
    /// Display-mode submenu: pick a mode outright instead of toggling.
    SetTextMode,
    SetHexMode,
    SetHexStyle(crate::logstore::HexStyle),
    SetHexPerRow(usize),
    ToggleUpperHex,
    ToggleMarkers,
    ToggleTimestamp,
    ToggleWrap,
    ToggleAutoScroll,
    ToggleEcho,
    TogglePause,
    SendFile,
    AbortFileSend,
    UseHistory(usize),
    MultiAdd,
    MultiImport,
    MultiExport,
    MultiSendChecked,
    MultiRemove(usize),
    MultiSendOne(usize),
    MultiMove {
        from: usize,
        to: usize,
    },
    MultiNewlineAll,
    ProtocolSingle,
    ProtocolAuto,
    ProtocolFile,
    ProtocolStop,
    StartLogFile,
    StopLogFile,
    ShowFontSettings,
    ShowLogColors,
    ShowHighlight,
    ShowLogFile,
    ShowCustomBaud,
    ShowShortcuts,
    ShowAbout,
    HighlightAdd,
    HighlightRemove(usize),
}

/// Format an RGB triple as the `#RRGGBB` text the colour dialog edits.
pub(crate) fn hex_color(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

/// The colour picker's colour for a stored RGB triple.
pub(crate) fn rule_hsla(rgb: [u8; 3]) -> gpui_kit::Hsla {
    gpui_kit::Rgba {
        r: f32::from(rgb[0]) / 255.0,
        g: f32::from(rgb[1]) / 255.0,
        b: f32::from(rgb[2]) / 255.0,
        a: 1.0,
    }
    .into()
}

/// The stored RGB triple for a colour the picker committed.
pub(crate) fn rule_rgb(color: gpui_kit::Hsla) -> [u8; 3] {
    let rgb = color.to_rgb();
    let channel = |value: f32| (value * 255.0).round().clamp(0.0, 255.0) as u8;
    [channel(rgb.r), channel(rgb.g), channel(rgb.b)]
}

/// Parse `#RRGGBB`, `RRGGBB` or `#RGB`.
pub(crate) fn parse_color(text: &str) -> Option<[u8; 3]> {
    let text = text.trim().trim_start_matches('#');
    let parse = |s: &str| u8::from_str_radix(s, 16).ok();
    match text.len() {
        3 => {
            let r = parse(&text[0..1])?;
            let g = parse(&text[1..2])?;
            let b = parse(&text[2..3])?;
            Some([r * 17, g * 17, b * 17])
        }
        6 => Some([
            parse(&text[0..2])?,
            parse(&text[2..4])?,
            parse(&text[4..6])?,
        ]),
        _ => None,
    }
}

/// A menu choice with its action payload.
#[derive(Clone)]
pub(crate) enum Choice {
    Port(String),
    Baud(u32),
    DataBits(crate::serial::DataBitsSel),
    Parity(crate::serial::ParitySel),
    StopBits(crate::serial::StopBitsSel),
    Flow(crate::serial::FlowSel),
    Encoding(EncodingChoice),
    TxEncoding(EncodingChoice),
    Theme(ThemeMode),
    Language(crate::i18n::Lang),
    Checksum(crate::protocol::ChecksumKind),
    UiFont(Option<String>),
    ReceiveFont(Option<String>),
    SendFont(Option<String>),
    UiSize(f32),
    ReceiveSize(f32),
    SendSize(f32),
    LineSpacing(f32),
}

/// The application.
pub struct XcomApp {
    pub(crate) settings: Settings,
    pub(crate) link: SerialLink,
    pub(crate) ports: PortWatcher,
    pub(crate) log: LogStore,
    pub(crate) auto: AutoDetector,
    pub(crate) log_view: LogViewState,

    pub(crate) open_port_enumerated: bool,
    pub(crate) rx_bytes: u64,
    pub(crate) tx_bytes: u64,
    pub(crate) pending_rx: Vec<u8>,
    pub(crate) show_paused: bool,
    /// Whether the left panel's 串口设置 section is expanded.  Like egui's
    /// `CollapsingHeader` this lives in memory only, not in the settings file.
    pub(crate) serial_section_open: bool,
    /// How far the open dialog has been dragged from its centred resting
    /// place; see `ui::dialogs::DialogDrag`.
    pub(crate) dialog_drag: crate::ui::dialogs::DialogDrag,

    pub(crate) messages: Vec<Message>,
    /// The send engine: every timed transmission runs on its own thread.
    pub(crate) engine: EngineHandle,
    /// Whether the engine inputs need rebuilding from the settings.
    engine_dirty: bool,
    /// Whether the engine has the current writer attached.
    engine_link_open: bool,
    /// The protocol-panel visibility the engine was last told about.
    engine_protocol_visible: bool,
    /// Whether a multi-send run is under way, as the engine reported it.
    pub(crate) multi_active: bool,
    /// The delay the run is waiting out, as the engine reported it.
    pub(crate) multi_wait: Option<DelayWait>,
    /// The entry the run sent most recently, as the engine reported it.
    pub(crate) multi_sent: Option<SentEntry>,
    pub(crate) multi_cycles: u32,
    /// The file the engine is streaming, for the progress bar.
    pub(crate) file_send: Option<FileSendView>,

    pub(crate) protocol_log: Vec<ProtocolLogLine>,
    pub(crate) protocol_progress: Option<(usize, usize)>,
    /// Whether a protocol transfer is running, as the engine reported it.
    pub(crate) protocol_running: bool,
    /// Which protocol transfer is running.
    pub(crate) protocol_task: Option<TaskKind>,

    pub(crate) side_tab: SideTab,
    pub(crate) log_file: LogFile,
    pub(crate) signals: Signals,

    /// The single-send editor.
    pub(crate) send_input: Entity<TextareaState>,
    /// The protocol payload editor.
    pub(crate) protocol_input: Entity<TextareaState>,
    /// One set of editors per multi-send row.
    pub(crate) multi_inputs: Vec<MultiRowInputs>,
    /// Numeric and short text inputs shared by the panels.
    pub(crate) inputs: UiInputs,
    /// One set of editors per keyword-highlighting rule.
    pub(crate) highlight_inputs: Vec<HighlightRowInputs>,
    /// Subscriptions for the multi-send row editors; dropped and rebuilt when
    /// the list's structure changes.
    multi_subs: Vec<Subscription>,
    /// Subscriptions for the keyword rule editors.
    highlight_subs: Vec<Subscription>,
    /// Subscriptions for the shared panel inputs.
    ui_subs: Vec<Subscription>,

    /// Keyboard focus for the receive log.
    pub(crate) log_focus: FocusHandle,

    settings_dirty: bool,
    last_save: Instant,
    _tick_task: Task<()>,
    subscriptions: Vec<Subscription>,
    appearance_subscription: Option<Subscription>,
    applied_theme: Option<ThemeMode>,
    applied_lang: Option<crate::i18n::Lang>,
    applied_fonts: Option<(Option<String>, f32)>,
    font_warning_shown: bool,
    /// When a wrap-width change was first observed, so a window drag does not
    /// re-render every retained byte on every intermediate width.
    pub(crate) pending_wrap_cols: Option<(usize, Instant)>,
    /// Last window size written into the settings, to avoid marking dirty every
    /// frame while the window is being resized.
    last_window_size: Option<[f32; 2]>,
    /// Last whole second shown by the status clock.
    last_clock_second: i64,
    /// Set by the reset confirmation, applied at the top of the next frame
    /// where a window is available to resynchronise the editors.
    pub(crate) needs_reset: bool,
    /// Whether the left panel's statistics section is expanded.
    pub(crate) stats_section_open: bool,
    /// Resizable state for the three columns and the log/send split.
    pub(crate) main_split: Entity<gpui_kit::component::resizable::ResizableState>,
    pub(crate) center_split: Entity<gpui_kit::component::resizable::ResizableState>,
    /// Desktop window-button placement, taken from the platform and kept
    /// current by its own change notification.  The header's `TitleBar` reads
    /// the platform value itself; the dialogs use this to put their close
    /// control on the same side.
    pub(crate) button_layout: gpui_kit::WindowButtonLayout,
    button_layout_subscription: Option<Subscription>,
}

impl XcomApp {
    /// Build the application after loading persisted settings.
    pub fn new(window: &mut Window, cx: &mut Context<Self>, settings: Settings) -> Self {
        // `main` sets the language before the app exists.  Doing it again here
        // would race the tests that pin the language through the same global:
        // a test window built in parallel flips the process to English while
        // another test holds the language lock and expects Chinese.
        #[cfg(not(test))]
        {
            let lang = settings.lang.unwrap_or_else(crate::i18n::system_lang);
            crate::i18n::set_lang(lang);
        }

        let send_text = settings.send.buffer.clone();
        let protocol_text = settings.protocol_data.clone();
        let send_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .default_value(send_text)
                .placeholder(tr("输入要发送的内容"))
        });
        let protocol_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .default_value(protocol_text)
                .placeholder(tr("十六进制，如 00 00 00 0A"))
        });

        let mut input = |cx: &mut Context<Self>, value: String| {
            cx.new(|cx| InputState::new(window, cx).default_value(value))
        };
        let inputs = UiInputs {
            send_period: input(cx, settings.send.period_ms.to_string()),
            loop_count: input(
                cx,
                settings
                    .multi
                    .loop_count
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
            ),
            protocol_address: input(cx, settings.protocol.address.to_string()),
            protocol_function: input(cx, settings.protocol.function.to_string()),
            protocol_period: input(cx, settings.protocol.frame_period_ms.to_string()),
            protocol_retries: input(cx, settings.protocol.max_retries.to_string()),
            protocol_data_len: input(cx, settings.protocol.max_data_len.to_string()),
            max_rows: input(cx, settings.max_rows.to_string()),
            max_raw_mb: input(cx, (settings.max_raw / (1024 * 1024)).to_string()),
            custom_baud: input(cx, "115200".to_owned()),
            log_fg: input(cx, hex_color(settings.log_colors.foreground)),
            log_bg: input(cx, hex_color(settings.log_colors.background)),
            log_dir: input(cx, settings.log_file.directory.clone()),
            log_pattern: input(cx, settings.log_file.pattern.clone()),
        };

        let main_split = cx.new(|_| gpui_kit::component::resizable::ResizableState::default());
        let center_split = cx.new(|_| gpui_kit::component::resizable::ResizableState::default());

        let mut app = Self {
            log: LogStore::new(encoding_rs::UTF_8),
            auto: AutoDetector::new(),
            log_view: LogViewState::new(),
            link: SerialLink::new(),
            ports: PortWatcher::spawn(Duration::from_millis(1000)),
            settings,
            open_port_enumerated: false,
            rx_bytes: 0,
            tx_bytes: 0,
            pending_rx: Vec::new(),
            show_paused: false,
            serial_section_open: true,
            dialog_drag: Default::default(),
            stats_section_open: true,
            messages: Vec::new(),
            engine: EngineHandle::spawn(),
            engine_dirty: true,
            engine_link_open: false,
            engine_protocol_visible: false,
            multi_active: false,
            multi_wait: None,
            multi_sent: None,
            multi_cycles: 0,
            file_send: None,
            protocol_log: Vec::new(),
            protocol_progress: None,
            protocol_running: false,
            protocol_task: None,
            side_tab: SideTab::Multi,
            log_file: LogFile::default(),
            signals: Signals::default(),
            send_input,
            protocol_input,
            multi_inputs: Vec::new(),
            inputs,
            highlight_inputs: Vec::new(),
            multi_subs: Vec::new(),
            highlight_subs: Vec::new(),
            ui_subs: Vec::new(),
            log_focus: cx.focus_handle(),
            settings_dirty: false,
            last_save: Instant::now(),
            _tick_task: Task::ready(()),
            subscriptions: Vec::new(),
            appearance_subscription: None,
            applied_theme: None,
            applied_lang: None,
            applied_fonts: None,
            font_warning_shown: false,
            pending_wrap_cols: None,
            last_window_size: None,
            last_clock_second: 0,
            needs_reset: false,
            main_split,
            center_split,
            button_layout: crate::ui::panels::button_layout(cx),
            button_layout_subscription: None,
        };

        app.engine
            .send(Command::ProtocolConfig(app.settings.protocol.clone()));
        app.engine
            .send(Command::ProtocolBaud(app.settings.serial.baud));
        app.log
            .set_limits(app.settings.max_rows, app.settings.max_raw);
        app.log.set_options(app.settings.display);
        app.log.set_encoding(app.effective_encoding());
        app.select_default_port();
        app.rebuild_multi_inputs(window, cx);

        let send_sub = cx.subscribe_in(
            &app.send_input,
            window,
            |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.settings.send.buffer = state.read(cx).value().to_string();
                    this.mark_settings_dirty();
                }
            },
        );
        let protocol_sub = cx.subscribe_in(
            &app.protocol_input,
            window,
            |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.settings.protocol_data = state.read(cx).value().to_string();
                    this.mark_settings_dirty();
                }
            },
        );
        app.subscriptions.push(send_sub);
        app.subscriptions.push(protocol_sub);

        let send_period = app.inputs.send_period.clone();
        app.ui_subs.push(cx.subscribe_in(
            &send_period,
            window,
            |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<u64>()
                {
                    this.settings.send.period_ms = value.clamp(1, 3_600_000);
                    this.mark_settings_dirty();
                }
            },
        ));

        let loop_count = app.inputs.loop_count.clone();
        app.ui_subs.push(cx.subscribe_in(
            &loop_count,
            window,
            |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = state.read(cx).value().trim().to_owned();
                    let next = if value.is_empty() {
                        None
                    } else {
                        value.parse::<u32>().ok().map(|n| n.clamp(1, 1_000_000))
                    };
                    if this.settings.multi.loop_count != next {
                        this.settings.multi.loop_count = next;
                        this.mark_settings_dirty();
                    }
                }
            },
        ));

        let address = app.inputs.protocol_address.clone();
        app.ui_subs.push(
            cx.subscribe_in(&address, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<u8>()
                {
                    this.settings.protocol.address = value;
                    this.set_protocol_config(this.settings.protocol.clone());
                    this.mark_settings_dirty();
                }
            }),
        );
        let function = app.inputs.protocol_function.clone();
        app.ui_subs.push(
            cx.subscribe_in(&function, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<u8>()
                {
                    this.settings.protocol.function = value;
                    this.set_protocol_config(this.settings.protocol.clone());
                    this.mark_settings_dirty();
                }
            }),
        );
        let frame_period = app.inputs.protocol_period.clone();
        app.ui_subs.push(cx.subscribe_in(
            &frame_period,
            window,
            |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<u64>()
                {
                    this.settings.protocol.frame_period_ms = value.clamp(1, 600_000);
                    this.set_protocol_config(this.settings.protocol.clone());
                    this.mark_settings_dirty();
                }
            },
        ));
        let retries = app.inputs.protocol_retries.clone();
        app.ui_subs.push(
            cx.subscribe_in(&retries, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<u32>()
                {
                    this.settings.protocol.max_retries = value.min(255);
                    this.set_protocol_config(this.settings.protocol.clone());
                    this.mark_settings_dirty();
                }
            }),
        );
        let data_len = app.inputs.protocol_data_len.clone();
        app.ui_subs.push(
            cx.subscribe_in(&data_len, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<usize>()
                {
                    this.settings.protocol.max_data_len = value.clamp(1, 255);
                    this.set_protocol_config(this.settings.protocol.clone());
                    this.mark_settings_dirty();
                }
            }),
        );
        let max_rows = app.inputs.max_rows.clone();
        app.ui_subs.push(
            cx.subscribe_in(&max_rows, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<usize>()
                {
                    this.settings.max_rows = value.clamp(1_000, 5_000_000);
                    this.log
                        .set_limits(this.settings.max_rows, this.settings.max_raw);
                    this.mark_settings_dirty();
                }
            }),
        );
        let max_raw = app.inputs.max_raw_mb.clone();
        app.ui_subs.push(
            cx.subscribe_in(&max_raw, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Ok(value) = state.read(cx).value().trim().parse::<usize>()
                {
                    this.settings.max_raw = value.clamp(1, 512) * 1024 * 1024;
                    this.log
                        .set_limits(this.settings.max_rows, this.settings.max_raw);
                    this.mark_settings_dirty();
                }
            }),
        );
        let log_fg = app.inputs.log_fg.clone();
        app.ui_subs.push(
            cx.subscribe_in(&log_fg, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(rgb) = parse_color(&state.read(cx).value())
                {
                    this.settings.log_colors.foreground = rgb;
                    this.mark_settings_dirty();
                }
            }),
        );
        let log_bg = app.inputs.log_bg.clone();
        app.ui_subs.push(
            cx.subscribe_in(&log_bg, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(rgb) = parse_color(&state.read(cx).value())
                {
                    this.settings.log_colors.background = rgb;
                    this.mark_settings_dirty();
                }
            }),
        );
        let log_dir = app.inputs.log_dir.clone();
        app.ui_subs.push(
            cx.subscribe_in(&log_dir, window, |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.settings.log_file.directory = state.read(cx).value().to_string();
                    this.mark_settings_dirty();
                }
            }),
        );
        let log_pattern = app.inputs.log_pattern.clone();
        app.ui_subs.push(cx.subscribe_in(
            &log_pattern,
            window,
            |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.settings.log_file.pattern = state.read(cx).value().to_string();
                    this.mark_settings_dirty();
                }
            },
        ));

        let weak = cx.entity().downgrade();
        app.button_layout_subscription =
            Some(window.observe_button_layout_changed(move |_window, cx| {
                let layout = crate::ui::panels::button_layout(cx);
                let _ = weak.update(cx, |this, cx| {
                    if this.button_layout != layout {
                        this.button_layout = layout;
                        cx.notify();
                    }
                });
            }));

        let weak = cx.entity().downgrade();
        app.appearance_subscription = Some(window.observe_window_appearance(move |_window, cx| {
            let _ = weak.update(cx, |this, cx| {
                if this.settings.theme == ThemeMode::System {
                    this.applied_theme = None;
                    cx.notify();
                }
            });
        }));

        // The test harness drives frames explicitly; a detached 60 Hz loop
        // would keep its timer alive past the test's last assertion.
        #[cfg(not(test))]
        {
            let weak = cx.entity().downgrade();
            let tick_task = cx.spawn(async move |_this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                    let updated = weak.update(cx, |this, cx| {
                        if this.tick() {
                            cx.notify();
                        }
                    });
                    if updated.is_err() {
                        break;
                    }
                }
            });
            app._tick_task = tick_task;
        }
        app
    }

    // -- lifecycle ----------------------------------------------------------

    /// Keep the selection pointing at a port that exists.
    ///
    /// The remembered port can vanish while XCOM is closed (an unplugged
    /// adapter, a board that enumerates under a different name).  Nothing is
    /// decided before the watcher publishes its first list, because until then
    /// an empty list only means "not enumerated yet".
    fn select_default_port(&mut self) {
        self.ports.poll();
        if !self.ports.has_list() {
            return;
        }
        let Some(name) = Self::default_port(self.ports.ports(), &self.settings.serial.port) else {
            return;
        };
        if name == self.settings.serial.port {
            return;
        }
        self.settings.serial.port = name;
        // Persist the correction: otherwise every start begins by showing the
        // dead port again until something else marks the settings.
        self.mark_settings_dirty();
    }

    /// The port to select for `current`.  Returns `None` to keep the current
    /// one, `Some("")` to clear it when nothing at all is plugged in, and
    /// `Some(name)` to move to a port that does exist (a USB adapter first,
    /// since legacy UARTs and Bluetooth links are rarely what the user wants).
    fn default_port(available: &[PortDesc], current: &str) -> Option<String> {
        if available.iter().any(|p| p.name == current) {
            return None;
        }
        Some(
            available
                .iter()
                .find(|p| p.is_usb())
                .or_else(|| available.first())
                .map(|p| p.name.clone())
                .unwrap_or_default(),
        )
    }

    /// A different USB adapter to retry with, if the selected port cannot be
    /// opened.  A port can stay in the enumeration after its adapter is gone
    /// (driver leftovers on Windows, an unconnected Bluetooth link), so being
    /// listed is not proof that it opens.
    fn fallback_port(&self, current: &str) -> Option<String> {
        Self::pick_fallback(self.ports.ports(), current)
    }

    fn pick_fallback(available: &[PortDesc], current: &str) -> Option<String> {
        available
            .iter()
            .find(|p| p.is_usb() && p.name != current)
            .map(|p| p.name.clone())
    }

    /// Re-enumerate the ports instead of waiting for the watcher's next poll.
    /// The list comes back through `pump_serial`, which also re-checks the
    /// selection, so the button picks up a just-plugged adapter.
    pub(crate) fn refresh_ports(&mut self) {
        self.ports.refresh();
        self.info(tr("已刷新串口列表"));
    }

    fn note_font_status(&mut self) {
        if self.font_warning_shown {
            return;
        }
        self.font_warning_shown = true;
        match crate::fonts::find_cjk_family() {
            Some(family) => log::info!("中文字体: {family}"),
            None => self.warn(tr(
                "未找到中文字体，界面中文可能显示为方块。请安装 Noto Sans CJK / 文泉驿等字体",
            )),
        }
    }

    // -- messages -----------------------------------------------------------

    pub(crate) fn message(&mut self, level: Level, text: impl Into<String>) {
        let text = text.into();
        log::log!(
            match level {
                Level::Error => log::Level::Error,
                Level::Warning => log::Level::Warn,
                _ => log::Level::Info,
            },
            "{text}"
        );
        if let Some(last) = self.messages.last_mut()
            && last.text == text
        {
            last.at = Instant::now();
            return;
        }
        self.messages.push(Message {
            level,
            text,
            at: Instant::now(),
        });
        if self.messages.len() > 50 {
            self.messages.remove(0);
        }
    }

    pub(crate) fn info(&mut self, text: impl Into<String>) {
        self.message(Level::Info, text);
    }

    pub(crate) fn ok(&mut self, text: impl Into<String>) {
        self.message(Level::Success, text);
    }

    pub(crate) fn warn(&mut self, text: impl Into<String>) {
        self.message(Level::Warning, text);
    }

    pub(crate) fn error(&mut self, text: impl Into<String>) {
        self.message(Level::Error, text);
    }

    pub(crate) fn latest_message(&self) -> Option<&Message> {
        self.messages.last()
    }

    pub(crate) fn pending_rx_len(&self) -> usize {
        self.pending_rx.len()
    }

    /// Apply a new wrap width once it has stopped changing.
    pub(crate) fn update_wrap_width(&mut self, cols: usize) -> bool {
        if cols == self.log.width_columns() {
            self.pending_wrap_cols = None;
            return false;
        }
        const SETTLE: Duration = Duration::from_millis(180);
        match self.pending_wrap_cols {
            Some((pending, since)) if pending == cols && since.elapsed() >= SETTLE => {
                self.log.set_width_columns(cols);
                self.log_view.clear_selection();
                self.pending_wrap_cols = None;
                true
            }
            Some((pending, _)) if pending == cols => false,
            _ => {
                self.pending_wrap_cols = Some((cols, Instant::now()));
                false
            }
        }
    }

    // -- encodings ----------------------------------------------------------

    pub(crate) fn effective_encoding(&self) -> &'static encoding_rs::Encoding {
        match self.settings.encoding {
            Some(id) => id.encoding(),
            None => self.auto.active(),
        }
    }

    pub(crate) fn tx_encoding(&self) -> &'static encoding_rs::Encoding {
        match self.settings.tx_encoding {
            Some(id) => id.encoding(),
            None => self.effective_encoding(),
        }
    }

    pub(crate) fn encoding_label(&self) -> String {
        match self.settings.encoding {
            Some(id) => id.short_label().to_owned(),
            None => {
                let detected = EncodingId::from_encoding(self.auto.active())
                    .map(EncodingId::short_label)
                    .unwrap_or_else(|| self.auto.active().name());
                crate::i18n::tr1("自动·{}", detected)
            }
        }
    }

    pub(crate) fn set_encoding(&mut self, choice: EncodingChoice) {
        if self.settings.encoding == choice {
            return;
        }
        self.settings.encoding = choice;
        if choice.is_none() {
            self.auto.reset();
        }
        let encoding = self.effective_encoding();
        self.log.set_encoding(encoding);
        self.mark_settings_dirty();
    }

    // -- port control -------------------------------------------------------

    pub(crate) fn open_port(&mut self) {
        if self.settings.serial.port.trim().is_empty() {
            // With nothing enumerated the old "select a port first" hint is
            // misleading: there is nothing to select.
            if self.ports.ports().is_empty() {
                self.error(tr("未检测到串口，请检查设备连接后刷新"));
            } else {
                self.error(tr("请先选择串口"));
            }
            return;
        }
        match self.link.open(&self.settings.serial) {
            Ok(()) => self.note_port_opened(),
            Err(err) => {
                // The remembered port may still be listed although its adapter
                // is gone, which used to leave the user with an error and no
                // obvious way out.  Try a plugged-in USB adapter instead.
                let stale = self.settings.serial.port.clone();
                // The panel may still be offering an adapter that has been
                // gone since the list was read; ask for a fresh enumeration so
                // the corrected selection shows up either way.
                if self.ports.find(&stale).is_none() {
                    self.ports.refresh();
                }
                let Some(alt) = self.fallback_port(&stale) else {
                    self.error(err);
                    return;
                };
                self.settings.serial.port = alt.clone();
                match self.link.open(&self.settings.serial) {
                    Ok(()) => {
                        self.warn(crate::i18n::tr2("{}，已切换到 {}", err, alt));
                        self.note_port_opened();
                    }
                    Err(retry_err) => self.error(retry_err),
                }
            }
        }
    }

    /// Bookkeeping shared by the first attempt and the fallback retry.
    fn note_port_opened(&mut self) {
        for note in self.link.take_notes() {
            self.warn(note);
        }
        self.auto.reset();
        let encoding = self.effective_encoding();
        self.log.set_encoding(encoding);
        self.sync_engine_link();
        self.engine
            .send(Command::ProtocolBaud(self.settings.serial.baud));
        let summary = self.settings.serial.summary();
        let port = self.settings.serial.port.clone();
        self.open_port_enumerated = self.ports.find(&port).is_some();
        self.ok(crate::i18n::tr2("已打开 {} [{}]", port, summary));
        self.mark_settings_dirty();
    }

    pub(crate) fn close_port(&mut self) {
        if let Some(kind) = self.protocol_task {
            self.info(crate::i18n::tr1("已停止{}", tr(kind.label())));
        }
        // Synchronous: nothing may slip into the writer queue after the link
        // goes away.
        self.engine.set_link_open(false);
        self.engine.send(Command::Writer(None));
        self.engine_link_open = false;
        let was_open = self.link.is_open();
        self.link.close();
        self.open_port_enumerated = false;
        self.signals = Signals::default();
        self.settings.send.timed = false;
        if was_open {
            self.info(tr("串口已关闭"));
        }
    }

    /// Apply the DTR/RTS switch state to an open port.
    pub(crate) fn apply_line_state(&mut self, _cx: &mut Context<Self>) {
        if !self.link.is_open() {
            self.mark_settings_dirty();
            return;
        }
        if let Err(err) = self.link.set_dtr(self.settings.serial.dtr) {
            self.error(crate::i18n::tr1("设置 DTR 失败: {}", err));
        }
        if let Err(err) = self.link.set_rts(self.settings.serial.rts) {
            self.error(crate::i18n::tr1("设置 RTS 失败: {}", err));
        }
        self.mark_settings_dirty();
    }

    pub(crate) fn toggle_port(&mut self) {
        if self.link.is_open() {
            self.close_port();
        } else {
            self.open_port();
        }
    }

    // -- sending ------------------------------------------------------------

    pub(crate) fn build_payload(&self) -> Result<Vec<u8>, String> {
        let text = &self.settings.send.buffer;
        let mut bytes = if self.settings.send.hex {
            crate::hex::parse(text).map_err(|e| e.to_string())?
        } else {
            crate::encoding::encode(text, self.tx_encoding())
        };
        if self.settings.send.append_newline {
            bytes.extend_from_slice(&self.settings.send.newline_bytes());
        }
        Ok(bytes)
    }

    pub(crate) fn send_once(&mut self) {
        if !self.link.is_open() {
            self.error(tr("串口未打开"));
            return;
        }
        let payload = match self.build_payload() {
            Ok(bytes) => bytes,
            Err(err) => {
                self.error(err);
                return;
            }
        };
        if payload.is_empty() {
            self.warn(tr("发送内容为空"));
            return;
        }
        if let Err(err) = self.link.send(payload.clone()) {
            self.error(err);
            return;
        }
        self.echo_sent(&payload);
        let buffer = self.settings.send.buffer.clone();
        self.settings.send.remember(&buffer);
        self.mark_settings_dirty();
    }

    pub(crate) fn echo_sent(&mut self, bytes: &[u8]) {
        if !self.settings.echo_sent || bytes.is_empty() {
            return;
        }
        let now = chrono::Local::now().timestamp_millis();
        self.log.append_sent(bytes, now);
    }

    pub(crate) fn start_file_send(&mut self, path: PathBuf) {
        if !self.link.is_open() {
            self.error(tr("串口未打开"));
            return;
        }
        self.sync_engine_link();
        match std::fs::read(&path) {
            Ok(data) if data.is_empty() => self.warn(tr("文件为空，未发送")),
            Ok(data) => {
                let name = path.display().to_string();
                self.info(crate::i18n::tr2(
                    "开始发送文件 {}（{} 字节）",
                    &name,
                    data.len(),
                ));
                self.engine.send(Command::StartFile {
                    data: data.clone(),
                    chunk: 1024,
                });
                self.file_send = Some(FileSendView {
                    path: name,
                    sent: 0,
                    total: data.len(),
                });
            }
            Err(err) => self.error(crate::i18n::tr1("读取文件失败: {}", err)),
        }
    }

    pub(crate) fn abort_file_send(&mut self) {
        if self.file_send.is_some() {
            // The engine reports the stop, so the message carries the path.
            self.engine.send(Command::AbortFile);
        }
    }

    // -- log ----------------------------------------------------------------

    pub(crate) fn clear_receive(&mut self) {
        self.log.clear();
        self.log_view.clear_selection();
        self.rx_bytes = 0;
        self.tx_bytes = 0;
        self.pending_rx.clear();
        self.info(tr("已清除接收区与收发计数"));
    }

    // -- log file -----------------------------------------------------------

    pub(crate) fn start_log_file(&mut self) {
        let settings = self.settings.log_file.clone();
        let directory = crate::logfile::resolve_directory(&settings.directory);
        let name = crate::logfile::file_name_for(
            &settings.pattern,
            chrono::Local::now(),
            &self.settings.serial.port,
        );
        match self.log_file.start(&directory, &name) {
            Ok(path) => self.ok(crate::i18n::tr1("日志文件: {}", path.display())),
            Err(err) => self.error(crate::i18n::tr1("无法创建日志文件: {}", err)),
        }
    }

    pub(crate) fn stop_log_file(&mut self) {
        let Some(path) = self.log_file.path().map(PathBuf::from) else {
            return;
        };
        let bytes = self.log_file.bytes();
        self.log_file.stop();
        self.info(crate::i18n::tr2(
            "已停止日志记录（{} 字节）: {}",
            bytes,
            path.display(),
        ));
    }

    pub(crate) fn set_log_file_enabled(&mut self, enabled: bool) {
        if enabled {
            if !self.log_file.is_active() {
                self.start_log_file();
            }
        } else {
            self.stop_log_file();
        }
    }

    pub(crate) fn write_log_file(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || !self.log_file.is_active() {
            return;
        }
        if let Err(err) = self.log_file.write_all(bytes) {
            let path = self.log_file.path().map(|path| path.display().to_string());
            self.log_file.stop();
            match path {
                Some(path) => self.error(crate::i18n::tr2("写入日志文件失败: {}（{}）", err, path)),
                None => self.error(crate::i18n::tr1("写入日志文件失败: {}", err)),
            }
        }
    }

    // -- settings -----------------------------------------------------------

    pub(crate) fn set_display_options(&mut self, display: crate::logstore::DisplayOptions) {
        if display == self.settings.display {
            return;
        }
        self.settings.display = display;
        self.log.set_options(display);
        if !display.wrap {
            self.log.set_width_columns(0);
        }
        self.log_view.clear_selection();
        self.mark_settings_dirty();
    }

    pub(crate) fn set_auto_scroll(&mut self, on: bool) {
        if self.settings.auto_scroll == on {
            return;
        }
        self.settings.auto_scroll = on;
        if on {
            self.log_view.clear_selection();
        }
        self.mark_settings_dirty();
    }

    pub(crate) fn mark_settings_dirty(&mut self) {
        self.settings_dirty = true;
        // The engine runs from a snapshot of the settings, so any change has
        // to be handed over before it is allowed to matter.
        self.engine_dirty = true;
    }

    /// Tell the engine its inputs changed, without scheduling a settings write.
    ///
    /// Run states (定时发送, the send buffer the timed payload is built from)
    /// are not persisted, but the engine still has to see them.
    pub(crate) fn touch_engine_inputs(&mut self) {
        self.engine_dirty = true;
    }

    fn maybe_save_settings(&mut self) -> bool {
        if !self.settings_dirty || self.last_save.elapsed() < Duration::from_secs(2) {
            return false;
        }
        match self.settings.save() {
            Ok(()) => self.settings_dirty = false,
            Err(err) => {
                self.settings_dirty = false;
                self.error(crate::i18n::tr1("保存设置失败: {}", err));
            }
        }
        self.last_save = Instant::now();
        true
    }

    /// Save on exit, including the current window size.
    pub fn save_on_exit(&mut self) {
        self.log_file.stop();
        if let Err(err) = self.settings.save() {
            log::error!("退出时保存设置失败: {err}");
        }
    }

    // -- event pumping ------------------------------------------------------

    /// One turn of the background pump. Returns whether the view should redraw.
    pub(crate) fn tick(&mut self) -> bool {
        let mut dirty = self.pump_serial();
        dirty |= self.pump_engine();
        dirty |= self.maybe_save_settings();
        // The status clock only needs a frame when its second changes.
        let second = chrono::Local::now().timestamp();
        if self.last_clock_second != second {
            self.last_clock_second = second;
            dirty = true;
        }
        dirty
    }

    fn pump_serial(&mut self) -> bool {
        let mut dirty = false;
        if self.ports.poll() {
            let port = self.settings.serial.port.clone();
            let present = !port.is_empty() && self.ports.find(&port).is_some();
            if present {
                self.open_port_enumerated = true;
            }
            if self.link.is_open() && self.open_port_enumerated && !present {
                self.warn(crate::i18n::tr1("{} 已断开", port));
                self.close_port();
            }
            self.select_default_port();
            dirty = true;
        }

        let epoch_ms = chrono::Local::now().timestamp_millis();
        let mut rx_buf: Vec<u8> = Vec::new();
        for event in self.link.poll() {
            match event {
                SerialEvent::Data(bytes) => {
                    dirty = true;
                    self.rx_bytes += bytes.len() as u64;
                    rx_buf.extend_from_slice(&bytes);
                }
                SerialEvent::Written(count) => {
                    self.tx_bytes += count as u64;
                    dirty = true;
                }
                SerialEvent::WriteFailed(err) => {
                    self.error(err);
                    dirty = true;
                }
                SerialEvent::Lost(err) => {
                    self.error(crate::i18n::tr1("{}（串口可能已被拔出）", err));
                    self.close_port();
                    dirty = true;
                }
            }
        }

        if !rx_buf.is_empty() {
            self.write_log_file(&rx_buf);
            if self.show_paused {
                self.pending_rx.extend_from_slice(&rx_buf);
            } else {
                self.ingest(&rx_buf, epoch_ms);
            }
            if self.protocol_running || self.protocol_panel_visible() {
                self.engine.send(Command::ProtocolRx(rx_buf.clone()));
            }
        }

        if self.link.is_open()
            && let Some(signals) = self.link.signals()
            && signals != self.signals
        {
            self.signals = signals;
            dirty = true;
        }
        dirty
    }

    fn ingest(&mut self, bytes: &[u8], epoch_ms: i64) {
        let encoding = if self.settings.encoding.is_none() {
            self.auto.feed(bytes)
        } else {
            self.effective_encoding()
        };
        self.log.set_encoding(encoding);
        self.log.append(bytes, epoch_ms);
    }

    pub(crate) fn protocol_panel_visible(&self) -> bool {
        self.settings.show_tool_panel && self.side_tab == SideTab::Protocol
    }

    pub(crate) fn resume_display(&mut self) {
        self.show_paused = false;
        if !self.pending_rx.is_empty() {
            let pending = std::mem::take(&mut self.pending_rx);
            let epoch_ms = chrono::Local::now().timestamp_millis();
            self.ingest(&pending, epoch_ms);
            self.info(crate::i18n::tr1("已恢复显示，补入 {} 字节", pending.len()));
        }
    }

    /// Drain what the send engine reported since the last tick.
    ///
    /// The engine runs on its own thread: this is bookkeeping for the view, so
    /// a stalled UI cannot stop the timed work.  Returns whether what the view
    /// shows has changed.
    fn pump_engine(&mut self) -> bool {
        self.sync_engine_link();
        // Which tab is on screen decides whether the protocol engine delimits
        // unsolicited frames, and that is not a persisted setting.
        let protocol_visible = self.protocol_panel_visible();
        if protocol_visible != self.engine_protocol_visible {
            self.engine_protocol_visible = protocol_visible;
            self.engine_dirty = true;
        }
        self.sync_engine_inputs();
        let mut dirty = false;
        for event in self.engine.poll() {
            dirty = true;
            self.apply_engine_event(event);
        }
        // The countdown and the file progress animate, so the view keeps
        // drawing while either is on screen.
        dirty || self.multi_wait.is_some() || self.file_send.is_some()
    }

    /// Hand the engine the writer of an open port, and take it back on close.
    ///
    /// The engine gets a clone of the writer queue, so it can send without the
    /// UI thread; the flag it checks is set synchronously in `close_port`, so
    /// no write can slip into a queue whose writer is gone.
    fn sync_engine_link(&mut self) {
        let open = self.link.is_open();
        if open == self.engine_link_open {
            return;
        }
        self.engine_link_open = open;
        self.engine.set_link_open(open);
        self.engine.send(Command::Writer(if open {
            self.link.writer()
        } else {
            None
        }));
    }

    /// Rebuild the engine's snapshot of the settings when they changed.
    fn sync_engine_inputs(&mut self) {
        if !self.engine_dirty {
            return;
        }
        self.engine_dirty = false;
        let timed = match self.build_timed_send() {
            Ok(timed) => timed,
            Err(error) => {
                // A payload that cannot be encoded would otherwise just stop
                // 定时发送 with nothing on screen to say why.
                self.error(error);
                None
            }
        };
        let inputs = Inputs {
            multi: self.build_multi_plan(),
            timed,
            protocol_visible: self.protocol_panel_visible(),
        };
        self.engine.send(Command::Sync(Box::new(inputs)));
    }

    /// The multi-send list, encoded for the engine.
    ///
    /// Entries the engine may have to skip keep their reason here: encoding
    /// happens while the UI still has the text, and the engine reports the
    /// failure when that entry's turn comes.
    fn build_multi_plan(&self) -> MultiPlan {
        let entries = self
            .settings
            .multi
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let sendable = entry.is_sendable();
                let (encoded, error) = if sendable {
                    match self.settings.multi.encode_entry(entry) {
                        Ok(bytes) => (Some(bytes), None),
                        Err(error) => (None, Some(error)),
                    }
                } else {
                    (None, None)
                };
                PlannedEntry {
                    index,
                    sendable,
                    encoded,
                    error,
                    delay_ms: entry.delay_ms,
                    enabled: entry.enabled,
                }
            })
            .collect();
        MultiPlan {
            entries,
            loop_count: self.settings.multi.loop_count,
        }
    }

    /// 定时发送 as the engine needs it: the payload and its period.
    fn build_timed_send(&self) -> Result<Option<TimedSend>, String> {
        if !self.settings.send.timed || !self.link.is_open() {
            return Ok(None);
        }
        let bytes = self.build_payload()?;
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(TimedSend {
            period: Duration::from_millis(self.settings.send.period_ms.max(1)),
            bytes,
        }))
    }

    fn apply_engine_event(&mut self, event: EngineEvent) {
        match event {
            EngineEvent::MultiSent {
                index,
                ordinal,
                round_len,
                bytes,
            } => {
                self.echo_sent(&bytes);
                self.multi_active = true;
                self.multi_sent = Some(SentEntry {
                    index,
                    ordinal,
                    round_len,
                });
            }
            EngineEvent::MultiFailed { index, error } => {
                self.error(crate::i18n::tr2("条目 {} 编码失败: {}", index, error));
            }
            EngineEvent::MultiWaiting { index, started_at } => {
                self.multi_wait = Some(DelayWait { index, started_at });
            }
            EngineEvent::MultiCycle { cycles } => self.multi_cycles = cycles,
            EngineEvent::MultiFinished {
                cycles,
                sent,
                reason,
            } => {
                self.multi_active = false;
                self.multi_wait = None;
                self.multi_sent = None;
                match reason {
                    Finish::Completed => {
                        self.ok(crate::i18n::tr1("已发送 {} 条已勾选条目", sent));
                    }
                    Finish::LimitReached => {
                        self.settings.multi.loop_enabled = false;
                        self.mark_settings_dirty();
                        // The passes are done; the next run starts from zero.
                        self.multi_cycles = 0;
                        self.ok(crate::i18n::tr1("循环发送已完成 {} 次", cycles));
                    }
                    Finish::NoEntries => {
                        self.settings.multi.loop_enabled = false;
                        self.mark_settings_dirty();
                        self.warn(tr("没有已勾选的发送条目"));
                    }
                    Finish::LinkClosed => {
                        self.settings.multi.loop_enabled = false;
                        self.mark_settings_dirty();
                        self.warn(tr("串口已关闭，多条发送已停止"));
                    }
                    // The caller that stopped it has already said why.
                    Finish::Stopped => {
                        self.settings.multi.loop_enabled = false;
                        self.mark_settings_dirty();
                    }
                }
            }
            EngineEvent::TimedSent { bytes } => {
                self.echo_sent(&bytes);
                // 定时发送 used to go through `send_once`, which remembered
                // the buffer; the engine sends a snapshot, so remember it here.
                let buffer = self.settings.send.buffer.clone();
                if self.settings.send.history.first() != Some(&buffer) {
                    self.settings.send.remember(&buffer);
                    self.mark_settings_dirty();
                }
            }
            EngineEvent::FileProgress { sent, total } => {
                if let Some(view) = self.file_send.as_mut() {
                    view.sent = sent;
                    view.total = total;
                }
            }
            EngineEvent::FileFinished { total } => {
                self.file_send = None;
                self.ok(crate::i18n::tr1("文件发送完成（{} 字节）", total));
            }
            EngineEvent::FileStopped { reason } => {
                let done = self.file_send.take();
                match (reason, done) {
                    (FileEnd::Aborted, Some(view)) => self.warn(crate::i18n::tr2(
                        "已终止文件发送（{}，剩余 {} 字节）",
                        &view.path,
                        view.remaining(),
                    )),
                    _ => self.warn(tr("串口已关闭，文件发送中止")),
                }
            }
            EngineEvent::ProtocolWrite {
                bytes,
                sequence,
                attempt,
            } => self.log_protocol(
                Level::Info,
                crate::i18n::tr3(
                    "→ 帧 #{}（第 {} 次）: {}",
                    sequence,
                    attempt,
                    crate::hex::to_hex_string(&bytes, true),
                ),
            ),
            EngineEvent::Protocol(event) => self.apply_protocol_event(event),
            EngineEvent::ProtocolState { running, task } => {
                self.protocol_running = running;
                self.protocol_task = task;
                if !running {
                    self.protocol_progress = None;
                }
            }
            EngineEvent::WriteRefused { what, error } => {
                if what == WriteKind::Multi {
                    // The engine holds the entry and retries; nothing is being
                    // waited out, so the countdown must not keep drawing.
                    self.multi_wait = None;
                }
                self.error(error);
            }
        }
    }

    /// Push new protocol settings to the engine.
    pub(crate) fn set_protocol_config(&mut self, config: ProtocolConfig) {
        self.engine.send(Command::ProtocolConfig(config));
    }

    /// Hand a protocol transfer to the engine.
    pub(crate) fn begin_protocol(&mut self, kind: TaskKind, data: Vec<u8>) {
        // Claim it now: bytes are forwarded to the engine only while it is
        // running (or the panel is visible), and the engine's confirmation
        // arrives a frame later.
        self.protocol_running = true;
        self.protocol_task = Some(kind);
        self.sync_engine_link();
        self.engine.send(Command::ProtocolStart {
            kind,
            data,
            now: Instant::now(),
        });
    }

    /// Stop the running protocol transfer.
    pub(crate) fn stop_protocol(&mut self, reason: &str) {
        self.engine.send(Command::ProtocolStop(reason.to_owned()));
    }

    fn apply_protocol_event(&mut self, event: ProtocolEvent) {
        match event {
            ProtocolEvent::Sent { .. } | ProtocolEvent::Retransmit { .. } => {
                // Already reported by the engine as `ProtocolWrite`.
            }
            ProtocolEvent::Acknowledged {
                sequence, attempt, ..
            } => {
                self.protocol_progress = None;
                self.log_protocol(
                    Level::Success,
                    crate::i18n::tr2("✓ 收到应答 #{}（第 {} 次尝试）", sequence, attempt),
                );
            }
            ProtocolEvent::NoResponse { sequence } => {
                self.protocol_progress = None;
                self.log_protocol(
                    Level::Error,
                    crate::i18n::tr1("✗ 帧 #{} 设备无响应，已停止发送", sequence),
                );
            }
            ProtocolEvent::Response { frame } => {
                let text = self.format_protocol_frame(&frame);
                self.log_protocol(Level::Info, format!("← {text}"));
            }
            ProtocolEvent::Malformed { bytes, error } => {
                self.log_protocol(
                    Level::Warning,
                    crate::i18n::tr2(
                        "← 无效响应 [{}]：{}",
                        crate::hex::to_hex_string(&bytes, true),
                        error,
                    ),
                );
            }
            ProtocolEvent::FileProgress { sent, total } => {
                self.protocol_progress = Some((sent, total));
            }
            ProtocolEvent::FileFinished { total } => {
                self.protocol_progress = None;
                self.log_protocol(
                    Level::Success,
                    crate::i18n::tr1("文件传输完成，共 {} 字节", total),
                );
            }
            ProtocolEvent::Stopped(reason) => {
                self.protocol_progress = None;
                self.log_protocol(Level::Warning, reason);
            }
        }
    }

    pub(crate) fn format_protocol_frame(&self, frame: &crate::protocol::ReceivedFrame) -> String {
        if self.settings.protocol.show_raw {
            crate::hex::to_hex_string(&frame.raw, true)
        } else {
            crate::i18n::tr_fmt(
                "地址 {} 功能 {} 序列 {} 数据[{}] {}",
                &[
                    format!("{:02X}", frame.address),
                    format!("{:02X}", frame.function),
                    format!("{:02X}", frame.sequence),
                    frame.data.len().to_string(),
                    crate::hex::to_hex_string(&frame.data, true),
                ],
            )
        }
    }

    pub(crate) fn log_protocol(&mut self, level: Level, text: String) {
        let stamp = chrono::Local::now().format("%H:%M:%S%.3f").to_string();
        self.protocol_log
            .push(ProtocolLogLine { level, text, stamp });
        if self.protocol_log.len() > 500 {
            self.protocol_log.remove(0);
        }
    }

    // -- multi-send ---------------------------------------------------------

    /// Start sending every checked entry, in order.
    ///
    /// `looping` repeats the sequence until stopped or the configured pass
    /// limit is reached; each entry's own delay paces it.  The engine owns the
    /// run from here on, so minimising the window no longer pauses it.
    pub(crate) fn start_multi_run(&mut self, looping: bool) {
        if !self.link.is_open() {
            self.error(tr("串口未打开"));
            self.settings.multi.loop_enabled = false;
            return;
        }
        self.sync_engine_link();
        self.sync_engine_inputs();
        self.multi_active = true;
        self.multi_wait = None;
        self.multi_sent = None;
        self.multi_cycles = 0;
        self.engine.send(Command::StartMulti {
            looping,
            now: Instant::now(),
        });
    }

    /// Abandon any sequence in progress.
    ///
    /// The loop switch is a run state rather than a preference, so stopping the
    /// run clears it too — otherwise the box stays ticked after the port is
    /// closed and reads as "still looping" with nothing running.
    pub(crate) fn stop_multi_run(&mut self, level: Level, reason: &str) {
        if self.multi_active {
            self.engine.send(Command::StopMulti);
            self.settings.multi.loop_enabled = false;
            self.message(level, reason.to_owned());
        }
    }

    pub(crate) fn multi_run_active(&self) -> bool {
        self.multi_active
    }

    /// The entry the running multi-send sent most recently, if any.
    pub(crate) fn multi_run_sent(&self) -> Option<SentEntry> {
        self.multi_sent
    }

    /// The delay countdown the running multi-send is in, if any.
    ///
    /// The duration comes from the entry's live `delay_ms` on every call, so
    /// editing the field while the run waits retimes the bar in the same frame
    /// and matches the deadline the engine computed.
    pub(crate) fn multi_delay_countdown(&self, now: Instant) -> Option<MultiCountdown> {
        let wait = self.multi_wait.as_ref()?;
        let total_ms = self.settings.multi.delay_after(wait.index);
        if total_ms == 0 {
            return None;
        }
        let total = Duration::from_millis(total_ms);
        let remaining = total.saturating_sub(now.saturating_duration_since(wait.started_at));
        Some(MultiCountdown {
            index: wait.index,
            remaining: remaining.as_secs_f32() / total.as_secs_f32(),
            remaining_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
        })
    }

    pub(crate) fn send_multi_entry(&mut self, index: usize, from_loop: bool) -> MultiSendOutcome {
        let Some(entry) = self.settings.multi.entry(index) else {
            return MultiSendOutcome::Skipped;
        };
        if !entry.is_sendable() {
            if !from_loop {
                self.warn(crate::i18n::tr1("条目 {} 为空", index));
            }
            return MultiSendOutcome::Skipped;
        }
        let encoded = match self.settings.multi.encode_entry(entry) {
            Ok(bytes) => bytes,
            Err(err) => {
                self.error(crate::i18n::tr2("条目 {} 编码失败: {}", index, err));
                return MultiSendOutcome::Skipped;
            }
        };
        let label = index.to_string();
        if self.send_multi_entry_bytes(encoded, &crate::i18n::tr1("发送条目 {}", label)) {
            MultiSendOutcome::Sent
        } else {
            MultiSendOutcome::Refused
        }
    }

    fn send_multi_entry_bytes(&mut self, bytes: Vec<u8>, what: &str) -> bool {
        if !self.link.is_open() {
            self.error(format!("{}: {}", tr("串口未打开"), what));
            return false;
        }
        match self.link.send(bytes.clone()) {
            Ok(()) => {
                self.echo_sent(&bytes);
                true
            }
            Err(err) => {
                self.error(err);
                false
            }
        }
    }

    /// Rebuild the per-row editors after a structural change to the list.
    pub(crate) fn rebuild_multi_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.multi_subs.clear();
        self.multi_inputs.clear();
        for index in 0..self.settings.multi.entries.len() {
            let (text, note, delay) = {
                let entry = &self.settings.multi.entries[index];
                (
                    entry.text.clone(),
                    entry.note.clone(),
                    entry.delay_ms.to_string(),
                )
            };
            let text_input = cx.new(|cx| InputState::new(window, cx).default_value(text));
            let note_input = cx.new(|cx| InputState::new(window, cx).default_value(note));
            let delay_input = cx.new(|cx| InputState::new(window, cx).default_value(delay));
            self.multi_subs.push(cx.subscribe_in(
                &text_input,
                window,
                move |this, state, event, _window, cx| {
                    if matches!(event, InputEvent::Change)
                        && let Some(entry) = this.settings.multi.entries.get_mut(index)
                    {
                        entry.text = state.read(cx).value().to_string();
                        this.mark_settings_dirty();
                    }
                },
            ));
            self.multi_subs.push(cx.subscribe_in(
                &note_input,
                window,
                move |this, state, event, _window, cx| {
                    if matches!(event, InputEvent::Change)
                        && let Some(entry) = this.settings.multi.entries.get_mut(index)
                    {
                        entry.note = state.read(cx).value().to_string();
                        this.mark_settings_dirty();
                    }
                },
            ));
            self.multi_subs.push(cx.subscribe_in(
                &delay_input,
                window,
                move |this, state, event, _window, cx| {
                    if matches!(event, InputEvent::Change)
                        && let Ok(value) = state.read(cx).value().trim().parse::<u64>()
                        && let Some(entry) = this.settings.multi.entries.get_mut(index)
                    {
                        entry.delay_ms = value.min(crate::multi::MAX_DELAY_MS);
                        this.mark_settings_dirty();
                    }
                },
            ));
            self.multi_inputs.push(MultiRowInputs {
                text: text_input,
                note: note_input,
                delay: delay_input,
            });
        }
    }

    /// Push the current settings into the row editors (after import or reset).
    pub(crate) fn sync_multi_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (index, row) in self.multi_inputs.iter().enumerate() {
            let Some(entry) = self.settings.multi.entries.get(index) else {
                break;
            };
            let (text, note, delay) = (
                entry.text.clone(),
                entry.note.clone(),
                entry.delay_ms.to_string(),
            );
            row.text
                .update(cx, |state, cx| state.set_value(text, window, cx));
            row.note
                .update(cx, |state, cx| state.set_value(note, window, cx));
            row.delay
                .update(cx, |state, cx| state.set_value(delay, window, cx));
        }
    }

    /// Rebuild the keyword-rule editors after the rule list changes.
    pub(crate) fn rebuild_highlight_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.highlight_subs.clear();
        self.highlight_inputs.clear();
        for index in 0..self.settings.highlights.rules.len() {
            let rule = &self.settings.highlights.rules[index];
            let text = rule.text.clone();
            let color = rule_hsla(rule.color);
            let text_input = cx.new(|cx| InputState::new(window, cx).default_value(text));
            // The picker owns the row's colour: its swatch is the control, and
            // every commit (palette, slider or hex typed inside the popup)
            // arrives as one event.
            let color_input = cx.new(|cx| ColorPickerState::new(window, cx).default_value(color));
            self.highlight_subs.push(cx.subscribe_in(
                &text_input,
                window,
                move |this, state, event, _window, cx| {
                    if matches!(event, InputEvent::Change)
                        && let Some(rule) = this.settings.highlights.rules.get_mut(index)
                    {
                        rule.text = state.read(cx).value().to_string();
                        this.mark_settings_dirty();
                    }
                },
            ));
            self.highlight_subs.push(cx.subscribe_in(
                &color_input,
                window,
                move |this, _state, event: &ColorPickerEvent, _window, cx| {
                    if let ColorPickerEvent::Change(Some(color)) = event
                        && let Some(rule) = this.settings.highlights.rules.get_mut(index)
                    {
                        rule.color = rule_rgb(*color);
                        this.mark_settings_dirty();
                        cx.notify();
                    }
                },
            ));
            self.highlight_inputs.push(HighlightRowInputs {
                text: text_input,
                color: color_input,
            });
        }
    }

    pub(crate) fn add_highlight_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings
            .highlights
            .rules
            .push(crate::highlight::HighlightRule::default());
        self.rebuild_highlight_inputs(window, cx);
        self.mark_settings_dirty();
    }

    pub(crate) fn remove_highlight_rule(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index < self.settings.highlights.rules.len() {
            self.settings.highlights.rules.remove(index);
            self.rebuild_highlight_inputs(window, cx);
            self.mark_settings_dirty();
        }
    }

    /// Push the current settings back into every editor after a reset/import.
    pub(crate) fn sync_all_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let send = self.settings.send.buffer.clone();
        self.send_input
            .update(cx, |state, cx| state.set_value(send, window, cx));
        let protocol = self.settings.protocol_data.clone();
        self.protocol_input
            .update(cx, |state, cx| state.set_value(protocol, window, cx));
        let values = [
            (
                self.inputs.send_period.clone(),
                self.settings.send.period_ms.to_string(),
            ),
            (
                self.inputs.loop_count.clone(),
                self.settings
                    .multi
                    .loop_count
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
            ),
            (
                self.inputs.protocol_address.clone(),
                self.settings.protocol.address.to_string(),
            ),
            (
                self.inputs.protocol_function.clone(),
                self.settings.protocol.function.to_string(),
            ),
            (
                self.inputs.protocol_period.clone(),
                self.settings.protocol.frame_period_ms.to_string(),
            ),
            (
                self.inputs.protocol_retries.clone(),
                self.settings.protocol.max_retries.to_string(),
            ),
            (
                self.inputs.protocol_data_len.clone(),
                self.settings.protocol.max_data_len.to_string(),
            ),
            (
                self.inputs.max_rows.clone(),
                self.settings.max_rows.to_string(),
            ),
            (
                self.inputs.max_raw_mb.clone(),
                (self.settings.max_raw / (1024 * 1024)).to_string(),
            ),
            (
                self.inputs.log_fg.clone(),
                hex_color(self.settings.log_colors.foreground),
            ),
            (
                self.inputs.log_bg.clone(),
                hex_color(self.settings.log_colors.background),
            ),
            (
                self.inputs.log_dir.clone(),
                self.settings.log_file.directory.clone(),
            ),
            (
                self.inputs.log_pattern.clone(),
                self.settings.log_file.pattern.clone(),
            ),
        ];
        for (entity, value) in values {
            entity.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.sync_multi_inputs(window, cx);
    }

    /// Run a menu or toolbar command.
    pub(crate) fn apply_action(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            Action::TogglePort => self.toggle_port(),
            Action::RefreshPorts => self.refresh_ports(),
            Action::SaveReceived => self.save_received(false),
            Action::SaveRaw => self.save_received(true),
            Action::Quit => {
                cx.quit();
                return;
            }
            Action::CopySelection => self.copy_log_selection(cx),
            Action::SelectAll => self.select_all_log(),
            Action::ClearReceive => self.clear_receive(),
            Action::ClearSend => {
                self.settings.send.buffer.clear();
                self.send_input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.tx_bytes = 0;
                self.rx_bytes = 0;
                self.mark_settings_dirty();
                self.info(tr("已清除发送区与收发计数"));
            }
            Action::ResetSettings => self.open_reset_confirm(window, cx),
            Action::ToggleConfigPanel => {
                self.settings.show_config_panel = !self.settings.show_config_panel;
                if self.settings.show_config_panel && self.settings.left_panel_width < 180.0 {
                    self.settings.left_panel_width = 300.0;
                }
                let width = self.settings.left_panel_width;
                self.main_split.update(cx, |state, cx| {
                    if state.sizes().len() >= 3 {
                        state.resize_panel(0, px(width), window, cx);
                    }
                });
                self.mark_settings_dirty();
            }
            Action::ToggleToolPanel => {
                self.settings.show_tool_panel = !self.settings.show_tool_panel;
                if self.settings.show_tool_panel && self.settings.right_panel_width < 180.0 {
                    self.settings.right_panel_width = 320.0;
                }
                let width = self.settings.right_panel_width;
                self.main_split.update(cx, |state, cx| {
                    if state.sizes().len() >= 3 {
                        // The last panel's own size is the one being restored;
                        // driving it directly lets the centre column give up
                        // exactly the difference, whatever the collapsed layout
                        // left behind.
                        state.resize_panel(2, px(width), window, cx);
                    }
                });
                self.mark_settings_dirty();
            }
            Action::ToggleSendArea => {
                self.settings.show_send_area = !self.settings.show_send_area;
                if self.settings.show_send_area && self.settings.send_area_height < 120.0 {
                    self.settings.send_area_height = 196.0;
                }
                let height = self.settings.send_area_height;
                self.center_split.update(cx, |state, cx| {
                    let sizes = state.sizes();
                    if sizes.len() >= 2 {
                        let total: f32 = sizes.iter().map(|size| f32::from(*size)).sum();
                        state.resize_panel(0, px((total - height).max(1.0)), window, cx);
                    }
                });
                self.mark_settings_dirty();
            }
            Action::SetTextMode => {
                let mut options = self.settings.display;
                options.mode = crate::logstore::ViewMode::Text;
                self.set_display_options(options);
            }
            Action::SetHexMode => {
                let mut options = self.settings.display;
                options.mode = crate::logstore::ViewMode::Hex;
                self.set_display_options(options);
            }
            Action::SetHexStyle(style) => {
                let mut options = self.settings.display;
                options.mode = crate::logstore::ViewMode::Hex;
                options.hex_style = style;
                self.set_display_options(options);
            }
            Action::SetHexPerRow(count) => {
                let mut options = self.settings.display;
                options.hex_bytes_per_row = count.clamp(1, 64);
                self.set_display_options(options);
            }
            Action::ToggleUpperHex => {
                let mut options = self.settings.display;
                options.upper_hex = !options.upper_hex;
                self.set_display_options(options);
            }
            Action::ToggleMarkers => {
                let mut options = self.settings.display;
                options.markers = !options.markers;
                self.set_display_options(options);
            }
            Action::ToggleTimestamp => {
                let mut options = self.settings.display;
                options.timestamp = !options.timestamp;
                self.set_display_options(options);
            }
            Action::ToggleWrap => {
                let mut options = self.settings.display;
                options.wrap = !options.wrap;
                self.set_display_options(options);
            }
            Action::ToggleAutoScroll => {
                let value = !self.settings.auto_scroll;
                self.set_auto_scroll(value);
            }
            Action::ToggleEcho => {
                self.settings.echo_sent = !self.settings.echo_sent;
                self.mark_settings_dirty();
            }
            Action::TogglePause => {
                if self.show_paused {
                    self.resume_display();
                } else {
                    self.show_paused = true;
                }
            }
            Action::SendFile => self.pick_file_to_send(),
            Action::AbortFileSend => self.abort_file_send(),
            Action::UseHistory(index) => {
                if let Some(text) = self.settings.send.history.get(index).cloned() {
                    self.settings.send.buffer = text.clone();
                    self.send_input
                        .update(cx, |state, cx| state.set_value(text, window, cx));
                    self.mark_settings_dirty();
                }
            }
            Action::MultiAdd => {
                self.settings.multi.add_entry();
                self.rebuild_multi_inputs(window, cx);
                self.mark_settings_dirty();
            }
            Action::MultiImport => self.import_multi(window, cx),
            Action::MultiExport => self.export_multi(),
            Action::MultiSendChecked => self.start_multi_run(false),
            Action::MultiRemove(index) => {
                self.settings.multi.remove_entry(index);
                self.rebuild_multi_inputs(window, cx);
                self.mark_settings_dirty();
            }
            Action::MultiSendOne(index) => {
                self.send_multi_entry(index, false);
            }
            Action::MultiMove { from, to } => {
                if !self.multi_run_active() {
                    self.settings.multi.move_entry(from, to);
                    self.rebuild_multi_inputs(window, cx);
                    self.mark_settings_dirty();
                }
            }
            Action::MultiNewlineAll => {
                let all = !self
                    .settings
                    .multi
                    .entries
                    .iter()
                    .all(|entry| entry.newline);
                for entry in &mut self.settings.multi.entries {
                    entry.newline = all;
                }
                self.mark_settings_dirty();
            }
            Action::ProtocolSingle => self.start_protocol(crate::protocol::TaskKind::Single),
            Action::ProtocolAuto => self.start_protocol(crate::protocol::TaskKind::Auto),
            Action::ProtocolFile => self.start_protocol_file(),
            Action::ProtocolStop => {
                self.stop_protocol(tr("用户已停止传输"));
                self.protocol_progress = None;
            }
            Action::StartLogFile => self.set_log_file_enabled(true),
            Action::StopLogFile => self.set_log_file_enabled(false),
            Action::ShowFontSettings => self.open_font_settings(window, cx),
            Action::ShowLogColors => self.open_log_colors(window, cx),
            Action::ShowHighlight => self.open_highlight(window, cx),
            Action::ShowLogFile => self.open_log_file(window, cx),
            Action::ShowCustomBaud => self.open_custom_baud(window, cx),
            Action::ShowShortcuts => self.open_shortcuts(window, cx),
            Action::ShowAbout => self.open_about(window, cx),
            Action::HighlightAdd => self.add_highlight_rule(window, cx),
            Action::HighlightRemove(index) => self.remove_highlight_rule(index, window, cx),
        }
        cx.notify();
    }

    fn pick_file_to_send(&mut self) {
        if !self.link.is_open() {
            self.error(tr("串口未打开"));
            return;
        }
        if let Some(path) = rfd::FileDialog::new().pick_file() {
            self.start_file_send(path);
        }
    }

    fn import_multi(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("JSON", &["json"])
            .pick_file()
        else {
            return;
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => match self.settings.multi.import_json(&text) {
                Ok(count) => {
                    self.rebuild_multi_inputs(window, cx);
                    self.mark_settings_dirty();
                    self.ok(crate::i18n::tr1("已导入 {} 个条目", count));
                }
                Err(err) => self.error(err),
            },
            Err(err) => self.error(crate::i18n::tr1("读取文件失败: {}", err)),
        }
    }

    fn export_multi(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("xcom-entries.json")
            .add_filter("JSON", &["json"])
            .save_file()
        else {
            return;
        };
        match self.settings.multi.export_json() {
            Ok(text) => match std::fs::write(&path, text) {
                Ok(()) => self.ok(crate::i18n::tr1("已导出到 {}", path.display())),
                Err(err) => self.error(crate::i18n::tr1("写入失败: {}", err)),
            },
            Err(err) => self.error(err),
        }
    }

    fn start_protocol(&mut self, kind: crate::protocol::TaskKind) {
        let raw = self.settings.protocol_data.clone();
        let data = if raw.trim().is_empty() {
            Vec::new()
        } else {
            match crate::hex::parse(&raw) {
                Ok(bytes) => bytes,
                Err(err) => {
                    self.error(crate::i18n::tr1("数据格式错误: {}", err));
                    return;
                }
            }
        };
        if data.is_empty() {
            self.warn(tr("请先输入要发送的数据"));
            return;
        }
        self.protocol_log.clear();
        if kind != TaskKind::File {
            self.begin_protocol(kind, data);
        }
        self.info(crate::i18n::tr1("已启动{}", tr(kind.label())));
    }

    fn start_protocol_file(&mut self) {
        let Some(path) = rfd::FileDialog::new().pick_file() else {
            return;
        };
        match std::fs::read(&path) {
            Ok(data) => {
                self.protocol_log.clear();
                self.begin_protocol(TaskKind::File, data);
                self.info(crate::i18n::tr1("已启动文件传输: {}", path.display()));
            }
            Err(err) => self.error(crate::i18n::tr1("读取文件失败: {}", err)),
        }
    }

    // -- choices ------------------------------------------------------------

    pub(crate) fn apply_choice(&mut self, choice: Choice, cx: &mut Context<Self>) {
        match choice {
            Choice::Port(name) => self.settings.serial.port = name,
            Choice::Baud(rate) => {
                self.settings.serial.baud = rate;
                self.engine.send(Command::ProtocolBaud(rate));
            }
            Choice::DataBits(value) => self.settings.serial.data_bits = value,
            Choice::Parity(value) => self.settings.serial.parity = value,
            Choice::StopBits(value) => self.settings.serial.stop_bits = value,
            Choice::Flow(value) => self.settings.serial.flow = value,
            Choice::Encoding(choice) => self.set_encoding(choice),
            Choice::TxEncoding(choice) => self.settings.tx_encoding = choice,
            Choice::Theme(theme) => {
                self.settings.theme = theme;
                self.applied_theme = None;
            }
            Choice::Language(lang) => {
                crate::i18n::set_lang(lang);
                self.settings.lang = Some(lang);
                self.applied_lang = None;
            }
            Choice::Checksum(kind) => {
                self.settings.protocol.checksum = kind;
                self.set_protocol_config(self.settings.protocol.clone());
            }
            Choice::UiFont(family) => {
                self.settings.fonts.ui_family = family;
                self.applied_fonts = None;
            }
            Choice::ReceiveFont(family) => self.settings.fonts.receive_family = family,
            Choice::SendFont(family) => self.settings.fonts.send_family = family,
            Choice::UiSize(size) => {
                self.settings.fonts.ui_size = size.clamp(9.0, 24.0);
                self.applied_fonts = None;
            }
            Choice::ReceiveSize(size) => self.settings.fonts.receive_size = size.clamp(8.0, 32.0),
            Choice::SendSize(size) => self.settings.fonts.send_size = size.clamp(8.0, 32.0),
            Choice::LineSpacing(spacing) => {
                self.settings.line_spacing = spacing.clamp(
                    crate::settings::LINE_SPACING_MIN,
                    crate::settings::LINE_SPACING_MAX,
                )
            }
        }
        self.mark_settings_dirty();
        cx.notify();
    }

    /// Apply the factory defaults everywhere.
    pub(crate) fn apply_default_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.log_file.stop();
        self.settings = crate::settings::Settings::default();
        self.log
            .set_limits(self.settings.max_rows, self.settings.max_raw);
        self.log.set_options(self.settings.display);
        crate::i18n::set_lang(crate::i18n::system_lang());
        self.applied_theme = None;
        self.applied_fonts = None;
        self.rebuild_multi_inputs(window, cx);
        self.rebuild_highlight_inputs(window, cx);
        self.sync_all_inputs(window, cx);
        self.mark_settings_dirty();
        self.info(tr("已恢复默认设置"));
    }

    // -- files --------------------------------------------------------------

    pub(crate) fn save_received(&mut self, raw: bool) {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(if raw { "xcom-raw.bin" } else { "xcom.log" })
            .save_file()
        else {
            return;
        };
        let data = if raw {
            self.log.raw().to_vec()
        } else {
            self.log.render_all().into_bytes()
        };
        match std::fs::write(&path, &data) {
            Ok(()) => self.ok(crate::i18n::tr2(
                "已保存 {} 字节到 {}",
                data.len(),
                path.display(),
            )),
            Err(err) => self.error(crate::i18n::tr1("保存失败: {}", err)),
        }
    }

    pub(crate) fn copy_log_selection(&mut self, cx: &mut App) {
        if let Some(text) = self.log_view.selected_text(&self.log) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.info(tr("已复制选中内容到剪贴板"));
        } else {
            self.warn(tr("没有可复制的内容"));
        }
    }

    pub(crate) fn select_all_log(&mut self) {
        self.log_view.select_all(&self.log);
    }

    // -- appearance ---------------------------------------------------------

    fn apply_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A theme reload rebuilds the bundled defaults; `theme::apply` puts the
        // frame radius back on top of them.
        if self.applied_theme != Some(self.settings.theme) {
            crate::theme::apply(cx, self.settings.theme);
            self.applied_theme = Some(self.settings.theme);
        }
        let signature = (
            self.settings.fonts.ui_family.clone(),
            self.settings.fonts.ui_size,
        );
        if self.applied_fonts.as_ref() != Some(&signature) {
            crate::theme::set_base_font(
                cx,
                self.settings.fonts.ui_family.as_deref(),
                self.settings.fonts.ui_size,
            );
            self.applied_fonts = Some(signature);
        }
        if self.applied_lang != Some(crate::i18n::lang()) {
            self.applied_lang = Some(crate::i18n::lang());
            window.set_window_title(&crate::i18n::window_title());
        }
        self.note_font_status();

        let size = window.bounds().size;
        let size = [f32::from(size.width), f32::from(size.height)];
        if size[0] > 320.0 && size[1] > 240.0 && self.last_window_size != Some(size) {
            self.last_window_size = Some(size);
            self.settings.window_size = Some(size);
            self.mark_settings_dirty();
        }
    }
}

impl Render for XcomApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.needs_reset {
            self.needs_reset = false;
            self.apply_default_settings(window, cx);
        }
        self.apply_appearance(window, cx);
        let content = crate::ui::panels::render(self, window, cx);
        div()
            .id("xcom-root")
            .key_context(APP_CONTEXT)
            .size_full()
            .on_action(cx.listener(|this, _: &Send, _, cx| {
                this.send_once();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &TogglePort, _, cx| {
                this.toggle_port();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &RefreshPorts, _, cx| {
                this.refresh_ports();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SaveLog, _, cx| {
                this.save_received(false);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SaveRawLog, _, cx| {
                this.save_received(true);
                cx.notify();
            }))
            .on_action(cx.listener(|_this, _: &QuitApp, _, cx| {
                cx.quit();
            }))
            .child(content)
    }
}

#[cfg(test)]
pub(crate) mod ui_tests {
    use super::*;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        Modifiers, MouseDownEvent, MouseMoveEvent, MouseUpEvent, TestAppContext, WindowOptions,
    };

    /// Clicks are dispatched through process-wide window state, so two tests
    /// driving a window at the same time can deliver a click to the other
    /// test's window.  Every window test takes this lock; it is cheap because
    /// the tests themselves are short.
    pub(crate) fn ui_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn colour_text_round_trips_and_rejects_junk() {
        assert_eq!(parse_color("#12AB34"), Some([0x12, 0xAB, 0x34]));
        assert_eq!(parse_color("12ab34"), Some([0x12, 0xAB, 0x34]));
        assert_eq!(parse_color("#abc"), Some([0xAA, 0xBB, 0xCC]));
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color("not a colour"), None);
        assert_eq!(hex_color([0x0A, 0xFF, 0x10]), "#0AFF10");
    }

    #[gpui_kit::test]
    fn the_main_window_renders_the_panels(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings {
            show_tool_panel: true,
            ..Default::default()
        };
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            for id in [
                "menu-file",
                "menu-view",
                "send",
                "multi-add",
                "tab-protocol",
                "refresh-ports",
            ] {
                assert!(window.find(id).visible(), "{id} was not laid out");
            }
            window.click("tab-protocol", cx);
            assert!(window.find("proto-single").visible());

            // Dialog builders read the retained entity and build real
            // controls; an open/render pass proves that path does not panic.
            view.update(cx, |this, cx| this.open_font_settings(window, cx));
            window.render_frame(cx);
            assert!(window.try_find("font-ui-family").is_some());

            // Menu items run through this path: resolve the entity's current
            // window, update it, then redraw.
            let before = view.read(cx).settings.multi.entries.len();
            crate::ui::panels::run_action(
                view.downgrade(),
                crate::app::Action::MultiAdd,
                window,
                cx,
            );
            window.render_frame(cx);
            assert_eq!(view.read(cx).settings.multi.entries.len(), before + 1);

            // The menu bar rides inside the library's title bar, which owns
            // the window controls, the drag region and the frame's top corners.
            assert!(
                window.try_find("title-bar").is_some(),
                "the header must be the library's title bar"
            );

            window.close_all_dialogs(cx);
            window.render_frame(cx);
            window.click("tab-multi", cx);
            window.click("multi-add", cx);
            assert_eq!(view.read(cx).settings.multi.entries.len(), before + 2);

            // A docked panel leaves a strip that restores it.
            view.update(cx, |this, _| this.settings.show_config_panel = false);
            window.render_frame(cx);
            assert!(window.find("config-strip").visible());
            window.click("config-strip", cx);
            assert!(view.read(cx).settings.show_config_panel);
        })
        .unwrap();
    }

    /// A port remembered from the last session must not be offered once the OS
    /// no longer lists it: it can only fail to open.
    #[gpui_kit::test]
    fn a_remembered_port_is_hidden_when_nothing_is_plugged_in(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        // The label is compared against `tr(...)`, so a parallel i18n test
        // flipping the process language must not slip between render and check.
        let _i18n = crate::i18n::test_lock();
        cx.update(gpui_kit::init);
        let mut settings = crate::settings::Settings::default();
        settings.serial.port = "COM4".to_owned();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        view.update(cx, |app, _| {
            app.ports.set_ports(Vec::new());
            app.select_default_port();
            assert!(
                app.settings.serial.port.is_empty(),
                "the dead port must be dropped, got {:?}",
                app.settings.serial.port
            );
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("port").label(),
                Some(tr("（无可用串口）")),
                "the combo must not offer a port that is gone"
            );
        })
        .expect("render the window");
    }

    /// The serial section keeps the egui layout.
    ///
    /// Two things carried over from main's `layout_tests`: the refresh button
    /// shares the port selector's row (rather than taking one of its own), and
    /// the open button is capped at 168 px and centred 16 px left of the
    /// section, so it reads as a control instead of a separator.
    #[gpui_kit::test]
    fn the_serial_section_matches_the_egui_layout(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            let px = |value: gpui_kit::Pixels| f32::from(value);
            let left = |b: gpui_kit::Bounds<gpui_kit::Pixels>| px(b.origin.x);
            let right = |b: gpui_kit::Bounds<gpui_kit::Pixels>| px(b.origin.x) + px(b.size.width);
            let mid_x =
                |b: gpui_kit::Bounds<gpui_kit::Pixels>| px(b.origin.x) + px(b.size.width) / 2.0;
            let mid_y =
                |b: gpui_kit::Bounds<gpui_kit::Pixels>| px(b.origin.y) + px(b.size.height) / 2.0;

            let row = window.find("serial-open-row").bounds();
            let port = window.find("port").bounds();
            let refresh = window.find("refresh-ports").bounds();
            let toggle = window.find("toggle-port").bounds();

            assert!(
                left(refresh) >= right(port) - 0.5,
                "refresh must sit to the right of the port selector: {refresh:?} vs {port:?}"
            );
            assert!(
                (mid_y(port) - mid_y(refresh)).abs() <= 1.0,
                "refresh must share the port selector's row: {refresh:?} vs {port:?}"
            );

            let offset = mid_x(toggle) - mid_x(row);
            assert!(
                (offset + 16.0).abs() <= 1.0,
                "open button offset should be -16px from the section centre, got {offset:.2}px"
            );
            let width = px(toggle.size.width);
            assert!(
                (96.0..=168.5).contains(&width),
                "open button must stay between 96 and 168px, got {width:.2}px"
            );

            // egui 的 serial_grid：下拉框固定 140px、控件列左对齐，控件
            // 不拉伸到面板右缘。
            let data_bits = window.find("data-bits").bounds();
            let grid = window.find("serial-grid").bounds();
            assert!(
                (px(data_bits.size.width) - 140.0).abs() <= 0.5,
                "the serial combos are egui's fixed 140px wide, got {:.1}px",
                px(data_bits.size.width)
            );
            assert!(
                (left(data_bits) - left(port)).abs() <= 0.5,
                "the control column must align across rows: {data_bits:?} vs {port:?}"
            );
            assert!(
                right(data_bits) + 16.0 <= right(grid),
                "the combos must not stretch to the panel edge: {data_bits:?} vs {grid:?}"
            );
        })
        .unwrap();
    }

    /// The five menu titles sit on one row, left to right.
    #[gpui_kit::test]
    fn menu_titles_share_one_row_in_reading_order(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            let px = |value: gpui_kit::Pixels| f32::from(value);
            let mut previous_right: Option<f32> = None;
            let mut row_y: Option<f32> = None;
            for id in [
                "menu-file",
                "menu-edit",
                "menu-view",
                "menu-tools",
                "menu-help",
            ] {
                let bounds = window.find(id).bounds();
                let mid_y = px(bounds.origin.y) + px(bounds.size.height) / 2.0;
                let left = px(bounds.origin.x);
                let right = left + px(bounds.size.width);

                match row_y {
                    Some(expected) => assert!(
                        (mid_y - expected).abs() <= 1.0,
                        "{id} moved off the menu row: {mid_y:.2} vs {expected:.2}"
                    ),
                    None => row_y = Some(mid_y),
                }
                if let Some(previous) = previous_right {
                    assert!(
                        left >= previous - 0.5,
                        "{id} is not to the right of the previous menu: {left:.2} vs {previous:.2}"
                    );
                }
                previous_right = Some(right);
            }
        })
        .unwrap();
    }

    /// The menu bar *is* the window header.
    ///
    /// On Linux the window controls join this row, which is why it has to be
    /// one row: a title strip stacked above the menus used to push the menu
    /// titles down to y=34 and the panels to y=66.  The headless platform
    /// always reports server decorations, so the controls themselves never
    /// appear here — the row they sit in does.
    #[gpui_kit::test]
    fn the_menu_bar_is_the_window_header(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            let px = |value: gpui_kit::Pixels| f32::from(value);
            // The header is the library's `TitleBar`: one 34px row that owns
            // the window controls, the drag area and the top corner radii.
            let header = window.find("title-bar").bounds();
            let top = px(header.origin.y);
            let bottom = top + px(header.size.height);
            assert!(
                (top - 0.0).abs() <= 0.5,
                "the header must start at the top of the window, got {top:.2}"
            );
            assert!(
                bottom <= 40.0,
                "one header row, not a title strip over a menu bar: {bottom:.2}px"
            );

            // The row also carries the title, so the menu titles sit on the
            // header's vertical centre — the same band the controls use.
            let middle = (top + bottom) / 2.0;
            for id in ["menu-file", "menu-help"] {
                let bounds = window.find(id).bounds();
                let mid_y = px(bounds.origin.y) + px(bounds.size.height) / 2.0;
                assert!(
                    (mid_y - middle).abs() <= 1.0,
                    "{id} is not centred in the header row: {mid_y:.2} vs {middle:.2}"
                );
            }
        })
        .unwrap();
    }

    /// The send toolbar keeps its actions as one group.
    ///
    /// egui decides between "right-aligned on the options row" and "wrapped to
    /// a left-aligned second row"; in both cases the group moves as a unit, so
    /// the first and last action always share a row and never overlap the
    /// options.
    #[gpui_kit::test]
    fn send_toolbar_keeps_the_actions_in_one_group(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            let px = |value: gpui_kit::Pixels| f32::from(value);
            let left = |b: gpui_kit::Bounds<gpui_kit::Pixels>| px(b.origin.x);
            let right = |b: gpui_kit::Bounds<gpui_kit::Pixels>| px(b.origin.x) + px(b.size.width);
            let mid_y =
                |b: gpui_kit::Bounds<gpui_kit::Pixels>| px(b.origin.y) + px(b.size.height) / 2.0;

            let toolbar = window.find("send-toolbar").bounds();
            let actions = window.find("send-actions").bounds();
            let hex = window.find("send-hex").bounds();
            let first = window.find("send").bounds();
            let last = window.find("send-file").bounds();

            assert!(
                (mid_y(first) - mid_y(last)).abs() <= 1.0,
                "the action group split across rows: {first:?} vs {last:?}"
            );

            if (mid_y(actions) - mid_y(hex)).abs() <= 1.0 {
                assert!(
                    (right(toolbar) - right(actions)).abs() <= 1.5,
                    "actions should hug the right edge when they fit: {actions:?} in {toolbar:?}"
                );
            } else {
                assert!(
                    (left(actions) - left(toolbar)).abs() <= 1.5,
                    "a wrapped action group should start at the left edge: {actions:?}"
                );
            }

            assert!(
                left(actions) >= right(hex) - 0.5 || mid_y(actions) > mid_y(hex) + 1.0,
                "actions overlap the options: {actions:?} vs {hex:?}"
            );
        })
        .unwrap();
    }

    /// The 串口设置 header collapses the serial fields, like egui's
    /// `CollapsingHeader` with `default_open(true)`.
    #[gpui_kit::test]
    fn the_serial_section_collapses_and_expands(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("port").is_some(),
                "the section starts expanded"
            );

            window.click("serial-section", cx);
            window.render_frame(cx);
            assert!(
                window.try_find("port").is_none(),
                "collapsing must hide the serial fields"
            );
            // The statistics block is outside the section and stays visible.
            assert!(window.try_find("serial-section").is_some());

            window.click("serial-section", cx);
            window.render_frame(cx);
            assert!(
                window.try_find("port").is_some(),
                "expanding must bring the serial fields back"
            );
        })
        .unwrap();
    }

    /// The statistics section collapses and expands like the serial one.
    #[gpui_kit::test]
    fn the_stats_section_collapses_and_expands(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("stats-body").is_some(),
                "the statistics start expanded, like egui's CollapsingHeader"
            );

            window.click("stats-section", cx);
            window.render_frame(cx);
            assert!(
                window.try_find("stats-body").is_none(),
                "collapsing must hide the counters"
            );
            // The serial section is a section of its own and stays as it was.
            assert!(window.try_find("port").is_some());

            window.click("stats-section", cx);
            window.render_frame(cx);
            assert!(
                window.try_find("stats-body").is_some(),
                "expanding must bring the counters back"
            );
        })
        .unwrap();
    }

    /// The statistics read out in a column, the way egui's `Grid` lays them
    /// out: every value starts where the inputs below it start, directly after
    /// the widest label — not pinned to the panel's right edge.
    #[gpui_kit::test]
    fn the_statistics_values_share_the_input_column(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let body = window.find("stats-body").bounds();
            let tx = window.find("stats-value-tx").bounds();
            let rx = window.find("stats-value-rx").bounds();
            let retained = window.find("stats-value-bytes").bounds();
            let max_rows = window.find("stats-value-max-rows").bounds();
            let left = |bounds: gpui_kit::Bounds<gpui_kit::Pixels>| f32::from(bounds.origin.x);

            assert!(
                (left(tx) - left(rx)).abs() < 0.5
                    && (left(tx) - left(retained)).abs() < 0.5
                    && (left(tx) - left(max_rows)).abs() < 0.5,
                "every value must start at the same x: tx {tx:?}, rx {rx:?}, \
                 retained {retained:?}, max rows {max_rows:?}"
            );
            let panel_right = f32::from(body.origin.x) + f32::from(body.size.width);
            assert!(
                left(tx) < panel_right - 40.0,
                "the values must not be right aligned against the panel edge: \
                 value starts at {:.1}, panel ends at {panel_right:.1}",
                left(tx)
            );
        })
        .unwrap();
    }

    /// A window whose frame the compositor draws keeps square corners: the
    /// library only rounds a frame it draws itself, so the theme's radius
    /// (`theme::WINDOW_CORNER_RADIUS`) turns into zero here.
    #[gpui_kit::test]
    fn a_compositor_decorated_window_keeps_square_corners(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            use gpui_kit::component::ActiveTheme as _;
            assert_eq!(
                cx.theme().window_radius,
                px(crate::theme::WINDOW_CORNER_RADIUS),
                "the app must state the frame radius explicitly; the bundled default is zero"
            );
            assert!(
                matches!(window.window_decorations(), gpui_kit::Decorations::Server),
                "the headless window is server decorated, so it never draws a frame"
            );
            let radii = gpui_kit::component::window_corner_radii(window, cx);
            assert_eq!(
                (
                    radii.top_left,
                    radii.top_right,
                    radii.bottom_left,
                    radii.bottom_right
                ),
                (px(0.0), px(0.0), px(0.0), px(0.0)),
                "a server-decorated frame must stay square"
            );
        })
        .unwrap();
    }

    /// The send box fills the send area, the area spans the center column,
    /// and the action buttons end at the area's right edge rather than
    /// trailing the options.
    #[gpui_kit::test]
    fn the_send_area_fills_its_height_and_right_aligns_the_actions(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);

            let px = |value: gpui_kit::Pixels| f32::from(value);
            let area = window.find("send-area").bounds();
            let input = window.find("send-input-box").bounds();
            let actions = window.find("send-actions").bounds();
            let log = window.find("log-scroll").bounds();

            // The send area is a child of the same resizable panel column as
            // the log, so its right edge is the column's right edge.  Without
            // `w_full` it hugs its content and leaves a blank strip.
            let area_right = px(area.origin.x) + px(area.size.width);
            let log_right = px(log.origin.x) + px(log.size.width);
            assert!(
                (area_right - log_right).abs() <= 1.0,
                "the send area ends {:.2}px short of the center column's right edge",
                log_right - area_right
            );

            // The send box and the action group both sit inside the area's
            // 8 px padding, so their right edges line up with each other.
            let area_bottom = px(area.origin.y) + px(area.size.height);
            let input_right = px(input.origin.x) + px(input.size.width);
            let input_bottom = px(input.origin.y) + px(input.size.height);
            let actions_right = px(actions.origin.x) + px(actions.size.width);

            assert!(
                (input_right - actions_right).abs() <= 2.0,
                "the actions end {:.2}px away from the send box's right edge",
                input_right - actions_right
            );
            assert!(
                (area_bottom - 8.0 - input_bottom).abs() <= 2.0,
                "the send box stops {:.2}px above the area's bottom",
                area_bottom - input_bottom
            );
            assert!(
                px(input.size.height) >= 56.0,
                "the send box must take the leftover height, got {:.2}px",
                px(input.size.height)
            );
            // The box spans the area's width too: it must not hug the
            // toolbar's content width.
            let input_width = px(input.size.width);
            let area_width = px(area.size.width);
            assert!(
                input_width >= area_width - 17.0,
                "the send box is {:.2}px narrower than the padded area",
                area_width - input_width
            );
        })
        .unwrap();
    }

    /// The send row's actions read 清除发送, 历史, 发送文件, 发送 — the one that
    /// sends sits at the group's trailing edge, after the ones that prepare it.
    #[gpui_kit::test]
    fn the_send_actions_follow_the_egui_order(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let px = |value: gpui_kit::Pixels| f32::from(value);
            let order: [(&str, f32); 4] = [
                (
                    "clear-send",
                    px(window.find("clear-send").bounds().origin.x),
                ),
                ("history", px(window.find("history").bounds().origin.x)),
                ("send-file", px(window.find("send-file").bounds().origin.x)),
                ("send", px(window.find("send").bounds().origin.x)),
            ];
            assert!(
                order.windows(2).all(|pair| pair[0].1 < pair[1].1),
                "the send actions are out of order: {order:?}"
            );
        })
        .unwrap();
    }

    /// The keyword table scrolls inside the dialog while its add row stays put.
    #[gpui_kit::test]
    fn the_highlight_add_row_stays_at_the_bottom(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| {
                app.settings.highlights.rules = vec![Default::default(); 2];
                app.open_highlight(window, cx);
            });
            window.render_frame(cx);
            let few = window.find("hl-add").bounds();

            window.close_all_dialogs(cx);
            window.render_frame(cx);

            view.update(cx, |app, cx| {
                app.settings.highlights.rules = vec![Default::default(); 30];
                app.open_highlight(window, cx);
            });
            window.render_frame(cx);
            let many = window.find("hl-add").bounds();
            let body = window.find("hl-body").bounds();
            let bottom = f32::from(body.origin.y) + f32::from(body.size.height);

            assert!(
                f32::from(many.origin.y) + f32::from(many.size.height) <= bottom + 1.0,
                "the add row left the dialog: {many:?} in {body:?}"
            );
            assert!(
                bottom - (f32::from(many.origin.y) + f32::from(many.size.height)) <= 14.0,
                "the add row should be the dialog's last row: {many:?} in {body:?}"
            );
            assert!(
                (f32::from(many.origin.y) - f32::from(few.origin.y)).abs() <= 1.0,
                "the add row moved with the rule count: {few:?} -> {many:?}"
            );
            // The rule past the first page is laid out beyond the scroll area,
            // which is the list scrolling instead of the dialog growing.
            let row = window
                .try_find(("hl-enabled", 29usize))
                .expect("every rule row is laid out");
            assert!(
                f32::from(row.bounds().origin.y) > bottom,
                "the last rule should be scrolled out of view: {:?}",
                row.bounds()
            );
        })
        .unwrap();
    }

    /// A footer 关闭 button is the one thing the egui windows never had: every
    /// settings window closes from its title row, so no visible text reads
    /// 关闭.
    fn dialog_shows_footer_close(window: &gpui_kit::Window) -> bool {
        gpui_kit::base::test_support::texts(window)
            .into_iter()
            .any(|text| text.visible() && text.text() == "关闭")
    }

    /// Dialogs follow the pointer when their title row is dragged, the way the
    /// egui windows moved, and the row stays inside the viewport however far
    /// the pointer goes.  Reopening a window centres it again, as main's
    /// `center_on_open` did.
    #[gpui_kit::test]
    fn dialogs_follow_a_title_row_drag(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            let to_f32 = |value: gpui_kit::Pixels| f32::from(value);
            view.update(cx, |app, cx| app.open_highlight(window, cx));
            window.render_frame(cx);

            let before = window.find("surface").bounds();
            let header = window.find("dialog-header").bounds();
            let center = gpui_kit::point(
                gpui_kit::px(to_f32(header.origin.x) + to_f32(header.size.width) / 2.),
                gpui_kit::px(to_f32(header.origin.y) + to_f32(header.size.height) / 2.),
            );
            window.drag(
                center,
                center + gpui_kit::point(gpui_kit::px(40.), gpui_kit::px(30.)),
                cx,
            );
            window.render_frame(cx);
            let after = window.find("surface").bounds();
            assert!(
                (to_f32(after.origin.x) - to_f32(before.origin.x) - 40.).abs() <= 1.,
                "a 40 px right drag moved the window {:.1}px",
                to_f32(after.origin.x) - to_f32(before.origin.x)
            );
            assert!(
                (to_f32(after.origin.y) - to_f32(before.origin.y) - 30.).abs() <= 1.,
                "a 30 px down drag moved the window {:.1}px",
                to_f32(after.origin.y) - to_f32(before.origin.y)
            );

            // However far the pointer runs, the title row stays reachable.
            let header = window.find("dialog-header").bounds();
            let center = gpui_kit::point(
                gpui_kit::px(to_f32(header.origin.x) + to_f32(header.size.width) / 2.),
                gpui_kit::px(to_f32(header.origin.y) + to_f32(header.size.height) / 2.),
            );
            window.drag(
                center,
                center - gpui_kit::point(gpui_kit::px(4000.), gpui_kit::px(4000.)),
                cx,
            );
            window.render_frame(cx);
            let header = window.find("dialog-header").bounds();
            assert!(
                to_f32(header.origin.x) >= 0. && to_f32(header.origin.y) >= 0.,
                "the title row left the viewport at ({:.1}, {:.1})",
                to_f32(header.origin.x),
                to_f32(header.origin.y)
            );

            // A quick flick is one move event between the press and the
            // release, so every flick is exact, with no drag threshold to
            // hand the first move to the next event.
            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_highlight(window, cx));
            window.render_frame(cx);
            let before = window.find("surface").bounds();
            let header = window.find("dialog-header").bounds();
            let grab = gpui_kit::point(
                gpui_kit::px(to_f32(header.origin.x) + to_f32(header.size.width) / 2.),
                gpui_kit::px(to_f32(header.origin.y) + to_f32(header.size.height) / 2.),
            );
            let flick = grab + gpui_kit::point(gpui_kit::px(60.), gpui_kit::px(45.));
            let modifiers = Modifiers::default();
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseDown(MouseDownEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: grab,
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseMove(MouseMoveEvent {
                    position: flick,
                    pressed_button: Some(gpui_kit::MouseButton::Left),
                    modifiers,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseUp(MouseUpEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: flick,
                    modifiers,
                    click_count: 1,
                }),
                cx,
            );
            window.render_frame(cx);
            let after = window.find("surface").bounds();
            assert!(
                (to_f32(after.origin.x) - to_f32(before.origin.x) - 60.).abs() <= 1.
                    && (to_f32(after.origin.y) - to_f32(before.origin.y) - 45.).abs() <= 1.,
                "a single-move flick moved the window {:.1}/{:.1}px, expected 60/45",
                to_f32(after.origin.x) - to_f32(before.origin.x),
                to_f32(after.origin.y) - to_f32(before.origin.y)
            );

            // Reopening centres the window again, the way egui's one-shot
            // `center_on_open` flag did.
            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_highlight(window, cx));
            window.render_frame(cx);
            let reopened = window.find("surface").bounds();
            assert!(
                (to_f32(reopened.origin.x) - to_f32(before.origin.x)).abs() <= 1.
                    && (to_f32(reopened.origin.y) - to_f32(before.origin.y)).abs() <= 1.,
                "a reopened window did not centre itself"
            );
        })
        .unwrap();
    }

    /// The custom baud window has no title bar in egui (`title_bar(false)`),
    /// and egui falls back to `WindowDrag::Anywhere` for such windows: a
    /// press anywhere on the window body moves it, while interactive
    /// controls consume the press instead.
    #[gpui_kit::test]
    fn the_baud_window_drags_from_its_body(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            let to_f32 = |value: gpui_kit::Pixels| f32::from(value);
            view.update(cx, |app, cx| app.open_custom_baud(window, cx));
            window.render_frame(cx);

            let before = window.find("surface").bounds();
            let body = window.find("baud-body").bounds();
            // 抓窗口体的左下空白（不在任何控件上），窗口应整体跟随。
            let grab = gpui_kit::point(
                gpui_kit::px(to_f32(body.origin.x) + 20.),
                gpui_kit::px(to_f32(body.origin.y) + to_f32(body.size.height) - 10.),
            );
            window.drag(
                grab,
                grab + gpui_kit::point(gpui_kit::px(35.), gpui_kit::px(25.)),
                cx,
            );
            window.render_frame(cx);
            let after = window.find("surface").bounds();
            assert!(
                (to_f32(after.origin.x) - to_f32(before.origin.x) - 35.).abs() <= 1.
                    && (to_f32(after.origin.y) - to_f32(before.origin.y) - 25.).abs() <= 1.,
                "a body drag of 35/25 moved the surface {:.1}/{:.1}px",
                to_f32(after.origin.x) - to_f32(before.origin.x),
                to_f32(after.origin.y) - to_f32(before.origin.y)
            );

            // 按住输入行拖动是编辑选区，不是窗口拖动：控件消费按下，
            // 窗口原地不动。
            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_custom_baud(window, cx));
            window.render_frame(cx);
            let before = window.find("surface").bounds();
            let row = window.find("baud-add-row").bounds();
            let grab = gpui_kit::point(
                gpui_kit::px(to_f32(row.origin.x) + 30.),
                gpui_kit::px(to_f32(row.origin.y) + to_f32(row.size.height) / 2.),
            );
            window.drag(
                grab,
                grab + gpui_kit::point(gpui_kit::px(30.), gpui_kit::px(20.)),
                cx,
            );
            window.render_frame(cx);
            let after = window.find("surface").bounds();
            assert!(
                (to_f32(after.origin.x) - to_f32(before.origin.x)).abs() <= 1.
                    && (to_f32(after.origin.y) - to_f32(before.origin.y)).abs() <= 1.,
                "dragging from the input row moved the window {:.1}/{:.1}px",
                to_f32(after.origin.x) - to_f32(before.origin.x),
                to_f32(after.origin.y) - to_f32(before.origin.y)
            );
        })
        .unwrap();
    }

    /// The settings windows open at main's egui `default_size`, so switching
    /// between the two versions does not reflow them: 520, 440 and 480 wide for
    /// the font, colour and log windows, and an exact 800×600 / 320×340
    /// footprint for the highlight and baud windows.
    #[gpui_kit::test]
    fn the_settings_windows_keep_the_egui_default_sizes(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            let px = |value: gpui_kit::Pixels| f32::from(value);

            view.update(cx, |app, cx| app.open_font_settings(window, cx));
            window.render_frame(cx);
            let bounds = window.find("surface").bounds();
            assert_eq!(
                px(bounds.size.width),
                520.0,
                "the font window keeps main's 520 px width"
            );
            assert!(
                !dialog_shows_footer_close(window),
                "the font window closes from its title row only"
            );

            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_log_colors(window, cx));
            window.render_frame(cx);
            let bounds = window.find("surface").bounds();
            assert_eq!(
                px(bounds.size.width),
                440.0,
                "the colour window keeps main's 440 px width"
            );
            assert!(
                !dialog_shows_footer_close(window),
                "the colour window closes from its title row only"
            );

            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_log_file(window, cx));
            window.render_frame(cx);
            let bounds = window.find("surface").bounds();
            assert_eq!(
                px(bounds.size.width),
                480.0,
                "the log window keeps main's 480 px width"
            );
            assert!(
                !dialog_shows_footer_close(window),
                "the log window closes from its title row only"
            );

            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_custom_baud(window, cx));
            window.render_frame(cx);
            let bounds = window.find("surface").bounds();
            assert_eq!(
                (px(bounds.size.width), px(bounds.size.height)),
                (320.0, 340.0),
                "the baud window is main's 320×340 default size"
            );

            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_highlight(window, cx));
            window.render_frame(cx);
            let bounds = window.find("surface").bounds();
            assert_eq!(
                (px(bounds.size.width), px(bounds.size.height)),
                (800.0, 600.0),
                "the highlight window is main's 800×600 default size"
            );
        })
        .unwrap();
    }

    /// The baud-rate and keyword-highlighting windows are laid out like the
    /// egui ones: the title row carries the close control the desktop's
    /// button layout asks for, and there is no footer button below.
    #[gpui_kit::test]
    fn the_baud_and_highlight_windows_close_like_the_egui_ones(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| app.open_custom_baud(window, cx));
            window.render_frame(cx);
            assert!(
                window.try_find("dialog-header").is_some(),
                "the baud window must still have its title row"
            );
            assert!(
                window.try_find("dialog-close").is_some(),
                "the baud window must offer the egui header close control"
            );

            window.close_all_dialogs(cx);
            view.update(cx, |app, cx| app.open_highlight(window, cx));
            window.render_frame(cx);
            assert!(
                window.try_find("dialog-header").is_some(),
                "the highlight window must still have its title row"
            );
            assert!(
                window.try_find("dialog-close").is_some(),
                "the highlight window must offer the egui header close control"
            );
        })
        .unwrap();
    }

    /// The tool panel refuses to get narrower than the multi-send table needs.
    #[gpui_kit::test]
    fn the_tool_panel_keeps_its_table_floor(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        // Ask for a width the multi-send table cannot live in.
        let mut settings = crate::settings::Settings {
            show_tool_panel: true,
            right_panel_width: 120.0,
            ..Default::default()
        };
        settings.normalize();
        assert!(
            settings.right_panel_width >= crate::settings::RIGHT_PANEL_MIN,
            "normalising must restore the floor"
        );

        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let width = f32::from(window.find("tool-panel").bounds().size.width);
            assert!(
                width >= crate::settings::RIGHT_PANEL_MIN - 1.0,
                "the tool panel is narrower than its table: {width:.2}px"
            );
        })
        .unwrap();
    }

    /// The About dialog puts its close control on the desktop's side.
    ///
    /// gpui's Dialog hard-codes the button on the right, so the dialog draws a
    /// header of its own; this is the test that it follows the window buttons.
    #[gpui_kit::test]
    fn the_about_dialog_close_button_follows_the_desktop_layout(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        fn layout(close_on_left: bool) -> gpui_kit::WindowButtonLayout {
            let mut left = [None; gpui_kit::MAX_BUTTONS_PER_SIDE];
            let mut right = [None; gpui_kit::MAX_BUTTONS_PER_SIDE];
            if close_on_left {
                left[0] = Some(gpui_kit::WindowButton::Close);
            } else {
                right[0] = Some(gpui_kit::WindowButton::Close);
            }
            gpui_kit::WindowButtonLayout { left, right }
        }

        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        for close_on_left in [false, true] {
            cx.update_window(handle, |_, window, cx| {
                view.update(cx, |app, cx| {
                    app.button_layout = layout(close_on_left);
                    app.open_about(window, cx);
                });
                window.render_frame(cx);

                let px = |value: gpui_kit::Pixels| f32::from(value);
                let header = window.find("dialog-header").bounds();
                let close = window.find("dialog-close").bounds();
                let header_left = px(header.origin.x);
                let header_right = header_left + px(header.size.width);
                let close_left = px(close.origin.x);
                let close_right = close_left + px(close.size.width);

                if close_on_left {
                    assert!(
                        (close_left - header_left).abs() <= 1.0,
                        "close should lead the header: {close:?} in {header:?}"
                    );
                } else {
                    assert!(
                        (close_right - header_right).abs() <= 1.0,
                        "close should trail the header: {close:?} in {header:?}"
                    );
                }

                window.close_all_dialogs(cx);
                window.render_frame(cx);
                assert!(window.try_find("dialog-header").is_none());
            })
            .unwrap();
        }
    }

    /// Dragging the tool panel's splitter right closes the panel, the way the
    /// egui splitter collapses instead of leaving a sliver of a table.
    #[gpui_kit::test]
    fn dragging_the_tool_panel_past_its_floor_collapses_it(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings {
            show_tool_panel: true,
            ..Default::default()
        };
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let stored = view.read(cx).settings.right_panel_width;
            let panel = window.find("tool-panel").bounds();
            let boundary = panel.origin.x;
            let y = panel.origin.y + gpui_kit::px(60.0);
            let start = gpui_kit::point(boundary - gpui_kit::px(2.0), y);

            // Far enough right that the panel passes both its table floor and
            // the collapse point below it.
            window.drag(
                start,
                start + gpui_kit::point(gpui_kit::px(500.0), gpui_kit::px(0.0)),
                cx,
            );
            window.render_frame(cx);

            let settings = &view.read(cx).settings;
            assert!(
                !settings.show_tool_panel,
                "dragging the splitter past the floor must close the panel"
            );
            assert!(
                (settings.right_panel_width - stored).abs() < 1.0,
                "collapsing must keep the width to reopen at: {} != {stored}",
                settings.right_panel_width
            );
        })
        .unwrap();
    }

    /// A release between the table's floor and the collapse point springs the
    /// tool panel back to the narrowest width that still shows its table.
    #[gpui_kit::test]
    fn a_short_tool_panel_drag_snaps_back_to_its_floor(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings {
            show_tool_panel: true,
            ..Default::default()
        };
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let stored = view.read(cx).settings.right_panel_width;
            let widths = crate::ui::panels::MultiWidths::measure(window, cx);
            let floor = crate::settings::RIGHT_PANEL_MIN
                .max(crate::ui::panels::multi_table_min_width(widths));
            let panel = window.find("tool-panel").bounds();
            let boundary = panel.origin.x;
            let y = panel.origin.y + gpui_kit::px(60.0);
            let start = gpui_kit::point(boundary - gpui_kit::px(2.0), y);

            // Under the floor, but well short of the collapse point.
            window.drag(
                start,
                start + gpui_kit::point(gpui_kit::px(80.0), gpui_kit::px(0.0)),
                cx,
            );
            window.render_frame(cx);

            let settings = &view.read(cx).settings;
            assert!(
                settings.show_tool_panel,
                "a short drag must not close the panel"
            );
            assert!(
                (settings.right_panel_width - stored).abs() < 1.0,
                "a short drag must not store a width the table cannot show"
            );
            let width = f32::from(window.find("tool-panel").bounds().size.width);
            assert!(
                (width - floor).abs() <= 2.0,
                "the panel should spring back to its floor ({floor}), not {width}"
            );
        })
        .unwrap();
    }

    /// Turning the tool panel off and back on restores the width it had, not
    /// just any width that happens to fit.
    #[gpui_kit::test]
    fn toggling_the_tool_panel_restores_its_width(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings {
            show_tool_panel: true,
            ..Default::default()
        };
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let stored = view.read(cx).settings.right_panel_width;

            view.update(cx, |app, cx| {
                app.apply_action(Action::ToggleToolPanel, window, cx)
            });
            window.render_frame(cx);
            assert!(
                !view.read(cx).settings.show_tool_panel,
                "the toggle closes it"
            );
            assert!(
                window.try_find("tool-panel").is_none(),
                "the closed panel must not be laid out"
            );

            view.update(cx, |app, cx| {
                app.apply_action(Action::ToggleToolPanel, window, cx)
            });
            window.render_frame(cx);
            assert!(
                view.read(cx).settings.show_tool_panel,
                "the toggle reopens it"
            );
            let width = f32::from(window.find("tool-panel").bounds().size.width);
            assert!(
                (width - stored).abs() <= 1.0,
                "reopened at {width}, expected {stored}"
            );
        })
        .unwrap();
    }

    /// The tool panel's floor covers the multi-send table's widest row.
    #[test]
    fn the_tool_panel_floor_fits_the_multi_send_table() {
        let table = crate::ui::panels::multi_table_min_width(crate::ui::panels::MultiWidths::BASE);
        assert!(
            crate::settings::RIGHT_PANEL_MIN > table,
            "RIGHT_PANEL_MIN ({}) must exceed the table's minimum width ({table})",
            crate::settings::RIGHT_PANEL_MIN
        );
    }

    /// A stored panel width from a smaller interface font must not clip the
    /// table's last column: the panel opens at least as wide as its table.
    #[gpui_kit::test]
    fn the_tool_panel_opens_wide_enough_for_a_large_font(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let mut settings = crate::settings::Settings {
            show_tool_panel: true,
            ..Default::default()
        };
        settings.fonts.ui_size = 24.0;
        // The default width was chosen for the default font.
        settings.right_panel_width = crate::settings::RIGHT_PANEL_MIN;
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let widths = crate::ui::panels::MultiWidths::measure(window, cx);
            let needed = crate::ui::panels::multi_table_min_width(widths);
            let width = f32::from(window.find("tool-panel").bounds().size.width);
            assert!(
                width + 0.5 >= needed,
                "the panel opened at {width}, its table needs {needed}"
            );
        })
        .unwrap();
    }

    /// The multi-send table draws a header row over its columns.
    /// The receive view follows the tail: with more rows than fit, it has to
    /// paint the end of the log, not its first page.  GPUI's scroll offset is
    /// negative, and reading it as positive pinned the first row at zero — the
    /// viewport went blank once the log outgrew it, while the counters kept
    /// climbing.
    #[gpui_kit::test]
    fn the_log_view_keeps_painting_the_tail(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        view.update(cx, |app, _| {
            for index in 0..2000 {
                app.log.append(format!("row {index}\n").as_bytes(), 0);
            }
        });

        cx.update_window(handle, |_, window, cx| {
            // The first frame learns the scroll bounds; the second one can
            // follow the tail with them.
            window.render_frame(cx);
            window.render_frame(cx);
            let total = view.read(cx).log.row_count();
            let (first, last) = crate::ui::log_view::probe::range().expect("a painted range");
            assert_eq!(last, total, "the newest row must be in the view");
            assert!(
                first > 0,
                "the view painted from the top of the log ({first}..{last} of {total})"
            );
            assert!(
                last - first > 1,
                "the viewport is empty ({first}..{last} of {total})"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn multi_send_headers_sit_above_their_columns(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings {
            show_tool_panel: true,
            ..Default::default()
        };
        let (handle, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            window.click("tab-multi", cx);
            // The action registers the row's inputs as well as the entry, which
            // is what a manual `add_entry` would miss.
            window.click("multi-add", cx);
            window.render_frame(cx);

            let px = |value: gpui_kit::Pixels| f32::from(value);
            let header = window.find("multi-headers").bounds();
            let enable = window.find(("multi-enabled", 0usize)).bounds();
            let delete = window.find(("multi-delete", 0usize)).bounds();

            assert!(
                px(enable.origin.y) >= px(header.origin.y) - 0.5,
                "the header row must sit above the first entry: {header:?} vs {enable:?}"
            );
            let header_left = px(header.origin.x);
            let header_right = header_left + px(header.size.width);
            // The header spans the table, and the row's controls live inside it.
            assert!(
                px(enable.origin.x) >= header_left - 1.0
                    && px(delete.origin.x) + px(delete.size.width) <= header_right + 1.0,
                "row controls fall outside the header's span: {header:?}, {enable:?}, {delete:?}"
            );
        })
        .unwrap();
    }

    /// The highlight dialog lays its rules out under a header row.
    #[gpui_kit::test]
    fn the_highlight_dialog_has_a_header_row(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |app, cx| app.open_highlight(window, cx));
            window.render_frame(cx);

            let header = window.find("hl-headers").bounds();
            assert!(
                f32::from(header.size.width) > 0.0,
                "the header row was not laid out"
            );

            // A rule's enable control sits under the 启用 header, inside it.
            // The add action registers the row's inputs as well as the rule;
            // clicking the button needs the dialog to finish animating first.
            crate::ui::panels::run_action(
                view.downgrade(),
                crate::app::Action::HighlightAdd,
                window,
                cx,
            );
            window.render_frame(cx);
            let enable = window.find(("hl-enabled", 0usize)).bounds();
            let left = f32::from(header.origin.x);
            let right = left + f32::from(header.size.width);
            assert!(
                f32::from(enable.origin.x) >= left
                    && f32::from(enable.origin.x) + f32::from(enable.size.width) <= right,
                "the enable control falls outside the header's span: {enable:?} in {header:?}"
            );
        })
        .unwrap();
    }

    /// The HEX layout actions drive the display options egui exposes in the
    /// 显示模式 submenu.
    #[gpui_kit::test]
    fn the_hex_layout_actions_update_the_display_options(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        use crate::logstore::{HexStyle, ViewMode};

        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update_window(handle, |_, window, cx| {
            let run = |action, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                crate::ui::panels::run_action(view.downgrade(), action, window, cx);
            };

            run(Action::SetHexStyle(HexStyle::Dump), window, cx);
            assert_eq!(view.read(cx).settings.display.mode, ViewMode::Hex);
            assert_eq!(view.read(cx).settings.display.hex_style, HexStyle::Dump);

            run(Action::SetHexPerRow(24), window, cx);
            assert_eq!(view.read(cx).settings.display.hex_bytes_per_row, 24);
            // Out-of-range values are clamped rather than stored.
            run(Action::SetHexPerRow(999), window, cx);
            assert_eq!(view.read(cx).settings.display.hex_bytes_per_row, 64);

            let upper = view.read(cx).settings.display.upper_hex;
            run(Action::ToggleUpperHex, window, cx);
            assert_ne!(view.read(cx).settings.display.upper_hex, upper);

            run(Action::SetTextMode, window, cx);
            assert_eq!(view.read(cx).settings.display.mode, ViewMode::Text);
        })
        .unwrap();
    }

    /// Drives one pump turn with no port open.
    ///
    /// The 16 ms foreground loop is compiled out under `cfg(test)`, so without
    /// this test the serial/timer pump below `tick` is unreachable in test
    /// builds and the dead-code lint flags the whole subtree.
    #[gpui_kit::test]
    fn a_tick_without_a_port_sends_nothing(cx: &mut TestAppContext) {
        let _guard = ui_test_lock();
        cx.update(gpui_kit::init);
        let settings = crate::settings::Settings::default();
        let (_handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
            })
            .expect("open the application window")
        });

        cx.update(|cx| {
            view.update(cx, |app, _| {
                app.tick();
            });
        });

        cx.read(|cx| {
            let app = view.read(cx);
            assert!(!app.link.is_open(), "a tick must not open a port");
            assert_eq!(app.tx_bytes, 0, "nothing was sent");
            assert_eq!(app.pending_rx_len(), 0, "nothing was received");
        });
    }
}

#[cfg(all(test, unix))]
mod multi_tests {
    use super::*;
    use gpui_kit::{TestAppContext, WindowOptions};

    struct TestPty {
        master: std::fs::File,
        slave_path: String,
    }

    impl TestPty {
        fn open() -> Option<Self> {
            use std::os::fd::FromRawFd;
            let mut master: libc::c_int = -1;
            let mut slave: libc::c_int = -1;
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 || master < 0 || slave < 0 {
                return None;
            }
            let master_file = unsafe { std::fs::File::from_raw_fd(master) };
            let slave_file = unsafe { std::fs::File::from_raw_fd(slave) };
            let name = unsafe { libc::ptsname(master) };
            if name.is_null() {
                return None;
            }
            let slave_path = unsafe { std::ffi::CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned();
            let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
            if flags >= 0 {
                unsafe { libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) };
            }
            drop(slave_file);
            Some(Self {
                master: master_file,
                slave_path,
            })
        }

        fn read_available(&mut self, timeout: Duration) -> Vec<u8> {
            use std::io::Read;
            let deadline = Instant::now() + timeout;
            let mut out = Vec::new();
            let mut buf = [0u8; 256];
            while Instant::now() < deadline {
                match self.master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            out
        }
    }

    fn open_app(cx: &mut TestAppContext, pty: &TestPty) -> Option<Entity<XcomApp>> {
        cx.update(gpui_kit::init);
        let mut settings = crate::settings::Settings::default();
        settings.serial.port = pty.slave_path.clone();
        let (_handle, view) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| XcomApp::new(window, cx, settings.clone()))
                })
            })
            .expect("open test window");
        let opened = view.update(cx, |app, _| app.link.open(&app.settings.serial).is_ok());
        if !opened {
            return None;
        }
        Some(view)
    }

    /// The whole chain: the app starts a run, the engine thread packs the
    /// bytes into the link's writer queue, and the PTY receives them — with no
    /// UI pass in between, which is the minimized-window case.
    ///
    /// The delay retiming and the mid-round unchecking the old in-process
    /// tests covered are engine behaviour now, and live in `engine`'s tests.
    #[gpui_kit::test]
    fn a_run_keeps_sending_without_any_ui_pass(cx: &mut TestAppContext) {
        let _guard = crate::app::ui_tests::ui_test_lock();
        let Some(mut pty) = TestPty::open() else {
            return;
        };
        let Some(view) = open_app(cx, &pty) else {
            return;
        };
        view.update(cx, |app, _| {
            app.settings.multi.entries.clear();
            for text in ["A", "B"] {
                let index = app.settings.multi.add_entry();
                let entry = app.settings.multi.entry_mut(index).expect("entry");
                entry.text = text.to_owned();
                entry.enabled = true;
                entry.newline = false;
            }
            app.start_multi_run(false);
        });
        let got = pty.read_available(Duration::from_millis(600));
        assert_eq!(
            String::from_utf8_lossy(&got),
            "AB",
            "the run stalled without frames"
        );
    }

    fn usb_port(name: &str) -> PortDesc {
        use crate::serial::port::PortKind;
        PortDesc {
            name: name.to_owned(),
            kind: PortKind::Usb {
                vid: 0x1a86,
                pid: 0x7523,
                serial: None,
                manufacturer: None,
                product: None,
            },
        }
    }

    /// A remembered port can survive in the enumeration after its adapter is
    /// gone (driver leftovers, a Bluetooth link that is not connected), which
    /// left the panel stuck on a port that could never open.
    #[gpui_kit::test]
    fn opening_a_listed_but_dead_port_switches_to_the_usb_adapter(cx: &mut TestAppContext) {
        let _guard = crate::app::ui_tests::ui_test_lock();
        let Some(pty) = TestPty::open() else {
            return;
        };
        let Some(view) = open_app(cx, &pty) else {
            return;
        };
        // `/dev/ttyUSB9` is listed as a USB adapter but is not a real device.
        let stale = "/dev/ttyUSB9".to_owned();
        let live = pty.slave_path.clone();
        view.update(cx, |app, _| {
            app.link.close();
            app.ports.set_ports(vec![usb_port(&stale), usb_port(&live)]);
            app.settings.serial.port = stale.clone();
            app.open_port();

            assert!(app.link.is_open(), "the live adapter must be opened");
            assert_eq!(app.settings.serial.port, live, "the panel must follow");
            let last = app.messages.last().expect("an open message");
            assert_eq!(last.level, Level::Success, "{:?}", last.text);
            assert!(last.text.contains(&live), "{:?}", last.text);
            assert!(
                app.messages
                    .iter()
                    .any(|m| m.level == Level::Warning && m.text.contains(&stale)),
                "the failed port must still be reported: {:?}",
                app.messages.iter().map(|m| &m.text).collect::<Vec<_>>()
            );
        });
    }

    #[gpui_kit::test]
    fn a_dead_port_without_a_second_adapter_reports_the_error(cx: &mut TestAppContext) {
        let Some(pty) = TestPty::open() else {
            return;
        };
        let Some(view) = open_app(cx, &pty) else {
            return;
        };
        let stale = "/dev/ttyUSB9".to_owned();
        view.update(cx, |app, _| {
            app.link.close();
            app.ports.set_ports(vec![usb_port(&stale)]);
            app.settings.serial.port = stale.clone();
            app.open_port();

            assert!(!app.link.is_open(), "nothing could be opened");
            assert_eq!(app.settings.serial.port, stale, "the selection is kept");
            assert_eq!(
                app.messages.last().map(|m| m.level),
                Some(Level::Error),
                "the failure must be reported"
            );
        });
    }
}

/// Selection rules that decide which port the panel offers.
#[cfg(test)]
mod port_tests {
    use super::*;
    use crate::serial::port::PortKind;

    fn usb(name: &str) -> PortDesc {
        PortDesc {
            name: name.to_owned(),
            kind: PortKind::Usb {
                vid: 0x0403,
                pid: 0x6001,
                serial: None,
                manufacturer: None,
                product: None,
            },
        }
    }

    fn pci(name: &str) -> PortDesc {
        PortDesc {
            name: name.to_owned(),
            kind: PortKind::Pci,
        }
    }

    #[test]
    fn a_vanished_selection_falls_back_to_a_usb_adapter() {
        let ports = [pci("/dev/ttyS0"), usb("/dev/ttyUSB0")];
        assert_eq!(
            XcomApp::default_port(&ports, "/dev/ttyACM0").as_deref(),
            Some("/dev/ttyUSB0"),
            "a USB adapter wins over the legacy UART"
        );
        let only_pci = [pci("/dev/ttyS0")];
        assert_eq!(
            XcomApp::default_port(&only_pci, "COM3").as_deref(),
            Some("/dev/ttyS0"),
            "with no adapter plugged in the first listed port is better than nothing"
        );
    }

    #[test]
    fn an_existing_selection_is_left_alone() {
        let ports = [usb("/dev/ttyUSB0"), pci("/dev/ttyS0")];
        assert_eq!(XcomApp::default_port(&ports, "/dev/ttyS0"), None);
    }

    /// With nothing plugged in the remembered port is dropped, so the panel
    /// shows 无可用串口 instead of offering a port that cannot open.
    #[test]
    fn nothing_plugged_in_clears_the_selection() {
        assert_eq!(XcomApp::default_port(&[], "COM3").as_deref(), Some(""));
        assert_eq!(
            XcomApp::default_port(&[], "").as_deref(),
            Some(""),
            "an empty selection stays empty"
        );
    }

    #[test]
    fn the_fallback_skips_the_port_that_just_failed() {
        let ports = [usb("COM3"), usb("COM5")];
        assert_eq!(
            XcomApp::pick_fallback(&ports, "COM3").as_deref(),
            Some("COM5")
        );
        assert_eq!(
            XcomApp::pick_fallback(&ports[..1], "COM3"),
            None,
            "retrying the port that just failed is pointless"
        );
        let legacy = [pci("/dev/ttyS0")];
        assert_eq!(
            XcomApp::pick_fallback(&legacy, "COM3"),
            None,
            "only a USB adapter is worth a retry"
        );
    }
}

/// Project invariants that do not depend on the UI toolkit.
///
/// These came from main's `layout_tests` module, which is bound to egui's
/// frame harness; the assertions themselves only read Cargo.toml and the
/// workflow files, so they survive the migration unchanged.
#[cfg(test)]
mod invariant_tests {
    /// Windows takes the title-bar, taskbar and Explorer icon from the PE
    /// resources, so the icon file and the build script that embeds it are
    /// both part of the interface.
    #[test]
    fn the_windows_icon_is_checked_in() {
        let root = env!("CARGO_MANIFEST_DIR");
        let icon = std::fs::read(format!("{root}/packaging/icons/xcom.ico"))
            .expect("packaging/icons/xcom.ico is checked in");
        assert_eq!(&icon[..4], &[0, 0, 1, 0], "not an ICO file");
        let count = u16::from_le_bytes([icon[4], icon[5]]) as usize;
        let sizes: Vec<u32> = (0..count)
            .map(|index| u32::from(icon[6 + index * 16]))
            // A zero dimension means 256 in the ICO format.
            .map(|width| if width == 0 { 256 } else { width })
            .collect();
        for wanted in [16, 32, 48, 256] {
            assert!(
                sizes.contains(&wanted),
                "xcom.ico must carry a {wanted}px frame, has {sizes:?}"
            );
        }

        let build =
            std::fs::read_to_string(format!("{root}/build.rs")).expect("build.rs is readable");
        assert!(
            build.contains("xcom.ico"),
            "build.rs must embed the icon on Windows"
        );
        let manifest =
            std::fs::read_to_string(format!("{root}/Cargo.toml")).expect("Cargo.toml is readable");
        assert!(
            manifest.contains("embed-resource"),
            "embedding the icon needs the build dependency"
        );
    }

    #[test]
    fn rust_version_requirement_is_1_100_0() {
        let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
            .expect("Cargo.toml is readable");
        assert!(
            manifest.contains("rust-version = \"1.100.0\""),
            "Cargo.toml must require Rust 1.100.0"
        );
    }

    /// Every `uses:` pin must be on a major that publishes `node24`.
    #[test]
    fn workflow_actions_run_on_node_24() {
        // The first major whose published `action.yml` declares
        // `runs.using: node24`.  Anything below it is a Node.js 20 pin.
        const NODE_24_FROM: &[(&str, u32)] = &[
            ("actions/checkout", 5),
            ("actions/upload-artifact", 6),
            ("actions/download-artifact", 7),
            ("softprops/action-gh-release", 3),
        ];
        // Actions that cannot be gated this way: a composite action runs no
        // Node.js at all (`taiki-e/install-action`), and `Swatinem/rust-cache`
        // moved to Node.js 24 inside its `v2` line, so the floating tag
        // already resolves to it.
        const UNGATED: &[&str] = &[
            "dtolnay/rust-toolchain",
            "Swatinem/rust-cache",
            "taiki-e/install-action",
        ];

        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/.github/workflows");
        let mut pins = 0;
        for entry in std::fs::read_dir(dir).expect("the workflows directory is readable") {
            let path = entry.expect("a directory entry").path();
            if !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("yml" | "yaml")
            ) {
                continue;
            }
            let workflow = path.file_name().unwrap_or_default().to_string_lossy();
            let text = std::fs::read_to_string(&path).expect("a workflow is readable");
            for (number, line) in text.lines().enumerate() {
                let line = line.trim();
                let Some(uses) = line
                    .strip_prefix("- uses: ")
                    .or_else(|| line.strip_prefix("uses: "))
                else {
                    continue;
                };
                let (action, reference) = uses.trim().split_once('@').unwrap_or((uses, ""));
                pins += 1;
                if UNGATED.contains(&action) {
                    continue;
                }
                let Some((_, minimum)) = NODE_24_FROM.iter().find(|(name, _)| *name == action)
                else {
                    panic!(
                        "{workflow}:{}: {action} is not registered here; add its first \
                         Node.js 24 major to keep the pin honest",
                        number + 1
                    );
                };
                let major = reference
                    .trim_start_matches('v')
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<u32>()
                    .unwrap_or_else(|_| {
                        panic!(
                            "{workflow}:{}: {action} is pinned to {reference:?}",
                            number + 1
                        )
                    });
                assert!(
                    major >= *minimum,
                    "{workflow}:{}: {action}@{reference} targets Node.js 20, which GitHub \
                     now forces onto Node.js 24; pin @v{minimum} or newer",
                    number + 1
                );
            }
        }
        assert!(
            pins >= 10,
            "only {pins} action pins were found; the workflows are not being read"
        );
    }
}
