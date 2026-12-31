//! The control plane: the coordinator server and the joining client.
//!
//! The crucial point of the design: **the host's own actions go through the same
//! function as actions arriving from the network** (`apply`). With a shortcut just for
//! the host, the room the host sees and the room everyone else sees would drift apart.
//!
//! The flow:
//! ```text
//! coordinator                            joiner
//!     │── Challenge{nonce} ───────────────▶│
//!     │◀── Hello{name, MAC(key, nonce)} ───│
//!     │── Welcome{you, room} ─────────────▶│   (or Rejected)
//!     │── Roster / Chat / Notice ─────────▶│   (broadcast)
//!     │◀── SwitchChannel / Chat / Leave ───│
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{Mutex, broadcast, mpsc, watch};
use tracing::{debug, warn};

use super::endpoint::to_peer_id;
use super::voice::VoiceMesh;
use super::{Command, Event, Session, now};
use crate::auth::{self, Admission, Key};
use crate::invite;
use crate::proto::{self, MAX_MESSAGE_BYTES, PeerId, RoomSnapshot, ToCoordinator, ToPeer};
use crate::room::Room;

/// Depth of the broadcast channel. A slow client that falls this far behind is
/// resynchronised with a full roster to keep it consistent.
const BROADCAST_DEPTH: usize = 512;
/// The interface event queue.
const EVENT_DEPTH: usize = 256;
/// How long `join --retry` waits between attempts to reach the room.
const RETRY_PAUSE: Duration = Duration::from_secs(2);
/// How long a peer whose session was ended has to take delivery of the reason before its connection is
/// closed regardless. A little over what `reject` allows itself.
const ENDING_GRACE: Duration = Duration::from_secs(6);
/// What someone the host put out of the room is told.
const REMOVED: &str = "the host removed you from the room";
/// What a session is told when the same identity joins again.
const REPLACED: &str = "you joined this room again from somewhere else";
/// What a join that never reached the room says.
const UNREACHABLE: &str =
    "could not reach the room — the code, room name or passphrase may be wrong, or the room closed";

// ── Framing ─────────────────────────────────────────────────────────────────────

async fn write_msg<T: Serialize>(stream: &mut SendStream, message: &T) -> Result<()> {
    let framed = proto::encode(message)?;
    stream
        .write_all(&framed)
        .await
        .context("could not write to the stream")?;
    Ok(())
}

async fn read_msg<T: DeserializeOwned>(stream: &mut RecvStream) -> Result<T> {
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .context("the stream closed")?;
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_MESSAGE_BYTES {
        bail!("the other side announced a {len} byte message — over the limit");
    }
    let mut body = vec![0u8; len];
    stream
        .read_exact(&mut body)
        .await
        .context("the message was cut short")?;
    proto::decode(&body)
}

// ── Coordinator ────────────────────────────────────────────────────────────────

/// Set to the reason once the coordinator ends a session.
type EndSignal = watch::Receiver<Option<&'static str>>;

pub(crate) struct Shared {
    /// The host's own identity, which nobody else may join under.
    host: PeerId,
    room: Mutex<Room>,
    /// The one live session behind each guest on the roster. Only touched with the room
    /// locked, so the two cannot disagree: whoever is off the roster has no session left
    /// to go on listening with.
    sessions: std::sync::Mutex<HashMap<PeerId, watch::Sender<Option<&'static str>>>>,
    /// The broadcast that reaches every connected peer **and** the host's own
    /// interface.
    broadcast: broadcast::Sender<ToPeer>,
    admission: Admission,
}

