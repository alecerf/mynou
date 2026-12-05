## Added: Cross-seed every seeded transfer and renamed releases

Cross-seed discovery now searches for every complete transfer Mynou seeds, including any that are being checked, and also by title, so it finds releases another indexer renamed when their size and every piece match.

## Added: Seed torrents from files already on disk

`POST /api/transfers` adds a torrent over files already in the download folder: Mynou checks them in place, without writing, and seeds a complete torrent even while downloads are off; missing pieces download only while they are on. `POST /api/transfers/control` pauses, resumes or checks again up to 500 transfers at once.
