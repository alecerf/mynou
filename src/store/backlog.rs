//! Exact scheduled job backlog, independent of bounded wait-list promotion.
use super::{Result, Store, layout::*, ops};
use crate::{
    inventory::{
        Change,
        backlog::{self, Due},
    },
    json::Value,
};

pub(super) fn completed(at: u64) -> Change {
    Change::PutInline(JOB_LAST_PASS_KEY, at.to_be_bytes().to_vec())
}

fn report(at: u64, due: Due, last: Option<u64>) -> Value {
    let mut value = backlog::report("job_claim_scan", at, due, last);
    value.insert(
        "freshness_checkpoint_secs",
        super::CLAIM_CHECKPOINT_SECS.to_string(),
    );
    value
}

impl Store {
    /// One time range, a second only while jobs due at once are due, and two
    /// metadata lookups. No job/history payloads, queue promotion or writes
    /// are permitted on this status path.
    pub(crate) fn job_backlog(&mut self, at: u64) -> Result<Value> {
        self.read(report(at, Due::default(), None), |db| {
            if db.0.get(&FORMAT_KEY)?.as_deref() != Some(FORMAT) {
                return Err("Job backlog index requires writable preparation".into());
            }
            // A job that may run at once wakes at zero: it is due, but since
            // when is not recorded, so it is counted apart and has no age.
            let due = backlog::due(db.0, T_JOB_DUE, Some(at))?;
            let last =
                db.0.get(&JOB_LAST_PASS_KEY)?
                    .map(|bytes| ops::array(&bytes).map(u64::from_be_bytes))
                    .transpose()?;
            Ok(report(at, due, last))
        })
    }
}
