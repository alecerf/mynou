## Fixed: Season packs first, whoever asked

**Prefer season packs** only worked for followed series. Episodes a Plex
watchlist or you asked for were searched one by one, and so were those of a
followed series as soon as one episode of the season was already waiting.

Now every search of an episode tries a pack first, once its season has finished
airing: watchlists, requests by hand, followed series, wanted episodes searched
again and retries. One pack serves all the episodes of the season that still
wait, each with only its file. Without a fitting pack, each episode is searched
on its own, as before; and when the pack's link is refused, its episodes look
for another release instead of staying failed.

**Search a season pack** also serves the episodes that are already wanted; it
said that nothing was missing. An episode on a pack can be given another release
by hand.

Once an episode has taken its file this way, older versions of Mynou cannot
read its request: do not go back to one.
