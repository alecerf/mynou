## Fixed: macOS keeps Mynou's disk access across updates

Releases are now signed with Mynou's own code-signing identity, a self-signed certificate, instead of a signature tied to each build, so macOS recognizes a new version as the same Mynou. The access you gave Mynou to an external or network disk, or to a protected folder, now survives updates: macOS no longer asks again after each one, and Mynou no longer waits for that answer. The first update to a signed release asks one last time; allow it again.
