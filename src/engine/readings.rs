//! The last counters status read from each store. A long operation, such as
//! an adoption or an exclusion pass, can hold a store for minutes. Status
//! never waits for it: it shows the counters read before, marked stale,
//! instead of nothing.
use crate::{Result, json::Value, store::Counts};

/// A store's counters as status found them now.
pub(crate) enum Fresh<T> {
    Read(T),
    /// A long operation holds the store.
    Busy,
    /// The store could not be read; its error is reported apart.
    Failed,
}
impl<T> Fresh<T> {
    /// A value read now; a failure goes to `errors`.
    pub(crate) fn of(read: Result<T>, errors: &mut Vec<String>) -> Self {
        Self::found(read.map(Some), errors)
    }
    /// As `of`, for a reading that is `None` while its store is busy.
    pub(crate) fn found(read: Result<Option<T>>, errors: &mut Vec<String>) -> Self {
        match read {
            Ok(Some(value)) => Self::Read(value),
            Ok(None) => Self::Busy,
            Err(error) => {
                errors.push(error);
                Self::Failed
            }
        }
    }
}

/// The last value read from one store, when it was read in Unix seconds, and
/// the status fields it fills.
pub(crate) struct Slot<T> {
    fields: &'static [&'static str],
    kept: Option<(T, u64)>,
}
impl<T: Clone> Slot<T> {
    fn new(fields: &'static [&'static str]) -> Self {
        Self { fields, kept: None }
    }
    pub(crate) fn keep(&mut self, value: T, at: u64) {
        self.kept = Some((value, at));
    }
    /// What status shows: a value read now, kept for later; while the store
    /// is busy, the one kept, with its fields listed as stale; nothing when
    /// the store failed, since an earlier value would hide the failure.
    pub(crate) fn settle(&mut self, fresh: Fresh<T>, at: u64, stale: &mut Stale) -> Option<T> {
        match fresh {
            Fresh::Read(value) => {
                self.keep(value.clone(), at);
                Some(value)
            }
            Fresh::Busy => {
                stale.add(self.fields, self.kept.as_ref().map(|(_, at)| *at));
                self.kept.as_ref().map(|(value, _)| value.clone())
            }
            Fresh::Failed => None,
        }
    }
}

pub(crate) struct Readings {
    /// Job totals, from the job store.
    pub(crate) jobs: Slot<Counts>,
    /// Why maintenance failed, if it did, from the job store.
    pub(crate) maintenance: Slot<Option<String>>,
    /// Followed series, from the series store.
    pub(crate) series: Slot<u64>,
    /// Transfers, bytes downloaded and bytes uploaded.
    pub(crate) transfers: Slot<(u64, u64, u64)>,
}
impl Default for Readings {
    fn default() -> Self {
        Self {
            jobs: Slot::new(&["jobs", "active", "ready", "library"]),
            maintenance: Slot::new(&["maintenance_error"]),
            series: Slot::new(&["monitored_series"]),
            transfers: Slot::new(&["torrents", "downloaded_bytes", "uploaded_bytes"]),
        }
    }
}

/// The status fields that show an earlier reading.
#[derive(Default)]
pub(crate) struct Stale {
    fields: Vec<&'static str>,
    /// When the oldest of those readings was made.
    read_at: Option<u64>,
}
impl Stale {
    fn add(&mut self, fields: &[&'static str], at: Option<u64>) {
        self.fields.extend_from_slice(fields);
        if let Some(at) = at {
            self.read_at = Some(self.read_at.map_or(at, |oldest| oldest.min(at)));
        }
    }
    /// `stale` says whether any field shows an earlier reading, `stale_fields`
    /// names them, and `stale_read_at` says when the oldest was read: null
    /// when none is stale, or when the store was busy since Mynou started.
    pub(crate) fn insert(self, value: &mut Value) {
        value.insert("stale", !self.fields.is_empty());
        value.insert(
            "stale_fields",
            Value::Array(self.fields.into_iter().map(Value::from).collect()),
        );
        value.insert(
            "stale_read_at",
            self.read_at
                .map_or(Value::Null, |at| Value::Number(at as f64)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_store_shows_the_last_reading_as_stale() {
        let mut slot = Readings::default().transfers;
        let mut stale = Stale::default();
        let old = (2, 30, 40);
        assert_eq!(slot.settle(Fresh::Read(old), 100, &mut stale), Some(old));
        assert!(stale.fields.is_empty());

        let mut stale = Stale::default();
        assert_eq!(slot.settle(Fresh::Busy, 160, &mut stale), Some(old));
        assert_eq!(
            stale.fields,
            ["torrents", "downloaded_bytes", "uploaded_bytes"]
        );
        assert_eq!(stale.read_at, Some(100));

        // A new reading replaces the kept one; a failure shows nothing.
        let mut stale = Stale::default();
        let new = (3, 50, 60);
        assert_eq!(slot.settle(Fresh::Read(new), 200, &mut stale), Some(new));
        assert_eq!(slot.settle(Fresh::Failed, 210, &mut stale), None);
        assert!(stale.fields.is_empty());
        let mut stale = Stale::default();
        assert_eq!(slot.settle(Fresh::Busy, 220, &mut stale), Some(new));
        assert_eq!(stale.read_at, Some(200));
    }

    #[test]
    fn a_store_busy_since_start_is_stale_without_a_value() {
        let mut slot = Readings::default().series;
        let mut stale = Stale::default();
        assert_eq!(slot.settle(Fresh::Busy, 100, &mut stale), None);
        assert_eq!(stale.fields, ["monitored_series"]);
        assert_eq!(stale.read_at, None);
    }

    #[test]
    fn status_names_the_stale_fields_and_their_oldest_reading() {
        let mut value = Value::object();
        Stale::default().insert(&mut value);
        assert_eq!(
            crate::json::stringify(&value),
            r#"{"stale":false,"stale_fields":[],"stale_read_at":null}"#
        );
        let mut readings = Readings::default();
        readings.series.keep(1, 300);
        readings.maintenance.keep(None, 250);
        let mut stale = Stale::default();
        readings.series.settle(Fresh::Busy, 400, &mut stale);
        readings.maintenance.settle(Fresh::Busy, 400, &mut stale);
        let mut value = Value::object();
        stale.insert(&mut value);
        let expected = concat!(
            r#"{"stale":true,"stale_fields":["monitored_series","maintenance_error"],"#,
            r#""stale_read_at":250}"#
        );
        assert_eq!(crate::json::stringify(&value), expected);
    }

    #[test]
    fn a_failed_read_is_reported_and_a_busy_one_is_not() {
        let mut errors = Vec::new();
        assert!(matches!(Fresh::of(Ok(1), &mut errors), Fresh::Read(1)));
        let busy = Fresh::<u8>::found(Ok(None), &mut errors);
        assert!(matches!(busy, Fresh::Busy));
        assert!(errors.is_empty());
        let failed = Fresh::<u8>::of(Err("unreadable".into()), &mut errors);
        assert!(matches!(failed, Fresh::Failed));
        assert_eq!(errors, ["unreadable"]);
    }
}
