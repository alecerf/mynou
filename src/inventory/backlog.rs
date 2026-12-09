//! Private scheduler indexes. Callers reserve tables 240..245 and update
//! membership in the same transaction as their authoritative records.
use super::{Change, Index, Key, Query};
use crate::{Result, json::Value};

const DUE: u8 = 240;
const MEMBER: u8 = 241;
/// Held members of unknown age, which only removed upgrades wrote.
const RETIRED_UNKNOWN: u8 = 245;
const FORMAT: Key = key(242);
const LAST: Key = key(244);
const VERSION: &[u8] = b"mynou-backlog/1";
pub(crate) const CHECKPOINT_SECS: u64 = 60;

const fn key(table: u8) -> Key {
    let mut key = [0; 64];
    key[0] = table;
    key
}
fn member(id: &Key) -> Key {
    let mut key = key(MEMBER);
    key[1..33].copy_from_slice(&crate::crypto::sha256(id));
    key
}
fn due_key(member: &Key, at: u64) -> Key {
    let mut key = key(DUE);
    key[1..9].copy_from_slice(&at.to_be_bytes());
    key[9..41].copy_from_slice(&member[1..33]);
    key
}
fn number(bytes: Vec<u8>) -> Result<u64> {
    Ok(u64::from_be_bytes(
        bytes
            .as_slice()
            .try_into()
            .map_err(|_| "Invalid backlog timestamp")?,
    ))
}

/// Keeps membership in the same transaction as the record it describes, and
/// preserves the age while work stays pending. Re-entry starts a new wait.
pub(crate) fn maintain(
    index: &mut Index,
    changes: &mut Vec<Change>,
    id: &Key,
    pending: bool,
    at: u64,
) -> Result<()> {
    match index.get(&FORMAT)?.as_deref() {
        Some(VERSION) => {}
        None => return Err("Backlog index is not prepared".into()),
        _ => return Err("Unsupported backlog index format".into()),
    }
    let member = member(id);
    let previous = index.get(&member)?.map(number).transpose()?;
    match (previous, pending) {
        (None, true) => {
            changes.push(Change::PutInline(member, at.to_be_bytes().to_vec()));
            changes.push(Change::PutInline(due_key(&member, at), Vec::new()));
        }
        (Some(at), false) => {
            changes.push(Change::Delete(member));
            changes.push(Change::Delete(due_key(&member, at)));
        }
        _ => {}
    }
    Ok(())
}

/// The marker did not change when upgrades went away, so an index one of
/// them prepared is told apart by the members of unknown age it left.
/// Read-only opens skip `prepare`, so their stores call this when opening.
pub(crate) fn current(index: &mut Index) -> Result<()> {
    let unknown = index.range_summary(key(RETIRED_UNKNOWN), Some(key(RETIRED_UNKNOWN + 1)))?;
    if unknown.count != 0 {
        return Err(
            "Backlog index is from an older Mynou that this version cannot read; \
             move the data folder aside to start over"
                .into(),
        );
    }
    Ok(())
}

/// Marks an index that holds no record of `start..end` yet as maintaining
/// its backlog; an index with records must already maintain it.
pub(crate) fn prepare(index: &mut Index, start: Key, end: Key) -> Result<()> {
    match index.get(&FORMAT)?.as_deref() {
        // The marker did not change when upgrades went away, so an index one
        // of them prepared is told apart by the members it left.
        Some(VERSION) => current(index),
        Some(_) => Err("Unsupported backlog index format".into()),
        None => {
            let page = index.page(&Query {
                start,
                end: Some(end),
                limit: 1,
                ..Query::default()
            })?;
            if !page.entries.is_empty() {
                return Err("Backlog index is missing from a store with records".into());
            }
            index.commit(vec![Change::PutInline(FORMAT, VERSION.to_vec())])?;
            Ok(())
        }
    }
}

/// Persist only successful bounded scheduler passes, at most once a minute.
/// Errors and shutdown must be checked by the caller before invoking this.
pub(crate) fn finish(index: &mut Index, at: u64) -> Result<()> {
    let last = last(index)?;
    if last.is_none_or(|last| at < last || at.saturating_sub(last) >= CHECKPOINT_SECS) {
        index.commit(vec![Change::PutInline(LAST, at.to_be_bytes().to_vec())])?;
    }
    Ok(())
}
pub(crate) fn last(index: &mut Index) -> Result<Option<u64>> {
    index.get(&LAST)?.map(number).transpose()
}

