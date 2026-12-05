## Added: Upgrade files another program put in the library

`POST /api/library/adopt` makes films and episodes already in the library upgradable without moving them, and only a better quality replaces them. With `monitoring.search` off, feeds and IRC announces alone bring better versions.

## Added: Seed torrents from files already on disk

`POST /api/transfers` adds a torrent over files already in the download folder: Mynou checks them in place, without writing, and seeds a complete torrent even while downloads are off; missing pieces download only while they are on. `POST /api/transfers/control` pauses, resumes or checks again up to 500 transfers at once.
