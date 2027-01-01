//! Cross-platform system tray icon and menu for `freefall --bar`.
//!
//! - On Linux: uses StatusNotifierItem + D-Bus menu via `ksni` (pure Rust over
//!   D-Bus, no GTK3 or `libayatana-appindicator` runtime dependency), degrading
//!   gracefully when no D-Bus session or `StatusNotifierWatcher` host is active.
//! - On Windows: uses Win32 `Shell_NotifyIconW` with the embedded application
//!   icon and a native popup menu on a lightweight background message thread.

use std::sync::Arc;

use tokio::runtime::Handle;

#[cfg(any(target_os = "linux", windows, test))]
use crate::brand;
use crate::session::ConnectionState;

/// User action triggered from the system tray icon or menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// Toggle control bar visibility (primary click on the tray icon).
    ToggleVisible,
    /// Explicitly show and focus the control bar.
    ShowBar,
    /// Explicitly hide the control bar to the system tray.
    HideBar,
    /// Start a session if disconnected, or stop/cancel the active session.
    ToggleSession,
    /// Toggle local always-listening wake-word mode.
    ToggleWakeWord,
    /// Open update controls or check GitHub Releases for a newer version.
    CheckForUpdates,
    /// A tray host appeared or went away, so repaint the minimize button.
    AvailabilityChanged,
    /// Quit Freefall completely.
    Quit,
}

/// Snapshot of bar state rendered in the system tray menu and tooltip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayState {
    pub bar_visible: bool,
    pub connection: ConnectionState,
    pub wake_word: bool,
    pub wake_ready: bool,
    pub wake_available: bool,
    pub update_available: bool,
}

impl Default for TrayState {
    fn default() -> Self {
        Self {
            bar_visible: true,
            connection: ConnectionState::Disconnected,
            wake_word: false,
            wake_ready: false,
            wake_available: true,
            update_available: false,
        }
    }
}

pub fn update_label(update_available: bool) -> &'static str {
    if update_available {
        "Update available…"
    } else {
        "Check for updates"
    }
}

pub fn visibility_label(bar_visible: bool) -> &'static str {
    if bar_visible {
        "Hide control bar"
    } else {
        "Show control bar"
    }
}

pub fn session_label(connection: ConnectionState) -> &'static str {
    match connection {
        ConnectionState::Disconnected => "Connect",
        ConnectionState::Connecting => "Cancel connection",
        ConnectionState::Connected => "Stop session",
        ConnectionState::Demo => "Stop overlay preview",
    }
}

pub fn wake_label(wake_word: bool, wake_ready: bool) -> &'static str {
    if wake_word && !wake_ready {
        "Wake-word listening (starting…)"
    } else {
        "Wake-word listening"
    }
}

pub fn tooltip_text(state: TrayState) -> String {
    let base = match state.connection {
        ConnectionState::Connected => "Freefall — Connected",
        ConnectionState::Connecting => "Freefall — Connecting…",
        ConnectionState::Demo => "Freefall — Overlay preview",
        ConnectionState::Disconnected => {
            if state.wake_available && state.wake_word {
                if state.wake_ready {
                    return "Freefall — Listening for wake word".to_owned();
                }
                return "Freefall — Starting wake word…".to_owned();
            }
            return "Freefall".to_owned();
        }
    };
    if state.wake_available && state.wake_word {
        format!("{base} (Wake-word on)")
    } else {
        base.to_owned()
    }
}

/// Convert RGBA8 pixel bytes into ARGB32 network byte order (`[A, R, G, B]`)
/// required by `org.kde.StatusNotifierItem` `IconPixmap`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn rgba_to_argb32(rgba: &[u8]) -> Vec<u8> {
    let mut argb = Vec::with_capacity(rgba.len());
    for &[r, g, b, a] in rgba.as_chunks::<4>().0 {
        argb.extend_from_slice(&[a, r, g, b]);
    }
    argb
}

/// Icon variants. Standby outlines the mark and a session puts it on a solid tile,
/// since a small badge disappears at tray sizes.
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayIcon {
    Idle,
    Listening,
    Connecting,
    Live,
}

#[cfg(any(target_os = "linux", windows, test))]
const LISTENING_OUTLINE: [u8; 3] = [0x3b, 0x82, 0xf6];

