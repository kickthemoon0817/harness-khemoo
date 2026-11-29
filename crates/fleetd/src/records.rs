//! Records: one sample of each resource at the metrics interval, kept for the current and the
//! previous UTC day, so at least the last 24 hours can be read back with `records`.
//!
//! Samples are appended as JSON lines to `<state_dir>/records/samples-<day>.jsonl`, one file a
//! day, each capped at [`MAX_DAY_FILE`]; older files are deleted. Lines are in time order, so a
//! read finds where `since` begins by bisecting the file.

use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use fleet_proto::{MAX_FRAME_LEN, ResourceSample, Response, ResponseBody};
use tokio::sync::watch;

use crate::config::Config;
use crate::inventory::Inventory;
use crate::jobs::Jobs;
use crate::leases::{Leases, nofollow};
use crate::{ensure_private_dir, stopped, unix_now};

const DAY: u64 = 86_400;
/// Far above a day of samples at a second's interval for a few resources.
const MAX_DAY_FILE: u64 = 256 << 20;
/// A sample line is a few hundred bytes; a longer one is not one fleetd wrote.
const MAX_LINE: u64 = 64 * 1024;

pub struct Records {
    cfg: Arc<Config>,
    dir: PathBuf,
}

impl Records {
    /// Records nothing, and creates nothing, without `[resources]`.
    pub fn new(cfg: Arc<Config>) -> Arc<Self> {
        Arc::new(Self {
            dir: cfg.state_dir.join("records"),
            cfg,
        })
    }

    pub fn enabled(&self) -> bool {
        !self.cfg.resources.is_empty()
    }

    /// Samples every resource at the metrics interval until shutdown.
    pub async fn run(
        self: Arc<Self>,
        inventory: Arc<Inventory>,
        leases: Arc<Leases>,
        jobs: Arc<Jobs>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        if !self.enabled() {
            return;
        }
        let mut tick = tokio::time::interval(self.cfg.metrics.sample_interval);
        loop {
            tokio::select! {
                () = stopped(&mut shutdown) => return,
                _ = tick.tick() => {
                    let this = Arc::clone(&self);
                    let (inventory, leases, jobs) =
                        (Arc::clone(&inventory), Arc::clone(&leases), Arc::clone(&jobs));
                    // The leases' lock can be held across a sync to disk.
                    let _ = tokio::task::spawn_blocking(move || {
                        let samples = this.sample(&inventory, &leases, &jobs);
                        if let Err(e) = this.append(&samples) {
                            tracing::warn!(error = %e, "could not write the resource records");
                        }
                    })
                    .await;
                }
            }
        }
    }

    fn sample(&self, inventory: &Inventory, leases: &Leases, jobs: &Jobs) -> Vec<ResourceSample> {
        let at = unix_now();
        let gpus = inventory.metrics().gpus;
        leases
            .occupancy()
            .into_iter()
            .zip(&self.cfg.resources)
            .map(|((resource, busy_slots, holders, job_keys), r)| {
                let card = r.gpu.and_then(|i| gpus.iter().find(|g| g.index == i));
                ResourceSample {
                    at,
                    resource,
                    busy_slots,
                    util_percent: card.and_then(|g| g.util_percent),
                    memory_used_bytes: card.and_then(|g| g.memory_used_bytes),
                    holders,
                    runners: jobs.runners_of(&job_keys),
                }
            })
            .collect()
    }

    fn append(&self, samples: &[ResourceSample]) -> io::Result<()> {
        let Some(at) = samples.first().map(|s| s.at) else {
            return Ok(());
        };
        ensure_private_dir(&self.dir)?;
        let day = at / DAY;
        self.forget_before(day.saturating_sub(1))?;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(nofollow())
            .open(self.day_file(day))?;
        if file.metadata()?.len() >= MAX_DAY_FILE {
            return Ok(());
        }
        let mut lines = Vec::new();
        for s in samples {
            serde_json::to_writer(&mut lines, s).map_err(io::Error::other)?;
            lines.push(b'\n');
        }
        file.write_all(&lines)
    }

    fn day_file(&self, day: u64) -> PathBuf {
        self.dir.join(format!("samples-{day}.jsonl"))
    }

