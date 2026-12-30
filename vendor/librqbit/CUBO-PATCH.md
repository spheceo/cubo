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
  An advancing playback session can set a file-relative reserve on a
  single reader. Extend only its background queue, within the supplied
  range. Ignore that extension with competing readers or after a seek
  outside the reserve. The range never overrides the HTTP read limit.
  Release the piece tracker before looking up peers after file selection
  changes. A peer requester can hold the peer lock while taking the tracker.
- A file selection change preserves received blocks. Keep pieces with
  pending writes or verification out of the queue. A prefetch can release
  and a new session reselect the same episode between two blocks of a
  piece. Losing the earlier blocks at that point prevents verification.
  Abandoned transfers and hash failures still clear their partial state.
- While a reader is open and no live peers remain, retry a recent
  contributor at the initial jittered delay. Only a verified piece
  extends that peer's grace period of 270 seconds. This matches Core's
  maximum reserve. Keep ordinary backoff for unproven peers and
  non-streaming downloads.
- `storage/filesystem/window.rs` assigns whole pieces to temporary slots
  before writing and makes them readable only after verification. Invalidate
  the previous occupant before reusing a slot. Check ownership under the
  slot lock during reads, including uploads. A lost piece makes a stream
  wait again. `read_verified` allows caption reads without adding demand.
- The first reservation on a new window sees the verified byte count
  from the tracker. Deduct it from the per-torrent durable allowance.
  Charge new boundary writes and resume promotions before I/O. Keep
  retrying a partial boundary in the same backing file. After the
  allowance is spent, route new openings and file boundaries through the
  shared slots too. Never promote part of a piece spanning two files.
- `bitv.rs` masks temporary pieces from every snapshot. Only promote a
  piece after writing the whole piece to its durable location. On pause
  release the window, clear the corresponding have bits and flush the last
  partial batch. See [storage](../../docs/storage.md) and `just soak-window`.

When upgrading rqbit, port these extensions and run the workspace tests and
the local-swarm playback soak (`just soak`).
