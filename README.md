<p align="center">
  <img src="src/ui/favicon.svg" width="112" height="112" alt="Mynou's pixel cat">
</p>

<h1 align="center">Mynou</h1>

<p align="center">
  <strong>Your media library on autopilot, in one self-contained program.</strong>
</p>

<p align="center">
  Add a title to your Plex watchlist. Mynou finds a release, downloads it,<br>
  files it in your library and checks that Plex shows it.
</p>

<p align="center">
  <a href="https://github.com/alecerf/mynou/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/alecerf/mynou?label=release&color=blue"></a>
  <img alt="Platform: macOS on Apple Silicon" src="https://img.shields.io/badge/platform-macOS%20on%20Apple%20Silicon-lightgrey">
  <img alt="Zero dependencies" src="https://img.shields.io/badge/dependencies-0-brightgreen">
  <img alt="Unsafe code only for the SHA instructions and free disk space" src="https://img.shields.io/badge/unsafe-SHA%20instructions%20and%20disk%20space%20only-brightgreen">
  <a href="LICENSE.md"><img alt="License: do anything" src="https://img.shields.io/badge/license-do%20anything-blue"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#what-it-does">What it does</a> ·
  <a href="#set-up-your-library">Set up</a> ·
  <a href="#features">Features</a> ·
  <a href="#good-to-know">Good to know</a> ·
  <a href="#questions-and-troubleshooting">Help</a>
</p>

## Quick start

On a Mac with Apple Silicon, paste this into Terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/alecerf/mynou/trunk/install.sh | sh
```

No account, token or Rust needed. The [script](install.sh) downloads the
latest release, checks that the release key signed its `SHA256SUMS` and that
the executable matches it, and only then installs `mynou` into `~/.local/bin`,
without sudo. It ends with the line to add to `~/.zshrc` if that folder is not
on your `PATH`, the one that turns on tab completion of `mynou` commands
(`eval "$(mynou completion --shell zsh)"`, or `bash` in `~/.bash_profile`),
and the next steps: start Mynou and [set up your library](#set-up-your-library).

Run it again to reinstall. For a given version, end the line with
`| sh -s -- 0.29.0`; for another folder, set `MYNOU_INSTALL_DIR`.

<details>
<summary><strong>Verify and install by hand</strong></summary>

Download `mynou-v<version>-macos-arm64`, `SHA256SUMS` and `SHA256SUMS.sig`
from the [latest release](https://github.com/alecerf/mynou/releases/latest),
and [`release-key.pub.pem`](release-key.pub.pem) from this repository, into
one folder. Then, in that folder:

```sh
VERSION=0.29.0
openssl dgst -sha256 -verify release-key.pub.pem -signature SHA256SUMS.sig SHA256SUMS &&
  shasum -a 256 -c SHA256SUMS &&
  mkdir -p "$HOME/.local/bin" &&
  install -m 755 "mynou-v$VERSION-macos-arm64" "$HOME/.local/bin/mynou"