impl Shared {
    /// The single point of truth: every action is applied to the room here and the
    /// result is broadcast.
    async fn apply(&self, from: PeerId, message: ToCoordinator) -> Result<()> {
        let mut room = self.room.lock().await;
        match message {
            ToCoordinator::Hello { .. } => bail!("the handshake is already complete"),

            ToCoordinator::SwitchChannel { channel } => {
                room.switch_channel(&from, channel)?;
                let _ = self.broadcast.send(ToPeer::Roster {
                    peers: room.roster(),
                });
            }

            ToCoordinator::Chat { channel, text } => {
                let line = room.post_chat(&from, channel, &text, now())?;
                let _ = self.broadcast.send(ToPeer::Chat(line));
            }

            ToCoordinator::SetMuted { muted } => {
                room.set_muted(&from, muted)?;
                let _ = self.broadcast.send(ToPeer::Roster {
                    peers: room.roster(),
                });
            }

            ToCoordinator::SetDeafened { deafened } => {
                room.set_deafened(&from, deafened)?;
                let _ = self.broadcast.send(ToPeer::Roster {
                    peers: room.roster(),
                });
            }

            ToCoordinator::SetAfk { afk } => {
                room.set_afk(&from, afk)?;
                let _ = self.broadcast.send(ToPeer::Roster {
                    peers: room.roster(),
                });
            }

            // Leaving is the session coming to its end, which `depart` sees to.
            ToCoordinator::Leave => {}
        }
        Ok(())
    }

    /// Puts someone out of the room. There is no wire message that leads here, so only
    /// the host's own interface can ask for it.
    async fn remove(&self, target: PeerId) -> Result<()> {
        let mut room = self.room.lock().await;
        let peer = room.leave(&target).context("they have already left")?;
        // Before the broadcasts, so the peer's writer sees it first.
        self.swap_session(target, None, REMOVED);
        self.announce_departure(&room, format!("{} was removed by the host", peer.name));
        Ok(())
    }

    /// Takes a peer whose connection is over off the roster, unless the coordinator
    /// ended that session itself: the entry is gone by then, or belongs to a newer one.
    async fn depart(&self, peer: PeerId, ended: &EndSignal) {
        let mut room = self.room.lock().await;
        if ended.borrow().is_some() {
            return;
        }
        self.sessions().remove(&peer);
        if let Some(info) = room.leave(&peer) {
            self.announce_departure(&room, format!("{} left the room", info.name));
        }
    }

    fn announce_departure(&self, room: &Room, text: String) {
        let _ = self.broadcast.send(ToPeer::Notice { text });
        let _ = self.broadcast.send(ToPeer::Roster {
            peers: room.roster(),
        });
    }

    /// Puts `next` behind an identity and ends whatever session was there before.
    /// Call it with the room locked.
    fn swap_session(
        &self,
        peer: PeerId,
        next: Option<watch::Sender<Option<&'static str>>>,
        reason: &'static str,
    ) {
        let mut sessions = self.sessions();
        let previous = match next {
            Some(next) => sessions.insert(peer, next),
            None => sessions.remove(&peer),
        };
        if let Some(previous) = previous {
            previous.send_replace(Some(reason));
        }
    }

