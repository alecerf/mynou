## Changed: Indexer warnings say which request failed and why

A rejected indexer answer now names its HTTP status in the log, and a failed download link says so, for instance `Indexer: response rejected (name, download link): HTTP 404`. An indexer's `last_status` now gives the status of its last request only, and is empty when that request got no answer.
