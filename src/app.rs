//! Application entry point: hidden message window, tray icon, global shortcut
//! and the two visible windows (settings and the captured-text popup).

use std::cell::RefCell;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::w;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
    DispatchMessageW, FindWindowW, GetMessagePos, GetMessageW, GetWindowThreadProcessId, KillTimer,
    LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, TranslateMessage, IDC_ARROW, MSG, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY,
    SetTimer, WM_CLIPBOARDUPDATE, WM_HOTKEY, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
};

use crate::capture::{read_capture, Capture};
use crate::config::{set_run_at_login, Config, HistoryConfig, KeyHotkey, RetrievalMethod};
use crate::engine::{CaptureEngine, CaptureRequest};
use crate::hook::{self, MouseHook};
use crate::history_window;
use crate::result;
use crate::settings;
use crate::text::join_segments;
use crate::tray::{self, TrayAction};
use crate::win32;

pub const WM_APP_TRAY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
pub const WM_APP_CAPTURE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;
pub const WM_APP_SHOW: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 3;
const WM_APP_CAPTURE_READY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 4;
const WM_APP_SHOW_HISTORY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 5;
const WM_APP_HISTORY_READ: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 6;

const CLASS_MAIN: &str = "TextifyRS_Main";
const HOTKEY_ID: i32 = 1;
const HISTORY_HOTKEY_ID: i32 = 2;
const TIMER_RETRY_TRAY: usize = 1;
const TIMER_TRAY_CAPTURE: usize = 2;
const TIMER_HISTORY_SAVE: usize = 3;
const MUTEX_NAME: &str = "Local\\TextifyRS.SingleInstance";

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

struct AppState {
    hwnd: HWND,
    cfg: Config,
    ini_path: PathBuf,
    icon: HICON,
    hook: Option<MouseHook>,
    hotkey_registered: bool,
    history_hotkey_registered: bool,
    tray_added: bool,
    result: HWND,
    settings: HWND,
    engine: CaptureEngine,
}

thread_local! {
    static STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

pub fn main_entry() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--capture") {
        debug_capture(&args);
        return;
    }

    let launch = launch_window(&args);

    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\TextifyRS.SingleInstance")) };
    let Ok(mutex) = mutex else {
        win32::show_error(
            HWND::default(),
            "Не удалось создать мьютекс единственного экземпляра.",
            "Textify RS",
        );
        return;
    };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let class_name = win32::wide(CLASS_MAIN);
        let existing = unsafe { FindWindowW(PCWSTR(class_name.as_ptr()), None).unwrap_or_default() };
        if let Some(message) = launch.filter(|_| !win32::hwnd_is_null(existing)) {
            unsafe {
                let mut pid = 0;
                GetWindowThreadProcessId(existing, Some(&mut pid));
                if pid != 0 {
                    let _ = AllowSetForegroundWindow(pid);
                }
                let _ = PostMessageW(existing, message, WPARAM(0), LPARAM(0));
            }
        }
        let _ = unsafe { CloseHandle(mutex) };
        return;
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let ini_path = config_path();
    let cfg = Config::load(&ini_path);
    let _ = set_run_at_login(cfg.run_at_login);

    let icon = win32::make_app_icon(32).unwrap_or_default();
    register_main_class(icon);

    let class_name = win32::wide(CLASS_MAIN);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            w!("Textify RS"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            win32::instance(),
            None,
        )
    };
    let Ok(hwnd) = hwnd else {
        win32::show_error(
            HWND::default(),
            "Не удалось создать служебное окно.",
            "Textify RS",
        );
        return;
    };

    TASKBAR_CREATED.store(
        unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        Ordering::SeqCst,
    );

    let hwnd_bits = win32::hwnd_to_isize(hwnd);
    let Ok(engine) = CaptureEngine::start(move || unsafe {
        let _ = PostMessageW(
            win32::hwnd_from_isize(hwnd_bits),
            WM_APP_CAPTURE_READY,
            WPARAM(0),
            LPARAM(0),
        );
    }) else {
        win32::show_error(hwnd, "Не удалось запустить движок захвата.", "Textify RS");
        let _ = unsafe { DestroyWindow(hwnd) };
        let _ = unsafe { CloseHandle(mutex) };
        unsafe { CoUninitialize() };
        return;
    };

    STATE.with(|cell| {
        *cell.borrow_mut() = Some(AppState {
            hwnd,
            cfg: cfg.clone(),
            ini_path: ini_path.clone(),
            icon,
            hook: None,
            hotkey_registered: false,
            history_hotkey_registered: false,
            tray_added: false,
            result: HWND::default(),
            settings: HWND::default(),
            engine,
        });
    });

    let _ = with_state(install_shortcuts);
    let _ = with_state(register_history_hotkey);
    history_window::start(hwnd, cfg.history, WM_APP_HISTORY_READ);
    ensure_tray_icon();

    if let Some(message) = launch {
        let _ = unsafe { PostMessageW(hwnd, message, WPARAM(0), LPARAM(0)) };
    }

    unsafe {
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if history_window::handle_message(&message) { continue; }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    with_state(|state| {
        if state.tray_added {
            tray::remove(state.hwnd);
        }
        if state.hotkey_registered {
            let _ = unsafe { UnregisterHotKey(state.hwnd, HOTKEY_ID) };
        }
        if state.history_hotkey_registered {
            let _ = unsafe { UnregisterHotKey(state.hwnd, HISTORY_HOTKEY_ID) };
        }
        state.hook.take();
        if !state.icon.0.is_null() {
            let _ = unsafe { DestroyIcon(state.icon) };
        }
    });
    STATE.with(|cell| {
        cell.borrow_mut().take();
    });

    let _ = unsafe { CloseHandle(mutex) };
    unsafe { CoUninitialize() };
    let _ = MUTEX_NAME;
}