    fn sessions(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<PeerId, watch::Sender<Option<&'static str>>>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct Coordinator;

impl Coordinator {
    /// Opens the room and starts accepting incoming connections.
    pub async fn spawn(
        endpoint: Endpoint,
        room: Room,
        admission: Admission,
        host_name: &str,
        voice: Option<VoiceMesh>,
    ) -> Result<Session> {
        let me = to_peer_id(endpoint.id());
        let invite_code = invite::encode(&me.0);

        let mut room = room;
        room.join(me, host_name)
            .context("the host nickname is invalid")?;

        let (broadcast_tx, _) = broadcast::channel(BROADCAST_DEPTH);
        let shared = Arc::new(Shared {
            host: me,
            room: Mutex::new(room),
            sessions: Default::default(),
            broadcast: broadcast_tx,
            admission,
        });

        let (event_tx, event_rx) = mpsc::channel(EVENT_DEPTH);
        let (command_tx, command_rx) = mpsc::channel(EVENT_DEPTH);

        // The host's interface listens to the same broadcast as everyone else.
        let snapshot = shared.room.lock().await.snapshot();
        event_tx
            .send(Event::Welcome { me, room: snapshot })
            .await
            .ok();
        tokio::spawn(pump_broadcast_to_ui(
            shared.broadcast.subscribe(),
            event_tx.clone(),
        ));

        tokio::spawn(accept_loop(endpoint.clone(), Some(shared.clone()), voice));
        tokio::spawn(host_commands(shared, command_rx, event_tx, endpoint, me));

        Ok(Session {
            me,
            hosting: true,
            invite_code,
            passphrase: None,
            commands: command_tx,
            events: event_rx,
        })
    }
}

/// Handles the host's own commands through the same path as network ones.
async fn host_commands(
    shared: Arc<Shared>,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    endpoint: Endpoint,
    me: PeerId,
) {
    while let Some(command) = commands.recv().await {
        if matches!(command, Command::Quit) {
            let _ = shared.broadcast.send(ToPeer::Notice {
                text: "the room is closing — the coordinator left".into(),
            });
            // A short breath so the broadcast reaches the clients.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            // Before saying so: once the room has closed the interface exits, and the
            // process with it.
            super::endpoint::close_and_retract(&endpoint).await;
            let _ = events
                .send(Event::Disconnected("the room was closed".into()))
                .await;
            break;
        }
        let done = match command {
            Command::Remove(target) if target == me => {
                Err(anyhow::anyhow!("you cannot remove yourself"))
            }
            Command::Remove(target) => shared.remove(target).await,
            command => match into_wire(command) {
                Some(message) => shared.apply(me, message).await,
                None => Ok(()),
            },
        };
        if let Err(err) = done {
            // The host's own error is not broadcast; it lands on their screen only.
            let _ = events
                .send(Event::Notice(format!("that did not work: {err}")))
                .await;
        }
    }
    endpoint.close().await;
}

/// Routes incoming connections by their ALPN.
///
/// The same endpoint accepts both control and voice connections. On peers that are not
/// the coordinator `control` is empty — they only answer voice connections.
pub(crate) async fn accept_loop(
    endpoint: Endpoint,
    control: Option<Arc<Shared>>,
    voice: Option<VoiceMesh>,
) {
    while let Some(incoming) = endpoint.accept().await {
        let control = control.clone();
        let voice = voice.clone();
        tokio::spawn(async move {
            let mut accepting = match incoming.accept() {
                Ok(accepting) => accepting,
                Err(err) => {
                    debug!("could not accept an incoming connection: {err:#}");
                    return;
                }
            };
            let alpn = match accepting.alpn().await {
                Ok(alpn) => alpn,
                Err(err) => {
                    debug!("could not read the ALPN: {err:#}");
                    return;
                }
            };
            let conn = match accepting.await {
                Ok(conn) => conn,
                Err(err) => {
                    debug!("an incoming connection failed to establish: {err:#}");
                    return;
                }
            };

            if alpn == proto::VOICE_ALPN {
                match voice {
                    Some(mesh) => mesh.accept(conn),
                    None => debug!("a voice connection arrived but audio is not enabled"),
                }
                return;
            }

            let Some(shared) = control else {
                debug!("a control connection arrived but we are not the coordinator");
                return;
            };
            if let Some(notice) = proto::retired_notice(&alpn, proto::RETIRED_CONTROL_ALPNS) {
                // An older peer waits for the greeting on the stream the room opens.
                if let Ok((send, _recv)) = conn.open_bi().await {
                    let _ = reject(send, &notice).await;
                }
                return;
            }
            let peer = to_peer_id(conn.remote_id());
            if let Err(err) = serve_peer(shared, conn, peer).await {
                debug!("{} ile oturum bitti: {err:#}", peer.short());
            }
        });
    }
}

/// The nonce from the room's greeting. A room can also refuse straight away, as one on a
/// newer protocol does with an update notice; its reason is what the user needs to see.
fn challenge_nonce(greeting: ToPeer) -> Result<auth::Nonce> {
    match greeting {
        ToPeer::Challenge { nonce } => Ok(nonce),
        ToPeer::Rejected { reason } => bail!("you were not let into the room: {reason}"),
        _ => bail!("unexpected greeting message"),
    }
}

/// Turns an applicant away, with a reason.
///
/// To **make sure the reason arrives**, the stream is finished and we wait for it to be
/// read; otherwise the message is lost as the connection closes and the user sees a
/// meaningless "connection dropped" instead of "wrong password".
async fn reject(mut send: SendStream, reason: &str) -> Result<()> {
    write_msg(
        &mut send,
        &ToPeer::Rejected {
            reason: reason.to_string(),
        },
    )
    .await?;
    send.finish().ok();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), send.stopped()).await;
    Ok(())
}

