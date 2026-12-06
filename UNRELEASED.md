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
