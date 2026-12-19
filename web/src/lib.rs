//! farwire's session code in the browser.
//!
//! The session modules are core's own source files, compiled here a second time for
//! `wasm32-unknown-unknown`: the replica (`peer`), its signed CRDT (`crdt`), rooms,
//! links, codes and encryption (`room`), the audio codec and effects (`audio`) and MIDI
//! (`midi`). Nothing is reimplemented, so a browser in a session follows exactly the
//! rules every plugin follows. The parts of core that need sockets, threads or files
//! (the relay, TLS, modules, updates) are left out: the page connects to the relay over
//! a WebSocket itself (`wss://…`, the same endpoint plugins use) and hands the bytes in
//! and out of [`WebSession`].
//!
//! Bytes on the WebSocket are the relay's ordinary stream: frames encoded with bincode,
//! each with a 4-byte little-endian length in front, exactly as `core/src/net.rs` writes
//! them. The relay treats a browser like any other DAW.

#[path = "../../core/src/audio.rs"]
pub mod audio;
#[path = "../../core/src/crdt.rs"]
pub mod crdt;
#[path = "../../core/src/midi.rs"]
pub mod midi;
#[path = "../../core/src/peer.rs"]
pub mod peer;
#[path = "../../core/src/room.rs"]
pub mod room;

use crdt::{Actor, FxKind, Identity, OpId};
use peer::{Frame, Peer, RoomStatus};
use room::JoinTarget;
use serde_json::{json, Value};
use wasm_bindgen::prelude::*;

/// The same cap as the relay's (`core/src/net.rs`).
const MAX_FRAME: usize = 256 * 1024 * 1024;

/// farwire's public relay: what a bare code is looked up on, as in the plugin.
pub const PUBLIC_RELAY: &str = "wss://farwire-relay.onrender.com";

// ---- frames on the wire -------------------------------------------------------------

/// One frame as the relay expects it: length, then bincode.
pub fn encode(frame: &Frame) -> Vec<u8> {
    let body = bincode::serialize(frame).expect("frame serializes");
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Splits complete frames off the front of `buf`, leaving a partial one in place.
/// `Err` when the stream is damaged (too big, or not a frame), and the connection should be dropped.
pub fn split_frames(buf: &mut Vec<u8>) -> Result<Vec<Frame>, String> {
    let mut frames = Vec::new();
    let mut at = 0;
    loop {
        let rest = &buf[at..];
        if rest.len() < 4 {
            break;
        }
        let len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        if len > MAX_FRAME {
            return Err("frame too large".into());
        }
        if rest.len() < 4 + len {
            break;
        }
        match bincode::deserialize::<Frame>(&rest[4..4 + len]) {
            Ok(f) => frames.push(f),
            // A frame kind this build doesn't know (from a newer plugin): skip it, as plugins do.
            Err(_) => {}
        }
        at += 4 + len;
    }
    buf.drain(..at);
    Ok(frames)
}

// ---- ids as text ------------------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    room::parse_room_hex(s)
}

/// `lamport.actorhex.replica`: an op id the page can hand back.
pub fn op_text(id: &OpId) -> String {
    format!("{}.{}.{}", id.lamport, hex(&id.actor), id.replica)
}

pub fn parse_op(s: &str) -> Option<OpId> {
    let mut parts = s.split('.');
    let lamport = parts.next()?.parse().ok()?;
    let actor = unhex32(parts.next()?)?;
    let replica = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some(OpId { lamport, actor, replica })
}

fn fx_kind(s: &str) -> Option<FxKind> {
    match s {
        "gain" => Some(FxKind::Gain),
        "lowpass" => Some(FxKind::LowPass),
        "highpass" => Some(FxKind::HighPass),
        _ => None,
    }
}

fn fx_name(k: FxKind) -> &'static str {
    match k {
        FxKind::Gain => "gain",
        FxKind::LowPass => "lowpass",
        FxKind::HighPass => "highpass",
    }
}

