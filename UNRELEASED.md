## Fixed: A feed poll that finds its source busy no longer counts as a failure

When a watched feed was due while its source was busy with another request, such as a search, Mynou skipped the poll but counted it as a failure. The log repeated "Feed <name>: poll failed (busy), N in a row", and the next real failure waited longer because of those rounds. A busy round is now only skipped and tried again soon. It adds no failure and no backoff, and no longer logs a warning.

## Added: Find damaged files in the library and replace them

**Library → Damaged files** checks every video file of the library, or one series, for damage: blocks that read as zero bytes, or a container that cannot be read. It reads a few blocks of each file, one file at a time and read-only, leaves the disk to imports and seeding between files, and can be cancelled and resumed. Each damaged file can then be replaced, alone, by season, or all at once from the list, as can any film or episode from its page: Mynou downloads a new copy at the same quality or better, under the quality profile and the exclusions, and the old file is swapped out only once the new one is complete, checked and imported. A failed or cancelled replacement leaves the old file as it was. Adoption now refuses a damaged file with the action `damaged`. Use `GET /api/library/check`, `POST /api/library/check/control`, `GET /api/library/replace` and `POST /api/library/replace/control` to do the same through the API.

## Fixed: A refusing tracker is no longer asked again every 30 seconds

When a tracker refused an announcement, Mynou asked it again every 30 seconds, for every torrent, for as long as the refusal lasted. A private tracker can take that for abuse. A refused announcement is now asked again after 30 seconds, then after a wait that doubles with each refusal in a row, up to an hour, as common clients do. When the tracker says how long to wait, with `retry in`, `min interval` or an HTTP `Retry-After`, Mynou waits at least that long. A new torrent's quick retries during its first ten minutes are unchanged, and a working answer ends the wait.

## Fixed: Mynou keeps its peer ID across restarts

Mynou picked a new peer ID at each start and did not tell trackers it was leaving, so after a restart a private tracker listed it twice for each torrent until the old entry timed out. Some trackers refuse an account seen from too many places at once, so a few restarts could get every torrent on such a tracker refused. The random part of the peer ID is now kept in the transfer state folder, and a restarted Mynou announces as the same peer.

## Fixed: Download links on another host of an indexer's site are fetched

Some indexers link their downloads to another host of the same site, such as a Torznab API on `api.example` whose items link to `www.example/download/...`. Mynou refused every such `.torrent` download with "Indexer: request origin changed", logged about every 80 seconds while cross-seed discovery ran. Cross-seed discovery and IRC announce lookups now fetch these links. The source's credentials (authentication headers, cookies and its login) still go only to the exact origin of its URL, never to another host, even on the same domain: such links carry their own key. A link that would go from HTTPS to plain HTTP is still refused. A request the source builds itself never leaves its origin. When a request is refused for its origin, the message names both hosts and nothing else, and the indexer's status shows `origin_rejected`.
