# ENGINE.PLACE.WBSps.ca

The placement engine: the Rust that manages the positions of the STAGE and the places and builds their busses (2.0 / 4.0 / 5.1 over MXL (Media eXchange Layer) flows).

| Crate | What it does |
|---|---|
| `rust/stage` | The STAGE (`/api/stage`) |
| `rust/venues` | The places (`/api/<place>`) |

The screen for it is [PLACE.STAGE.WBSps.ca](https://github.com/WardBeckSystems/PLACE.STAGE.WBSps.ca). The Audio Tap mounts this repository and runs the engine.

## Files

| File | What it holds |
|---|---|
| `rust/stage/src/lib.rs` | The STAGE's state, `GET`/`POST /api/stage`, the devices list and the start |
| `rust/stage/src/pan.rs` | The level, the width of a format, the pan and the sixteen home marks |
| `rust/stage/src/mix.rs` | The worker thread: the positions in, the three mixes out |
| `rust/stage/src/render.rs` | The mix of one block: a position panned into a master, then the MASTER LEVEL, on their ramps |
| `rust/stage/src/store.rs` | The settings in `stage.json` |
| `rust/stage/src/plugin.rs` | The plugin for the Tap host: the route, the signal path and the parameters |
| `rust/stage/build.rs` | Writes the plugin's endpoint catalogue |
| `rust/venues/src/lib.rs` | The state of the places, `GET`/`POST /api/<place>`, the picks, the zones' API and the start |
| `rust/venues/src/venue.rs` | The places, their size and sound, and the picked fields |
| `rust/venues/src/pan.rs` | The pan of each place, the delay, the distance gain and the room send |
| `rust/venues/src/marks.rs` | The sixteen home marks of each place |
| `rust/venues/src/zones.rs` | The PA zones: their state, flows, names and first places |
| `rust/venues/src/limiter.rs` | The limiter of each zone: the M466's (Plugin-Core inserts M466L), then a hard ceiling |
| `rust/venues/src/room.rs` | The reverb of the rooms and the hall |
| `rust/venues/src/mix.rs` | The worker thread of each place: positions, delay, room, mix and zones |
| `rust/venues/src/store.rs` | The settings in `venues.json` |
| `rust/venues/src/plugin.rs` | The plugin for the Tap host: one route for each place, the devices and the signal path |
| `rust/venues/build.rs` | The build step of the plugin |
| `rust/stage/tests/golden.rs` | The golden-file test of the sound (see [TEST.md](TEST.md)) |
| `rust/stage/tests/golden/` | The stored responses of `golden.rs` (one file per case) |
