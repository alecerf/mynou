## Fixed: IRC and HTTPS servers that ask for an optional client certificate now connect

Many IRC networks ask every client for a TLS certificate, so that users can log in with one, and let clients without one in. Mynou broke off the connection instead: such an `ircs://` source never connected, and its log repeated "TLS client certificate authentication is unsupported". HTTPS servers that ask for a certificate failed the same way. Mynou has no client certificate: it now says so, as TLS allows, and the server decides whether to go on. Server certificates are checked as strictly as before.
