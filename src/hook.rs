//! Global mouse shortcuts, with Raw Input as a fallback when the hooks miss a
//! physical press. Both input sources run on a dedicated message thread.

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RAWKEYBOARD, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT,
    RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, MAPVK_VSC_TO_VK_EX, VK_CONTROL, VK_LCONTROL, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, PeekMessageW, PostMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, MSG,
    HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, MSLLHOOKSTRUCT, PM_NOREMOVE,
    RI_KEY_BREAK, RI_KEY_E0, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_DOWN, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_INPUT, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_QUIT,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_USER,
};

use crate::config::{MouseButton, MouseHotkey};
use crate::win32;

/// `WM_APP_CAPTURE` payload flag: the capture is the whole-menu special mode.
pub const CAPTURE_MENU: usize = 1;

struct HookState {
    main: HWND,
    notify: u32,
    hotkey: MouseHotkey,
    exclude: Vec<String>,
    modifiers: Cell<Modifiers>,
    swallowed_buttons: Cell<u32>,
    recent_presses: [Cell<Option<(InputSource, u32)>>; 3],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputSource {
    Hook,
    Raw,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

const MODIFIER_KEYS: [u16; 8] = [
    VK_LSHIFT.0, VK_RSHIFT.0, VK_LCONTROL.0, VK_RCONTROL.0,
    VK_LMENU.0, VK_RMENU.0, VK_LWIN.0, VK_RWIN.0,
];
const SHIFT: u8 = 0b0000_0011;
const CTRL: u8 = 0b0000_1100;
const ALT: u8 = 0b0011_0000;
const WIN: u8 = 0b1100_0000;

#[derive(Clone, Copy, Default)]
struct Modifiers {
    bits: u8,
    last_event: [Option<u32>; 8],
}

impl Modifiers {
    fn set(&mut self, vk: u16, down: bool, time: Option<u32>) {
        if let Some(index) = MODIFIER_KEYS.iter().position(|&key| key == vk) {
            let bit = 1 << index;
            if (self.bits & bit != 0) == down {
                return;
            }
            // The older copy of a keyboard event can still be queued in
            // either input stream when the other has seen the key released.
            if let (Some(time), Some(previous)) = (time, self.last_event[index]) {
                if event_precedes(time, previous) {
                    return;
                }
            }
            self.last_event[index] = time;
            self.bits = if down { self.bits | bit } else { self.bits & !bit };
        }
    }

    fn gesture(self, button: MouseButton, time: u32) -> MouseHotkey {
        let mut bits = self.bits;
        for (index, previous) in self.last_event.into_iter().enumerate() {
            if previous.is_some_and(|previous| event_precedes(time, previous)) {
                bits ^= 1 << index;
            }
        }
        MouseHotkey {
            button,
            ctrl: bits & CTRL != 0,
            alt: bits & ALT != 0,
            shift: bits & SHIFT != 0,
            win: bits & WIN != 0,
        }
    }
}

fn event_precedes(time: u32, other: u32) -> bool {
    (1..1000).contains(&other.wrapping_sub(time))
}

const MENU_HOTKEY: MouseHotkey = MouseHotkey {
    button: MouseButton::Middle,
    ctrl: true,
    alt: false,
    shift: true,
    win: false,
};

/// Owns the hook thread. Dropping the value uninstalls the hook.
pub struct MouseHook {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl MouseHook {
    pub fn install(
        main: HWND,
        notify: u32,
        hotkey: MouseHotkey,
        exclude: Vec<String>,
    ) -> Option<Self> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let main_bits = main.0 as usize;
        let thread = thread::Builder::new()
            .name("textify-rs-mouse-hook".to_string())
            .spawn(move || {
                hook_thread(HWND(main_bits as _), notify, hotkey, exclude, ready_tx)
            })
            .ok()?;

        let thread_id = match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Some(thread_id)) => thread_id,
            _ => {
                drop(ready_rx);
                let _ = thread.join();
                return None;
            }
        };

        Some(Self {
            thread_id,
            thread: Some(thread),
        })
    }
}

impl Drop for MouseHook {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hook_thread(
    main: HWND,
    notify: u32,
    hotkey: MouseHotkey,
    exclude: Vec<String>,
    ready: mpsc::Sender<Option<u32>>,
) {
    unsafe {
        // Make sure the thread has a message queue before anyone posts to it.
        let mut message = MSG::default();
        let _ = PeekMessageW(&mut message, None, WM_USER, WM_USER, PM_NOREMOVE);

        let thread_id = GetCurrentThreadId();

        let mut modifiers = Modifiers::default();
        for key in MODIFIER_KEYS {
            modifiers.set(key, GetAsyncKeyState(i32::from(key)) < 0, None);
        }
        STATE.with(|state| state.replace(Some(HookState {
            main,
            notify,
            hotkey,
            exclude,
            modifiers: Cell::new(modifiers),
            swallowed_buttons: Cell::new(0),
            recent_presses: Default::default(),
        })));

        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), win32::instance(), 0);
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), win32::instance(), 0);
        let input_window = CreateWindowExW(
            WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WINDOW_STYLE(0), 0, 0, 0, 0,
            HWND_MESSAGE, None, win32::instance(), None,
        ).ok();
        let raw_registered = input_window.is_some_and(|window| register_raw(window, RIDEV_INPUTSINK));
        if raw_registered || (keyboard.is_ok() && mouse.is_ok()) {
            if ready.send(Some(thread_id)).is_ok() {
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    if message.message == WM_INPUT && Some(message.hwnd) == input_window {
                        read_raw_input(message.lParam, message.time, message.pt);
                    }
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        } else {
            let _ = ready.send(None);
        }
        for hook in [keyboard, mouse].into_iter().flatten() {
            let _ = UnhookWindowsHookEx(hook);
        }
        if raw_registered {
            register_raw(HWND::default(), RIDEV_REMOVE);
        }
        if let Some(window) = input_window {
            let _ = DestroyWindow(window);
        }
    }
}