fn launch_window(args: &[String]) -> Option<u32> {
    if args.iter().any(|arg| arg == "-hidewnd" || arg == "--hidden") {
        None
    } else if args.iter().any(|arg| arg == "--settings")
        && !args.iter().any(|arg| arg == "--history")
    {
        Some(WM_APP_SHOW)
    } else {
        Some(WM_APP_SHOW_HISTORY)
    }
}

#[cfg(test)]
#[test]
fn manual_launch_opens_history_and_autostart_stays_hidden() {
    let args = |values: &[&str]| values.iter().map(|value| (*value).into()).collect::<Vec<String>>();
    assert_eq!(launch_window(&[]), Some(WM_APP_SHOW_HISTORY));
    assert_eq!(launch_window(&args(&["--history"])), Some(WM_APP_SHOW_HISTORY));
    assert_eq!(launch_window(&args(&["--settings"])), Some(WM_APP_SHOW));
    assert_eq!(launch_window(&args(&["-hidewnd"])), None);
    assert_eq!(launch_window(&args(&["--hidden", "--history"])), None);
}

/// Applies and persists a new configuration. Returns the INI write error, if
/// any, so the caller can tell the user instead of claiming "saved".
pub fn apply_config(mut cfg: Config, ini_path: &Path) -> Result<(), String> {
    if let Some(history) = with_state(|state| state.cfg.history.clone()) {
        cfg.history = history;
    }
    let save_result = cfg.save(ini_path).map_err(|error| error.to_string());
    let _ = set_run_at_login(cfg.run_at_login);
    let errors = with_state(|state| {
        let shortcuts_changed = state.cfg.mouse != cfg.mouse
            || state.cfg.exclude != cfg.exclude
            || state.cfg.keyboard != cfg.keyboard;
        state.cfg = cfg;
        let errors = if shortcuts_changed || state.hook.is_none()
            || (state.cfg.keyboard.is_some() && !state.hotkey_registered)
        {
            install_shortcuts(state)
        } else {
            Vec::new()
        };
        if state.tray_added {
            tray::update(state.hwnd, state.icon, &tray_tip(&state.cfg), WM_APP_TRAY);
        }
        errors
    })
    .unwrap_or_default();
    let hwnd = with_state(|state| state.hwnd).unwrap_or_default();
    show_shortcut_errors(hwnd, errors);
    save_result
}

fn register_history_hotkey(state: &mut AppState) -> bool {
    if state.history_hotkey_registered {
        let _ = unsafe { UnregisterHotKey(state.hwnd, HISTORY_HOTKEY_ID) };
    }
    state.history_hotkey_registered = state.cfg.history.shortcut.is_some_and(|hotkey| unsafe {
        RegisterHotKey(state.hwnd, HISTORY_HOTKEY_ID, modifier_flags(&hotkey), hotkey.vk).is_ok()
    });
    state.cfg.history.shortcut.is_none() || state.history_hotkey_registered
}

