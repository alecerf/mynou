## Changed: The log says which cross-seed search an indexer refused

When an indexer refuses a cross-seed search, for instance with HTTP 400, an INFO line now follows its warning with the query as it was sent, what it was made from (`name`, `season`, `title` or `scanned entry`) and its length, for instance `Cross-seed search refused (<indexer>, response_rejected): name query "Show Name S01E02 1080p WEB-GRP", 30 characters`. Quotes and decomposed accents are shown escaped. The request's address and the indexer's API key are never logged.

## Fixed: Cross-seed searches by name no longer send search syntax

The search for a transfer's name or a scanned entry's name only turned dots and underscores into spaces. Brackets, parentheses, quotes, `+`, `&`, `#` and other punctuation stayed in, a ` - ` or a `.-GROUP` left a word starting with a hyphen, which many search engines read as excluding that word, and runs of separators left empty words. These searches now send the name's words only, in their order and case, separated by single spaces, as the season and title searches already did. A hyphen inside a word, as in `WEB-DL`, stays.
