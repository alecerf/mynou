## Fixed: A stop while native transfers open is no longer reported as a failure

When Mynou stopped, for instance to install an update, while its native client was still opening, the log said `ERROR Transfers did not start: Torrent operation stopped`, or `ERROR Startup validation failed: Torrent operation stopped` during the last startup stage. `/api/status` then reported startup and the native client as `failed` with that text. Nothing had failed: the stop cancels the opening on purpose, and the next start opens the transfers again.

Mynou now logs `Transfers were not opened: Mynou is stopping` at INFO and records no startup or client error. A real failure to open the transfers is still logged as an error and reported by status.

## Fixed: A stop during a request no longer spends one of its attempts

When Mynou stopped, to restart, to apply settings or to install an update, while a request worker was in the middle of a step, that step could fail because of the stop, for instance with `Torrent operation stopped`, `Processing interrupted` or a cancelled import. The request was then recorded as `failed`: one of its `max_attempts` attempts was spent, its error was the stop's, and its next attempt waited for the backoff. Repeated restarts could use up every attempt and leave a request failed with no automatic retry.

A step that ends in an error once Mynou is stopping is no longer counted. The request keeps its attempts and what the step had already saved, such as the chosen release or the transfer. Nothing of the stop is recorded on it, and it runs again as soon as Mynou starts. The log says `<title>: interrupted, Mynou is stopping; runs again at the next start` at INFO. A step that failed before the stop still counts, and no new step starts once Mynou is stopping.
