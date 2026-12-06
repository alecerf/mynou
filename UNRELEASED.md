## Fixed: Replacing a file whose name has accents

Replacing a damaged file could be refused with "the library keeps another file for this title" when the file's name had an accented letter: the volume kept the name with a decomposed accent while the library had recorded it with a composed one, so the same file looked like two. A recorded path and a file found on disk that are one file on the volume are now treated as the same file.
