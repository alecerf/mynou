## Changed: Indexers at a glance in Settings

**Settings → Indexers** lists each indexer on one line: a state dot (working, degraded, failing or off), its kind and attached IRC announces, the last error in plain words, its last success, failures in a row, a cooldown and its requests since start, and what it is used for: search or seed only, its feed and next read, cross-seed with its query limit and recent additions, and the VPN. Failing and degraded indexers come first, under a count of each state. **Edit** opens its fields under the line, with its cross-seed activity: modes, last pass and recent refusals. Saving works as before.

## Added: Indexer health in the API

`GET /api/indexers` gives each source `last_success_at` (Unix seconds, or `null` before its first success), `consecutive_failures` and `cooldown_secs` (what remains of a cooldown the indexer asked for, or `null`).
