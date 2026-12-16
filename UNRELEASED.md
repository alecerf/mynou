## Changed: Remove a transfer added to a folder with its files

Also delete the downloaded files, and `"delete_files": true` in the API, now work for a torrent added to a folder; Mynou used to refuse, so only the transfer could go and its files stayed for good. Only files the torrent lists are deleted, then the folders left empty below that folder. A file that another transfer uses at the same path stays until the last of them is removed, and so do library files, files that were not checked yet and files in which the check found no valid piece. Hard links elsewhere keep their data.