```

Each step runs only if the previous one succeeded: a bad signature or checksum
stops before anything is installed. Mynou's own updates make both checks.
</details>

## What it does

| Step | What Mynou does |
| --- | --- |
| **Request** | Takes a title from a Plex watchlist, the web interface or the API. |
| **Search** | Asks the indexers you configured for matching releases. |
| **Select** | Picks the best release for your profile and records why the others lost. |
| **Download** | Fetches it with the built-in BitTorrent client and verifies every piece. |
| **Analyze** | Reads the media file's metadata to check what was downloaded. |
| **Import** | Checks its length against the title's, then files it with its subtitles in the folder Plex already uses for the title. |
| **Confirm** | Asks Plex to scan and waits until Plex lists the title. |

Then it keeps watching: new episodes of the series you follow are requested
when they air and, if you turn it on, better releases replace the ones you
have.

A title with no acceptable release yet is **wanted**, not failed: feeds and IRC
announcements take a release for it as soon as one appears, and Mynou searches
for it again every few hours. A film is searched only once it can be found:
out digitally, on disc or on TV, or some time after its cinema release. Until
then it is **not yet available**.

### Why Mynou

- **One program, not a stack.** The BitTorrent client, the release search, the
  media parsers, the web interface and the storage live in one executable: no
  qBittorrent, Radarr, Sonarr, ffprobe, SQLite or Docker to install and keep in
  sync.
- **Nothing hidden underneath.** Safe Rust on the standard library only: zero
  Cargo dependencies, no external program at runtime, and `unsafe` code only
  to call the processor's SHA instructions and to read a disk's free space,
  which the standard library cannot tell.
- **It explains itself.** A title's release list shows which release Mynou
  would pick and why every other one lost; you can also pick one yourself.
- **Careful with your files.** Imports never overwrite a video or a subtitle,
  and never write outside your library folders. A file far shorter or longer
  than the title is refused before anything is written. An upgrade deletes the
  file it replaces only once the new one is in place (and in Plex), and
  cancelling a request never deletes anything. Its torrent pauses once no
  other request needs it, unless it is a private torrent that already
  downloaded data: that one finishes its files and seeds under your seeding
  limits, as a private tracker expects, shows "Kept seeding: its requests were
  cancelled", and adds nothing to the library. A torrent you paused yourself
  stays paused. Mynou keeps free space on its disks, 100 MB by default as in
  Radarr and Sonarr: below it, downloads pause and imports wait instead of
  failing.

You bring the services: Plex, a TMDB account for series, and the indexers you
want Mynou to search.

## Set up your library

**1. Start Mynou.**

```sh
mynou serve
```

Its data goes to `~/.local/share/mynou` (or `$XDG_DATA_HOME/mynou`), created
on first start; use `--dir DIR` or `MYNOU_HOME` for another place.

It listens on `127.0.0.1:8787` unless **Settings → Network** says otherwise;
`--host` and `--port` replace that address for one run, such as
`mynou serve --host 0.0.0.0 --port 9090`. Started that way with no password
set, Mynou lets computers on your local network in without one, and nothing
from other networks; once you set a password in **Settings → Network**, it
applies.

**2. Open <http://127.0.0.1:8787/>.** There is no account or sign-in on your
Mac.

**3. Open Settings** and turn on what you use. Plex and TMDB start off.

| To set up | Settings page | You need |
| --- | --- | --- |
| Movies and series folders | Library | |
| Downloads | Downloads: folder, downloads at once, peers, speed limits, wanted titles (BitTorrent port 6881 by default) | |
| What a good release is | Quality: profiles with qualities, sources, languages and sizes | |
| Plex server and watchlist | Plex & TMDB: **Connect to Plex**, then choose the server | A Plex account |
| Your Plex friends' watchlists | Plex & TMDB: Friends, a switch for each friend | |
| TMDB catalog, to find titles and follow series | Plex & TMDB: TMDB | A TMDB read access token |
| Sources to search | Indexers, each with its own rules (priority, seeders, seeding goal) | The API key of each source |
| What goes through a VPN | VPN: WireGuard profiles, then Torrents, Indexers, TMDB | Your provider's WireGuard profiles |
| Use from other computers | Network: Allow other computers | A password, or none on your local network |

- **Without a VPN profile**, everything uses your own connection. Once you
  import one, torrents go through it; indexers and TMDB can too. Import
  several, such as several servers of your provider, and Mynou moves to the
  next one by itself when a server stops answering.
- **Saving** validates the settings and applies them at once; an invalid change
  is refused and leaves the saved settings untouched. Most changes apply while
  Mynou runs. A few, such as folders, the BitTorrent port or the list of
  indexers, restart its engine, and Mynou says which setting did. The listen
  address applies at the next start.
- **Tokens** are kept in Mynou's storage and never shown again.
- **Every setting**, including those the view does not show, such as IRC
  sources, is also available through `GET` and `POST /api/settings`, and
  secrets through `POST /api/secrets`.

> [!TIP]
> To start Mynou at login without a terminal, stop `mynou serve` (Ctrl-C) and
> install the native launchd service with `mynou service --action install`.
> Add `--dir` with the absolute path of your data directory if it is not the
> default one. `--action status`, `stop`, `start` and `uninstall` manage it.

## Features

| | |
| --- | --- |
| **Requests** | Plex watchlists, yours and your Plex friends' through your own Plex connection, or other accounts with their own token; the web interface and an HTTP API. Exclusions keep chosen films, series, seasons or episodes from ever being fetched, whoever asks. |
| **Sources** | RSS, JSON and Torznab indexers with optional authentication, opt-in feed watching for new releases, and opt-in IRC announcement channels, invite-only ones included. |
| **Release selection** | Quality profiles for films and series on quality, source, language (each title's original language included), size, codec and preferred words, with French versions told apart (VFF, VFQ, VFI, VOSTFR) and previews that explain every decision. |
| **BitTorrent** | v1, v2 and hybrid torrents, magnets, trackers, DHT and PEX, TCP and uTP peers, pause and resume, priorities, bandwidth limits and seeding policies. |
| **Series** | TMDB episode plans, read from Plex's catalog in a few requests when Plex is connected, automatic requests for newly aired episodes, an episode calendar, explicit numbering, season packs and multi-episode files. |
| **Library** | Imports that never overwrite, into the folders Plex already uses, with subtitles and a length check, Plex confirmation, monitored quality upgrades, a check that finds damaged files and replaces them with a new copy, and a Storage view to free up space. |
| **Media analysis** | Metadata of MP4/MOV, Matroska/WebM, AVI, WAV/RF64, FLAC and MP3 files. |
| **Web interface** | Library, Calendar, Transfers, Activity, Status and Settings, updated live, the Library first. A film or a series is in it from the moment it is asked for, with where its request stands, unless Plex already has it elsewhere. A page shows no title, only what it holds: the navigation marks where you are. The library's **⋯** menu opens Storage, Exclusions and Damaged files and checks for upgrades. Calendar shows month by month, or as an agenda on a phone, the episodes of followed series and the films of the library or of your requests on the day they come out, each with its state. Status says what runs, what is stuck and what needs you, each linked to the page where you act on it, and holds the log. Find a film or a series on TMDB and add it, as in Radarr and Sonarr. **Choose a release**, from a job or any episode of a followed series, lists what the indexers offer and why each release was kept or rejected. Plain HTML, CSS and JavaScript built into the executable, with no build step. |
| **API** | Everything over HTTP under `/api`, with `/healthz` and `/readyz` for health checks. |

## Good to know

Mynou is young and deliberately explicit about its edges:

- **macOS on Apple Silicon only.** There is no Intel, Linux, Windows or Docker
  build.
- **Not a drop-in replacement** for Radarr, Sonarr, Prowlarr or qBittorrent: it
  covers the same journey with fewer options.
- **Every feature has a stated bound**, and exceeding one produces a clear
  error instead of unbounded growth.
- **Local by default.** Mynou listens on this Mac only. It answers this Mac's
  pages and commands without sign-in, and never a page from another site.
- **Native WireGuard protects the supported torrent paths**, over IPv4 and,
  when the profile routes it, IPv6, with NAT-PMP port forwarding. Each profile
  has one server, reached at an IPv4 address; up to 16 profiles take over
  from one another.
- **The network and cryptographic code is original** and has not had an
  independent review.

## Questions and troubleshooting

<details>
<summary><strong>macOS refuses to open the executable</strong></summary>

The executable is not signed with an Apple Developer identity or notarized.
The install script downloads it with `curl`, which macOS does not quarantine;
a browser download is. Once you have verified it, open **System Settings →
Privacy & Security**, choose **Open Anyway** for Mynou and confirm. Keep
Gatekeeper enabled.
</details>

<details>
<summary><strong>macOS asks whether Mynou may access a disk or a folder</strong></summary>

macOS asks the first time Mynou opens files on an external or network disk,
or in a protected folder such as Documents, and Mynou waits for your answer.
For the service, macOS asks about Mynou itself; for `mynou serve` in a
terminal, about the terminal app. Change your answer in **System Settings →
Privacy & Security → Files & Folders**.

macOS keeps that permission across updates. Releases are signed with Mynou's
own code-signing identity, a self-signed certificate, and macOS recognizes
each new version by it. It is not an Apple Developer ID, so Gatekeeper does
not trust it more; it only tells macOS that the update is the same Mynou.
`codesign -d -r- ~/.local/bin/mynou` shows it:

```text
designated => identifier "org.mynou.mynou" and certificate leaf = H"7ee5d5b53e3aefc1e65d52b3380220f353feb06f"
```

The first update to a signed release asks one last time, because macOS
remembered earlier versions by their exact code: allow it again, and later
updates keep it. A Mynou you build yourself is not signed with this identity,
so macOS asks again for each new build.
</details>

<details>
<summary><strong><code>command not found: mynou</code></strong></summary>

`~/.local/bin` is not on your `PATH`. Add this line to `~/.zshrc`, then open a
new terminal:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

Or call `~/.local/bin/mynou` directly.
</details>

<details>
<summary><strong>A search finds nothing</strong></summary>

Open **Settings → Indexers** to see the state of each source. Series also need
the TMDB catalog (turned on in **Settings → Plex & TMDB**, with its token).

A title that no indexer offers in an acceptable release yet, or that no indexer
could be asked about, stays **wanted**: it keeps its place, spends none of its
attempts, and survives restarts. Feeds and IRC announcements take a release for
it whenever one appears. Mynou also searches for it again, slowly, while
downloads are on: each title at most once per interval (6 hours by default,
from 1 hour to 30 days), at most 20 titles an hour (up to 120), spread evenly
over the hour so no indexer sees a burst, and the title waiting longest first.
A search that reached no indexer is tried again within the hour. Set these in
**Settings → Downloads → Wanted titles**; **Search now** on a wanted title
searches it at once.

A film is **not yet available** before its release: TMDB's earliest digital,
physical or TV release in any country, or its first cinema release plus a delay
(90 days by default, up to 730). Mynou neither searches for it nor takes a
release for it until then, and reads its dates again each week. Without TMDB,
or when TMDB has no dates, nothing holds a film back. Episodes are searched once
they air, as before. Errors after a release was found, such as a refused import
or `runtime_mismatch`, still fail and follow the usual retries.
</details>

<details>
<summary><strong>Who asked for a title, and why is it still waiting?</strong></summary>

**Activity** opens on what needs you, grouped by what holds each title back:
no release yet, every release refused (with the main reasons), not out yet, an
indexer that refused the download, a failed import, a retry ahead or a full
disk. Each group says what Mynou does next; each title can be searched now,
given a release chosen by hand, given up or excluded. The other tabs show what
is on its way, what arrived day by day (an upgrade shows the quality it
replaced) and the whole history. Every row names who or what asked: you, a
Plex friend's watchlist, a followed series, an IRC rule, a feed, an upgrade, a
replacement, a season pack or an import. Requests made before Mynou recorded
this show the most likely origin, drawn with a dashed outline.

Through the API, `GET /api/activity` takes `view` (`attention`, `progress`,
`arrived` or `all`), and optionally `group`, `origin`, `requester` (an account
ID), `kind` (`movie` or `episode`), `state`, `since` and `until` (Unix
seconds), `q` (text), `internal=1` (imports and other bookkeeping, left out by
default), `limit` (up to 500) and `offset`. It answers the rows with the
figures of each tab, group and origin, and what became of each requester's
titles. `GET /api/activity/timeline?job=ID`, or `?kind=movie&tmdb_id=N`,
`?kind=episode&tmdb_id=N&season=S&episode=E` or `?kind=series&tmdb_id=N`,
tells each version of a title from its request to the library.
</details>

<details>
<summary><strong>What does the Status page show?</strong></summary>

Whether everything runs, on its **Health** tab, and the log, on its **Logs**
tab (see where the logs are, below). **Attention** lists what stops Mynou
itself, such as a full disk or downloads turned off, then the groups of titles
that wait for you. **Services** shows the VPN, the BitTorrent client, Plex,
free space and updates. **Transfers** counts them by state, with their speeds,
the transfers whose tracker reports an error and the stalled downloads, and a
small chart of what was fetched over 12 weeks. **Sources** shows how each
indexer and IRC channel answers, and when one that failed is tried again.
**Background work** lists what Mynou does on its own: requests and transfers,
which never stop, then the indexer feeds, the cross-seed feeds, the wanted
titles, followed series, watchlists, library upgrades, IRC announces, the
cross-seed folder scan, season folders and the update check. Each says when
it runs next (**Next in 12 min**, **Running now**, or **Overdue** once it is
five minutes late), how often it runs, when it last did and how much waits;
or why it does not run: it is off, has nothing to do, waits for the VPN, or
tries again after a failure. Hover a line for the times on the clock. The
times move on by themselves while the page is open. Each line opens the page
where you act on it, such as the transfers whose tracker reports an error.
While something fails, such as a stalled queue or an indexer that does not
answer, a dot beside **Status** in the navigation says so on every page.
</details>

<details>
<summary><strong>Which films and episodes come out soon?</strong></summary>

The **Calendar** page shows them month by month. `GET /api/calendar/days`
takes `from` and `to` (days, `YYYY-MM-DD`, at most 42 days apart) and answers
what the page shows: each episode and film of the window with its `date` and
`state` (`library`, `downloading`, `wanted`, `missing` or `upcoming`), and
`undated`, how many titles it has no date for.

`GET /api/upcoming` lists them day by day: the episodes of followed series
that will air and the wanted films that will come out. It takes `from`
(a day, `YYYY-MM-DD`, today by default) and `days` (1 to 62, 14 by default). It
answers `from`, `to`, the monitored episodes that air and the wanted films
that come out in that window as `items`, sorted by day (each with `kind`,
`date`, `title` and `tmdb_id`, plus `season`, `episode`, `episode_title` and
`state` for an episode, or `year` and `job_id` for a film), up to 200
with `truncated` saying whether more were left out, and `films_later`, the
wanted films that come out after the window. It only reads the series
calendar and the activity rows Mynou already keeps.
</details>

<details>
<summary><strong>An IRC announce channel is invite-only</strong></summary>

Some private trackers invite you to their announce channel when you ask their
bot. Give the IRC source an invite command through `POST /api/settings`, such
as `"invite": {"nick": "Bot", "message": "invite {secret}", "secret_env":
"MYNOU_IRC_INVITE_KEY"}`, and save the key with `POST /api/secrets`. Once
registered and identified (SASL or NickServ), Mynou sends the message to the
bot with the key in place of `{secret}`, waits for its invitation up to
`timeout_secs` (10 seconds by default, at most 60), then joins. If the channel
still refuses the join, Mynou asks again three times, waiting longer each time,
then `GET /api/irc` shows the source's `last_error` (`invite_not_received`)
and the reason, and it tries again after the source's longest reconnect delay.
Without an invite command, the error is `invite_command_required`. The key is
never shown, logged or recorded.
</details>

<details>
<summary><strong>Why does an IRC source keep reconnecting?</strong></summary>

`GET /api/irc` shows each source's `health`. After a failed connection,
`last_error` gives its kind, such as `server_refused`, `timed_out`,
`connection_closed`, `tls_failed` or `invite_not_received`, and `reason` says
why in plain words, with the server's own text:

- `433 nickname in use: Nickname is already in use`
- `474 banned from channel: Cannot join channel (+b)`
- `ERROR: Closing Link: mynou[192.0.2.1] (Throttled: Reconnecting too fast)`
- `timed out while waiting for an answer to JOIN #announces, sent 30 s earlier: nothing received for 31 s (1 invite request sent to Bot, no INVITE received)`