fn err(e: impl std::fmt::Display) -> JsError {
    JsError::new(&e.to_string())
}

// ---- free functions for the page ---------------------------------------------------

/// What someone pasted: `{"invite":{relay,room,secret}}`, `{"code":{relay,code}}` or `{"error":…}`.
/// A code without a relay is on farwire's public relay, as in the plugin.
#[wasm_bindgen(js_name = parseJoin)]
pub fn parse_join(input: &str) -> String {
    let v = match room::parse_join(input) {
        Ok(JoinTarget::Invite(i)) => json!({"invite": {"relay": i.relay, "room": room::room_hex(&i.room), "secret": room::b32(&i.secret)}}),
        Ok(JoinTarget::Code { relay, code }) => json!({"code": {"relay": relay.unwrap_or_else(|| PUBLIC_RELAY.into()), "code": code}}),
        Err(why) => json!({"error": why}),
    };
    v.to_string()
}

/// `wss://host` for a relay address; `null` when a browser can't reach it (plain TCP or TLS relays).
#[wasm_bindgen(js_name = websocketUrl)]
pub fn websocket_url(relay: &str) -> Option<String> {
    let r = relay.trim();
    let lower = r.to_ascii_lowercase();
    if lower.starts_with("wss://") || lower.starts_with("ws://") {
        Some(r.trim_end_matches('/').to_string())
    } else {
        None
    }
}

#[wasm_bindgen(js_name = publicRelay)]
pub fn public_relay() -> String {
    PUBLIC_RELAY.into()
}

/// First (and only) frame of a one-shot connection asking which room a short code is.
#[wasm_bindgen(js_name = lookupFrame)]
pub fn lookup_frame(code: &str) -> Vec<u8> {
    encode(&Frame::Lookup { code: code.to_string() })
}

/// One-shot request claiming a short code for a room this page hosts.
#[wasm_bindgen(js_name = registerFrame)]
pub fn register_frame(code: &str, room_hex: &str) -> Result<Vec<u8>, JsError> {
    let room = unhex32(room_hex).ok_or_else(|| err("bad room id"))?;
    Ok(encode(&Frame::Register { code: code.to_string(), room }))
}

/// The answer to a one-shot request: `{"resolved": room hex | null}`, `{"registered": bool}`,
/// or `{}` while it hasn't all arrived.
#[wasm_bindgen(js_name = parseReply)]
pub fn parse_reply(bytes: &[u8]) -> String {
    let mut buf = bytes.to_vec();
    let frames = split_frames(&mut buf).unwrap_or_default();
    let v = match frames.into_iter().next() {
        Some(Frame::Resolved { room }) => json!({"resolved": room.map(|r| room::room_hex(&r))}),
        Some(Frame::Registered { ok }) => json!({"registered": ok}),
        Some(Frame::Sessions { sessions }) => json!({"sessions": sessions.iter().map(|s| serde_json::from_str::<Value>(&s.to_json()).unwrap_or(Value::Null)).collect::<Vec<_>>()}),
        _ => json!({}),
    };
    v.to_string()
}

/// One-shot request for the relay's public sessions matching `query`.
#[wasm_bindgen(js_name = browseFrame)]
pub fn browse_frame(query: &str) -> Vec<u8> {
    encode(&Frame::Browse { query: query.to_string() })
}

#[wasm_bindgen(js_name = newCode)]
pub fn new_code() -> String {
    room::new_code()
}

/// `farwire+wss://host/c/123-456-7890`.
#[wasm_bindgen(js_name = codeLink)]
pub fn code_link(relay: &str, code: &str) -> String {
    room::code_link(relay, code)
}

/// A new identity's 32-byte secret. Keep it to stay the same person across visits.
#[wasm_bindgen(js_name = newIdentity)]
pub fn new_identity() -> Vec<u8> {
    Identity::generate().secret().to_vec()
}

