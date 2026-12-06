## Fixed: Status keeps its figures while a long operation runs

While an adoption, an exclusion pass or another long operation held a store, `GET /api/status` gave null for the jobs in progress, the transfers and the bytes downloaded and uploaded, and the overview showed nothing or zero. Status still never waits for such an operation, but it now gives the last figures it read: `stale_fields` names them and `stale_read_at` says when they were read, and the overview dims them until they are read again.

## Fixed: IRC release announcements no longer report automatic acquisition as off

An IRC source of type `release` hands each release to the feed watch of its indexer and takes no rules, yet `GET /api/irc` reported `automatic_acquisition` as false and the status's IRC queue as disabled with no word of why. `automatic_acquisition` is now true when any source acquires. Each source gives its `acquisition` (`rules`, `feed_watch` or `none`), `rule_routing` and `release_acquisition` tell the two ways apart, and the IRC queue in `GET /api/status` gives a `reason` when it is off and counts the sources that acquire through the feed watch.

## Changed: Status says why a queue is off and whether a scan is late

In `GET /api/status`, the library queue, which looks for better versions of library titles, now names itself (`library_upgrade_scan`) and gives a `reason` when it is off: monitoring off, its search off, or downloads off. It is now also reported off while downloads are off, as it then searches for nothing. Every queue gives `last_completed_pass_age_secs`, how long ago its scan last went through, which tells a late scan from old work. The transfer queue explains that an unfinished transfer stays due while it downloads or waits for peers, so its age can grow while the scan keeps up.

## Fixed: IRC sources now show why a server refused them

An IRC source that a server refused only logged "registration or channel rejected" or "read failed or timed out", so nobody could tell a nickname in use from a ban, a crowded server, a missing invitation or a wrong channel key. Mynou now keeps the server's numeric and its own words, made printable, cut to 200 characters and without any password, key or other secret. The log and the source's `reason` in `GET /api/irc` show, for example, `433 nickname in use: Nickname is already in use` or `ERROR: Closing Link: … (Throttled: Reconnecting too fast)`, and the new `server_reply` keeps what the server last said. A failed read now says whether it timed out, whether the server closed or reset the connection, or which TLS error ended it. With an invite command, the log follows each request, whether the INVITE came before the join, and what the bot answered. Refusals also back off properly: a connection that never settled in the channel no longer starts the reconnect delay over, and a server that throttles, counts too many connections or bans Mynou gets the source's longest reconnect delay at once.

## Added: Indexers kept for seeding and cross-seeding only

Turn off **Download from this indexer** in **Settings → Indexers**, or set `"downloads": false` on an indexer, to stop using it for anything new, for example while your ratio there is low. Searches for requests and upgrades, releases picked by hand, its feed and the IRC announcements looked up or downloaded from it then leave it out, while its transfers keep seeding. Cross-seed discovery still reads and searches it, but adds a candidate only when every file is already here, and such a torrent never downloads a missing piece later; other candidates are skipped as `downloads_off`. `GET /api/indexers` and `GET /api/cross-seed/discovery` show the setting, and the log warns at startup when an indexer neither downloads nor cross-seeds.