/// The work a unit has due: how much, how much of it has no due time, and
/// the oldest due time known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Due {
    pub(crate) count: u64,
    /// Work due at once, whose due time is zero: since when it waits is not
    /// recorded, so it has no age.
    pub(crate) unknown: u64,
    pub(crate) oldest: Option<u64>,
}

impl Due {
    /// Adds `due`, `unknown_due_times`, `oldest_due_at` and
    /// `oldest_due_age_secs`. While some work has no due time, the oldest is
    /// not known: both are null, never an age counted from the epoch.
    pub(crate) fn insert(&self, value: &mut Value, at: u64) {
        let number = |v: Option<u64>| v.map_or(Value::Null, |v| v.to_string().into());
        let oldest = self.oldest.filter(|_| self.unknown == 0);
        value.insert("due", self.count.to_string());
        value.insert("unknown_due_times", self.unknown.to_string());
        value.insert("oldest_due_at", number(oldest));
        value.insert(
            "oldest_due_age_secs",
            number(oldest.map(|time| at.saturating_sub(time))),
        );
    }
}

fn time_key(table: u8, time: u64) -> Key {
    let mut key = key(table);
    key[1..9].copy_from_slice(&time.to_be_bytes());
    key
}
fn time(key: &Key) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&key[1..9]);
    u64::from_be_bytes(bytes)
}

/// The work of `table` due by `until`, or all of it, where each key holds its
/// due time big-endian after the table byte. A due time of zero means "at
/// once", with no time recorded. One range summary, and a second one only
/// when such work is due, to find the oldest time that is known.
pub(crate) fn due(index: &mut Index, table: u8, until: Option<u64>) -> Result<Due> {
    let end = match until.and_then(|until| until.checked_add(1)) {
        Some(after) => Some(time_key(table, after)),
        None => table.checked_add(1).map(key),
    };
    let all = index.range_summary(key(table), end)?;
    let first = all.first.as_ref().map(time);
    if first != Some(0) {
        return Ok(Due {
            count: all.count,
            unknown: 0,
            oldest: first,
        });
    }
    let known = index.range_summary(time_key(table, 1), end)?;
    Ok(Due {
        count: all.count,
        unknown: all.count.saturating_sub(known.count),
        oldest: known.first.as_ref().map(time),
    })
}

/// The first due time of `table` from `from` on, up to `until` included when
/// it is given, where each key holds its due time as [`due`] reads it. One
/// range summary, whose first key holds it; no record is read.
pub(crate) fn first_due(
    index: &mut Index,
    table: u8,
    from: u64,
    until: Option<u64>,
) -> Result<Option<u64>> {
    let start = time_key(table, from);
    let end = match until.and_then(|until| until.checked_add(1)) {
        Some(after) => Some(time_key(table, after)),
        None => table.checked_add(1).map(key),
    };
    if until.is_some_and(|until| until < from) || end.is_some_and(|end| end <= start) {
        return Ok(None);
    }
    Ok(index.range_summary(start, end)?.first.as_ref().map(time))
}

pub(crate) fn report(unit: &str, at: u64, due: Due, last: Option<u64>) -> Value {
    let number = |v: Option<u64>| v.map_or(Value::Null, |v| v.to_string().into());
    let mut value = Value::object();
    value.insert("state", "ready");
    value.insert("unit", unit);
    due.insert(&mut value, at);
    value.insert("last_completed_pass_at", number(last));
    value.insert("freshness_checkpoint_secs", CHECKPOINT_SECS.to_string());
    value
}
pub(crate) fn read(index: &mut Index, unit: &str, at: u64) -> Result<Value> {
    if index.get(&FORMAT)?.as_deref() != Some(VERSION) {
        return Err("Backlog requires writable preparation".into());
    }
    // These queues have no retry timer: every member is scheduled now,
    // including observations made before a wall-clock rollback.
    let mut due = due(index, DUE, None)?;
    due.oldest = due.oldest.map(|oldest| oldest.min(at));
    Ok(report(unit, at, due, last(index)?))
}

