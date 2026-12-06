## Fixed: The log says why a TLS connection failed

When a server ended a TLS connection with an alert, the log only said "TLS alert from server" for an IRC source, and "Unable to read HTTP response or deadline exceeded" for an HTTPS request. It now names the alert, such as a server that requires a client certificate, and an HTTPS request tells a timeout from a server that closed the connection, as IRC sources already do. A TLS 1.2 warning no longer breaks the connection, as TLS allows.

## Fixed: IRC connections no longer announce HTTP

Mynou announced HTTP/1.1 through ALPN on every TLS connection, IRC included, which could lead a server that shares its port to treat an IRC client as a web browser. Only HTTPS connections announce it now.

## Fixed: More TLS 1.3 servers connect

TLS 1.3 servers without ChaCha20-Poly1305 fell back to TLS 1.2 or refused Mynou: AES-128-GCM is now offered too. A server that answers with a HelloRetryRequest for a cookie now gets one, and Mynou sends the ChangeCipherSpec that network middleboxes expect from TLS 1.3 clients.

## Changed: Trust anchors are read once

Mynou read and parsed its certificate bundle for every HTTPS and IRC connection. It now keeps the parsed certificates and reads the file again only when it changes.

## Fixed: A restart no longer makes trackers refuse its torrents

After each restart, updates included, Mynou announced every torrent to its trackers at once, as a new peer. A tracker that had heard from it shortly before could refuse them all, with a message such as "You last announced 1167 s ago. Please respect the min interval." Mynou now keeps, beside each transfer, when each of its trackers last answered, the interval and the minimum interval that tracker asked for, and how many times in a row it refused. After a restart, it asks each tracker no sooner than that tracker allows. While the tracker still lists Mynou, that announce continues the session instead of starting a new one, and a tracker already told that the download completed is not told again. Once the tracker's interval has passed, Mynou starts a new session at once, as before. The first announces after a start are also spread over up to two minutes instead of going out together. Mynou still sends no `stopped` announce when it shuts down: a restart soon after could then be refused in the same way, and a tracker drops a peer that does not come back on its own.
