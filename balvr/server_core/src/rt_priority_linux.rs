//! Automatic Linux VR process/thread priority elevation via `setpriority(2)`.
//!
//! When the process has `RLIMIT_NICE` configured (e.g. via `/etc/security/limits.d/` with
//! `@wheel - nice -15`) or `CAP_SYS_NICE`, this elevates hot VR server/compositor/streamer
//! threads (`vrcompositor`, `vrserver`, `balvr_desktop_streamer`) to `nice -11` and the
//! active VR game's main/render/DXVK threads to `nice -6`, without contending with
//! `rtkit-daemon`'s strict 20-thread-per-user global cap (which PipeWire and SteamVR's own
//! `SubmitFrameThread` rely on). On systems without `RLIMIT_NICE`, this exits immediately
//! with zero background overhead.

#![cfg(target_os = "linux")]

use balvr_common::{debug, info};
use std::{collections::HashSet, fs, os::unix::fs::MetadataExt, path::Path, time::Duration};

const VR_TARGET_NICE: i32 = -11;
const GAME_TARGET_NICE: i32 = -6;
const RESCAN_INTERVAL: Duration = Duration::from_secs(5);

/// Returns the lowest (highest-priority) nice value permitted by `RLIMIT_NICE`, if any.
/// Per `setrlimit(2)`, `rlim_cur` in `[1..=40]` allows nice values down to `20 - rlim_cur`.
fn permitted_min_nice() -> Option<i32> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NICE, &mut lim) } != 0 {
        return None;
    }
    if lim.rlim_cur <= 20 {
        return None;
    }
    let min_nice = 20i32.saturating_sub(lim.rlim_cur.min(40) as i32);
    (min_nice < 0).then_some(min_nice)
}

/// Reads the current `nice` value (field 19) from `/proc/<pid>/task/<tid>/stat`.
fn read_thread_nice(stat_path: &Path) -> Option<i32> {
    let stat = fs::read_to_string(stat_path).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(16)?.parse::<i32>().ok()
}

