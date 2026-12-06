## Fixed: Replacing a file whose name has accents

Replacing a damaged file could be refused with "the library keeps another file for this title" when the file's name had an accented letter: the volume kept the name with a decomposed accent while the library had recorded it with a composed one, so the same file looked like two. A recorded path and a file found on disk that are one file on the volume are now treated as the same file.

## Fixed: Applying settings no longer tells the trackers a transfer stopped

Applying new settings or restarting Mynou closes the torrent client and opens another one that takes over each tracker's schedule as the same peer. The closing client sometimes still sent `stopped` to the trackers of the transfers it was closing, and the client opened next then had to wait out each tracker's min interval before it was listed again. A closing client now sends no further announce.

## Changed: A Library page built for large libraries

The Library lists every film and series at once, sorted and filtered by Mynou itself: by title, year, date added, last import, size or quality, and by kind, state, resolution, profile, following and presence on disk, with an instant search. Titles show as posters or as a dense table, the choice is remembered, and the filters live in the address. A summary tells the size of the library, the free space and how many titles are damaged, missing, below their profile's goal or in progress. Several titles can be selected to change their profile, exclude them or check them for damage at once. Posters are served by Mynou and kept by the browser.

## Added: A page for each film and series

A title opens on its own page, at an address that can be shared, reloaded and reached with Back: its poster, overview and state; its files with their path, size, quality, release, video and audio tracks and subtitles; the seasons and episodes of a series with the state of each one; where each film or episode came from; and its actions: search for an upgrade or a release, replace a damaged file, look for a season pack, follow or not, exclude, change the profile and delete earlier versions still on the disk.