#[cfg(any(target_os = "linux", windows, test))]
impl TrayIcon {
    pub(crate) const ALL: [Self; 4] = [Self::Idle, Self::Listening, Self::Connecting, Self::Live];

    pub(crate) fn for_state(state: TrayState) -> Self {
        match state.connection {
            ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Connected => Self::Live,
            ConnectionState::Disconnected | ConnectionState::Demo => {
                if state.wake_available && state.wake_word && state.wake_ready {
                    Self::Listening
                } else {
                    Self::Idle
                }
            }
        }
    }

    fn tile(self) -> Option<[u8; 3]> {
        match self {
            Self::Idle | Self::Listening => None,
            Self::Connecting => Some([0xd9, 0x77, 0x06]),
            Self::Live => Some([0x16, 0xa3, 0x4a]),
        }
    }

    pub(crate) fn render(self, size: u32) -> Option<image::RgbaImage> {
        let mark = image::load_from_memory(brand::ICON).ok()?;
        let resize = |size| {
            mark.resize_exact(size, size, image::imageops::FilterType::Lanczos3)
                .into_rgba8()
        };
        if self == Self::Idle {
            return Some(resize(size));
        }
        let half = size as f32 / 2.0;
        // Coverage of a rounded square drawn `edge` pixels inside the icon bounds.
        let coverage = |x: u32, y: u32, edge: f32| {
            let radius = size as f32 * 0.24 - edge;
            let corner = |v: u32| ((v as f32 + 0.5 - half).abs() - (half - edge - radius)).max(0.0);
            (radius - corner(x).hypot(corner(y)) + 0.5).clamp(0.0, 1.0)
        };
        let glyph = resize(size * if self == Self::Listening { 12 } else { 13 } / 16);
        let inset = (size - glyph.width()) / 2;
        let glyph_pixel = |x: u32, y: u32| {
            x.checked_sub(inset)
                .zip(y.checked_sub(inset))
                .and_then(|(x, y)| glyph.get_pixel_checked(x, y))
                .copied()
        };
        let Some(tile) = self.tile() else {
            let [r, g, b] = LISTENING_OUTLINE;
            let width = (size as f32 / 11.0).max(1.5);
            return Some(image::RgbaImage::from_fn(size, size, |x, y| {
                let ring = coverage(x, y, 0.0) - coverage(x, y, width);
                if ring > 0.0 {
                    image::Rgba([r, g, b, (ring * 255.0).round() as u8])
                } else {
                    glyph_pixel(x, y).unwrap_or(image::Rgba([0; 4]))
                }
            }));
        };
        Some(image::RgbaImage::from_fn(size, size, |x, y| {
            let white = glyph_pixel(x, y).map_or(0.0, |p| f32::from(p[3]) / 255.0);
            let [r, g, b] = tile.map(|c| {
                let c = f32::from(c);
                (c + (255.0 - c) * white).round() as u8
            });
            image::Rgba([r, g, b, (coverage(x, y, 0.0) * 255.0).round() as u8])
        }))
    }
}

/// Render an icon into the ARGB32 pixmaps that SNI tray hosts expect.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn argb_pixmaps(icon: TrayIcon) -> Vec<(i32, i32, Vec<u8>)> {
    [32u32, 64u32]
        .into_iter()
        .filter_map(|size| {
            let rgba = icon.render(size)?;
            Some((size as i32, size as i32, rgba_to_argb32(rgba.as_raw())))
        })
        .collect()
}

/// Handle to the active platform system tray (or a no-op stub when unavailable).
pub struct TrayHandle {
    #[cfg(target_os = "linux")]
    inner: Option<linux_impl::LinuxTray>,
    #[cfg(windows)]
    inner: Option<windows_impl::WindowsTray>,
    #[cfg(not(any(target_os = "linux", windows)))]
    inner: Option<()>,
}

