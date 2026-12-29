//! The way back to HyperTask while it records with no window (48). The shell and its popup menu have
//! their own message loop, asleep in GetMessage until a click, a taskbar restart or a request to stop.

use std::cell::OnceCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};

use futures::channel::mpsc;
use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
    NINF_KEY, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    EndMenu, GetCursorPos, GetMessageW, HMENU, LoadIconW, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP,
    WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_ENDSESSION, WM_NULL, WM_QUIT, WNDCLASSW, WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::text;

const CALLBACK: u32 = WM_APP + 48;
const STOP: u32 = WM_APP + 49;
const KEY_SELECT: u32 = NIN_SELECT | NINF_KEY;
const OPEN: usize = 1;
const QUIT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Ready,
    Open,
    Quit,
}

pub struct Tray(Arc<AtomicIsize>);

impl Drop for Tray {
    fn drop(&mut self) {
        // A second launch can reopen the window before the tray thread has even started.
        let hwnd = self.0.swap(-1, Ordering::Relaxed);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as _)), STOP, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Wait for Ready before starting the recorder. An unavailable shell ends the stream instead.
pub fn start() -> std::io::Result<(Tray, mpsc::UnboundedReceiver<Action>)> {
    let (tx, rx) = mpsc::unbounded();
    let window = Arc::new(AtomicIsize::new(0));
    let tray = Tray(window.clone());
    std::thread::Builder::new().name("hypertask-tray".into()).spawn(move || run(&window, tx))?;
    Ok((tray, rx))
}

struct Shell {
    icon: NOTIFYICONDATAW,
    menu: HMENU,
    restarted: u32,
    tx: mpsc::UnboundedSender<Action>,
}

// One window per worker. Its callbacks, including the menu's nested message loop, all run here.
thread_local! {
    static SHELL: OnceCell<Shell> = const { OnceCell::new() };
}

impl Shell {
    fn listen(&self, window: &AtomicIsize) {
        if window.compare_exchange(0, self.icon.hWnd.0 as isize, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        // The sender lives on this thread. End the stream on any failure, and remove the icon before
        // asking the app to quit so the shell is never left with a dead icon.
        let mut msg = MSG::default();
        unsafe {
            if self.install() && self.tx.unbounded_send(Action::Ready).is_ok() {
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            }
            window.store(0, Ordering::Relaxed);
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.icon);
        }
        if msg.message == WM_QUIT && msg.wParam.0 == QUIT {
            let _ = self.tx.unbounded_send(Action::Quit);
        }
    }

    fn install(&self) -> bool {
        // TaskbarCreated also arrives on a DPI change, when the icon can still exist.
        unsafe {
            let present = Shell_NotifyIconW(NIM_ADD, &self.icon).as_bool() || Shell_NotifyIconW(NIM_MODIFY, &self.icon).as_bool();
            present && Shell_NotifyIconW(NIM_SETVERSION, &self.icon).as_bool()
        }
    }

    fn popup(&self) {
        let hwnd = self.icon.hWnd;
        let mut pos = POINT::default();
        unsafe {
            if GetCursorPos(&mut pos).is_err() {
                return;
            }
            // A notification menu needs a foreground owner and a posted message to dismiss on an outside click.
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(self.menu, TPM_RIGHTBUTTON, pos.x, pos.y, None, hwnd, None);
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = Shell_NotifyIconW(NIM_SETFOCUS, &self.icon);
        }
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SHELL.with(|slot| unsafe {
        let Some(shell) = slot.get() else { return DefWindowProcW(hwnd, msg, w, l) };
        match msg {
            CALLBACK => match l.0 as u32 & 0xffff {
                NIN_SELECT | KEY_SELECT => { let _ = shell.tx.unbounded_send(Action::Open); }
                WM_CONTEXTMENU => shell.popup(),
                _ => {}
            },
            WM_COMMAND if w.0 == OPEN => { let _ = shell.tx.unbounded_send(Action::Open); }
            WM_COMMAND if w.0 == QUIT => PostQuitMessage(QUIT as i32),
            WM_ENDSESSION if w.0 != 0 => PostQuitMessage(QUIT as i32),
            STOP | WM_CLOSE => {
                let _ = EndMenu();
                PostQuitMessage(0);
            }
            id if id == shell.restarted => {
                if !shell.install() {
                    PostQuitMessage(0);
                }
            }
            _ => return DefWindowProcW(hwnd, msg, w, l),
        }
        LRESULT(0)
    })
}

fn run(window: &AtomicIsize, tx: mpsc::UnboundedSender<Action>) {
    // SAFETY: the worker owns its window and menu until the loop ends. The executable icon is a shared
    // resource (id 1 in hypertask.rc). A hidden top-level window receives TaskbarCreated broadcasts.
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        let instance = module.into();
        let class = w!("HyperTask.RecordingTray");
        let wc = WNDCLASSW { hInstance: instance, lpszClassName: class, lpfnWndProc: Some(procedure), ..Default::default() };
        if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return;
        }
        let restarted = RegisterWindowMessageW(w!("TaskbarCreated"));
        if restarted == 0 {
            return;
        }
        let Ok(icon) = LoadIconW(Some(instance), PCWSTR(std::ptr::without_provenance(1))) else { return };
        let Ok(hwnd) = CreateWindowExW(Default::default(), class, w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance), None) else {
            return;
        };
        if let Ok(menu) = CreatePopupMenu() {
            if AppendMenuW(menu, MF_STRING, OPEN, &HSTRING::from(text::open_hypertask())).is_ok()
                && AppendMenuW(menu, MF_STRING, QUIT, &HSTRING::from(text::quit())).is_ok()
            {
                let mut data = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
                    uCallbackMessage: CALLBACK,
                    hIcon: icon,
                    Anonymous: NOTIFYICONDATAW_0 { uVersion: NOTIFYICON_VERSION_4 },
                    ..Default::default()
                };
                for (to, ch) in data.szTip[..127].iter_mut().zip(text::recording_tooltip().encode_utf16()) {
                    *to = ch;
                }
                SHELL.with(|slot| slot.get_or_init(|| Shell { icon: data, menu, restarted, tx }).listen(window));
            }
            let _ = DestroyMenu(menu);
        }
        let _ = DestroyWindow(hwnd);
    }
}
