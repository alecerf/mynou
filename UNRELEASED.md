## Fixed: An update or a stop no longer hangs Mynou while storage does not answer

Installing an update stops Mynou cleanly, backs up its state and restarts it on the new version. When a file system call on a storage folder never returned, for instance while the system waited for a privacy permission, the stop waited for that call forever. The API closed, nothing was logged, the update was not installed, and only a forced restart of the service brought Mynou back.

- **Refused while storage does not answer.** `/api/update/install` now answers HTTP 503 with the code `storage_blocked` while calls on a storage folder have not returned for 30 s, and the update stays ready to install. Automatic updates wait for the storage to answer, and log once that they do.
- **Every stop has a deadline.** A stop for an update, a settings change or a shutdown waits at most 60 s for API requests, workers and native transfers. After that, a warning names the parts that did not stop and the folder kind whose calls are waiting, never a path, and Mynou goes on without them:
  - a shutdown exits;
  - a stop for an update restarts on the current version without installing, since the state backup needs the storage those calls wait on;
  - a settings change exits with an error, so that launchd starts Mynou again.

  If the process still runs some time after that, it ends itself. Transfer state is written to a temporary file and renamed into place, so a write cut short leaves the previous state whole.
- **Health and status keep answering while Mynou stops.** `/api/status` answers with `status: "stopping"`, what the stop is waiting for, and `storage_blocked`, until the process exits or restarts.
