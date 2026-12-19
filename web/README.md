# farwire-web: the session code in a browser

The web mixer on the Nanofax site (`mixer/` in mike-boodoo.github.io) joins farwire
sessions from a browser. This crate is the part of it that is farwire: core's own
`peer.rs`, `crdt.rs`, `room.rs`, `audio.rs` and `midi.rs`, included by path
(`src/lib.rs`) and compiled to WebAssembly, so a browser follows exactly the rules every
plugin follows. Nothing here reimplements them.

`WebSession` wraps a `Peer`: the page opens a WebSocket to the relay (`wss://…`, the
endpoint plugins use), sends what `onConnected()` and `tick()` return, and passes what
arrives to `receive()`. The bytes are the relay's ordinary length-prefixed frames, so the
relay needs no changes. Short-code lookups and claims are one-shot connections, as in
`net::Client` (`lookupFrame`, `registerFrame`, `parseReply`).

It has its own `[workspace]`, so the plugin's workspace, CI and installers never build it.

    cargo test                          # native tests: join by link, knock and be let in
    ./build.sh ../../mike-boodoo.github.io/mixer/pkg

`build.sh` needs `rustup target add wasm32-unknown-unknown` and
`cargo install wasm-bindgen-cli --version <wasm-bindgen's version in Cargo.lock> --locked`.
Rebuild and commit the site's `mixer/pkg/` when core's session code changes; a browser
on an older build still interoperates as long as the wire format does.