/// Resolves with the reason once the coordinator has ended this session.
async fn ended(signal: &mut EndSignal) -> &'static str {
    let reason = signal.wait_for(Option::is_some).await.ok().and_then(|r| *r);
    match reason {
        Some(reason) => reason,
        None => std::future::pending().await,
    }
}

/// Shakes hands with an incoming connection and, if it is let in, serves it to its end.
async fn serve_peer(shared: Arc<Shared>, conn: Connection, peer: PeerId) -> Result<()> {
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .context("could not open the control stream")?;

    let nonce = auth::random_nonce();
    write_msg(&mut send, &ToPeer::Challenge { nonce }).await?;

    let hello: ToCoordinator = read_msg(&mut recv).await?;
    let ToCoordinator::Hello { name, proof } = hello else {
        bail!("a different message arrived instead of the handshake");
    };

    if !shared.admission.admits(&nonce, &proof) {
        warn!("{} tried with the wrong password", peer.short());
        return reject(send, "wrong room password").await;
    }
    // A named room's key comes from its passphrase, so a guest could hold it too.
    if peer == shared.host {
        return reject(send, "this is the room's own identity").await;
    }

    let (display_name, snapshot, signal) = {
        let mut room = shared.room.lock().await;
        match room.join(peer, &name) {
            Ok(display_name) => {
                let (end, signal) = watch::channel(None);
                shared.swap_session(peer, Some(end), REPLACED);
                (display_name, room.snapshot(), signal)
            }
            Err(err) => {
                let reason = err.to_string();
                drop(room);
                return reject(send, &reason).await;
            }
        }
    };

    let result = attend(
        &shared,
        &conn,
        peer,
        (send, recv),
        &display_name,
        snapshot,
        signal.clone(),
    )
    .await;
    // However the connection ends (gracefully or not), the roster is cleaned.
    shared.depart(peer, &signal).await;
    result
}

