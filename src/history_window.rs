//! Tray clipboard history, independent of text capture and its settings.

use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::cell::RefCell;
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, FillRect, GetStockObject, GetSysColorBrush, InvalidateRect, StretchDIBits,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, COLOR_WINDOW, DEFAULT_GUI_FONT, DIB_RGB_COLORS,
    PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, GetClipboardSequenceNumber, RemoveClipboardFormatListener,
};
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Controls::{BST_CHECKED, EM_LIMITTEXT, EM_SETCUEBANNER};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_CONTROL, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::clipboard::{self, Captured, Image};
use crate::config::{parse_history_exclusions, HistoryConfig, KeyHotkey};
use crate::history::{History, Kind};
use crate::win32;

const SEARCH: i32 = 1;
const FAVORITES: i32 = 2;
const LIST: i32 = 3;
const PREVIEW: i32 = 4;
const IMAGE: i32 = 5;
const DETAILS: i32 = 6;
const COPY: i32 = 7;
const PIN: i32 = 8;
const REMOVE: i32 = 9;
const ROTATE: i32 = 10;
const FLIP: i32 = 11;
const CROP: i32 = 12;
const COPY_EDIT: i32 = 13;
const RECORD: i32 = 14;
const OPTIONS: i32 = 15;
const BACKUP: i32 = 16;
const RESTORE: i32 = 17;
const STATUS: i32 = 18;
const TYPE_TEXT: i32 = 19;
const TYPE_IMAGES: i32 = 20;
const TYPE_FILES: i32 = 21;
const TYPE_RICH: i32 = 22;
const EXCLUDE: i32 = 23;
const APPLY: i32 = 24;
const SHORTCUT: i32 = 25;
const SHORTCUT_LABEL: i32 = 26;
const EXCLUDE_LABEL: i32 = 27;
const EDIT_INI: i32 = 28;
const CLEAR: i32 = 29;
const CAPTURE_SETTINGS: i32 = 30;

struct ReadJob {
    sequence: u32,
    generation: u64,
    foreground: isize,
    config: HistoryConfig,
}

struct Reader {
    pending: Arc<Mutex<Option<ReadJob>>>,
    wake: mpsc::SyncSender<()>,
    results: mpsc::Receiver<(u64, u32, Captured)>,
}

impl Reader {
    fn start(owner: HWND, notify: u32) -> Option<Self> {
        let pending = Arc::new(Mutex::new(None::<ReadJob>));
        let shared = Arc::clone(&pending);
        let (wake, work) = mpsc::sync_channel(1);
        let (send, results) = mpsc::sync_channel(4);
        let owner = win32::hwnd_to_isize(owner);
        thread::Builder::new().name("textify-clipboard".into()).spawn(move || {
            while work.recv().is_ok() {
                let job = shared.lock().unwrap().take();
                if let Some(job) = job {
                    if let Some(data) = clipboard::read(
                        job.sequence, win32::hwnd_from_isize(job.foreground), &job.config,
                    ) {
                        if send.try_send((job.generation, job.sequence, data)).is_ok() {
                            let _ = unsafe { PostMessageW(win32::hwnd_from_isize(owner), notify, WPARAM(0), LPARAM(0)) };
                        }
                    }
                }
            }
        }).ok()?;
        Some(Self { pending, wake, results })
    }
}

struct State {
    owner: HWND,
    hwnd: HWND,
    config: HistoryConfig,
    history: History,
    path: PathBuf,
    reader: Option<Reader>,
    listening: bool,
    ignored_sequence: Option<u32>,
    generation: u64,
    dirty: bool,
    storage_error: Option<String>,
    storage_blocked: bool,
    options: bool,
    rows: Vec<u64>,
    selected: Option<u64>,
    image: Option<Image>,
    image_changed: bool,
    drag: Option<(POINT, POINT)>,
    dragging: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}
static REGISTER: Once = Once::new();

fn with<R>(read: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(read))
}

