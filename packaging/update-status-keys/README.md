Each file here is a statement, signed by a release key, that another key may sign
the update statuses of one turn. The file is named after that turn, and the newest
one counts. `scripts/release-status delegate` writes them, and nothing is built
from them. Keep the older ones: they show which keys must not get another turn.
See [The status key](../../docs/releasing.md#the-status-key).
