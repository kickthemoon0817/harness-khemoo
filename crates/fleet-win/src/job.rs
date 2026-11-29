//! A command and everything it starts, as one Job Object: Windows' process group. A process in
//! the job cannot leave it, every process it starts joins it, and closing the job's last handle
//! ends them all, so a command cannot outlive the [`Tree`] that holds it, nor the process that
//! holds the tree, however that process ends.

use std::io;
use std::os::windows::io::RawHandle;
use std::sync::{Mutex, MutexGuard, PoisonError};

use win32job::{ExtendedLimitInfo, Job};

/// One command's Job Object, ended once [`Tree::end`] is called or the tree is dropped.
pub struct Tree {
    leader: u32,
    job: Mutex<Option<Job>>,
}

impl Tree {
    /// Puts process `leader`, open as `handle`, in a new job that ends every process in it when
    /// closed. Anything `leader` started before it was put there is not in it, so a command must
    /// start nothing until then: fleetd starts each through its gate.
    pub fn adopt(handle: RawHandle, leader: u32) -> io::Result<Self> {
        let mut limits = ExtendedLimitInfo::new();
        limits.limit_kill_on_job_close();
        let job = Job::create_with_limit_info(&limits).map_err(io::Error::other)?;
        job.assign_process(handle as isize)
            .map_err(io::Error::other)?;
        Ok(Self {
            leader,
            job: Mutex::new(Some(job)),
        })
    }

    fn job(&self) -> MutexGuard<'_, Option<Job>> {
        self.job.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The process the job was made for.
    pub fn leader(&self) -> u32 {
        self.leader
    }

    /// Ends every process in the job at once, each with exit code 0. Windows has no TERM that
    /// every process can catch, so there is nothing gentler to send first.
    pub fn end(&self) {
        drop(self.job().take());
    }

    /// Whether any process of the job still runs; `false` once it was ended.
    pub fn alive(&self) -> bool {
        self.job().as_ref().is_some_and(|job| {
            // A list too long to read is a job that runs.
            job.query_process_id_list()
                .map_or(true, |pids| !pids.is_empty())
        })
    }

    /// The processes in the job now.
    pub fn members(&self) -> Vec<u32> {
        self.job()
            .as_ref()
            .and_then(|job| job.query_process_id_list().ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;

    use super::*;

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        for _ in 0..100 {
            if f() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn ending_the_job_ends_what_its_process_started() {
        // cmd starts the second ping a second in, once it is in the job, so that ping joins it.
        let mut child = std::process::Command::new("cmd.exe")
            .args([
                "/d",
                "/c",
                "ping -n 2 127.0.0.1 >NUL & ping -n 60 127.0.0.1 >NUL",
            ])
            .spawn()
            .unwrap();
        let tree = Tree::adopt(child.as_raw_handle(), child.id()).unwrap();
        until("ping to join", || tree.members().len() >= 2);
        let members = tree.members();
        assert!(members.contains(&child.id()));
        assert!(tree.alive());
        tree.end();
        assert!(!tree.alive());
        child.wait().unwrap();
        until("every member to end", || {
            members
                .iter()
                .all(|pid| crate::identity::start_time(*pid).is_none())
        });
    }

    #[test]
    fn dropping_the_tree_ends_the_job() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 60 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let tree = Tree::adopt(child.as_raw_handle(), child.id()).unwrap();
        drop(tree);
        // Ended long before ping's minute; Windows gives what a job ends exit code 0.
        until("the job's process to end", || {
            matches!(child.try_wait(), Ok(Some(_)))
        });
    }

    #[test]
    fn a_job_whose_processes_exited_is_not_alive() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 2 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let tree = Tree::adopt(child.as_raw_handle(), child.id()).unwrap();
        child.wait().unwrap();
        until("the job to empty", || !tree.alive());
        assert_eq!(tree.leader(), child.id());
    }
}
