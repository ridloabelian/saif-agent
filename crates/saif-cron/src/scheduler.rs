use crate::store::{CronError, CronJob, CronStore};
use chrono::{DateTime, Utc};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Best-effort liveness probe for the PID recorded in `.tick.lock`.
/// On Linux a missing `/proc/<pid>` (or a zombie entry) means the holder is gone; elsewhere we
/// cannot probe cheaply without extra deps, so only the mtime timeout reclaims the lock.
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if cfg!(target_os = "linux") {
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => s,
            Err(_) => return Path::new(&format!("/proc/{pid}")).exists(),
        };
        let zombie = stat
            .rfind(')')
            .and_then(|i| stat.get(i + 2..))
            .and_then(|s| s.chars().next())
            .is_some_and(|c| c == 'Z' || c == 'X');
        return !zombie;
    }
    true
}

#[derive(Debug, Clone)]
pub struct TickOutcome {
    pub due_jobs: Vec<CronJob>,
    pub skipped_due_to_lock: bool,
}

/// Per-home scheduler with exclusive `.tick.lock` file guard and 600s inactivity timeout policy.
pub struct CronScheduler {
    store: CronStore,
    inactivity_timeout: Duration,
}

impl CronScheduler {
    pub fn new(store: CronStore, inactivity_timeout_secs: u64) -> Self {
        Self {
            store,
            inactivity_timeout: Duration::from_secs(inactivity_timeout_secs),
        }
    }

    pub fn inactivity_timeout(&self) -> Duration {
        self.inactivity_timeout
    }

    fn tick_lock_path(&self) -> PathBuf {
        self.store.cron_dir().join(".tick.lock")
    }

    /// Collect due jobs atomically under a per-home `.tick.lock` file, advancing `next_run_at`
    /// before returning them for dispatch.
    pub fn tick_due_jobs(&self) -> Result<TickOutcome, CronError> {
        fs::create_dir_all(self.store.cron_dir())?;
        let lock_path = self.tick_lock_path();
        let mut lock_file = match Self::try_create_lock(&lock_path) {
            Some(f) => f,
            None => {
                if !self.lock_is_stale(&lock_path) {
                    return Ok(Self::skipped());
                }
                let _ = fs::remove_file(&lock_path);
                match Self::try_create_lock(&lock_path) {
                    Some(f) => f,
                    None => return Ok(Self::skipped()),
                }
            }
        };
        let _ = writeln!(lock_file, "{}", std::process::id());
        let res = self.collect_and_advance();
        let _ = fs::remove_file(&lock_path);
        res
    }

    fn skipped() -> TickOutcome {
        TickOutcome {
            due_jobs: Vec::new(),
            skipped_due_to_lock: true,
        }
    }

    fn try_create_lock(lock_path: &Path) -> Option<fs::File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
            .ok()
    }

    /// A `.tick.lock` is stale when its mtime exceeds the inactivity timeout or (on Linux) the
    /// PID recorded inside it no longer exists, e.g. after a crash mid-tick.
    fn lock_is_stale(&self, lock_path: &Path) -> bool {
        let Ok(meta) = fs::metadata(lock_path) else {
            // Vanished between attempts: safe to retry once.
            return true;
        };
        let too_old = meta
            .modified()
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .is_some_and(|age| age > self.inactivity_timeout);
        if too_old {
            return true;
        }
        let recorded_pid = fs::read_to_string(lock_path)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok());
        match recorded_pid {
            Some(pid) => !pid_is_alive(pid),
            None => false,
        }
    }

    fn collect_and_advance(&self) -> Result<TickOutcome, CronError> {
        let now = Utc::now();
        let jobs = self.store.load_jobs()?;
        let mut due = Vec::new();
        for job in jobs {
            if !job.enabled {
                continue;
            }
            let Some(next_str) = job.next_run_at.as_deref() else {
                continue;
            };
            let Ok(next_dt) = DateTime::parse_from_rfc3339(next_str) else {
                continue;
            };
            if next_dt.with_timezone(&Utc) <= now {
                if let Some(advanced) = self.store.advance_before_dispatch(&job.id)? {
                    due.push(advanced);
                }
            }
        }
        Ok(TickOutcome {
            due_jobs: due,
            skipped_due_to_lock: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn scheduler(tmp: &TempDir, timeout_secs: u64) -> CronScheduler {
        CronScheduler::new(CronStore::new(tmp.path().join("cron")), timeout_secs)
    }

    #[test]
    fn live_fresh_lock_is_respected() {
        let tmp = TempDir::new().unwrap();
        let sched = scheduler(&tmp, 600);
        fs::create_dir_all(tmp.path().join("cron")).unwrap();
        fs::write(
            tmp.path().join("cron/.tick.lock"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        let out = sched.tick_due_jobs().unwrap();
        assert!(out.skipped_due_to_lock);
        assert!(tmp.path().join("cron/.tick.lock").exists());
    }

    #[test]
    fn lock_older_than_inactivity_timeout_is_reclaimed() {
        let tmp = TempDir::new().unwrap();
        let sched = scheduler(&tmp, 0);
        fs::create_dir_all(tmp.path().join("cron")).unwrap();
        fs::write(
            tmp.path().join("cron/.tick.lock"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let out = sched.tick_due_jobs().unwrap();
        assert!(!out.skipped_due_to_lock);
        assert!(!tmp.path().join("cron/.tick.lock").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lock_held_by_dead_pid_is_reclaimed() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        assert!(!pid_is_alive(dead_pid));

        let tmp = TempDir::new().unwrap();
        let sched = scheduler(&tmp, 600);
        fs::create_dir_all(tmp.path().join("cron")).unwrap();
        fs::write(tmp.path().join("cron/.tick.lock"), format!("{dead_pid}\n")).unwrap();
        let out = sched.tick_due_jobs().unwrap();
        assert!(!out.skipped_due_to_lock);
    }
}
