use crate::telemetry::{nvidia_runtime_status, GpuRuntime};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    App, AppHandle, Emitter, Manager, State, WebviewWindowBuilder, Window, WindowEvent,
};

const MAIN_WINDOW: &str = "main";
const TRAY_ID: &str = "revo-panel";
const RELEASE_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Default, Serialize)]
pub struct DisplayState {
    revision: u64,
    active: bool,
}

#[derive(Default)]
struct Lifecycle {
    display: DisplayState,
    hidden_since: Option<Instant>,
}

impl Lifecycle {
    fn update(&mut self, active: bool, now: Instant) -> Option<DisplayState> {
        if self.display.active == active {
            return None;
        }
        self.display = DisplayState {
            revision: self.display.revision + 1,
            active,
        };
        self.hidden_since = if active { None } else { Some(now) };
        Some(self.display)
    }

    fn should_release(&self, now: Instant) -> bool {
        !self.display.active
            && self
                .hidden_since
                .is_some_and(|since| now.duration_since(since) >= RELEASE_AFTER)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
pub enum Language {
    #[serde(rename = "zh-CN")]
    Chinese,
    #[serde(rename = "en")]
    English,
}

impl Language {
    fn menu(self) -> [&'static str; 3] {
        match self {
            Self::Chinese => ["打开控制台", "隐藏窗口", "退出程序"],
            Self::English => ["Open RevoPanel", "Hide window", "Quit RevoPanel"],
        }
    }

    fn gpu(self, state: Option<GpuRuntime>) -> &'static str {
        match (self, state) {
            (Self::Chinese, None) => "NVIDIA 独显 · 等待读取",
            (Self::Chinese, Some(GpuRuntime::Active)) => "NVIDIA 独显 · 活动",
            (Self::Chinese, Some(GpuRuntime::Suspended)) => "NVIDIA 独显 · 休眠",
            (Self::Chinese, Some(GpuRuntime::Transition)) => "NVIDIA 独显 · 切换中",
            (Self::Chinese, Some(GpuRuntime::NotDetected)) => "NVIDIA 独显 · 未检测到",
            (Self::Chinese, Some(GpuRuntime::Unknown)) => "NVIDIA 独显 · 状态未知",
            (Self::English, None) => "NVIDIA GPU · Waiting for data",
            (Self::English, Some(GpuRuntime::Active)) => "NVIDIA GPU · Active",
            (Self::English, Some(GpuRuntime::Suspended)) => "NVIDIA GPU · Suspended",
            (Self::English, Some(GpuRuntime::Transition)) => "NVIDIA GPU · Transitioning",
            (Self::English, Some(GpuRuntime::NotDetected)) => "NVIDIA GPU · Not detected",
            (Self::English, Some(GpuRuntime::Unknown)) => "NVIDIA GPU · Unknown",
        }
    }
}

#[tauri::command]
pub fn system_language() -> Language {
    for name in ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"] {
        if let Ok(value) = std::env::var(name) {
            for locale in value.split(':') {
                match locale.split(['_', '-', '.', '@']).next() {
                    Some("zh") => return Language::Chinese,
                    Some("en") => return Language::English,
                    _ => {}
                }
            }
        }
    }
    Language::English
}

struct TrayMenu {
    show: MenuItem<tauri::Wry>,
    hide: MenuItem<tauri::Wry>,
    exit: MenuItem<tauri::Wry>,
    gpu: MenuItem<tauri::Wry>,
    state: Option<GpuRuntime>,
    language: Language,
}

#[derive(Default)]
pub struct Desktop {
    exiting: AtomicBool,
    tray_available: AtomicBool,
    tray: Mutex<Option<TrayMenu>>,
    lifecycle: Mutex<Lifecycle>,
}

