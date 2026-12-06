## Fixed: The log says why a TLS connection failed

When a server ended a TLS connection with an alert, the log only said "TLS alert from server" for an IRC source, and "Unable to read HTTP response or deadline exceeded" for an HTTPS request. It now names the alert, such as a server that requires a client certificate, and an HTTPS request tells a timeout from a server that closed the connection, as IRC sources already do. A TLS 1.2 warning no longer breaks the connection, as TLS allows.

## Fixed: IRC connections no longer announce HTTP

Mynou announced HTTP/1.1 through ALPN on every TLS connection, IRC included, which could lead a server that shares its port to treat an IRC client as a web browser. Only HTTPS connections announce it now.

## Fixed: More TLS 1.3 servers connect

TLS 1.3 servers without ChaCha20-Poly1305 fell back to TLS 1.2 or refused Mynou: AES-128-GCM is now offered too. A server that answers with a HelloRetryRequest for a cookie now gets one, and Mynou sends the ChangeCipherSpec that network middleboxes expect from TLS 1.3 clients.

## Changed: Trust anchors are read once

Mynou read and parsed its certificate bundle for every HTTPS and IRC connection. It now keeps the parsed certificates and reads the file again only when it changes.

## Added: Client identities for chosen trackers

Some private trackers accept only the clients they list. **Settings → Downloads → Client identity**, or `downloads.client_identities`, now names tracker hosts and the identity they see instead of Mynou's own: a user agent for announces, a peer ID prefix and, optionally, the client name of the extension handshake. A torrent with any matching tracker uses that identity in all its HTTP and UDP announces and its peer handshakes, so it never shows two peer IDs; when several entries match, the first wins. The rest of the peer ID comes from the random part Mynou keeps, so it stays the same across restarts. The list is empty by default and every value comes from it. A change applies from the next announce and new peer connections, and `GET /api/transfers/{id}` says which entry a transfer uses. The README's question on client identities lists what stays as Mynou sends it, such as the announce's other parameters.

## Fixed: IRC sources no longer reconnect within seconds of a failure

After a failed attempt, an IRC source reconnected after 1 second, so a server that limits connections from one address, such as a shared VPN address, throttled it. A failure now waits at least 30 seconds, then twice as long each time up to `reconnect_max_secs`, which may now be set up to an hour, and a throttle, too many connections or a ban waits at least 5 minutes. The server now has 30 seconds to answer JOIN instead of 10, and a timeout says whether JOIN was sent and how long ago. While JOIN waits, the log shows what the server sends that Mynou does not take as its answer. When the server allows shorter nicknames than the configured one (`NICKLEN`), the log says so once, and Mynou follows a nickname the server shortened.
