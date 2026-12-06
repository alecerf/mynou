## Fixed: A tracker's refusal now says why

When a tracker refused an announcement, a transfer's details only said "Tracker rejected announcement", so you could not tell an unregistered torrent from a client that is not allowed, a wrong passkey or a ratio problem. The tracker's own reason now follows that text in the tracker's error, and the log gets one warning when it changes. A refusal with an HTTP error names its status code, as in "Tracker rejected request (HTTP 403)", and a UDP tracker's refusal keeps its reason too. A tracker's warning beside a working answer now shows under that tracker. The text is kept short and printable, and any word that could be a passkey, a URL or a query is replaced by `[redacted]`.

## Fixed: A refusing tracker is no longer asked again every 30 seconds

When a tracker refused an announcement, Mynou asked it again every 30 seconds, for every torrent, for as long as the refusal lasted. A private tracker can take that for abuse. A refused announcement is now asked again after 30 seconds, then after a wait that doubles with each refusal in a row, up to an hour, as common clients do. When the tracker says how long to wait, with `retry in`, `min interval` or an HTTP `Retry-After`, Mynou waits at least that long. A new torrent's quick retries during its first ten minutes are unchanged, and a working answer ends the wait.

## Fixed: Mynou keeps its peer ID across restarts

Mynou picked a new peer ID at each start and did not tell trackers it was leaving, so after a restart a private tracker listed it twice for each torrent until the old entry timed out. Some trackers refuse an account seen from too many places at once, so a few restarts could get every torrent on such a tracker refused. The random part of the peer ID is now kept in the transfer state folder, and a restarted Mynou announces as the same peer.
