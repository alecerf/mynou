## Added: An indexer's network failure shows where it failed

When a request to an indexer failed on the network, its status only said `request_failed`, and the log said "Indexer: network request failed". The source's entry in `GET /api/indexers` now has `last_failure`, made of fixed codes and numbers only:

- `phase`: `connect`, `tls`, `request`, `headers` or `body`.
- `cause`: for example `deadline`, `closed`, `reset`, `dns`, `unreachable`, `tls_alert`, `tls_truncated` or `too_large`.
- `after_ms`: how long after the request began it failed.
- `timeout_ms`: the time the request was given.
- `at`: when it happened.

The warning in the log ends with the same codes and numbers. A request cut off by its time limit can now be told apart from a connection the other end closed, or from a failed TLS handshake. Every HTTP failure message also names the part of the response it was reading and why, such as "Unable to read HTTP response head: connection reset".

## Fixed: Answers with Latin-1 header values or many small chunks are read

An HTTP answer whose header held a byte that is not UTF-8, such as a `.torrent` file name in Latin-1 in `Content-Disposition`, was refused as a whole. Such bytes are now replaced and the answer is read. A chunked answer split into more than about ten thousand small chunks was refused too, because all its chunk-size lines had to fit in the space of one header block. That space now grows with the body. A chunk size followed by blanks before its extension is accepted, as HTTP allows.

## Fixed: A restart no longer makes trackers refuse its torrents

After each restart, updates included, Mynou announced every torrent to its trackers at once, as a new peer. A tracker that had heard from it shortly before could refuse them all, with a message such as "You last announced 1167 s ago. Please respect the min interval." Mynou now keeps, beside each transfer, when each of its trackers last answered, the interval and the minimum interval that tracker asked for, and how many times in a row it refused. After a restart, it asks each tracker no sooner than that tracker allows. While the tracker still lists Mynou, that announce continues the session instead of starting a new one, and a tracker already told that the download completed is not told again. Once the tracker's interval has passed, Mynou starts a new session at once, as before. The first announces after a start are also spread over up to two minutes instead of going out together. Mynou still sends no `stopped` announce when it shuts down: a restart soon after could then be refused in the same way, and a tracker drops a peer that does not come back on its own.

## Fixed: Trackers that write their reply's keys in any order are read

Some trackers write the keys of their announce reply in any order, and Mynou refused such a reply with "noncanonical dictionary keys", so it never got peers from them. A tracker's reply is never hashed, so Mynou now reads its keys in any order, like other BitTorrent clients. When a reply repeats a key, its first value counts. Torrent files and the metadata fetched from peers must still be canonical, because their info-hash comes from their exact bytes.
