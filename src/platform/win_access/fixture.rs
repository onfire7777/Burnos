//! Opt-in, cross-process Windows test. The normal suite never opens a window.
//! Use a disposable, unlocked Windows session. Only the child fixture's PID is
//! eligible for dispatch. No hooks, sleeps to sequence input, or system keys.
use super::Native;
use crate::desktop::{Command, Desktop, Proposal};
use std::{
    process::{Child, Command as Process},
    ptr::{null, null_mut},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::EM_SETSEL, Input::KeyboardAndMouse::SetFocus, WindowsAndMessaging::*},
    },
    core::w,
};

const CHILD: &str = "BURNOS_TEST_UIA_CHILD";
const CONTROL: u32 = WM_APP + 37;
static LAST_BUTTON: AtomicUsize = AtomicUsize::new(0);
static PRESSES: AtomicUsize = AtomicUsize::new(0);

mod agent;

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: only this test process's own window and its child controls.
    unsafe {
        match message {
            WM_DESTROY => PostQuitMessage(0),
            WM_COMMAND if matches!(w, 4 | 5) => {
                LAST_BUTTON.store(w, Ordering::Relaxed);
                PRESSES.fetch_add(1, Ordering::Relaxed);
            }
            CONTROL => match w {
                1..=3 => {
                    SetFocus(GetDlgItem(hwnd, w as i32));
                }
                4 => {
                    ShowWindow(GetDlgItem(hwnd, 5), SW_SHOW);
                }
                5 => {
                    ShowWindow(GetDlgItem(hwnd, 4), SW_HIDE);
                }
                6 => return PRESSES.load(Ordering::Relaxed) as isize,
                7 => {
                    let mut buffer = [0u16; 64];
                    let n = GetDlgItemTextW(hwnd, 1, buffer.as_mut_ptr(), buffer.len() as i32);
                    return isize::from(String::from_utf16_lossy(&buffer[..n as usize]) == "a🎙éz");
                }
                8 => {
                    SendMessageW(GetDlgItem(hwnd, 1), EM_SETSEL, 1, 3);
                }
                9 => {
                    ShowWindow(GetDlgItem(hwnd, 4), SW_SHOW);
                }
                10 => return LAST_BUTTON.load(Ordering::Relaxed) as isize,
                _ => return 0,
            },
            _ => return DefWindowProcW(hwnd, message, w, l),
        }
        0
    }
}