`server_reply` keeps the last refusal or error the server sent. The log says
the same, and follows an invite command: each request sent, whether the
INVITE came before the join, and what the bot answered. It notes when JOIN is
sent, and what the server sends meanwhile that Mynou does not take as its
answer, such as a notice or a reply naming the channel. The server has 30
seconds to answer JOIN. When the server allows shorter nicknames (`NICKLEN`)
than the configured one, the log says so once: the server may shorten it,
and an invite bot may then not recognise Mynou. The server's text is cut to
200 characters, and passwords, keys and other secrets never appear.

After a connection that stayed 30 seconds in the channel, Mynou connects
again after `reconnect_min_secs` (1 second by default). After a failure it
waits at least 30 seconds, because servers often refuse a connection that
comes back from the same address sooner, and a VPN's address is shared; the
wait then doubles after each failure, up to `reconnect_max_secs` (60 seconds
by default, at most an hour), which also bounds those 30 seconds. A failure that
the configuration explains waits `reconnect_max_secs` at once. When the
server says that it throttles, counts too many connections or bans Mynou,
the next attempt waits at least 5 minutes.
</details>

<details>
<summary><strong>An IRC channel announces releases with a download link</strong></summary>

Some trackers announce each new release in a line that names it and links to
it, such as `New in Films: Name.2024.1080p.WEB-GRP (4 GiB, 0% off) shared by
someone https://tracker.example/details/123`. Give the IRC source an
`announcement_format` of type `release`, and Mynou hands each release to the
feed watch of one of your indexers, as if that indexer's feed had listed it:
the same wanted titles, library upgrades, profiles and duplicate checks
decide, and nothing is downloaded while downloads are off. For example:

```json
"announcement_format": {
  "type": "release",
  "indexer": "tracker",
  "pattern": "New in {category}: {title} ({size}, {freeleech}% off){*} https://tracker.example/details/{id}",
  "download_url": "https://tracker.example/download/{id}?key={key}",
  "secrets": { "key_env": "MYNOU_TRACKER_DOWNLOAD_KEY" },
  "categories": ["Films", "Series"]
}
```

The pattern is plain text with `{title}`, other `{fields}` in lowercase, and
`{*}` for text to skip. Text separates any two fields, and each field ends
where the text after it first appears. `download_url` fixes the tracker's host
and takes the pattern's fields, plus one placeholder for each entry of
`secrets`: `key_env` fills `{key}` with the value saved under that name with
`POST /api/secrets`. Mynou reads `size` (`1.5 GiB`, `700 MB`) and `freeleech`
(a percentage) when the pattern has them; with `categories`, it ignores the
other categories. The indexer, named by its `id`, must have its feed watched,
and announcements count only after its first poll. Such a source takes no
rules and reads one channel: give each other channel its own source and
nickname.

`sender` is the announcer, as `nick!user@host` or as a bare nickname that any
user and host may use, or a list of up to 4 of them. `POST /api/irc/preview`
with `source_id` and `text` shows what a line gives. `GET /api/irc` counts what
each source received, ignored and rejected, and `unexpected_sender` shows the
last prefix that used an announcer's nickname from another user or host.
Download links and their secrets are never shown or logged.

`GET /api/irc` also says how each source acquires: its `acquisition` is
`feed_watch` for such a source, `rules` for one that grab or request rules
route, and `none` while it acquires nothing, such as while downloads are off.
`automatic_acquisition` is true when any source acquires, `release_acquisition`
when one does through the feed watch, and `rule_routing` when rules route
announcements. Without rules, the routing scan stays off: in `GET /api/status`,
`inventory.irc` says `disabled` with a `reason`, and `feed_watch_sources`
counts the sources that acquire through the feed watch instead.
</details>

<details>
<summary><strong>Which releases are cross-seeded?</strong></summary>

With cross-seed discovery on for a source, Mynou looks there for other
releases of every complete transfer it seeds and seeds them from the same
files, read-only. It reads the source's feed, and searches it once for each
transfer: by name, a movie also by title and year, an episode by title and
number, and a season pack by its season. A candidate must be a v1 torrent
whose videos match local files byte for byte: the whole release, or a single
episode of a season pack you have. A release the source renamed, with the year
added or the codec spelled otherwise, qualifies when its title, year and
numbering agree and its stated size is within 5% of the transfer's. A
candidate found while its transfer is being checked waits for the check to
end. Other files it lacks, such as an `.nfo`
or a sample, are downloaded into its own folder up to **Settings → Downloads →
Cross-seed extras** (50 MB by default); video is never downloaded, and every
piece is verified before it is seeded. While the tracker of a new transfer
answers with an error, as a private tracker does until it lists a new upload,
Mynou asks it again every 7 seconds for 10 minutes, then every 30 seconds.

A private tracker may also refuse the `.torrent` of a fresh upload to
automated clients for some hours. When an indexer refuses a candidate's
`.torrent` with HTTP 403, Mynou asks for it again 6 hours later, and every 6
hours while the answer stays 403, through the indexer as any download, within
its pacing and the 8 downloads a pass allows each indexer. It stops when the
`.torrent` comes, and the candidate is then compared and added as usual; when
the indexer refuses it otherwise, such as with 404, which gives it up as any
refusal does; or when it no longer matches a complete transfer, or is already
here. Meanwhile neither the feed nor a search asks for that link again, and a
forced pass does not hurry it. Up to 128 candidates wait so, all indexers
together, also across a restart; past that, a 403 gives a candidate up at
once. `GET /api/cross-seed/discovery` lists them in `retries`, each with its
`indexer`, `trigger`, `source_transfer_id`, `attempts`, `first_refused_at` and
`next_retry_at`, and counts them in `retries_waiting`, overall and per
indexer with its `next_retry_at`; its `recent` outcomes show each such
refusal as `deferred` with the reason `link_refused_retry`.

Some sources refuse a search past a certain length, which the log shows as
`Cross-seed search refused (<indexer>, response_rejected): name query "…", 104
characters`. Set `max_query_chars` in that indexer's `cross_seed` section,
from 10 to 1000, for instance `"cross_seed": {"enabled": true,
"max_query_chars": 100}`: a longer search is cut between two words and keeps
its first words, title and numbering first. It only finds more releases,
which are still compared by title, numbering, size and files. Null, the
default, sends every search whole. A search a source refused is not sent to
it again for a day, whichever transfer would send it.

Such a cross-seed reads its source's files and goes with it. Set
`downloads.cross_seed_folder` to a folder of the download folder to make each
new cross-seed a torrent of its own instead: Mynou hard-links the source's
files into `<folder>/<torrent name>` and adds the torrent as
`POST /api/transfers` does. It checks the links where they are and seeds the
torrent once every piece is there, or leaves it paused; it keeps seeding after
its source is removed. Every file must then be one of the source's: nothing is
downloaded, and nothing is ever copied, so a folder on another disk than the
source's files skips the candidate (`other_disk`). Torrents added to a folder
can only lend their files this way.

`downloads.cross_seed_scan_folders` lists folders of the download folder, such
as one another client left its torrents in, and
`downloads.cross_seed_scan_interval_secs` how often Mynou lists them (from
3600 to 2592000; null, the default, never does). Each entry that no transfer
holds is searched by name on the sources that search, after the transfers. A
release of the same name whose files are all in the entry, each with its
length, is added where it is, and seeds once its check finds every piece.
Neither setting may name a folder that holds or lies in the library.
</details>

<details>
<summary><strong>Can an indexer only seed and cross-seed?</strong></summary>

Yes, for example while your ratio there is low: turn off **Download from this
indexer** in **Settings → Indexers**, or set `"downloads": false` on it:

```json
{"name": "Example", "kind": "torznab", "url": "https://indexer.example/api",
 "downloads": false, "cross_seed": {"enabled": true}}
```

Mynou then never uses it to get something new: searches for requests,
upgrades and season packs, releases picked by hand, its feed, and IRC
announcements looked up or downloaded from it all leave it out. Its transfers
keep seeding, and cross-seed discovery still reads its feed and searches it,
but cross-seeds a candidate only when every one of its files is already here:
nothing is downloaded, not even an `.nfo` within **Cross-seed extras**, and a
torrent hard-linked or found in a scanned folder never downloads a missing
piece, even once resumed or checked again. Other candidates are skipped as
`downloads_off`. `GET /api/indexers` and `GET /api/cross-seed/discovery` show
`"downloads": false`. With cross-seed discovery off too, the indexer only
keeps seeding, and the log says so at startup.
</details>

