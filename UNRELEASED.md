## Fixed: The log says why a TLS connection failed

When a server ended a TLS connection with an alert, the log only said "TLS alert from server" for an IRC source, and "Unable to read HTTP response or deadline exceeded" for an HTTPS request. It now names the alert, such as a server that requires a client certificate, and an HTTPS request tells a timeout from a server that closed the connection, as IRC sources already do. A TLS 1.2 warning no longer breaks the connection, as TLS allows.

## Fixed: IRC connections no longer announce HTTP

Mynou announced HTTP/1.1 through ALPN on every TLS connection, IRC included, which could lead a server that shares its port to treat an IRC client as a web browser. Only HTTPS connections announce it now.

## Fixed: More TLS 1.3 servers connect

TLS 1.3 servers without ChaCha20-Poly1305 fell back to TLS 1.2 or refused Mynou: AES-128-GCM is now offered too. A server that answers with a HelloRetryRequest for a cookie now gets one, and Mynou sends the ChangeCipherSpec that network middleboxes expect from TLS 1.3 clients.

## Changed: Trust anchors are read once

Mynou read and parsed its certificate bundle for every HTTPS and IRC connection. It now keeps the parsed certificates and reads the file again only when it changes.
