## Added: Cross-seed every seeded transfer and renamed releases

Cross-seed discovery now searches for every complete transfer Mynou seeds, including any that are being checked, and also by title, so it finds releases another indexer renamed when their size and every piece match.

## Added: IRC announcements with a release name and a download link

An IRC source can now read announcements that name a release and link to it, through a declarative pattern and a download link template filled from saved secrets, and accept up to 4 announcers given as `nick!user@host` or a bare nickname; each release joins the feed watch of the indexer you name, so the same wanted titles, library upgrades and profiles decide, and nothing is downloaded while downloads are off.

## Fixed: Watchlist requests for titles Mynou already fetches no longer show a conflict

A friend's watchlist request for a film or episode that the operator's own request or a followed series already covers now follows that work, active and then ready, when it goes to the same library under the profile that governs the title, its own profile first.

## Added: Upgrade library episodes from season packs

With `series_packs` on, a season pack from a feed, an IRC announce that joins one, or monitoring's search upgrades a season's library episodes, adopted or imported, when it improves every one of them; `POST /api/series/{id}/pack-upgrade` searches on demand, and only the files of the upgraded episodes download.

## Added: Seed torrents from files already on disk

`POST /api/transfers` adds a torrent over files already in the download folder: Mynou checks them in place, without writing, and seeds a complete torrent even while downloads are off; missing pieces download only while they are on. `POST /api/transfers/control` pauses, resumes or checks again up to 500 transfers at once.

## Added: Cross-seeds as hard links, and scanned download folders

With `downloads.cross_seed_folder` set, cross-seed discovery hard-links a candidate's files from its source into that folder and adds it as an ordinary torrent that seeds once every piece checks, so it keeps seeding after its source is removed; `downloads.cross_seed_scan_folders` and `downloads.cross_seed_scan_interval_secs` search the entries of download folders that no transfer holds by name and seed exact matches where they are.
