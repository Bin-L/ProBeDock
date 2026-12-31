//! 编译/烧录任务的实时进度。J-Link 通过 C 回调上报，无法携带上下文，因此使用进程级状态；
//! 同一时间只允许一个任务（由 Daemon 的任务锁保证）。

use serde::Serialize;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize)]
pub struct JobProgress {
    pub kind: String,
    pub stage: String,
    pub percent: Option<u8>,
    pub started_ms: u64,
}

static CURRENT: Mutex<Option<JobProgress>> = Mutex::new(None);

/// 任务结束（包括出错提前返回）时自动清除进度。
pub struct JobGuard(());

impl Drop for JobGuard {
    fn drop(&mut self) {
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub fn begin(kind: &str, stage: &str) -> JobGuard {
    let started_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(JobProgress {
        kind: kind.to_owned(),
        stage: stage.to_owned(),
        percent: None,
        started_ms,
    });
    JobGuard(())
}

pub fn update(stage: &str, percent: Option<u8>) {
    if let Some(job) = CURRENT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if !stage.is_empty() {
            job.stage = stage.to_owned();
        }
        job.percent = percent.map(|p| p.min(100));
    }
}

pub fn current() -> Option<JobProgress> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
