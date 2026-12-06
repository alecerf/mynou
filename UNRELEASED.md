## Fixed: Trackers that write their reply's keys in any order are read

Some trackers write the keys of their announce reply in any order, and Mynou refused such a reply with "noncanonical dictionary keys", so it never got peers from them. A tracker's reply is never hashed, so Mynou now reads its keys in any order, like other BitTorrent clients. When a reply repeats a key, its first value counts. Torrent files and the metadata fetched from peers must still be canonical, because their info-hash comes from their exact bytes.
