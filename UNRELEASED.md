## Fixed: Status says when a queue stops moving, and no longer dates work from 1970

`/api/status` described each queue of `inventory` as `ready` even when its scan had completed no pass for hours while work waited, for instance while the request workers waited for native transfers that could not open. Work due at once, such as a new request, also had an `oldest_due_age_secs` counted from 1 January 1970.

- **Stalled queues.** A queue with work due whose scan has completed no pass for `stalled_after_secs` now says `stalled`. That is ten times its `freshness_checkpoint_secs` and at least five minutes, or ten poll intervals for `jobs` when `poll_interval_ms` is longer. Its `reason` says for how long and, when Mynou knows, what holds it: the native client the request workers wait for, with its phase and reason, the VPN, or a folder whose calls do not return. A queue with nothing due, or that is off, never says `stalled`.
- **No age from 1970.** For `jobs`, `series` and the other queues, work due at once is counted in `unknown_due_times`. While there is any, `oldest_due_at` and `oldest_due_age_secs` are null instead of an age counted from 1970.
