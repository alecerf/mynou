## Fixed: Applying settings no longer tells the trackers a transfer stopped

Applying new settings or restarting Mynou closes the torrent client and opens another one that takes over each tracker's schedule as the same peer. The closing client sometimes still sent `stopped` to the trackers of the transfers it was closing, and the client opened next then had to wait out each tracker's min interval before it was listed again. A closing client now sends no further announce.
