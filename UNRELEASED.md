## Fixed: An indexer's switch in Settings takes effect

An indexer's switch in Settings only counted when the indexer was first added.
Switched off later, it was still searched; added switched off, it was never
searched once switched on, even after a restart. The switch now applies each
time settings are saved and at startup. A switched-off indexer is no longer
asked, nor counted among the indexers that did not answer. On the first start
after this update, each indexer follows its switch, even one paused or enabled
through the API.