    /// Deletes the day files before `day`.
    fn forget_before(&self, day: u64) -> io::Result<()> {
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let old = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| {
                    n.strip_prefix("samples-")?
                        .strip_suffix(".jsonl")?
                        .parse::<u64>()
                        .ok()
                })
                .is_some_and(|d| d < day);
            if old {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// The samples taken at `since` or later, in time order, as many as fit one frame. A reply
    /// ends only between two sampling times, so the next read, from the last time plus one,
    /// misses none.
    pub fn read(&self, since: u64) -> Vec<ResourceSample> {
        let now = unix_now();
        let empty = Response {
            id: u64::MAX,
            body: ResponseBody::Records {
                samples: Vec::new(),
            },
        };
        let mut used = serde_json::to_vec(&empty).map_or(0, |v| v.len());
        let mut out: Vec<ResourceSample> = Vec::new();
        let mut pending: Vec<ResourceSample> = Vec::new();
        let mut pending_len = 0;
        let first = (since / DAY).max((now / DAY).saturating_sub(1));
        for day in first..=now / DAY {
            let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nofollow())
                .open(self.day_file(day))
            else {
                continue;
            };
            let Ok(mut reader) = seek_since(file, since) else {
                continue;
            };
            let mut line = Vec::new();
            loop {
                line.clear();
                match (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let Ok(s) = serde_json::from_slice::<ResourceSample>(&line) else {
                    continue;
                };
                if s.at < since {
                    continue;
                }
                if pending.first().is_some_and(|p| p.at != s.at) {
                    if used + pending_len > MAX_FRAME_LEN {
                        return out;
                    }
                    used += pending_len;
                    out.append(&mut pending);
                    pending_len = 0;
                }
                pending_len += line.len() + 1;
                pending.push(s);
            }
        }
        if used + pending_len <= MAX_FRAME_LEN {
            out.append(&mut pending);
        }
        out
    }
}

/// A reader of `file` placed at a line no later than the first whose `at` is `since` or more:
/// lines are in time order, so the start is found by bisecting the file's bytes.
fn seek_since(mut file: std::fs::File, since: u64) -> io::Result<BufReader<std::fs::File>> {
    let (mut lo, mut hi) = (0u64, file.metadata()?.len());
    while hi - lo > MAX_LINE {
        let mid = lo + (hi - lo) / 2;
        file.seek(SeekFrom::Start(mid))?;
        let mut reader = BufReader::new(&mut file);
        let mut skip = Vec::new();
        let skipped = (&mut reader).take(MAX_LINE).read_until(b'\n', &mut skip)? as u64;
        let mut line = Vec::new();
        (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line)?;
        match serde_json::from_slice::<ResourceSample>(&line) {
            Ok(s) if s.at < since => lo = mid + skipped,
            _ => hi = mid,
        }
    }
    file.seek(SeekFrom::Start(lo))?;
    let mut reader = BufReader::new(file);
    if lo > 0 {
        let mut skip = Vec::new();
        (&mut reader).take(MAX_LINE).read_until(b'\n', &mut skip)?;
    }
    Ok(reader)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(at: u64, n: u32) -> ResourceSample {
        ResourceSample {
            at,
            resource: format!("r{n}").parse().unwrap(),
            busy_slots: n,
            util_percent: None,
            memory_used_bytes: None,
            holders: Vec::new(),
            runners: Vec::new(),
        }
    }

    #[test]
    fn bisecting_finds_the_first_line_at_since() {
        let dir = std::env::temp_dir().join(format!("fleetd-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path: &std::path::Path = &dir.join("f.jsonl");
        let mut text = Vec::new();
        for at in 0..20_000u64 {
            for n in 0..2 {
                serde_json::to_writer(&mut text, &sample(at, n)).unwrap();
                text.push(b'\n');
            }
        }
        std::fs::write(path, &text).unwrap();
        for since in [0, 1, 777, 15_000, 19_999, 25_000] {
            let mut reader = seek_since(std::fs::File::open(path).unwrap(), since).unwrap();
            let (mut first, mut before) = (None, 0);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                let s: ResourceSample = serde_json::from_str(&line).unwrap();
                if s.at >= since {
                    first = Some(s.at);
                    break;
                }
                before += line.len() as u64;
                line.clear();
            }
            assert!(before <= 2 * MAX_LINE, "read {before} bytes before {since}");
            assert_eq!(first, (since < 20_000).then_some(since));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
