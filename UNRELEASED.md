## Changed: Logs and Transfers start their list near the top of the window

The log's tools are tighter and its timeline sits beside Live and the counts, so its first record moves up by about 170 to 235 pixels. On Transfers the table starts higher: below 1200 pixels wide the bulk actions show their icons so the tools stay on one row, on a tablet the search shares its row with the bulk actions, and on a phone the four menus share one row that scrolls sideways. The timeline's tip on the log floats over the records again instead of pushing them down.

## Fixed: A refused .torrent download keeps its HTTP status

A job whose .torrent link is refused now fails with "Metadata download was rejected (HTTP 403)" (or 404, 429, 500…) in its last error and its log line, instead of one message for every refusal; checking a pack's or a pasted link's files reports it the same way. The indexer log line of a timeout or server error also ends with its HTTP status.

## Fixed: A job downloads its .torrent link through the indexer that listed it

A release's .torrent link now goes through its indexer, as searches and cross-seed do: on that indexer's network, with its session, minimum interval and 429 cooldown, and /api/indexers counts its failures. A refused link fails the job with its HTTP status; the transfer keeps the .torrent, not the link with its key.

## Fixed: A refused .torrent link is no longer asked again and again

A release whose .torrent link answers 401, 403, 404 or 410 is now refused for its title, also for an upgrade's current version, and the next attempt searches for another release; an upgrade or a request with its own link stops instead. A 429 spends no attempt: the request waits for the source's Retry-After, else 5 minutes. Cross-seeding leaves such a link alone for 24 hours.

## Added: Say what a MULTi release holds, and prefer a language

A quality profile can now say which audio a release marked only MULTi holds: with `multi_languages` set to `["fr"]`, such a release counts as French beside the original audio, and as VOSTFR; a release that names its dub, such as MULTi.VFQ, keeps it. A profile can also prefer languages without requiring them: with `preferred_languages` set to `["vff"]`, a VFF release comes before a VFQ or VFI one whatever its source, a file known to hold another dub keeps upgrading to a VFF one of the same quality, and a release whose name cannot tell counts as good enough. Both are on the Quality page with the languages, and empty by default.

## Fixed: VOSTFR right after the episode number

A release named like `Show.S01E05.VOSTFR.1080p.WEB` read as having no language: the VOSTFR tag was taken for the episode's title.

## Fixed: Editing Prefer words keeps the other score rules

Changing Prefer words on the Quality page removed every score rule the field does not show, such as a negative score set in the settings.

## Changed: The Library is the home page, and a Status page holds the health and the log

The Overview is gone: Mynou opens on the Library, and old links to the Overview open it too. Status, at the foot of the navigation where Logs was, says on its Health tab what needs you, how the services, transfers and indexers are doing and what each background worker is waiting on, each linked to the page where you act; its Logs tab is the log as before, and old links to the log open it there. A dot beside Status on every page says when something fails.

## Added: A Calendar page of what comes out

Calendar, after Library, shows month by month the episodes of the series Mynou tracks on their air dates and the films of the library or of your requests on the day they can be found, with their cinema release, each with its state and a link to its page. Episodes of one series on one day are grouped, Films and Series filter it, and a phone shows it as an agenda. GET /api/calendar/days gives the same for up to 42 days, from what Mynou already stores, and counts the titles it has no dates for.

## Added: When the background work runs next

Status shows when each background task runs next ("Next in 12 min", "Running now", "Overdue"), how often it runs and when it last did, or why it does not run; a failing indexer or IRC channel says when it is tried again. `GET /api/schedule` gives the same, and `GET /api/irc` adds `health.retry_at`.

## Changed: Pages without titles, and more room for what they hold

A page no longer repeats in a title the name the navigation already marks: it opens on its own tools, level with the top of the sidebar. The Library's summary is slimmer and scrolls sideways on a phone, and Free up space, Exclusions, Damaged files and Check for upgrades move to a **⋯** menu beside the layout toggle. Add a torrent sits beside the transfers' search, Activity's filters share the tabs' row, and Storage, Exclusions and Damaged files name the way back to the Library, which stays marked in the navigation.

## Fixed: "nullnullnull" under an episode without a file

Opening an episode that has no file yet, on a series page, showed "nullnullnull" above its history.