pub(crate) fn handle_message(message: &MSG) -> bool {
    let Some((window, options)) = with(|state| (state.hwnd, state.options)) else { return false; };
    if win32::hwnd_is_null(window) || win32::get_root(message.hwnd) != window {
        return false;
    }
    unsafe {
        if message.message == WM_KEYDOWN {
            let key = message.wParam.0;
            let control_down = GetKeyState(i32::from(VK_CONTROL.0)) < 0;
            if key == usize::from(VK_ESCAPE.0) {
                let _ = ShowWindow(window, SW_HIDE);
                return true;
            }
            if !options && control_down && key == b'F' as usize {
                let _ = SetFocus(control(window, SEARCH));
                return true;
            }
            if message.hwnd == control(window, LIST)
                && (key == usize::from(VK_RETURN.0) || (control_down && key == b'C' as usize))
            {
                copy(window, false);
                return true;
            }
        }
        IsDialogMessageW(window, message).as_bool()
    }
}

pub(crate) fn start(owner: HWND, config: HistoryConfig, notification: u32) {
    let path = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir).join("TextifyRS").join("clipboard-history.tcb");
    let (history, storage_error) = match History::load(&path) {
        Ok(history) => (history, None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (History::default(), None),
        Err(error) => (History::default(), Some(format!("Ошибка чтения истории: {error}"))),
    };
    let storage_blocked = storage_error.is_some();
    STATE.with(|cell| cell.replace(Some(State {
        owner, hwnd: HWND::default(), config: config.clone(), history, path,
        reader: Reader::start(owner, notification), listening: false, ignored_sequence: None,
        generation: 0, dirty: false, storage_error, storage_blocked, options: false,
        rows: Vec::new(), selected: None,
        image: None, image_changed: false, drag: None, dragging: false,
    })));
    configure(config);
}

pub(crate) fn configure(config: HistoryConfig) {
    with(|state| {
        if state.config != config {
            invalidate_reads(state);
        }
        state.config = config;
        if state.config.enabled && !state.listening && state.reader.is_some() {
            state.listening = unsafe { AddClipboardFormatListener(state.owner).is_ok() };
        } else if !state.config.enabled && state.listening {
            let _ = unsafe { RemoveClipboardFormatListener(state.owner) };
            state.listening = false;
        }
        refresh_status(state);
    });
}

pub(crate) fn clipboard_updated() {
    let sequence = unsafe { GetClipboardSequenceNumber() };
    with(|state| {
        if !state.listening || state.ignored_sequence == Some(sequence) { return; }
        if let Some(reader) = &state.reader {
            *reader.pending.lock().unwrap() = Some(ReadJob {
                sequence, generation: state.generation, config: state.config.clone(),
                foreground: win32::hwnd_to_isize(unsafe { GetForegroundWindow() }),
            });
            let _ = reader.wake.try_send(());
        }
    });
}

pub(crate) fn clipboard_read() {
    with(|state| {
        let Some(reader) = &state.reader else { return; };
        let mut changed = false;
        for (generation, sequence, data) in reader.results.try_iter() {
            if state.listening && generation == state.generation && state.ignored_sequence != Some(sequence) {
                changed |= state.history.insert(data.source, data.time, data.payload);
            }
        }
        if changed { changed_history(state); }
    });
}

pub(crate) fn save_pending() {
    with(|state| {
        if !state.dirty || state.storage_blocked { return; }
        if let Err(error) = state.history.save(&state.path) {
            state.storage_error = Some(format!("Не удалось сохранить историю: {error}"));
        } else {
            state.dirty = false;
            state.storage_error = None;
        }
        refresh_status(state);
    });
}

pub(crate) fn shutdown() {
    save_pending();
    let state = STATE.with(|cell| cell.take());
    if let Some(state) = state {
        unsafe {
            if state.listening { let _ = RemoveClipboardFormatListener(state.owner); }
            if !win32::hwnd_is_null(state.hwnd) { let _ = DestroyWindow(state.hwnd); }
        }
    }
}