fn show_fixture() {
    // SAFETY: static strings live through each Win32 call. The custom class,
    // its windows and its message pump all live on this child thread.
    unsafe {
        let module = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            lpszClassName: w!("BurnOS.Automation.Fixture"),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0);
        let frame = CreateWindowExW(
            0,
            class.lpszClassName,
            w!("BurnOS UIA verification"),
            WS_OVERLAPPEDWINDOW,
            50,
            50,
            480,
            360,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        assert!(!frame.is_null());
        for id in 1..=5 {
            let (kind, title, style) = match id {
                1 | 2 => (w!("EDIT"), w!("abcz"), WS_VISIBLE),
                3 => (w!("EDIT"), w!(""), WS_VISIBLE | ES_PASSWORD as u32),
                4 => (w!("BUTTON"), w!("Apply"), WS_VISIBLE),
                _ => (w!("BUTTON"), w!("Apply"), 0),
            };
            let child = CreateWindowExW(
                0,
                kind,
                title,
                WS_CHILD | WS_TABSTOP | style,
                20,
                id * 42,
                240,
                32,
                frame,
                id as usize as HMENU,
                module,
                null(),
            );
            assert!(!child.is_null());
        }
        ShowWindow(frame, SW_SHOWNORMAL);
        SetForegroundWindow(frame);
        SetFocus(GetDlgItem(frame, 1));
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

struct Fixture(Child);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fixture {
    fn frame(&self) -> Option<HWND> {
        let mut pid = 0;
        // SAFETY: only observe the foreground owner until the fixture is ready.
        unsafe {
            let frame = GetForegroundWindow();
            GetWindowThreadProcessId(frame, &mut pid);
            (pid == self.0.id()).then_some(frame)
        }
    }

    fn message(&self, command: usize) -> usize {
        let frame = self.frame().expect("fixture lost the foreground");
        let mut answer = 0;
        // SAFETY: only an integer test command to the verified child process.
        let ok = unsafe {
            SendMessageTimeoutW(
                frame,
                CONTROL,
                command,
                0,
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                1000,
                &mut answer,
            )
        };
        assert_ne!(ok, 0);
        answer
    }

    fn proposal(&self, desktop: &mut Desktop, command: Command) -> Proposal {
        assert!(self.frame().is_some());
        let p = desktop.propose(command).unwrap();
        assert_eq!(p.target.pid as u32, self.0.id());
        p
    }
}

fn eventually(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "fixture did not reach the expected state"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "requires a disposable interactive Windows desktop"]
fn target_binding() {
    if std::env::var_os(CHILD).is_some() {
        show_fixture();
        return;
    }
    let child = Process::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "platform::win_access::fixture::target_binding",
        ])
        .env(CHILD, "1")
        .spawn()
        .unwrap();
    let fixture = Fixture(child);
    eventually(|| fixture.frame().is_some());
    let mut desktop = Desktop::new(Native::default(), false);
    let click = || Command::Click("apply".into());
    fixture.message(1);
    let stale = fixture.proposal(&mut desktop, Command::Type("wrong".into()));
    fixture.message(2);
    assert!(
        desktop.perform(&stale).is_err(),
        "same role, different edit"
    );
    fixture.message(3);
    assert!(desktop.describe().is_err());
    assert!(desktop.fields("").is_err());
    assert!(desktop.selected_text().is_err());
    assert!(desktop.propose(Command::Type("wrong".into())).is_err());
    fixture.message(1);
    let moved = fixture.proposal(&mut desktop, Command::Type("wrong".into()));
    fixture.message(8);
    assert!(desktop.perform(&moved).is_err(), "selection changed");
    assert_eq!(desktop.selected_text().unwrap(), "bc");
    let insert = fixture.proposal(&mut desktop, Command::Type("🎙é".into()));
    desktop.perform(&insert).unwrap();
    assert_eq!(fixture.message(7), 1);
    let page = desktop.fields("").unwrap();
    assert_eq!(page.total, 2, "password editor must be excluded");
    assert!(page.labels.iter().all(|s| !s.contains("🎙")));
    let field = fixture.proposal(&mut desktop, Command::FocusField("two".into()));
    desktop.perform(&field).unwrap();
    assert_eq!(fixture.message(7), 1, "focusing must not change text");
    fixture.message(1);
    let first = fixture.proposal(&mut desktop, click());
    fixture.message(4);
    fixture.message(5); // Only the second button remains visible.
    assert!(desktop.perform(&first).is_err());
    let replacement = fixture.proposal(&mut desktop, click());
    fixture.message(9); // Two visible buttons with the same name.
    assert!(desktop.perform(&replacement).is_err());
    assert!(desktop.propose(click()).is_err());
    fixture.message(5);
    // The first fresh snapshot invalidates the old, ambiguous control list.
    assert!(desktop.describe().is_err());
    assert_eq!(fixture.message(6), 0);
    let second = fixture.proposal(&mut desktop, click());
    desktop.perform(&second).unwrap();
    eventually(|| fixture.message(6) == 1);
    assert!(
        desktop.perform(&second).is_err(),
        "click proposals are single-use"
    );
    assert_eq!(fixture.message(6), 1);
    fixture.message(9);
    fixture.message(1);
    // A count change can invalidate a previous discovery once.
    let _ = desktop.controls("Apply");
    let choices = desktop.controls("Apply").unwrap();
    assert_eq!(choices.labels, ["Apply", "Apply"]);
    let stale = desktop.choose("two").unwrap();
    fixture.message(5);
    assert!(desktop.perform(&stale).is_err());
    assert_eq!(fixture.message(6), 1);
    fixture.message(9);
    fixture.message(1);
    let _ = desktop.controls("Apply");
    assert_eq!(desktop.controls("Apply").unwrap().total, 2);
    let exact = desktop.choose("two").unwrap();
    assert_eq!(exact.target.pid, fixture.0.id() as i32);
    desktop.perform(&exact).unwrap();
    eventually(|| fixture.message(6) == 2);
    assert_eq!(fixture.message(10), 5, "second Apply was requested");
    assert!(desktop.perform(&exact).is_err());
}
