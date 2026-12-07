## Added: A length limit for an indexer's cross-seed searches

An indexer whose search refuses long queries, as the `Cross-seed search refused` log line shows with each query's length, can now be given `max_query_chars` in its `cross_seed` section, from 10 to 1000, for instance `"cross_seed": {"enabled": true, "max_query_chars": 100}`. A longer cross-seed search is cut between two words and keeps its first words, title and numbering first. It only finds more releases, which are still compared by title, numbering, size and files. Null, the default, sends every search whole. `GET /api/cross-seed/discovery` shows each indexer's limit.

## Fixed: A refused cross-seed search is not sent again for another transfer of the same name

A search an indexer refused was held back for a day only for the transfer that sent it. Every other transfer with the same name, such as a cross-seeded copy, sent the same query again, got the same refusal and paused that indexer's searches for 5 minutes. A refused query is now held back by its text, whichever transfer or search would send it.
