## Added: Transfers that seed the same data are shown together

The **Transfers** table now shows when several transfers seed the same data, such as a cross-seed and its source, torrents added over the same files for several trackers, or hard links of one release: a `×3` by the name, with each tracker and the date it was added on hover, and a **Cross-seeded** status filter. A transfer's details list the others under **Shared with**: tracker host, name when it differs, when it was added, and which one is the original download and which are cross-seeds when Mynou knows it. Transfers are grouped when one of their files is at the same path or is the same file on disk (one device and inode, as their last check found), and a cross-seed with its source; the groups are built again only when a transfer comes, leaves or moves. `GET /api/transfers/rows` gives each row `shared_count` and `shared_group`, and takes `state=cross_seeded`; `GET /api/transfers/{id}` gives `shared_with` and `shared_role`.

## Added: What each tracker alone holds, in Transfers

Each tracker host under **Trackers** in **Transfers**, and in the phone's tracker menu, now shows how many of its transfers are only there, as `112 · 9 only`: no transfer that seeds the same data, such as a cross-seed, is on another tracker host. Choose a host, then **Only on this tracker** below it, to list them: what would be lost if that tracker closed. `GET /api/transfers/rows` takes `only=1`, with or without `tracker`, gives each row `only_tracker`, and gives `trackers` with each host's `total` and `only` over every transfer.

## Changed: A tracker error shows as an error status in Transfers

A transfer whose trackers answer with an error, and none without, now shows **Error** in the Status column, with the tracker's message on hover, and counts in and is shown by the **Errored** status filter, in the web interface and in `GET /api/transfers/rows` (`state` is `errored`, while `status` keeps what the transfer does). Nothing changes in how it runs. A paused transfer contacts no tracker: it stays paused unless the last answer it had was an error. The **Tracker errors** and **Tracker warnings** filters are unchanged.

## Changed: A click on a transfer opens its details

A click on a row of **Transfers** now opens the transfer's details, as Enter does, and the details button is gone. The checkboxes, Shift and ⌘/Ctrl still select several transfers, and `I` still shows or hides the details.

## Fixed: A cancelled private torrent that already downloaded data finishes and seeds

Cancelling every request of a torrent paused it for good, and the sweep of cancelled requests paused it again after a resume by hand. A private torrent that had already downloaded data then never announced or seeded again, which private trackers count against the account. Such a torrent now finishes its selected files and seeds under the seeding policy and limits, without adding anything to the library; a torrent paused that way by an earlier version resumes on its own. A torrent that downloaded nothing yet, a public torrent and a cross-seed still pause, and a torrent paused by hand stays paused. `GET /api/transfers` and `GET /api/transfers/{id}` give `owes_seeding`, whether a torrent keeps going once no request owns it, and `kept_seeding`, true while it does so after its requests were cancelled; its message and the transfer list then say "Kept seeding: its requests were cancelled".

## Changed: Indexers at a glance in Settings

**Settings → Indexers** lists each indexer on one line: a state dot (working, degraded, failing or off), its kind and attached IRC announces, the last error in plain words, its last success, failures in a row, a cooldown and its requests since start, and what it is used for: search or seed only, its feed and next read, cross-seed with its query limit and recent additions, and the VPN. Failing and degraded indexers come first, under a count of each state. **Edit** opens its fields under the line, with its cross-seed activity: modes, last pass and recent refusals. Saving works as before.

## Added: Indexer health in the API

`GET /api/indexers` gives each source `last_success_at` (Unix seconds, or `null` before its first success), `consecutive_failures` and `cooldown_secs` (what remains of a cooldown the indexer asked for, or `null`).

## Changed: The web interface fits phones, tablets and large monitors better

On a large monitor, the library, a search and the logs use the whole width of the window, and every page starts at the same left edge; lists and forms keep a width that reads. Beside the icon rail of a tablet, an Activity row puts its actions under its title instead of cutting the title short, the library table drops its least needed columns instead of scrolling sideways, a title's poster sits at the top of its header, and the Settings pages become a row above the form. A setting's field goes under its name whenever the form is narrow. A touch screen gets larger buttons, menus, tabs, switches and check boxes, and shows the selection box of each library title without hovering. On a phone, the library tabs and other rows of choices stay on one line, a section's actions go under its text, and each log level puts its coloured dot beside its count, which leaves room for its name.

## Removed: The line of description under each page's name

The pages other than the Overview show only their name and their actions at the top.

## Changed: A new Overview, with what runs, what needs you and what comes next

The Overview is now one screen without tabs or introductions. Services shows the VPN, the working indexers, failing feeds, IRC, Plex, free space and updates. Transfers counts them by state with their speeds, the transfers whose tracker reports an error and the stalled downloads. Attention lists what waits for you. Upcoming lists, day by day for the next 14 days, the episodes of followed series that will air and the wanted films that will come out, today first. Recent activity shows what is being fetched, then the latest imports, failures and cross-seeded transfers, with a small chart of 12 weeks. Each line opens the page where you act on it: for instance, the tracker errors open Transfers filtered on them. The former statistics tab is gone; the logs stay in the navigation.

## Added: `GET /api/upcoming`, the releases of the coming days

`GET /api/upcoming?from=YYYY-MM-DD&days=N` (today and 14 days by default, up to 62) lists the monitored episodes that air and the wanted films that come out in that window, by day, up to 200, with `truncated` and `films_later`, the wanted films that come out after it. It reads the series calendar and the activity rows Mynou already keeps. Calendar episodes now carry their series' `tmdb_id`, and `GET /api/transfers/rows` also counts the transfers whose tracker reports an error (`tracker_errors`) and the running downloads that receive nothing (`stalled`), over every transfer.
