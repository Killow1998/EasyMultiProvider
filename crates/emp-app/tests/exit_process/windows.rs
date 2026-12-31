use super::*;
use std::os::windows::process::CommandExt;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::System::Console::{
    AllocConsole, FreeConsole, GetConsoleProcessList, GetConsoleWindow, GetStdHandle,
    STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_NO_WINDOW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static CONSOLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fixture_journal(workspace: &Workspace) -> String {
    std::fs::read_dir(workspace.root.join("state/logs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|file| std::fs::read_to_string(file.path()).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_clean_exit(emp: &mut Emp, workspace: &Workspace) {
    let code = emp.wait_exit();
    assert_eq!(code, Some(0), "{}", fixture_journal(workspace));
}

fn start(workspace: &Workspace, flags: u32) -> Emp {
    let mut command = workspace.command();
    command
        .args(workspace.serve_arguments())
        .creation_flags(flags);
    Emp::spawn(command)
}

fn start_in_terminal(workspace: &Workspace, desktop: bool) -> (Emp, HWND) {
    let mut command = workspace.command();
    command
        .args(workspace.serve_arguments())
        .stdin(std::process::Stdio::null());
    if desktop {
        command
            .arg("--open-browser")
            .env("EMP_UPDATE_RESULT", "rolled_back");
    }
    // SAFETY: the caller holds CONSOLE, these are standard handle selectors,
    // and the test runner detaches from its old console before allocating its own.
    unsafe {
        let handles = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .map(|kind| (kind, GetStdHandle(kind)));
        FreeConsole();
        let allocated = AllocConsole();
        let allocation_error = std::io::Error::last_os_error();
        for (kind, handle) in handles {
            assert_ne!(SetStdHandle(kind, handle), 0, "restore test runner stdio");
        }
        assert_ne!(allocated, 0, "allocate fixture console: {allocation_error}");
    }

    let started = std::panic::catch_unwind(|| Emp::spawn(command));
    let mut members = [0; 2];
    // SAFETY: members can hold two PIDs and the runner detaches before WM_CLOSE.
    let (window, count) = unsafe {
        let count = GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32);
        let window = GetConsoleWindow();
        assert_ne!(
            FreeConsole(),
            0,
            "detach test runner from fixture console: {}",
            std::io::Error::last_os_error()
        );
        (window, count)
    };
    let emp = started.unwrap_or_else(|failure| std::panic::resume_unwind(failure));
    assert_eq!(count, if desktop { 1 } else { 2 });
    assert_eq!(members.contains(&(emp.pid() as u32)), !desktop);
    (emp, window)
}

fn session_window(pid: i32) -> HWND {
    struct Search {
        pid: u32,
        window: HWND,
    }
    unsafe extern "system" fn find(window: HWND, data: LPARAM) -> i32 {
        // SAFETY: EnumWindows is synchronous and data points to our Search.
        unsafe {
            let search = &mut *(data as *mut Search);
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            let mut name = [0u16; 64];
            let len = GetClassNameW(window, name.as_mut_ptr(), name.len() as i32);
            if pid == search.pid
                && String::from_utf16_lossy(&name[..len.max(0) as usize]) == "EMP.SessionEvents"
            {
                search.window = window;
                return 0;
            }
        }
        1
    }
    let mut search = Search {
        pid: pid as u32,
        window: std::ptr::null_mut(),
    };
    // SAFETY: callbacks cannot outlive this stack value.
    unsafe {
        EnumWindows(Some(find), &mut search as *mut Search as LPARAM);
    }
    assert!(
        !search.window.is_null(),
        "EMP must register session notifications before readiness"
    );
    search.window
}

#[test]
fn closing_the_console_restores_before_windows_terminates_emp() {
    let _serial = CONSOLE.lock().unwrap_or_else(|error| error.into_inner());
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let (mut emp, window) = start_in_terminal(&workspace, false);
    enable(&emp, &workspace);
    assert!(!window.is_null());
    let mut class = [0u16; 128];
    // SAFETY: window is the fixture console handle and class has the stated writable UTF-16 capacity.
    let len = unsafe { GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) };
    let class = String::from_utf16_lossy(&class[..len.max(0) as usize]);
    assert_eq!(
        class, "ConsoleWindowClass",
        "this test needs Windows Console Host; a ConPTY proxy HWND cannot close its client"
    );
    // Actual console close, not an invocation of EMP's cleanup function.
    // SAFETY: window is the detached fixture console; WM_CLOSE carries no pointer arguments.
    assert_ne!(unsafe { PostMessageW(window, WM_CLOSE, 0, 0) }, 0);
    if let Err(failure) = std::panic::catch_unwind(|| await_native(&workspace)) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // Read only this fixture's process and synthetic journal. Keep the
        // original assertion: successful message posting is not proof of exit.
        // SAFETY: the PID belongs to the fixture and code is writable output storage; the handle is closed once.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, emp.pid() as u32);
            let mut code = 0;
            let queried = GetExitCodeProcess(process, &mut code);
            CloseHandle(process);
            eprintln!(
                "console class={class:?} window_exists={} process_query={queried} exit_code={code}",
                IsWindow(window),
            );
        }
        eprintln!("fixture journal: {}", fixture_journal(&workspace));
        std::panic::resume_unwind(failure);
    }
    let _ = emp.wait_exit();
    assert_native(&workspace);
}