<details>
<summary><strong>Why was a release refused for its language?</strong></summary>

A profile's languages are all required, and they decide before the quality.
**Original language** is each title's own audio, as TMDB gives it: VO, MULTi
and VOSTFR always hold it; a release without a language tag counts unless the
title is French; FRENCH, VFF, VFQ and TRUEFRENCH count only for a French title.
A French dub alone of an English film is refused, and a profile with VFF and
Original language needs MULTi with VFF for an English film. Mynou keeps the
language with each title once TMDB gave it; while TMDB is off or does not
answer, only VO, MULTi and VOSTFR count. **Choose a release** and the Quality
page's **Try it** say for each release whether it holds the original audio.
</details>

<details>
<summary><strong>Plex does not show an imported title</strong></summary>

Plex and Mynou must see the library at the same paths. If Plex sees it under
another prefix, add a path mapping (`plex.path_mappings`) through
`POST /api/settings`.
</details>

<details>
<summary><strong>Where does an import go, and why was one refused?</strong></summary>

A title Plex already lists goes into its existing folder, and an episode into
the season folder that already holds its season (`Season 2`, `Specials`). A new
title gets `Title (Year)` and `Season 02`, with ` - ` in place of a colon.
When Plex's folder is outside your library folders, goes through a symbolic
link, or Plex lists the title in several folders, Mynou uses its own layout.
Subtitles of the release (`.srt`, `.ass`, `.ssa`, `.vtt`, `.idx`/`.sub`) are
named after the video with their language, such as `Film (2024).fr.srt` or
`Film (2024).en.forced.srt`; other files, like `.nfo`, are left out.

Before filing, Mynou compares the file's length with the runtime TMDB gives
and accepts 70% to 160% of it, so extended cuts pass. Outside that range the
import fails with `runtime_mismatch` and both lengths, nothing is written, and
the release is not picked again for that title. The job's **Files & quality**
tab, and `import_notes` in the API, say which folder was used and why, and
whether the length was checked.

Imports into one library folder take turns, as when several episodes of a
season pack finish together. An import waits up to 5 seconds for the one
before it; if that one is still copying, it keeps its download, spends none
of its attempts, and tries again 5 seconds later.
</details>

<details>
<summary><strong>Can I keep Mynou from ever fetching a title?</strong></summary>

Yes: exclude it. Open a film or a series in **Library** or **New request** and
choose **Exclude this film** or **Exclude this series**; a series page also
excludes the selected season, and each episode has its own button. The same
button lifts the exclusion. **Library → ⋯ → Exclusions** lists everything excluded
and how many of your friends' requests each exclusion holds back.

An exclusion wins over every way a title arrives: your requests and your
friends' watchlists, followed series, monitored films, searches, feeds, IRC
announces, season packs and upgrades. Excluding a series covers all its
seasons and episodes, future ones included, and excluding a season covers its
episodes. A request of an excluded title is refused (HTTP 409, "Excluded: …").
A friend's request stays recorded with the state `excluded` in
`GET /api/requesters/{id}` and starts nothing.

Excluding never deletes, moves or stops sharing anything. A request that has
not started yet is cancelled. One that is already downloading keeps its
torrent, which goes on seeding, but its files are never added to the library.
A file already in the library stays, and Mynou no longer upgrades it. A
season pack still serves the season's other episodes: Mynou downloads only the
files of episodes that are not excluded. A pack whose episodes are all
excluded, or a file that holds several episodes one of which is excluded, is
refused.

Lifting an exclusion brings back what was asked, without asking again:
requests the exclusion cancelled are queued again, and friends' requests that
waited start on the next pass.

Through the API, `POST /api/exclusions/control` takes up to 200 items:

```json
{"action": "add", "items": [
  {"kind": "movie", "tmdb_id": 101},
  {"kind": "series", "tmdb_id": 202},
  {"kind": "season", "tmdb_id": 303, "season": 2},
  {"kind": "episode", "tmdb_id": 303, "season": 1, "episode": 3, "title": "Some Series"}
]}
```

`kind` is `movie`, `series`, `season` or `episode`, and `tmdb_id` is the TMDB
identity of the film or the series. A season takes `season` (0 for
specials), and an episode takes `season` and `episode`. An item may also give
the `title` and `year` to show; without them, Mynou uses what it already knows
of the title. `{"action": "remove", "items": […]}` lifts exclusions. The
answer gives each item's `result` (`added`, `unchanged`, `removed` or
`absent`) and `requests`: how many were `cancelled`, `held` (downloading, kept
but never added), `restored` or `deferred` to the next pass because they were
being worked on. `GET /api/exclusions` lists exclusions with their `label`
and the `requests` and `requesters` they hold back, `limit` at a time (1 to
200, 100 by default), with `after` set to the previous page's `next`. Add
`kind` and `tmdb_id` to list one film's, or one series' with its seasons and
episodes.

An exclusion is not the same as an unmonitored episode of a followed series:
an unmonitored episode is only left out of automatic requests, while an
excluded one is never fetched, even when you ask for it.
</details>

<details>
<summary><strong>Can Mynou upgrade files another program put in the library?</strong></summary>

Yes, once adopted: `POST /api/library/adopt` with up to 100 `entries`, each a
`request` (the film or episode with its TMDB `tmdb_id`, a series' for an
episode), the file's `path` and the `release_title` it came from. Mynou checks
that the file is a video in a folder of your library, that an episode's file
names that one episode, and that the title matches, without touching the
file. Add `"apply": true` once the preview suits you. An adopted file is then
upgraded like an import, under its name, but only by a better resolution or
source (WEB-DL and WEBRip count as one), or by a higher score or a proper of
the same quality: a 2160p file is never replaced by a 1080p release. To leave better versions to feeds and IRC
announces, turn off `monitoring.search`.

Mynou also reads a few blocks of each file and its container, which takes up
to about a second a file on a hard disk. A damaged file is not adopted: its
entry answers `"action": "damaged"` with the `reason` and the `damage` found,
and the file stays where it is, for a replacement to take its place (see the
next question).
</details>

<details>
<summary><strong>A file in the library is damaged: can Mynou replace it?</strong></summary>

Yes. A file that lost part of its content, in a copy that failed for
instance, often keeps its size, but whole blocks of it read as zero bytes and
players stop or show nothing.

