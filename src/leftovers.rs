//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/leftovers.rs
// Version: 1.0.0
// Changed: 2026-12-24 08:55:00 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Commands that an agent started can outlive it, and could change files while the final
//   save is being made. The runner adopts them, and ends them before that save.
//   Linux only. Elsewhere this does nothing.
//------------------------------------------------------------------------------------/

use std::time::Duration;
use tokio::time::sleep;

/// From now on, a command whose parent has ended becomes a child of the runner.
pub fn adopt() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
}

/// Clears away adopted commands that have ended by themselves. `keep` are our own programs.
pub fn clear_ended(keep: &[Option<u32>]) {
    for pid in children(keep) {
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    }
}

/// Ends every command that the agent left running, and the commands those started.
pub async fn end_all(keep: &[Option<u32>]) {
    let mut found = false;
    for _ in 0..100 {
        clear_ended(keep);
        let left = children(keep);
        if left.is_empty() {
            if found {
                crate::log("ended commands that the agent had left running");
            }
            return;
        }
        for pid in left {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        found = true;
        sleep(Duration::from_millis(20)).await;
    }
    crate::log("some commands of the agent could not be ended before the final save");
}

fn children(keep: &[Option<u32>]) -> Vec<i32> {
    let me = std::process::id().to_string();
    let Ok(all) = std::fs::read_dir("/proc") else { return Vec::new() };
    all.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| !keep.contains(&Some(*pid)))
        .filter(|pid| {
            // "pid (name) state parent ...", and the name may hold spaces and brackets.
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit(')').next().and_then(|r| r.split_whitespace().nth(1)) == Some(&me))
        })
        .map(|pid| pid as i32)
        .collect()
}
