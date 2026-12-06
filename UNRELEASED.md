## Fixed: A tracker's refusal now says why

When a tracker refused an announcement, a transfer's details only said "Tracker rejected announcement", so you could not tell an unregistered torrent from a client that is not allowed, a wrong passkey or a ratio problem. The tracker's own reason now follows that text in the tracker's error, and the log gets one warning when it changes. A refusal with an HTTP error names its status code, as in "Tracker rejected request (HTTP 403)", and a UDP tracker's refusal keeps its reason too. A tracker's warning beside a working answer now shows under that tracker. The text is kept short and printable, and any word that could be a passkey, a URL or a query is replaced by `[redacted]`.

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
