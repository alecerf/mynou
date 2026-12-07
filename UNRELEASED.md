## Fixed: A storage volume that stops answering no longer hangs the API silently

When a file system call on the download folder, the library or the transfer state folder never returned, for instance on an unresponsive volume or while the system waited for a privacy permission, the transfer and library pages could wait forever with nothing in the log. Mynou now notes these calls: after 30 s it logs one warning naming the folder kind and how long its calls have waited, never a file, and logs again when they return. `/api/status` gives the same in `storage_blocked`, or `null`, and the dashboard shows an alert.

`/api/transfers`, `/api/transfers/rows`, `/api/transfers/<id>` and `/api/library/titles` now give up after a few seconds behind a call that does not return, and answer HTTP 503 with a `code`: `storage_blocked` when a folder is not answering, `busy` otherwise. Free space is read on its own thread, so a volume that does not answer leaves it empty instead of holding the page.

While native transfers are wanted but not open yet, transfer endpoints now answer HTTP 503 `Native transfers are starting` with the reason, such as waiting for startup validation or for the VPN, instead of calling them disabled. `/api/status` gives this phase in `native_client`.