/// Serves someone who is on the roster until they leave or are made to.
async fn attend(
    shared: &Arc<Shared>,
    conn: &Connection,
    peer: PeerId,
    (mut send, mut recv): (SendStream, RecvStream),
    display_name: &str,
    snapshot: RoomSnapshot,
    mut signal: EndSignal,
) -> Result<()> {
    write_msg(
        &mut send,
        &ToPeer::Welcome {
            you: peer,
            room: snapshot,
        },
    )
    .await?;

    let mut updates = shared.broadcast.subscribe();
    let _ = shared.broadcast.send(ToPeer::Notice {
        text: format!("{display_name} joined the room"),
    });
    {
        let room = shared.room.lock().await;
        let _ = shared.broadcast.send(ToPeer::Roster {
            peers: room.roster(),
        });
    }

    // The write side that carries the broadcast to this peer.
    let mut writer_signal = signal.clone();
    let mut writer = tokio::spawn(async move {
        loop {
            // Checked between messages only, so the reason never lands inside one.
            let update = tokio::select! {
                biased;
                reason = ended(&mut writer_signal) => {
                    let _ = reject(send, reason).await;
                    return;
                }
                update = updates.recv() => update,
            };
            match update {
                Ok(message) => {
                    if write_msg(&mut send, &message).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    // Safer to make a lagging client rebuild its state than to send
                    // it an incomplete stream of messages.
                    debug!("{} fell {skipped} messages behind", peer.short());
                    let notice = ToPeer::Notice {
                        text: "your connection slowed down, some messages were skipped".into(),
                    };
                    if write_msg(&mut send, &notice).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    // The read side: handle commands until the peer goes away.
    let commands = async {
        loop {
            let message: ToCoordinator = read_msg(&mut recv).await?;
            if matches!(message, ToCoordinator::Leave) {
                return Ok(());
            }
            if let Err(err) = shared.apply(peer, message).await {
                debug!("{} komutu reddedildi: {err:#}", peer.short());
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = ended(&mut signal) => {
            // A client that will not read its reason does not get to stay for it.
            let _ = tokio::time::timeout(ENDING_GRACE, &mut writer).await;
            conn.close(0u32.into(), b"ended");
            Ok(())
        }
        result = commands => result,
    };

    writer.abort();
    result
}

// ── Joining client ─────────────────────────────────────────────────────────────

pub struct Client;

impl Client {
    /// Connects to the coordinator — named by an invite code, or derived from a room name
    /// and passphrase — and completes the handshake.
    ///
    /// In normal use the target is just an identity and discovery finds its address.
    /// Tests skip discovery by passing a full `EndpointAddr`.
    pub async fn connect(
        endpoint: Endpoint,
        target: impl Into<EndpointAddr>,
        key: &Key,
        name: &str,
        voice: Option<VoiceMesh>,
    ) -> Result<Session> {
        Self::connect_patiently(endpoint, target, key, name, voice, Duration::ZERO, |_| {}).await
    }

    /// [`connect`](Self::connect), but a room that cannot be reached yet is tried again
    /// until `patience` runs out, with `waiting` told how long is left before each new
    /// attempt. This is `join --retry`: a script that starts the host and the joiner
    /// together should not have to know which one comes up first.
    ///
    /// Only reaching the room is retried. A room that answers and turns you away has
    /// said all it will say, and asking again would not change it.
    pub async fn connect_patiently(
        endpoint: Endpoint,
        target: impl Into<EndpointAddr>,
        key: &Key,
        name: &str,
        voice: Option<VoiceMesh>,
        patience: Duration,
        mut waiting: impl FnMut(Duration),
    ) -> Result<Session> {
        let target: EndpointAddr = target.into();
        let coordinator = to_peer_id(target.id);
        let deadline = tokio::time::Instant::now() + patience;
        let conn = loop {
            let attempt = endpoint.connect(target.clone(), proto::ALPN);
            // One attempt at a room that is gone takes iroh's own 30 s to give up, which
            // would carry a short `--retry` well past its end.
            let reached = if patience.is_zero() {
                attempt.await.map_err(anyhow::Error::from)
            } else {
                match tokio::time::timeout_at(deadline, attempt).await {
                    Ok(reached) => reached.map_err(anyhow::Error::from),
                    Err(_) => Err(anyhow::anyhow!("gave up after {} s", patience.as_secs())),
                }
            };
            match reached {
                Ok(conn) => break conn,
                Err(err) => {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left <= RETRY_PAUSE {
                        return Err(err).context(UNREACHABLE);
                    }
                    debug!("the room is not reachable yet: {err:#}");
                    waiting(left);
                    tokio::time::sleep(RETRY_PAUSE).await;
                }
            }
        };

        let (mut send, mut recv) = conn
            .accept_bi()
            .await
            .context("could not establish the control stream")?;

        let nonce = challenge_nonce(read_msg(&mut recv).await?)?;

        let proof = auth::proof(key, &nonce);
        write_msg(
            &mut send,
            &ToCoordinator::Hello {
                name: name.to_string(),
                proof,
            },
        )
        .await?;

        let (me, snapshot) = match read_msg::<ToPeer>(&mut recv).await? {
            ToPeer::Welcome { you, room } => (you, room),
            ToPeer::Rejected { reason } => bail!("you were not let into the room: {reason}"),
            _ => bail!("unexpected reply"),
        };

        let (event_tx, event_rx) = mpsc::channel(EVENT_DEPTH);
        let (command_tx, command_rx) = mpsc::channel(EVENT_DEPTH);

        event_tx
            .send(Event::Welcome { me, room: snapshot })
            .await
            .ok();

        // The joining side must answer voice connections too: the mesh is two-way.
        if let Some(mesh) = voice {
            super::voice::spawn_accept(endpoint.clone(), mesh);
        }
        tokio::spawn(client_reader(recv, event_tx.clone(), endpoint.clone()));
        tokio::spawn(client_writer(send, command_rx, conn, endpoint, event_tx));

        Ok(Session {
            me,
            hosting: false,
            invite_code: invite::encode(&coordinator.0),
            passphrase: None,
            commands: command_tx,
            events: event_rx,
        })
    }
}

async fn client_reader(mut recv: RecvStream, events: mpsc::Sender<Event>, endpoint: Endpoint) {
    loop {
        match read_msg::<ToPeer>(&mut recv).await {
            Ok(message) => {
                if let Some(event) = wire_to_event(message) {
                    let over = matches!(event, Event::Disconnected(_));
                    if events.send(event).await.is_err() || over {
                        break;
                    }
                }
            }
            Err(_) => {
                // The QUIC-level reason for a drop tells the user nothing; in
                // practice it only ever means the room has closed.
                let _ = events
                    .send(Event::Disconnected(
                        "lost contact with the room — the coordinator may have left".into(),
                    ))
                    .await;
                break;
            }
        }
    }
    endpoint.close().await;
}

async fn client_writer(
    mut send: SendStream,
    mut commands: mpsc::Receiver<Command>,
    conn: Connection,
    endpoint: Endpoint,
    events: mpsc::Sender<Event>,
) {
    while let Some(command) = commands.recv().await {
        let quitting = matches!(command, Command::Quit);
        let Some(wire) = into_wire(command) else {
            let _ = events
                .send(Event::Notice("only the host can remove someone".into()))
                .await;
            continue;
        };
        if write_msg(&mut send, &wire).await.is_err() {
            let _ = events
                .send(Event::Disconnected("cannot reach the coordinator".into()))
                .await;
            break;
        }
        if quitting {
            let _ = send.finish();
            conn.close(0u32.into(), b"ayrildi");
            let _ = events
                .send(Event::Disconnected("you left the room".into()))
                .await;
            break;
        }
    }
    endpoint.close().await;
}

// ── Conversions ────────────────────────────────────────────────────────────────

/// `None` for what only the host can do: there is no message to ask for it with.
fn into_wire(command: Command) -> Option<ToCoordinator> {
    Some(match command {
        Command::SwitchChannel(channel) => ToCoordinator::SwitchChannel { channel },
        Command::Chat { channel, text } => ToCoordinator::Chat { channel, text },
        Command::SetMuted(muted) => ToCoordinator::SetMuted { muted },
        Command::SetDeafened(deafened) => ToCoordinator::SetDeafened { deafened },
        Command::SetAfk(afk) => ToCoordinator::SetAfk { afk },
        Command::Quit => ToCoordinator::Leave,
        Command::Remove(_) => return None,
    })
}

fn wire_to_event(message: ToPeer) -> Option<Event> {
    match message {
        ToPeer::Roster { peers } => Some(Event::Roster(peers)),
        ToPeer::Chat(line) => Some(Event::Chat(line)),
        ToPeer::Notice { text } => Some(Event::Notice(text)),
        ToPeer::Rejected { reason } => Some(Event::Disconnected(reason)),
        // Welcome and Challenge are only meaningful during the handshake.
        ToPeer::Welcome { .. } | ToPeer::Challenge { .. } => None,
    }
}

async fn pump_broadcast_to_ui(
    mut updates: broadcast::Receiver<ToPeer>,
    events: mpsc::Sender<Event>,
) {
    loop {
        match updates.recv().await {
            Ok(message) => {
                if let Some(event) = wire_to_event(message)
                    && events.send(event).await.is_err()
                {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A room that has moved on to a newer protocol turns an older peer away at the
    /// greeting; the peer must show why rather than call the greeting unexpected.
    #[test]
    fn a_refusal_in_place_of_the_challenge_is_shown() {
        let notice = "this room needs tincan 0.5.0 or newer. update with: brew upgrade tincan";
        let err = challenge_nonce(ToPeer::Rejected {
            reason: notice.into(),
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains(notice), "{err:#}");

        let nonce = auth::random_nonce();
        assert_eq!(challenge_nonce(ToPeer::Challenge { nonce }).unwrap(), nonce);
    }
}