#[wasm_bindgen(js_name = actorOf)]
pub fn actor_of(secret: &[u8]) -> Result<String, JsError> {
    let s: [u8; 32] = secret.try_into().map_err(|_| err("an identity is 32 bytes"))?;
    Ok(hex(&Identity::from_secret(&s).actor()))
}

// ---- one session -----------------------------------------------------------------

/// This browser in one farwire room.
#[wasm_bindgen]
pub struct WebSession {
    peer: Peer,
    /// The identity's secret, to sign a public listing.
    secret: [u8; 32],
    relay: String,
    room_hex: String,
    /// The invite link, for the host and anyone who joined with it.
    link: Option<String>,
    inbox: Vec<u8>,
}

#[wasm_bindgen]
impl WebSession {
    /// Joins a room. `secret` is the invite link's secret (after `#`); without it (joined
    /// by code) this browser knocks and waits for the host to let it in.
    #[wasm_bindgen(js_name = join)]
    pub fn join(identity: &[u8], relay: &str, room_hex: &str, secret: Option<String>) -> Result<WebSession, JsError> {
        let id = identity_from(identity)?;
        let room_id = unhex32(room_hex).ok_or_else(|| err("bad room id"))?;
        let secret = match secret.filter(|s| !s.is_empty()) {
            Some(s) => Some(room::unb32(&s).ok_or_else(|| err("the link's secret is damaged"))?),
            None => None,
        };
        let link = secret.map(|secret| room::Invite { relay: relay.to_string(), room: room_id, secret }.to_link());
        let me = id.secret();
        Ok(WebSession { peer: Peer::open_room(id, room_id, secret), secret: me, relay: relay.into(), room_hex: room_hex.into(), link, inbox: Vec::new() })
    }

    /// Starts a new room hosted by this browser.
    #[wasm_bindgen(js_name = host)]
    pub fn host(identity: &[u8], relay: &str, name: &str) -> Result<WebSession, JsError> {
        let id = identity_from(identity)?;
        let me = id.secret();
        let name = if name.trim().is_empty() { "farwire session" } else { name.trim() };
        let (peer, mut invite) = Peer::create_room(id, name);
        invite.relay = relay.to_string();
        let room_hex = room::room_hex(&invite.room);
        Ok(WebSession { peer, secret: me, relay: relay.into(), room_hex, link: Some(invite.to_link()), inbox: Vec::new() })
    }

    #[wasm_bindgen(getter)]
    pub fn relay(&self) -> String {
        self.relay.clone()
    }

