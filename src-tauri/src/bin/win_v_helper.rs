#[cfg(target_os = "windows")]
mod windows_helper {
    use cubby::win_v_activation;
    use serde::Serialize;
    use std::env;
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::{
        GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, INFINITE,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_LCONTROL,
        VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_V,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW,
        GetWindowThreadProcessId, PostThreadMessageW, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL,
        WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    const DUMMY_KEY: u16 = 0x00FF;
    const CUBBY_INJECTED_FLAG: usize = 0x4355_4242;

    static STATE: OnceLock<Mutex<RemapState>> = OnceLock::new();
    static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
    static ACCEPT_TEST_INPUT: AtomicBool = AtomicBool::new(false);
    static ACTIVATION_PORT: AtomicU16 = AtomicU16::new(0);
    static ACTIVATION_TOKEN: OnceLock<String> = OnceLock::new();
    /// The user's configured Cubby hotkey, parsed into a physical chord. When a
    /// remote client is focused this chord is caught here, below the remote
    /// client's key forwarding, so the same hotkey that opens Cubby locally also
    /// opens it inside RDP/Ninja/etc. `None` means no valid hotkey was supplied.
    static CONFIGURED_CHORD: OnceLock<Option<TriggerChord>> = OnceLock::new();
    /// Tracks whether the configured hotkey's main key is currently held after a
    /// remote activation, so key auto-repeat does not re-toggle Cubby and the
    /// matching key-up is consumed instead of leaking into the remote session.
    static CONFIGURED_KEY_DOWN: AtomicBool = AtomicBool::new(false);

    /// A hotkey reduced to the physical keys the low-level hook can match:
    /// its main key plus the exact set of modifiers that must be held.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct TriggerChord {
        ctrl: bool,
        alt: bool,
        shift: bool,
        win: bool,
        key_vk: u16,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Decision {
        Pass,
        Suppress,
        Activate,
    }

    #[derive(Debug, Default)]
    struct RemapState {
        v_down: bool,
        captured_v: bool,
    }

    impl RemapState {
        fn handle(
            &mut self,
            key: u16,
            is_down: bool,
            is_up: bool,
            exact_match: bool,
        ) -> Decision {
            // Let Windows track both Win keys. Only the V stroke belongs to
            // this hook, including its repeat and release after Win goes up.
            if key != VK_V.0 {
                return Decision::Pass;
            }
            if is_up {
                self.v_down = false;
                return if std::mem::take(&mut self.captured_v) {
                    Decision::Suppress
                } else {
                    Decision::Pass
                };
            }
            if is_down {
                if self.captured_v {
                    return Decision::Suppress;
                }
                if !std::mem::replace(&mut self.v_down, true) && exact_match {
                    self.captured_v = true;
                    return Decision::Activate;
                }
            }
            Decision::Pass
        }
    }

    /// Map a single hotkey token (as produced by the settings UI, i.e.
    /// `KeyboardEvent.code` names like `KeyV`/`Digit1`/`Backquote`, letters and
    /// digits already unwrapped, plus loose single-character symbols) to a
    /// Windows virtual-key code. Returns `None` for tokens we cannot match.
    fn key_name_to_vk(name: &str) -> Option<u16> {
        if name.chars().count() == 1 {
            let c = name.chars().next().unwrap().to_ascii_uppercase();
            if c.is_ascii_alphanumeric() {
                return Some(c as u16); // 'A'..='Z' => 0x41.., '0'..='9' => 0x30..
            }
            return match c {
                '`' | '~' => Some(0xC0),
                '-' | '_' => Some(0xBD),
                '=' | '+' => Some(0xBB),
                '[' | '{' => Some(0xDB),
                ']' | '}' => Some(0xDD),
                '\\' | '|' => Some(0xDC),
                ';' | ':' => Some(0xBA),
                '\'' | '"' => Some(0xDE),
                ',' | '<' => Some(0xBC),
                '.' | '>' => Some(0xBE),
                '/' | '?' => Some(0xBF),
                ' ' => Some(0x20),
                _ => None,
            };
        }

        let lower = name.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("key") {
            if rest.len() == 1 && rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
                return Some(rest.to_ascii_uppercase().as_bytes()[0] as u16);
            }
        }
        if let Some(rest) = lower.strip_prefix("digit") {
            if rest.len() == 1 && rest.starts_with(|c: char| c.is_ascii_digit()) {
                return Some(rest.as_bytes()[0] as u16);
            }
        }
        if let Some(rest) = lower.strip_prefix('f') {
            if let Ok(n) = rest.parse::<u16>() {
                if (1..=24).contains(&n) {
                    return Some(0x70 + (n - 1)); // VK_F1 = 0x70
                }
            }
        }
        match lower.as_str() {
            "backquote" | "grave" => Some(0xC0),
            "minus" | "hyphen" => Some(0xBD),
            "equal" => Some(0xBB),
            "bracketleft" => Some(0xDB),
            "bracketright" => Some(0xDD),
            "backslash" => Some(0xDC),
            "semicolon" => Some(0xBA),
            "quote" | "apostrophe" => Some(0xDE),
            "comma" => Some(0xBC),
            "period" | "dot" => Some(0xBE),
            "slash" => Some(0xBF),
            "space" | "spacebar" => Some(0x20),
            "tab" => Some(0x09),
            "enter" | "return" => Some(0x0D),
            "backspace" => Some(0x08),
            "insert" | "ins" => Some(0x2D),
            "delete" | "del" => Some(0x2E),
            "home" => Some(0x24),
            "end" => Some(0x23),
            "pageup" | "prior" => Some(0x21),
            "pagedown" | "next" => Some(0x22),
            "arrowup" | "up" => Some(0x26),
            "arrowdown" | "down" => Some(0x28),
            "arrowleft" | "left" => Some(0x25),
            "arrowright" | "right" => Some(0x27),
            _ => None,
        }
    }

