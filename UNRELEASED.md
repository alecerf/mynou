## Fixed: A tracker's refusal now says why

When a tracker refused an announcement, a transfer's details only said "Tracker rejected announcement", so you could not tell an unregistered torrent from a client that is not allowed, a wrong passkey or a ratio problem. The tracker's own reason now follows that text in the tracker's error, and the log gets one warning when it changes. A refusal with an HTTP error names its status code, as in "Tracker rejected request (HTTP 403)", and a UDP tracker's refusal keeps its reason too. A tracker's warning beside a working answer now shows under that tracker. The text is kept short and printable, and any word that could be a passkey, a URL or a query is replaced by `[redacted]`.

## Fixed: Status keeps its figures while a long operation runs

While an adoption, an exclusion pass or another long operation held a store, `GET /api/status` gave null for the jobs in progress, the transfers and the bytes downloaded and uploaded, and the overview showed nothing or zero. Status still never waits for such an operation, but it now gives the last figures it read: `stale_fields` names them and `stale_read_at` says when they were read, and the overview dims them until they are read again.

## Fixed: IRC release announcements no longer report automatic acquisition as off

An IRC source of type `release` hands each release to the feed watch of its indexer and takes no rules, yet `GET /api/irc` reported `automatic_acquisition` as false and the status's IRC queue as disabled with no word of why. `automatic_acquisition` is now true when any source acquires. Each source gives its `acquisition` (`rules`, `feed_watch` or `none`), `rule_routing` and `release_acquisition` tell the two ways apart, and the IRC queue in `GET /api/status` gives a `reason` when it is off and counts the sources that acquire through the feed watch.

## Changed: Status says why a queue is off and whether a scan is late

In `GET /api/status`, the library queue, which looks for better versions of library titles, now names itself (`library_upgrade_scan`) and gives a `reason` when it is off: monitoring off, its search off, or downloads off. It is now also reported off while downloads are off, as it then searches for nothing. Every queue gives `last_completed_pass_age_secs`, how long ago its scan last went through, which tells a late scan from old work. The transfer queue explains that an unfinished transfer stays due while it downloads or waits for peers, so its age can grow while the scan keeps up.
