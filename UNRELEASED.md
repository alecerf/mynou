## Fixed: A bare WEB in a release name is a WEB-DL

A release named with a bare `WEB` beside its other markers, as in `1080p.WEB.H264` or `FRENCH.WEB.x265`, had an unknown source. Any WEB-DL or WEBRip of the same resolution then ranked above it, so a feed could replace a WEB-DL just imported by a WEBRip the profile ranks lower. Such a `WEB` now counts as WEB-DL, as other media managers read it. An explicit source in the same name still wins, and `WEB` stays a word in an episode title ("Web of Lies") or with no marker beside it.

## Fixed: A new season folder is named like the series' other season folders

The first episode of a season with no folder yet went into `Season 06`, even when the series already used `Season 1` to `Season 5`. A new season folder now takes the prefix and zero padding the series' other season folders share, so `Season 6` there; a series with no season folder yet, or with folders named in several ways, still gets `Season 06`. Existing folders are never renamed.
