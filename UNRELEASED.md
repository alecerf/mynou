## Added: Upgrade files another program put in the library

`POST /api/library/adopt` makes films and episodes already in the library upgradable without moving them, and only a better quality replaces them. With `monitoring.search` off, feeds and IRC announces alone bring better versions.

## Added: IRC announcements with a release name and a download link

An IRC source can now read announcements that name a release and link to it, through a declarative pattern and a download link template filled from saved secrets, and accept up to 4 announcers given as `nick!user@host` or a bare nickname; each release joins the feed watch of the indexer you name, so the same wanted titles, library upgrades and profiles decide, and nothing is downloaded while downloads are off.