    #[wasm_bindgen(getter, js_name = roomId)]
    pub fn room_id(&self) -> String {
        self.room_hex.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn link(&self) -> Option<String> {
        self.link.clone()
    }

    /// What to send right after the WebSocket opens: the room's Hello, then everything
    /// this browser has authored (the relay stores each frame once, so resending is safe).
    #[wasm_bindgen(js_name = onConnected)]
    pub fn on_connected(&mut self) -> Vec<u8> {
        self.inbox.clear();
        self.peer.outbox.clear();
        let mut out = encode(&Frame::Hello { room: self.room_hex.clone() });
        for f in self.peer.authored() {
            out.extend(encode(f));
        }
        out
    }

    /// Bytes from the WebSocket. Returns false when the stream is damaged (reconnect).
    pub fn receive(&mut self, bytes: &[u8]) -> bool {
        self.inbox.extend_from_slice(bytes);
        match split_frames(&mut self.inbox) {
            Ok(frames) => {
                for f in frames {
                    self.peer.handle(f);
                }
                true
            }
            Err(_) => {
                self.inbox.clear();
                false
            }
        }
    }

    /// Call often while connected: joins or knocks when needed (`name` is what the host
    /// sees on a knock) and returns the bytes to send.
    pub fn tick(&mut self, name: &str) -> Vec<u8> {
        let name = if name.trim().is_empty() { "someone" } else { name.trim() };
        self.peer.ensure_membership(name);
        let mut out = Vec::new();
        for f in self.peer.outbox.drain(..) {
            out.extend(encode(&f));
        }
        out
    }

    /// Changes whenever anything the page shows may have changed.
    #[wasm_bindgen(getter)]
    pub fn version(&self) -> String {
        let live: u64 = self.peer.takes.values().filter(|t| !t.lossless).map(|t| t.samples.len() as u64).sum::<u64>()
            + self.peer.live_in.values().map(|l| l.frames).sum::<u64>();
        format!("{}:{}:{}:{}", self.peer.session.version, self.peer.blob_version, self.peer.knocks.len(), live)
    }

    /// The session as JSON: room, people, knocks, channels with their takes and shared effects.
    pub fn state(&self) -> String {
        let s = &self.peer.session;
        let me = self.peer.actor();
        let status = match self.peer.room_status() {
            RoomStatus::Unscoped => "unscoped",
            RoomStatus::Loading => "loading",
            RoomStatus::WaitingForHost => "waiting",
            RoomStatus::NotJoined => "joining",
            RoomStatus::Member => "member",
            RoomStatus::Removed => "removed",
        };
        let room = s.room.as_ref().map(|r| {
            json!({
                "id": room::room_hex(&r.id),
                "name": r.name,
                "host": hex(&r.host),
                "hostName": s.name_of(&r.host),
            })
        });
        let members: Vec<Value> = s.room.as_ref().map_or(Vec::new(), |r| {
            r.members
                .iter()
                .map(|(a, via)| {
                    json!({
                        "actor": hex(a),
                        "short": crdt::short_id(a),
                        "name": s.name_of(a),
                        "via": format!("{via:?}").to_lowercase(),
                        "removed": s.is_removed(a),
                        "me": *a == me,
                    })
                })
                .collect()
        });
        let knocks: Vec<Value> = self.peer.knocks.iter().map(|(a, n)| json!({"actor": hex(a), "short": crdt::short_id(a), "name": n})).collect();
        let channels: Vec<Value> = s
            .channels
            .iter()
            .map(|(cid, ch)| {
                let fx: Vec<Value> = s
                    .fx_chain(cid)
                    .iter()
                    .map(|f| json!({"id": op_text(&f.id), "kind": fx_name(f.kind), "author": s.name_of(&f.author), "mine": f.author == me, "params": f.params}))
                    .collect();
                let takes: Vec<Value> = ch
                    .takes
                    .iter()
                    .map(|(tid, t)| {
                        let have = if ch.midi {
                            self.peer.midi_takes.get(tid).map_or(0, |m| m.events.len())
                        } else {
                            self.peer.takes.get(tid).map_or(0, |a| a.samples.len())
                        };
                        let lossless = if ch.midi {
                            self.peer.midi_takes.get(tid).map_or(false, |m| m.lossless)
                        } else {
                            self.peer.takes.get(tid).map_or(false, |a| a.lossless)
                        };
                        json!({
                            "id": op_text(tid),
                            "start": t.start_sample,
                            "rate": t.sample_rate,
                            "len": t.end.map(|(l, _)| l),
                            "recording": t.end.is_none(),
                            "have": have,
                            "lossless": lossless,
                        })
                    })
                    .collect();
                json!({
                    "id": op_text(cid),
                    "name": ch.name.value,
                    "owner": hex(&ch.owner),
                    "ownerName": s.name_of(&ch.owner),
                    "mine": ch.owner == me,
                    "midi": ch.midi,
                    "printGainDb": ch.print_gain_db.value,
                    "fx": fx,
                    "takes": takes,
                })
            })
            .collect();
        json!({
            "status": status,
            "me": hex(&me),
            "meShort": crdt::short_id(&me),
            "isHost": self.peer.is_host(),
            "relay": self.relay,
            "link": self.link,
            "room": room,
            "members": members,
            "knocks": knocks,
            "channels": channels,
        })
        .to_string()
    }

    /// A finished (or in-progress) take through its channel's shared effects and print
    /// level, at the take's own sample rate: what everyone in the session hears.
    #[wasm_bindgen(js_name = renderTake)]
    pub fn render_take(&self, take: &str) -> Option<Vec<f32>> {
        self.peer.render_print(&parse_op(take)?)
    }

    /// Raw samples of a take from `from` on, for playing a take live while it records.
    #[wasm_bindgen(js_name = takeSamples)]
    pub fn take_samples(&self, take: &str, from: usize) -> Vec<f32> {
        parse_op(take)
            .and_then(|t| self.peer.takes.get(&t))
            .map_or(Vec::new(), |t| t.samples.get(from..).unwrap_or(&[]).to_vec())
    }

    /// A channel's live stream: the samples that arrived since the last call (taking
    /// them), at `liveRate`. Empty when nothing new came; the stream runs whether or not
    /// its owner is recording.
    #[wasm_bindgen(js_name = liveSamples)]
    pub fn live_samples(&mut self, channel: &str) -> Vec<f32> {
        parse_op(channel).and_then(|c| self.peer.take_live(&c)).map_or(Vec::new(), |(_, pcm)| pcm)
    }

    /// The sample rate of a channel's live stream; 0 if it has none.
    #[wasm_bindgen(js_name = liveRate)]
    pub fn live_rate(&self, channel: &str) -> u32 {
        parse_op(channel).and_then(|c| self.peer.live_in.get(&c)).map_or(0, |l| l.rate)
    }

    /// Display name, for everyone in the session.
    #[wasm_bindgen(js_name = setName)]
    pub fn set_name(&mut self, name: &str) -> Result<(), JsError> {
        self.peer.set_profile(name).map(|_| ()).map_err(err)
    }

    /// Adds a shared effect (`gain`, `lowpass` or `highpass`) at the end of a channel's chain.
    #[wasm_bindgen(js_name = addFx)]
    pub fn add_fx(&mut self, channel: &str, kind: &str) -> Result<String, JsError> {
        let ch = parse_op(channel).ok_or_else(|| err("bad channel"))?;
        let kind = fx_kind(kind).ok_or_else(|| err("unknown effect"))?;
        let position = self.peer.session.channels.get(&ch).map_or(0.0, |c| c.fx.values().map(|f| f.position).fold(0.0, f64::max) + 1.0);
        let id = self.peer.add_fx(ch, kind, position).map_err(err)?;
        let (param, value) = match kind {
            FxKind::Gain => ("db", 0.0),
            FxKind::LowPass => ("cutoff_hz", 12_000.0),
            FxKind::HighPass => ("cutoff_hz", 80.0),
        };
        self.peer.set_fx_param(ch, id, param, value).map_err(err)?;
        Ok(op_text(&id))
    }

    #[wasm_bindgen(js_name = setFxParam)]
    pub fn set_fx_param(&mut self, channel: &str, fx: &str, param: &str, value: f32) -> Result<(), JsError> {
        let ch = parse_op(channel).ok_or_else(|| err("bad channel"))?;
        let fx = parse_op(fx).ok_or_else(|| err("bad effect"))?;
        self.peer.set_fx_param(ch, fx, param, value).map(|_| ()).map_err(err)
    }

    #[wasm_bindgen(js_name = removeFx)]
    pub fn remove_fx(&mut self, channel: &str, fx: &str) -> Result<(), JsError> {
        let ch = parse_op(channel).ok_or_else(|| err("bad channel"))?;
        let fx = parse_op(fx).ok_or_else(|| err("bad effect"))?;
        self.peer.remove_fx(ch, fx).map(|_| ()).map_err(err)
    }

    /// The shared print level of a channel, in dB.
    #[wasm_bindgen(js_name = setPrintGain)]
    pub fn set_print_gain(&mut self, channel: &str, db: f32) -> Result<(), JsError> {
        let ch = parse_op(channel).ok_or_else(|| err("bad channel"))?;
        self.peer.set_print_gain(ch, db).map(|_| ()).map_err(err)
    }

    /// Host: the frame that makes this session public (listed on the relay with its code,
    /// a title and comma-separated tags) for as long as this connection lasts. Send it on
    /// the session's WebSocket, and again when something changes. `null` if not the host
    /// or the session hasn't loaded.
    #[wasm_bindgen(js_name = listingFrame)]
    pub fn listing_frame(&self, code: &str, title: &str, tags: &str, host_name: &str) -> Option<Vec<u8>> {
        if !self.peer.is_host() {
            return None;
        }
        let s = &self.peer.session;
        let genesis = s.genesis.as_ref()?;
        let people = s.room.as_ref().map_or(1, |r| r.members.keys().filter(|a| !s.is_removed(a)).count() as u32);
        let title = if title.trim().is_empty() { s.room.as_ref().map_or("farwire session", |r| r.name.as_str()) } else { title };
        let l = room::sign_listing(&Identity::from_secret(&self.secret), genesis, code, title, &room::parse_tags(tags), host_name, people);
        Some(encode(&Frame::Listing(l)))
    }

    /// Takes this connection's public listing down (the session is private again).
    #[wasm_bindgen(js_name = unlistFrame)]
    pub fn unlist_frame(&self) -> Vec<u8> {
        encode(&Frame::Unlist)
    }

    /// Host: let in someone who knocked.
    pub fn admit(&mut self, actor: &str) -> Result<(), JsError> {
        let a: Actor = unhex32(actor).ok_or_else(|| err("bad person id"))?;
        self.peer.admit(a).map(|_| ()).map_err(err)
    }

    /// Host: ignore someone's knock.
    pub fn deny(&mut self, actor: &str) -> Result<(), JsError> {
        let a: Actor = unhex32(actor).ok_or_else(|| err("bad person id"))?;
        self.peer.deny(a);
        Ok(())
    }
}

fn identity_from(secret: &[u8]) -> Result<Identity, JsError> {
    let s: [u8; 32] = secret.try_into().map_err(|_| err("an identity is 32 bytes"))?;
    Ok(Identity::from_secret(&s))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two sessions through an in-memory "relay" that forwards every byte: one hosts,
    /// one joins with the invite link, and sees the host's channel, take and effect.
    #[test]
    fn join_by_link_and_see_a_take() {
        let host_id = Identity::generate().secret();
        let guest_id = Identity::generate().secret();
        let mut host = WebSession::host(&host_id, PUBLIC_RELAY, "mix").ok().unwrap();
        let link = host.link().unwrap();
        let v: Value = serde_json::from_str(&parse_join(&link)).unwrap();
        let inv = &v["invite"];
        assert_eq!(inv["relay"], PUBLIC_RELAY);
        let mut guest =
            WebSession::join(&guest_id, PUBLIC_RELAY, inv["room"].as_str().unwrap(), inv["secret"].as_str().map(String::from)).ok().unwrap();

        // The host records a take the way a plugin does.
        let ch = host.peer.create_channel("vox");
        host.peer.start_take(ch, 48_000, 48_000).unwrap();
        host.peer.push_audio(&vec![0.25; 4800]).unwrap();
        host.peer.end_take().unwrap();

        let mut log = host.on_connected();
        log.extend(host.tick("Ana"));
        // The relay skips the Hello and passes the rest on.
        let mut stream = log.clone();
        let hello_len = 4 + u32::from_le_bytes(stream[..4].try_into().unwrap()) as usize;
        stream.drain(..hello_len);
        let _ = guest.on_connected();
        // Fed in awkward pieces, as a WebSocket might deliver them.
        for chunk in stream.chunks(7) {
            assert!(guest.receive(chunk));
        }
        let out = guest.tick("Ben");
        assert!(!out.is_empty(), "the guest sends its invite proof");
        let st: Value = serde_json::from_str(&guest.state()).unwrap();
        assert_eq!(st["status"], "member");
        assert_eq!(st["room"]["name"], "mix");
        let take = st["channels"][0]["takes"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(st["channels"][0]["takes"][0]["lossless"], true);
        let pcm = guest.render_take(&take).unwrap();
        assert_eq!(pcm.len(), 4800);
        assert!((pcm[100] - 0.25).abs() < 1e-6);

        // The guest adds a shared low-pass, and the host sees it.
        let chid = st["channels"][0]["id"].as_str().unwrap().to_string();
        guest.add_fx(&chid, "lowpass").ok().unwrap();
        let bytes = guest.tick("Ben");
        assert!(host.receive(&out) && host.receive(&bytes));
        let hs: Value = serde_json::from_str(&host.state()).unwrap();
        assert_eq!(hs["channels"][0]["fx"][0]["kind"], "lowpass");
        assert_eq!(hs["members"].as_array().unwrap().len(), 2);
    }

    /// Joining by code: the guest knocks, the host lets them in, the guest gets the key.
    #[test]
    fn knock_and_be_let_in() {
        let mut host = WebSession::host(&new_identity(), PUBLIC_RELAY, "room").ok().unwrap();
        let room = host.room_id();
        let mut guest = WebSession::join(&new_identity(), PUBLIC_RELAY, &room, None).ok().unwrap();
        let h = [host.on_connected(), host.tick("Host")].concat();
        let hello_len = 4 + u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
        guest.on_connected();
        guest.receive(&h[hello_len..]);
        let st: Value = serde_json::from_str(&guest.state()).unwrap();
        assert_eq!(st["status"], "waiting");
        let knock = guest.tick("Engineer");
        host.receive(&knock);
        let hs: Value = serde_json::from_str(&host.state()).unwrap();
        assert_eq!(hs["knocks"][0]["name"], "Engineer");
        host.admit(hs["knocks"][0]["actor"].as_str().unwrap()).ok().unwrap();
        guest.receive(&host.tick("Host"));
        let st: Value = serde_json::from_str(&guest.state()).unwrap();
        assert_eq!(st["status"], "member");
    }

    #[test]
    fn only_the_host_makes_a_listing() {
        let mut host = WebSession::host(&new_identity(), PUBLIC_RELAY, "jam").ok().unwrap();
        let guest = WebSession::join(&new_identity(), PUBLIC_RELAY, &host.room_id(), None).ok().unwrap();
        host.on_connected();
        let bytes = host.listing_frame("123-456-7890", "", "rock, 120 BPM", "Ana").unwrap();
        let mut buf = bytes.clone();
        match split_frames(&mut buf).unwrap().pop() {
            Some(Frame::Listing(l)) => {
                assert_eq!((l.title.as_str(), l.tags.len(), l.people), ("jam", 2, 1));
                let room = unhex32(&host.room_id()).unwrap();
                assert!(room::verify_listing(&room, &l).is_ok());
            }
            other => panic!("not a listing: {other:?}"),
        }
        assert!(guest.listing_frame("123-456-7890", "x", "", "Mallory").is_none());
    }

    #[test]
    fn op_ids_round_trip() {
        let id = OpId { lamport: 42, actor: [7; 32], replica: 99 };
        assert_eq!(parse_op(&op_text(&id)), Some(id));
        assert_eq!(parse_op("1.2"), None);
    }

    #[test]
    fn codes_parse_onto_the_public_relay() {
        let v: Value = serde_json::from_str(&parse_join("482-913-0571")).unwrap();
        assert_eq!(v["code"]["relay"], PUBLIC_RELAY);
        assert_eq!(v["code"]["code"], "482-913-0571");
        assert_eq!(websocket_url("tls://x.example"), None);
        assert_eq!(websocket_url("wss://x.example/"), Some("wss://x.example".into()));
    }
}
