//! Background disk tiers (spec §5.4 step 10): the daemon commits a snapshot once its hot tier is
//! in place, then compresses the hot file into the disk tier on a low-priority thread.
//!
//! One job per snapshot. `snapshots rm` cancels that snapshot's job and `prune` and shutdown
//! cancel them all — each waits for the job to stop (within one read), and a cancelled job leaves
//! no chunk file behind. The manifest still says `pending`, so the next start (or the end of a
//! prune) resumes it.

use crate::snapshots;
use crate::store::Store;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

#[derive(Debug)]
struct Job {
    generation: u64,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// The running disk-tier jobs.
#[derive(Debug)]
pub struct DiskJobs {
    store: Store,
    jobs: Mutex<BTreeMap<String, Job>>,
    next: AtomicU64,
    /// Lower the job threads' CPU priority (`nice 10`).
    nice: bool,
}

impl DiskJobs {
    pub fn new(store: Store, nice: bool) -> Arc<DiskJobs> {
        Arc::new(DiskJobs {
            store,
            jobs: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(0),
            nice,
        })
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Job>> {
        self.jobs.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Starts snapshot `id`'s disk tier, unless it is already being written.
    pub fn start(self: &Arc<Self>, id: &str) {
        let mut g = self.lock();
        if g.contains_key(id) {
            return;
        }
        let generation = self.next.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        let (me, owned, flag) = (self.clone(), id.to_owned(), cancel.clone());
        let handle = std::thread::Builder::new()
            .name(format!("disk-{}", crate::store::op_suffix(id)))
            .spawn(move || me.run(&owned, &flag, generation));
        match handle {
            Ok(h) => {
                g.insert(
                    id.to_owned(),
                    Job {
                        generation,
                        cancel,
                        handle: Some(h),
                    },
                );
            }
            Err(e) => crate::logln!("propel serve: {id}: disk tier not started: {e}"),
        }
    }

    fn run(&self, id: &str, cancel: &AtomicBool, generation: u64) {
        if self.nice {
            lower_priority();
        }
        match snapshots::finish_disk_tier(&self.store, id, cancel) {
            Ok(r) => crate::logln!(
                "propel serve: {id}: disk tier written ({} bytes, {:.0} ms)",
                r.bytes,
                r.ms
            ),
            Err(_) if cancel.load(Ordering::SeqCst) => {}
            Err(e) => crate::logln!("propel serve: {id}: disk tier failed: {e}"),
        }
        let mut g = self.lock();
        if g.get(id).is_some_and(|j| j.generation == generation) {
            g.remove(id);
        }
    }

    /// Stops snapshot `id`'s job, if any, and waits for it.
    pub fn cancel(&self, id: &str) {
        let job = self.lock().remove(id);
        if let Some(j) = job {
            Self::stop(j);
        }
    }

    /// Stops every job and waits for them; returns the snapshots they were writing.
    pub fn cancel_all(&self) -> Vec<String> {
        let jobs = std::mem::take(&mut *self.lock());
        let ids = jobs.keys().cloned().collect();
        for (_, j) in jobs {
            Self::stop(j);
        }
        ids
    }

    fn stop(mut j: Job) {
        j.cancel.store(true, Ordering::SeqCst);
        if let Some(h) = j.handle.take() {
            let _ = h.join();
        }
    }

    /// Jobs running now.
    pub fn pending(&self) -> u32 {
        u32::try_from(self.lock().len()).unwrap_or(u32::MAX)
    }

    /// Starts a job for every snapshot whose disk tier is pending and whose hot file is there
    /// (a previous daemon's, or one a prune paused). Returns how many started.
    pub fn resume(self: &Arc<Self>) -> u32 {
        let mut n = 0;
        for m in snapshots::list(&self.store)
            .unwrap_or_default()
            .into_iter()
            .filter_map(snapshots::Entry::ok)
        {
            if snapshots::disk_pending(&m) && snapshots::hot_state(&m) == snapshots::HotState::Present {
                self.start(&m.id);
                n += 1;
            }
        }
        n
    }

    /// Waits for every job to finish on its own (tests).
    #[cfg(test)]
    pub fn wait(&self) {
        while self.pending() > 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// `nice 10` for the calling thread (Linux: a thread is its own task; elsewhere nothing, as
/// `setpriority` would renice the whole process).
fn lower_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: setpriority on the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

#[cfg(test)]
mod tests;