fn should_elevate_thread(
    proc_comm: &str,
    pid: u64,
    tid: u64,
    thread_comm: &str,
    active_game_pid: Option<u32>,
    min_nice: i32,
) -> Option<i32> {
    match proc_comm {
        "vrcompositor" => {
            if tid == pid
                || matches!(
                    thread_comm,
                    "vrcompositor" | "RenderThread" | "SignalThread"
                )
                || thread_comm.starts_with("WSI swapchain")
            {
                Some(VR_TARGET_NICE.max(min_nice))
            } else {
                None
            }
        }
        "vrserver" => {
            if tid == pid
                || thread_comm == "vrserver"
                || thread_comm.starts_with("balvr")
                || thread_comm.starts_with("BALVR")
                || thread_comm.starts_with("steamvr-pw")
                || thread_comm.starts_with("pw-")
                || thread_comm.contains("Encode")
                || thread_comm.contains("Vsync")
                || thread_comm.contains("Render")
            {
                Some(VR_TARGET_NICE.max(min_nice))
            } else {
                None
            }
        }
        "balvr_desktop_s" => (tid == pid).then_some(VR_TARGET_NICE.max(min_nice)),
        _ if active_game_pid.is_some_and(|gp| u64::from(gp) == pid) => {
            if tid == pid
                || thread_comm.starts_with("UnityGfx")
                || thread_comm.starts_with("dxvk-cs")
                || thread_comm.starts_with("dxvk-submit")
                || thread_comm.starts_with("dxvk-queue")
                || thread_comm == "RenderThread"
                || thread_comm == "RHIThread"
            {
                Some(GAME_TARGET_NICE.max(min_nice))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn collect_target_threads(
    my_uid: u32,
    active_game_pid: Option<u32>,
    min_nice: i32,
) -> Vec<(u64, i32)> {
    let Ok(proc_dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u64>() else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }
        let Ok(proc_comm_raw) = fs::read_to_string(path.join("comm")) else {
            continue;
        };
        let proc_comm = proc_comm_raw.trim();
        let is_known = matches!(proc_comm, "vrserver" | "vrcompositor" | "balvr_desktop_s")
            || active_game_pid.is_some_and(|gp| u64::from(gp) == pid);
        if !is_known {
            continue;
        }
        let Ok(task_dir) = fs::read_dir(path.join("task")) else {
            continue;
        };
        for task in task_dir.flatten() {
            let tname = task.file_name();
            let Some(tid) = tname.to_str().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            let tpath = task.path();
            let Ok(tcomm_raw) = fs::read_to_string(tpath.join("comm")) else {
                continue;
            };
            let Some(nice) = should_elevate_thread(
                proc_comm,
                pid,
                tid,
                tcomm_raw.trim(),
                active_game_pid,
                min_nice,
            ) else {
                continue;
            };
            if let Some(cur_nice) = read_thread_nice(&tpath.join("stat"))
                && (cur_nice > 0 || cur_nice <= nice)
            {
                continue;
            }
            targets.push((tid, nice));
        }
    }
    targets
}

pub async fn run_priority_booster() {
    let Some(min_nice) = permitted_min_nice() else {
        debug!("Linux VR priority booster: RLIMIT_NICE does not permit negative nice; skipping");
        return;
    };

    let my_uid = unsafe { libc::geteuid() };
    let mut elevated: HashSet<u64> = HashSet::new();
    let mut logged_initial = false;

    loop {
        let active_game_pid = crate::game_window::active_game_pid();
        let targets = collect_target_threads(my_uid, active_game_pid, min_nice);
        let live_set: HashSet<u64> = targets.iter().map(|&(t, _)| t).collect();
        elevated.retain(|t| live_set.contains(t));

        let mut newly_elevated = 0usize;
        for (tid, nice) in targets {
            if elevated.contains(&tid) {
                continue;
            }
            let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice) };
            if rc == 0 {
                newly_elevated += 1;
            }
            elevated.insert(tid);
        }

        if !logged_initial && newly_elevated > 0 {
            info!(
                "Linux VR priority booster: elevated {newly_elevated} hot VR threads (vrserver/vrcompositor nice {}, game nice {})",
                VR_TARGET_NICE.max(min_nice),
                GAME_TARGET_NICE.max(min_nice),
            );
            logged_initial = true;
        }

        tokio::time::sleep(RESCAN_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_hot_vr_threads_and_clamps_nice() {
        assert_eq!(
            should_elevate_thread("vrcompositor", 10, 10, "vrcompositor", Some(200), -15),
            Some(-11)
        );
        assert_eq!(
            should_elevate_thread("vrcompositor", 10, 11, "RenderThread", Some(200), -15),
            Some(-11)
        );
        assert_eq!(
            should_elevate_thread("vrcompositor", 10, 12, "Connection - 31", Some(200), -15),
            None
        );
        assert_eq!(
            should_elevate_thread("vrserver", 20, 20, "vrserver", Some(200), -8),
            Some(-8)
        );
        assert_eq!(
            should_elevate_thread("vrserver", 20, 21, "tokio-rt-worker", Some(200), -15),
            None
        );
        assert_eq!(
            should_elevate_thread("VRChat.exe", 200, 200, "VRChat.exe", Some(200), -15),
            Some(-6)
        );
        assert_eq!(
            should_elevate_thread("VRChat.exe", 200, 205, "UnityGfxDeviceW", Some(200), -15),
            Some(-6)
        );
        assert_eq!(
            should_elevate_thread("VRChat.exe", 200, 206, "dxvk-cs", Some(200), -15),
            Some(-6)
        );
        assert_eq!(
            should_elevate_thread("VRChat.exe", 200, 207, "Job.Worker 1", Some(200), -15),
            None
        );
    }
}