unsafe fn register_raw(window: HWND, flags: RAWINPUTDEVICE_FLAGS) -> bool {
    let devices = [2, 6].map(|usage| RAWINPUTDEVICE {
        usUsagePage: 1, // Generic desktop controls
        usUsage: usage, // Mouse or keyboard
        dwFlags: flags,
        hwndTarget: window,
    });
    RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32).is_ok()
}

unsafe fn read_raw_input(lparam: LPARAM, time: u32, point: POINT) {
    let mut input = RAWINPUT::default();
    let mut length = size_of::<RAWINPUT>() as u32;
    let read = GetRawInputData(
        HRAWINPUT(lparam.0 as _),
        RID_INPUT,
        Some((&mut input as *mut RAWINPUT).cast()),
        &mut length,
        size_of::<RAWINPUTHEADER>() as u32,
    );
    if read == u32::MAX {
        return;
    }
    STATE.with(|slot| {
        let state = slot.borrow();
        let Some(state) = state.as_ref() else {
            return;
        };
        match input.header.dwType {
            kind if kind == RIM_TYPEKEYBOARD.0 => update_raw_modifiers(&state.modifiers, input.data.keyboard, time),
            kind if kind == RIM_TYPEMOUSE.0 => {
                let flags = u32::from(input.data.mouse.Anonymous.Anonymous.usButtonFlags);
                for (flag, button) in [
                    (RI_MOUSE_LEFT_BUTTON_DOWN, MouseButton::Left),
                    (RI_MOUSE_RIGHT_BUTTON_DOWN, MouseButton::Right),
                    (RI_MOUSE_MIDDLE_BUTTON_DOWN, MouseButton::Middle),
                ] {
                    if flags & flag != 0 {
                        let gesture = state.modifiers.get().gesture(button, time);
                        state.trigger(gesture, point, time, InputSource::Raw);
                    }
                }
            }
            _ => {}
        }
    });
}

fn update_raw_modifiers(state: &Cell<Modifiers>, key: RAWKEYBOARD, time: u32) {
    let extended = u32::from(key.Flags) & RI_KEY_E0 != 0;
    let vk = modifier_key(key.VKey, u32::from(key.MakeCode), extended);
    let mut modifiers = state.get();
    modifiers.set(vk, u32::from(key.Flags) & RI_KEY_BREAK == 0, Some(time));
    state.set(modifiers);
}

