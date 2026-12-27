# The engine crate

- An error keeps its class across every layer: damage stays damage naming its page, a refusal
  stays a refusal naming what it refused, a cancellation and a limit stay theirs. A layer's
  `Broken` holds only its own causes or the lower layer's `Broken`, and a `Rot` only `Rot`; lift
  every other lower error through the layer's exhaustive `From`. Only a fact the engine built in
  memory and found false is `Broken`. Never write a wildcard arm that builds a `Broken`; the
  ratchet row `wildcard_broken` of `lint/rules.toml` counts them and only falls.
- The api layer answers a client, so a case the checker or the wire accepts gets the refusal or
  the work it names there, never a `Broken`. The ratchet row `api_broken` counts each `Broken`
  variant the api layer names as a value, per file, and only falls.
- Reach the engine only through `Gated<Engine>::enter`, which marks the thread as running engine
  code: a panic while marked ends the process before any latch, transaction or hold is released.
  Never hold an `Arc<Engine>` or `Weak<Engine>`; the lint rows `engine_handles` and
  `gated_detach` refuse them. Run code the embedder supplied (a host function body, an observer
  `Waker`) under `adtb_sys::outside::outside()`, so its panic stays the embedder's, and hold what it
  drops in `adtb_sys::outside::Embedded`.
- A call the embedder's code makes on its own database never waits for its own thread. Before a wait
  for what a statement, command or job may hold while it runs such code, ask
  `write::Database::outside_own_work` or a kin of it in `write/underway.rs`, which refuses the call
  naming that work. A command or a job names itself by `running`. Whether a call is made within
  another is a fact of one database: ask `within_own_work` of that database, never the thread
  alone. A metrics callback runs within no work, on a thread a close, a switch and a compaction
  wait for: wait for it only by `Daemon::pause` or `Daemon::stop`, which never wait for the
  calling thread, and ask `Daemon::in_step` before a wait for a thread that stops it, as
  `Engine::closing_alone` does.
- A wait for what another call, a transaction, a job or the program's code holds goes through
  `write::Database::pause` or a kin of it, which takes a `Stop`: the call's deadline, its cancel
  and the 8 seconds it may wait within work that holds another database. Make the stops of a call
  once, as it begins, and pass them down to each wait; `Stop::here` and `Stop::parking` are for the
  engine's own work and for a call that takes no options. Say in each wait what it waits for. The
  ratchet row `raw_parks` counts each park that goes another way, and `own_stops` the stops made in
  place.
- Shut an engine only by `Engine::shut`, which asks `waits_to_close` how long its thread may wait:
  not at all within work of its own database, and bounded within work that holds another. A caller handles `Shut::Refused` by `Handle::shut_aside`. The last reference to an engine goes
  through `Last::last`, so no drop comes to a wait another way.
- A stop of a `Daemon` waits for its thread whichever stop came first, so keep a daemon where a
  later stop finds it: never take it out to stop it, and hand a callback's daemon that runs on
  through a switch to the successor.
