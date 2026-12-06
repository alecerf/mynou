## Fixed: A tracker's refusal now says why

When a tracker refused an announcement, a transfer's details only said "Tracker rejected announcement", so you could not tell an unregistered torrent from a client that is not allowed, a wrong passkey or a ratio problem. The tracker's own reason now follows that text in the tracker's error, and the log gets one warning when it changes. A refusal with an HTTP error names its status code, as in "Tracker rejected request (HTTP 403)", and a UDP tracker's refusal keeps its reason too. A tracker's warning beside a working answer now shows under that tracker. The text is kept short and printable, and any word that could be a passkey, a URL or a query is replaced by `[redacted]`.

## Fixed: The log says why a TLS connection failed

When a server ended a TLS connection with an alert, the log only said "IRC: read failed or timed out" or "Unable to read HTTP response or deadline exceeded". It now names the alert, such as a server that requires a client certificate, and tells a timeout from a server that closed the connection. A TLS 1.2 warning no longer breaks the connection, as TLS allows.

## Fixed: IRC connections no longer announce HTTP

Mynou announced HTTP/1.1 through ALPN on every TLS connection, IRC included, which could lead a server that shares its port to treat an IRC client as a web browser. Only HTTPS connections announce it now.

## Fixed: More TLS 1.3 servers connect

TLS 1.3 servers without ChaCha20-Poly1305 fell back to TLS 1.2 or refused Mynou: AES-128-GCM is now offered too. A server that answers with a HelloRetryRequest for a cookie now gets one, and Mynou sends the ChangeCipherSpec that network middleboxes expect from TLS 1.3 clients.

## Changed: Trust anchors are read once

Mynou read and parsed its certificate bundle for every HTTPS and IRC connection. It now keeps the parsed certificates and reads the file again only when it changes.
