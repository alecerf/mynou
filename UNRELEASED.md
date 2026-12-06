## Fixed: Indexers that refuse a strict media type answer again

Mynou asked an indexer for a `.torrent` link with `Accept: application/x-bittorrent` only. A site that serves its files under another type, such as `application/octet-stream`, could refuse that download with HTTP 406, and the link never worked. Every indexer request now lists its preferred types and ends with a fallback (`*/*`), for downloads, searches and feed reads. Whatever type the site states, a download is still used only if it parses as metainfo.