/// Adds to each unit how long ago its last pass completed. That says whether
/// its scan is late, beside `freshness_checkpoint_secs` where the unit has
/// one; the oldest due age says how long work has waited, which can be long
/// for work that stays due while it is served.
pub(crate) fn pass_ages(inventory: &mut Value, at: u64) {
    let Value::Object(units) = inventory else {
        return;
    };
    for unit in units.values_mut() {
        let Some(last) = unit.get("last_completed_pass_at") else {
            continue;
        };
        let age = last
            .as_str()
            .and_then(|last| last.parse::<u64>().ok())
            .map_or(Value::Null, |last| {
                at.saturating_sub(last).to_string().into()
            });
        unit.insert("last_completed_pass_age_secs", age);
    }
}

/// How many checkpoints a unit's last completed pass may fall behind, while
/// work is due, before the unit is stalled. A unit that keeps up records a
/// pass at most once a checkpoint, so its last pass is up to a checkpoint old,
/// plus the wait between two passes and one slow pass. Ten leave room for
/// that, and still tell a unit that stopped within minutes.
const STALLED_CHECKPOINTS: u64 = 10;
/// The least time that counts as stalled, so that with a short checkpoint
/// one slow pass, or a store that a long operation holds, is no stall.
const STALLED_FLOOR_SECS: u64 = 300;

/// How long a unit with work due may go without completing a pass before it
/// is stalled, for passes recorded every `checkpoint` seconds at most.
pub(crate) fn stalled_after(checkpoint: u64) -> u64 {
    checkpoint
        .saturating_mul(STALLED_CHECKPOINTS)
        .max(STALLED_FLOOR_SECS)
}

/// A whole number of a unit, which status gives as text.
fn whole(unit: &Value, field: &str) -> Option<u64> {
    unit.get(field)?.as_str()?.parse().ok()
}

/// For a unit whose passes can be `every` seconds apart when nothing can be
/// served, longer than its checkpoint: it is stalled only after ten of them.
pub(crate) fn passes_every(unit: &mut Value, every: u64) {
    if let Some(checkpoint) = whole(unit, "freshness_checkpoint_secs") {
        let after = stalled_after(checkpoint.max(every));
        unit.insert("stalled_after_secs", after.to_string());
    }
}

/// Gives each ready unit with a freshness checkpoint `stalled_after_secs`,
/// and makes it `stalled`, with a `reason`, when work is due and no pass has
/// completed for longer: since its last completed pass or, when none ever
/// completed, since its oldest due time. `cause` gives, by unit name, what
/// holds it when that is known at no cost. A unit with nothing due, without
/// a checkpoint, or that is off, busy or unavailable keeps its state.
pub(crate) fn stalls(inventory: &mut Value, at: u64, cause: impl Fn(&str) -> Option<String>) {
    let Value::Object(units) = inventory else {
        return;
    };
    for (name, unit) in units.iter_mut() {
        if unit.get("state").and_then(Value::as_str) != Some("ready") {
            continue;
        }
        let Some(checkpoint) = whole(unit, "freshness_checkpoint_secs") else {
            continue;
        };
        let after = whole(unit, "stalled_after_secs").unwrap_or_else(|| stalled_after(checkpoint));
        unit.insert("stalled_after_secs", after.to_string());
        let due = whole(unit, "due").unwrap_or(0);
        let last = whole(unit, "last_completed_pass_at");
        // Without any pass, work that has waited longer is late too. Work
        // due at once has no age, so it tells nothing here.
        let waited = match last {
            Some(last) => Some(at.saturating_sub(last)),
            None => whole(unit, "oldest_due_age_secs"),
        };
        let Some(waited) = waited.filter(|&waited| due > 0 && waited > after) else {
            continue;
        };
        let are = if due == 1 { "is" } else { "are" };
        let late = if last.is_some() {
            format!("No pass completed in {waited} s while {due} {are} due")
        } else {
            format!("No pass ever completed while {due} {are} due, for {waited} s")
        };
        unit.insert("state", "stalled");
        unit.insert(
            "reason",
            match cause(name.as_str()) {
                Some(cause) => format!("{late}: {cause}"),
                None => late,
            },
        );
    }
}

