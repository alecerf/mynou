## Fixed: Download links on another host follow their redirects

Since 0.38.0, an indexer's download link on another host of the site is fetched without the indexer's credentials. When that host answered with a redirect, as download hosts often do, Mynou refused it, and the log called it "Too many HTTP redirects" with the cause `too_large`, although no redirect had been followed. Cross-seed discovery then failed the same download on every pass. Such a link now follows its redirects as any client does, up to five, through the indexer's network and never from HTTPS to plain HTTP. A request to the indexer's own address still follows none. A refused redirect and too many redirects now have their own causes, `redirect_refused` and `redirect_limit`.

## Changed: Indexer warnings say which request failed and why

A rejected indexer answer now names its HTTP status in the log, and a failed download link says so, for instance `Indexer: response rejected (name, download link): HTTP 404`. An indexer's `last_status` now gives the status of its last request only, and is empty when that request got no answer.