impl TrayHandle {
    /// Start the platform system tray without ever failing startup if no tray
    /// host or D-Bus session is available.
    pub fn start(
        runtime: &Handle,
        initial: TrayState,
        on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>,
    ) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                inner: Some(linux_impl::LinuxTray::start(runtime, initial, on_command)),
            }
        }
        #[cfg(windows)]
        {
            let _ = runtime;
            Self {
                inner: windows_impl::WindowsTray::start(initial, on_command),
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (runtime, initial, on_command);
            Self { inner: None }
        }
    }

    /// Create an inactive tray handle (used in tests or headless contexts).
    #[cfg(test)]
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// Push updated bar state to the system tray menu and tooltip.
    pub fn update(&self, state: TrayState) {
        #[cfg(target_os = "linux")]
        if let Some(inner) = &self.inner {
            inner.update(state);
        }
        #[cfg(windows)]
        if let Some(inner) = &self.inner {
            inner.update(state);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = (&self.inner, state);
    }

    /// Whether a desktop tray host is currently attached and visible to the user.
    ///
    /// Without one, a minimized bar would have no icon to bring it back.
    pub fn is_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner
                .as_ref()
                .is_some_and(linux_impl::LinuxTray::is_available)
        }
        #[cfg(windows)]
        {
            self.inner.is_some()
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = &self.inner;
            false
        }
    }

    /// Cleanly remove the tray icon and stop background tray tasks.
    pub fn shutdown(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(mut inner) = self.inner.take() {
            inner.shutdown();
        }
        #[cfg(windows)]
        if let Some(mut inner) = self.inner.take() {
            inner.shutdown();
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            self.inner = None;
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures_util::StreamExt as _;
    use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
    use ksni::{Category, Icon, OfflineReason, Status, ToolTip, Tray, TrayMethods};
    use tokio::runtime::Handle;
    use zbus::MessageStream;

    use super::{
        TrayCommand, TrayIcon, TrayState, argb_pixmaps, session_label, tooltip_text, update_label,
        visibility_label, wake_label,
    };

    struct LinuxTrayItem {
        state: TrayState,
        /// Indexed by `TrayIcon`.
        icons: [Vec<Icon>; 4],
        on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>,
    }

    impl Tray for LinuxTrayItem {
        fn id(&self) -> String {
            "freefall".to_owned()
        }

        fn category(&self) -> Category {
            Category::ApplicationStatus
        }

        fn title(&self) -> String {
            "Freefall".to_owned()
        }

        fn status(&self) -> Status {
            Status::Active
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            self.icons[TrayIcon::for_state(self.state) as usize].clone()
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: "Freefall".to_owned(),
                description: tooltip_text(self.state),
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            (self.on_command)(TrayCommand::ToggleVisible);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let hide_on_click = self.state.bar_visible;
            let mut items: Vec<MenuItem<Self>> = vec![
                StandardItem {
                    label: visibility_label(self.state.bar_visible).to_owned(),
                    activate: Box::new(move |this: &mut Self| {
                        let cmd = if hide_on_click {
                            TrayCommand::HideBar
                        } else {
                            TrayCommand::ShowBar
                        };
                        (this.on_command)(cmd);
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: session_label(self.state.connection).to_owned(),
                    activate: Box::new(|this: &mut Self| {
                        (this.on_command)(TrayCommand::ToggleSession);
                    }),
                    ..Default::default()
                }
                .into(),
            ];
            if self.state.wake_available {
                items.push(
                    CheckmarkItem {
                        label: wake_label(self.state.wake_word, self.state.wake_ready).to_owned(),
                        checked: self.state.wake_word,
                        activate: Box::new(|this: &mut Self| {
                            (this.on_command)(TrayCommand::ToggleWakeWord);
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            items.push(MenuItem::Separator);
            items.push(
                StandardItem {
                    label: update_label(self.state.update_available).to_owned(),
                    activate: Box::new(|this: &mut Self| {
                        (this.on_command)(TrayCommand::CheckForUpdates);
                    }),
                    ..Default::default()
                }
                .into(),
            );
            items.push(MenuItem::Separator);
            items.push(
                StandardItem {
                    label: "Quit Freefall".to_owned(),
                    activate: Box::new(|this: &mut Self| {
                        (this.on_command)(TrayCommand::Quit);
                    }),
                    ..Default::default()
                }
                .into(),
            );
            items
        }

        fn watcher_offline(&self, _reason: OfflineReason) -> bool {
            // Keep listening so the icon appears automatically if a panel/watcher starts later.
            true
        }
    }

    #[cfg(test)]
    pub(super) fn menu_has_wake_item(state: TrayState) -> bool {
        let item = LinuxTrayItem {
            state,
            icons: Default::default(),
            on_command: Arc::new(|_| {}),
        };
        item.menu()
            .iter()
            .any(|entry| matches!(entry, MenuItem::Checkmark(_)))
    }

    /// Report whether something is displaying tray icons, now and after each change.
    ///
    /// The watcher can run without a panel, so its presence alone is not enough.
    async fn watch_tray_host(mut report: impl FnMut(bool)) -> zbus::Result<()> {
        const WATCHER: &str = "org.kde.StatusNotifierWatcher";
        // Hosts leave by dropping their bus name, which the watcher notices after we do.
        const SETTLE: Duration = Duration::from_millis(250);

        let conn = zbus::Connection::session().await?;
        let mut changes = futures_util::stream::select(
            MessageStream::for_match_rule(
                "type='signal',sender='org.freedesktop.DBus',\
                 interface='org.freedesktop.DBus',member='NameOwnerChanged',\
                 arg0namespace='org.kde'",
                &conn,
                None,
            )
            .await?,
            MessageStream::for_match_rule(
                "type='signal',interface='org.kde.StatusNotifierWatcher'",
                &conn,
                None,
            )
            .await?,
        );
        loop {
            let available = conn
                .call_method(
                    Some(WATCHER),
                    "/StatusNotifierWatcher",
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(WATCHER, "IsStatusNotifierHostRegistered"),
                )
                .await
                .and_then(|reply| reply.body().deserialize::<zbus::zvariant::OwnedValue>())
                .is_ok_and(|value| bool::try_from(value).unwrap_or(false));
            report(available);
            if changes.next().await.is_none() {
                return Ok(());
            }
            while let Ok(Some(_)) = tokio::time::timeout(SETTLE, changes.next()).await {}
        }
    }

    pub(super) struct LinuxTray {
        runtime: Handle,
        handle: Arc<Mutex<Option<ksni::Handle<LinuxTrayItem>>>>,
        latest_state: Arc<Mutex<TrayState>>,
        online: Arc<AtomicBool>,
        shutdown_requested: Arc<AtomicBool>,
    }

    impl LinuxTray {
        pub(super) fn start(
            runtime: &Handle,
            initial: TrayState,
            on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>,
        ) -> Self {
            let icons = TrayIcon::ALL.map(|icon| {
                argb_pixmaps(icon)
                    .into_iter()
                    .map(|(width, height, data)| Icon {
                        width,
                        height,
                        data,
                    })
                    .collect()
            });

            let online = Arc::new(AtomicBool::new(false));
            let shutdown_requested = Arc::new(AtomicBool::new(false));
            let handle_slot: Arc<Mutex<Option<ksni::Handle<LinuxTrayItem>>>> =
                Arc::new(Mutex::new(None));
            let latest_state = Arc::new(Mutex::new(initial));

            let item = LinuxTrayItem {
                state: initial,
                icons,
                on_command: on_command.clone(),
            };

            let spawn_handle_slot = handle_slot.clone();
            let spawn_latest = latest_state.clone();
            let spawn_online = online.clone();
            let spawn_shutdown = shutdown_requested.clone();

            runtime.spawn(async move {
                // Without a D-Bus session bus there is no tray; degrade silently.
                let Ok(tray_handle) = item.assume_sni_available(true).spawn().await else {
                    return;
                };
                if spawn_shutdown.load(Ordering::Acquire) {
                    tray_handle.shutdown().await;
                    return;
                }
                *spawn_handle_slot.lock().unwrap() = Some(tray_handle.clone());
                let current = *spawn_latest.lock().unwrap();
                if current != initial {
                    let _ = tray_handle.update(|t| t.state = current).await;
                }
                let _ = watch_tray_host(|available| {
                    if !spawn_shutdown.load(Ordering::Acquire)
                        && spawn_online.swap(available, Ordering::AcqRel) != available
                    {
                        on_command(TrayCommand::AvailabilityChanged);
                    }
                })
                .await;
            });

            Self {
                runtime: runtime.clone(),
                handle: handle_slot,
                latest_state,
                online,
                shutdown_requested,
            }
        }

        pub(super) fn update(&self, state: TrayState) {
            *self.latest_state.lock().unwrap() = state;
            let handle = self.handle.lock().unwrap().clone();
            if let Some(handle) = handle {
                self.runtime.spawn(async move {
                    let _ = handle.update(|t| t.state = state).await;
                });
            }
        }

        pub(super) fn is_available(&self) -> bool {
            self.online.load(Ordering::Acquire)
        }

        pub(super) fn run_shutdown_future<F>(runtime: &Handle, fut: F)
        where
            F: std::future::Future<Output = ()> + Send + 'static,
        {
            if Handle::try_current().is_ok() {
                runtime.spawn(fut);
            } else {
                // The timeout needs the runtime's timer, so create it inside the runtime.
                runtime.block_on(async move {
                    let _ = tokio::time::timeout(Duration::from_millis(500), fut).await;
                });
            }
        }

        pub(super) fn shutdown(&mut self) {
            self.shutdown_requested.store(true, Ordering::Release);
            self.online.store(false, Ordering::Release);
            let handle = self.handle.lock().unwrap().take();
            if let Some(handle) = handle {
                Self::run_shutdown_future(&self.runtime, async move {
                    handle.shutdown().await;
                });
            }
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::JoinHandle;

    use windows_sys::Win32::Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
        DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW,
        GetSystemMetrics, GetWindowLongPtrW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
        LoadIconW, LoadImageW, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG,
        PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON,
        SM_CYSMICON, SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_DESTROY,
        WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    };

    use super::{
        TrayCommand, TrayIcon, TrayState, session_label, tooltip_text, update_label,
        visibility_label, wake_label,
    };

    const TRAY_ICON_ID: u32 = 1;
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_UPDATE: u32 = WM_APP + 2;
    const WM_TRAY_SHUTDOWN: u32 = WM_APP + 3;

    const MENU_TOGGLE_VISIBLE: usize = 1001;
    const MENU_TOGGLE_SESSION: usize = 1002;
    const MENU_TOGGLE_WAKE: usize = 1003;
    const MENU_CHECK_UPDATES: usize = 1004;
    const MENU_QUIT: usize = 1005;

    #[derive(Clone, Copy)]
    struct SendHwnd(HWND);

    // SAFETY: Posting messages to an HWND via PostMessageW is thread-safe in Win32.
    unsafe impl Send for SendHwnd {}
    unsafe impl Sync for SendHwnd {}

    struct WinTrayContext {
        state: Arc<Mutex<TrayState>>,
        on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>,
        icons: TrayIcons,
        taskbar_created_msg: u32,
        icon_added: bool,
    }

    pub(super) struct WindowsTray {
        hwnd: SendHwnd,
        state: Arc<Mutex<TrayState>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WindowsTray {
        pub(super) fn start(
            initial: TrayState,
            on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>,
        ) -> Option<Self> {
            let state = Arc::new(Mutex::new(initial));
            let thread_state = state.clone();
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<SendHwnd>>(1);

            let thread = std::thread::Builder::new()
                .name("freefall-tray".to_owned())
                .spawn(move || {
                    run_tray_thread(thread_state, on_command, ready_tx);
                })
                .ok()?;

            match ready_rx.recv() {
                Ok(Some(hwnd)) => Some(Self {
                    hwnd,
                    state,
                    thread: Some(thread),
                }),
                _ => {
                    let _ = thread.join();
                    None
                }
            }
        }

        pub(super) fn update(&self, next: TrayState) {
            *self.state.lock().unwrap() = next;
            unsafe {
                let _ = PostMessageW(self.hwnd.0, WM_TRAY_UPDATE, 0, 0);
            }
        }

        pub(super) fn shutdown(&mut self) {
            unsafe {
                let _ = PostMessageW(self.hwnd.0, WM_TRAY_SHUTDOWN, 0, 0);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn write_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (slot, unit) in dst.iter_mut().take(127).zip(text.encode_utf16()) {
            *slot = unit;
        }
    }

    fn build_notify_icon_data(hwnd: HWND, hicon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = hicon;
        write_tip(&mut nid.szTip, tip);
        nid
    }

    /// Indexed by `TrayIcon`; `owned` lists the handles to destroy.
    struct TrayIcons {
        handles: [HICON; 4],
        owned: Vec<HICON>,
    }

    impl TrayIcons {
        fn load(hinstance: *mut core::ffi::c_void) -> Self {
            let (cx, cy) = unsafe {
                (
                    GetSystemMetrics(SM_CXSMICON).max(16),
                    GetSystemMetrics(SM_CYSMICON).max(16),
                )
            };
            let mut owned = Vec::new();
            // Resource ID 1 is embedded by build.rs from packaging/freefall.rc (MAKEINTRESOURCEW(1)).
            let mut idle = unsafe {
                LoadImageW(
                    hinstance,
                    std::ptr::without_provenance(1),
                    IMAGE_ICON,
                    cx,
                    cy,
                    LR_DEFAULTCOLOR,
                )
            } as HICON;
            if idle.is_null() {
                idle = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
            } else {
                owned.push(idle);
            }
            let handles = TrayIcon::ALL.map(|icon| {
                if icon == TrayIcon::Idle {
                    return idle;
                }
                match create_icon(hinstance, icon, cx as u32) {
                    Some(handle) => {
                        owned.push(handle);
                        handle
                    }
                    None => idle,
                }
            });
            Self { handles, owned }
        }

        fn get(&self, state: TrayState) -> HICON {
            self.handles[TrayIcon::for_state(state) as usize]
        }
    }

    impl Drop for TrayIcons {
        fn drop(&mut self) {
            for &icon in &self.owned {
                unsafe {
                    let _ = DestroyIcon(icon);
                }
            }
        }
    }

    fn create_icon(hinstance: *mut core::ffi::c_void, icon: TrayIcon, size: u32) -> Option<HICON> {
        let mut pixels = icon.render(size)?.into_raw();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        // The alpha channel sets transparency, so the word-aligned 1-bpp AND mask stays clear.
        let mask = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
        let handle = unsafe {
            CreateIcon(
                hinstance,
                size as i32,
                size as i32,
                1,
                32,
                mask.as_ptr(),
                pixels.as_ptr(),
            )
        };
        (!handle.is_null()).then_some(handle)
    }

    fn run_tray_thread(
        state: Arc<Mutex<TrayState>>,
        on_command: Arc<dyn Fn(TrayCommand) + Send + Sync>,
        ready_tx: mpsc::SyncSender<Option<SendHwnd>>,
    ) {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = to_wide("FreefallTrayWindowClass");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name.as_ptr(),
                ..std::mem::zeroed()
            };
            if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                let _ = ready_tx.send(None);
                return;
            }

            // Use a hidden top-level window (not HWND_MESSAGE) so TaskbarCreated
            // broadcast messages arrive if explorer.exe restarts.
            let title = to_wide("Freefall Tray");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                let _ = ready_tx.send(None);
                return;
            }

            let icons = TrayIcons::load(hinstance);
            let taskbar_created = to_wide("TaskbarCreated");
            let taskbar_created_msg = RegisterWindowMessageW(taskbar_created.as_ptr());

            let initial_state = *state.lock().unwrap();
            let tip = tooltip_text(initial_state);
            let nid = build_notify_icon_data(hwnd, icons.get(initial_state), &tip);
            let added = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
            if !added {
                let _ = DestroyWindow(hwnd);
                let _ = ready_tx.send(None);
                return;
            }

            let mut ctx = Box::new(WinTrayContext {
                state,
                on_command,
                icons,
                taskbar_created_msg,
                icon_added: true,
            });
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&mut *ctx as *mut WinTrayContext) as isize,
            );

            let _ = ready_tx.send(Some(SendHwnd(hwnd)));

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            // Clean up any remaining icon/resources after the message loop ends.
            if ctx.icon_added {
                let nid = build_notify_icon_data(hwnd, null_mut(), "");
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                ctx.icon_added = false;
            }
        }
    }

    unsafe fn show_context_menu(hwnd: HWND, ctx: &WinTrayContext) {
        let state = *ctx.state.lock().unwrap();
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }

        let vis_label = to_wide(visibility_label(state.bar_visible));
        let sess_label = to_wide(session_label(state.connection));
        let wake_lbl = state
            .wake_available
            .then(|| to_wide(wake_label(state.wake_word, state.wake_ready)));
        let update_lbl = to_wide(update_label(state.update_available));
        let quit_label = to_wide("Quit Freefall");
        let wake_flags = MF_STRING
            | if state.wake_word {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };

        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE_VISIBLE, vis_label.as_ptr());
            let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE_SESSION, sess_label.as_ptr());
            if let Some(wake_lbl) = &wake_lbl {
                let _ = AppendMenuW(menu, wake_flags, MENU_TOGGLE_WAKE, wake_lbl.as_ptr());
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_CHECK_UPDATES, update_lbl.as_ptr());
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, quit_label.as_ptr());

            let _ = SetForegroundWindow(hwnd);
            let mut pt: POINT = std::mem::zeroed();
            let _ = GetCursorPos(&mut pt);
            let selected = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                0,
                hwnd,
                null(),
            ) as usize;
            let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
            let _ = DestroyMenu(menu);

            let cmd = match selected {
                MENU_TOGGLE_VISIBLE => Some(if state.bar_visible {
                    TrayCommand::HideBar
                } else {
                    TrayCommand::ShowBar
                }),
                MENU_TOGGLE_SESSION => Some(TrayCommand::ToggleSession),
                MENU_TOGGLE_WAKE if state.wake_available => Some(TrayCommand::ToggleWakeWord),
                MENU_CHECK_UPDATES => Some(TrayCommand::CheckForUpdates),
                MENU_QUIT => Some(TrayCommand::Quit),
                _ => None,
            };
            if let Some(cmd) = cmd {
                (ctx.on_command)(cmd);
            }
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WinTrayContext;
        if let Some(ctx) = unsafe { ptr.as_mut() } {
            if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
                let state = *ctx.state.lock().unwrap();
                let tip = tooltip_text(state);
                let nid = build_notify_icon_data(hwnd, ctx.icons.get(state), &tip);
                ctx.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) != 0 };
                return 0;
            }
            match msg {
                WM_TRAY_CALLBACK => {
                    let event = (lparam as u32) & 0xffff;
                    match event {
                        WM_LBUTTONUP => {
                            (ctx.on_command)(TrayCommand::ToggleVisible);
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => unsafe {
                            show_context_menu(hwnd, ctx);
                        },
                        _ => {}
                    }
                    return 0;
                }
                WM_TRAY_UPDATE => {
                    if ctx.icon_added {
                        let state = *ctx.state.lock().unwrap();
                        let tip = tooltip_text(state);
                        let nid = build_notify_icon_data(hwnd, ctx.icons.get(state), &tip);
                        unsafe {
                            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                        }
                    }
                    return 0;
                }
                WM_TRAY_SHUTDOWN => {
                    if ctx.icon_added {
                        let nid = build_notify_icon_data(hwnd, null_mut(), "");
                        unsafe {
                            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                        }
                        ctx.icon_added = false;
                    }
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    if ctx.icon_added {
                        let nid = build_notify_icon_data(hwnd, null_mut(), "");
                        unsafe {
                            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                        }
                        ctx.icon_added = false;
                    }
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        PostQuitMessage(0);
                    }
                    return 0;
                }
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_labels_and_tooltips_reflect_state() {
        assert_eq!(visibility_label(true), "Hide control bar");
        assert_eq!(visibility_label(false), "Show control bar");

        assert_eq!(session_label(ConnectionState::Disconnected), "Connect");
        assert_eq!(
            session_label(ConnectionState::Connecting),
            "Cancel connection"
        );
        assert_eq!(session_label(ConnectionState::Connected), "Stop session");
        assert_eq!(session_label(ConnectionState::Demo), "Stop overlay preview");

        assert_eq!(wake_label(false, false), "Wake-word listening");
        assert_eq!(wake_label(true, false), "Wake-word listening (starting…)");
        assert_eq!(wake_label(true, true), "Wake-word listening");
        assert_eq!(update_label(false), "Check for updates");
        assert_eq!(update_label(true), "Update available…");

        let mut st = TrayState::default();
        assert_eq!(tooltip_text(st), "Freefall");

        st.wake_word = true;
        assert_eq!(tooltip_text(st), "Freefall — Starting wake word…");

        st.wake_ready = true;
        assert_eq!(tooltip_text(st), "Freefall — Listening for wake word");

        st.connection = ConnectionState::Connected;
        assert_eq!(tooltip_text(st), "Freefall — Connected (Wake-word on)");

        st.wake_word = false;
        assert_eq!(tooltip_text(st), "Freefall — Connected");

        st.wake_available = false;
        st.wake_word = true;
        st.connection = ConnectionState::Disconnected;
        assert_eq!(tooltip_text(st), "Freefall");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tray_menu_omits_wake_item_when_wake_is_unavailable() {
        assert!(linux_impl::menu_has_wake_item(TrayState {
            wake_available: true,
            ..TrayState::default()
        }));
        assert!(!linux_impl::menu_has_wake_item(TrayState {
            wake_available: false,
            ..TrayState::default()
        }));
    }

    #[test]
    fn rgba_to_argb32_converts_pixel_channel_order() {
        let rgba = [0x11, 0x22, 0x33, 0xAA, 0xFF, 0x00, 0x80, 0x40];
        assert_eq!(
            rgba_to_argb32(&rgba),
            vec![0xAA, 0x11, 0x22, 0x33, 0x40, 0xFF, 0x00, 0x80]
        );
    }

    #[test]
    fn tray_icons_have_distinct_edges() {
        let opaque = |icon| {
            let pixmaps = argb_pixmaps(icon);
            assert_eq!(
                pixmaps.iter().map(|p| (p.0, p.1)).collect::<Vec<_>>(),
                [(32, 32), (64, 64)]
            );
            let (_, _, argb) = &pixmaps[0];
            assert_eq!(argb.len(), 32 * 32 * 4);
            // Transparent corners, and a tile edge that the plain mark lacks.
            assert_eq!(argb[0], 0);
            let edge = &argb[16 * 4..][..4];
            (edge[0] == 255).then(|| [edge[1], edge[2], edge[3]])
        };
        assert_eq!(opaque(TrayIcon::Idle), None);
        assert_eq!(opaque(TrayIcon::Listening), Some(LISTENING_OUTLINE));
        assert_eq!(opaque(TrayIcon::Connecting), Some([0xd9, 0x77, 0x06]));
        assert_eq!(opaque(TrayIcon::Live), Some([0x16, 0xa3, 0x4a]));
    }

    #[test]
    fn listening_icon_is_hollow_and_sessions_are_filled() {
        for size in [16, 20, 24, 32, 64] {
            // Between the edge and the glyph, clear of both except for antialiasing.
            let inside = |icon: TrayIcon| {
                let (x, y) = (size / 2, size * 13 / 16);
                icon.render(size).unwrap().get_pixel(x, y)[3]
            };
            assert!(inside(TrayIcon::Listening) < 16, "{size}px");
            assert_eq!(inside(TrayIcon::Connecting), 255, "{size}px");
            assert_eq!(inside(TrayIcon::Live), 255, "{size}px");
        }
    }

    #[test]
    fn tray_icon_shows_standby_only_while_the_wake_word_is_heard() {
        let listening = TrayState {
            wake_word: true,
            wake_ready: true,
            ..TrayState::default()
        };
        let icon = TrayIcon::for_state;
        assert_eq!(icon(TrayState::default()), TrayIcon::Idle);
        assert_eq!(icon(listening), TrayIcon::Listening);
        for not_listening in [
            TrayState {
                wake_word: false,
                ..listening
            },
            TrayState {
                wake_ready: false,
                ..listening
            },
            TrayState {
                wake_available: false,
                ..listening
            },
        ] {
            assert_eq!(icon(not_listening), TrayIcon::Idle);
        }
        for (connection, expected) in [
            (ConnectionState::Demo, TrayIcon::Listening),
            (ConnectionState::Connecting, TrayIcon::Connecting),
            (ConnectionState::Connected, TrayIcon::Live),
        ] {
            assert_eq!(
                icon(TrayState {
                    connection,
                    ..listening
                }),
                expected
            );
        }
    }

    #[test]
    fn disabled_tray_is_unavailable_and_safe_to_update() {
        let mut tray = TrayHandle::disabled();
        assert!(!tray.is_available());
        tray.update(TrayState::default());
        tray.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_shutdown_timeout_runs_inside_runtime_from_external_thread() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .expect("build runtime");
        let handle = rt.handle().clone();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_clone = Arc::clone(&ran);
        std::thread::spawn(move || {
            linux_impl::LinuxTray::run_shutdown_future(&handle, async move {
                ran_clone.store(true, std::sync::atomic::Ordering::Release);
            });
        })
        .join()
        .expect("shutdown from non-tokio thread must not panic");
        assert!(ran.load(std::sync::atomic::Ordering::Acquire));
    }
}