pub(crate) fn unavailable() -> Value {
    let mut value = super::report("unavailable", None);
    value.insert(
        "error",
        "Backlog unavailable; restart with write access to prepare indexes or recover storage",
    );
    value
}
pub(crate) fn inactive(state: &str, unit: &str, last: Option<u64>) -> Value {
    let mut value = report(unit, 0, Due::default(), last);
    value.insert("state", state);
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::Fault;
    use std::{fs, path::PathBuf};

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let suffix: String = crate::crypto::random_bytes::<8>()
                .unwrap()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            Self(std::env::temp_dir().join(format!("mynou-backlog-{suffix}")))
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn id(n: u64) -> Key {
        let mut key = key(1);
        key[1..9].copy_from_slice(&n.to_be_bytes());
        key
    }
    /// 421 records, each pending since its number.
    fn fixture() -> (Directory, Index) {
        let directory = Directory::new();
        let mut index = Index::create(&directory.0).unwrap();
        prepare(&mut index, key(1), key(2)).unwrap();
        let mut changes = Vec::new();
        for n in 0..421 {
            changes.push(Change::PutInline(id(n), vec![1]));
            maintain(&mut index, &mut changes, &id(n), true, n).unwrap();
        }
        index.commit(changes).unwrap();
        (directory, index)
    }

    #[test]
    fn pass_ages_follow_the_last_completed_pass() {
        let mut inventory = Value::object();
        let due = Due {
            count: 4,
            unknown: 0,
            oldest: Some(100),
        };
        let transfers = report("transfer_queue_scan", 2_200, due, Some(2_150));
        inventory.insert("transfers", transfers);
        inventory.insert("irc", inactive("disabled", "irc_routing_scan", None));
        inventory.insert("jobs", crate::inventory::report("busy", None));
        pass_ages(&mut inventory, 2_200);
        let age = |unit: &str| {
            let unit = inventory.get(unit).unwrap();
            unit.get("last_completed_pass_age_secs").cloned()
        };
        // Work due for long, from a scan that completed a pass a minute ago.
        let transfers = inventory.get("transfers").unwrap();
        let due = transfers.get("oldest_due_age_secs").cloned();
        assert_eq!(due, Some(Value::from("2100")));
        assert_eq!(age("transfers"), Some(Value::from("50")));
        // A pass never completed has no age; a busy unit has no pass to age.
        assert_eq!(age("irc"), Some(Value::Null));
        assert_eq!(age("jobs"), None);
    }

    #[test]
    fn a_due_time_of_zero_has_no_epoch_age() {
        let directory = Directory::new();
        let mut index = Index::create(&directory.0).unwrap();
        prepare(&mut index, key(1), key(2)).unwrap();
        let mut changes = Vec::new();
        for (n, at) in [(1, 0), (2, 0), (3, 50), (4, 200)] {
            changes.push(Change::PutInline(id(n), vec![1]));
            maintain(&mut index, &mut changes, &id(n), true, at).unwrap();
        }
        index.commit(changes).unwrap();
        let at = 1_796_622_515;
        let due = super::due(&mut index, DUE, Some(100)).unwrap();
        let expected = Due {
            count: 3,
            unknown: 2,
            oldest: Some(50),
        };
        assert_eq!(due, expected);
        let value = report("fixture", at, due, None);
        assert_eq!(value.get("due"), Some(&Value::from("3")));
        assert_eq!(value.get("unknown_due_times"), Some(&Value::from("2")));
        assert_eq!(value.get("oldest_due_at"), Some(&Value::Null));
        assert_eq!(value.get("oldest_due_age_secs"), Some(&Value::Null));
        // Only work due at once: nothing known, nothing aged.
        let due = super::due(&mut index, DUE, Some(0)).unwrap();
        let expected = Due {
            count: 2,
            unknown: 2,
            oldest: None,
        };
        assert_eq!(due, expected);
        // Once it is served, the oldest known time has its age again.
        let mut changes = Vec::new();
        for n in [1, 2] {
            maintain(&mut index, &mut changes, &id(n), false, 300).unwrap();
        }
        index.commit(changes).unwrap();
        let due = super::due(&mut index, DUE, Some(100)).unwrap();
        let value = report("fixture", 100, due, None);
        assert_eq!(value.get("unknown_due_times"), Some(&Value::from("0")));
        assert_eq!(value.get("oldest_due_at"), Some(&Value::from("50")));
        assert_eq!(value.get("oldest_due_age_secs"), Some(&Value::from("50")));
        let due = super::due(&mut index, DUE, None).unwrap();
        assert_eq!(due.count, 2);
    }

    #[test]
    fn the_first_due_time_of_a_window_comes_from_one_summary() {
        let directory = Directory::new();
        let mut index = Index::create(&directory.0).unwrap();
        prepare(&mut index, key(1), key(2)).unwrap();
        let mut changes = Vec::new();
        for (n, at) in [(1, 0), (2, 50), (3, 200), (4, u64::MAX)] {
            changes.push(Change::PutInline(id(n), vec![1]));
            maintain(&mut index, &mut changes, &id(n), true, at).unwrap();
        }
        index.commit(changes).unwrap();
        let mut first = |from, until| first_due(&mut index, DUE, from, until).unwrap();
        assert_eq!(first(0, None), Some(0));
        assert_eq!(first(1, None), Some(50));
        assert_eq!(first(51, None), Some(200));
        assert_eq!(first(201, None), Some(u64::MAX));
        assert_eq!(first(51, Some(199)), None);
        assert_eq!(first(51, Some(200)), Some(200));
        assert_eq!(first(201, Some(u64::MAX)), Some(u64::MAX));
        // An empty window, and one that ends before it starts.
        assert_eq!(first(201, Some(300)), None);
        assert_eq!(first(300, Some(100)), None);
        // Another table holds nothing of these.
        assert_eq!(
            first_due(&mut index, RETIRED_UNKNOWN, 0, None).unwrap(),
            None
        );
    }

    /// The jobs unit as status saw it: twenty jobs due at once, and no claim
    /// pass completed for six hours.
    fn stalled_jobs(at: u64, count: u64) -> Value {
        let due = Due {
            count,
            unknown: count,
            oldest: None,
        };
        report("job_claim_scan", at, due, Some(at - 21_351))
    }

    fn state(inventory: &Value, unit: &str) -> Option<String> {
        let unit = inventory.get(unit)?;
        Some(unit.get("state")?.as_str()?.to_owned())
    }

    #[test]
    fn a_pass_that_stopped_with_work_due_is_stalled() {
        let at = 1_796_622_515;
        let mut inventory = Value::object();
        inventory.insert("jobs", stalled_jobs(at, 20));
        let late = report("feed_source_pass", at, Due::default(), Some(at - 900));
        inventory.insert("feeds", late);
        stalls(&mut inventory, at, |unit| {
            (unit == "jobs").then(|| "the native client is opening".to_owned())
        });
        let jobs = inventory.get("jobs").unwrap();
        assert_eq!(state(&inventory, "jobs").as_deref(), Some("stalled"));
        assert_eq!(jobs.get("stalled_after_secs"), Some(&Value::from("600")));
        let reason = jobs.get("reason").and_then(Value::as_str).unwrap();
        assert_eq!(
            reason,
            "No pass completed in 21351 s while 20 are due: the native client is opening"
        );
        // The same lateness with nothing due is no stall.
        assert_eq!(state(&inventory, "feeds").as_deref(), Some("ready"));
        let feeds = inventory.get("feeds").unwrap();
        assert_eq!(feeds.get("reason"), None);
        // Without a known cause, the reason says what is late.
        let mut inventory = Value::object();
        inventory.insert("jobs", stalled_jobs(at, 1));
        stalls(&mut inventory, at, |_| None);
        let jobs = inventory.get("jobs").unwrap();
        let reason = jobs.get("reason").and_then(Value::as_str);
        let expected = "No pass completed in 21351 s while 1 is due";
        assert_eq!(reason, Some(expected));
    }

    #[test]
    fn nothing_due_stays_ready() {
        let at = 1_796_622_515;
        let mut inventory = Value::object();
        inventory.insert("jobs", stalled_jobs(at, 0));
        stalls(&mut inventory, at, |_| Some("unused".to_owned()));
        assert_eq!(state(&inventory, "jobs").as_deref(), Some("ready"));
        let jobs = inventory.get("jobs").unwrap();
        assert_eq!(jobs.get("reason"), None);
        assert_eq!(jobs.get("stalled_after_secs"), Some(&Value::from("600")));
    }

    #[test]
    fn units_that_are_off_busy_or_keeping_up_are_never_stalled() {
        let at = 1_796_622_515;
        let mut inventory = Value::object();
        let mut disabled = stalled_jobs(at, 20);
        disabled.insert("state", "disabled");
        disabled.insert("reason", "Downloads are off");
        inventory.insert("disabled", disabled);
        let mut control = inactive("not_applicable", "source_policy_control", Some(1));
        control.insert("due", Value::Null);
        inventory.insert("not_applicable", control);
        let mut off = inactive("disabled", "irc_routing_scan", Some(1));
        off.insert("due", "5");
        inventory.insert("off", off);
        inventory.insert("busy", crate::inventory::report("busy", None));
        inventory.insert("unavailable", unavailable());
        // A pass recorded within the stalled time keeps up.
        let due = Due {
            count: 20,
            unknown: 0,
            oldest: Some(1),
        };
        let recent = report("transfer_queue_scan", at, due, Some(at - 600));
        inventory.insert("recent", recent);
        // Passes an hour apart: stalled only after ten of them.
        let mut slow = stalled_jobs(at, 20);
        passes_every(&mut slow, 3_600);
        inventory.insert("slow", slow);
        let before = inventory.clone();
        stalls(&mut inventory, at, |_| Some("unused".to_owned()));
        for unit in ["disabled", "not_applicable", "off", "busy", "unavailable"] {
            assert_eq!(inventory.get(unit), before.get(unit), "{unit}");
        }
        assert_eq!(state(&inventory, "recent").as_deref(), Some("ready"));
        assert_eq!(state(&inventory, "slow").as_deref(), Some("ready"));
        let slow = inventory.get("slow").unwrap();
        assert_eq!(slow.get("stalled_after_secs"), Some(&Value::from("36000")));
    }

    #[test]
    fn a_unit_that_never_completed_a_pass_is_stalled_by_its_oldest_work() {
        let at = 10_000;
        let mut inventory = Value::object();
        let waited = Due {
            count: 3,
            unknown: 0,
            oldest: Some(at - 900),
        };
        inventory.insert("waited", report("irc_routing_scan", at, waited, None));
        let fresh = Due {
            count: 3,
            unknown: 0,
            oldest: Some(at - 30),
        };
        inventory.insert("fresh", report("irc_routing_scan", at, fresh, None));
        // Work due at once has no age: it cannot tell how late the pass is.
        let unknown = Due {
            count: 3,
            unknown: 3,
            oldest: None,
        };
        inventory.insert("unknown", report("irc_routing_scan", at, unknown, None));
        stalls(&mut inventory, at, |_| None);
        assert_eq!(state(&inventory, "waited").as_deref(), Some("stalled"));
        let waited = inventory.get("waited").unwrap();
        let reason = waited.get("reason").and_then(Value::as_str);
        assert_eq!(
            reason,
            Some("No pass ever completed while 3 are due, for 900 s")
        );
        assert_eq!(state(&inventory, "fresh").as_deref(), Some("ready"));
        assert_eq!(state(&inventory, "unknown").as_deref(), Some("ready"));
    }

    #[test]
    fn the_stalled_time_is_ten_checkpoints_and_at_least_five_minutes() {
        assert_eq!(stalled_after(60), 600);
        assert_eq!(stalled_after(10), 300);
        assert_eq!(stalled_after(0), 300);
        assert_eq!(stalled_after(u64::MAX), u64::MAX);
    }

    #[test]
    fn preparing_needs_an_empty_range_or_an_existing_backlog() {
        let directory = Directory::new();
        let mut index = Index::create(&directory.0).unwrap();
        index
            .commit(vec![Change::PutInline(id(0), vec![1])])
            .unwrap();
        let mut changes = Vec::new();
        assert!(maintain(&mut index, &mut changes, &id(0), true, 1).is_err());
        assert!(prepare(&mut index, key(1), key(2)).is_err());
        assert!(read(&mut index, "fixture", 1).is_err());
        let (_directory, mut index) = fixture();
        prepare(&mut index, key(1), key(2)).unwrap();
    }

    #[test]
    fn backlog_keeps_ages_until_work_leaves_the_queue() {
        let (directory, mut index) = fixture();
        let before = index.requests();
        let sequence = index.sequence().unwrap();
        let value = read(&mut index, "fixture", 500).unwrap();
        assert_eq!(
            index.requests() - before,
            4,
            "format, two range summaries, last-pass metadata only"
        );
        assert_eq!(index.sequence().unwrap(), sequence);
        assert_eq!(value.get("due"), Some(&Value::from("421")));
        // The record pending since zero has no due time: the oldest is not
        // known, and no age is counted from the epoch.
        assert_eq!(value.get("unknown_due_times"), Some(&Value::from("1")));
        assert_eq!(value.get("oldest_due_at"), Some(&Value::Null));
        assert_eq!(value.get("oldest_due_age_secs"), Some(&Value::Null));
        let mut changes = Vec::new();
        for n in 0..420 {
            maintain(&mut index, &mut changes, &id(n), false, 600).unwrap();
        }
        // Still pending: the original age stays.
        maintain(&mut index, &mut changes, &id(420), true, 600).unwrap();
        index.commit(changes).unwrap();
        let mut changes = Vec::new();
        maintain(&mut index, &mut changes, &id(0), true, 700).unwrap();
        index.commit(changes).unwrap();
        finish(&mut index, 500).unwrap();
        let sequence = index.sequence().unwrap();
        finish(&mut index, 559).unwrap();
        assert_eq!(
            index.sequence().unwrap(),
            sequence,
            "idle passes do not flush on every tick"
        );
        finish(&mut index, 560).unwrap();
        drop(index);
        let mut index = Index::open(&directory.0, true).unwrap();
        let value = read(&mut index, "fixture", 800).unwrap();
        assert_eq!(value.get("due"), Some(&Value::from("2")));
        assert_eq!(value.get("unknown_due_times"), Some(&Value::from("0")));
        assert_eq!(value.get("oldest_due_at"), Some(&Value::from("420")));
        assert_eq!(
            value.get("last_completed_pass_at"),
            Some(&Value::from("560"))
        );
        // A wall-clock rollback never reports a negative age.
        let value = read(&mut index, "fixture", 100).unwrap();
        assert_eq!(value.get("oldest_due_at"), Some(&Value::from("100")));
        assert_eq!(value.get("oldest_due_age_secs"), Some(&Value::from("0")));
    }

    #[test]
    fn backlog_full_disk_does_not_publish_freshness() {
        let (directory, mut index) = fixture();
        finish(&mut index, 10).unwrap();
        assert!(crate::store::with_full_disk_after(0, || finish(&mut index, 80)).is_err());
        drop(index);
        let mut index = Index::open(&directory.0, false).unwrap();
        let value = read(&mut index, "fixture", 100).unwrap();
        assert_eq!(value.get("due"), Some(&Value::from("421")));
        assert_eq!(
            value.get("last_completed_pass_at"),
            Some(&Value::from("10"))
        );
        assert_eq!(index.get(&id(420)).unwrap(), Some(vec![1]));
    }

    #[test]
    fn backlog_membership_recovers_at_every_wal_boundary() {
        for fault in [
            Fault::Staged,
            Fault::Published,
            Fault::FirstPage,
            Fault::Applied,
            Fault::Unlinked,
        ] {
            let (directory, mut index) = fixture();
            finish(&mut index, 20).unwrap();
            let mut changes = Vec::new();
            maintain(&mut index, &mut changes, &id(0), false, 30).unwrap();
            changes.push(Change::PutInline(LAST, 80_u64.to_be_bytes().to_vec()));
            index.inject(Some(fault));
            assert!(index.commit(changes).is_err());
            drop(index);
            let mut index = Index::open(&directory.0, false).unwrap();
            let value = read(&mut index, "fixture", 100).unwrap();
            let (count, last) = if fault == Fault::Staged {
                ("421", "20")
            } else {
                ("420", "80")
            };
            assert_eq!(value.get("due"), Some(&Value::from(count)), "{fault:?}");
            assert_eq!(
                value.get("last_completed_pass_at"),
                Some(&Value::from(last))
            );
        }
    }
}
