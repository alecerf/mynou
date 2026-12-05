## Added: Upgrade files another program put in the library

`POST /api/library/adopt` makes films and episodes already in the library upgradable without moving them, and only a better quality replaces them. With `monitoring.search` off, feeds and IRC announces alone bring better versions.

## Fixed: Watchlist requests for titles Mynou already fetches no longer show a conflict

A friend's watchlist request for a film or episode that the operator's own request or a followed series already covers now follows that work, active and then ready, when it goes to the same library under the profile that governs the title, its own profile first.
