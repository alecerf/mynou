//! Independent seed admission over the existing priority/FIFO catalog. No
//! payload or persistent format changes. Scan at most one listing page per
//! scheduling turn; publish a complete replacement set atomically.
use super::{AdmissionGate, BTreeSet, Job, Mutex, Result, index, may_owe_swarm};
use std::sync::{
    Arc, RwLock, RwLockReadGuard,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

pub(super) struct SeedQueue {
    limit: AtomicUsize,
    /// `selected` is the set the limit applies. A change from no limit to
    /// one clears it until the next complete scan: meanwhile every seed keeps
    /// seeding, and the new limit queues seeds once it knows which ones go on.
    published: AtomicBool,
    selected: RwLock<BTreeSet<String>>,
}

#[derive(Default)]
pub(super) struct SeedScan {
    after: Option<String>,
    selected: BTreeSet<String>,
}

impl SeedQueue {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit: AtomicUsize::new(limit),
            // At start nothing seeds before the first scan chose.
            published: AtomicBool::new(true),
            selected: RwLock::new(BTreeSet::new()),
        }
    }

    fn limit(&self) -> usize {
        self.limit.load(Ordering::Acquire)
    }

    /// No limit applies, or none is known yet.
    fn open(&self) -> bool {
        self.limit() == 0 || !self.published.load(Ordering::Acquire)
    }

    /// Seeds at most `limit` transfers from the next complete scan on; the
    /// manager starts that scan again. Zero removes the limit at once.
    pub(super) fn set_limit(&self, limit: usize) {
        let Ok(mut selected) = self.selected.write() else {
            return;
        };
        let previous = self.limit.swap(limit, Ordering::AcqRel);
        if limit == 0 || previous == 0 {
            // From no limit, the current seeds keep seeding until the scan
            // chose which ones go on.
            self.published.store(false, Ordering::Release);
            selected.clear();
        }
    }

    pub(super) fn allowed(&self, id: &str) -> bool {
        self.open() || self.chosen(id)
    }

    /// Chosen by the last complete scan under the limit in force.
    fn chosen(&self, id: &str) -> bool {
        self.selected.read().is_ok_and(|set| set.contains(id))
    }

    pub(super) fn waiting(&self, seed: bool, job: &Job) -> bool {
        seed && (job.status.ready || job.needs_rehash) && !self.allowed(&job.status.id)
    }

    /// A replacement cannot admit a new seed while an old seed still writes a
    /// payload block. Callers must release this before acquiring the job table.
    pub(super) fn permit(&self, id: &str) -> Result<Option<RwLockReadGuard<'_, BTreeSet<String>>>> {
        if self.open() {
            return Ok(None);
        }
        let selected = self
            .selected
            .read()
            .map_err(|_| "Seed queue lock is poisoned")?;
        if !selected.contains(id) {
            return Err("Torrent is waiting in the seed queue".into());
        }
        Ok(Some(selected))
    }

    pub(super) fn advance(
        &self,
        index: &Arc<Mutex<index::TransferIndex>>,
        scan: &mut SeedScan,
        admission: Option<&AdmissionGate>,
    ) -> Result<()> {
        let limit = self.limit();
        if limit == 0 {
            return Ok(());
        }
        let mut index = index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?;
        let (ids, next, _, _) = index.page(scan.after.as_deref(), 200)?;
        for id in ids {
            let record = index.get(&id)?.ok_or("Missing seed queue record")?;
            // Keep an admitted seed's slot while its persisted payload is
            // being reverified. This does not grant upload authority: serving
            // still requires live readiness and all existing proof fences.
            if (record.status.ready || self.chosen(&id))
                && !record.paused
                && !record.failed
                && !record.control.user_paused
                && !record.control.seed_limited
                // Retain prior admission through transient journal contention;
                // persistent pause/failure and upload proof checks still fence it.
                // A transfer that may owe its swarm seeds whatever its requests
                // say: it competes for a slot like any other seed.
                && (self.chosen(&id)
                    || may_owe_swarm(&record)
                    || admission.is_none_or(|gate| gate(&id).unwrap_or(false)))
            {
                scan.selected.insert(id);
                if scan.selected.len() >= limit {
                    break;
                }
            }
        }
        scan.after = next;
        if scan.selected.len() >= limit || scan.after.is_none() {
            let mut selected = self
                .selected
                .write()
                .map_err(|_| "Seed queue lock is poisoned")?;
            // A limit changed during the scan: the manager scans again.
            if self.limit() == limit {
                *selected = std::mem::take(&mut scan.selected);
                self.published.store(true, Ordering::Release);
            }
            scan.selected.clear();
            scan.after = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_seeding_needs_no_admission_set() {
        let queue = SeedQueue::new(0);
        assert!(queue.allowed("any retained identity"));
        assert!(queue.permit("any retained identity").unwrap().is_none());
    }

    #[test]
    fn queued_seed_cannot_upload_and_replacement_waits_for_payload_write() {
        let queue = SeedQueue::new(1);
        queue.selected.write().unwrap().insert("first".into());
        assert!(queue.permit("second").is_err());
        let permit = queue.permit("first").unwrap();
        assert!(queue.selected.try_write().is_err());
        drop(permit);
        *queue.selected.write().unwrap() = BTreeSet::from(["second".into()]);
        assert!(queue.permit("first").is_err());
        assert!(queue.permit("second").is_ok());
    }

    #[test]
    fn a_new_limit_applies_from_the_next_complete_scan() {
        let queue = SeedQueue::new(1);
        queue.selected.write().unwrap().insert("first".into());
        assert!(!queue.allowed("second"));
        // Another limit keeps the chosen seeds until a scan chose again.
        queue.set_limit(2);
        assert!(queue.allowed("first") && !queue.allowed("second"));
        // No limit lets every seed go on at once.
        queue.set_limit(0);
        assert!(queue.allowed("second"));
        assert!(queue.permit("second").unwrap().is_none());
        // From no limit, every seed goes on until a scan chose.
        queue.set_limit(1);
        assert!(queue.allowed("second"));
        assert!(queue.permit("second").unwrap().is_none());
        assert!(queue.selected.read().unwrap().is_empty());
    }
}