**Find them.** **Library → ⋯ → Damaged files → Check the library** reads every
video file in the movies and series folders, imported by Mynou or not; a
series page checks only that series with **Check for damaged files**. Mynou
reads the first 64 KiB block of each file and 64 more spread evenly up to its
end, at most about 4 MiB in 65 reads whatever its size, then reads its
container as an import does. A file is damaged when one of those blocks holds
only zero bytes, which compressed video never does, or when its container
cannot be read. Files are opened read-only and never changed. The check reads
one file at a time, then leaves the disk alone at least as long, so imports
and seeding keep at least half of it: on a hard disk, well under a second a
file. It can be cancelled and resumed where it stopped, but a restart forgets
it. Each damaged file is listed with the reason and, when Mynou can tell its
title (from its own library entry, or from the files beside it and its name),
a button that replaces it; a film or a season with several damaged files also
has **Replace all**.

**Replace them.** **Replace this file** on a film or an episode, **Replace
damaged files** on a season, or the buttons of **Damaged files** ask for a new
copy; nothing is ever replaced on its own. A film or an episode you name is
replaced even if it reads as sound; a season or a series replaces only the
files it finds damaged. A file Mynou does not know is first adopted where it
is. The release is chosen as an upgrade's, under the quality profile and the
exclusions, except that the same quality is enough: never a lower resolution
or source than the damaged file, never the link it came from, and its own
release only when no other one fits. With `series_packs` on, the damaged
episodes of a season of a followed series look for a season pack first. The
new copy downloads as any other: only while downloads are on, through the VPN
when torrents use one, and within the free-space guard and the limits. Then it
is checked the same way and imported: it takes the old file's name and place
only once it is complete and verified, and an old file of another name, such
as a `.mkv` for a new `.mp4`, is deleted only then. A replacement that fails or
is cancelled, or a new copy that is damaged too, leaves the old file as it
was; a damaged release is refused for the title.

Asking again for a file whose new copy failed for a reason other than its
release, such as a library folder another import held, goes on from what that
copy holds. A copy that was downloaded imports again from the download client,
with no search and no download, as long as its transfer is still there. A
season pack it came from stays a candidate for the episodes still to replace:
neither used up nor taken for the damaged file's own release, which is always
the release of the file in place. **Damaged files** follows each replacement;
a restart forgets the list, but a download already on its way goes on.

Through the API:

- `POST /api/library/check/control` with `{"action": "start"}` checks the
  whole library; add `"kind": "series"` or `"movie"`, `"tmdb_id"` and, for a
  series, maybe `"season"` to check one title. `{"action": "cancel"}` and
  `{"action": "resume"}` stop and resume it. `GET /api/library/check` gives
  its progress and the damaged files, `limit` at a time (1 to 200, 50 by
  default), with `after` set to the previous page's `next`; each file has a
  `replace` item to send as is.
