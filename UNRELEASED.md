## Added: Cross-seeds as hard links, and scanned download folders

With `downloads.cross_seed_folder` set, cross-seed discovery hard-links a candidate's files from its source into that folder and adds it as an ordinary torrent that seeds once every piece checks, so it keeps seeding after its source is removed; `downloads.cross_seed_scan_folders` and `downloads.cross_seed_scan_interval_secs` search the entries of download folders that no transfer holds by name and seed exact matches where they are.

## Fixed: Imports no longer fail because another one is starting

An import into the library could fail with "another import is in progress" when another import started at the same moment, even though nothing else was writing there. To check whether a disk is APFS, an import briefly started a separate program, which could keep another import's lock for a moment. Mynou now asks the system for the disk's file system directly.

## Fixed: Removing a transfer no longer reports "Unknown download"

Removing a transfer, from the transfers page or the API, could answer "Unknown download" although the transfer was removed: when nothing was using it, Mynou forgot it before reading the status it answers with. The answer now carries the transfer's status as the removal left it.
