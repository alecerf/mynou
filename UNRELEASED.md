## Fixed: Cross-seed discovery no longer repeats a search an indexer refused

When an indexer refused one cross-seed search, for instance with HTTP 400, Mynou sent the same search again on every pass, about every minute and a half, and never searched for anything after it on that indexer. A refused search is now set aside for a day, so the next one goes ahead, even in a forced pass. After any failed search, the indexer is not searched again for five minutes, as for a failed feed read. Its last pass then reports the search as `not_due`.
