#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod update;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use tauri::Manager;

fn daemon_recordings_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())
        .map(|d| d.join("recordings"))
}

fn ensure_daemon(app: &tauri::AppHandle) -> Result<(), String> {
    if update::installing() {
        return Err("正在安装更新".into());
    }
    if trace_capture::daemon_is_ready(Duration::from_millis(500)).map_err(|e| e.to_string())? {
        return Ok(());
    }
    let out = daemon_recordings_dir(app)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let capture_exe = exe.with_file_name("trace-capture.exe");
    let mut cmd = if capture_exe.is_file() {
        let mut c = std::process::Command::new(&capture_exe);
        c.arg("--serve").arg("--out").arg(&out);
        c
    } else {
        // Dev fallback: reuse tracebench binary itself via --capture --serve.
        let mut c = std::process::Command::new(&exe);
        c.arg("--capture").arg("--serve").arg("--out").arg(&out);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn()
        .map_err(|e| format!("启动后台采集服务失败：{e}"))?;

    for _ in 0..30 {
        if trace_capture::daemon_is_ready(Duration::from_millis(300)).map_err(|e| e.to_string())? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("后台采集服务启动超时".into())
}

#[tauri::command]
async fn daemon_ensure(app: tauri::AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request("GET", "/api/status", None, Duration::from_secs(3))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_status(
    app: tauri::AppHandle,
    auto_start: Option<bool>,
    refresh: Option<bool>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if auto_start.unwrap_or(true) {
            ensure_daemon(&app)?;
        }
        let path = if refresh.unwrap_or(false) {
            "/api/status?refresh=1"
        } else {
            "/api/status"
        };
        trace_capture::http_request("GET", path, None, Duration::from_secs(5))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn list_serial_ports() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        trace_capture::http_request("GET", "/api/ports", None, Duration::from_secs(3))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn read_logs(
    after: u64,
    session: Option<String>,
    epoch: Option<u64>,
    source: Option<String>,
    channel: Option<u32>,
    contains: Option<String>,
    raw: Option<bool>,
    limit: Option<usize>,
    tail: Option<usize>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut qs = format!("/api/logs?after={after}");
        if let Some(session) = session {
            qs.push_str(&format!("&session={}", pct_encode(&session)));
        }
        if let Some(lim) = limit {
            qs.push_str(&format!("&limit={lim}"));
        }
        if let Some(t) = tail {
            qs.push_str(&format!("&tail={t}"));
        }
        if let Some(ep) = epoch {
            qs.push_str(&format!("&epoch={ep}"));
        }
        if let Some(src) = source.filter(|s| !s.is_empty() && s != "全部") {
            qs.push_str(&format!("&source={src}"));
        }
        if let Some(ch) = channel {
            qs.push_str(&format!("&channel={ch}"));
        }
        if let Some(q) = contains.filter(|s| !s.is_empty()) {
            qs.push_str(&format!("&contains={}", pct_encode(&q)));
        }
        if raw.unwrap_or(false) {
            qs.push_str("&raw=1");
        }
        trace_capture::http_request("GET", &qs, None, Duration::from_secs(2))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn manage_devices(app: tauri::AppHandle, params: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request("POST", "/api/devices", Some(&params), Duration::from_secs(10))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn connect_capture(app: tauri::AppHandle, params: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request("POST", "/api/connect", Some(&params), Duration::from_secs(15))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn connect_jlink(app: tauri::AppHandle, params: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/jlink/connect",
            Some(&params),
            Duration::from_secs(15),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn disconnect_jlink(app: tauri::AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/jlink/disconnect",
            Some(&json!({})),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn connect_uart(app: tauri::AppHandle, params: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/uart/connect",
            Some(&params),
            Duration::from_secs(8),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn disconnect_uart(app: tauri::AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/uart/disconnect",
            Some(&json!({})),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn disconnect_capture() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        trace_capture::http_request(
            "POST",
            "/api/disconnect",
            Some(&json!({})),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn send_input(params: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        trace_capture::http_request("POST", "/api/send", Some(&params), Duration::from_secs(5))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn save_settings(app: tauri::AppHandle, config: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request("POST", "/api/config", Some(&config), Duration::from_secs(5))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn inspect_project(
    app: tauri::AppHandle,
    path: String,
    toolchain: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/project/inspect",
            Some(&json!({ "path": path, "toolchain": toolchain })),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn set_uart_lines(dtr: Option<bool>, rts: Option<bool>) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        trace_capture::http_request(
            "POST",
            "/api/uart/lines",
            Some(&json!({ "dtr": dtr, "rts": rts })),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn build_firmware(app: tauri::AppHandle, params: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request("POST", "/api/build", Some(&params), Duration::from_secs(1830))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn flash_and_run(app: tauri::AppHandle, params: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request("POST", "/api/flash", Some(&params), Duration::from_secs(660))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn target_control(
    app: tauri::AppHandle,
    action: String,
    ms: Option<u64>,
    reset_mode: Option<String>,
    device_name: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        match action.as_str() {
            "reset" => trace_capture::http_request(
                "POST",
                "/api/target/reset",
                Some(&json!({"mode": "normal", "reset_mode": reset_mode, "device_name": device_name})),
                Duration::from_secs(10),
            ),
            "reset_halt" => trace_capture::http_request(
                "POST",
                "/api/target/reset",
                Some(&json!({"mode": "halt", "reset_mode": reset_mode, "device_name": device_name})),
                Duration::from_secs(10),
            ),
            "uart_rts_reset" => trace_capture::http_request(
                "POST",
                "/api/target/reset",
                Some(&json!({"mode": "uart_rts", "ms": ms.unwrap_or(100), "device_name": device_name})),
                Duration::from_secs(5),
            ),
            "halt" => trace_capture::http_request(
                "POST",
                "/api/target/halt",
                Some(&json!({ "device_name": device_name })),
                Duration::from_secs(5),
            ),
            "go" => trace_capture::http_request(
                "POST",
                "/api/target/go",
                Some(&json!({ "device_name": device_name })),
                Duration::from_secs(5),
            ),
            _ => return Err(format!("未知操作：{action}")),
        }
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn diagnose_target(
    app: tauri::AppHandle,
    elf_path: Option<String>,
    device_name: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/target/diagnose",
            Some(&json!({ "elf_path": elf_path, "device_name": device_name })),
            Duration::from_secs(10),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn list_peripherals(
    app: tauri::AppHandle,
    svd_path: Option<String>,
    filter: Option<String>,
    device_name: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/svd/peripherals",
            Some(&json!({ "svd_path": svd_path, "filter": filter, "device_name": device_name })),
            Duration::from_secs(15),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn read_peripheral(
    app: tauri::AppHandle,
    peripheral: String,
    register: Option<String>,
    svd_path: Option<String>,
    device_name: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/svd/read",
            Some(&json!({
                "peripheral": peripheral,
                "register": register,
                "svd_path": svd_path,
                "device_name": device_name,
            })),
            Duration::from_secs(15),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn swo_control(
    app: tauri::AppHandle,
    action: String,
    cpu_freq_hz: Option<u32>,
    swo_freq_hz: Option<u32>,
    port_mask: Option<u32>,
    device_name: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/swo",
            Some(&json!({
                "action": action,
                "cpu_freq_hz": cpu_freq_hz.unwrap_or(0),
                "swo_freq_hz": swo_freq_hz.unwrap_or(0),
                "port_mask": port_mask.unwrap_or(1),
                "device_name": device_name,
            })),
            Duration::from_secs(10),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn target_power(
    app: tauri::AppHandle,
    action: String,
    device_name: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/target/power",
            Some(&json!({ "action": action, "device_name": device_name })),
            Duration::from_secs(60),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn summarize_logs(
    app: tauri::AppHandle,
    epoch: Option<u64>,
    source: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        let mut qs = "/api/logs/summarize?".to_owned();
        if let Some(ep) = epoch {
            qs.push_str(&format!("epoch={ep}&"));
        }
        if let Some(src) = source.filter(|s| !s.is_empty()) {
            qs.push_str(&format!("source={}", pct_encode(&src)));
        }
        trace_capture::http_request("GET", &qs, None, Duration::from_secs(10))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn set_framing(
    app: tauri::AppHandle,
    rtt_framing: Option<String>,
    uart_framing: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/framing",
            Some(&json!({ "rtt_framing": rtt_framing, "uart_framing": uart_framing })),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn list_sessions(app: tauri::AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request("GET", "/api/sessions", None, Duration::from_secs(5))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn read_session_file(
    app: tauri::AppHandle,
    file: String,
    offset: Option<usize>,
    limit: Option<usize>,
    source: Option<String>,
    contains: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        let mut qs = format!(
            "/api/sessions/read?file={}&offset={}&limit={}",
            pct_encode(&file),
            offset.unwrap_or(0),
            limit.unwrap_or(400)
        );
        if let Some(src) = source.filter(|s| !s.is_empty() && s != "全部") {
            qs.push_str(&format!("&source={}", pct_encode(&src)));
        }
        if let Some(q) = contains.filter(|s| !s.is_empty()) {
            qs.push_str(&format!("&contains={}", pct_encode(&q)));
        }
        trace_capture::http_request("GET", &qs, None, Duration::from_secs(10))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn mark_session(
    app: tauri::AppHandle,
    tag: Option<String>,
    new_session: Option<bool>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_daemon(&app)?;
        trace_capture::http_request(
            "POST",
            "/api/session/mark",
            Some(&json!({ "tag": tag, "new_session": new_session.unwrap_or(false) })),
            Duration::from_secs(5),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn pick_path(kind: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || native_pick_path(&kind))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(windows)]
fn native_pick_path(kind: &str) -> Result<Option<String>, String> {
    if kind == "jlink_dir" {
        return pick_folder_win32("选择 SEGGER J-Link 安装目录（包含 JLink_x64.dll）");
    }
    let (title, filter_pairs): (&str, Vec<(&str, &str)>) = match kind {
        "uvprojx" | "project" => (
            "选择嵌入式工程文件 (.uvprojx / .uvmpw / CMakeLists.txt / .csolution.yml / .ewp / Cargo.toml)",
            vec![
                (
                    "嵌入式工程 (*.uvprojx;*.uvmpw;CMakeLists.txt;*.csolution.yml;*.ewp;*.eww;Cargo.toml)",
                    "*.uvprojx;*.uvproj;*.uvmpw;CMakeLists.txt;*.csolution.yml;*.cproject.yml;*.ewp;*.eww;Cargo.toml",
                ),
                ("所有文件 (*.*)", "*.*"),
            ],
        ),
        "project_dir" => {
            return pick_folder_win32("选择嵌入式工程根目录");
        }
        "uv4" => (
            "选择 Keil UV4.exe",
            vec![("UV4 可执行文件 (UV4.exe)", "UV4.exe"), ("可执行文件 (*.exe)", "*.exe")],
        ),
        "firmware" => (
            "选择固件文件 (.hex / .axf / .elf / .bin)",
            vec![
                ("固件文件 (*.hex;*.axf;*.elf;*.bin)", "*.hex;*.axf;*.elf;*.bin"),
                ("所有文件 (*.*)", "*.*"),
            ],
        ),
        "svd" => (
            "选择芯片 CMSIS-SVD 描述文件",
            vec![("SVD 描述文件 (*.svd;*.xml)", "*.svd;*.xml"), ("所有文件 (*.*)", "*.*")],
        ),
        _ => ("选择文件", vec![("所有文件 (*.*)", "*.*")]),
    };
    pick_file_win32(title, &filter_pairs)
}

#[cfg(not(windows))]
fn native_pick_path(_kind: &str) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(windows)]
fn pick_file_win32(title: &str, filters: &[(&str, &str)]) -> Result<Option<String>, String> {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct OPENFILENAMEW {
        lStructSize: u32,
        hwndOwner: isize,
        hInstance: isize,
        lpstrFilter: *const u16,
        lpstrCustomFilter: *mut u16,
        nMaxCustFilter: u32,
        nFilterIndex: u32,
        lpstrFile: *mut u16,
        nMaxFile: u32,
        lpstrFileTitle: *mut u16,
        nMaxFileTitle: u32,
        lpstrInitialDir: *const u16,
        lpstrTitle: *const u16,
        Flags: u32,
        nFileOffset: u16,
        nFileExtension: u16,
        lpstrDefExt: *const u16,
        lCustData: isize,
        lpfnHook: isize,
        lpTemplateName: *const u16,
        pvReserved: *mut core::ffi::c_void,
        dwReserved: u32,
        FlagsEx: u32,
    }
    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(lpofn: *mut OPENFILENAMEW) -> i32;
    }

    let mut filter_u16: Vec<u16> = Vec::new();
    for (label, pat) in filters {
        filter_u16.extend(label.encode_utf16());
        filter_u16.push(0);
        filter_u16.extend(pat.encode_utf16());
        filter_u16.push(0);
    }
    filter_u16.push(0);

    let title_u16: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let mut file_buf = vec![0u16; 1024];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: 0,
        hInstance: 0,
        lpstrFilter: filter_u16.as_ptr(),
        lpstrCustomFilter: std::ptr::null_mut(),
        nMaxCustFilter: 0,
        nFilterIndex: 1,
        lpstrFile: file_buf.as_mut_ptr(),
        nMaxFile: file_buf.len() as u32,
        lpstrFileTitle: std::ptr::null_mut(),
        nMaxFileTitle: 0,
        lpstrInitialDir: std::ptr::null(),
        lpstrTitle: title_u16.as_ptr(),
        Flags: 0x0008_0000 | 0x0000_1000 | 0x0000_0800 | 0x0000_0008, // EXPLORER | FILEMUSTEXIST | PATHMUSTEXIST | NOCHANGEDIR
        nFileOffset: 0,
        nFileExtension: 0,
        lpstrDefExt: std::ptr::null(),
        lCustData: 0,
        lpfnHook: 0,
        lpTemplateName: std::ptr::null(),
        pvReserved: std::ptr::null_mut(),
        dwReserved: 0,
        FlagsEx: 0,
    };
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return Ok(None);
    }
    let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path = String::from_utf16_lossy(&file_buf[..end]).trim().to_owned();
    Ok((!path.is_empty()).then_some(path))
}

#[cfg(windows)]
fn pick_folder_win32(title: &str) -> Result<Option<String>, String> {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct BROWSEINFOW {
        hwndOwner: isize,
        pidlRoot: *const core::ffi::c_void,
        pszDisplayName: *mut u16,
        lpszTitle: *const u16,
        ulFlags: u32,
        lpfn: isize,
        lParam: isize,
        iImage: i32,
    }
    #[link(name = "shell32")]
    extern "system" {
        fn SHBrowseForFolderW(lpbi: *mut BROWSEINFOW) -> *mut core::ffi::c_void;
        fn SHGetPathFromIDListW(pidl: *const core::ffi::c_void, pszPath: *mut u16) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    let title_u16: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let mut disp = [0u16; 260];
    let mut bi = BROWSEINFOW {
        hwndOwner: 0,
        pidlRoot: std::ptr::null(),
        pszDisplayName: disp.as_mut_ptr(),
        lpszTitle: title_u16.as_ptr(),
        ulFlags: 0x0000_0040 | 0x0000_0001, // BIF_NEWDIALOGSTYLE | BIF_RETURNONLYFSDIRS
        lpfn: 0,
        lParam: 0,
        iImage: 0,
    };
    let pidl = unsafe { SHBrowseForFolderW(&mut bi) };
    if pidl.is_null() {
        return Ok(None);
    }
    let mut out = [0u16; 1024];
    let ok = unsafe { SHGetPathFromIDListW(pidl, out.as_mut_ptr()) };
    unsafe { CoTaskMemFree(pidl) };
    if ok == 0 {
        return Ok(None);
    }
    let end = out.iter().position(|&c| c == 0).unwrap_or(out.len());
    let path = String::from_utf16_lossy(&out[..end]).trim().to_owned();
    Ok((!path.is_empty()).then_some(path))
}

fn pct_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--capture") {
        if let Err(err) = trace_capture::run(&args[1..]) {
            eprintln!("{err}");
            std::process::exit(1);
        }
        return;
    }
    tauri::Builder::default()
        .setup(|app| {
            let mut window =
                tauri::WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?;
            if let Some(dir) = std::env::var_os("WEBVIEW2_USER_DATA_FOLDER") {
                window = window.data_directory(dir.into());
            }
            window.build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            daemon_ensure,
            get_status,
            list_serial_ports,
            read_logs,
            manage_devices,
            connect_capture,
            connect_jlink,
            disconnect_jlink,
            connect_uart,
            disconnect_uart,
            disconnect_capture,
            send_input,
            set_uart_lines,
            save_settings,
            inspect_project,
            build_firmware,
            flash_and_run,
            target_control,
            diagnose_target,
            list_peripherals,
            read_peripheral,
            swo_control,
            target_power,
            summarize_logs,
            set_framing,
            list_sessions,
            read_session_file,
            mark_session,
            pick_path,
            update::update_check,
            update::update_progress,
            update::update_install
        ])
        .run(tauri::generate_context!())
        .expect("desktop runtime");
}