pub fn install_tray(app: &App) -> Result<(), Box<dyn std::error::Error>> {
    let language = system_language();
    let [show_label, hide_label, exit_label] = language.menu();
    let show = MenuItem::with_id(app, "tray-show", show_label, true, None::<&str>)?;
    let hide = MenuItem::with_id(app, "tray-hide", hide_label, true, None::<&str>)?;
    let gpu = MenuItem::with_id(
        app,
        "tray-gpu-status",
        language.gpu(None),
        false,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let exit = MenuItem::with_id(app, "tray-exit", exit_label, true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &hide, &gpu, &separator, &exit])?;
    let icon = app.default_window_icon().cloned().ok_or("缺少托盘图标")?;
    let builder = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .title("RevoPanel")
        .tooltip("RevoPanel")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray-show" => show_window(app),
            "tray-hide" => {
                if tray_is_available(app) {
                    hide_window(app);
                }
            }
            "tray-exit" => request_exit(app),
            _ => {}
        });
    #[cfg(target_os = "linux")]
    let builder = {
        // AppIndicator 通过磁盘文件把图标交给 Plasma，选择应用可写的缓存目录。
        let directory = app.path().app_cache_dir()?.join("tray");
        std::fs::create_dir_all(&directory)?;
        builder.temp_dir_path(directory)
    };
    builder.build(app)?;
    app.state::<Desktop>()
        .tray_available
        .store(tray_host_registered(), Ordering::Release);
    *app.state::<Desktop>()
        .tray
        .lock()
        .map_err(|_| "Tray state unavailable")? = Some(TrayMenu {
        show,
        hide,
        exit,
        gpu,
        state: None,
        language,
    });
    // 托盘独立读取 PCI 状态，窗口隐藏后无需依赖 WebView 的定时器。
    let app = app.handle().clone();
    thread::spawn(move || {
        let desktop = app.state::<Desktop>();
        while !desktop.exiting.load(Ordering::Acquire) {
            desktop
                .tray_available
                .store(tray_host_registered(), Ordering::Release);
            let current = Some(nvidia_runtime_status());
            if let Ok(mut tray) = desktop.tray.lock() {
                if let Some(tray) = tray.as_mut() {
                    if tray.state != current
                        && tray.gpu.set_text(tray.language.gpu(current)).is_ok()
                    {
                        tray.state = current;
                    }
                }
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
    Ok(())
}

#[tauri::command]
pub async fn set_language(desktop: State<'_, Desktop>, language: Language) -> Result<(), String> {
    let mut tray = desktop.tray.lock().map_err(|_| "Tray state unavailable")?;
    if let Some(tray) = tray.as_mut() {
        if tray.language != language {
            let [show, hide, exit] = language.menu();
            // 一起更新菜单和 GPU 状态，避免等待下一次 PCI 采样才切换语言。
            tray.show
                .set_text(show)
                .map_err(|error| error.to_string())?;
            tray.hide
                .set_text(hide)
                .map_err(|error| error.to_string())?;
            tray.exit
                .set_text(exit)
                .map_err(|error| error.to_string())?;
            tray.gpu
                .set_text(language.gpu(tray.state))
                .map_err(|error| error.to_string())?;
            tray.language = language;
        }
    }
    Ok(())
}

pub fn show_window(app: &AppHandle) {
    if app.state::<Desktop>().exiting.load(Ordering::Acquire) {
        return;
    }
    let window = app.get_webview_window(MAIN_WINDOW).map(Ok).unwrap_or_else(|| {
        // 配置保留窗口尺寸和安全策略，但只在用户打开时建立 WebView。
        let builder = WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?;
        #[cfg(feature = "session-test")]
        let builder = if std::env::var("REVO_PANEL_TEST_SEED").as_deref() == Ok("1") {
            builder.initialization_script("if (localStorage.getItem('revo-panel.turbo-on-battery.v1') === null) { localStorage.setItem('revo-panel.turbo-on-battery.v1', 'true'); localStorage.setItem('revo-panel.chassis-last-sent.v1', JSON.stringify({front:{name:'static',brightness:42,speed:5,direction:1,color:'#32D4FF'}})); }")
        } else { builder };
        builder.build()
    });
    match window {
        Ok(window) => {
            // GTK 在隐藏和图标化时使用不同的状态，只恢复真正最小化的窗口。
            if window.is_minimized().unwrap_or(false) {
                let _ = window.unminimize();
            }
            let _ = window.show();
            let _ = window.set_focus();
            update_display(app, true);
        }
        Err(error) => eprintln!("无法打开控制台：{error}"),
    }
}

fn update_display(app: &AppHandle, active: bool) {
    let changed = app
        .state::<Desktop>()
        .lifecycle
        .lock()
        .unwrap()
        .update(active, Instant::now());
    if let Some(display) = changed {
        let _ = app.emit("display-active", display);
    }
}

pub(crate) fn hide_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        if window.hide().is_ok() {
            update_display(app, false);
        }
    }
}

#[tauri::command]
pub fn display_active(app: AppHandle) -> DisplayState {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        update_display(
            &app,
            window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false),
        );
    }
    app.state::<Desktop>().lifecycle.lock().unwrap().display
}

