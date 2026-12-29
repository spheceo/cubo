# Cubo rqbit extensions

Based on the published `librqbit` 9.0.1 crate from
https://github.com/ikatson/rqbit (Apache-2.0). The original crate sources
remain under that license.

Cubo exposes each managed torrent's verified piece bitfield for the player's
download bar and can persist that bitfield by info hash without restoring the
whole rqbit session. On restart, Cubo re-adds saved torrent metadata and rqbit
checks representative pieces before trusting the saved bitfield. Deleting a
torrent's files also removes its bitfield.

For streaming, which upstream leaves to one peer per piece:

- `piece_tracker.rs`: pieces an open stream reads next are shared between all
  peers block by block (`pick_urgent_block`), late blocks are requested again
  from faster peers, requests in flight follow each peer's speed
  (`request_window`), and pieces ahead of open streams are queued before the
  rest. Contributors to a shared piece with a bad hash must prove themselves
  alone before one is banned. The rules are unit tested in that file. This
  crate is not a workspace member, so run `cargo test --lib` in a copy of
  this folder outside the repo.
- `torrent_state/live`: requesters ask for urgent blocks first and wake every
  250 ms while a stream is open; duplicate blocks are cancelled; the piece
  record is flushed every 2 s instead of every 16 MiB.
- `dht_utils.rs`, `session.rs`: a magnet's metadata can be raced against a
  `.torrent` from elsewhere (`AddTorrentOptions::torrent_file`), checked
  against the info hash.
- A paused torrent remembers the peers that delivered and dials them first
  when it resumes (`known_peers`).
- An open file stream no longer holds a blocking permit for its whole life.
  Writing received chunks needs the same 8 permits, so 8 streams waiting for
  pieces stopped every download.
- The incoming listener handles failed handshakes instead of leaving the
  others unanswered until the next connection.

Cubo's `FilesystemStorageFactory::for_streaming` opts into bounded reads.
Leave normal downloads and seeders on the general scheduler.

- Requests follow open readers (16 MiB each, 8 MiB urgent). Keep idle
  peers available between requests without downloading the remaining file.
  Release the piece tracker before looking up peers after file selection
  changes. A peer requester can hold the peer lock while taking the tracker.
- `storage/filesystem/window.rs` assigns whole pieces to temporary slots
  before writing and makes them readable only after verification. Invalidate
  the previous occupant before reusing a slot. Check ownership under the
  slot lock during reads, including uploads. A lost piece makes a stream
  wait again. `read_verified` allows caption reads without adding demand.
- `bitv.rs` masks temporary pieces from every snapshot. Only promote a
  piece after writing the whole piece to its durable location. On pause
  release the window, clear the corresponding have bits and flush the last
  partial batch. See [storage](../../docs/storage.md) and `just soak-window`.

When upgrading rqbit, port these extensions and run the workspace tests and
the local-swarm playback soak (`just soak`).