fn changed_history(state: &mut State) {
    state.dirty = true;
    crate::app::schedule_history_save(state.owner);
    if !win32::hwnd_is_null(state.hwnd) && !state.options {
        unsafe { refresh_list(state) };
    }
}

fn invalidate_reads(state: &mut State) {
    state.generation = state.generation.wrapping_add(1);
    if let Some(reader) = &state.reader {
        reader.pending.lock().unwrap().take();
    }
}

fn refresh_status(state: &State) {
    if win32::hwnd_is_null(state.hwnd) { return; }
    let label = if let Some(error) = &state.storage_error { error.as_str() }
        else if state.listening { "Запись истории включена" }
        else if state.config.enabled { "Не удалось подключиться к буферу обмена" }
        else { "Запись выключена. Нажмите «Включить запись», чтобы начать." };
    unsafe {
        set_text(state.hwnd, STATUS, label);
        set_text(state.hwnd, RECORD, if state.config.enabled { "Приостановить запись" } else { "Включить запись" });
    }
}

pub(crate) fn show(icon: HICON) {
    let Some(existing) = with(|state| state.hwnd) else { return; };
    unsafe {
        let window = if win32::hwnd_is_null(existing) {
            REGISTER.call_once(|| {
                let classes: [(PCWSTR, WNDPROC); 2] = [
                    (w!("TextifyRS_History"), Some(history_proc)),
                    (w!("TextifyRS_HistoryImage"), Some(image_proc)),
                ];
                for (name, proc) in classes {
                    RegisterClassW(&WNDCLASSW {
                        hInstance: win32::instance(), lpszClassName: name, lpfnWndProc: proc,
                        hbrBackground: GetSysColorBrush(COLOR_WINDOW), hIcon: icon,
                        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                        ..Default::default()
                    });
                }
            });
            let work = win32::work_area_near(win32::cursor_pos());
            let width = 1000.min(win32::rect_width(&work));
            let height = 620.min(win32::rect_height(&work));
            let Ok(window) = CreateWindowExW(
                WINDOW_EX_STYLE(0), w!("TextifyRS_History"), w!("История буфера обмена · Textify RS"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                work.left + (win32::rect_width(&work) - width) / 2,
                work.top + (win32::rect_height(&work) - height) / 2,
                width, height, None, None, win32::instance(), None,
            ) else { return; };
            window
        } else { existing };
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        } else {
            let _ = SetWindowPos(
                window, HWND_TOP, 0, 0, 0, 0,
                SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE,
            );
        }
        let _ = SetForegroundWindow(window);
        with(|state| {
            refresh_status(state);
            if !state.options {
                refresh_list(state);
                let _ = SetFocus(control(window, SEARCH));
            }
        });
    }
}

unsafe extern "system" fn history_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match message {
        WM_CREATE => {
            create_controls(hwnd);
            with(|state| {
                state.hwnd = hwnd;
                layout(state);
            });
        }
        WM_SIZE => { with(|state| if state.hwnd == hwnd { layout(state); }); }
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT { x: 800, y: 420 };
        }
        WM_COMMAND => {
            let id = (wp.0 & 0xffff) as i32;
            let event = ((wp.0 >> 16) & 0xffff) as u32;
            if id == SEARCH && event == EN_CHANGE {
                with(|state| refresh_list(state));
            } else if id == LIST && event == LBN_SELCHANGE {
                with(|state| select_current(state));
            } else if (id == LIST && event == LBN_DBLCLK) || (id != LIST && event == BN_CLICKED) {
                action(hwnd, if id == LIST { COPY } else { id });
            }
        }
        WM_CLOSE => { let _ = ShowWindow(hwnd, SW_HIDE); }
        WM_DESTROY => { with(|state| state.hwnd = HWND::default()); }
        _ => return DefWindowProcW(hwnd, message, wp, lp),
    }
    LRESULT(0)
}