    /// Parse a `+`-separated hotkey string (e.g. `Ctrl+Shift+V`, `Ctrl+Backquote`)
    /// into a physical chord. Requires exactly one non-modifier key and at least
    /// one modifier, so a bare key can never become a global remote trigger.
    fn parse_hotkey(spec: &str) -> Option<TriggerChord> {
        let mut chord = TriggerChord {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            key_vk: 0,
        };
        let mut has_key = false;
        for raw in spec.split('+') {
            let token = raw.trim();
            if token.is_empty() {
                continue;
            }
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "ctl" => chord.ctrl = true,
                "alt" | "option" | "opt" => chord.alt = true,
                "shift" => chord.shift = true,
                "win" | "windows" | "super" | "meta" | "cmd" | "command" => chord.win = true,
                _ => {
                    let vk = key_name_to_vk(token)?;
                    if has_key {
                        return None; // more than one main key is not a chord we match
                    }
                    chord.key_vk = vk;
                    has_key = true;
                }
            }
        }
        let has_modifier = chord.ctrl || chord.alt || chord.shift || chord.win;
        (has_key && has_modifier).then_some(chord)
    }

    fn key_is_down(vk: u16) -> bool {
        (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
    }

    /// True when the physically-held modifiers exactly match the chord: every
    /// required modifier down and every other modifier up. The exact match
    /// prevents, say, `Ctrl+V` from firing when the user presses `Ctrl+Shift+V`.
    fn modifiers_match(chord: &TriggerChord) -> bool {
        let ctrl = key_is_down(VK_LCONTROL.0) || key_is_down(VK_RCONTROL.0);
        let alt = key_is_down(VK_LMENU.0) || key_is_down(VK_RMENU.0);
        let shift = key_is_down(VK_LSHIFT.0) || key_is_down(VK_RSHIFT.0);
        let win = key_is_down(VK_LWIN.0) || key_is_down(VK_RWIN.0);
        ctrl == chord.ctrl && alt == chord.alt && shift == chord.shift && win == chord.win
    }

    #[derive(Serialize)]
    struct OutputEvent<'a> {
        event: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
    }

    fn emit(event: &str, detail: Option<&str>) {
        println!(
            "{}",
            serde_json::to_string(&OutputEvent {
                event,
                detail,
                timeout_seconds: None,
            })
            .expect("serialize helper event")
        );
    }

    fn key_input(key: u16, key_up: bool) -> INPUT {
        let mut flags = if key_up {
            KEYEVENTF_KEYUP
        } else {
            Default::default()
        };
        if matches!(
            key,
            0x21..=0x2E
                | 0x5B..=0x5D
                | 0x6F
                | 0x90
                | 0xA3
                | 0xA5
                | 0xA6..=0xAC
                | 0xAD..=0xB7
        ) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }

        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(key),
                    wScan: unsafe { MapVirtualKeyW(key as u32, MAPVK_VK_TO_VSC) as u16 },
                    dwFlags: flags,
                    dwExtraInfo: CUBBY_INJECTED_FLAG,
                    ..Default::default()
                },
            },
        }
    }

    fn target_shortcut_inputs(win_already_down: bool) -> Vec<INPUT> {
        let mut inputs = Vec::with_capacity(6);
        if !win_already_down {
            inputs.push(key_input(VK_LWIN.0, false));
        }
        inputs.extend([
            key_input(VK_LMENU.0, false),
            key_input(VK_V.0, false),
            key_input(VK_V.0, true),
            key_input(VK_LMENU.0, true),
        ]);
        if !win_already_down {
            inputs.push(key_input(VK_LWIN.0, true));
        }
        inputs
    }

    #[derive(Debug, Clone, Copy)]
    enum InjectionError {
        Blocked,
        Partial,
    }

    fn inject_all(inputs: &[INPUT]) -> Result<(), InjectionError> {
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) } as usize;
        if sent == inputs.len() {
            Ok(())
        } else if sent == 0 {
            Err(InjectionError::Blocked)
        } else {
            // Only release keys this injection pressed. The physical Win
            // keys may belong to the user and must get their own release.
            let recovery: Vec<_> = inputs
                .iter()
                .take(sent)
                .rev()
                .filter_map(|input| {
                    let key = unsafe { input.Anonymous.ki };
                    (!key.dwFlags.contains(KEYEVENTF_KEYUP)).then(|| key_input(key.wVk.0, true))
                })
                .collect();
            unsafe {
                let _ = SendInput(&recovery, std::mem::size_of::<INPUT>() as i32);
            }
            Err(InjectionError::Partial)
        }
    }

    fn notify_cubby(win_already_down: bool) -> Result<(), String> {
        let activation_port = ACTIVATION_PORT.load(Ordering::SeqCst);
        if activation_port == 0 {
            return inject_all(&target_shortcut_inputs(win_already_down))
                .map_err(|error| format!("shortcut fallback injection failed: {error:?}"));
        }

        let token = ACTIVATION_TOKEN.get().ok_or_else(|| {
            "activation token missing; refusing to send an unauthenticated datagram".to_string()
        })?;
        let payload = win_v_activation::encode_activate(token).ok_or_else(|| {
            "activation token is malformed; refusing to send an unauthenticated datagram"
                .to_string()
        })?;
        let socket = UdpSocket::bind(("127.0.0.1", 0))
            .map_err(|error| format!("could not create activation socket: {error}"))?;
        let sent = socket
            .send_to(&payload, ("127.0.0.1", activation_port))
            .map_err(|error| format!("could not signal Cubby: {error}"))?;
        if sent != payload.len() {
            return Err(format!("activation message was truncated to {sent} bytes"));
        }
        Ok(())
    }

    fn activate_cubby(win_already_down: bool) -> Result<(), String> {
        if win_already_down && ACTIVATION_PORT.load(Ordering::SeqCst) != 0 {
            // Suppressing V would otherwise make the shell see a lone Win tap
            // and open Start on release. The dummy key leaves Win untouched.
            inject_all(&[key_input(DUMMY_KEY, false), key_input(DUMMY_KEY, true)])
                .map_err(|error| format!("Could not mask the Windows menu key: {error:?}"))?;
        }
        notify_cubby(win_already_down)
    }

    fn keyboard_is_exact_win_v() -> bool {
        if !key_is_down(VK_LWIN.0) && !key_is_down(VK_RWIN.0) {
            return false;
        }
        for key in 8..=255i32 {
            if key == VK_LWIN.0 as i32 || key == VK_RWIN.0 as i32 || key == VK_V.0 as i32 {
                continue;
            }
            if unsafe { GetAsyncKeyState(key) } < 0 {
                return false;
            }
        }
        true
    }

    fn is_supported_remote_process(process_name: &str) -> bool {
        cubby::remote_clients::classify_remote_process(process_name).is_some()
    }

    fn foreground_is_supported_remote() -> bool {
        unsafe {
            let foreground = GetForegroundWindow();
            if foreground.0.is_null() {
                return false;
            }
            let mut process_id = 0;
            GetWindowThreadProcessId(foreground, Some(&mut process_id));
            if process_id == 0 {
                return false;
            }

            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
            else {
                return false;
            };
            let mut buffer = vec![0_u16; 1024];
            let mut length = buffer.len() as u32;
            let result = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            );
            let _ = CloseHandle(process);
            if result.is_err() {
                return false;
            }

            let path = String::from_utf16_lossy(&buffer[..length as usize]);
            std::path::Path::new(&path)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_supported_remote_process)
        }
    }

    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code != HC_ACTION as i32 {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if ACCEPT_TEST_INPUT.load(Ordering::SeqCst)
            && (event.vkCode == VK_LWIN.0 as u32
                || event.vkCode == VK_RWIN.0 as u32
                || event.vkCode == VK_LCONTROL.0 as u32
                || event.vkCode == VK_RCONTROL.0 as u32
                || event.vkCode == VK_V.0 as u32)
        {
            emit(
                "test_key",
                Some(if event.flags.0 & LLKHF_INJECTED.0 != 0 {
                    "injected"
                } else {
                    "physical"
                }),
            );
        }
        if event.dwExtraInfo == CUBBY_INJECTED_FLAG
            || (event.flags.0 & LLKHF_INJECTED.0 != 0 && !ACCEPT_TEST_INPUT.load(Ordering::SeqCst))
        {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let message = wparam.0 as u32;
        let is_down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
        let is_up = message == WM_KEYUP || message == WM_SYSKEYUP;
        let key = event.vkCode as u16;

        let configured = CONFIGURED_CHORD
            .get()
            .and_then(Option::as_ref)
            .filter(|chord| chord.key_vk == key);
        if configured.is_some() && CONFIGURED_KEY_DOWN.load(Ordering::SeqCst) {
            if is_up {
                CONFIGURED_KEY_DOWN.store(false, Ordering::SeqCst);
            }
            return LRESULT(1);
        }

        let state = STATE.get_or_init(|| Mutex::new(RemapState::default()));
        let decision = if key == VK_V.0 {
            let mut state = state.lock().expect("Win+V state mutex poisoned");
            let exact = is_down && !state.v_down && keyboard_is_exact_win_v();
            state.handle(key, is_down, is_up, exact)
        } else {
            Decision::Pass
        };

        match decision {
            Decision::Suppress => return LRESULT(1),
            Decision::Activate => match activate_cubby(true) {
                Ok(()) => {
                    emit("win_v", Some("activated Cubby directly"));
                    return LRESULT(1);
                }
                Err(error) => {
                    state.lock().expect("Win+V state mutex poisoned").captured_v = false;
                    emit("activation_failed", Some(&error));
                    return unsafe { CallNextHookEx(None, code, wparam, lparam) };
                }
            },
            Decision::Pass => {}
        }

        // Locally the global shortcut already handles the configured chord.
        // In a remote client, suppress its main key until release, regardless
        // of which modifiers are still held or where focus moved.
        if let Some(chord) = configured {
            if is_down
                && modifiers_match(chord)
                && (ACCEPT_TEST_INPUT.load(Ordering::SeqCst) || foreground_is_supported_remote())
            {
                match activate_cubby(chord.win) {
                    Ok(()) => {
                        CONFIGURED_KEY_DOWN.store(true, Ordering::SeqCst);
                        emit("configured_hotkey", Some("activated Cubby directly"));
                        return LRESULT(1);
                    }
                    Err(error) => emit("activation_failed", Some(&error)),
                }
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn parse_timeout_seconds() -> u64 {
        let args: Vec<String> = env::args().collect();
        args.windows(2)
            .find(|pair| pair[0] == "--timeout-seconds")
            .and_then(|pair| pair[1].parse::<u64>().ok())
            .unwrap_or(300)
    }

    fn parse_parent_pid() -> Option<u32> {
        let args: Vec<String> = env::args().collect();
        args.windows(2)
            .find(|pair| pair[0] == "--parent-pid")
            .and_then(|pair| pair[1].parse::<u32>().ok())
    }

    fn parse_activation_port() -> Option<u16> {
        let args: Vec<String> = env::args().collect();
        args.windows(2)
            .find(|pair| pair[0] == "--activation-port")
            .and_then(|pair| pair[1].parse::<u16>().ok())
    }

    fn parse_activation_token() -> Option<String> {
        let args: Vec<String> = env::args().collect();
        win_v_activation::token_from_args(args.iter().map(String::as_str))
    }

    /// UDP activation needs a well-formed token before the hook is installed.
    /// Otherwise Win+V is swallowed with nowhere authenticated to send it.
    /// Port 0 is the shortcut-injection fallback and does not use the token.
    fn activation_token_for_port(
        port: u16,
        token: Option<String>,
    ) -> Result<Option<String>, String> {
        if port == 0 {
            return Ok(None);
        }
        token
            .ok_or_else(|| {
                "Win+V helper requires a well-formed --activation-token when --activation-port is set"
                    .to_string()
            })
            .map(Some)
    }

    fn parse_activation_hotkey() -> Option<TriggerChord> {
        let args: Vec<String> = env::args().collect();
        args.windows(2)
            .find(|pair| pair[0] == "--activation-hotkey")
            .and_then(|pair| parse_hotkey(&pair[1]))
    }

    fn stop_when_parent_exits(parent_pid: u32) -> Result<(), String> {
        let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid) }
            .map_err(|error| format!("failed to monitor Cubby process {parent_pid}: {error}"))?;
        let parent_handle = parent.0 as usize;

        std::thread::spawn(move || {
            let parent = HANDLE(parent_handle as *mut std::ffi::c_void);
            unsafe {
                WaitForSingleObject(parent, INFINITE);
                let _ = CloseHandle(parent);
            }
            let thread_id = HOOK_THREAD_ID.load(Ordering::SeqCst);
            if thread_id != 0 {
                unsafe {
                    let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        });
        Ok(())
    }

    pub fn run() -> Result<(), String> {
        let timeout_seconds = parse_timeout_seconds();
        let parent_pid = parse_parent_pid();
        let activation_port = parse_activation_port().unwrap_or(0);
        ACTIVATION_PORT.store(activation_port, Ordering::SeqCst);
        if let Some(token) = activation_token_for_port(activation_port, parse_activation_token())? {
            let _ = ACTIVATION_TOKEN.set(token);
        }
        ACCEPT_TEST_INPUT.store(
            env::args().any(|arg| arg == "--accept-injected-test-events"),
            Ordering::SeqCst,
        );
        let configured_chord = parse_activation_hotkey();
        CONFIGURED_CHORD.get_or_init(|| configured_chord);
        STATE.get_or_init(|| Mutex::new(RemapState::default()));

        let thread_id = unsafe { GetCurrentThreadId() };
        HOOK_THREAD_ID.store(thread_id, Ordering::SeqCst);
        if let Some(parent_pid) = parent_pid {
            stop_when_parent_exits(parent_pid)?;
        } else {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(timeout_seconds));
                let thread_id = HOOK_THREAD_ID.load(Ordering::SeqCst);
                if thread_id != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                    }
                }
            });
        }

        let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0) }
            .map_err(|error| format!("failed to install Win+V hook: {error}"))?;

        println!(
            "{}",
            serde_json::to_string(&OutputEvent {
                event: "ready",
                detail: Some(if CONFIGURED_CHORD.get().is_some_and(Option::is_some) {
                    "Win+V and the configured hotkey activate Cubby"
                } else {
                    "Win+V activates Cubby"
                }),
                timeout_seconds: parent_pid.is_none().then_some(timeout_seconds),
            })
            .map_err(|error| error.to_string())?
        );

        unsafe {
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let _ = UnhookWindowsHookEx(hook);
        }
        emit("stopped", None);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::{
            activation_token_for_port, is_supported_remote_process, parse_hotkey,
            target_shortcut_inputs, Decision, RemapState, TriggerChord,
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_E, VK_LWIN, VK_RWIN, VK_V};

        #[test]
        fn win_press_and_release_pass_on_both_sides_and_in_either_order() {
            for win in [VK_LWIN, VK_RWIN] {
                for win_released_first in [true, false] {
                    let mut state = RemapState::default();
                    assert_eq!(state.handle(win.0, true, false, false), Decision::Pass);
                    assert_eq!(state.handle(VK_V.0, true, false, true), Decision::Activate);
                    if win_released_first {
                        assert_eq!(state.handle(win.0, false, true, true), Decision::Pass);
                        assert_eq!(state.handle(VK_V.0, true, false, false), Decision::Suppress);
                    }
                    assert_eq!(state.handle(VK_V.0, false, true, false), Decision::Suppress);
                    if !win_released_first {
                        assert_eq!(state.handle(win.0, false, true, true), Decision::Pass);
                    }
                    assert_eq!(state.handle(VK_V.0, true, false, false), Decision::Pass);
                }
            }
        }

        #[test]
        fn ordinary_v_is_never_suppressed() {
            let mut state = RemapState::default();
            assert_eq!(state.handle(VK_V.0, true, false, false), Decision::Pass);
            // Win pressed partway through an ordinary V hold is not a new tap.
            assert_eq!(state.handle(VK_V.0, true, false, true), Decision::Pass);
            assert_eq!(state.handle(VK_V.0, false, true, false), Decision::Pass);
        }

        #[test]
        fn a_second_v_tap_retriggers_but_auto_repeat_does_not() {
            let mut state = RemapState::default();
            assert_eq!(state.handle(VK_V.0, true, false, true), Decision::Activate);
            assert_eq!(state.handle(VK_V.0, true, false, true), Decision::Suppress);
            assert_eq!(state.handle(VK_V.0, false, true, false), Decision::Suppress);
            assert_eq!(state.handle(VK_V.0, true, false, true), Decision::Activate);
        }

        #[test]
        fn other_shortcuts_pass_without_consuming_the_v_release() {
            let mut state = RemapState::default();
            assert_eq!(state.handle(VK_V.0, true, false, true), Decision::Activate);
            assert_eq!(state.handle(VK_E.0, true, false, false), Decision::Pass);
            assert_eq!(state.handle(VK_V.0, false, true, false), Decision::Suppress);
        }

        #[test]
        fn non_exact_win_v_is_left_to_windows() {
            let mut state = RemapState::default();
            assert_eq!(state.handle(VK_V.0, true, false, false), Decision::Pass);
            assert_eq!(state.handle(VK_V.0, false, true, false), Decision::Pass);
        }

        #[test]
        fn standalone_bridge_leaves_a_held_win_key_to_windows() {
            let inputs = target_shortcut_inputs(true);
            assert_eq!(inputs.len(), 4);
            assert!(inputs.iter().all(|input| {
                let key = unsafe { input.Anonymous.ki.wVk };
                key != VK_LWIN && key != VK_RWIN
            }));
        }

        #[test]
        fn recognizes_supported_remote_clients() {
            assert!(is_supported_remote_process("ncplayer.exe"));
            assert!(is_supported_remote_process("MSTSC.EXE"));
            assert!(is_supported_remote_process("mRemoteNG.exe"));
            assert!(is_supported_remote_process("rustdesk.exe"));
            assert!(!is_supported_remote_process("notepad.exe"));
        }

        #[test]
        fn parses_the_coworker_backquote_hotkey() {
            // Ditto's default (Ctrl+`) is what the settings UI records as
            // "Ctrl+Backquote"; a lone "`" token is also accepted.
            let expected = TriggerChord {
                ctrl: true,
                alt: false,
                shift: false,
                win: false,
                key_vk: 0xC0,
            };
            assert_eq!(parse_hotkey("Ctrl+Backquote"), Some(expected));
            assert_eq!(parse_hotkey("Ctrl+`"), Some(expected));
        }

        #[test]
        fn parses_letters_digits_and_modifier_aliases() {
            assert_eq!(parse_hotkey("Ctrl+Shift+V").unwrap().key_vk, VK_V.0);
            assert_eq!(parse_hotkey("Ctrl+Shift+KeyV").unwrap().key_vk, VK_V.0);
            assert_eq!(parse_hotkey("Ctrl+Digit1").unwrap().key_vk, 0x31);
            assert_eq!(parse_hotkey("Alt+F5").unwrap().key_vk, 0x74);

            let win_alt_v = parse_hotkey("Win+Alt+V").unwrap();
            assert!(win_alt_v.win && win_alt_v.alt && !win_alt_v.ctrl);
            assert!(parse_hotkey("Windows+V").unwrap().win);
            assert!(parse_hotkey("Cmd+V").unwrap().win);
        }

        #[test]
        fn rejects_hotkeys_that_cannot_be_a_remote_trigger() {
            assert_eq!(parse_hotkey("V"), None); // bare key, no modifier
            assert_eq!(parse_hotkey("Ctrl"), None); // modifier only
            assert_eq!(parse_hotkey("Ctrl+Shift+A+B"), None); // two main keys
            assert_eq!(parse_hotkey("Ctrl+Nonsense"), None); // unknown key
            assert_eq!(parse_hotkey(""), None);
        }

        #[test]
        fn udp_port_without_a_token_fails_before_the_hook_is_installed() {
            let err = activation_token_for_port(9_001, None).expect_err("missing token");
            assert!(
                err.contains("--activation-token"),
                "startup must name the missing flag so a manual launch is diagnosable: {err}"
            );
        }

        #[test]
        fn udp_port_with_a_token_keeps_it() {
            let token = activation_token_for_port(9_001, Some("abc".into())).expect("token");
            assert_eq!(token.as_deref(), Some("abc"));
        }

        #[test]
        fn shortcut_fallback_does_not_require_a_token() {
            assert_eq!(activation_token_for_port(0, None).expect("port 0"), None);
        }

        #[test]
        fn ctrl_is_always_passed_through() {
            use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LCONTROL, VK_RCONTROL};
            let mut state = RemapState::default();
            assert_eq!(
                state.handle(VK_LCONTROL.0, true, false, true),
                Decision::Pass
            );
            assert_eq!(
                state.handle(VK_LCONTROL.0, false, true, true),
                Decision::Pass
            );
            assert_eq!(
                state.handle(VK_RCONTROL.0, false, true, true),
                Decision::Pass
            );
        }
    }
}

#[cfg(target_os = "windows")]
pub fn run_embedded() -> Result<(), String> {
    windows_helper::run()
}

#[cfg(not(target_os = "windows"))]
pub fn run_embedded() -> Result<(), String> {
    Err("win_v_helper is only supported on Windows".to_string())
}

#[cfg(target_os = "windows")]
#[allow(dead_code)]
fn main() {
    if let Err(error) = run_embedded() {
        eprintln!("{{\"event\":\"error\",\"detail\":{error:?}}}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
fn main() {
    eprintln!("win_v_helper is only supported on Windows");
    std::process::exit(1);
}
