mod actions;
mod copy;
mod icon;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(any(windows, target_os = "macos"))]
#[path = "native.rs"]
mod platform;

use crate::app::ServerState;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Open,
    Enable,
    Restore,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Emp,
    Native,
    Unresolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Snapshot {
    english: bool,
    mode: Mode,
    busy: Option<Action>,
}

impl Snapshot {
    fn copy(self) -> &'static copy::Copy {
        copy::select(self.english)
    }

    fn toggle(self) -> Option<Action> {
        if self.busy.is_some() {
            return None;
        }
        match self.mode {
            Mode::Emp => Some(Action::Restore),
            Mode::Native => Some(Action::Enable),
            Mode::Unresolved => None,
        }
    }

    fn toggle_label(self) -> &'static str {
        if self.busy == Some(Action::Restore) {
            return self.copy().restoring;
        }
        if self.busy == Some(Action::Enable) {
            return self.copy().enabling;
        }
        if self.mode == Mode::Emp {
            self.copy().restore
        } else {
            self.copy().enable
        }
    }

    fn quit_label(self) -> &'static str {
        if self.busy == Some(Action::Quit) {
            self.copy().quitting
        } else {
            self.copy().quit
        }
    }

    fn tooltip(self) -> &'static str {
        let copy = self.copy();
        match self.busy {
            Some(Action::Quit) => return copy.quitting_history,
            Some(Action::Restore) => return copy.restoring_history,
            Some(_) => return copy.enabling,
            None => {}
        }
        match self.mode {
            Mode::Emp => copy.active,
            Mode::Native => copy.native,
            Mode::Unresolved => copy.unresolved,
        }
    }
}

pub(crate) fn available() -> bool {
    cfg!(any(windows, target_os = "macos"))
        || (std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            && (std::env::var_os("DISPLAY").is_some()
                || std::env::var_os("WAYLAND_DISPLAY").is_some()))
}

pub(crate) fn startup_error(error: &str, english: bool) {
    crate::cli::desktop::show_error(copy::select(english).startup_failed, error);
}

pub(crate) struct Recovery {
    tray: platform::Tray,
    actions: mpsc::Receiver<Action>,
    url: String,
    english: bool,
}

impl Recovery {
    pub(crate) fn new(url: String, english: bool) -> Option<Self> {
        if !available() {
            return None;
        }
        let (sender, actions) = mpsc::sync_channel(4);
        let snapshot = Snapshot {
            english,
            mode: Mode::Unresolved,
            busy: None,
        };
        let tray = match platform::Tray::new(
            snapshot,
            sender,
            #[cfg(target_os = "linux")]
            None,
        ) {
            Ok(tray) => tray,
            Err(_) => {
                let copy = snapshot.copy();
                crate::cli::desktop::notify_error(copy.failure_title, copy.tray_unavailable);
                return None;
            }
        };
        #[cfg(windows)]
        crate::cli::desktop::hide_owned_console();
        Some(Self {
            tray,
            actions,
            url,
            english,
        })
    }

    pub(crate) fn poll(&mut self) -> bool {
        self.tray.pump();
        while let Ok(action) = self.actions.try_recv() {
            match action {
                Action::Open => {
                    if !crate::cli::desktop::open_browser(&self.url) {
                        let copy = copy::select(self.english);
                        crate::cli::desktop::notify_error(copy.failure_title, copy.browser_failed);
                    }
                }
                Action::Quit => return false,
                Action::Enable | Action::Restore => {}
            }
        }
        true
    }
}

/// Run the native event loop on the launch thread, as required by AppKit.
/// Headless `serve` never enters this function. A failed tray retains the console.
pub(crate) fn wait(state: Arc<ServerState>) -> bool {
    if !available() {
        return false;
    }
    let initial = actions::snapshot(&state, None);
    let (send, receive) = mpsc::sync_channel(4);
    let mut tray = match platform::Tray::new(
        initial,
        send,
        #[cfg(target_os = "linux")]
        Some(state.backend.diagnostics.clone()),
    ) {
        Ok(tray) => tray,
        Err(error) => {
            eprintln!("EMP system tray is unavailable: {error}");
            crate::cli::desktop::notify_error(
                initial.copy().failure_title,
                initial.copy().tray_unavailable,
            );
            state.backend.diagnostics.journal.event(
                "warning",
                "desktop_tray_unavailable",
                &serde_json::json!({"stage":"create","pid":std::process::id()}),
            );
            return false;
        }
    };
    let mut icon_revision = u64::MAX;
    let (updates, received) = mpsc::sync_channel(8);
    let worker_state = Arc::clone(&state);
    let worker = match std::thread::Builder::new()
        .name("emp-tray-actions".to_owned())
        .spawn(move || actions::run(worker_state, receive, updates))
    {
        Ok(worker) => worker,
        Err(error) => {
            eprintln!("EMP system tray worker could not start: {error}");
            crate::cli::desktop::notify_error(
                initial.copy().failure_title,
                initial.copy().tray_unavailable,
            );
            state.backend.diagnostics.journal.event(
                "warning",
                "desktop_tray_unavailable",
                &serde_json::json!({"stage":"action_worker","pid":std::process::id()}),
            );
            return false;
        }
    };
    state.backend.diagnostics.journal.event(
        "info",
        "desktop_tray_started",
        &serde_json::json!({"pid":std::process::id()}),
    );
    #[cfg(windows)]
    crate::cli::desktop::hide_owned_console();
    let mut current = initial;
    while !state.lifecycle.shutdown.load(Ordering::Acquire) {
        tray.pump();
        #[cfg(windows)]
        if let Some((title, message)) = crate::modules::legacy_policy(&state).take_desktop_notice()
        {
            tray.notify_budget(&title, &message);
        }
        if let Some(status) = state.backend.native_websocket_connections.take_notice() {
            use crate::services::native_connections::TransportState;
            let message = match (status, current.english) {
                (TransportState::Interrupted, false) => {
                    "WebSocket 连接中断。如果 Codex 重连失败，可能会改用 HTTPS，上传长会话需要更久。"
                }
                (TransportState::Interrupted, true) => {
                    "WebSocket disconnected. If Codex cannot reconnect, it may switch to HTTPS. Long conversations can take longer to upload."
                }
                (_, false) => {
                    "本次请求已改用 HTTP 传输，可能需要重新上传会话历史，等待时间会更长。"
                }
                (_, true) => {
                    "This request switched to HTTP. Uploading the conversation history again may take longer."
                }
            };
            #[cfg(windows)]
            tray.notify_budget("EMP", message);
            #[cfg(not(windows))]
            crate::cli::desktop::notify_budget("EMP", message.into());
        }
        let revision = state.backend.app_icon.revision.load(Ordering::Acquire);
        if revision != icon_revision {
            if let Err(error) = tray.set_icon(&state.backend.app_icon.snapshot()) {
                eprintln!("EMP application icon could not be updated: {error}");
            }
            icon_revision = revision;
        }
        let mut next = current;
        while let Ok(update) = received.try_recv() {
            next = update;
        }
        if current != next {
            tray.update(next);
            current = next;
        }
    }
    drop(tray);
    state.backend.diagnostics.journal.event(
        "info",
        "desktop_tray_stopped",
        &serde_json::json!({"pid":std::process::id()}),
    );
    let _ = worker.join();
    true
}