unsafe fn create_controls(hwnd: HWND) {
    for (id, label) in [
        (FAVORITES, "Избранное"), (RECORD, "Включить запись"), (OPTIONS, "Параметры"),
        (COPY, "В буфер"), (PIN, "В избранное"), (REMOVE, "Удалить"),
        (ROTATE, "Повернуть"), (FLIP, "Отразить"), (CROP, "Обрезать"),
        (COPY_EDIT, "Сохранить правку"), (BACKUP, "Резервная копия…"),
        (RESTORE, "Восстановить…"), (CLEAR, "Очистить…"), (TYPE_TEXT, "Текст"),
        (TYPE_IMAGES, "Изображения"), (TYPE_FILES, "Файлы"), (TYPE_RICH, "HTML и RTF"),
        (APPLY, "Применить"), (EDIT_INI, "Открыть INI…"),
        (CAPTURE_SETTINGS, "Настройки захвата…"),
    ] {
        let style = if [FAVORITES, TYPE_TEXT, TYPE_IMAGES, TYPE_FILES, TYPE_RICH].contains(&id) {
            BS_AUTOCHECKBOX
        } else { BS_PUSHBUTTON };
        child(hwnd, id, w!("BUTTON"), label, WINDOW_STYLE(style as u32) | WS_TABSTOP);
    }
    child(hwnd, SEARCH, w!("EDIT"), "", WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32));
    let _ = SendMessageW(control(hwnd, SEARCH), EM_SETCUEBANNER, WPARAM(0), LPARAM(w!("Поиск по истории и источникам").0 as isize));
    child(hwnd, LIST, w!("LISTBOX"), "", WS_BORDER | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(LBS_NOTIFY as u32));
    child(hwnd, PREVIEW, w!("EDIT"), "", WS_BORDER | WS_VSCROLL | WS_TABSTOP
        | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_READONLY) as u32));
    child(hwnd, IMAGE, w!("TextifyRS_HistoryImage"), "", WS_BORDER);
    child(hwnd, DETAILS, w!("STATIC"), "", WINDOW_STYLE(0));
    child(hwnd, STATUS, w!("STATIC"), "", WINDOW_STYLE(0));
    child(hwnd, EXCLUDE_LABEL, w!("STATIC"), "Исключённые приложения, через запятую (например keepass.exe)", WINDOW_STYLE(0));
    child(hwnd, SHORTCUT_LABEL, w!("STATIC"), "Горячая клавиша истории", WINDOW_STYLE(0));
    child(hwnd, EXCLUDE, w!("EDIT"), "", WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32));
    let _ = SendMessageW(control(hwnd, EXCLUDE), EM_LIMITTEXT, WPARAM(2000), LPARAM(0));
    child(hwnd, SHORTCUT, w!("COMBOBOX"), "", WS_TABSTOP | WINDOW_STYLE(CBS_DROPDOWNLIST as u32));
}

