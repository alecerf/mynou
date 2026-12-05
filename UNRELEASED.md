## Added: Cross-seeds as hard links, and scanned download folders

With `downloads.cross_seed_folder` set, cross-seed discovery hard-links a candidate's files from its source into that folder and adds it as an ordinary torrent that seeds once every piece checks, so it keeps seeding after its source is removed; `downloads.cross_seed_scan_folders` and `downloads.cross_seed_scan_interval_secs` search the entries of download folders that no transfer holds by name and seed exact matches where they are.

## Fixed: Removing a transfer no longer reports "Unknown download"

Removing a transfer, from the transfers page or the API, could answer "Unknown download" although the transfer was removed: when nothing was using it, Mynou forgot it before reading the status it answers with. The answer now carries the transfer's status as the removal left it.
