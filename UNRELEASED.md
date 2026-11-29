## Fixed: Every queued title is checked in Plex while downloads are off

While downloads were off, Mynou asked Plex every minute about each title it
had already found missing. With many titles queued, those checks kept coming
back ahead of newer titles, which then waited for hours before Mynou noticed
that Plex already had them. Checks now come at most as often as the queue
leaves room for, and never more than once a minute.