- `POST /api/library/replace/control` with `{"action": "replace", "items":
  […]}` takes up to 100 items: `{"job_id": "…"}` for a library entry, or a
  `kind` (`movie`, `episode`, `season` or `series`) with the `tmdb_id` (a
  series' for its episodes) and the `season` and `episode` it needs, plus a
  `title`, `year` and `path` for a file Mynou does not know.
  `"action": "preview"` only lists the files, and `{"action": "cancel"}`
  cancels every replacement still on its way, or those its `ids` name. An
  excluded title is refused (HTTP 409, "Excluded: …"), and the request is
  refused while downloads are off. `GET /api/library/replace` lists the
  replacements, oldest first, with their `status`, `limit` at a time, with
  `after` set to the previous page's `next`.
</details>

<details>
<summary><strong>When does Mynou download a season pack?</strong></summary>

With **Settings → Automation → Prefer season packs** on (`series_packs`),
each time it searches for an episode of a season that has finished airing,
whoever asked for it: you, a watchlist, a followed series or a retry. While a
season airs, its episodes come one by one. The catalog says which it is, so
the request needs its TMDB identity.

The pack must pass the quality profile the episode is searched with. Mynou
reads the file lists of up to 8 packs per search, and takes the first one that
holds every episode of the season still waiting under that profile, else the
one that holds the most of them. Each of these requests then downloads only
its own file and goes where it was going; an episode you already have, in Mynou
or in Plex, stays as it is. Without a fitting pack, and for an episode the
packs lack, the episode is searched on its own. If the pack's link is refused,
its episodes are free again and look for another release.

"No fitting pack" counts only when TMDB, every indexer and the link of every
pack answered. Otherwise the season waits a minute and is searched once more;
then its episodes no longer wait. What a search found serves the whole season
for half the time set in **Search each title every**, or 10 minutes when an
indexer did not answer, so indexers are not asked again for each episode. A
retry asks them again after 10 minutes.

A pack that shows up in a feed sends the wanted episodes of its season back to
search at once. So does a release of a single wanted episode of a series Mynou
keeps, when no pack was looked for lately. What the feed offered is taken even
if the indexer's search does not list it yet.

A release you choose by hand for an episode is always taken as it is. A request
an IRC rule serves waits for its announces, and one with its own episode
numbering never takes a file of a pack, whose names follow the catalog's.

**Search a season pack**, on a season of a series page, looks for one at any
time, also with the setting off, for the episodes that are missing or still
wanted. The pack must hold the missing ones; a wanted one it lacks goes on
searching, and one Plex has meanwhile is left as it is.
</details>

<details>
<summary><strong>Can a season pack upgrade episodes I already have?</strong></summary>

Yes, for a tracked series. With `series_packs` on, a season pack from a feed,
from an IRC announce that joins one, or from monitoring's search upgrades the
season's library episodes, adopted or imported by Mynou, when it improves every
one of them under the rules of a single episode: one episode it would not
improve rejects the pack. Unmonitored episodes and those already upgrading are
left as they are. Mynou reads the pack's file list first and downloads only
the files of the episodes it upgrades; each replaces its episode once imported
and checked, and an episode missing from the pack, or whose file fails, keeps
its file. `POST /api/series/{id}/pack-upgrade` with a `season` searches on
demand; add `"apply": true` once the preview suits you. Nothing is read or
downloaded while downloads are off.
</details>

<details>
<summary><strong>Can Mynou seed torrents another client downloaded?</strong></summary>

Yes: `POST /api/transfers` with the `.torrent` file in Base64 as `torrent`
and the `folder` that holds its files, relative to the download folder: they
are looked for in `<folder>/<torrent name>`. Mynou checks them where they
are, only reading them, one torrent at a time and at most at the **Check
speed limit**, and remembers what it found: a restart checks nothing again
unless a file changed. A complete torrent then seeds, even with **Download
torrents** off; missing pieces download only while it is on. Mynou never
writes into a file that has other hard links, and deletes these files only
when you remove the transfer with its files. Add `"paused": true` to check a
torrent without seeding it, then resume it with `POST /api/transfers/control`
and `{"action": "resume", "ids": […]}`, up to 500 at a time; `pause`,
`recheck` and `remove` work the same way, and `remove` deletes the downloaded
files too with `"delete_files": true`.

In a folder you added a torrent to, that deletes only files the torrent lists,
then the folders left empty below that folder. A file stays when another
transfer uses the same path, until the last of them is removed with its files;
when it is in a library that lies in the download folder; or when nothing says
that it is the torrent's: it was not checked yet, has another size, was
replaced since the check, or the check found no valid piece in it. Files that
the transfer's own download made go even when no piece came, and so do empty
files under the torrent's names. Another hard link
of a deleted file keeps its data. The log says how many files went and how many
stayed, and why. If a file cannot be deleted, the transfer stays, paused, and
says so: remove it again.
</details>

<details>
<summary><strong>Can I see every transfer at once, as in a torrent client?</strong></summary>

Yes: **Transfers** lists them all in one table that sorts on any column and
filters by status, category or tracker, with the transfers whose tracker
reports an error in a group of their own. A transfer whose trackers answer
with an error, and none without, shows **Error** as its status and counts
with the errored ones; a paused one contacts no tracker, so it stays paused
unless its last answer was an error. Click a transfer to see its details,
select rows with the checkboxes, Shift or ⌘/Ctrl to pause, resume, check or
remove them together, and press `?` for the keyboard shortcuts.

A `×3` by a name says that three transfers seed the same data: a cross-seed
and its source, torrents added over the same files, or hard links of them.
Hover it for their trackers and since when; the details list them under
**Shared with**, marking the original download and its cross-seeds when
Mynou knows which is which, and the **Cross-seeded** status filter shows them
all. Mynou groups transfers whose files are at the same path, or are the same
file on disk (one device and inode, as its last check of them found), and a
cross-seed with the transfer whose files it reads.

Under **Trackers**, each host shows its transfers and how many of them are
only there, as `112 · 9 only`: no transfer that seeds the same data is on
another tracker host, so closing that tracker would lose them. Choose the
host, then **Only on this tracker** below it, to list them.

Scripts read the same rows with `GET /api/transfers/rows`, which takes
`state` (a status, `seed_only` or `cross_seeded`), `tracker`, `only` (`1`
keeps the transfers whose data is on their tracker host and no other; with
`tracker`, those only on that tracker), `tracker_status`, `category`, `q`,
`sort`, `order`, `offset` and `limit`; each row gives `shared_count`, the
other transfers that seed its data, `shared_group`, a key they share, and
`only_tracker`, and the reply gives `trackers`, each host's `total` and
`only` over every transfer, with every transfer whose
tracker reports an error (`tracker_errors`) and every running download that
receives nothing (`stalled`). `GET /api/transfers/{id}` lists them in
`shared_with`, each with its `id`, `tracker_host`, `name`, `added_at` and
`role` (`original`, `cross_seed` or null), and gives its own `shared_role`.
Tracker hosts never include the announce path, so passkeys stay private.
</details>

<details>
<summary><strong>Can a tracker see another client identity than Mynou's?</strong></summary>

Yes, for the trackers you name. Some private trackers accept only the clients
they list. Each entry of **Settings → Downloads → Client identity**, or of
`downloads.client_identities`, names tracker hosts and the identity those
trackers, and the peers of their torrents, see instead of Mynou's own:

```json
"client_identities": [
  {
    "trackers": ["tracker.example"],
    "user_agent": "ExampleClient/1.0",
    "peer_id_prefix": "-XX1234-",
    "client_name": "ExampleClient 1.0"
  }
]
```

- `trackers`: 1 to 64 host names, without scheme, port or path. A name also
  covers its subdomains: `tracker.example` matches `announce.tracker.example`.
- `user_agent`: the HTTP `User-Agent` of announces, 1 to 128 printable ASCII
  characters.
- `peer_id_prefix`: the start of the peer ID, 1 to 12 printable ASCII
  characters without spaces. Mynou completes its 20 bytes with letters and
  digits drawn from the random part it keeps in its state folder, so the peer
  ID stays the same across restarts.
- `client_name`, optional: the client name of the extension handshake (`v`);
  the user agent when it is absent.

Mynou ships no other client's identity: every value comes from this setting,
and the list is empty by default, so nothing changes until you fill it. A
torrent uses an entry as soon as one of its trackers matches: all its
announces, HTTP and UDP, and all its peer handshakes then carry that identity,
so a torrent never shows two peer IDs. When several entries match, the first
in the list wins and the log says so once. Other torrents keep Mynou's
identity. The list holds at most 16 entries, and saving refuses an invalid one
with the reason. A saved change applies without a restart, from the next
announce and the next peer connections; a tracker may still list the previous
peer ID until it times out. `GET /api/transfers/{id}` gives the
`client_identity` a transfer uses: `null` for Mynou's own, else the `index` of
its entry, from 0, and that entry's `trackers`.

Only these values change. The rest of an announce stays as Mynou sends it: the
order of its query parameters, `numwant=100`, a `key` of 8 hexadecimal digits
derived from the peer ID and the info hash, and its request headers and their
order. So do the extension handshake's other fields, such as `reqq` and the
extensions offered. Reading a magnet's metadata before its transfer exists
still uses Mynou's identity, and an announce URL whose host is an IPv6 address
never matches an entry.
</details>

<details>
<summary><strong>The VPN server stopped answering</strong></summary>

Open **Settings → VPN**. With several profiles, when a server stops answering
for a few minutes, Mynou moves to the next profile in the list, wrapping
around, and asks the new server for a forwarded port; peers and trackers are
then told the new port. Meanwhile torrents, and whatever else you send through
the VPN, wait: nothing uses your own connection instead. A lone profile gets
about fifteen minutes before Mynou gives up on it. Once every profile has
failed in a row, Mynou tries the list again after five minutes, then waits
twice as long each time, up to an hour; **Try again** starts at once. **Recent
switches** says when and why Mynou changed profile, and the arrows set the
order in which profiles are tried.
</details>

<details>
<summary><strong>A friend's watchlist is not read</strong></summary>

Open **Settings → Plex & TMDB → Friends**. Friends are off until you turn them
on, and the reason Plex gave shows under a friend whose watchlist cannot be
read, for example a private one. **Check now** reads your friend list again; a
friend who left it stops being read, and what was already requested stays.
</details>

<details>
<summary><strong>Where are the logs?</strong></summary>

In the interface: **Status**, in the navigation, then its **Logs** tab. The
newest records come first, and new ones appear at the top as Mynou writes
them. Choose **Errors**, **Warnings**, **Activity** or **Everything** (each
says how many records it holds; the address keeps your choice, as
`#status/logs/warn`), find a word with the search field (press `/` to go there,
Escape to empty it), and pick a source, or click the one on a record. The
timeline above the records shows when they were written, by level; point at a
bar to see what it holds, click it to go to its records. A record repeated
several times in a row shows once with its count; click the count to see each
one. Click **Live** to pause the list while you read; new records then wait
above it, as they do when you scroll down, and come in when you go back up.
The copy button beside a record copies it as the file writes it.

Over HTTP, `GET /api/logs?level=warn&limit=200&q=plex&source=requesters`
reads them (levels `error`, `warn`, `info`, `debug`; at most 1,000 records;
`q` finds text in the message or the source, whatever its case). The reply
also counts the records of each level, lists the sources, and holds a
`timeline` of at most 60 bars from the oldest record to now.

On disk they are in the data directory, under `logs/`: `mynou.log`, then
`mynou.1.log` to `mynou.4.log`, older. Each file holds at most 1 MiB, so these
take at most 5 MiB. What goes past them is archived, compressed, one file per
day (UTC) in `logs/archive/mynou-YYYY-MM-DD.log.gz`, kept 30 days and at most
100 MiB; the oldest days make room. Read an archived day with `gunzip -c`, or
open it on a Mac.
Each line reads `<UTC time> <LEVEL> <source>: <message>`. Tokens, passkeys, API
keys, passwords and cookies are replaced by `[redacted]` before anything is
written: every secret Mynou keeps, and what looks like one in URLs, headers and
IRC commands.

Under the launchd service, what the process prints itself, such as a crash
report, goes to `logs/output.log`; Mynou moves it into the log at start and
every minute, then empties it. A service installed by an earlier version is
switched over at its next start. The fixed-code journal in
`.mynou-service/events.log` stays as it was.
</details>

<details>
<summary><strong>Status shows an earlier figure, or a queue that looks late</strong></summary>

`GET /api/status` never waits for a store that a long operation holds, such as
an adoption or an exclusion pass. Its counters (`jobs`, `active`, `ready`,
`library`, `monitored_series`, `maintenance_error`, `torrents`,
`downloaded_bytes` and `uploaded_bytes`) then keep their last reading:
`stale` is true, `stale_fields` names them and `stale_read_at` says when they
were read. They are null only if the store has been busy since Mynou started.
The store's other readings say `busy`.

Each unit of `inventory` is a queue that a scan works through. `due` counts
its waiting work, `oldest_due_age_secs` says how long the oldest has waited,
and `last_completed_pass_age_secs` how long ago the scan last went through it.
Work due at once, such as a new request, records no due time:
`unknown_due_times` counts it, and while there is any, the oldest is not known
and both `oldest_due_at` and `oldest_due_age_secs` are null. To tell whether a
scan is late, compare that last age with `freshness_checkpoint_secs`, the most
time between two recorded passes. A unit with such a checkpoint and work due,
whose scan has completed no pass for `stalled_after_secs`, says `stalled`:
that is ten checkpoints and at least five minutes, or for `jobs` ten poll
intervals when `poll_interval_ms` is longer. Its `reason` says for how long
and, when Mynou knows, what holds it, such as the native client that the
request workers wait for or a folder that does not answer. A transfer stays due until it completes,
even while it downloads, is checked or waits for peers: a transfer whose swarm
has no seeder makes the oldest due age of `transfers` grow while its scan
keeps up. A unit that is off says `disabled`, and its `reason` says why.
`library` is the search for better versions of the films and episodes in the
library: it runs only with `monitoring.enabled`, `monitoring.search` and
downloads on.
</details>

<details>
<summary><strong>When does Mynou do its background work next?</strong></summary>

`GET /api/schedule` answers what **Background work** on the Status page
shows: `now`, the service's clock, and `tasks`, always in the same order:
`requests`, `feeds`, `cross_seed`, `wanted`, `series`, `library`,
`watchlists`, `transfers`, `irc`, `cross_seed_scan`, `season_folders` and
`update`. Each task has its `id`, a `label`, `interval_secs` (how often it
runs, null when no timer drives it), `last_run_at`, `last_outcome` (`ok` or
`failed`, or a feed's own outcome such as `rate_limited`), `next_run_at`,
`state` and `reason`. Times are Unix seconds, and null when there is none.
`state` is one of:

- `scheduled`: it runs at `next_run_at`. That time may be a little past: the
  loops look about once a minute.
- `running`: a pass runs now.
- `continuous`: always on, with no next time, such as the requests, the
  transfers or a connected IRC channel.
- `idle`: nothing to do until something comes; `reason` says what.
- `off`: off in the settings, or not running; `reason` says why.
- `waiting`: held by something else, such as the VPN or the checks at start;
  `reason` names it.
- `backoff`: it failed lately, and tries again at `next_run_at`.

While they are on, `feeds`, `cross_seed` and `irc` list their `sources` too,
one per indexer or channel, each with its `id`, `name` and the same fields:
the task runs next when its first source does. For `wanted`, `series` and
`library`, `interval_secs` is how often each title or series is looked at
again, and `next_run_at` when the first one is due, or the next turn of the
loop while some already are. The schedule only reads what Mynou keeps in
memory and its scheduling indexes: it never waits for a busy store, lists no
folder and reaches no network. `GET /api/irc` also gives each channel's
`health.retry_at`, when it connects again after a failure.
</details>

<details>
<summary><strong>Something is wrong: what do I send?</strong></summary>

A report: **Download a report** at the top of the Status page, or
`GET /api/report`. It is one `.tar` file, `mynou-report-YYYY-MM-DD.tar`, that
holds every log file, the 30 days of archive included; the Mynou version and
build, and the system it runs on; and what Mynou showed of its state when the
report was made (status, background schedule, settings, quality profiles,
VPN, update, jobs, transfers, library, series, sources, requesters and
statistics, as JSON). Tokens, keys and passwords are hidden there too.
`README.txt` inside sums it up. Attach the file to an issue, or send it to
whoever helps you.
</details>

<details>
<summary><strong>How do I upgrade or back up?</strong></summary>

Mynou updates itself, like Plex, unless you turn off **Update Mynou
automatically** in **Settings → Library**. It checks for a new release once a
day and installs it once no request is in progress, after backing up its
storage. If the new version cannot start, Mynou goes back to the previous
version and data. `mynou update` installs one now, the same way. Updates
keep the access to disks and folders you gave Mynou in macOS. For your own
backups, stop the service and copy the data directory (its `state/` and
`downloads/` folders, which also hold your settings) and your library.
</details>

<details>
<summary><strong>How do I uninstall Mynou?</strong></summary>

If you installed the service, remove it with `mynou service --action uninstall`
(with the same `--dir`, if any). Then delete `~/.local/bin/mynou`. Your
settings and data stay in the data directory until you delete it, and your
library stays where it is.
</details>

Still stuck? [Open an issue](https://github.com/alecerf/mynou/issues/new/choose),
without tokens, private paths or media names. What changed in each version is
in the [release notes](https://github.com/alecerf/mynou/releases).

## Build from source

With Rust 1.100.1, which `rust-toolchain.toml` pins, and no network access:

```sh
cargo build --release --offline --locked
```

The executable is `target/release/mynou`.

## Contributing and security

Bug reports and feature ideas are welcome through the
[issue forms](https://github.com/alecerf/mynou/issues/new/choose). Before
changing code, read [CONTRIBUTING.md](CONTRIBUTING.md): product code stays on
the Rust standard library, with no dependency and no external helper.
Everyone follows the [code of conduct](CODE_OF_CONDUCT.md).

Found a vulnerability? Do not open a public issue; follow
[SECURITY.md](SECURITY.md).

## License

No formal license: anyone may use Mynou for anything, without warranty. See
[LICENSE.md](LICENSE.md).
