## Fixed: Replacing a file whose name has accents

Replacing a damaged file could be refused with "the library keeps another file for this title" when the file's name had an accented letter: the volume kept the name with a decomposed accent while the library had recorded it with a composed one, so the same file looked like two. A recorded path and a file found on disk that are one file on the volume are now treated as the same file.

## Fixed: Applying settings no longer tells the trackers a transfer stopped

Applying new settings or restarting Mynou closes the torrent client and opens another one that takes over each tracker's schedule as the same peer. The closing client sometimes still sent `stopped` to the trackers of the transfers it was closing, and the client opened next then had to wait out each tracker's min interval before it was listed again. A closing client now sends no further announce.

## Added: The Activity page says who asked and what waits

Every request now records where it came from: a Plex friend's watchlist, your own request, a followed series, an IRC rule, a feed, an upgrade, a replacement, a season pack or an import. Older requests get the most likely origin from what they hold. The Activity page opens on what needs attention, grouped by what holds each title back (no release yet, every release refused with the main reasons, not out yet, a refusing indexer, a failed import, a retry ahead), with the next step and buttons to search now, choose a release, give up or exclude it. Other tabs show what is on its way, with its release and progress, what arrived day by day, with upgrades from one quality to the next, and the full history. Filters pick an origin, a requester, a kind or a period, and each requester's titles are counted. A title's sheet tells its story from the request to the library, version by version, also through `GET /api/activity/timeline`.
