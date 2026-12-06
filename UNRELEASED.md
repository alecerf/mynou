## Fixed: The log says why a TLS connection failed

When a server ended a TLS connection with an alert, the log only said "TLS alert from server" for an IRC source, and "Unable to read HTTP response or deadline exceeded" for an HTTPS request. It now names the alert, such as a server that requires a client certificate, and an HTTPS request tells a timeout from a server that closed the connection, as IRC sources already do. A TLS 1.2 warning no longer breaks the connection, as TLS allows.

## Fixed: IRC connections no longer announce HTTP

Mynou announced HTTP/1.1 through ALPN on every TLS connection, IRC included, which could lead a server that shares its port to treat an IRC client as a web browser. Only HTTPS connections announce it now.

## Fixed: More TLS 1.3 servers connect

TLS 1.3 servers without ChaCha20-Poly1305 fell back to TLS 1.2 or refused Mynou: AES-128-GCM is now offered too. A server that answers with a HelloRetryRequest for a cookie now gets one, and Mynou sends the ChangeCipherSpec that network middleboxes expect from TLS 1.3 clients.

## Changed: Trust anchors are read once

Mynou read and parsed its certificate bundle for every HTTPS and IRC connection. It now keeps the parsed certificates and reads the file again only when it changes.

## Added: A Transfers table for hundreds of torrents

**Transfers** is now one dense table of every transfer, as in a desktop torrent client, instead of cards loaded 50 at a time. Sort on any column, choose and resize the columns (name, size, progress, status, download and upload speed, time left, ratio, uploaded, seeds, peers, tracker status, tracker, added, category, save folder), and the table remembers them. A side rail filters by status, category and tracker, with a group for tracker errors, and the search filters as you type. Select rows with a click, Shift or Cmd, or every row of the filter, then pause, resume, check or remove them together; only removing asks first. A details pane under the table shows the general facts, every tracker with its full error, the peers and the files of the transfer you pick, and `#transfers/ID` opens it directly. The status bar adds up the speeds and shows the transfers by state, the free disk space and the VPN with its forwarded port. Press `?` for the keyboard shortcuts. On a phone the rows become cards.

`GET /api/transfers/rows` gives every transfer as one compact row, with its name, the title it was downloaded for, its sizes, speeds measured by the service, ratio, seeds and peers, tracker host and status, added date and folder, and takes `state`, `tracker`, `tracker_status`, `category`, `q`, `sort`, `order`, `offset` and `limit`. Tracker hosts never include the announce path, so passkeys stay private. The `transfer-rows` WebSocket topic sends every row once, then only what changed. `POST /api/transfers/control` also takes `remove`, with `"delete_files": true` to delete the downloaded files.