pub fn start(app: &App) {
    let background = std::env::args().any(|arg| matches!(arg.as_str(), "--background" | "--autostart"))
        || std::env::var_os("DESKTOP_AUTOSTART_ID").is_some()
        || std::env::var_os("XDG_AUTOSTART_ID").is_some()
        // 兼容旧 KDE 自启动项 Exec=revo-panel，由 systemd 代启动时可能不带参数。
        || std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|group| group.contains("app-RevoPanel@autostart.service"));
    if !background {
        show_window(app.handle());
    }
    let app = app.handle().clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(500));
        if app.state::<Desktop>().exiting.load(Ordering::Acquire) {
            break;
        }
        let handle = app.clone();
        // 显示、销毁与再次启动都在 GTK 主线程执行，过期的计时任务不能销毁新窗口。
        let _ = app.run_on_main_thread(move || {
            if handle.state::<Desktop>().exiting.load(Ordering::Acquire) {
                return;
            }
            let tray = handle
                .state::<Desktop>()
                .tray_available
                .load(Ordering::Acquire);
            if let Some(window) = handle.get_webview_window(MAIN_WINDOW) {
                let visible = window.is_visible().unwrap_or(false);
                let active = visible && !window.is_minimized().unwrap_or(false);
                update_display(&handle, active);
                if !visible && !tray {
                    show_window(&handle);
                } else if tray
                    && handle
                        .state::<Desktop>()
                        .lifecycle
                        .lock()
                        .unwrap()
                        .should_release(Instant::now())
                {
                    if let Err(error) = window.destroy() {
                        eprintln!("无法释放隐藏窗口：{error}");
                    }
                }
            } else if !tray {
                // 无宿主或宿主退出后必须提供可见入口，不能留下无法打开的后台进程。
                show_window(&handle);
            }
        });
    });
}

#[cfg(target_os = "linux")]
fn tray_host_registered() -> bool {
    #[cfg(feature = "session-test")]
    return std::env::var("REVO_PANEL_TEST_TRAY").as_deref() == Ok("1");
    #[cfg(not(feature = "session-test"))]
    {
        use dbus::blocking::{stdintf::org_freedesktop_dbus::Properties, Connection};

        let Ok(connection) = Connection::new_session() else {
            return false;
        };
        // 托盘对象可以在没有宿主的桌面上创建，关闭前仍要确认能从托盘恢复窗口。
        connection
            .with_proxy(
                "org.kde.StatusNotifierWatcher",
                "/StatusNotifierWatcher",
                Duration::from_millis(300),
            )
            .get(
                "org.kde.StatusNotifierWatcher",
                "IsStatusNotifierHostRegistered",
            )
            .unwrap_or(false)
    }
}

#[cfg(not(target_os = "linux"))]
fn tray_host_registered() -> bool {
    true
}

fn tray_is_available(app: &AppHandle) -> bool {
    app.tray_by_id(TRAY_ID).is_some() && tray_host_registered()
}

pub fn can_stay_in_tray(app: &AppHandle) -> bool {
    app.state::<Desktop>().exiting.load(Ordering::Acquire) || tray_is_available(app)
}

pub fn handle_window_event(window: &Window, event: &WindowEvent) {
    if window.label() != MAIN_WINDOW {
        return;
    }
    if let WindowEvent::CloseRequested { api, .. } = event {
        api.prevent_close();
        let app = window.app_handle();
        if app.state::<Desktop>().exiting.load(Ordering::Acquire) {
            return;
        }
        if !tray_is_available(app) || window.hide().is_err() {
            request_exit(app);
        } else {
            update_display(app, false);
        }
    } else if matches!(event, WindowEvent::Resized(_) | WindowEvent::Focused(_)) {
        update_display(
            window.app_handle(),
            window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false),
        );
    }
}

pub fn request_exit(app: &AppHandle) {
    let desktop = app.state::<Desktop>();
    if desktop.exiting.swap(true, Ordering::AcqRel) {
        return;
    }
    app.state::<crate::Hardware>()
        .closing
        .store(true, Ordering::Release);
    crate::session::shutdown(app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_invalidates_hidden_release_and_old_display_versions() {
        let now = Instant::now();
        let mut lifecycle = Lifecycle::default();
        assert!(!lifecycle.should_release(now + RELEASE_AFTER));
        assert!(lifecycle.update(true, now).unwrap().active);
        let hidden = lifecycle.update(false, now).unwrap();
        assert!(!lifecycle.should_release(now + RELEASE_AFTER - Duration::from_millis(1)));
        assert!(lifecycle.should_release(now + RELEASE_AFTER));
        let shown = lifecycle.update(true, now + RELEASE_AFTER).unwrap();
        assert!(shown.revision > hidden.revision);
        assert!(!lifecycle.should_release(now + RELEASE_AFTER * 2));
        lifecycle.update(false, now + RELEASE_AFTER * 2);
        assert!(!lifecycle.should_release(now + RELEASE_AFTER * 2));
    }
}
