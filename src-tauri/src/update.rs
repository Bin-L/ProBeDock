//! 在线更新的桌面端部分：检查、下载、退出后台服务并启动安装程序。

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tauri::Manager;
use trace_capture::update;

/// 正在下载或安装，防止重复点击。
static RUNNING: AtomicBool = AtomicBool::new(false);
/// 后台服务已为安装让路；界面的定时刷新不能再把它拉起来。
static INSTALLING: AtomicBool = AtomicBool::new(false);
static DONE: AtomicU64 = AtomicU64::new(0);

pub fn installing() -> bool {
    INSTALLING.load(Ordering::SeqCst)
}

fn download_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path().app_local_data_dir().map(|d| d.join("updates")).map_err(|e| e.to_string())
}

/// 安装版的目录里有卸载程序，免安装版没有。
fn is_installed() -> bool {
    std::env::current_exe().is_ok_and(|exe| exe.with_file_name("uninstall.exe").is_file())
}

#[tauri::command]
pub async fn update_check(app: tauri::AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if !RUNNING.load(Ordering::SeqCst) {
            // 上次更新留下的安装包已经用不着了。
            let _ = std::fs::remove_dir_all(download_dir(&app)?);
        }
        Ok(json!({
            "current": update::VERSION,
            "installed": is_installed(),
            "release": update::check()?,
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 已下载的字节数。
#[tauri::command]
pub fn update_progress() -> u64 {
    DONE.load(Ordering::Relaxed)
}

#[tauri::command]
pub async fn update_install(app: tauri::AppHandle) -> Result<(), String> {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Err("正在更新，请稍候".into());
    }
    let result = tauri::async_runtime::spawn_blocking(move || install(&app))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
    if result.is_err() {
        INSTALLING.store(false, Ordering::SeqCst);
        RUNNING.store(false, Ordering::SeqCst);
    }
    result
}

fn install(app: &tauri::AppHandle) -> Result<(), String> {
    DONE.store(0, Ordering::Relaxed);
    // 重新读取清单，不使用界面传来的信息。
    let release = update::check()?.ok_or("已经是最新版本")?;
    let setup = update::download(&release, &download_dir(app)?, &|n| DONE.store(n, Ordering::Relaxed))?;

    INSTALLING.store(true, Ordering::SeqCst);
    // 正在编译或烧录时会在这里被拒绝。
    trace_capture::stop_daemon().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(&setup);
    if is_installed() {
        // 只显示进度、装到原目录，完成后重新打开。免安装版则走完整向导，由用户选择位置。
        cmd.args(["/P", "/UPDATE", "/R"]);
    }
    cmd.spawn().map_err(|e| format!("无法启动安装程序：{e}"))?;
    std::thread::sleep(Duration::from_millis(200));
    app.exit(0);
    Ok(())
}
