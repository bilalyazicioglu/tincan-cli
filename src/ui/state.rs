//! The state the interface sees, and how events are applied to it.
//!
//! Kept independent of the terminal and the network: because this is a pure state
//! machine, questions like "who shows up where, which message lands in which pane" can
//! be tested.

use std::collections::{HashMap, HashSet};

use crate::audio::MicTest;
use crate::audio::device::{AudioDeviceInfo, Side};
use crate::net::Event;
use crate::net::voice::{LinkStatus, PeerLink};
use crate::proto::{ChannelId, ChatLine, MAX_CHAT_CHARS, PeerId, PeerInfo};

/// How long a dropout keeps being reported after the audio recovers.
const DROPOUT_MEMORY: std::time::Duration = std::time::Duration::from_secs(6);

/// A direct link this slow is one you start to hear: replies arrive late enough to
/// talk over each other. It takes two readings in a row (a second apart) at or over
/// it, so a single spike does not mark anyone.
const SLOW_FROM: std::time::Duration = std::time::Duration::from_millis(150);
/// It has to come back under this before it counts as healthy again, so a round trip
/// hovering at the edge does not make the roster flicker.
const SLOW_UNTIL: std::time::Duration = std::time::Duration::from_millis(120);

/// What is wrong with someone's link, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// Their audio detours through a relay.
    Relay,
    /// Direct, but slow enough to hear.
    Slow,
}

/// How long we listen to the room before deciding where its floor is. Long enough to
/// catch a fan coming round, short enough that nobody wanders off.
const CALIBRATION: std::time::Duration = std::time::Duration::from_millis(1500);
/// How far above the loudest thing we heard the gate is placed. About 2.6 dB on the
/// meter's scale: enough that the room stays under it, little enough that a quiet
/// voice still gets over.
const CALIBRATION_MARGIN: f32 = 0.06;
/// Above this the gate would start eating the voice it is supposed to protect.
const GATE_CEILING: f32 = 0.9;

/// A level this high is either a shout or a feedback loop.
const RUNAWAY_LEVEL: f32 = 0.9;
/// How long it has to stay there before we call it feedback. Speech has gaps between
/// syllables; a room howling into its own microphone does not, and that is the one
/// signature that separates them.
const RUNAWAY_FOR: std::time::Duration = std::time::Duration::from_millis(700);
/// How many cells the level meter is drawn in. Lives here rather than in the view
/// because the gate steps by exactly one cell — what you press and what you see have
/// to be the same distance.
pub const METER_CELLS: usize = 28;
/// One cell of the meter.
pub const GATE_STEP: f32 = 1.0 / METER_CELLS as f32;
/// One press of the key-click volume.
pub const VOLUME_STEP: f32 = 0.05;
/// One press of a single person's volume.
pub const PEER_VOLUME_STEP: f32 = 0.1;
/// The loudest a single person can be made. Boosting is allowed because a quiet
/// talker is a real problem, but not without end: past this the limiter would spend
/// the call pulling the whole room down to make room for one voice.
pub const PEER_VOLUME_MAX: f32 = 2.0;

/// A measurement of the room in progress.
#[derive(Debug, Clone, Copy)]
pub struct Calibration {
    until: std::time::Instant,
    /// The loudest the room got while we listened.
    peak: f32,
}

/// A line in the chat pane: either someone's message or a system notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Chat(ChatLine),
    Notice { text: String, at: u64 },
}

/// The active top-level screen mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    #[default]
    Chat,
    Settings,
}

/// Focusable section within the Settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    InputDevice,
    OutputDevice,
    MicTest,
    Typing,
}

/// Tab walking the names offered for an `@`: where the `@` is, what had been typed
/// after it, and which name is in the input now.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Completing {
    start: usize,
    typed: String,
    index: usize,
}

/// Long enough for a mention to run down the tallest string, or to be held still under
/// reduced motion, and then for the screen to stop redrawing for it.
const MENTION_ANIMATES_FOR: std::time::Duration = std::time::Duration::from_secs(5);

pub struct App {
    pub me: PeerId,
    pub room_name: String,
    pub invite_code: String,
    /// Shown and copied by F1 beside the invite, never drawn in the footer: the footer is
    /// on screen for anyone watching a shared screen.
    pub passphrase: Option<String>,
    pub channels: Vec<String>,
    pub peers: Vec<PeerInfo>,
    /// The name of every identity we have ever seen. This does not shrink when the
    /// roster does, so old messages in the history keep their author's name.
    names: HashMap<PeerId, String>,
    pub lines: Vec<Line>,
    /// How far back in the conversation history we are scrolled (0 = bottom / latest).
    pub scroll_offset: usize,
    /// How many new messages arrived while we were scrolled up reading history.
    pub unread_while_scrolled: usize,
    /// Maximum number of messages kept in memory for the chat pane.
    pub history_limit: usize,
    /// The channel on screen — a typed message goes here.
    pub viewing: ChannelId,
    /// Channels somebody has written in since you last looked at them.
    pub unread: HashSet<ChannelId>,
    /// The channels not in front of you where someone called you by name.
    pub mentioned: HashSet<ChannelId>,
    /// When you were last called by name: the string carries it for a moment.
    pub mention_at: Option<std::time::Instant>,
    /// Tab is walking the names offered for an `@`.
    completing: Option<Completing>,
    /// The input as it stood when Esc closed the list; it stays closed until you type.
    dismissed: Option<String>,
    /// The channel we are connected to by voice. Independent of the one being viewed:
    /// you can be talking in "gaming" while reading the chat in "general".
    pub voice: Option<ChannelId>,
    pub muted: bool,
    /// Deafened: we hear nobody. Comes from the roster, so everyone can see it.
    pub deafened: bool,
    /// Inactive or marked away from keyboard.
    pub afk: bool,
    /// Last detected user activity.
    pub last_activity: std::time::Instant,
    /// The idle timer marked us away, rather than `/afk`. Only then is moving the
    /// mouse enough to come back.
    pub afk_from_idle: bool,
    /// Whether push-to-talk mode is on (`--ptt`).
    pub ptt_mode: bool,
    /// Whether the push-to-talk key is currently active.
    pub ptt_active: bool,
    pub input: String,
    /// Who is currently speaking — comes from the audio engine, shown in the people
    /// list.
    pub speaking: HashSet<PeerId>,
    /// How loud each of the others is, 0-4, for the meters beside their names.
    pub peer_levels: HashMap<PeerId, u8>,
    /// Whose row the roster cursor is on, if any. Held as an identity rather than a
    /// row number so that someone leaving cannot silently move the cursor onto
    /// somebody else.
    pub selected_peer: Option<PeerId>,
    /// Whether the room is ours, and so whether we can put people out of it.
    pub hosting: bool,
    /// Who the next Ctrl+X removes. The first press asks, any other key takes it back.
    pub removing: Option<PeerId>,
    /// How loud each person is played back, where a missing entry means untouched.
    /// Local and for this session only: peer identities are regenerated on every run,
    /// so there is nothing stable to write these against.
    pub peer_gains: HashMap<PeerId, f32>,
    /// Where a silenced person's volume was before they were silenced, so that letting
    /// them back in returns the level you had chosen rather than jumping to full.
    before_silence: HashMap<PeerId, f32>,
    /// Where the microphone's noise floor sits, as a position on the level meter.
    /// Anything quieter than this never leaves the machine.
    pub input_gate: f32,
    /// A measurement of the room, if one is running.
    pub calibrating: Option<Calibration>,
    /// Whether the string may animate. Off under reduced motion.
    pub motion: bool,
    /// When the interface opened. The string's pulse runs on this clock, so it keeps
    /// travelling at the same speed no matter how often the screen is redrawn.
    pub started: std::time::Instant,
    /// Whether the audio hardware came up. If it did not, the interface must say so.
    pub voice_available: bool,
    /// The quality of the voice connections; refreshed periodically.
    pub link: LinkStatus,
    /// Who is currently past the slow threshold. Kept between readings because the
    /// way back is lower than the way in.
    slow: HashSet<PeerId>,
    /// Who was at or over the slow threshold on the last reading: one more and they
    /// are slow.
    over: HashSet<PeerId>,
    /// Audio dropout counter — above zero means the user heard a crackle. It only
    /// ever climbs, so on its own it cannot say whether the trouble is now or was an
    /// hour ago; `dropped_at` is what answers that.
    pub audio_dropouts: u64,
    pub(crate) dropped_at: Option<std::time::Instant>,
    pub status: Option<String>,
    /// Filled with a reason when the session ends; the interface closes once it is set.
    pub ended: Option<String>,

    // ── Settings & Audio Device State ───────────────────────────────────────
    pub view_mode: ViewMode,
    pub settings_section: SettingsSection,
    pub input_devices: Vec<AudioDeviceInfo>,
    pub output_devices: Vec<AudioDeviceInfo>,
    pub selected_input_idx: usize,
    pub selected_output_idx: usize,
    pub active_input_name: Option<String>,
    pub active_output_name: Option<String>,
    pub follow_input: bool,
    pub follow_output: bool,
    pub mic_level: f32,
    /// Whether typing makes a sound.
    pub typing_clicks: bool,
    /// Whether the microphone is cleaned up before anyone else hears it.
    pub denoise: bool,
    /// How loud that sound is, 0.0 to 1.0.
    pub typing_volume: f32,
    /// What the microphone test is doing.
    pub mic_test: MicTest,
    /// When the current stage of the test runs out, for the stages that are timed.
    pub mic_test_until: Option<std::time::Instant>,
    /// Set when live monitoring was cut off because it started feeding back.
    pub fed_back: bool,
    /// Since when the input has been pinned at the top, if it has.
    loud_since: Option<std::time::Instant>,
    pub settings_error: Option<String>,
    pub mode_transition_at: Option<std::time::Instant>,
}

