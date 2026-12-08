## Fixed: A bare WEB in a release name is a WEB-DL

A release named with a bare `WEB` beside its other markers, as in `1080p.WEB.H264` or `FRENCH.WEB.x265`, had an unknown source. Any WEB-DL or WEBRip of the same resolution then ranked above it, so a feed could replace a WEB-DL just imported by a WEBRip the profile ranks lower. Such a `WEB` now counts as WEB-DL, as other media managers read it. An explicit source in the same name still wins, and `WEB` stays a word in an episode title ("Web of Lies") or with no marker beside it.
