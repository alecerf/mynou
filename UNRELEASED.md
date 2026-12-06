## Fixed: The log says why a TLS connection failed

When a server ended a TLS connection with an alert, the log only said "TLS alert from server" for an IRC source, and "Unable to read HTTP response or deadline exceeded" for an HTTPS request. It now names the alert, such as a server that requires a client certificate, and an HTTPS request tells a timeout from a server that closed the connection, as IRC sources already do. A TLS 1.2 warning no longer breaks the connection, as TLS allows.

## Fixed: IRC connections no longer announce HTTP

Mynou announced HTTP/1.1 through ALPN on every TLS connection, IRC included, which could lead a server that shares its port to treat an IRC client as a web browser. Only HTTPS connections announce it now.

## Fixed: More TLS 1.3 servers connect

TLS 1.3 servers without ChaCha20-Poly1305 fell back to TLS 1.2 or refused Mynou: AES-128-GCM is now offered too. A server that answers with a HelloRetryRequest for a cookie now gets one, and Mynou sends the ChangeCipherSpec that network middleboxes expect from TLS 1.3 clients.

## Changed: Trust anchors are read once

Mynou read and parsed its certificate bundle for every HTTPS and IRC connection. It now keeps the parsed certificates and reads the file again only when it changes.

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