impl App {
    pub fn new(me: PeerId, invite_code: String) -> Self {
        Self {
            me,
            room_name: String::new(),
            invite_code,
            passphrase: None,
            channels: Vec::new(),
            peers: Vec::new(),
            names: HashMap::new(),
            lines: Vec::new(),
            scroll_offset: 0,
            unread_while_scrolled: 0,
            history_limit: crate::config::DEFAULT_HISTORY_LIMIT,
            viewing: ChannelId(0),
            unread: HashSet::new(),
            mentioned: HashSet::new(),
            mention_at: None,
            completing: None,
            dismissed: None,
            voice: None,
            muted: false,
            deafened: false,
            afk: false,
            last_activity: std::time::Instant::now(),
            afk_from_idle: false,
            ptt_mode: false,
            ptt_active: false,
            input: String::new(),
            speaking: HashSet::new(),
            peer_levels: HashMap::new(),
            selected_peer: None,
            hosting: false,
            removing: None,
            peer_gains: HashMap::new(),
            before_silence: HashMap::new(),
            input_gate: crate::config::DEFAULT_GATE,
            calibrating: None,
            motion: true,
            started: std::time::Instant::now(),
            voice_available: false,
            link: LinkStatus::default(),
            slow: HashSet::new(),
            over: HashSet::new(),
            audio_dropouts: 0,
            dropped_at: None,
            status: None,
            ended: None,

            view_mode: ViewMode::Chat,
            settings_section: SettingsSection::InputDevice,
            input_devices: Vec::new(),
            output_devices: Vec::new(),
            selected_input_idx: 0,
            selected_output_idx: 0,
            active_input_name: None,
            active_output_name: None,
            follow_input: true,
            follow_output: true,
            mic_level: 0.0,
            typing_clicks: false,
            denoise: true,
            typing_volume: crate::config::DEFAULT_TYPING_VOLUME,
            mic_test: MicTest::Off,
            mic_test_until: None,
            fed_back: false,
            loud_since: None,
            settings_error: None,
            mode_transition_at: None,
        }
    }

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Welcome { me, room } => {
                self.me = me;
                self.room_name = room.room_name;
                self.channels = room.channels;
                self.peers = room.peers;
                self.lines = room.recent_chat.into_iter().map(Line::Chat).collect();
                self.remember_names();
                // Our own state comes from the server's list, so it stays right
                // across a reconnect too.
                self.sync_self_from_roster();
                self.prune_link();
            }
            Event::Roster(peers) => {
                self.peers = peers;
                self.remember_names();
                self.sync_self_from_roster();
                self.prune_link();
                // Someone who has left is no longer something the arrow keys may
                // point at — otherwise a press adjusts a person who is not there.
                if let Some(selected) = self.selected_peer
                    && !self.peers.iter().any(|peer| peer.id == selected)
                {
                    self.selected_peer = None;
                }
            }
            Event::Chat(line) => {
                // Something said in a channel you are not reading is the only thing
                // worth marking: your own words and the channel in front of you are
                // both already accounted for.
                if line.channel != self.viewing && line.from != self.me {
                    self.unread.insert(line.channel);
                }
                if self.mentions_me(&line) {
                    self.mention_at = Some(std::time::Instant::now());
                    if line.channel != self.viewing {
                        self.mentioned.insert(line.channel);
                    }
                }
                self.push(Line::Chat(line));
            }
            Event::Notice(text) => {
                let at = crate::net::now();
                self.push(Line::Notice { text, at });
            }
            Event::Disconnected(reason) => self.ended = Some(reason),
        }
    }

    /// What F1 puts on the clipboard: the bare code when that is all it takes, and
    /// otherwise the command to run with the passphrase under it.
    pub fn invite_to_copy(&self) -> String {
        crate::invite::to_copy(&self.invite_code, self.passphrase.as_deref())
    }

    /// Puts the full invite back on screen, with its passphrase.
    pub fn show_invite_code(&mut self, copied: bool) {
        let what = if crate::invite::looks_like_code(&self.invite_code) {
            "invite code"
        } else {
            "invite"
        };
        let copied = if copied { " (copied to clipboard)" } else { "" };
        let text = match &self.passphrase {
            Some(passphrase) => format!(
                "{what}{copied}: {}   passphrase: {passphrase}",
                self.invite_code
            ),
            None => format!("{what}{copied}: {}", self.invite_code),
        };
        let at = crate::net::now();
        self.push(Line::Notice { text, at });
    }

    /// Puts a line from the room itself on screen.
    pub fn notice(&mut self, text: String) {
        let at = crate::net::now();
        self.push(Line::Notice { text, at });
    }

    fn push(&mut self, line: Line) {
        let is_current_channel = match &line {
            Line::Chat(chat) => chat.channel == self.viewing,
            Line::Notice { .. } => true,
        };
        if self.scroll_offset > 0 && is_current_channel {
            self.scroll_offset += 1;
            self.unread_while_scrolled += 1;
        }

        self.lines.push(line);
        if self.lines.len() > self.history_limit {
            self.lines.drain(..self.lines.len() - self.history_limit);
        }
    }

    /// Clears chat messages for a specific channel from local memory.
    pub fn clear_channel_chat(&mut self, channel: ChannelId) {
        self.lines.retain(|line| match line {
            Line::Chat(chat) => chat.channel != channel,
            Line::Notice { .. } => true,
        });
        self.scroll_to_bottom();
    }

    /// Scrolls up into older messages.
    pub fn scroll_up(&mut self, amount: usize) {
        let total = self.visible_lines().len();
        let max_offset = total.saturating_sub(1);
        self.scroll_offset = (self.scroll_offset + amount).min(max_offset);
    }

    /// Scrolls down toward the latest message.
    pub fn scroll_down(&mut self, amount: usize) {
        if self.scroll_offset <= amount {
            self.scroll_to_bottom();
        } else {
            self.scroll_offset -= amount;
        }
    }

    /// Returns view to the latest message.
    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
        self.unread_while_scrolled = 0;
    }

    fn remember_names(&mut self) {
        for peer in &self.peers {
            self.names.insert(peer.id, peer.name.clone());
        }
    }

    /// Aligns the voice/mute/afk state with what the coordinator reports.
    fn sync_self_from_roster(&mut self) {
        if let Some(me) = self.peers.iter().find(|p| p.id == self.me) {
            self.voice = me.channel;
            self.muted = me.muted;
            self.deafened = me.deafened;
            self.afk = me.afk;
        }
    }

    /// Resets the idle timer when user interaction or voice activity occurs.
    pub fn touch_activity(&mut self) {
        self.last_activity = std::time::Instant::now();
    }

    /// The lines belonging to the channel on screen. Notices show in every channel.
    pub fn visible_lines(&self) -> Vec<&Line> {
        self.lines
            .iter()
            .filter(|line| match line {
                Line::Chat(chat) => chat.channel == self.viewing,
                Line::Notice { .. } => true,
            })
            .collect()
    }

    pub fn peers_in(&self, channel: ChannelId) -> Vec<&PeerInfo> {
        self.peers
            .iter()
            .filter(|p| p.channel == Some(channel))
            .collect()
    }

    /// Whether someone else called you by name in this line.
    pub fn mentions_me(&self, line: &crate::proto::ChatLine) -> bool {
        line.from != self.me && crate::ui::mention::mentions(&line.text, &self.name_of(self.me))
    }

    pub fn name_of(&self, id: PeerId) -> String {
        self.names.get(&id).cloned().unwrap_or_else(|| id.short())
    }

    pub fn channel_name(&self, channel: ChannelId) -> &str {
        self.channels
            .get(channel.0 as usize)
            .map(String::as_str)
            .unwrap_or("?")
    }

    /// Moves to the next channel (viewing only).
    pub fn view_next(&mut self, forward: bool) {
        if self.channels.is_empty() {
            return;
        }
        let count = self.channels.len() as u8;
        let channel = ChannelId(if forward {
            (self.viewing.0 + 1) % count
        } else {
            (self.viewing.0 + count - 1) % count
        });
        self.view_channel(channel);
    }

    /// Reading a channel has the same meaning whether selected by key or pointer.
    pub fn view_channel(&mut self, channel: ChannelId) {
        if channel.0 as usize >= self.channels.len() {
            return;
        }
        self.viewing = channel;
        self.selected_peer = None;
        // Looking at a channel is what reading it means.
        self.unread.remove(&self.viewing);
        self.mentioned.remove(&self.viewing);
        self.scroll_to_bottom();
    }

    /// Toggles between Chat and Settings views.
    pub fn toggle_settings(&mut self) {
        self.mode_transition_at = Some(std::time::Instant::now());
        self.scroll_to_bottom();
        match self.view_mode {
            ViewMode::Chat => {
                self.view_mode = ViewMode::Settings;
                self.settings_error = None;
                self.refresh_devices();
            }
            ViewMode::Settings => {
                self.view_mode = ViewMode::Chat;
                self.stop_mic_test();
                self.settings_error = None;
            }
        }
    }

    /// Takes a fresh reading of the voice links and works out who is slow.
    pub fn take_link(&mut self, status: LinkStatus) {
        self.link = status;
        self.prune_link();
        for (peer, link) in &self.link.per_peer {
            if link.relayed || link.rtt < SLOW_UNTIL {
                self.slow.remove(peer);
                self.over.remove(peer);
            } else if link.rtt >= SLOW_FROM {
                // `insert` is false when they were already over last time: the
                // second reading in a row.
                if !self.over.insert(*peer) {
                    self.slow.insert(*peer);
                }
            } else {
                // Inside the band: a slow link stays slow, a streak starts over.
                self.over.remove(peer);
            }
        }
    }

    /// Keeps the link only for the people in the call we are in, and counts the
    /// summary from what is left.
    ///
    /// A connection can outlive its person by a moment — it closes on the next
    /// membership update, and is only read again on the next tick — so this runs on
    /// every reading and on every roster change. That way no view names someone who
    /// has left or moved, and the chip never says `RELAY` because of them.
    fn prune_link(&mut self) {
        let in_call: HashSet<PeerId> = match self.voice {
            Some(channel) => self
                .peers
                .iter()
                .filter(|p| p.id != self.me && p.channel == Some(channel))
                .map(|p| p.id)
                .collect(),
            None => HashSet::new(),
        };
        self.link.per_peer.retain(|peer, _| in_call.contains(peer));
        self.slow
            .retain(|peer| self.link.per_peer.contains_key(peer));
        self.over
            .retain(|peer| self.link.per_peer.contains_key(peer));

        self.link.relayed = self
            .link
            .per_peer
            .values()
            .filter(|link| link.relayed)
            .count();
        self.link.direct = self.link.per_peer.len() - self.link.relayed;
        self.link.worst_rtt = self.link.per_peer.values().map(|link| link.rtt).max();
    }

    /// What is wrong with the link to one person, and the reading that says so.
    pub fn trouble(&self, peer: PeerId) -> Option<(Trouble, PeerLink)> {
        let link = *self.link.per_peer.get(&peer)?;
        if link.relayed {
            Some((Trouble::Relay, link))
        } else if self.slow.contains(&peer) {
            Some((Trouble::Slow, link))
        } else {
            None
        }
    }

    /// The one link most worth naming: a relay before a slow direct link, the longer
    /// round trip before the shorter, and the lower identity on a tie so the choice
    /// holds still between readings.
    pub fn worst_trouble(&self) -> Option<(PeerId, Trouble, PeerLink)> {
        self.link
            .per_peer
            .keys()
            .filter_map(|&peer| self.trouble(peer).map(|(kind, link)| (peer, kind, link)))
            .max_by(|a, b| {
                let relay = |kind: Trouble| kind == Trouble::Relay;
                relay(a.1)
                    .cmp(&relay(b.1))
                    .then(a.2.rtt.cmp(&b.2.rtt))
                    .then(b.0.cmp(&a.0))
            })
    }

    /// Takes the engine's running dropout count and notes when it last moved.
    pub fn note_dropouts(&mut self, total: u64) {
        if total > self.audio_dropouts {
            self.dropped_at = Some(std::time::Instant::now());
        }
        self.audio_dropouts = total;
    }

    /// Whether audio has broken up recently enough to still be worth reporting. A
    /// string that frays once and stays frayed for the rest of the call reports the
    /// past, not the present.
    pub fn recently_dropped(&self) -> bool {
        self.dropped_at
            .is_some_and(|at| at.elapsed() < DROPOUT_MEMORY)
    }

    /// The meter step, 0-4, to draw beside someone's name.
    ///
    /// Our own comes from the microphone rather than the network — we never hear
    /// ourselves come back — and reads zero whenever the microphone is shut, because
    /// a meter that moves while you are muted is a lie.
    pub fn level_of(&self, peer: PeerId) -> u8 {
        if peer == self.me {
            if !self.mic_open() {
                return 0;
            }
            return crate::audio::bar(self.mic_level);
        }
        self.peer_levels.get(&peer).copied().unwrap_or(0)
    }

    /// Everyone in the room whose volume you can actually change.
    ///
    /// Your own row is not one of them: you do not hear yourself, so there is nothing
    /// there to turn down.
    fn adjustable(&self) -> Vec<PeerId> {
        self.peers
            .iter()
            .map(|peer| peer.id)
            .filter(|id| *id != self.me)
            .collect()
    }

    /// How loud one person is played back, where 1.0 is untouched.
    pub fn gain_of(&self, peer: PeerId) -> f32 {
        self.peer_gains.get(&peer).copied().unwrap_or(1.0)
    }

    /// Moves the volume of whoever the roster cursor is on.
    pub fn nudge_peer_volume(&mut self, delta: f32) {
        let Some(peer) = self.selected_peer else {
            return;
        };
        let level = (self.gain_of(peer) + delta).clamp(0.0, PEER_VOLUME_MAX);
        self.peer_gains.insert(peer, level);
    }

    /// Silences whoever the roster cursor is on, or lets them back in.
    pub fn toggle_peer_silence(&mut self) {
        let Some(peer) = self.selected_peer else {
            return;
        };
        if self.gain_of(peer) == 0.0 {
            let restored = self.before_silence.remove(&peer).unwrap_or(1.0);
            self.peer_gains.insert(peer, restored);
        } else {
            self.before_silence.insert(peer, self.gain_of(peer));
            self.peer_gains.insert(peer, 0.0);
        }
    }

    /// Moves the roster cursor one row.
    pub fn select_peer(&mut self, forward: bool) {
        let others = self.adjustable();
        let Some(last) = others.len().checked_sub(1) else {
            self.selected_peer = None;
            return;
        };

        let at = self
            .selected_peer
            .and_then(|current| others.iter().position(|id| *id == current));

        self.selected_peer = Some(match at {
            Some(index) => {
                let step = if forward { 1 } else { others.len() - 1 };
                others[(index + step) % others.len()]
            }
            // Nothing selected, or whoever was selected has left: come in from the
            // edge the cursor is travelling from.
            None if forward => others[0],
            None => others[last],
        });
    }

    pub fn select_person(&mut self, peer: PeerId) {
        if peer != self.me && self.peers.iter().any(|person| person.id == peer) {
            self.selected_peer = Some(peer);
        }
    }

    /// Whether anything on screen is still moving. The event loop asks before waking
    /// itself, so an idle room costs nothing.
    ///
    /// A running measurement counts even under reduced motion: the microphone level is
    /// only published when it changes, so in the silent room a measurement is *for*
    /// there may be no event left to finish it on.
    pub fn needs_animation(&self) -> bool {
        self.is_transitioning()
            || self.calibrating.is_some()
            || self.mic_test_until.is_some()
            || (self.motion && !self.speaking.is_empty())
            || self
                .mention_at
                .is_some_and(|at| at.elapsed() < MENTION_ANIMATES_FOR)
    }

    /// Records for a few seconds and then plays it back, or stops a test already
    /// running.
    ///
    /// Recording and playing are separate stages on purpose: while the microphone is
    /// open the speaker stays silent, so there is no loop for a laptop to close.
    pub fn toggle_recorded_test(&mut self) {
        if self.mic_test == MicTest::Off {
            self.fed_back = false;
            self.mic_test = MicTest::Recording;
            self.mic_test_until = Some(std::time::Instant::now() + crate::audio::TEST_LENGTH);
        } else {
            self.stop_mic_test();
        }
    }

    /// Turns live monitoring on or off. Safe on headphones; on a laptop the microphone
    /// hears the speaker and the two feed each other.
    pub fn toggle_monitor(&mut self) {
        if self.mic_test == MicTest::Monitoring {
            self.stop_mic_test();
        } else {
            self.fed_back = false;
            self.loud_since = None;
            self.mic_test = MicTest::Monitoring;
            self.mic_test_until = None;
        }
    }

    pub fn stop_mic_test(&mut self) {
        self.mic_test = MicTest::Off;
        self.mic_test_until = None;
        self.loud_since = None;
    }

    /// Moves a timed test on to its next stage. Returns `true` when the stage changed,
    /// so the caller knows to tell the audio engine.
    pub fn advance_mic_test(&mut self) -> bool {
        let Some(until) = self.mic_test_until else {
            return false;
        };
        if std::time::Instant::now() < until {
            return false;
        }
        match self.mic_test {
            MicTest::Recording => {
                self.mic_test = MicTest::Playing;
                self.mic_test_until = Some(until + crate::audio::TEST_LENGTH);
                true
            }
            _ => {
                self.stop_mic_test();
                true
            }
        }
    }

    /// How long the current stage of the test has left.
    pub fn mic_test_left(&self) -> Option<std::time::Duration> {
        self.mic_test_until
            .map(|until| until.saturating_duration_since(std::time::Instant::now()))
    }

    /// Cuts live monitoring off when it starts feeding back, and returns `true` when it
    /// just did.
    ///
    /// Only monitoring can feed back: it is the one mode that opens the microphone and
    /// the speaker at the same time.
    pub fn watch_for_feedback(&mut self, level: f32) -> bool {
        if self.mic_test != MicTest::Monitoring {
            self.loud_since = None;
            return false;
        }
        if level < RUNAWAY_LEVEL {
            self.loud_since = None;
            return false;
        }
        let since = *self.loud_since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed() < RUNAWAY_FOR {
            return false;
        }
        self.stop_mic_test();
        self.fed_back = true;
        true
    }

    /// Whether the microphone is currently loud enough to be sent.
    pub fn gate_open(&self) -> bool {
        self.mic_level > self.input_gate
    }

    /// Turns noise suppression on or off.
    pub fn toggle_denoise(&mut self) {
        self.denoise = !self.denoise;
    }

    /// Turns key clicks on or off.
    pub fn toggle_typing_clicks(&mut self) {
        self.typing_clicks = !self.typing_clicks;
    }

    /// Moves how loud key clicks are.
    pub fn nudge_typing_volume(&mut self, delta: f32) {
        self.typing_volume = (self.typing_volume + delta).clamp(0.0, 1.0);
    }

    /// The sound a key should make, or nothing when the user has asked for quiet.
    pub fn click_for(&self, key: char) -> Option<crate::audio::blip::Blip> {
        (self.typing_clicks && self.typing_volume > 0.0).then_some(
            crate::audio::blip::Blip::Click {
                key,
                volume: self.typing_volume,
            },
        )
    }

    /// Moves the noise floor by a step of the meter.
    pub fn nudge_gate(&mut self, delta: f32) {
        self.calibrating = None;
        self.input_gate = (self.input_gate + delta).clamp(0.0, GATE_CEILING);
    }

    /// Starts listening to the room to find its floor.
    pub fn start_calibration(&mut self) {
        self.calibrating = Some(Calibration {
            until: std::time::Instant::now() + CALIBRATION,
            peak: 0.0,
        });
    }

    /// Feeds the running measurement, if there is one.
    pub fn observe_level(&mut self, level: f32) {
        if let Some(calibration) = self.calibrating.as_mut()
            && std::time::Instant::now() < calibration.until
        {
            calibration.peak = calibration.peak.max(level);
        }
    }

    /// Ends the measurement once its time is up, and returns the gate it decided on.
    /// `None` while it is still listening, or when nothing is running.
    pub fn finish_calibration(&mut self) -> Option<f32> {
        let calibration = self.calibrating?;
        if std::time::Instant::now() < calibration.until {
            return None;
        }
        self.calibrating = None;
        self.input_gate = (calibration.peak + CALIBRATION_MARGIN).clamp(0.0, GATE_CEILING);
        Some(self.input_gate)
    }

    /// Returns true if a mode switch happened recently (< 200 ms).
    pub fn is_transitioning(&self) -> bool {
        self.mode_transition_at
            .map(|at| at.elapsed().as_millis() < 200)
            .unwrap_or(false)
    }

    /// Refreshes devices and focuses the current routing choice when settings open
    /// or the user explicitly asks for a refresh.
    pub fn refresh_devices(&mut self) {
        self.refresh_device_lists(false);
    }

    /// Detects hotplug while settings remain open, including devices that do not
    /// cause a stream recovery. Preserve the item being browsed by name, not index.
    pub fn poll_devices(&mut self) {
        self.refresh_device_lists(true);
    }

    fn refresh_device_lists(&mut self, preserve_selection: bool) {
        if let Ok(inputs) = crate::audio::device::list_input_devices() {
            self.update_device_list(Side::Microphone, inputs, preserve_selection);
        }
        if let Ok(outputs) = crate::audio::device::list_output_devices() {
            self.update_device_list(Side::Speaker, outputs, preserve_selection);
        }
    }

    /// Index zero is the system-default choice; physical devices start at one.
    pub fn update_devices(&mut self, side: Side, devices: Vec<AudioDeviceInfo>) {
        self.update_device_list(side, devices, false);
    }

    fn update_device_list(
        &mut self,
        side: Side,
        devices: Vec<AudioDeviceInfo>,
        preserve_selection: bool,
    ) {
        let (list, selected, active, following) = match side {
            Side::Microphone => (
                &mut self.input_devices,
                &mut self.selected_input_idx,
                &self.active_input_name,
                self.follow_input,
            ),
            Side::Speaker => (
                &mut self.output_devices,
                &mut self.selected_output_idx,
                &self.active_output_name,
                self.follow_output,
            ),
        };
        let highlighted = selected
            .checked_sub(1)
            .and_then(|index| list.get(index))
            .map(|device| device.name.as_str());
        let retained = if preserve_selection {
            if *selected == 0 {
                Some(0)
            } else {
                devices
                    .iter()
                    .position(|device| Some(device.name.as_str()) == highlighted)
                    .map(|index| index + 1)
            }
        } else {
            None
        };
        *list = devices;
        *selected = retained.unwrap_or_else(|| {
            if following {
                0
            } else {
                list.iter()
                    .position(|device| Some(&device.name) == active.as_ref())
                    .map(|index| index + 1)
                    .unwrap_or(0)
            }
        });
    }

    /// Cycles through sections in the Settings view.
    pub fn settings_next_section(&mut self, forward: bool) {
        use SettingsSection::*;
        let order = [InputDevice, OutputDevice, MicTest, Typing];
        let at = order
            .iter()
            .position(|section| *section == self.settings_section)
            .unwrap_or(0);
        let step = if forward { 1 } else { order.len() - 1 };
        self.settings_section = order[(at + step) % order.len()];
        self.settings_error = None;
    }

    /// Navigates items within the active settings section.
    pub fn settings_navigate_item(&mut self, forward: bool) {
        match self.settings_section {
            SettingsSection::InputDevice => {
                let len = self.input_devices.len() + 1;
                self.selected_input_idx = if forward {
                    (self.selected_input_idx + 1) % len
                } else {
                    (self.selected_input_idx + len - 1) % len
                };
            }
            SettingsSection::OutputDevice => {
                let len = self.output_devices.len() + 1;
                self.selected_output_idx = if forward {
                    (self.selected_output_idx + 1) % len
                } else {
                    (self.selected_output_idx + len - 1) % len
                };
            }
            SettingsSection::MicTest | SettingsSection::Typing => {
                self.settings_next_section(forward);
            }
        }
        self.settings_error = None;
    }

    /// Returns the currently highlighted input device.
    pub fn selected_input_device(&self) -> Option<&AudioDeviceInfo> {
        self.selected_input_idx
            .checked_sub(1)
            .and_then(|idx| self.input_devices.get(idx))
    }

    /// Returns the currently highlighted output device.
    pub fn selected_output_device(&self) -> Option<&AudioDeviceInfo> {
        self.selected_output_idx
            .checked_sub(1)
            .and_then(|idx| self.output_devices.get(idx))
    }

    /// Whether the microphone is open right now.
    pub fn mic_open(&self) -> bool {
        if self.muted {
            return false;
        }
        if self.ptt_mode {
            return self.ptt_active;
        }
        true
    }

    /// Takes the typed message and clears the input field.
    /// The names an `@` at the end of the input could be, in order: everyone else in the
    /// room whose name starts with what follows it. Empty when no `@` is being typed.
    pub fn suggestions(&self) -> Vec<String> {
        if self.dismissed.as_deref() == Some(self.input.as_str()) {
            return Vec::new();
        }
        let typed = match &self.completing {
            Some(completing) => completing.typed.clone(),
            None => match self.at_being_typed() {
                Some(start) => self.input[start + 1..].to_string(),
                None => return Vec::new(),
            },
        };
        let typed = typed.to_lowercase();
        let mut names: Vec<String> = self
            .peers
            .iter()
            .filter(|peer| peer.id != self.me)
            .map(|peer| peer.name.clone())
            .filter(|name| name.to_lowercase().starts_with(&typed))
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup();
        names
    }

    /// Which suggestion Tab has put in the input, if any.
    pub fn suggestion_picked(&self) -> Option<usize> {
        self.completing.as_ref().map(|completing| completing.index)
    }

    /// Puts the next (or previous) suggestion in place of the `@` being typed. `false`
    /// when there is nothing to suggest, so Tab can go back to moving between channels.
    pub fn cycle_suggestion(&mut self, forward: bool) -> bool {
        let names = self.suggestions();
        if names.is_empty() {
            return false;
        }
        let (start, typed, index) = match self.completing.take() {
            Some(c) => {
                let index = if forward {
                    (c.index + 1) % names.len()
                } else {
                    (c.index + names.len() - 1) % names.len()
                };
                (c.start, c.typed, index)
            }
            None => {
                let start = self.at_being_typed().expect("suggestions imply an @");
                let typed = self.input[start + 1..].to_string();
                (start, typed, if forward { 0 } else { names.len() - 1 })
            }
        };
        self.input.truncate(start);
        self.input.push('@');
        self.input.push_str(&names[index]);
        self.completing = Some(Completing {
            start,
            typed,
            index,
        });
        true
    }

    /// Enter with the list open takes the suggestion on show, or the first one, and
    /// leaves a space after it. `false` when there is no list, and Enter sends.
    pub fn accept_suggestion(&mut self) -> bool {
        if self.suggestions().is_empty() {
            return false;
        }
        if self.completing.is_none() {
            self.cycle_suggestion(true);
        }
        self.completing = None;
        self.input.push(' ');
        true
    }

    /// Esc with the list open closes it and puts back what you had typed. `false`
    /// when there is no list, so Esc keeps its other jobs.
    pub fn dismiss_suggestions(&mut self) -> bool {
        if self.suggestions().is_empty() {
            return false;
        }
        if let Some(c) = self.completing.take() {
            self.input.truncate(c.start);
            self.input.push('@');
            self.input.push_str(&c.typed);
        }
        self.dismissed = Some(self.input.clone());
        true
    }

    /// The input changed by hand: whatever Tab had picked is now just text.
    pub fn edited(&mut self) {
        self.completing = None;
    }

    /// Where the `@` of the word at the end of the input is, when that word is one.
    fn at_being_typed(&self) -> Option<usize> {
        // Past the whole whitespace character: some are wider than a byte.
        let start = self
            .input
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, space)| at + space.len_utf8());
        self.input[start..].starts_with('@').then_some(start)
    }

    pub fn take_input(&mut self) -> Option<String> {
        let text = self.input.trim();
        let len = text.chars().count();
        if len > MAX_CHAT_CHARS {
            self.notice(format!(
                "message too long ({len} characters, limit {MAX_CHAT_CHARS})"
            ));
            return None;
        }

        self.completing = None;
        self.dismissed = None;
        let text = text.to_string();
        self.input.clear();
        (!text.is_empty()).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::RoomSnapshot;

    fn peer(seed: u8, channel: Option<ChannelId>) -> PeerInfo {
        PeerInfo {
            id: PeerId([seed; 32]),
            name: format!("user{seed}"),
            channel,
            muted: false,
            deafened: false,
            afk: false,
        }
    }

    fn welcomed() -> App {
        let mut app = App::new(PeerId([1; 32]), "kod".into());
        app.apply(Event::Welcome {
            me: PeerId([1; 32]),
            room: RoomSnapshot {
                room_name: "oda".into(),
                channels: vec!["general".into(), "gaming".into(), "music".into()],
                peers: vec![peer(1, None), peer(2, Some(ChannelId(1)))],
                recent_chat: vec![],
            },
        });
        app
    }

    #[test]
    fn welcome_populates_the_room() {
        let app = welcomed();
        assert_eq!(app.room_name, "oda");
        assert_eq!(app.channels.len(), 3);
        assert_eq!(app.peers.len(), 2);
        assert_eq!(app.viewing, ChannelId(0));
        assert_eq!(app.voice, None, "sese otomatik girilmemeli");
    }

    #[test]
    fn settings_toggle_and_navigation() {
        let mut app = welcomed();
        assert_eq!(app.view_mode, ViewMode::Chat);

        app.toggle_settings();
        assert_eq!(app.view_mode, ViewMode::Settings);
        assert_eq!(app.settings_section, SettingsSection::InputDevice);

        app.settings_next_section(true);
        assert_eq!(app.settings_section, SettingsSection::OutputDevice);

        app.settings_next_section(true);
        assert_eq!(app.settings_section, SettingsSection::MicTest);

        app.settings_next_section(true);
        assert_eq!(app.settings_section, SettingsSection::Typing);

        app.settings_next_section(true);
        assert_eq!(app.settings_section, SettingsSection::InputDevice);

        app.settings_next_section(false);
        assert_eq!(app.settings_section, SettingsSection::Typing);

        app.toggle_settings();
        assert_eq!(app.view_mode, ViewMode::Chat);
        assert_eq!(app.mic_test, MicTest::Off);
    }

    #[test]
    fn settings_item_navigation() {
        let mut app = welcomed();
        app.input_devices = vec![
            AudioDeviceInfo {
                name: "Mic 1".into(),
                sample_rate: 48000,
                channels: 1,
                is_default: true,
                is_supported: true,
            },
            AudioDeviceInfo {
                name: "Mic 2".into(),
                sample_rate: 48000,
                channels: 2,
                is_default: false,
                is_supported: true,
            },
        ];
        app.settings_section = SettingsSection::InputDevice;
        assert_eq!(app.selected_input_idx, 0);

        app.settings_navigate_item(true);
        assert_eq!(app.selected_input_idx, 1);

        app.settings_navigate_item(true);
        assert_eq!(app.selected_input_idx, 2);
        assert_eq!(app.selected_input_device().unwrap().name, "Mic 2");

        app.settings_navigate_item(true);
        assert_eq!(app.selected_input_idx, 0);
        assert!(
            app.selected_input_device().is_none(),
            "zero selects system default"
        );
        app.settings_navigate_item(false);
        assert_eq!(app.selected_input_idx, 2);
    }

    #[test]
    fn refreshed_device_lists_keep_the_routing_mode_and_navigation_valid() {
        let mut app = welcomed();
        let devices = vec![
            AudioDeviceInfo {
                name: "Built-in".into(),
                sample_rate: 48_000,
                channels: 1,
                is_default: true,
                is_supported: true,
            },
            AudioDeviceInfo {
                name: "Headset".into(),
                sample_rate: 16_000,
                channels: 1,
                is_default: false,
                is_supported: true,
            },
        ];
        for side in [Side::Microphone, Side::Speaker] {
            app.update_devices(side, devices.clone());
            let selected = if side == Side::Microphone {
                app.selected_input_idx
            } else {
                app.selected_output_idx
            };
            assert_eq!(selected, 0, "following highlights the system-default row");
        }
        app.follow_input = false;
        app.active_input_name = Some("Headset".into());
        let mut reordered = devices;
        reordered.reverse();
        app.update_devices(Side::Microphone, reordered);
        assert_eq!(app.selected_input_idx, 1);
        assert_eq!(app.selected_input_device().unwrap().name, "Headset");
        app.update_devices(Side::Microphone, vec![]);
        assert_eq!(app.selected_input_idx, 0);
        assert!(!app.follow_input, "refresh is not a user choice");
        assert!(app.selected_input_device().is_none());
        app.settings_section = SettingsSection::InputDevice;
        app.settings_navigate_item(false);
        app.settings_navigate_item(true);
        assert_eq!(
            app.selected_input_idx, 0,
            "default is reachable even with no devices"
        );
    }

    #[test]
    fn hotplug_updates_actual_audio_and_the_open_picker_without_stealing_selection() {
        use crate::audio::device::Recovered;
        use crate::config::Config;
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = welcomed();
        app.view_mode = ViewMode::Settings;
        app.voice_available = true;
        app.follow_input = false;
        app.follow_output = false;
        app.active_input_name = Some("Headset mic".into());
        app.active_output_name = Some("Headset speaker".into());
        let device = |name: &str, default: bool| AudioDeviceInfo {
            name: name.into(),
            sample_rate: 48_000,
            channels: 1,
            is_default: default,
            is_supported: true,
        };
        let inputs = vec![
            device("Headset mic", true),
            device("BlackHole mic", false),
            device("Built-in mic", false),
        ];
        let outputs = vec![
            device("Headset speaker", true),
            device("BlackHole speaker", false),
            device("Built-in speaker", false),
        ];
        app.update_devices(Side::Microphone, inputs.clone());
        app.update_devices(Side::Speaker, outputs.clone());
        let mut config = Config::default();
        config.set_gate("Headset mic", 0.4);
        config.set_gate("Built-in mic", 0.2);
        app.input_gate = 0.4;

        // The streams recover to built-in devices while the screen is open.
        // Both the rail and picker must show the actual destination, not the
        // remembered headset or the first available device (BlackHole).
        (config, _) = crate::ui::apply_audio_change(
            &mut app,
            config,
            &Recovered {
                side: Side::Microphone,
                device: Some("Built-in mic".into()),
            },
        );
        (config, _) = crate::ui::apply_audio_change(
            &mut app,
            config,
            &Recovered {
                side: Side::Speaker,
                device: Some("Built-in speaker".into()),
            },
        );
        app.update_device_list(
            Side::Microphone,
            vec![device("BlackHole mic", false), device("Built-in mic", true)],
            true,
        );
        app.update_device_list(
            Side::Speaker,
            vec![
                device("BlackHole speaker", false),
                device("Built-in speaker", true),
            ],
            true,
        );
        assert_eq!(app.active_input_name.as_deref(), Some("Built-in mic"));
        assert_eq!(app.active_output_name.as_deref(), Some("Built-in speaker"));
        assert_eq!(app.selected_input_device().unwrap().name, "Built-in mic");
        assert_eq!(
            app.selected_output_device().unwrap().name,
            "Built-in speaker"
        );
        assert_eq!(app.input_gate, 0.2);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::view::draw(frame, &app, &crate::ui::theme::Theme::from_env()))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            !screen.contains("Headset"),
            "disconnected devices must disappear everywhere"
        );
        assert!(
            screen.matches("Built-in mic").count() >= 2,
            "rail and picker agree"
        );
        assert!(
            screen.matches("Built-in speaker").count() >= 2,
            "rail and picker agree"
        );

        // Reconnecting updates the cached list even though a pinned route emits
        // no recovery event. This must not silently turn tracking back on.
        app.update_device_list(Side::Microphone, inputs.clone(), true);
        app.update_device_list(Side::Speaker, outputs.clone(), true);
        assert!(app.input_devices.iter().any(|d| d.name == "Headset mic"));
        assert!(
            app.output_devices
                .iter()
                .any(|d| d.name == "Headset speaker")
        );
        assert_eq!(app.selected_input_device().unwrap().name, "Built-in mic");
        assert_eq!(
            app.selected_output_device().unwrap().name,
            "Built-in speaker"
        );
        assert!(!app.follow_input && !app.follow_output);

        terminal
            .draw(|frame| crate::ui::view::draw(frame, &app, &crate::ui::theme::Theme::from_env()))
            .unwrap();
        let reconnected: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            reconnected.contains("Headset mic") && reconnected.contains("Headset speaker"),
            "the reconnected headset appears without reopening settings or pressing refresh"
        );
        assert!(reconnected.matches("Built-in mic").count() >= 2);
        assert!(reconnected.matches("Built-in speaker").count() >= 2);

        // Browsing another device survives periodic refresh and list reordering.
        app.selected_input_idx = 2; // BlackHole, not the active built-in microphone.
        let mut reordered = inputs;
        reordered.reverse();
        for _ in 0..3 {
            app.update_device_list(Side::Microphone, reordered.clone(), true);
            assert_eq!(app.selected_input_device().unwrap().name, "BlackHole mic");
        }
        // The user can choose the reconnected device using the usual settings path.
        app.selected_input_idx = 3;
        assert_eq!(app.selected_input_device().unwrap().name, "Headset mic");
        config = crate::ui::choose_audio_device(
            &mut app,
            Side::Microphone,
            Some("Headset mic"),
            config,
            |_| Ok("Headset mic".into()),
        )
        .unwrap();
        app.update_device_list(Side::Microphone, reordered, true);
        assert_eq!(app.active_input_name.as_deref(), Some("Headset mic"));
        assert_eq!(config.input_device.as_deref(), Some("Headset mic"));
        assert_eq!(app.selected_input_device().unwrap().name, "Headset mic");
        assert_eq!(app.input_gate, 0.4);
        assert_eq!(app.active_output_name.as_deref(), Some("Built-in speaker"));
    }

    #[test]
    fn polling_keeps_the_default_choice_and_follows_active_devices_when_selection_disappears() {
        let mut app = welcomed();
        let device = |name: &str| AudioDeviceInfo {
            name: name.into(),
            sample_rate: 48_000,
            channels: 1,
            is_default: false,
            is_supported: true,
        };
        app.update_devices(Side::Microphone, vec![device("Built-in")]);
        app.update_device_list(
            Side::Microphone,
            vec![device("Headset"), device("Built-in")],
            true,
        );
        assert_eq!(
            app.selected_input_idx, 0,
            "refresh must not turn default into a named selection"
        );
        app.follow_input = false;
        app.active_input_name = Some("Built-in".into());
        app.selected_input_idx = 1; // Browsing the headset.
        app.update_device_list(Side::Microphone, vec![device("Built-in")], true);
        assert_eq!(app.selected_input_device().unwrap().name, "Built-in");
        app.update_device_list(Side::Microphone, vec![], true);
        assert_eq!(app.selected_input_idx, 0);
        assert!(app.selected_input_device().is_none());
        assert!(
            !app.follow_input,
            "list changes never change routing intent"
        );
    }

    #[test]
    fn viewing_and_voice_channels_are_independent() {
        let mut app = welcomed();
        app.apply(Event::Roster(vec![
            peer(1, Some(ChannelId(2))),
            peer(2, Some(ChannelId(1))),
        ]));

        assert_eq!(
            app.voice,
            Some(ChannelId(2)),
            "the voice channel comes from the roster"
        );
        assert_eq!(
            app.viewing,
            ChannelId(0),
            "the viewed channel must not change"
        );

        app.view_next(true);
        assert_eq!(app.viewing, ChannelId(1));
        assert_eq!(
            app.voice,
            Some(ChannelId(2)),
            "browsing must not move the voice channel"
        );
    }

    #[test]
    fn a_channel_you_are_not_reading_is_marked_and_then_cleared() {
        let mut app = welcomed();
        app.apply(Event::Chat(ChatLine {
            channel: ChannelId(1),
            from: PeerId([2; 32]),
            text: "over here".into(),
            at: 1,
        }));
        assert!(app.unread.contains(&ChannelId(1)));

        app.view_next(true);
        assert_eq!(app.viewing, ChannelId(1));
        assert!(
            app.unread.is_empty(),
            "looking at a channel is what reading it means"
        );
    }

    fn chat_line(channel: u8, from: u8, text: &str) -> ChatLine {
        ChatLine {
            channel: ChannelId(channel),
            from: PeerId([from; 32]),
            text: text.into(),
            at: 1,
        }
    }

    fn chat(channel: u8, from: u8, text: &str) -> Event {
        Event::Chat(ChatLine {
            channel: ChannelId(channel),
            from: PeerId([from; 32]),
            text: text.into(),
            at: 1,
        })
    }

    /// A room of three: you (`user1`), `user2` and `user3`.
    fn three() -> App {
        let mut app = welcomed();
        let mut peers = app.peers.clone();
        peers.push(peer(3, None));
        app.apply(Event::Roster(peers));
        app
    }

    #[test]
    fn an_at_offers_everyone_else_and_narrows_as_you_type() {
        let mut app = three();
        app.input = "@".into();
        assert_eq!(app.suggestions(), ["user2", "user3"], "never yourself");
        app.input = "selam @USER3".into();
        assert_eq!(app.suggestions(), ["user3"]);
        for nothing in ["user", "a@u", "@user2 ", "@zz"] {
            app.input = nothing.into();
            assert!(app.suggestions().is_empty(), "{nothing:?}");
        }
    }

    #[test]
    fn a_wide_space_before_the_at_does_not_split_a_character() {
        let mut app = three();
        for space in ['\u{3000}', '\u{00A0}', '\u{2003}'] {
            app.input = format!("selam{space}@us");
            assert_eq!(app.suggestions(), ["user2", "user3"], "{space:?}");
        }
    }

    #[test]
    fn tab_walks_the_suggestions_and_fills_them_in() {
        let mut app = three();
        app.input = "hey @u".into();
        assert!(app.cycle_suggestion(true));
        assert_eq!(app.input, "hey @user2");
        assert_eq!(
            app.suggestions(),
            ["user2", "user3"],
            "the list stays while you walk it"
        );
        assert_eq!(app.suggestion_picked(), Some(0));
        assert!(app.cycle_suggestion(true));
        assert_eq!(app.input, "hey @user3");
        assert!(app.cycle_suggestion(true));
        assert_eq!(app.input, "hey @user2", "it wraps around");
        assert!(app.cycle_suggestion(false));
        assert_eq!(app.input, "hey @user3");
    }

    #[test]
    fn enter_takes_the_suggestion_instead_of_sending() {
        let mut app = three();
        app.input = "@user".into();
        assert!(
            app.accept_suggestion(),
            "with a list open, enter picks from it"
        );
        assert_eq!(app.input, "@user2 ");
        assert!(app.suggestions().is_empty());
        assert!(
            !app.accept_suggestion(),
            "with nothing open, enter sends as before"
        );
    }

    #[test]
    fn escape_puts_back_what_you_typed_and_closes_the_list() {
        let mut app = three();
        app.input = "@u".into();
        app.cycle_suggestion(true);
        assert!(app.dismiss_suggestions());
        assert_eq!(app.input, "@u");
        assert!(app.suggestions().is_empty());
        app.input.push('s');
        app.edited();
        assert_eq!(
            app.suggestions(),
            ["user2", "user3"],
            "typing opens it again"
        );
    }

    #[test]
    fn without_suggestions_tab_is_left_to_the_channels() {
        let mut app = three();
        app.input = "selam".into();
        assert!(!app.cycle_suggestion(true));
        assert_eq!(app.input, "selam");
    }

    #[test]
    fn a_mention_elsewhere_marks_its_channel_until_you_look() {
        let mut app = welcomed();
        assert!(app.mentions_me(&chat_line(1, 2, "@user1 gel")));
        app.apply(chat(1, 2, "@user1 gel"));
        assert!(app.mentioned.contains(&ChannelId(1)));

        app.view_next(true);
        assert!(
            app.mentioned.is_empty(),
            "reading the channel answers the mention"
        );
    }

    #[test]
    fn a_mention_tugs_the_string_and_your_own_words_do_not() {
        let mut app = welcomed();
        app.apply(chat(0, 1, "note to self @user1"));
        assert!(
            app.mention_at.is_none(),
            "naming yourself is not being called"
        );
        assert!(app.mentioned.is_empty());

        app.apply(chat(0, 2, "selam"));
        assert!(
            app.mention_at.is_none(),
            "an ordinary message is not a mention"
        );

        app.apply(chat(0, 2, "@user1 bak"));
        assert!(app.mention_at.is_some());
        assert!(
            app.mentioned.is_empty(),
            "the channel in front of you needs no mark"
        );
        assert!(
            app.needs_animation(),
            "the string has to be drawn while it moves"
        );
    }

    #[test]
    fn the_channel_in_front_of_you_and_your_own_words_are_never_unread() {
        let mut app = welcomed();
        app.apply(Event::Chat(ChatLine {
            channel: ChannelId(0),
            from: PeerId([2; 32]),
            text: "right here".into(),
            at: 1,
        }));
        assert!(app.unread.is_empty(), "you are looking straight at it");

        app.apply(Event::Chat(ChatLine {
            channel: ChannelId(1),
            from: PeerId([1; 32]),
            text: "mine".into(),
            at: 2,
        }));
        assert!(
            app.unread.is_empty(),
            "you do not need telling about your own message"
        );
    }

    #[test]
    fn typing_makes_no_sound_until_it_is_switched_on() {
        let mut app = welcomed();
        assert_eq!(app.click_for('a'), None);

        app.toggle_typing_clicks();
        assert!(app.click_for('a').is_some());

        app.nudge_typing_volume(-1.0);
        assert_eq!(
            app.click_for('a'),
            None,
            "turned all the way down is off too"
        );
    }

    #[test]
    fn the_click_volume_stays_on_its_dial() {
        let mut app = welcomed();
        for _ in 0..50 {
            app.nudge_typing_volume(0.1);
        }
        assert_eq!(app.typing_volume, 1.0);
        for _ in 0..50 {
            app.nudge_typing_volume(-0.1);
        }
        assert_eq!(app.typing_volume, 0.0);
    }

    #[test]
    fn every_settings_section_can_be_reached_in_both_directions() {
        let mut app = welcomed();
        let mut seen = vec![app.settings_section];
        for _ in 0..3 {
            app.settings_next_section(true);
            seen.push(app.settings_section);
        }
        assert_eq!(seen.len(), 4);
        seen.sort_by_key(|section| format!("{section:?}"));
        seen.dedup();
        assert_eq!(
            seen.len(),
            4,
            "tab must reach all four, not loop through three"
        );

        app.settings_next_section(true);
        assert_eq!(
            app.settings_section,
            SettingsSection::InputDevice,
            "and wrap"
        );
        app.settings_next_section(false);
        assert_eq!(
            app.settings_section,
            SettingsSection::Typing,
            "in both directions"
        );
    }

    #[test]
    fn channel_view_wraps_in_both_directions() {
        let mut app = welcomed();
        app.view_next(false);
        assert_eq!(app.viewing, ChannelId(2), "must wrap backwards");
        app.view_next(true);
        assert_eq!(app.viewing, ChannelId(0), "must wrap forwards");
    }

    #[test]
    fn chat_is_filtered_by_channel_but_notices_are_not() {
        let mut app = welcomed();
        app.apply(Event::Chat(ChatLine {
            channel: ChannelId(0),
            from: PeerId([2; 32]),
            text: "general message".into(),
            at: 1,
        }));
        app.apply(Event::Chat(ChatLine {
            channel: ChannelId(1),
            from: PeerId([2; 32]),
            text: "gaming message".into(),
            at: 2,
        }));
        app.apply(Event::Notice("user2 joined the room".into()));

        let visible: Vec<String> = app
            .visible_lines()
            .iter()
            .map(|line| match line {
                Line::Chat(c) => c.text.clone(),
                Line::Notice { text, .. } => text.clone(),
            })
            .collect();
        assert_eq!(visible, vec!["general message", "user2 joined the room"]);

        app.view_next(true);
        let visible: Vec<String> = app
            .visible_lines()
            .iter()
            .map(|line| match line {
                Line::Chat(c) => c.text.clone(),
                Line::Notice { text, .. } => text.clone(),
            })
            .collect();
        assert_eq!(visible, vec!["gaming message", "user2 joined the room"]);
    }

    #[test]
    fn roster_drives_channel_membership_display() {
        let mut app = welcomed();
        assert_eq!(app.peers_in(ChannelId(1)).len(), 1);
        assert_eq!(app.peers_in(ChannelId(0)).len(), 0);

        app.apply(Event::Roster(vec![
            peer(1, Some(ChannelId(0))),
            peer(2, None),
        ]));
        assert_eq!(app.peers_in(ChannelId(0)).len(), 1);
        assert_eq!(app.peers_in(ChannelId(1)).len(), 0);
    }

    #[test]
    fn input_is_trimmed_and_blank_input_sends_nothing() {
        let mut app = welcomed();
        app.input = "   ".into();
        assert_eq!(app.take_input(), None);
        assert!(app.input.is_empty(), "blank input must be cleared too");

        app.input = "  selam  ".into();
        assert_eq!(app.take_input().as_deref(), Some("selam"));
    }

    #[test]
    fn overlong_input_is_kept_with_a_notice_showing_the_length_and_limit() {
        let len = MAX_CHAT_CHARS + 1;
        for ch in ["a", "é"] {
            let mut app = welcomed();
            let input = format!("  {}  ", ch.repeat(len));
            app.input = input.clone();

            assert!(app.take_input().is_none());
            assert_eq!(app.input, input);
            let notice = last_notice(&app);
            assert!(notice.contains(&len.to_string()), "{notice}");
            assert!(notice.contains(&MAX_CHAT_CHARS.to_string()), "{notice}");
        }
    }

    #[test]
    fn input_at_the_character_limit_is_trimmed_and_sent() {
        for ch in ["a", "é"] {
            let mut app = welcomed();
            let text = ch.repeat(MAX_CHAT_CHARS);
            app.input = format!("  {text}  ");

            assert_eq!(app.take_input(), Some(text));
            assert!(app.input.is_empty());
        }
    }

    #[test]
    fn history_is_bounded() {
        let mut app = welcomed();
        app.history_limit = 50;
        for i in 0..100 {
            app.apply(Event::Notice(format!("bildirim {i}")));
        }
        assert_eq!(app.lines.len(), 50);
    }

    #[test]
    fn a_dropout_is_reported_now_and_not_forever() {
        let mut app = welcomed();
        assert!(!app.recently_dropped());

        app.note_dropouts(3);
        assert!(app.recently_dropped(), "a fresh dropout must show");
        assert_eq!(app.audio_dropouts, 3);

        app.note_dropouts(3);
        assert!(
            app.recently_dropped(),
            "an unchanged total is the same dropout, still inside its window"
        );

        app.dropped_at = Some(std::time::Instant::now() - DROPOUT_MEMORY * 2);
        assert!(
            !app.recently_dropped(),
            "old trouble must stop being reported"
        );
    }

    #[test]
    fn the_recorded_test_keeps_the_speaker_shut_while_the_microphone_is_open() {
        let mut app = welcomed();
        app.toggle_recorded_test();
        assert_eq!(
            app.mic_test,
            MicTest::Recording,
            "recording comes first, on its own"
        );

        app.mic_test_until = Some(std::time::Instant::now());
        assert!(app.advance_mic_test());
        assert_eq!(
            app.mic_test,
            MicTest::Playing,
            "and only then does the speaker open"
        );

        app.mic_test_until = Some(std::time::Instant::now());
        assert!(app.advance_mic_test());
        assert_eq!(app.mic_test, MicTest::Off);
        assert!(!app.advance_mic_test(), "and it stays over");
    }

    #[test]
    fn space_stops_a_test_that_is_already_running() {
        let mut app = welcomed();
        app.toggle_recorded_test();
        app.toggle_recorded_test();
        assert_eq!(app.mic_test, MicTest::Off);
        assert_eq!(app.mic_test_until, None);
    }

    #[test]
    fn monitoring_that_starts_howling_is_cut_off() {
        let mut app = welcomed();
        app.toggle_monitor();
        assert_eq!(app.mic_test, MicTest::Monitoring);

        assert!(
            !app.watch_for_feedback(1.0),
            "one loud frame is not yet a verdict"
        );
        app.loud_since = Some(std::time::Instant::now() - RUNAWAY_FOR * 2);

        assert!(
            app.watch_for_feedback(1.0),
            "but a level that never comes down is"
        );
        assert_eq!(app.mic_test, MicTest::Off);
        assert!(app.fed_back, "and the interface has to be able to say why");
    }

    #[test]
    fn a_loud_voice_with_gaps_in_it_is_not_feedback() {
        let mut app = welcomed();
        app.toggle_monitor();
        app.loud_since = Some(std::time::Instant::now() - RUNAWAY_FOR * 2);

        // A syllable ends. Speech does that; a howling room does not.
        assert!(!app.watch_for_feedback(0.2));
        assert!(!app.watch_for_feedback(1.0), "and the clock starts over");
        assert_eq!(app.mic_test, MicTest::Monitoring);
    }

    #[test]
    fn the_recorded_test_cannot_feed_back_by_definition() {
        let mut app = welcomed();
        app.toggle_recorded_test();
        app.loud_since = Some(std::time::Instant::now() - RUNAWAY_FOR * 2);
        assert!(
            !app.watch_for_feedback(1.0),
            "there is no loop to cut: the speaker is shut while the microphone is open"
        );
        assert_eq!(app.mic_test, MicTest::Recording);
    }

    #[test]
    fn the_gate_cannot_be_pushed_off_either_end_of_the_meter() {
        let mut app = welcomed();
        for _ in 0..100 {
            app.nudge_gate(-0.05);
        }
        assert_eq!(
            app.input_gate, 0.0,
            "the bottom of the meter means never gate"
        );

        for _ in 0..100 {
            app.nudge_gate(0.05);
        }
        assert_eq!(
            app.input_gate, GATE_CEILING,
            "and it must never eat the voice entirely"
        );
    }

    #[test]
    fn the_gate_says_whether_anything_is_getting_through() {
        let mut app = welcomed();
        app.input_gate = 0.3;

        app.mic_level = 0.1;
        assert!(!app.gate_open(), "room noise stays home");
        app.mic_level = 0.5;
        assert!(app.gate_open());
    }

    #[test]
    fn measuring_the_room_settles_above_the_loudest_thing_it_heard() {
        let mut app = welcomed();
        app.start_calibration();
        assert!(
            app.needs_animation(),
            "a measurement has to keep the loop awake"
        );
        assert_eq!(app.finish_calibration(), None, "it is still listening");

        for level in [0.05, 0.22, 0.11] {
            app.observe_level(level);
        }
        // Run the clock out rather than sleeping.
        app.calibrating.as_mut().unwrap().until = std::time::Instant::now();

        let gate = app.finish_calibration().expect("its time is up");
        assert!(
            (gate - (0.22 + CALIBRATION_MARGIN)).abs() < 1e-6,
            "settled at {gate}"
        );
        assert_eq!(app.input_gate, gate);
        assert!(app.calibrating.is_none(), "and it is over");
        assert_eq!(app.finish_calibration(), None, "it does not fire twice");
    }

    #[test]
    fn a_level_arriving_after_the_measurement_is_not_counted() {
        let mut app = welcomed();
        app.start_calibration();
        app.observe_level(0.1);
        app.calibrating.as_mut().unwrap().until = std::time::Instant::now();

        app.observe_level(0.9);
        assert!(
            app.finish_calibration().unwrap() < 0.9,
            "someone talking after the window must not set the floor"
        );
    }

    #[test]
    fn touching_the_gate_by_hand_calls_off_a_measurement() {
        let mut app = welcomed();
        app.start_calibration();
        app.nudge_gate(0.05);
        assert!(app.calibrating.is_none(), "the user overruled it");
    }

    #[test]
    fn our_own_meter_reads_the_microphone_and_falls_silent_when_muted() {
        let mut app = welcomed();
        app.mic_level = 1.0;
        assert_eq!(app.level_of(app.me), 4);

        app.muted = true;
        assert_eq!(app.level_of(app.me), 0, "a muted meter must not move");
    }

    #[test]
    fn everyone_elses_meter_comes_from_the_audio_engine() {
        let mut app = welcomed();
        let bob = PeerId([2; 32]);
        assert_eq!(app.level_of(bob), 0, "someone we have not heard is quiet");

        app.peer_levels.insert(bob, 3);
        assert_eq!(app.level_of(bob), 3);
    }

    #[test]
    fn a_still_room_asks_for_no_redraws() {
        let mut app = welcomed();
        assert!(
            !app.needs_animation(),
            "nothing is moving, so nothing should wake the loop"
        );

        app.speaking.insert(PeerId([2; 32]));
        assert!(app.needs_animation(), "a travelling pulse needs frames");

        app.motion = false;
        assert!(
            !app.needs_animation(),
            "reduced motion must stop the frames, not just the pulse"
        );
    }

    #[test]
    fn microphone_is_open_by_default() {
        let app = welcomed();
        assert!(app.mic_open(), "in normal mode the microphone is open");
    }

    #[test]
    fn muting_closes_the_microphone_in_every_mode() {
        let mut app = welcomed();
        app.muted = true;
        assert!(!app.mic_open());

        app.ptt_mode = true;
        app.ptt_active = true;
        assert!(!app.mic_open(), "mute must override push-to-talk");
    }

    #[test]
    fn push_to_talk_keeps_the_microphone_shut_until_pressed() {
        let mut app = welcomed();
        app.ptt_mode = true;
        assert!(
            !app.mic_open(),
            "nothing may be transmitted before the key is pressed"
        );

        app.ptt_active = true;
        assert!(app.mic_open());

        app.ptt_active = false;
        assert!(!app.mic_open(), "must close when the key is released");
    }

    #[test]
    fn deafened_state_comes_from_the_roster() {
        let mut app = welcomed();
        assert!(!app.deafened);

        let mut me = peer(1, None);
        me.deafened = true;
        app.apply(Event::Roster(vec![me]));
        assert!(app.deafened, "the deafened flag comes from the coordinator");
    }

    #[test]
    fn afk_state_comes_from_the_roster() {
        let mut app = welcomed();
        assert!(!app.afk);

        let mut me = peer(1, None);
        me.afk = true;
        app.apply(Event::Roster(vec![me]));
        assert!(app.afk, "the afk flag comes from the coordinator");
    }

    #[test]
    fn disconnect_ends_the_session() {
        let mut app = welcomed();
        assert!(app.ended.is_none());
        app.apply(Event::Disconnected("the room closed".into()));
        assert_eq!(app.ended.as_deref(), Some("the room closed"));
    }

    #[test]
    fn unknown_sender_falls_back_to_short_id() {
        let app = welcomed();
        assert_eq!(app.name_of(PeerId([2; 32])), "user2");
        assert_eq!(app.name_of(PeerId([9; 32])), PeerId([9; 32]).short());
    }

    #[test]
    fn a_relay_invite_is_not_called_a_code() {
        let mut app = App::new(PeerId([1; 32]), "lobby@relay.example.com".into());
        app.channels = vec!["general".into()];
        app.show_invite_code(false);
        let shown = last_notice(&app);
        assert!(shown.contains("invite: lobby@relay.example.com"), "{shown}");
        assert!(!shown.contains("invite code"), "{shown}");
    }

    #[test]
    fn invite_code_can_be_brought_back_in_full() {
        let mut app = App::new(PeerId([1; 32]), "n73w-kuqc-uog2-abcd".into());
        app.channels = vec!["general".into()];

        app.show_invite_code(false);
        let shown = last_notice(&app);
        assert!(shown.contains("n73w-kuqc-uog2-abcd"), "{shown}");
        assert!(!shown.contains("clipboard"), "{shown}");

        app.show_invite_code(true);
        assert!(last_notice(&app).contains("clipboard"));
    }

    #[test]
    fn f1_brings_back_the_passphrase_with_the_invite() {
        for invite in ["http://localhost:3340", "lobby@relay.example.com", "lobby"] {
            let mut app = App::new(PeerId([1; 32]), invite.into());
            app.channels = vec!["general".into()];
            app.passphrase = Some("chestnut-ferry-lens-moss".into());

            app.show_invite_code(false);
            let shown = last_notice(&app);
            assert!(shown.contains(invite), "{shown}");
            assert!(shown.contains("chestnut-ferry-lens-moss"), "{shown}");
            assert_eq!(
                app.invite_to_copy(),
                format!("tincan join {invite}\npassphrase: chestnut-ferry-lens-moss")
            );
        }
    }

    #[test]
    fn a_code_without_a_passphrase_copies_as_before() {
        let app = App::new(PeerId([1; 32]), "n73w-kuqc-uog2-abcd".into());
        assert_eq!(app.invite_to_copy(), "n73w-kuqc-uog2-abcd");
    }

    fn last_notice(app: &App) -> String {
        match app.visible_lines().last().unwrap() {
            Line::Notice { text, .. } => text.clone(),
            other => panic!("expected a notice, got {other:?}"),
        }
    }

    #[test]
    fn names_survive_after_a_peer_leaves() {
        let mut app = welcomed();
        app.apply(Event::Chat(ChatLine {
            channel: ChannelId(0),
            from: PeerId([2; 32]),
            text: "ben gidiyorum".into(),
            at: 1,
        }));
        assert_eq!(app.name_of(PeerId([2; 32])), "user2");

        app.apply(Event::Roster(vec![peer(1, None)]));

        assert_eq!(
            app.name_of(PeerId([2; 32])),
            "user2",
            "a departed peer's old message must not turn into a raw id"
        );
        assert_eq!(app.peers.len(), 1, "the people list must still be updated");
    }

    #[test]
    fn moving_through_the_roster_never_lands_on_you() {
        let mut app = welcomed();
        app.peers.push(peer(3, None));

        app.select_peer(true);
        assert_eq!(
            app.selected_peer,
            Some(PeerId([2; 32])),
            "the first press picks the first other person"
        );

        app.select_peer(true);
        assert_eq!(app.selected_peer, Some(PeerId([3; 32])));

        app.select_peer(true);
        assert_eq!(
            app.selected_peer,
            Some(PeerId([2; 32])),
            "it wraps past you rather than onto you — your own volume is not a thing you hear"
        );
    }

    #[test]
    fn everyone_is_at_full_volume_until_you_turn_them_down() {
        let mut app = welcomed();
        let other = PeerId([2; 32]);
        assert_eq!(
            app.gain_of(other),
            1.0,
            "nobody arrives quieter than the rest of the room"
        );

        app.select_peer(true);
        app.nudge_peer_volume(-PEER_VOLUME_STEP);
        assert!(
            (app.gain_of(other) - (1.0 - PEER_VOLUME_STEP)).abs() < 1e-6,
            "got {}",
            app.gain_of(other)
        );

        for _ in 0..100 {
            app.nudge_peer_volume(-PEER_VOLUME_STEP);
        }
        assert_eq!(
            app.gain_of(other),
            0.0,
            "the bottom of the range is silence, never a negative gain"
        );
    }

    #[test]
    fn a_quiet_talker_can_be_turned_up_but_only_so_far() {
        let mut app = welcomed();
        let other = PeerId([2; 32]);
        app.select_peer(true);

        for _ in 0..100 {
            app.nudge_peer_volume(PEER_VOLUME_STEP);
        }
        assert_eq!(
            app.gain_of(other),
            PEER_VOLUME_MAX,
            "boosting has to stop somewhere, or the limiter spends the call pulling the room back down"
        );
    }

    #[test]
    fn letting_someone_back_in_returns_the_level_you_had_chosen() {
        let mut app = welcomed();
        let other = PeerId([2; 32]);
        app.select_peer(true);
        app.nudge_peer_volume(-PEER_VOLUME_STEP * 3.0);
        let chosen = app.gain_of(other);

        app.toggle_peer_silence();
        assert_eq!(app.gain_of(other), 0.0, "silence is silence");

        app.toggle_peer_silence();
        assert!(
            (app.gain_of(other) - chosen).abs() < 1e-6,
            "coming back must restore the level you picked, not jump to full: got {}",
            app.gain_of(other)
        );
    }

    #[test]
    fn the_cursor_lets_go_of_someone_who_leaves() {
        let mut app = welcomed();
        app.select_peer(true);
        assert_eq!(app.selected_peer, Some(PeerId([2; 32])));

        app.apply(Event::Roster(vec![peer(1, None)]));

        assert_eq!(
            app.selected_peer, None,
            "an arrow key must never quietly adjust somebody who has gone"
        );
    }

    #[test]
    fn scrolling_up_and_down_moves_within_bounds() {
        let mut app = welcomed();
        for i in 0..30 {
            app.apply(Event::Chat(ChatLine {
                channel: ChannelId(0),
                from: PeerId([2; 32]),
                text: format!("msg {i}"),
                at: 1000 + i,
            }));
        }

        assert_eq!(app.scroll_offset, 0);
        assert_eq!(app.unread_while_scrolled, 0);

        app.scroll_up(10);
        assert_eq!(app.scroll_offset, 10);

        app.scroll_down(4);
        assert_eq!(app.scroll_offset, 6);

        // Scrolling down past 0 resets cleanly
        app.scroll_down(20);
        assert_eq!(app.scroll_offset, 0);
    }

    #[test]
    fn new_message_while_scrolled_anchors_view_and_increments_unread() {
        let mut app = welcomed();
        for i in 0..20 {
            app.apply(Event::Chat(ChatLine {
                channel: ChannelId(0),
                from: PeerId([2; 32]),
                text: format!("msg {i}"),
                at: 1000 + i,
            }));
        }

        app.scroll_up(5);
        assert_eq!(app.scroll_offset, 5);
        assert_eq!(app.unread_while_scrolled, 0);

        // New message arrives on viewed channel while scrolled up
        app.apply(Event::Chat(ChatLine {
            channel: ChannelId(0),
            from: PeerId([2; 32]),
            text: "new message".into(),
            at: 2000,
        }));

        // Offset is anchored (+1) so current lines on screen don't move
        assert_eq!(app.scroll_offset, 6);
        assert_eq!(app.unread_while_scrolled, 1);

        // Returning to bottom resets offset and unread
        app.scroll_to_bottom();
        assert_eq!(app.scroll_offset, 0);
        assert_eq!(app.unread_while_scrolled, 0);
    }

    #[test]
    fn switching_channel_resets_scroll_offset() {
        let mut app = welcomed();
        for i in 0..10 {
            app.apply(Event::Chat(ChatLine {
                channel: ChannelId(0),
                from: PeerId([2; 32]),
                text: format!("msg {i}"),
                at: 1000 + i,
            }));
        }

        app.scroll_up(4);
        assert_eq!(app.scroll_offset, 4);

        app.view_next(true);
        assert_eq!(
            app.scroll_offset, 0,
            "switching channel must reset scroll offset"
        );
    }

    use crate::net::voice::PeerLink;
    use std::time::Duration;

    /// A room of four: us (1) and three others in general.
    fn crowd() -> App {
        let mut app = welcomed();
        app.apply(Event::Roster(vec![
            peer(1, Some(ChannelId(0))),
            peer(2, Some(ChannelId(0))),
            peer(3, Some(ChannelId(0))),
            peer(4, Some(ChannelId(0))),
        ]));
        app
    }

    fn links(app: &mut App, readings: &[(u8, bool, u64)]) {
        let per_peer = readings
            .iter()
            .map(|&(seed, relayed, ms)| {
                (
                    PeerId([seed; 32]),
                    PeerLink {
                        relayed,
                        rtt: Duration::from_millis(ms),
                    },
                )
            })
            .collect();
        app.take_link(LinkStatus {
            per_peer,
            ..Default::default()
        });
    }

    #[test]
    fn one_slow_reading_marks_nobody() {
        let mut app = crowd();
        let bob = PeerId([2; 32]);
        links(&mut app, &[(2, false, 149)]);
        assert_eq!(app.trouble(bob).map(|t| t.0), None);
        links(&mut app, &[(2, false, 150)]);
        assert_eq!(
            app.trouble(bob).map(|t| t.0),
            None,
            "one spike is not a slow link"
        );
        links(&mut app, &[(2, false, 60)]);
        links(&mut app, &[(2, false, 200)]);
        assert_eq!(
            app.trouble(bob).map(|t| t.0),
            None,
            "a dip in between starts the count again"
        );
        links(&mut app, &[(2, false, 200)]);
        assert_eq!(
            app.trouble(bob).map(|t| t.0),
            Some(Trouble::Slow),
            "the second in a row marks them"
        );
    }

    #[test]
    fn a_slow_link_holds_inside_the_band_and_clears_under_120ms() {
        let mut app = crowd();
        let bob = PeerId([2; 32]);
        links(&mut app, &[(2, false, 150)]);
        links(&mut app, &[(2, false, 150)]);
        links(&mut app, &[(2, false, 130)]);
        assert_eq!(
            app.trouble(bob).map(|t| t.0),
            Some(Trouble::Slow),
            "inside the band it holds"
        );
        links(&mut app, &[(2, false, 119)]);
        assert_eq!(app.trouble(bob).map(|t| t.0), None);
    }

    #[test]
    fn a_relay_is_trouble_however_fast() {
        let mut app = crowd();
        links(&mut app, &[(2, true, 20)]);
        assert_eq!(
            app.trouble(PeerId([2; 32])).map(|t| t.0),
            Some(Trouble::Relay)
        );
    }

    #[test]
    fn a_relay_outranks_a_slower_direct_link() {
        let mut app = crowd();
        links(&mut app, &[(3, false, 400), (4, true, 200)]);
        links(&mut app, &[(3, false, 400), (4, true, 200)]);
        let (who, kind, link) = app.worst_trouble().unwrap();
        assert_eq!((who, kind), (PeerId([4; 32]), Trouble::Relay));
        assert_eq!(link.rtt, Duration::from_millis(200));
    }

    #[test]
    fn equal_troubles_pick_the_same_person_every_tick() {
        let mut app = crowd();
        links(&mut app, &[(4, true, 200), (3, true, 200)]);
        assert_eq!(app.worst_trouble().unwrap().0, PeerId([3; 32]));
    }

    #[test]
    fn a_peer_that_drops_off_the_link_is_forgotten() {
        let mut app = crowd();
        let bob = PeerId([2; 32]);
        links(&mut app, &[(2, false, 200)]);
        links(&mut app, &[(2, false, 200)]);
        links(&mut app, &[]);
        assert_eq!(app.trouble(bob), None);
        links(&mut app, &[(2, false, 130)]);
        assert_eq!(
            app.trouble(bob),
            None,
            "back after leaving, they start clean"
        );
    }

    #[test]
    fn a_link_to_someone_who_left_is_dropped() {
        let mut app = crowd();
        links(&mut app, &[(2, false, 18), (9, true, 300)]);
        assert!(
            !app.link.per_peer.contains_key(&PeerId([9; 32])),
            "nobody may read a stranger's link"
        );
        assert_eq!(app.trouble(PeerId([9; 32])), None);
        assert_eq!(app.worst_trouble(), None);
    }

    #[test]
    fn a_healthy_room_has_no_trouble() {
        let mut app = crowd();
        links(&mut app, &[(2, false, 18), (3, false, 40)]);
        assert_eq!(app.worst_trouble(), None);
    }

    #[test]
    fn someone_leaving_takes_their_link_with_them_at_once() {
        let mut app = crowd();
        links(&mut app, &[(2, true, 300), (3, false, 20)]);
        app.apply(Event::Roster(vec![
            peer(1, Some(ChannelId(0))),
            peer(3, Some(ChannelId(0))),
        ]));
        assert!(
            !app.link.per_peer.contains_key(&PeerId([2; 32])),
            "not on the next reading, now"
        );
        assert_eq!(app.link.relayed, 0, "the summary forgets them too");
        assert_eq!(app.link.direct, 1);
        assert_eq!(app.link.worst_rtt, Some(Duration::from_millis(20)));
    }

    #[test]
    fn someone_switching_channel_drops_out_of_the_call_at_once() {
        let mut app = crowd();
        links(&mut app, &[(2, true, 300), (3, false, 20)]);
        app.apply(Event::Roster(vec![
            peer(1, Some(ChannelId(0))),
            peer(2, Some(ChannelId(1))),
            peer(3, Some(ChannelId(0))),
        ]));
        assert_eq!(app.trouble(PeerId([2; 32])), None);
        assert_eq!(app.link.relayed, 0);
    }

    #[test]
    fn leaving_the_call_empties_the_link() {
        let mut app = crowd();
        links(&mut app, &[(2, false, 20), (3, false, 30)]);
        app.apply(Event::Roster(vec![
            peer(1, None),
            peer(2, Some(ChannelId(0))),
            peer(3, Some(ChannelId(0))),
        ]));
        assert!(app.link.per_peer.is_empty());
        assert_eq!(
            (app.link.direct, app.link.relayed, app.link.worst_rtt),
            (0, 0, None)
        );
    }

    #[test]
    fn the_summary_is_counted_from_the_people_in_the_call() {
        let mut app = crowd();
        // The mesh still holds a relayed connection to someone who has gone.
        let mut status = LinkStatus {
            direct: 1,
            relayed: 1,
            worst_rtt: Some(Duration::from_millis(300)),
            ..Default::default()
        };
        status.per_peer.insert(
            PeerId([2; 32]),
            PeerLink {
                relayed: false,
                rtt: Duration::from_millis(18),
            },
        );
        status.per_peer.insert(
            PeerId([9; 32]),
            PeerLink {
                relayed: true,
                rtt: Duration::from_millis(300),
            },
        );
        app.take_link(status);
        assert_eq!((app.link.direct, app.link.relayed), (1, 0));
        assert_eq!(app.link.worst_rtt, Some(Duration::from_millis(18)));
    }
}