#[test]
fn desktop_relaunch_stays_out_of_the_launchers_terminal() {
    let _serial = CONSOLE.lock().unwrap_or_else(|error| error.into_inner());
    let workspace = Workspace::new();
    let (mut emp, _) = start_in_terminal(&workspace, true);
    assert_eq!(emp.anonymous("GET", "/healthz").status, 200);
    assert_eq!(emp.post("/api/quit", &serde_json::json!({})).status, 200);
    assert_clean_exit(&mut emp, &workspace);
}

#[test]
fn canceled_session_end_keeps_running_and_confirmed_end_restores_synchronously() {
    let _serial = CONSOLE.lock().unwrap_or_else(|error| error.into_inner());
    for (reason, flags) in [
        (0, CREATE_NEW_CONSOLE),
        (ENDSESSION_LOGOFF as isize, CREATE_NO_WINDOW),
    ] {
        let upstream = Upstream::start();
        let workspace = Workspace::with_routes(&upstream);
        let mut emp = start(&workspace, flags);
        enable(&emp, &workspace);
        let window = session_window(emp.pid());
        let applied = workspace.read_codex_config();
        // Send only to our fixture window. No real logoff/shutdown is requested.
        // SAFETY: window belongs to the fixture and session messages carry scalar flags only.
        unsafe {
            assert_eq!(SendMessageW(window, WM_QUERYENDSESSION, 0, reason), 1);
            SendMessageW(window, WM_ENDSESSION, 0, reason);
        }
        assert_eq!(workspace.read_codex_config(), applied);
        assert_eq!(emp.anonymous("GET", "/healthz").status, 200);
        // SAFETY: window belongs to the fixture and WM_ENDSESSION carries scalar flags only.
        unsafe {
            SendMessageW(window, WM_ENDSESSION, 1, reason);
        }
        // Restoration must finish before the session-end callback returns.
        assert_native(&workspace);
        assert!(fixture_journal(&workspace).lines().any(|line| {
            serde_json::from_str::<serde_json::Value>(line).is_ok_and(|record| {
                record["event"] == "session_exit_restore" && record["fields"]["success"] == true
            })
        }));
        assert_clean_exit(&mut emp, &workspace);
    }
}

#[test]
fn close_window_request_restores_native() {
    let _serial = CONSOLE.lock().unwrap_or_else(|error| error.into_inner());
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut emp = start(&workspace, CREATE_NEW_CONSOLE);
    enable(&emp, &workspace);
    let window = session_window(emp.pid());
    // SAFETY: window belongs to the fixture and WM_CLOSE carries no pointer arguments.
    unsafe {
        SendMessageW(window, WM_CLOSE, 0, 0);
    }
    assert_native(&workspace);
    assert_clean_exit(&mut emp, &workspace);
}
