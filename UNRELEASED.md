## Added: Cross-seed every seeded transfer and renamed releases

Cross-seed discovery now searches for every complete transfer Mynou seeds, including any that are being checked, and also by title, so it finds releases another indexer renamed when their size and every piece match.

## Added: IRC announcements with a release name and a download link

An IRC source can now read announcements that name a release and link to it, through a declarative pattern and a download link template filled from saved secrets, and accept up to 4 announcers given as `nick!user@host` or a bare nickname; each release joins the feed watch of the indexer you name, so the same wanted titles, library upgrades and profiles decide, and nothing is downloaded while downloads are off.

## Fixed: Watchlist requests for titles Mynou already fetches no longer show a conflict

A friend's watchlist request for a film or episode that the operator's own request or a followed series already covers now follows that work, active and then ready, when it goes to the same library under the profile that governs the title, its own profile first.

## Added: Upgrade library episodes from season packs

With `series_packs` on, a season pack from a feed, an IRC announce that joins one, or monitoring's search upgrades a season's library episodes, adopted or imported, when it improves every one of them; `POST /api/series/{id}/pack-upgrade` searches on demand, and only the files of the upgraded episodes download.