unsafe fn child(hwnd: HWND, id: i32, class: PCWSTR, text: &str, style: WINDOW_STYLE) {
    let label = win32::wide(text);
    if let Ok(child) = CreateWindowExW(
        WINDOW_EX_STYLE(0), class, PCWSTR(label.as_ptr()), WS_CHILD | style,
        0, 0, 0, 0, hwnd, HMENU(id as isize as _), win32::instance(), None,
    ) {
        let font = GetStockObject(DEFAULT_GUI_FONT);
        let _ = SendMessageW(child, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
}

unsafe fn layout(state: &State) {
    let hwnd = state.hwnd;
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    let (width, height) = (rect.right, rect.bottom);
    let line = 27;
    let left = 12;
    let split = width * 42 / 100;
    let pane = width - split - 12;
    let footer = height - 69;
    let toolbar = height - 109;
    let image_tools = state.image.is_some() && !state.options;
    let position = |id, x, y, w: i32, h: i32, show| {
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | if show { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW };
        let _ = SetWindowPos(control(hwnd, id), None, x, y, w.max(1), h.max(1), flags);
    };
    position(SEARCH, left, 12, width - 242, line, !state.options);
    position(FAVORITES, width - 216, 12, 104, line, !state.options);
    position(OPTIONS, width - 108, 12, 94, line, true);
    position(LIST, left, 50, split - 24, toolbar - 54, !state.options);
    position(DETAILS, split, 52, pane, 24, !state.options);
    position(PREVIEW, split, 80, pane, toolbar - 84, !state.options && !image_tools);
    position(IMAGE, split, 80, pane, toolbar - 116, image_tools);
    for (i, id) in [ROTATE, FLIP, CROP, COPY_EDIT].into_iter().enumerate() {
        let cell = pane / 4;
        position(id, split + cell * i as i32, toolbar - 32, cell - 5, line, image_tools);
    }
    for (i, (id, width)) in [(COPY, 93), (PIN, 118), (REMOVE, 78)].into_iter().enumerate() {
        position(id, left + [0, 100, 225][i], toolbar, width, line, !state.options);
    }
    position(RECORD, left, footer, 171, line, true);
    position(BACKUP, 196, footer, 130, line, true);
    position(RESTORE, 334, footer, 127, line, true);
    position(CLEAR, 469, footer, 90, line, true);
    position(CAPTURE_SETTINGS, width - 190, footer, 178, line, true);
    position(STATUS, left, height - 29, width - 24, 22, true);
    for (i, id) in [TYPE_TEXT, TYPE_IMAGES, TYPE_FILES, TYPE_RICH].into_iter().enumerate() {
        position(id, left + i as i32 * 161, 62, 157, line, state.options);
    }
    position(EXCLUDE_LABEL, left, 112, width - 24, 24, state.options);
    position(EXCLUDE, left, 139, width - 24, line, state.options);
    position(SHORTCUT_LABEL, left, 188, 270, 24, state.options);
    position(SHORTCUT, left, 214, 285, 220, state.options);
    position(APPLY, left, 266, 127, line, state.options);
    position(EDIT_INI, left + 139, 266, 130, line, state.options);
}

unsafe fn control(hwnd: HWND, id: i32) -> HWND { GetDlgItem(hwnd, id).unwrap_or_default() }

unsafe fn set_text(hwnd: HWND, id: i32, text: &str) {
    let text = win32::wide(text);
    let _ = SetWindowTextW(control(hwnd, id), PCWSTR(text.as_ptr()));
}

unsafe fn get_text(hwnd: HWND, id: i32) -> String {
    let field = control(hwnd, id);
    let mut buf = vec![0; GetWindowTextLengthW(field).max(0) as usize + 1];
    let read = GetWindowTextW(field, &mut buf).max(0) as usize;
    String::from_utf16_lossy(&buf[..read])
}

unsafe fn checked(hwnd: HWND, id: i32) -> bool {
    SendMessageW(control(hwnd, id), BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == BST_CHECKED.0 as isize
}

unsafe fn check(hwnd: HWND, id: i32, enabled: bool) {
    let _ = SendMessageW(control(hwnd, id), BM_SETCHECK, WPARAM(usize::from(enabled)), LPARAM(0));
}

unsafe fn refresh_list(state: &mut State) {
    let hwnd = state.hwnd;
    let query = get_text(hwnd, SEARCH);
    let list = control(hwnd, LIST);
    let _ = SendMessageW(list, WM_SETREDRAW, WPARAM(0), LPARAM(0));
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    state.rows.clear();
    for entry in state.history.matching(&query, checked(hwnd, FAVORITES)) {
        let excerpt: String = entry.payload.search_text.split_whitespace().take(18)
            .collect::<Vec<_>>().join(" ").chars().take(110).collect();
        let star = if entry.favorite { "★ " } else { "" };
        let label = if excerpt.is_empty() { entry.payload.kind().label().into() } else { excerpt };
        let text = win32::wide(&format!("{star}{label}  ·  {}", entry.source));
        let result = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(text.as_ptr() as isize));
        if result.0 >= 0 { state.rows.push(entry.id); }
    }
    let row = state.selected.and_then(|id| state.rows.iter().position(|&row| row == id)).unwrap_or(0);
    let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(row), LPARAM(0));
    let _ = SendMessageW(list, WM_SETREDRAW, WPARAM(1), LPARAM(0));
    let _ = InvalidateRect(list, None, true);
    select_current(state);
}

unsafe fn select_current(state: &mut State) {
    let hwnd = state.hwnd;
    let row = SendMessageW(control(hwnd, LIST), LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
    let entry = state.rows.get(row as usize).and_then(|id| state.history.entries.iter().find(|entry| entry.id == *id));
    let selected = entry.map(|entry| entry.id);
    if selected != state.selected {
        state.image = entry.filter(|entry| entry.payload.kind() == Kind::Image).and_then(|entry| Image::decode(&entry.payload));
        state.image_changed = false;
        state.drag = None;
        state.selected = selected;
    }
    let info = entry.map(|entry| format!("{}  ·  {}", entry.payload.kind().label(), entry.source)).unwrap_or_default();
    set_text(hwnd, DETAILS, &info);
    let preview = entry.map(|entry| if entry.payload.search_text.is_empty() {
        entry.payload.kind().label()
    } else { &entry.payload.search_text }).unwrap_or("История пуста");
    set_text(hwnd, PREVIEW, preview);
    set_text(hwnd, PIN, if entry.is_some_and(|entry| entry.favorite) { "Убрать звезду" } else { "В избранное" });
    for id in [COPY, PIN, REMOVE] {
        let _ = EnableWindow(control(hwnd, id), entry.is_some());
    }
    layout(state);
    let _ = InvalidateRect(control(hwnd, IMAGE), None, true);
}

fn shortcuts(current: Option<KeyHotkey>) -> [Option<KeyHotkey>; 5] {
    [
        current,
        HistoryConfig::default().shortcut,
        Some(KeyHotkey { vk: b'V' as u32, ctrl: false, alt: true, shift: true, win: false }),
        Some(KeyHotkey { vk: 0x78, ctrl: true, alt: false, shift: true, win: false }),
        None,
    ]
}

unsafe fn show_options(state: &mut State) {
    let hwnd = state.hwnd;
    state.options = !state.options;
    set_text(hwnd, OPTIONS, if state.options { "К истории" } else { "Параметры" });
    if state.options {
        let cfg = &state.config;
        for (id, value) in [(TYPE_TEXT, cfg.text), (TYPE_IMAGES, cfg.images), (TYPE_FILES, cfg.files), (TYPE_RICH, cfg.rich)] {
            check(hwnd, id, value);
        }
        set_text(hwnd, EXCLUDE, &cfg.exclude.join(", "));
        let combo = control(hwnd, SHORTCUT);
        let _ = SendMessageW(combo, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
        for (i, option) in shortcuts(cfg.shortcut).into_iter().enumerate() {
            let mut label = option.map(|key| key.label()).unwrap_or_else(|| "Без горячей клавиши".into());
            if i == 0 { label.push_str(" (текущая)"); }
            let wide = win32::wide(&label);
            let _ = SendMessageW(combo, CB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        }
        let _ = SendMessageW(combo, CB_SETCURSEL, WPARAM(0), LPARAM(0));
        layout(state);
    } else {
        refresh_list(state);
    }
}

unsafe fn action(hwnd: HWND, id: i32) {
    match id {
        RECORD | APPLY => {
            let Some(options) = with(|state| {
                let mut config = state.config.clone();
                if id == RECORD { config.enabled = !config.enabled; }
                else {
                    config.text = checked(hwnd, TYPE_TEXT);
                    config.images = checked(hwnd, TYPE_IMAGES);
                    config.files = checked(hwnd, TYPE_FILES);
                    config.rich = checked(hwnd, TYPE_RICH);
                    config.exclude = parse_history_exclusions(&get_text(hwnd, EXCLUDE));
                    let index = SendMessageW(control(hwnd, SHORTCUT), CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                    if let Some(shortcut) = shortcuts(config.shortcut).get(index as usize) { config.shortcut = *shortcut; }
                }
                config
            }) else { return; };
            if let Err(error) = crate::app::apply_history_config(options) {
                win32::show_error(hwnd, &error, "История буфера обмена");
            }
        }
        EDIT_INI => crate::app::open_ini(),
        CAPTURE_SETTINGS => crate::app::show_settings(),
        FAVORITES => { with(|state| refresh_list(state)); }
        OPTIONS => { with(|state| show_options(state)); }
        BACKUP | RESTORE => backup(hwnd, id == BACKUP),
        CLEAR => {
            if confirm(hwnd, "Удалить все записи истории, включая избранные?") {
                with(|state| {
                    invalidate_reads(state);
                    state.storage_blocked = false;
                    state.history.entries.clear();
                    changed_history(state);
                });
            }
        }
        COPY | COPY_EDIT => copy(hwnd, id == COPY_EDIT),
        PIN | REMOVE => {
            with(|state| {
                let Some(index) = state.history.entries.iter().position(|entry| Some(entry.id) == state.selected) else { return; };
                if id == REMOVE { state.history.entries.remove(index); }
                else { state.history.entries[index].favorite = !state.history.entries[index].favorite; }
                changed_history(state);
            });
        }
        ROTATE | FLIP | CROP => {
            with(|state| {
                let canvas = control(hwnd, IMAGE);
                let Some(image) = &mut state.image else { return; };
                match id {
                    ROTATE => image.rotate(),
                    FLIP => image.flip(),
                    _ => {
                        let Some((start, end)) = state.drag else {
                            set_text(hwnd, STATUS, "Выделите область мышью, затем нажмите «Обрезать».");
                            return;
                        };
                        let (width, height) = (image.width, image.height);
                        let bounds = image_bounds(canvas, width, height);
                        let x = |v: i32| ((v.clamp(bounds.left, bounds.right) - bounds.left) as i64 * i64::from(width) / i64::from(win32::rect_width(&bounds))) as u32;
                        let y = |v: i32| ((v.clamp(bounds.top, bounds.bottom) - bounds.top) as i64 * i64::from(height) / i64::from(win32::rect_height(&bounds))) as u32;
                        if !image.crop(x(start.x.min(end.x)), y(start.y.min(end.y)), x(start.x.max(end.x)), y(start.y.max(end.y))) { return; }
                    }
                }
                state.drag = None;
                state.image_changed = true;
                let _ = InvalidateRect(canvas, None, true);
            });
        }
        _ => {}
    }
}

unsafe fn copy(hwnd: HWND, edited: bool) {
    let Some(Some((owner, payload))) = with(|state| {
        let payload = if edited {
            if !state.image_changed { return None; }
            Arc::new(state.image.as_ref()?.payload())
        } else {
            Arc::clone(&state.history.entries.iter().find(|entry| Some(entry.id) == state.selected)?.payload)
        };
        Some((state.owner, payload))
    }) else { return; };
    if !clipboard::write(owner, &payload) {
        win32::show_error(hwnd, "Не удалось записать элемент в буфер обмена.", "История буфера обмена");
        return;
    }
    with(|state| {
        state.ignored_sequence = Some(GetClipboardSequenceNumber());
        if edited {
            let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            if state.history.insert("Textify RS".into(), time, (*payload).clone()) {
                state.selected = state.history.entries.first().map(|entry| entry.id);
                state.image_changed = false;
                changed_history(state);
            }
        }
        set_text(hwnd, STATUS, "Скопировано в буфер обмена");
    });
}

unsafe fn confirm(hwnd: HWND, text: &str) -> bool {
    let text = win32::wide(text);
    MessageBoxW(hwnd, PCWSTR(text.as_ptr()), w!("История буфера обмена"), MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION) == IDYES
}

unsafe fn backup(hwnd: HWND, save: bool) {
    let mut path = vec![0u16; 32768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: w!("История Textify RS (*.tcb)\0*.tcb\0"),
        lpstrFile: PWSTR(path.as_mut_ptr()),
        nMaxFile: path.len() as u32,
        lpstrDefExt: w!("tcb"),
        Flags: OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | if save { OFN_OVERWRITEPROMPT } else { OFN_FILEMUSTEXIST },
        ..Default::default()
    };
    let selected = if save { GetSaveFileNameW(&mut dialog) } else { GetOpenFileNameW(&mut dialog) };
    if !selected.as_bool() { return; }
    let path = PathBuf::from(OsString::from_wide(&path[..path.iter().position(|&unit| unit == 0).unwrap_or(path.len())]));
    let result = if save {
        let Some(history) = with(|state| state.history.clone()) else { return; };
        history.save(&path)
    } else {
        History::load(&path).map(|history| {
            if confirm(hwnd, "Заменить текущую историю содержимым резервной копии?") {
                with(|state| {
                    invalidate_reads(state);
                    state.storage_blocked = false;
                    state.history = history;
                    state.selected = None;
                    state.image = None;
                    changed_history(state);
                });
            }
        })
    };
    if let Err(error) = result { win32::show_error(hwnd, &error.to_string(), "Резервная копия истории"); }
}

unsafe fn image_bounds(hwnd: HWND, width: u32, height: u32) -> RECT {
    let mut bounds = RECT::default();
    let _ = GetClientRect(hwnd, &mut bounds);
    let scale = (bounds.right as f64 / f64::from(width)).min(bounds.bottom as f64 / f64::from(height));
    let (w, h) = ((f64::from(width) * scale) as i32, (f64::from(height) * scale) as i32);
    let (w, h) = (w.max(1), h.max(1));
    let (left, top) = ((bounds.right - w) / 2, (bounds.bottom - h) / 2);
    RECT { left, top, right: left + w, bottom: top + h }
}

unsafe extern "system" fn image_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match message {
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            FillRect(dc, &paint.rcPaint, GetSysColorBrush(COLOR_WINDOW));
            with(|state| {
                if let Some(image) = &state.image {
                    let bounds = image_bounds(hwnd, image.width, image.height);
                    let info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: image.width as i32,
                        biHeight: -(image.height as i32), biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0,
                        ..Default::default()
                    }, ..Default::default() };
                    let _ = StretchDIBits(dc, bounds.left, bounds.top, win32::rect_width(&bounds), win32::rect_height(&bounds),
                        0, 0, image.width as i32, image.height as i32, Some(image.pixels.as_ptr().cast()), &info, DIB_RGB_COLORS, SRCCOPY);
                }
                if let Some((a, b)) = state.drag {
                    let selection = RECT { left: a.x.min(b.x), right: a.x.max(b.x), top: a.y.min(b.y), bottom: a.y.max(b.y) };
                    let _ = windows::Win32::Graphics::Gdi::DrawFocusRect(dc, &selection);
                }
            });
            let _ = EndPaint(hwnd, &paint);
        }
        WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP => {
            let point = crate::hook::unpack_point(lp.0);
            with(|state| {
                if message == WM_LBUTTONDOWN {
                    state.drag = Some((point, point));
                    state.dragging = true;
                    let _ = SetCapture(hwnd);
                } else if state.dragging {
                    if let Some((_, end)) = state.drag.as_mut() { *end = point; }
                    if message == WM_LBUTTONUP {
                        state.dragging = false;
                        let _ = ReleaseCapture();
                    }
                } else { return; }
                let _ = InvalidateRect(hwnd, None, true);
            });
        }
        WM_CAPTURECHANGED => { with(|state| state.dragging = false); }
        _ => return DefWindowProcW(hwnd, message, wp, lp),
    }
    LRESULT(0)
}
