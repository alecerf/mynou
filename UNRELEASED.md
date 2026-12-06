## Fixed: Imports that finish together no longer fail

When several downloads finished at once, such as the episodes of one season pack, their imports into the same library folder collided and all but one failed with "another import is in progress", spending an attempt. Imports into one folder now take turns: an import waits up to 5 seconds for the one before it, and if that one is still copying, it keeps its download, spends no attempt and tries again 5 seconds later.

## Fixed: Asking again for a replacement reuses what it downloaded

Asking again to replace a file whose new copy failed for a reason other than its release, such as a busy library folder, now imports the copy the download client still holds, without a search or a download. A season pack such an attempt failed with is no longer counted as used up or as the damaged file's own release: replacing the rest of a season no longer turns to another, larger pack, nor finds no release when that pack was the only one. A release that failed because the library folder was busy is never refused for the title.
