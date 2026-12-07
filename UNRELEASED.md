## Added: Transfers that seed the same data are shown together

The **Transfers** table now shows when several transfers seed the same data, such as a cross-seed and its source, torrents added over the same files for several trackers, or hard links of one release: a `×3` by the name, with each tracker and the date it was added on hover, and a **Cross-seeded** status filter. A transfer's details list the others under **Shared with**: tracker host, name when it differs, when it was added, and which one is the original download and which are cross-seeds when Mynou knows it. Transfers are grouped when one of their files is at the same path or is the same file on disk (one device and inode, as their last check found), and a cross-seed with its source; the groups are built again only when a transfer comes, leaves or moves. `GET /api/transfers/rows` gives each row `shared_count` and `shared_group`, and takes `state=cross_seeded`; `GET /api/transfers/{id}` gives `shared_with` and `shared_role`.

## Added: What each tracker alone holds, in Transfers

Each tracker host under **Trackers** in **Transfers**, and in the phone's tracker menu, now shows how many of its transfers are only there, as `112 · 9 only`: no transfer that seeds the same data, such as a cross-seed, is on another tracker host. Choose a host, then **Only on this tracker** below it, to list them: what would be lost if that tracker closed. `GET /api/transfers/rows` takes `only=1`, with or without `tracker`, gives each row `only_tracker`, and gives `trackers` with each host's `total` and `only` over every transfer.

## Changed: A tracker error shows as an error status in Transfers

A transfer whose trackers answer with an error, and none without, now shows **Error** in the Status column, with the tracker's message on hover, and counts in and is shown by the **Errored** status filter, in the web interface and in `GET /api/transfers/rows` (`state` is `errored`, while `status` keeps what the transfer does). Nothing changes in how it runs. A paused transfer contacts no tracker: it stays paused unless the last answer it had was an error. The **Tracker errors** and **Tracker warnings** filters are unchanged.

## Changed: A click on a transfer opens its details

A click on a row of **Transfers** now opens the transfer's details, as Enter does, and the details button is gone. The checkboxes, Shift and ⌘/Ctrl still select several transfers, and `I` still shows or hides the details.
