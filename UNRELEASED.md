## Fixed: Replacing a file whose name has accents

Replacing a damaged file could be refused with "the library keeps another file for this title" when the file's name had an accented letter: the volume kept the name with a decomposed accent while the library had recorded it with a composed one, so the same file looked like two. A recorded path and a file found on disk that are one file on the volume are now treated as the same file.

## Fixed: Applying settings no longer tells the trackers a transfer stopped

Applying new settings or restarting Mynou closes the torrent client and opens another one that takes over each tracker's schedule as the same peer. The closing client sometimes still sent `stopped` to the trackers of the transfers it was closing, and the client opened next then had to wait out each tracker's min interval before it was listed again. A closing client now sends no further announce.