pub(crate) fn apply_history_config(history: HistoryConfig) -> Result<(), String> {
    let (mut cfg, path) = with_state(|state| (state.cfg.clone(), state.ini_path.clone()))
        .ok_or_else(|| "Настройки недоступны".to_string())?;
    cfg.history = history.clone();
    cfg.save(&path).map_err(|error| error.to_string())?;
    let registered = with_state(|state| {
        let shortcut_changed = state.cfg.history.shortcut != history.shortcut;
        state.cfg.history = history.clone();
        if shortcut_changed || (history.shortcut.is_some() && !state.history_hotkey_registered) {
            register_history_hotkey(state)
        } else {
            true
        }
    }).unwrap_or(false);
    history_window::configure(history);
    if registered { Ok(()) } else { Err("Горячая клавиша истории занята. Историю можно открыть из трея.".into()) }
}

pub(crate) fn schedule_history_save(owner: HWND) {
    let _ = unsafe { SetTimer(owner, TIMER_HISTORY_SAVE, 700, None) };
}

pub(crate) fn show_history() {
    if let Some(icon) = with_state(|state| state.icon) {
        history_window::show(icon);
    }
}

pub fn quit() {
    let hwnd = with_state(|state| state.hwnd).unwrap_or_default();
    if !win32::hwnd_is_null(hwnd) {
        let _ = unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

pub(crate) fn show_settings() {
    let (owner, icon, cfg, path, existing) = match with_state(|state| {
        (
            state.hwnd,
            state.icon,
            state.cfg.clone(),
            state.ini_path.clone(),
            state.settings,
        )
    }) {
        Some(value) => value,
        None => return,
    };

    if !win32::hwnd_is_null(existing) {
        settings::reveal(existing);
        return;
    }

    if let Some(hwnd) = settings::show(owner, icon, &cfg, &path) {
        with_state(|state| state.settings = hwnd);
        let errors = with_state(|state| shortcut_errors(state)).unwrap_or_default();
        show_shortcut_errors(hwnd, errors);
    }
}

fn capture_now(point: POINT, menu_mode: bool) {
    let Some((cfg, result_hwnd)) = with_state(|state| {
        (state.cfg.clone(), std::mem::take(&mut state.result))
    }) else {
        return;
    };

    if !win32::hwnd_is_null(result_hwnd) {
        let _ = unsafe { DestroyWindow(result_hwnd) };
    }

    let request = CaptureRequest::new(point, cfg, menu_mode);
    with_state(|state| state.engine.submit(request));
}

pub(crate) fn result_closed(hwnd: HWND) {
    with_state(|state| {
        if state.result == hwnd {
            state.result = HWND::default();
        }
    });
}

fn show_capture(point: POINT, cfg: &Config, capture: Option<Capture>) {
    let Some((owner, icon)) = with_state(|state| (state.hwnd, state.icon)) else {
        return;
    };
    let (capture, is_placeholder) = match capture {
        Some(capture) => (capture, false),
        None => (placeholder(point, cfg), true),
    };
    // Nothing useful to copy when all we could show was the "no text" hint.
    let auto_copy = cfg.auto_copy && !is_placeholder;
    if let Some(hwnd) = result::show(owner, icon, point, &capture, cfg, auto_copy) {
        with_state(|state| state.result = hwnd);
    }
}

fn placeholder(point: POINT, cfg: &Config) -> Capture {
    let message = "Не удалось прочитать текст под курсором.\r\nПопробуйте навести курсор прямо на строку или выбрать распознавание с экрана (OCR) в настройках.";
    let segments = vec![message.replace("\r\n", "\n")];
    let (text, _) = join_segments(&segments);
    Capture {
        text,
        segments,
        rect: windows::Win32::Foundation::RECT {
            left: point.x,
            top: point.y,
            right: point.x + 1,
            bottom: point.y + 1,
        },
        title: String::new(),
        method: cfg.retrieval,
        menu: false,
    }
}

/// Reinstalls the mouse hook and the keyboard hotkey. Errors are returned as
/// text rather than shown here: this runs while the app state is borrowed, and
/// a modal message box would pump messages and allow reentrant access to it.
fn install_shortcuts(state: &mut AppState) -> Vec<String> {
    if let Some(mut hook) = state.hook.take() {
        hook.shutdown();
    }
    state.hook = MouseHook::install(
        state.hwnd,
        WM_APP_CAPTURE,
        state.cfg.mouse,
        state.cfg.exclude.clone(),
    );
    if state.hotkey_registered {
        let _ = unsafe { UnregisterHotKey(state.hwnd, HOTKEY_ID) };
        state.hotkey_registered = false;
    }
    if let Some(hotkey) = state.cfg.keyboard {
        state.hotkey_registered = unsafe {
            RegisterHotKey(state.hwnd, HOTKEY_ID, modifier_flags(&hotkey), hotkey.vk).is_ok()
        };
    }
    shortcut_errors(state)
}

fn shortcut_errors(state: &AppState) -> Vec<String> {
    let mut errors = Vec::new();
    if state.hook.is_none() {
        errors.push("Не удалось подключить глобальный шорткат мыши.".into());
    }
    if let Some(hotkey) = state.cfg.keyboard.filter(|_| !state.hotkey_registered) {
        errors.push(format!("Не удалось зарегистрировать клавиатурный шорткат «{}».", hotkey.label()));
    }
    errors
}

fn show_shortcut_errors(hwnd: HWND, errors: Vec<String>) {
    for message in errors {
        win32::show_error(hwnd, &message, "Textify RS");
    }
}

fn modifier_flags(hotkey: &KeyHotkey) -> HOT_KEY_MODIFIERS {
    let mut flags = MOD_NOREPEAT;
    if hotkey.ctrl {
        flags |= MOD_CONTROL;
    }
    if hotkey.alt {
        flags |= MOD_ALT;
    }
    if hotkey.shift {
        flags |= MOD_SHIFT;
    }
    if hotkey.win {
        flags |= MOD_WIN;
    }
    flags
}

fn tray_tip(config: &Config) -> String {
    format!("Textify RS — {}", config.mouse_shortcut())
}

fn ensure_tray_icon() {
    let Some((hwnd, icon, tip, registered)) =
        with_state(|state| (state.hwnd, state.icon, tray_tip(&state.cfg), state.tray_added))
    else {
        return;
    };
    let added = (registered && tray::update(hwnd, icon, &tip, WM_APP_TRAY))
        || tray::add(hwnd, icon, &tip, WM_APP_TRAY);
    with_state(|state| state.tray_added = added);
    unsafe {
        if added {
            let _ = KillTimer(hwnd, TIMER_RETRY_TRAY);
        } else {
            let _ = SetTimer(hwnd, TIMER_RETRY_TRAY, 1000, None);
        }
    }
}

fn on_tray(event: u32) {
    match event {
        WM_LBUTTONUP => show_settings(),
        WM_RBUTTONUP => {
            let config = match with_state(|state| state.cfg.clone()) {
                Some(config) => config,
                None => return,
            };
            let hwnd = with_state(|state| state.hwnd).unwrap_or_default();
            if let Some(action) = tray::show_menu(hwnd, &config) {
                handle_tray_action(action);
            }
        }
        _ => {}
    }
}

fn handle_tray_action(action: TrayAction) {
    match action {
        TrayAction::History => show_history(),
        TrayAction::ShowSettings => show_settings(),
        TrayAction::CaptureNow => {
            let hwnd = with_state(|state| state.hwnd).unwrap_or_default();
            if !win32::hwnd_is_null(hwnd) {
                let _ = unsafe { SetTimer(hwnd, TIMER_TRAY_CAPTURE, 1500, None) };
            }
        }
        TrayAction::ToggleAutoCopy => {
            with_state(|state| {
                state.cfg.auto_copy = !state.cfg.auto_copy;
                let _ = state.cfg.save(&state.ini_path);
            });
        }
        TrayAction::CycleRetrieval => {
            with_state(|state| {
                state.cfg.retrieval = state.cfg.retrieval.next();
                let _ = state.cfg.save(&state.ini_path);
            });
        }
        TrayAction::OpenIni => open_ini(),
        TrayAction::About => {
            let shortcut = with_state(|state| state.cfg.mouse_shortcut()).unwrap_or_default();
            let hwnd = with_state(|state| state.hwnd).unwrap_or_default();
            win32::show_info(
                hwnd,
                &format!(
                    "Textify RS 0.1.0\n\n\
                     Копирует текст из диалогов и окон, где его нельзя выделить.\n\n\
                     Разработчик: Харченко Евгений Сергеевич\n\
                     @domahes\n\n\
                     Шорткат мыши: {shortcut}\n\
                     Ctrl+Shift+средняя кнопка — копировать всё меню целиком.\n\
                     Клавиатурный шорткат захватывает текст под курсором.\n\n\
                     Текст берётся через UI Automation, MSAA, WM_GETTEXT и распознавание с экрана."
                ),
                "О программе",
            );
        }
        TrayAction::Exit => quit(),
    }
}

pub(crate) fn open_ini() {
    let path = with_state(|state| {
        if !state.ini_path.exists() { let _ = state.cfg.save(&state.ini_path); }
        state.ini_path.clone()
    });
    if let Some(path) = path { win32::open_in_notepad(&path); }
}

fn with_state<R>(function: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    STATE.with(|cell| {
        // try_borrow_mut: a reentrant call (a modal dialog pumping messages)
        // must degrade to a no-op instead of panicking and aborting the process.
        let mut borrowed = cell.try_borrow_mut().ok()?;
        borrowed.as_mut().map(function)
    })
}

fn config_path() -> PathBuf {
    if let Ok(executable) = env::current_exe() {
        if let Some(directory) = executable.parent() {
            let candidate = directory.join("TextifyRS.ini");
            if candidate.exists() || directory_is_writable(directory) {
                return candidate;
            }
        }
    }
    let base = env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    base.join("TextifyRS").join("settings.ini")
}

fn directory_is_writable(directory: &Path) -> bool {
    let probe = directory.join(".textify-rs-write-test");
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(probe);
            true
        }
        Err(_) => false,
    }
}

