## Fixed: A stop while native transfers open is no longer reported as a failure

When Mynou stopped, for instance to install an update, while its native client was still opening, the log said `ERROR Transfers did not start: Torrent operation stopped`, or `ERROR Startup validation failed: Torrent operation stopped` during the last startup stage. `/api/status` then reported startup and the native client as `failed` with that text. Nothing had failed: the stop cancels the opening on purpose, and the next start opens the transfers again.

Mynou now logs `Transfers were not opened: Mynou is stopping` at INFO and records no startup or client error. A real failure to open the transfers is still logged as an error and reported by status.
