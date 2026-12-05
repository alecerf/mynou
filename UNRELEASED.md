## Fixed: Torrents with pieces larger than 16 MiB

Mynou refused torrents whose pieces are larger than 16 MiB with "Torrent piece length is not allowed", so it could neither seed nor download the 32 MiB-piece torrents common for large releases. It now takes pieces up to 128 MiB, the largest that qBittorrent creates. Checking, verifying and seeding read such pieces in parts instead of holding them whole; a download holds at most one per peer it fetches from, so it fetches a torrent with 64 or 128 MiB pieces from one peer at a time.