fn register_main_class(icon: HICON) {
    unsafe {
        let class_name = Box::leak(win32::wide(CLASS_MAIN).into_boxed_slice());
        let class = WNDCLASSW {
            lpfnWndProc: Some(main_wnd_proc),
            hInstance: win32::instance(),
            hIcon: icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&class);
    }
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_APP_TRAY => {
            on_tray(lparam.0 as u32);
            LRESULT(0)
        }
        WM_APP_CAPTURE => {
            capture_now(hook::unpack_point(lparam.0), wparam.0 == hook::CAPTURE_MENU);
            LRESULT(0)
        }
        WM_APP_CAPTURE_READY => {
            if let Some(response) = with_state(|state| state.engine.take_result()).flatten() {
                show_capture(response.request.point, &response.request.config, response.capture);
            }
            LRESULT(0)
        }
        WM_APP_SHOW => {
            show_settings();
            LRESULT(0)
        }
        WM_APP_SHOW_HISTORY => { show_history(); LRESULT(0) }
        WM_APP_HISTORY_READ => { history_window::clipboard_read(); LRESULT(0) }
        WM_CLIPBOARDUPDATE => { history_window::clipboard_updated(); LRESULT(0) }
        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_ID {
                capture_now(hook::unpack_point(GetMessagePos() as isize), false);
            } else if wparam.0 as i32 == HISTORY_HOTKEY_ID {
                show_history();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_RETRY_TRAY => {
            ensure_tray_icon();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRAY_CAPTURE => {
            let _ = KillTimer(hwnd, TIMER_TRAY_CAPTURE);
            capture_now(win32::cursor_pos(), false);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HISTORY_SAVE => {
            let _ = KillTimer(hwnd, TIMER_HISTORY_SAVE);
            history_window::save_pending();
            LRESULT(0)
        }
        WM_CLOSE => {
            history_window::shutdown();
            let (settings, result, tray_added) = with_state(|state| {
                (state.settings, state.result, std::mem::take(&mut state.tray_added))
            }).unwrap_or_default();
            if tray_added {
                tray::remove(hwnd);
            }
            if !win32::hwnd_is_null(settings) {
                let _ = DestroyWindow(settings);
            }
            if !win32::hwnd_is_null(result) {
                let _ = DestroyWindow(result);
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        other if other == TASKBAR_CREATED.load(Ordering::SeqCst) && other != 0 => {
            ensure_tray_icon();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

fn debug_capture(args: &[String]) {
    // Coordinates are the first two numeric arguments, so the flags may be
    // written in any order (`--capture --menu 120 340`).
    let mut coordinates = args
        .iter()
        .filter(|arg| !arg.starts_with("--"))
        .filter_map(|arg| arg.parse::<i32>().ok());
    let point = match (coordinates.next(), coordinates.next()) {
        (Some(x), Some(y)) => POINT { x, y },
        _ => win32::cursor_pos(),
    };
    let method = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--method="))
        .map(RetrievalMethod::parse)
        .unwrap_or_default();

    // `--menu` exercises the whole-menu special mode from the console.
    let menu_mode = args.iter().any(|arg| arg == "--menu");
    let capture = read_capture(point, method, menu_mode);

    match capture {
        Some(capture) => {
            println!(
                "mode: {}",
                if capture.menu {
                    "всё меню"
                } else {
                    "элемент"
                }
            );
            println!("method: {}", capture.method.label_ru());
            println!("title: {}", capture.title);
            println!(
                "rect: {},{} {}x{}",
                capture.rect.left,
                capture.rect.top,
                win32::rect_width(&capture.rect),
                win32::rect_height(&capture.rect)
            );
            println!("---");
            println!("{}", capture.text);
        }
        None => {
            println!("(no text)");
        }
    }
}