fn modifier_key(vk: u16, scan: u32, extended: bool) -> u16 {
    match vk {
        vk if vk == VK_SHIFT.0 => match unsafe { MapVirtualKeyW(scan, MAPVK_VSC_TO_VK_EX) } as u16 {
            vk if vk == VK_RSHIFT.0 => VK_RSHIFT.0,
            _ => VK_LSHIFT.0,
        },
        vk if vk == VK_CONTROL.0 => if extended { VK_RCONTROL.0 } else { VK_LCONTROL.0 },
        vk if vk == VK_MENU.0 => if extended { VK_RMENU.0 } else { VK_LMENU.0 },
        vk => vk,
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == 0 {
        let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        STATE.with(|slot| {
            if let Some(state) = slot.borrow().as_ref() {
                let mut modifiers = state.modifiers.get();
                let vk = modifier_key(
                    key.vkCode as u16,
                    key.scanCode,
                    key.flags.contains(LLKHF_EXTENDED),
                );
                modifiers.set(vk, !key.flags.contains(LLKHF_UP), Some(key.time));
                state.modifiers.set(modifiers);
            }
        });
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == 0 {
        if let Some((button, down)) = mouse_button(wparam.0 as u32) {
            let data = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let swallow = STATE.with(|slot| {
                slot.borrow().as_ref().is_some_and(|state| {
                    state.button_event(button, down, data.pt, data.time)
                })
            });
            if swallow {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

impl HookState {
    unsafe fn button_event(
        &self,
        button: MouseButton,
        down: bool,
        point: POINT,
        time: u32,
    ) -> bool {
        let bit = 1 << button.vk();
        let swallowed = self.swallowed_buttons.get();
        if !down {
            self.swallowed_buttons.set(swallowed & !bit);
            return swallowed & bit != 0;
        }
        // A missed button-up must not leave the next press swallowed forever.
        self.swallowed_buttons.set(swallowed & !bit);
        let gesture = self.modifiers.get().gesture(button, time);
        if !self.trigger(gesture, point, time, InputSource::Hook) {
            return false;
        }
        self.swallowed_buttons.set(swallowed | bit);
        true
    }

    unsafe fn trigger(&self, gesture: MouseHotkey, point: POINT, time: u32, source: InputSource) -> bool {
        let mode = match gesture {
            gesture if gesture == MENU_HOTKEY => CAPTURE_MENU,
            gesture if gesture == self.hotkey => 0,
            _ => return false,
        };
        if win32::is_excluded(point, &self.exclude) {
            return false;
        }
        let index = gesture.button.vk().trailing_zeros() as usize;
        let recent = &self.recent_presses[index];
        if recent.get().is_some_and(|(other, last)| {
            source != other
                && (time.wrapping_sub(last) <= 60 || last.wrapping_sub(time) <= 60)
        }) {
            recent.set(None);
            return true;
        }
        // Enqueue at press time, while the cursor is still on the element and
        // before another hook or a device driver can consume the release.
        if PostMessageW(
            self.main,
            self.notify,
            WPARAM(mode),
            LPARAM(pack_point(point.x, point.y)),
        ).is_err() {
            return false;
        }
        recent.set(Some((source, time)));
        true
    }
}

fn mouse_button(message: u32) -> Option<(MouseButton, bool)> {
    match message {
        WM_LBUTTONDOWN => Some((MouseButton::Left, true)),
        WM_LBUTTONUP => Some((MouseButton::Left, false)),
        WM_RBUTTONDOWN => Some((MouseButton::Right, true)),
        WM_RBUTTONUP => Some((MouseButton::Right, false)),
        WM_MBUTTONDOWN => Some((MouseButton::Middle, true)),
        WM_MBUTTONUP => Some((MouseButton::Middle, false)),
        _ => None,
    }
}

fn pack_point(x: i32, y: i32) -> isize {
    let packed = ((x as u32 & 0xFFFF) | ((y as u32 & 0xFFFF) << 16)) as usize;
    packed as isize
}

pub fn unpack_point(lparam: isize) -> windows::Win32::Foundation::POINT {
    let packed = lparam as u32;
    let x = (packed & 0xFFFF) as u16 as i16 as i32;
    let y = ((packed >> 16) & 0xFFFF) as u16 as i16 as i32;
    windows::Win32::Foundation::POINT { x, y }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, WM_APP};

    #[test]
    fn shift_middle_posts_on_press_and_preserves_each_modifier_side() {
        unsafe {
            let main = CreateWindowExW(
                WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WINDOW_STYLE(0),
                0, 0, 0, 0, HWND_MESSAGE, None, win32::instance(), None,
            ).unwrap();
            let mut modifiers = Modifiers::default();
            modifiers.set(VK_LSHIFT.0, true, Some(10));
            modifiers.set(VK_RSHIFT.0, true, Some(20));
            modifiers.set(VK_LSHIFT.0, false, Some(30));
            let state = HookState {
                main,
                notify: WM_APP,
                hotkey: MouseHotkey::default(),
                exclude: Vec::new(),
                modifiers: Cell::new(modifiers),
                swallowed_buttons: Cell::new(0),
                recent_presses: Default::default(),
            };
            let point = POINT { x: -180, y: 220 };
            let mut message = MSG::default();
            let pressed = state.button_event(MouseButton::Middle, true, point, 100);
            let posted = PeekMessageW(&mut message, main, WM_APP, WM_APP, PM_REMOVE).as_bool();
            let captured_point = unpack_point(message.lParam.0);
            let raw_gesture = state.modifiers.get().gesture(MouseButton::Middle, 105);
            assert_eq!(raw_gesture, MouseHotkey::default());
            assert!(state.trigger(raw_gesture, point, 105, InputSource::Raw));
            update_raw_modifiers(&state.modifiers, RAWKEYBOARD {
                VKey: VK_SHIFT.0,
                MakeCode: 0x36, // right Shift
                Flags: RI_KEY_BREAK as u16,
                ..Default::default()
            }, 108);
            // A delayed copy of the press on the hook side cannot undo release.
            let mut modifiers = state.modifiers.get();
            modifiers.set(VK_RSHIFT.0, true, Some(98));
            assert!(!modifiers.gesture(MouseButton::Middle, 110).shift);
            assert!(modifiers.gesture(MouseButton::Middle, 105).shift);
            let unrelated = state.button_event(MouseButton::Left, true, point, 110);
            let released = state.button_event(MouseButton::Middle, false, point, 120);
            let posted_again = PeekMessageW(&mut message, main, WM_APP, WM_APP, PM_REMOVE).as_bool();
            assert!(state.trigger(raw_gesture, point, 300, InputSource::Raw));
            let raw_only = PeekMessageW(&mut message, main, WM_APP, WM_APP, PM_REMOVE).as_bool();
            let _ = DestroyWindow(main);
            assert!(pressed && posted && released);
            assert!(!unrelated && !posted_again && raw_only);
            assert_eq!(captured_point, point);
        }
    }
}
