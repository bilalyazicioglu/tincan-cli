//! The terminal interface.

#[cfg(test)]
mod interaction_tests;
pub mod mention;
pub mod state;
pub mod theme;
mod view;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use anyhow::Result;
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use tokio::sync::{mpsc, watch};

use crate::audio::MicTest;
use crate::audio::blip::Blip;
use crate::audio::device::{AudioDevices, AudioHealth, Recovered, Side};
use crate::config::Config;
use crate::net::voice::VoiceMesh;
use crate::net::{Command, Event, Session};
use crate::proto::{ChannelId, PeerId};
use state::{App, GATE_STEP, PEER_VOLUME_STEP, SettingsSection, VOLUME_STEP, ViewMode};
use theme::Theme;

/// Where the interface holds on to the audio side. Never built if audio failed to
/// start.
pub struct VoiceControl {
    pub mesh: VoiceMesh,
    /// Who is currently speaking.
    pub speaking: watch::Receiver<HashSet<PeerId>>,
    /// Whether the microphone is open — the interface computes it, the engine reads it.
    pub mic_open: Arc<AtomicBool>,
    /// Whether we can hear the others.
    pub hearing: Arc<AtomicBool>,
    /// Live microphone volume level (0.0 to 1.0) for VU meter visualization.
    pub mic_level: watch::Receiver<f32>,
    /// How loud each of the others is, 0-4, for the meters in the roster.
    pub peer_levels: watch::Receiver<HashMap<PeerId, u8>>,
    /// How loud each of them is played back — the other direction: the interface
    /// writes this one and the engine reads it.
    pub peer_gains: watch::Sender<HashMap<PeerId, f32>>,
    /// What the microphone test is doing, as `MicTest::bits`.
    pub mic_test: Arc<AtomicU8>,
    /// The microphone's noise floor, as the capture loop reads it.
    pub gate: Arc<AtomicU32>,
    /// Whether the capture loop cleans the microphone up before anyone hears it.
    pub denoise: Arc<AtomicBool>,
    pub health: Arc<AudioHealth>,
    pub blip_tx: mpsc::Sender<Blip>,
    /// The audio hardware stays open for as long as this is kept alive.
    pub devices: AudioDevices,
}

impl VoiceControl {
    pub fn play(&self, blip: Blip) {
        let _ = self.blip_tx.try_send(blip);
    }

    pub fn switch_input(&self, wanted: Option<&str>) -> Result<String> {
        self.devices.switch_input(wanted)
    }

    pub fn switch_output(&self, wanted: Option<&str>) -> Result<String> {
        self.devices.switch_output(wanted)
    }

    pub fn set_mic_test(&self, test: MicTest) {
        self.mic_test.store(test.bits(), Ordering::Relaxed);
    }

    /// Moves the microphone's noise floor. `level` is a position on the same meter the
    /// settings screen draws, so what the user drags and what the detector compares
    /// against cannot drift apart.
    pub fn set_gate(&self, level: f32) {
        self.gate
            .store(crate::audio::rms_for(level).to_bits(), Ordering::Relaxed);
    }

    /// Switches noise suppression on or off. It takes effect on the next frame:
    /// the capture loop reads this rather than holding a copy, so nothing has to
    /// be torn down and the microphone does not glitch.
    pub fn set_denoise(&self, on: bool) {
        self.denoise.store(on, Ordering::Relaxed);
    }

    /// Hands the engine the volume you have set for each person.
    pub fn set_peer_gains(&self, gains: &HashMap<PeerId, f32>) {
        let _ = self.peer_gains.send(gains.clone());
    }

    pub fn active_input(&self) -> Option<String> {
        self.devices.active_input()
    }

    pub fn active_output(&self) -> Option<String> {
        self.devices.active_output()
    }

    /// Remembered devices that were not plugged in when we started.
    pub fn missing(&self) -> Vec<String> {
        self.devices.missing()
    }

    /// Reopens any stream the driver took away.
    pub fn recover(&self) -> Vec<Recovered> {
        self.devices.recover()
    }
}

/// Backspace, as the click synthesiser knows it.
const BACKSPACE: char = '\u{8}';

/// How often the interface redraws itself while something on screen is moving.
/// Roughly 14 frames a second: enough for a pulse to read as travel, cheap enough to
/// leave a laptop alone.
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(70);

/// How long leaving waits for the room to finish closing (see the end of `run`).
const QUIT_GRACE: std::time::Duration = std::time::Duration::from_secs(4);

/// Inactivity time before marking a user away from keyboard automatically.
const AFK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// How often mouse movement is reported at most. A terminal sends an event for every
/// cell crossed and each one would redraw the screen; against a five-minute timer,
/// once a second says the same thing.
const MOTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Decides what the interface says about your own microphone and ears.
///
/// The keys only send a command — the state that matters comes back from the
/// coordinator — so the sound follows what actually happened rather than what was
/// asked for. The first roster is a sync rather than a change, and makes no sound.
#[derive(Default)]
struct SelfChime {
    known: Option<(bool, bool)>,
}

impl SelfChime {
    fn on_roster(&mut self, muted: bool, deafened: bool) -> Option<Blip> {
        let (was_muted, was_deafened) = self.known.replace((muted, deafened))?;

        // Shutting your ears closes the microphone with them. That is one action, so
        // it makes one sound; the mute that came along is not news.
        if deafened != was_deafened {
            return Some(if deafened {
                Blip::EarsOff
            } else {
                Blip::EarsOn
            });
        }
        if muted != was_muted {
            return Some(if muted { Blip::MicOff } else { Blip::MicOn });
        }
        None
    }
}

/// Decides when the welcome chime should sound.
#[derive(Default)]
struct JoinChime {
    known: HashSet<PeerId>,
    seeded: bool,
}

impl JoinChime {
    fn on_roster(&mut self, app: &App, prev_voice: Option<ChannelId>) -> bool {
        let newcomer = app
            .peers
            .iter()
            .any(|p| p.id != app.me && !self.known.contains(&p.id));
        self.known = app.peers.iter().map(|p| p.id).collect();

        let announce = newcomer && self.seeded;
        self.seeded = true;

        let joined_channel = app.voice.is_some() && app.voice != prev_voice;
        announce || joined_channel
    }
}

/// Wires the session to the screen and runs until the user quits.
pub async fn run(mut session: Session, voice: Option<VoiceControl>, ptt_mode: bool) -> Result<()> {
    let theme = Theme::from_env();
    let config = Config::load();
    let mut app = App::new(session.me, session.invite_code.clone());
    app.hosting = session.hosting;
    app.passphrase = session.passphrase.clone();
    app.history_limit = config.history_limit();
    app.voice_available = voice.is_some();
    app.ptt_mode = ptt_mode && app.voice_available;
    app.motion = theme.motion;
    app.typing_clicks = config.typing_clicks;
    app.denoise = config.denoise;
    app.typing_volume = config.typing_loudness();
    if let Some(voice) = voice.as_ref() {
        // The rail names the microphone and speaker in use from the first frame, so
        // it has to ask the engine what it actually opened rather than wait for the
        // user to visit the settings screen.
        app.active_input_name = voice.active_input();
        app.active_output_name = voice.active_output();
        app.follow_input = voice.devices.follows_input();
        app.follow_output = voice.devices.follows_output();
        app.input_gate = config.gate_for(app.active_input_name.as_deref());
        voice.set_gate(app.input_gate);
        // The engine starts with suppression on. Someone who turned it off last
        // time has to have that honoured before the first frame, not on their
        // next visit to the settings screen.
        voice.set_denoise(app.denoise);
    }
    let _ = crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    let _mouse_guard = MouseCaptureGuard;
    // Set before ratatui's own hook, which restores the terminal and then calls this
    // one: a panic's message has to reach the screen, not the log.
    let panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crate::stderr::restore();
        panic_hook(info);
    }));
    let diverted = crate::stderr::divert();
    let mut terminal = ratatui::init();
    let (clicks_tx, clicks_rx) = watch::channel(view::ClickMap::default());
    let mut events = spawn_event_reader(clicks_rx);
    let mut chime = JoinChime::default();
    let mut own_state = SelfChime::default();
    let mut quality_tick = tokio::time::interval(std::time::Duration::from_secs(1));

    let mut startup_notes: Vec<String> = voice.as_ref().map(|v| v.missing()).unwrap_or_default();
    // A device that stays gone would otherwise say so once a second, forever.
    let mut audio_notices = AudioNotices::default();

    let mut speaking_rx = voice.as_ref().map(|v| v.speaking.clone());
    let mut mic_level_rx = voice.as_ref().map(|v| v.mic_level.clone());
    let mut peer_levels_rx = voice.as_ref().map(|v| v.peer_levels.clone());

    let mut quitting = false;
    let result = async {
        loop {
            let mut clicks = view::ClickMap::default();
            terminal.draw(|frame| {
                view::draw(frame, &app, &theme);
                clicks = view::click_map(frame.area(), &app, &theme);
            })?;
            clicks_tx.send_if_modified(|previous| {
                if *previous == clicks { false } else { *previous = clicks.clone(); true }
            });

            tokio::select! {
                event = session.events.recv() => match event {
                    Some(event) => {
                        let membership_changed =
                            matches!(event, Event::Roster(_) | Event::Welcome { .. });
                        // Our own message comes back from the coordinator like anyone
                        // else's; it already made its sound when it was sent.
                        let someone_wrote =
                            matches!(&event, Event::Chat(line) if line.from != app.me);
                        let called = matches!(&event, Event::Chat(line) if app.mentions_me(line));
                        let prev_voice = app.voice;
                        app.apply(event);
                        if someone_wrote && let Some(v) = voice.as_ref() {
                            v.play(if called { Blip::Mention } else { Blip::Message });
                        }
                        if membership_changed {
                            sync_voice(&app, voice.as_ref()).await;
                            if let Some(v) = voice.as_ref() {
                                if chime.on_roster(&app, prev_voice) {
                                    v.play(Blip::Chime);
                                }
                                if let Some(blip) = own_state.on_roster(app.muted, app.deafened) {
                                    v.play(blip);
                                }
                            }
                        }
                    }
                    None => break,
                },

                // The speaking indicator comes from the audio engine.
                changed = next_speakers(speaking_rx.as_mut()) => {
                    app.speaking = changed;
                    if app.speaking.contains(&app.me) {
                        app.touch_activity();
                        if app.afk {
                            app.afk = false;
                            if let Some(me) = app.peers.iter_mut().find(|p| p.id == app.me) {
                                me.afk = false;
                            }
                            let _ = session.commands.send(Command::SetAfk(false)).await;
                        }
                    }
                }

                // Live microphone level: our own meter and the settings screen.
                level = next_mic_level(mic_level_rx.as_mut()) => {
                    app.mic_level = level;
                    app.observe_level(level);
                    settle_calibration(&mut app, voice.as_ref());
                    if app.watch_for_feedback(level)
                        && let Some(v) = voice.as_ref()
                    {
                        v.set_mic_test(app.mic_test);
                    }
                }

                // How loud everyone else is, for the meters in the roster.
                levels = next_peer_levels(peer_levels_rx.as_mut()) => {
                    app.peer_levels = levels;
                }

                _ = quality_tick.tick() => {
                    if !app.afk && app.last_activity.elapsed() >= AFK_TIMEOUT {
                        app.afk = true;
                        app.afk_from_idle = true;
                        if let Some(me) = app.peers.iter_mut().find(|p| p.id == app.me) {
                            me.afk = true;
                        }
                        let _ = session.commands.send(Command::SetAfk(true)).await;
                    }
                    if let Some(voice) = voice.as_ref() {
                        app.take_link(voice.mesh.link_status().await);
                        app.note_dropouts(voice.health.underruns());

                        // The first tick is the earliest point the roster has landed,
                        // and `Welcome` replaces the transcript wholesale — a notice
                        // pushed before it would be thrown away.
                        for note in startup_notes.drain(..) {
                            app.notice(note);
                        }
                        for news in voice.recover() {
                            let (config, changed) = apply_audio_change(&mut app, Config::load(), &news);
                            if changed {
                                let _ = config.save();
                            }
                            if news.side == Side::Microphone {
                                voice.set_gate(app.input_gate);
                            }
                            if let Some(note) = audio_notices.on_change(&news) {
                                app.notice(note);
                            }
                        }
                    }
                    if cfg!(target_os = "macos") && app.view_mode == ViewMode::Settings {
                        app.poll_devices();
                    }
                }

                // The only self-driven redraw: while the string is carrying a pulse
                // or a mode change is settling. With nothing moving the interface
                // sleeps until the network, the audio or a key wakes it.
                _ = tokio::time::sleep(FRAME_INTERVAL), if app.needs_animation() => {
                    settle_calibration(&mut app, voice.as_ref());
                    if app.advance_mic_test()
                        && let Some(v) = voice.as_ref()
                    {
                        v.set_mic_test(app.mic_test);
                    }
                }

                event = events.recv() => match event {
                    Some(UiEvent::Click { column, row, drawn }) => {
                        let Ok(size) = crossterm::terminal::size() else { continue; };
                        if let Some(action) = click_action(&app, column, row, &drawn, size, &theme) {
                            if dispatch_click(&mut app, action, &session.commands, voice.as_ref()).await? {
                                quitting = true;
                                break;
                            }
                            apply_local_audio_state(&app, voice.as_ref());
                            if app.afk {
                                app.afk = false;
                                if let Some(me) = app.peers.iter_mut().find(|p| p.id == app.me) {
                                    me.afk = false;
                                }
                                let _ = session.commands.send(Command::SetAfk(false)).await;
                            }
                            app.touch_activity();
                        }
                    }
                    Some(UiEvent::Motion) => note_motion(&mut app, &session.commands).await,
                    Some(UiEvent::Resize) => {}, // Redraw before reading further input.
                    Some(UiEvent::Key(key)) => {
                        let was_afk = app.afk;
                        if handle_key(&mut app, key, &session.commands, voice.as_ref()).await? {
                            quitting = true;
                            break;
                        }
                        apply_local_audio_state(&app, voice.as_ref());
                        if was_afk && app.afk {
                            app.afk = false;
                            if let Some(me) = app.peers.iter_mut().find(|p| p.id == app.me) {
                                me.afk = false;
                            }
                            let _ = session.commands.send(Command::SetAfk(false)).await;
                        }
                        app.touch_activity();
                    }
                    Some(UiEvent::ScrollUp) => {
                        app.touch_activity();
                        if app.afk {
                            app.afk = false;
                            if let Some(me) = app.peers.iter_mut().find(|p| p.id == app.me) {
                                me.afk = false;
                            }
                            let _ = session.commands.send(Command::SetAfk(false)).await;
                        }
                        if app.view_mode == ViewMode::Chat {
                            app.scroll_up(3);
                        } else if app.view_mode == ViewMode::Settings {
                            app.settings_navigate_item(false);
                        }
                    }
                    Some(UiEvent::ScrollDown) => {
                        app.touch_activity();
                        if app.afk {
                            app.afk = false;
                            if let Some(me) = app.peers.iter_mut().find(|p| p.id == app.me) {
                                me.afk = false;
                            }
                            let _ = session.commands.send(Command::SetAfk(false)).await;
                        }
                        if app.view_mode == ViewMode::Chat {
                            app.scroll_down(3);
                        } else if app.view_mode == ViewMode::Settings {
                            app.settings_navigate_item(true);
                        }
                    }
                    None => break,
                },
            }

            if let Some(reason) = app.ended.clone() {
                app.status = Some(reason);
                terminal.draw(|frame| view::draw(frame, &app, &theme))?;
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                break;
            }
        }
        anyhow::Ok(())
    }
    .await;

    // Ctrl+C leaves at once, but the room still has something to do on the way out: a
    // host takes its address record down, so nobody is sent to a room that is gone. It
    // says it is done with `Disconnected`, and the wait for that is bounded, so a stuck
    // network cannot hold the terminal.
    if quitting {
        let _ = tokio::time::timeout(QUIT_GRACE, async {
            while let Some(event) = session.events.recv().await {
                if matches!(event, Event::Disconnected(_)) {
                    break;
                }
            }
        })
        .await;
    }

    remember_settings(&app);
    drop(_mouse_guard);
    ratatui::restore();
    // Closing the streams is one more chance for ALSA to complain.
    drop(voice);
    drop(diverted);
    if let Some(reason) = app.ended {
        println!("{reason}");
    }
    result
}

/// Events delivered to the main interface loop.
enum UiEvent {
    /// The mouse moved. Where to does not matter, only that someone moved it.
    Motion,
    Key(KeyEvent),
    ScrollUp,
    ScrollDown,
    Click {
        column: u16,
        row: u16,
        drawn: view::ClickMap,
    },
    Resize,
}

fn click_action(
    app: &App,
    column: u16,
    row: u16,
    drawn: &view::ClickMap,
    size: (u16, u16),
    theme: &Theme,
) -> Option<view::ClickAction> {
    let current = view::click_map(ratatui::layout::Rect::new(0, 0, size.0, size.1), app, theme);
    if *drawn != current {
        return None;
    }
    drawn.action(column, row).cloned()
}

fn select_by_click(app: &mut App, action: view::ClickAction) -> bool {
    match action {
        view::ClickAction::Channel(channel) => app.view_channel(channel),
        view::ClickAction::Peer(peer) => app.select_person(peer),
        _ => return false,
    }
    true
}

async fn dispatch_click(
    app: &mut App,
    action: view::ClickAction,
    commands: &mpsc::Sender<Command>,
    voice: Option<&VoiceControl>,
) -> Result<bool> {
    match action {
        view::ClickAction::Key(key) => handle_key(app, key, commands, voice).await,
        view::ClickAction::Gate { cell, cells }
            if app.view_mode == ViewMode::Settings && cells > 0 =>
        {
            app.settings_section = SettingsSection::MicTest;
            app.settings_error = None;
            app.nudge_gate(cell as f32 / cells as f32 - app.input_gate);
            if let Some(v) = voice {
                v.set_gate(app.input_gate);
            }
            Ok(false)
        }
        view::ClickAction::Focus(_)
        | view::ClickAction::Device { .. }
        | view::ClickAction::Setting { .. } => {
            if let Some(key) = prepare_settings_click(app, &action) {
                handle_key(app, key, commands, voice).await
            } else {
                Ok(false)
            }
        }
        action => {
            // Like any other key, a click elsewhere takes a pending removal back.
            app.removing = None;
            select_by_click(app, action);
            Ok(false)
        }
    }
}

/// Resolve a displayed identity before focusing the section. A focus change can
/// resize compact lists, so the old screen coordinate is never interpreted again.
fn prepare_settings_click(app: &mut App, action: &view::ClickAction) -> Option<KeyEvent> {
    if app.view_mode != ViewMode::Settings {
        return None;
    }
    let (section, key) = match action {
        view::ClickAction::Focus(section) => (*section, None),
        view::ClickAction::Setting { section, key } => (*section, Some(*key)),
        view::ClickAction::Device { section, name } => {
            let (list, selected) = match section {
                SettingsSection::InputDevice => (&app.input_devices, &mut app.selected_input_idx),
                SettingsSection::OutputDevice => {
                    (&app.output_devices, &mut app.selected_output_idx)
                }
                _ => return None,
            };
            *selected = match name {
                None => 0,
                Some(name) => list.iter().position(|device| &device.name == name)? + 1,
            };
            (
                *section,
                Some(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            )
        }
        _ => return None,
    };
    app.settings_section = section;
    app.settings_error = None;
    key
}

#[cfg(test)]
fn handle_click(
    app: &mut App,
    column: u16,
    row: u16,
    drawn: &view::ClickMap,
    size: (u16, u16),
) -> bool {
    click_action(app, column, row, drawn, size, &Theme::austere())
        .is_some_and(|action| select_by_click(app, action))
}

fn mouse_event(mouse: MouseEvent, drawn: &view::ClickMap) -> Option<UiEvent> {
    match mouse.kind {
        MouseEventKind::ScrollUp => Some(UiEvent::ScrollUp),
        MouseEventKind::ScrollDown => Some(UiEvent::ScrollDown),
        MouseEventKind::Down(MouseButton::Left) if mouse.modifiers.is_empty() => {
            Some(UiEvent::Click {
                column: mouse.column,
                row: mouse.row,
                drawn: drawn.clone(),
            })
        }
        _ => None,
    }
}

/// Lets one movement through per `MOTION_INTERVAL` and drops the rest.
#[derive(Default)]
struct MotionThrottle {
    last: Option<std::time::Instant>,
}

impl MotionThrottle {
    fn admits(&mut self, kind: MouseEventKind, now: std::time::Instant) -> bool {
        if !matches!(kind, MouseEventKind::Moved | MouseEventKind::Drag(_)) {
            return false;
        }
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < MOTION_INTERVAL)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// Mouse movement shows someone is there, so it restarts the idle timer and undoes what
/// that timer did. It does not undo `/afk`: a mouse knocked on the way out is not a return.
async fn note_motion(app: &mut App, commands: &mpsc::Sender<Command>) {
    app.touch_activity();
    if app.afk && app.afk_from_idle {
        app.afk = false;
        let own_id = app.me;
        if let Some(me) = app.peers.iter_mut().find(|p| p.id == own_id) {
            me.afk = false;
        }
        let _ = commands.send(Command::SetAfk(false)).await;
    }
}

/// RAII guard ensuring terminal mouse capture is released when exiting or on panic.
struct MouseCaptureGuard;

impl Drop for MouseCaptureGuard {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    }
}

/// Reading keys and mouse wheel blocks, so it runs on its own thread and is piped into a channel.
fn spawn_event_reader(clicks: watch::Receiver<view::ClickMap>) -> mpsc::Receiver<UiEvent> {
    let (tx, rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        let mut motion = MotionThrottle::default();
        loop {
            match crossterm::event::read() {
                Ok(TermEvent::Key(key)) if key.kind == KeyEventKind::Press => {
                    if tx.blocking_send(UiEvent::Key(key)).is_err() {
                        return;
                    }
                }
                Ok(TermEvent::Mouse(mouse)) => {
                    if motion.admits(mouse.kind, std::time::Instant::now()) {
                        // Never worth waiting for: a full queue is activity enough.
                        let _ = tx.try_send(UiEvent::Motion);
                        continue;
                    }
                    let Some(ev) = mouse_event(mouse, &clicks.borrow()) else {
                        continue;
                    };
                    if tx.blocking_send(ev).is_err() {
                        return;
                    }
                }
                Ok(TermEvent::Resize(_, _)) => {
                    if tx.blocking_send(UiEvent::Resize).is_err() {
                        return;
                    }
                }
                Ok(_) => continue,
                Err(_) => return,
            }
        }
    });
    rx
}

/// Handles a key. Returns `true` if we should quit.
async fn handle_key(
    app: &mut App,
    key: KeyEvent,
    commands: &mpsc::Sender<Command>,
    voice: Option<&VoiceControl>,
) -> Result<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let removing = app.removing.take();

    // Global Quit
    if ctrl && key.code == KeyCode::Char('c') {
        let _ = commands.send(Command::Quit).await;
        return Ok(true);
    }
    // The invite is advertised in the footer in settings as well as in chat.
    if key.code == KeyCode::F(1) || (ctrl && key.code == KeyCode::Char('y')) {
        let copied = crate::clipboard::copy(&app.invite_to_copy());
        app.show_invite_code(copied);
        return Ok(false);
    }

    // Toggle Settings view (F6, Ctrl+O or Ctrl+,). Ctrl+, has no control code, so
    // Terminal.app cannot send it; Ctrl+O is the one a Mac can always reach.
    let toggle_settings_key = key.code == KeyCode::F(6)
        || (ctrl && matches!(key.code, KeyCode::Char('o') | KeyCode::Char(',')));
    if toggle_settings_key {
        if app.view_mode == ViewMode::Settings {
            remember_settings(app);
        }
        app.toggle_settings();
        if let Some(v) = voice {
            v.play(Blip::Chime);
            v.set_mic_test(app.mic_test);
        }
        return Ok(false);
    }

    // ── Settings Mode Keyboard Handling ─────────────────────────────────────
    if app.view_mode == ViewMode::Settings {
        match key.code {
            KeyCode::Esc => {
                remember_settings(app);
                app.toggle_settings();
                if let Some(v) = voice {
                    v.play(Blip::Chime);
                    v.set_mic_test(MicTest::Off);
                }
                return Ok(false);
            }
            // Left and right belong to whichever section is under the cursor: the
            // noise floor here, how loud the keyboard is there.
            KeyCode::Left | KeyCode::Char('h') => {
                nudge(app, voice, -1.0);
                return Ok(false);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                nudge(app, voice, 1.0);
                return Ok(false);
            }
            KeyCode::Char('a') | KeyCode::Char('A')
                if app.settings_section == SettingsSection::MicTest =>
            {
                app.start_calibration();
                return Ok(false);
            }
            KeyCode::Tab => {
                app.settings_next_section(true);
                return Ok(false);
            }
            KeyCode::BackTab => {
                app.settings_next_section(false);
                return Ok(false);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.settings_navigate_item(false);
                return Ok(false);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.settings_navigate_item(true);
                return Ok(false);
            }
            KeyCode::Char(' ') => {
                match app.settings_section {
                    SettingsSection::Typing => {
                        app.toggle_typing_clicks();
                        remember_settings(app);
                        // Hearing it is the only way to know what you just switched on.
                        if let (Some(v), Some(click)) = (voice, app.click_for('k')) {
                            v.play(click);
                        }
                    }
                    _ => {
                        app.toggle_recorded_test();
                        if let Some(v) = voice {
                            v.set_mic_test(app.mic_test);
                        }
                    }
                }
                return Ok(false);
            }
            // Live monitoring is behind its own key because it is only safe on
            // headphones: on a laptop it closes a loop between speaker and microphone.
            KeyCode::Char('m') | KeyCode::Char('M') => {
                app.toggle_monitor();
                if let Some(v) = voice {
                    v.set_mic_test(app.mic_test);
                }
                return Ok(false);
            }
            // Noise suppression belongs to the microphone as a whole rather than
            // to one focused row, so it takes a key of its own the way live
            // monitoring does, and works from anywhere on the screen.
            KeyCode::Char('n') | KeyCode::Char('N') => {
                app.toggle_denoise();
                if let Some(v) = voice {
                    v.set_denoise(app.denoise);
                }
                remember_settings(app);
                return Ok(false);
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                app.refresh_devices();
                return Ok(false);
            }
            KeyCode::Enter => {
                match app.settings_section {
                    SettingsSection::InputDevice | SettingsSection::OutputDevice => {
                        let side = if app.settings_section == SettingsSection::InputDevice {
                            Side::Microphone
                        } else {
                            Side::Speaker
                        };
                        let (index, selected) = match side {
                            Side::Microphone => {
                                (app.selected_input_idx, app.selected_input_device())
                            }
                            Side::Speaker => {
                                (app.selected_output_idx, app.selected_output_device())
                            }
                        };
                        let choice = selected.map(|dev| (dev.name.clone(), dev.is_supported));
                        if let Some((name, false)) = &choice {
                            app.settings_error = Some(format!(
                                "{name} is not reporting a format, so it cannot be opened"
                            ));
                        } else if (index == 0 || choice.is_some())
                            && let Some(v) = voice
                        {
                            let wanted = choice.as_ref().map(|(name, _)| name.as_str());
                            match choose_audio_device(app, side, wanted, Config::load(), |name| {
                                match side {
                                    Side::Microphone => v.switch_input(name),
                                    Side::Speaker => v.switch_output(name),
                                }
                            }) {
                                Ok(cfg) => {
                                    if side == Side::Microphone {
                                        v.set_gate(app.input_gate);
                                    }
                                    let _ = cfg.save();
                                }
                                Err(err) => {
                                    app.settings_error = Some(format!(
                                        "could not switch the {}: {err:#}",
                                        side.name()
                                    ));
                                }
                            }
                        } else if index == 0 || choice.is_some() {
                            app.settings_error=Some("audio is unavailable in this session; restart tincan after checking your audio devices".into());
                        }
                    }
                    SettingsSection::MicTest => {
                        app.toggle_recorded_test();
                        if let Some(v) = voice {
                            v.set_mic_test(app.mic_test);
                        }
                    }
                    SettingsSection::Typing => {
                        app.toggle_typing_clicks();
                        remember_settings(app);
                    }
                }
                return Ok(false);
            }
            _ => return Ok(false),
        }
    }

    // ── Chat Mode Keyboard Handling ─────────────────────────────────────────
    let toggle_voice = key.code == KeyCode::F(2) || (ctrl && key.code == KeyCode::Char('g'));
    let toggle_mute = key.code == KeyCode::F(3) || (ctrl && key.code == KeyCode::Char('t'));
    let push_to_talk = key.code == KeyCode::F(4) || (ctrl && key.code == KeyCode::Char('p'));
    let toggle_deafen = key.code == KeyCode::F(5) || (ctrl && key.code == KeyCode::Char('e'));

    if push_to_talk && app.ptt_mode {
        app.ptt_active = !app.ptt_active;
        return Ok(false);
    }
    if toggle_deafen {
        let deafened = !app.deafened;
        let _ = commands.send(Command::SetDeafened(deafened)).await;
        if deafened && !app.muted {
            let _ = commands.send(Command::SetMuted(true)).await;
        }
        return Ok(false);
    }

    if toggle_voice {
        let target = if app.voice == Some(app.viewing) {
            None
        } else {
            Some(app.viewing)
        };
        let _ = commands.send(Command::SwitchChannel(target)).await;
        return Ok(false);
    }
    if toggle_mute {
        let _ = commands.send(Command::SetMuted(!app.muted)).await;
        return Ok(false);
    }

    // Silencing one person. Not Ctrl+S, which is XOFF in most terminals and would
    // freeze the session rather than quieten anybody — the same trap that keeps mute
    // off Ctrl+M.
    if ctrl
        && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K'))
        && let Some(peer) = app.selected_peer
    {
        app.toggle_peer_silence();
        if let Some(v) = voice {
            v.set_peer_gains(&app.peer_gains);
            // Closing your ears on one person is the same act as closing them on
            // the room, so it borrows the same pair of notes. Every other state
            // this loud already has a sound; this one was the odd silence.
            v.play(match app.gain_of(peer) {
                0.0 => Blip::EarsOff,
                _ => Blip::EarsOn,
            });
        }
        return Ok(false);
    }

    // Removing one person, host only. It takes a second press: the key sits next to
    // others that are pressed without looking, and this one cannot be undone from here.
    if ctrl
        && matches!(key.code, KeyCode::Char('x') | KeyCode::Char('X'))
        && let Some(peer) = app.selected_peer
    {
        if !app.hosting {
            app.notice("only the host can remove someone".into());
        } else if removing == Some(peer) {
            let _ = commands.send(Command::Remove(peer)).await;
        } else {
            app.removing = Some(peer);
            app.scroll_to_bottom();
            let key = Theme::from_env().keys("ctrl+x");
            app.notice(format!(
                "remove {} from the room? {key} again to confirm, any other key to cancel",
                app.name_of(peer)
            ));
        }
        return Ok(false);
    }

    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Vim-style history navigation: Ctrl+K / Alt+K to scroll up, Ctrl+J / Alt+J to scroll down
    let is_vim_up = (alt || ctrl) && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K'));
    let is_vim_down = (alt || ctrl) && matches!(key.code, KeyCode::Char('j') | KeyCode::Char('J'));

    if is_vim_up {
        app.scroll_up(2);
        return Ok(false);
    }
    if is_vim_down {
        app.scroll_down(2);
        return Ok(false);
    }

    match key.code {
        KeyCode::PageUp => app.scroll_up(15),
        KeyCode::PageDown => app.scroll_down(15),
        KeyCode::Up if shift || alt || ctrl => app.scroll_up(2),
        KeyCode::Down if shift || alt || ctrl => app.scroll_down(2),
        KeyCode::End => app.scroll_to_bottom(),

        // While an `@` is being typed Tab walks the names it could be; otherwise it
        // moves between channels, as it always has.
        KeyCode::Tab => {
            if !app.cycle_suggestion(true) {
                app.view_next(true);
            }
        }
        KeyCode::BackTab => {
            if !app.cycle_suggestion(false) {
                app.view_next(false);
            }
        }

        // The roster cursor. Arrows are free here — letters go to the message being
        // typed, so this is the one kind of key that can steer the rail without
        // taking anything away from writing.
        KeyCode::Down => app.select_peer(true),
        KeyCode::Up => app.select_peer(false),
        KeyCode::Left | KeyCode::Right if app.selected_peer.is_some() => {
            let direction = if key.code == KeyCode::Right {
                1.0
            } else {
                -1.0
            };
            app.nudge_peer_volume(direction * PEER_VOLUME_STEP);
            if let Some(v) = voice {
                v.set_peer_gains(&app.peer_gains);
            }
        }
        KeyCode::Esc if app.dismiss_suggestions() => {}
        KeyCode::Esc => {
            if app.scroll_offset > 0 {
                app.scroll_to_bottom();
            } else {
                app.selected_peer = None;
            }
        }

        KeyCode::Enter if app.accept_suggestion() => {}
        KeyCode::Enter => {
            app.scroll_to_bottom();
            if let Some(text) = app.take_input() {
                let trimmed = text.trim();
                if trimmed == "/afk" {
                    let new_afk = !app.afk;
                    app.afk = new_afk;
                    app.afk_from_idle = false;
                    if let Some(me) = app.peers.iter_mut().find(|p| p.id == app.me) {
                        me.afk = new_afk;
                    }
                    let _ = commands.send(Command::SetAfk(new_afk)).await;
                    return Ok(false);
                }
                if trimmed == "/help" {
                    app.notice("commands: /afk (toggle away) · /clear (clear chat) · /help".into());
                    app.notice("shortcuts: F1/Ctrl+Y invite · F2/Ctrl+G talk · F3/Ctrl+T mute · F4/Ctrl+P push-to-talk · F5/Ctrl+E deafen · F6/Ctrl+O audio".into());
                    let remove = if app.hosting { " · Ctrl+X remove" } else { "" };
                    app.notice(format!(
                        "roster: ↑↓ select person · ←→ volume · Ctrl+K silence{remove}"
                    ));
                    return Ok(false);
                }
                if trimmed == "/clear" {
                    app.clear_channel_chat(app.viewing);
                    app.notice("chat cleared".into());
                    return Ok(false);
                }
                if let Some(first) = trimmed.split_whitespace().next()
                    && let Some(word) = first.strip_prefix('/')
                    && !word.is_empty()
                    && word.chars().all(char::is_alphabetic)
                {
                    app.notice(format!("no such command: {first}, try /help"));
                    return Ok(false);
                }
                let channel = app.viewing;
                let _ = commands.send(Command::Chat { channel, text }).await;
                // Locally, now, rather than waiting for the coordinator to echo it
                // back — and the echo is skipped, so a message makes one sound.
                if let Some(v) = voice {
                    v.play(Blip::Message);
                }
            }
        }

        KeyCode::Backspace => {
            app.edited();
            if app.input.pop().is_some()
                && let (Some(v), Some(click)) = (voice, app.click_for(BACKSPACE))
            {
                v.play(click);
            }
        }

        // Bash\readline-style, the separator whitespace stays
        KeyCode::Char('w') if ctrl => {
            app.edited();
            while app.input.ends_with(char::is_whitespace) {
                let _ = app.input.pop();
            }
            while app.input.ends_with(|c: char| !c.is_whitespace()) {
                let _ = app.input.pop();
            }
        }

        KeyCode::Char('u') if ctrl => {
            app.edited();
            app.input.clear();
        }

        KeyCode::Char(c) if !ctrl => {
            app.edited();
            app.input.push(c);
            if let (Some(v), Some(click)) = (voice, app.click_for(c)) {
                v.play(click);
            }
        }

        _ => {}
    }
    Ok(false)
}

/// Moves whichever dial the settings cursor is on.
fn nudge(app: &mut App, voice: Option<&VoiceControl>, direction: f32) {
    match app.settings_section {
        SettingsSection::MicTest => {
            app.nudge_gate(direction * GATE_STEP);
            if let Some(voice) = voice {
                voice.set_gate(app.input_gate);
            }
        }
        SettingsSection::Typing => {
            app.nudge_typing_volume(direction * VOLUME_STEP);
            // Play it at the new setting: a volume dial you cannot hear is a guess.
            if let (Some(voice), Some(click)) = (voice, app.click_for('k')) {
                voice.play(click);
            }
        }
        SettingsSection::InputDevice | SettingsSection::OutputDevice => {}
    }
}

/// Synchronizes actual devices and their gates without turning an automatic
/// change into a remembered device choice. Pending gate edits belong to the old
/// microphone; reopening that same microphone must keep its current gate.
fn apply_audio_change(app: &mut App, config: Config, news: &Recovered) -> (Config, bool) {
    let input_changed = news.side == Side::Microphone && app.active_input_name != news.device;
    let (config, changed) = if input_changed {
        remember_settings_into(app, config)
    } else {
        (config, false)
    };
    match news.side {
        Side::Microphone => {
            app.calibrating = None;
            if input_changed {
                app.input_gate = config.gate_for(news.device.as_deref());
            }
            app.active_input_name = news.device.clone();
        }
        Side::Speaker => app.active_output_name = news.device.clone(),
    }
    (config, changed)
}

/// Persists an explicit choice only after its stream has successfully opened.
/// Choosing the system default clears the remembered name for the next launch.
fn choose_audio_device(
    app: &mut App,
    side: Side,
    wanted: Option<&str>,
    config: Config,
    switch: impl FnOnce(Option<&str>) -> Result<String>,
) -> Result<Config> {
    let activated = switch(wanted)?;
    let config = remember_settings_into(app, config).0;
    let (mut config, _) = apply_audio_change(
        app,
        config,
        &Recovered {
            side,
            device: Some(activated.clone()),
        },
    );
    match side {
        Side::Microphone => {
            app.follow_input = wanted.is_none();
            config.input_device = wanted.map(|_| activated.clone());
        }
        Side::Speaker => {
            app.follow_output = wanted.is_none();
            config.output_device = wanted.map(|_| activated.clone());
        }
    }
    app.settings_error = None;
    config.typing_clicks = app.typing_clicks;
    config.denoise = app.denoise;
    config.typing_volume = Some(app.typing_volume);
    Ok(config)
}

/// Repeated failures are quiet independently for each side. Every successful
/// transition is news, including a device reached again after a manual choice.
#[derive(Default)]
struct AudioNotices {
    lost: HashSet<Side>,
}

impl AudioNotices {
    fn on_change(&mut self, news: &Recovered) -> Option<String> {
        if news.device.is_some() {
            self.lost.remove(&news.side);
            Some(describe(news))
        } else if self.lost.insert(news.side) {
            Some(describe(news))
        } else {
            None
        }
    }
}

/// What to tell the room about a stream that was taken away and put back.
fn describe(news: &Recovered) -> String {
    match &news.device {
        Some(device) => format!("the {} changed — now on {device}", news.side.name()),
        None => format!("the {} was lost and will not reopen", news.side.name()),
    }
}

/// Ends a room measurement once its time is up, and keeps what it decided.
fn settle_calibration(app: &mut App, voice: Option<&VoiceControl>) {
    if app.finish_calibration().is_some() {
        if let Some(voice) = voice {
            voice.set_gate(app.input_gate);
        }
        remember_settings(app);
    }
}

/// Applies settings-screen adjustments from the App state into a Config struct,
/// returning the updated config and whether any values were modified.
pub(crate) fn remember_settings_into(app: &App, mut config: Config) -> (Config, bool) {
    let mut changed = false;

    if let Some(device) = app.active_input_name.as_deref()
        && (config.gate_for(Some(device)) - app.input_gate).abs() >= f32::EPSILON
    {
        config.set_gate(device, app.input_gate);
        changed = true;
    }

    if config.denoise != app.denoise {
        config.denoise = app.denoise;
        changed = true;
    }
    if config.typing_clicks != app.typing_clicks {
        config.typing_clicks = app.typing_clicks;
        changed = true;
    }

    if (config.typing_loudness() - app.typing_volume).abs() >= f32::EPSILON {
        config.typing_volume = Some(app.typing_volume);
        changed = true;
    }

    (config, changed)
}

/// Writes the settings-screen dials to the config — the gate under the name of the
/// microphone it was set for, the keyboard globally.
///
/// Called when leaving the screen or exiting the app rather than on every keypress:
/// dragging a dial across its range is twenty-odd presses, and none of them is worth a file write.
pub(crate) fn remember_settings(app: &App) {
    let config = Config::load();
    let (config, changed) = remember_settings_into(app, config);
    if changed {
        let _ = config.save();
    }
}

/// When the roster changes, updates the voice mesh to the new membership and aligns
/// the mute state with what the coordinator reports.
async fn sync_voice(app: &App, voice: Option<&VoiceControl>) {
    let Some(voice) = voice else {
        return;
    };
    apply_local_audio_state(app, Some(voice));

    let members = match app.voice {
        Some(channel) => app.peers_in(channel).iter().map(|p| p.id).collect(),
        None => Vec::new(),
    };
    voice.mesh.set_membership(app.voice, members).await;
}

/// Passes the interface's microphone/headphone decision down to the audio engine.
fn apply_local_audio_state(app: &App, voice: Option<&VoiceControl>) {
    let Some(voice) = voice else {
        return;
    };
    voice.mic_open.store(app.mic_open(), Ordering::Relaxed);
    voice.hearing.store(!app.deafened, Ordering::Relaxed);
}

/// Waits for the next change in the speaker list.
async fn next_speakers(speaking: Option<&mut watch::Receiver<HashSet<PeerId>>>) -> HashSet<PeerId> {
    match speaking {
        Some(speaking) => {
            if speaking.changed().await.is_ok() {
                speaking.borrow_and_update().clone()
            } else {
                std::future::pending().await
            }
        }
        None => std::future::pending().await,
    }
}

/// Waits for the next change in anyone else's level.
async fn next_peer_levels(
    levels: Option<&mut watch::Receiver<HashMap<PeerId, u8>>>,
) -> HashMap<PeerId, u8> {
    match levels {
        Some(levels) => {
            if levels.changed().await.is_ok() {
                levels.borrow_and_update().clone()
            } else {
                std::future::pending().await
            }
        }
        None => std::future::pending().await,
    }
}

/// Waits for the next microphone volume level update.
async fn next_mic_level(mic_level: Option<&mut watch::Receiver<f32>>) -> f32 {
    match mic_level {
        Some(rx) => {
            if rx.changed().await.is_ok() {
                *rx.borrow_and_update()
            } else {
                std::future::pending().await
            }
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::PeerInfo;
    use std::time::Duration;

    fn speaker(seed: u8) -> HashSet<PeerId> {
        HashSet::from([PeerId([seed; 32])])
    }

    #[tokio::test]
    async fn wakes_up_when_someone_starts_speaking() {
        let (tx, mut rx) = watch::channel(HashSet::new());
        tx.send(speaker(1)).unwrap();

        let speakers = next_speakers(Some(&mut rx)).await;
        assert_eq!(speakers, speaker(1));
    }

    #[tokio::test]
    async fn does_not_spin_when_nothing_changes() {
        let (tx, mut rx) = watch::channel(HashSet::new());
        tx.send(speaker(1)).unwrap();
        next_speakers(Some(&mut rx)).await;

        let again = tokio::time::timeout(Duration::from_millis(150), next_speakers(Some(&mut rx)));
        assert!(
            again.await.is_err(),
            "must not return immediately with no change — that is a spin loop"
        );
    }

    #[tokio::test]
    async fn never_returns_when_voice_is_off() {
        let result = tokio::time::timeout(Duration::from_millis(100), next_speakers(None));
        assert!(result.await.is_err());
    }

    #[tokio::test]
    async fn peer_levels_reach_the_roster() {
        let (tx, mut rx) = watch::channel(HashMap::new());
        tx.send(HashMap::from([(PeerId([2; 32]), 3u8)])).unwrap();

        let levels = next_peer_levels(Some(&mut rx)).await;
        assert_eq!(levels.get(&PeerId([2; 32])), Some(&3));
    }

    #[tokio::test]
    async fn peer_levels_do_not_spin_when_nobody_moves() {
        let (tx, mut rx) = watch::channel(HashMap::new());
        tx.send(HashMap::from([(PeerId([2; 32]), 3u8)])).unwrap();
        next_peer_levels(Some(&mut rx)).await;

        let again =
            tokio::time::timeout(Duration::from_millis(150), next_peer_levels(Some(&mut rx)));
        assert!(
            again.await.is_err(),
            "an unchanged meter must not redraw the screen"
        );
    }

    #[tokio::test]
    async fn mic_level_updates_correctly() {
        let (tx, mut rx) = watch::channel(0.0f32);
        tx.send(0.75f32).unwrap();

        let level = next_mic_level(Some(&mut rx)).await;
        assert!((level - 0.75).abs() < f32::EPSILON);
    }

    #[test]
    fn device_choices_and_automatic_changes_preserve_settings_across_restarts() {
        use crate::audio::device::Wanted;
        let mut app = App::new(PeerId([1; 32]), "test".into());
        let mut cfg = Config::default();
        cfg.set_gate("Built-in", 0.21);
        cfg.set_gate("Headset", 0.47);
        cfg.output_device = Some("Studio speakers".into());
        app.follow_output = false;
        app.active_output_name = cfg.output_device.clone();
        app.typing_clicks = true;
        app.typing_volume = 0.6;
        app.denoise = false;

        cfg = choose_audio_device(&mut app, Side::Microphone, Some("Head"), cfg, |_| {
            Ok("Headset".into())
        })
        .unwrap();
        assert_eq!(cfg.input_device.as_deref(), Some("Headset"));
        assert!(!app.follow_input);
        assert_eq!(app.input_gate, 0.47);

        // Returning to default opens a concrete device, but persists no name.
        cfg = choose_audio_device(&mut app, Side::Microphone, None, cfg, |_| {
            Ok("Built-in".into())
        })
        .unwrap();
        assert!(app.follow_input);
        assert!(cfg.input_device.is_none());
        assert_eq!(app.active_input_name.as_deref(), Some("Built-in"));
        assert_eq!(app.input_gate, 0.21);
        app.start_calibration();
        apply_audio_change(
            &mut app,
            cfg.clone(),
            &Recovered {
                side: Side::Microphone,
                device: Some("Headset".into()),
            },
        );
        assert!(
            app.calibrating.is_none(),
            "measurements cannot span microphones"
        );
        assert_eq!(app.input_gate, 0.47);
        assert_eq!(app.active_input_name.as_deref(), Some("Headset"));
        assert!(app.follow_input, "automatic changes retain the user's mode");
        assert_eq!(app.active_output_name.as_deref(), Some("Studio speakers"));
        assert!(!app.follow_output);

        // A gate adjustment after the move belongs to the actual microphone,
        // while the next launch must still follow the system default.
        app.nudge_gate(0.05);
        let (saved, changed) = remember_settings_into(&app, cfg);
        assert!(changed);
        assert!((saved.gate_for(Some("Headset")) - 0.52).abs() < 0.00001);
        assert_eq!(saved.gate_for(Some("Built-in")), 0.21);
        let file = std::env::temp_dir().join(format!(
            "tincan-device-choice-{}.toml",
            rand::random::<u64>()
        ));
        saved.save_to(&file).unwrap();
        let loaded = Config::load_from(&file).unwrap();
        std::fs::remove_file(file).unwrap();
        assert_eq!(loaded, saved);
        assert_eq!(
            Wanted::pick(None, loaded.input_device.clone()),
            Wanted::Default
        );
        assert_eq!(
            Wanted::pick(None, loaded.output_device.clone()),
            Wanted::Remembered("Studio speakers".into())
        );
        assert!(loaded.typing_clicks);
        assert!(!loaded.denoise);
        assert_eq!(loaded.typing_loudness(), 0.6);
        assert_eq!(loaded.gate_for(Some("Built-in")), 0.21);

        // Clearing the output preference does not alter the microphone's gate.
        let loaded = choose_audio_device(&mut app, Side::Speaker, None, loaded, |_| {
            Ok("Built-in speakers".into())
        })
        .unwrap();
        assert!(app.follow_output);
        assert!(loaded.output_device.is_none());
        assert!(loaded.input_device.is_none());
        assert!((app.input_gate - 0.52).abs() < 0.00001);
    }

    #[test]
    fn gate_edits_survive_stream_recovery_and_are_saved_to_the_correct_microphone() {
        let mut app = App::new(PeerId([1; 32]), "test".into());
        app.active_input_name = Some("Built-in".into());
        app.input_gate = 0.38; // Edited in settings, not yet written to disk.
        let mut config = Config::default();
        config.set_gate("Built-in", 0.21);
        config.set_gate("Headset", 0.47);
        let (config, changed) = apply_audio_change(
            &mut app,
            config,
            &Recovered {
                side: Side::Microphone,
                device: Some("Built-in".into()),
            },
        );
        assert!(!changed);
        assert_eq!(
            app.input_gate, 0.38,
            "reopening the same microphone preserves live adjustments"
        );
        let (config, changed) = apply_audio_change(
            &mut app,
            config,
            &Recovered {
                side: Side::Microphone,
                device: Some("Headset".into()),
            },
        );
        assert!(changed);
        assert_eq!(config.gate_for(Some("Built-in")), 0.38);
        assert_eq!(config.gate_for(Some("Headset")), 0.47);
        assert_eq!(app.input_gate, 0.47);
        assert!(
            config.input_device.is_none(),
            "an automatic switch must not pin a device"
        );
        app.nudge_gate(0.05);
        let config = choose_audio_device(&mut app, Side::Speaker, None, config, |_| {
            Ok("Speakers".into())
        })
        .unwrap();
        assert!((config.gate_for(Some("Headset")) - 0.52).abs() < 0.00001);
        assert!((app.input_gate - 0.52).abs() < 0.00001);
    }

    #[test]
    fn failed_selection_preserves_preferences_calibration_and_working_device() {
        for side in [Side::Microphone, Side::Speaker] {
            for wanted in [None, Some("Headset")] {
                let mut app = App::new(PeerId([1; 32]), "test".into());
                app.active_input_name = Some("Studio mic".into());
                app.active_output_name = Some("Studio speakers".into());
                app.follow_input = false;
                app.follow_output = false;
                app.input_gate = 0.4;
                app.start_calibration();
                let cfg = Config {
                    input_device: app.active_input_name.clone(),
                    output_device: app.active_output_name.clone(),
                    ..Config::default()
                };
                assert!(
                    choose_audio_device(&mut app, side, wanted, cfg.clone(), |_| anyhow::bail!(
                        "could not open device"
                    ))
                    .is_err()
                );
                assert_eq!(app.active_input_name, cfg.input_device);
                assert_eq!(app.active_output_name, cfg.output_device);
                assert!(!app.follow_input && !app.follow_output);
                assert_eq!(app.input_gate, 0.4);
                assert!(app.calibrating.is_some());
            }
        }
    }

    #[test]
    fn lost_audio_and_recovery_update_the_ui_without_leaking_gate_settings() {
        let mut app = App::new(PeerId([1; 32]), "test".into());
        let mut cfg = Config::default();
        cfg.set_gate("Headset", 0.45);
        app.active_input_name = Some("Headset".into());
        app.input_gate = 0.45;
        app.start_calibration();
        apply_audio_change(
            &mut app,
            cfg.clone(),
            &Recovered {
                side: Side::Microphone,
                device: None,
            },
        );
        assert!(app.active_input_name.is_none());
        assert!(app.calibrating.is_none());
        let (saved, _) = remember_settings_into(&app, cfg.clone());
        assert_eq!(saved.input_gates, cfg.input_gates);
        apply_audio_change(
            &mut app,
            cfg.clone(),
            &Recovered {
                side: Side::Microphone,
                device: Some("Headset".into()),
            },
        );
        assert_eq!(app.active_input_name.as_deref(), Some("Headset"));
        assert_eq!(app.input_gate, 0.45);
        apply_audio_change(
            &mut app,
            cfg.clone(),
            &Recovered {
                side: Side::Microphone,
                device: Some("New mic".into()),
            },
        );
        assert_eq!(app.input_gate, crate::config::DEFAULT_GATE);
        let (saved, _) = remember_settings_into(&app, cfg.clone());
        assert_eq!(saved.input_gates, cfg.input_gates);
        assert!(saved.input_device.is_none());
    }

    #[test]
    fn audio_notices_report_real_transitions_without_repeating_outages() {
        let mut notices = AudioNotices::default();
        for side in [Side::Microphone, Side::Speaker] {
            assert!(
                notices
                    .on_change(&Recovered { side, device: None })
                    .is_some()
            );
        }
        for _ in 0..3 {
            for side in [Side::Microphone, Side::Speaker] {
                assert!(
                    notices
                        .on_change(&Recovered { side, device: None })
                        .is_none()
                );
            }
        }
        for side in [Side::Microphone, Side::Speaker] {
            let back = Recovered {
                side,
                device: Some("Headset".into()),
            };
            assert!(notices.on_change(&back).unwrap().contains("now on Headset"));
            // A later transition to the same device must still be visible.
            assert!(notices.on_change(&back).is_some());
            assert!(
                notices
                    .on_change(&Recovered { side, device: None })
                    .is_some()
            );
            assert!(
                notices
                    .on_change(&Recovered { side, device: None })
                    .is_none()
            );
        }
    }

    // ── Hardware that changed under us ──────────────────────────────────────

    #[test]
    fn a_reopened_stream_says_what_it_landed_on() {
        use crate::audio::device::Side;

        let back = describe(&Recovered {
            side: Side::Speaker,
            device: Some("MacBook Pro Speakers".into()),
        });
        assert!(back.contains("speaker"), "{back}");
        assert!(back.contains("MacBook Pro Speakers"), "{back}");

        let gone = describe(&Recovered {
            side: Side::Microphone,
            device: None,
        });
        assert!(gone.contains("microphone"), "{gone}");
        assert!(
            gone.contains("not reopen"),
            "silence about a dead microphone helps nobody: {gone}"
        );
    }

    // ── Your own microphone and ears ────────────────────────────────────────

    #[test]
    fn the_first_roster_is_a_sync_and_says_nothing() {
        let mut chime = SelfChime::default();
        assert_eq!(chime.on_roster(false, false), None);
        assert_eq!(
            chime.on_roster(true, false),
            Some(Blip::MicOff),
            "but the next change speaks"
        );
    }

    #[test]
    fn arriving_already_muted_is_not_an_event() {
        let mut chime = SelfChime::default();
        assert_eq!(chime.on_roster(true, true), None);
    }

    #[test]
    fn the_microphone_says_which_way_it_went() {
        let mut chime = SelfChime::default();
        chime.on_roster(false, false);

        assert_eq!(chime.on_roster(true, false), Some(Blip::MicOff));
        assert_eq!(chime.on_roster(false, false), Some(Blip::MicOn));
    }

    #[test]
    fn shutting_your_ears_makes_one_sound_not_two() {
        let mut chime = SelfChime::default();
        chime.on_roster(false, false);

        // F5 deafens and mutes in the same breath, and the roster reports both at
        // once.
        assert_eq!(
            chime.on_roster(true, true),
            Some(Blip::EarsOff),
            "one action, one sound"
        );
        assert_eq!(chime.on_roster(false, false), Some(Blip::EarsOn));
    }

    #[test]
    fn a_roster_that_changes_nothing_about_you_is_silent() {
        let mut chime = SelfChime::default();
        chime.on_roster(true, false);
        assert_eq!(
            chime.on_roster(true, false),
            None,
            "someone else moving is not your business"
        );
    }

    // ── The welcome chime ───────────────────────────────────────────────────

    fn peer(seed: u8, channel: Option<u8>) -> PeerInfo {
        PeerInfo {
            id: PeerId([seed; 32]),
            name: format!("peer{seed}"),
            channel: channel.map(ChannelId),
            muted: false,
            deafened: false,
            afk: false,
        }
    }

    fn room(peers: Vec<PeerInfo>) -> App {
        let mut app = App::new(PeerId([1; 32]), "code".into());
        app.voice = peers
            .iter()
            .find(|p| p.id == PeerId([1; 32]))
            .and_then(|p| p.channel);
        app.peers = peers;
        app
    }

    #[test]
    fn first_roster_is_silent() {
        let mut chime = JoinChime::default();
        let app = room(vec![peer(1, None), peer(2, None), peer(3, None)]);
        assert!(!chime.on_roster(&app, None));
    }

    #[test]
    fn every_newcomer_chimes_for_everyone_present() {
        let mut chime = JoinChime::default();
        let app = room(vec![peer(1, None)]);
        chime.on_roster(&app, None);

        let app = room(vec![peer(1, None), peer(2, None)]);
        assert!(
            chime.on_roster(&app, None),
            "second peer arriving must chime"
        );

        let app = room(vec![peer(1, None), peer(2, None), peer(3, None)]);
        assert!(
            chime.on_roster(&app, None),
            "third peer arriving must chime too"
        );
    }

    #[test]
    fn unchanged_membership_is_silent() {
        let mut chime = JoinChime::default();
        let app = room(vec![peer(1, None), peer(2, None)]);
        chime.on_roster(&app, None);

        let app = room(vec![peer(1, None), peer(2, Some(3))]);
        assert!(
            !chime.on_roster(&app, None),
            "a peer switching channel is not an arrival"
        );
    }

    #[test]
    fn departure_is_silent() {
        let mut chime = JoinChime::default();
        let app = room(vec![peer(1, None), peer(2, None), peer(3, None)]);
        chime.on_roster(&app, None);

        let app = room(vec![peer(1, None), peer(2, None)]);
        assert!(!chime.on_roster(&app, None));
    }

    #[test]
    fn rejoining_peer_chimes_again() {
        let mut chime = JoinChime::default();
        let app = room(vec![peer(1, None), peer(2, None)]);
        chime.on_roster(&app, None);
        let app = room(vec![peer(1, None)]);
        chime.on_roster(&app, None);

        let app = room(vec![peer(1, None), peer(2, None)]);
        assert!(chime.on_roster(&app, None));
    }

    #[test]
    fn own_channel_entry_chimes() {
        let mut chime = JoinChime::default();
        let app = room(vec![peer(1, None)]);
        chime.on_roster(&app, None);

        let app = room(vec![peer(1, Some(0))]);
        assert!(chime.on_roster(&app, None), "entering a channel must chime");
    }

    #[test]
    fn own_channel_exit_is_silent() {
        let mut chime = JoinChime::default();
        let app = room(vec![peer(1, Some(0))]);
        chime.on_roster(&app, None);

        let app = room(vec![peer(1, None)]);
        assert!(!chime.on_roster(&app, Some(ChannelId(0))));
    }

    // ── Scrolling and Vim-style navigation ───────────────────────────────────

    fn test_chat_app(lines_count: usize) -> App {
        use crate::proto::ChatLine;
        use crate::ui::state::Line;

        let mut app = App::new(PeerId([1; 32]), "code".into());
        app.channels = vec!["general".into()];
        app.viewing = ChannelId(0);
        for i in 0..lines_count {
            app.lines.push(Line::Chat(ChatLine {
                channel: ChannelId(0),
                from: PeerId([2; 32]),
                text: format!("message {i}"),
                at: 1000 + i as u64,
            }));
        }
        app
    }

    // On a Mac the F keys need fn held down, so each has a ctrl key doing the same.
    #[tokio::test]
    async fn ctrl_keys_do_what_their_f_keys_do() {
        for (f, letter) in [(4, 'p'), (5, 'e'), (6, 'o')] {
            let mut outcomes = Vec::new();
            for key in [
                KeyEvent::new(KeyCode::F(f), KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL),
            ] {
                let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
                let mut app = test_chat_app(0);
                app.ptt_mode = true;
                handle_key(&mut app, key, &cmd_tx, None).await.unwrap();
                outcomes.push((app.ptt_active, app.view_mode, cmd_rx.try_recv().ok()));
            }
            assert_ne!(
                outcomes[0],
                (false, ViewMode::Chat, None),
                "f{f} did nothing"
            );
            assert_eq!(outcomes[0], outcomes[1], "ctrl+{letter} must match f{f}");
        }
    }

    #[tokio::test]
    async fn ctrl_k_scrolls_up_when_no_peer_selected() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);

        let key = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
        handle_key(&mut app, key, &cmd_tx, None).await.unwrap();

        assert_eq!(app.scroll_offset, 2);
    }

    #[tokio::test]
    async fn ctrl_j_scrolls_down() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        app.scroll_offset = 5;

        let key = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        handle_key(&mut app, key, &cmd_tx, None).await.unwrap();

        assert_eq!(app.scroll_offset, 3);
    }

    #[tokio::test]
    async fn alt_j_and_alt_k_scroll() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);

        let key_k = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::ALT);
        handle_key(&mut app, key_k, &cmd_tx, None).await.unwrap();
        assert_eq!(app.scroll_offset, 2);

        let key_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT);
        handle_key(&mut app, key_j, &cmd_tx, None).await.unwrap();
        assert_eq!(app.scroll_offset, 0);
    }

    #[tokio::test]
    async fn ctrl_k_silences_peer_when_selected() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        let other = PeerId([2; 32]);
        app.peers = vec![peer(2, None)];
        app.select_peer(true);
        assert_eq!(app.selected_peer, Some(other));

        let key = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
        handle_key(&mut app, key, &cmd_tx, None).await.unwrap();

        // Must silence peer instead of scrolling
        assert_eq!(app.scroll_offset, 0);
        assert_eq!(app.gain_of(other), 0.0);
    }

    #[tokio::test]
    async fn ctrl_up_down_smooth_scroll() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);

        let key_up = KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL);
        handle_key(&mut app, key_up, &cmd_tx, None).await.unwrap();
        assert_eq!(app.scroll_offset, 2);

        let key_down = KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL);
        handle_key(&mut app, key_down, &cmd_tx, None).await.unwrap();
        assert_eq!(app.scroll_offset, 0);
    }

    #[tokio::test]
    async fn plain_j_and_k_type_characters() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);

        let key_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        handle_key(&mut app, key_j, &cmd_tx, None).await.unwrap();

        let key_k = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE);
        handle_key(&mut app, key_k, &cmd_tx, None).await.unwrap();

        assert_eq!(app.input, "jk");
        assert_eq!(app.scroll_offset, 0);
    }

    #[test]
    fn remember_settings_persists_typing_clicks_and_volume_without_voice() {
        let mut app = test_chat_app(20);
        app.active_input_name = None;
        app.typing_clicks = true;
        app.typing_volume = 0.75;

        let base_config = Config::default();
        let (updated, changed) = remember_settings_into(&app, base_config);

        assert!(changed);
        assert!(updated.typing_clicks);
        assert_eq!(updated.typing_volume, Some(0.75));
        assert_eq!(updated.typing_loudness(), 0.75);
    }

    #[test]
    fn remember_settings_persists_microphone_gate_when_device_is_active() {
        let mut app = test_chat_app(20);
        app.active_input_name = Some("Studio USB Mic".into());
        app.input_gate = 0.42;

        let base_config = Config::default();
        let (updated, changed) = remember_settings_into(&app, base_config);

        assert!(changed);
        assert_eq!(updated.gate_for(Some("Studio USB Mic")), 0.42);
    }

    #[test]
    fn remember_settings_detects_no_change_when_matching() {
        let mut app = test_chat_app(20);
        app.active_input_name = Some("Mic".into());
        app.input_gate = 0.23;
        app.typing_clicks = false;
        app.typing_volume = 0.4;

        let mut config = Config::default();
        config.set_gate("Mic", 0.23);
        config.typing_clicks = false;
        config.typing_volume = Some(0.4);

        let (_updated, changed) = remember_settings_into(&app, config);
        assert!(!changed);
    }

    #[test]
    fn remember_settings_persists_noise_suppression_being_turned_off() {
        let mut app = test_chat_app(20);
        app.active_input_name = None;
        app.denoise = false;

        let (updated, changed) = remember_settings_into(&app, Config::default());

        assert!(changed, "turning it off is a change worth writing down");
        assert!(!updated.denoise);
    }

    #[test]
    fn leaving_noise_suppression_on_writes_nothing() {
        let mut app = test_chat_app(20);
        app.active_input_name = None;

        let (_updated, changed) = remember_settings_into(&app, Config::default());

        assert!(
            !changed,
            "the default agrees with the state, so there is nothing to save"
        );
    }

    #[tokio::test]
    async fn n_toggles_noise_suppression_from_anywhere_in_settings() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        app.view_mode = ViewMode::Settings;
        // Deliberately not the microphone section: the key is screen-wide, the
        // way live monitoring and rescanning are.
        app.settings_section = SettingsSection::Typing;
        assert!(app.denoise, "it starts on");

        let n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE);
        handle_key(&mut app, n, &cmd_tx, None).await.unwrap();
        assert!(!app.denoise);

        handle_key(&mut app, n, &cmd_tx, None).await.unwrap();
        assert!(app.denoise, "and comes back");
    }

    #[tokio::test]
    async fn n_types_a_letter_in_the_chat_view() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);

        let n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE);
        handle_key(&mut app, n, &cmd_tx, None).await.unwrap();

        assert_eq!(
            app.input, "n",
            "the binding belongs to the settings screen only"
        );
        assert!(app.denoise);
    }

    #[tokio::test]
    async fn space_and_enter_toggle_typing_clicks_in_settings() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        app.view_mode = ViewMode::Settings;
        app.settings_section = SettingsSection::Typing;
        assert!(!app.typing_clicks);

        let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
        handle_key(&mut app, space, &cmd_tx, None).await.unwrap();
        assert!(app.typing_clicks);

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();
        assert!(!app.typing_clicks);
    }

    #[tokio::test]
    async fn afk_chat_command_toggles_afk_and_sends_command() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        app.input = "/afk".into();
        assert!(!app.afk);

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();
        assert!(app.afk);
        assert_eq!(cmd_rx.recv().await, Some(Command::SetAfk(true)));

        // Toggling /afk again sets afk back to false
        app.input = "/afk".into();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();
        assert!(!app.afk);
        assert_eq!(cmd_rx.recv().await, Some(Command::SetAfk(false)));
    }

    #[tokio::test]
    async fn moving_the_mouse_undoes_the_idle_timer_but_not_the_afk_command() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        let long_ago = std::time::Instant::now() - std::time::Duration::from_secs(2);

        app.last_activity = long_ago;
        note_motion(&mut app, &cmd_tx).await;
        assert!(app.last_activity > long_ago, "movement restarts the timer");
        assert!(cmd_rx.try_recv().is_err(), "and says nothing to the room");

        app.afk = true;
        app.afk_from_idle = true;
        note_motion(&mut app, &cmd_tx).await;
        assert!(!app.afk);
        assert_eq!(cmd_rx.try_recv(), Ok(Command::SetAfk(false)));

        // `afk_from_idle` is still set from before; typing /afk has to clear it.
        app.input = "/afk".into();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();
        assert_eq!(cmd_rx.try_recv(), Ok(Command::SetAfk(true)));
        note_motion(&mut app, &cmd_tx).await;
        assert!(app.afk, "asked for, so a nudged mouse does not end it");
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn mouse_movement_is_reported_at_most_once_an_interval() {
        let mut motion = MotionThrottle::default();
        let start = std::time::Instant::now();
        assert!(!motion.admits(MouseEventKind::ScrollUp, start));
        assert!(motion.admits(MouseEventKind::Moved, start));
        assert!(!motion.admits(MouseEventKind::Moved, start + MOTION_INTERVAL / 2));
        assert!(motion.admits(
            MouseEventKind::Drag(MouseButton::Left),
            start + MOTION_INTERVAL
        ));
    }

    #[tokio::test]
    async fn help_chat_command_posts_local_notices_without_sending() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        app.input = "/help".into();
        let prev_lines = app.lines.len();

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();

        assert_eq!(cmd_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert!(app.lines.len() >= prev_lines + 2);
    }

    #[tokio::test]
    async fn unknown_slash_command_posts_local_notice_without_sending() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        for (input, expected_cmd) in [("/hlep", "/hlep"), ("/aff", "/aff"), ("/kick bob", "/kick")]
        {
            app.input = input.into();
            handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();

            assert_eq!(cmd_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
            assert!(
                matches!(
                    app.lines.last(),
                    Some(crate::ui::state::Line::Notice { text, .. })
                        if text.contains(expected_cmd) && text.contains("/help")
                ),
                "expected local notice mentioning {expected_cmd} and /help for {input:?}, got {:?}",
                app.lines.last()
            );
        }
    }

    #[tokio::test]
    async fn slash_non_command_messages_still_send_to_room() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        for input in ["/usr/bin", "/etc/hosts check this", "/", "/123"] {
            app.input = input.into();
            handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();

            assert_eq!(
                cmd_rx.try_recv(),
                Ok(Command::Chat {
                    channel: app.viewing,
                    text: input.into(),
                }),
                "expected {input:?} to be sent as a normal chat message"
            );
        }
    }

    /// A room with someone in it to remove, and their name picked out of the roster.
    fn app_with_bob_selected(hosting: bool) -> App {
        let mut app = test_chat_app(0);
        app.hosting = hosting;
        let peers = [(1, "alice"), (2, "bob")]
            .map(|(id, name)| crate::proto::PeerInfo {
                id: PeerId([id; 32]),
                name: name.into(),
                channel: None,
                muted: false,
                deafened: false,
                afk: false,
            })
            .to_vec();
        app.apply(Event::Roster(peers));
        app.selected_peer = Some(PeerId([2; 32]));
        app
    }

    const CTRL_X: KeyEvent = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);

    #[tokio::test]
    async fn removing_someone_takes_a_second_press() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = app_with_bob_selected(true);

        handle_key(&mut app, CTRL_X, &cmd_tx, None).await.unwrap();
        assert!(cmd_rx.try_recv().is_err(), "the first press only asks");
        assert!(
            matches!(app.lines.last(), Some(crate::ui::state::Line::Notice { text, .. }) if text.contains("bob")),
            "and says who it is about"
        );

        handle_key(&mut app, CTRL_X, &cmd_tx, None).await.unwrap();
        assert_eq!(cmd_rx.try_recv(), Ok(Command::Remove(PeerId([2; 32]))));
    }

    #[tokio::test]
    async fn any_other_key_takes_a_removal_back() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = app_with_bob_selected(true);

        let letter = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        for key in [CTRL_X, letter, CTRL_X] {
            handle_key(&mut app, key, &cmd_tx, None).await.unwrap();
        }
        assert!(cmd_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn clicking_a_person_takes_a_removal_back() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = app_with_bob_selected(true);

        handle_key(&mut app, CTRL_X, &cmd_tx, None).await.unwrap();
        let bob = view::ClickAction::Peer(PeerId([2; 32]));
        dispatch_click(&mut app, bob, &cmd_tx, None).await.unwrap();
        handle_key(&mut app, CTRL_X, &cmd_tx, None).await.unwrap();
        assert!(cmd_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_guest_cannot_ask_for_a_removal() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = app_with_bob_selected(false);
        for _ in 0..2 {
            handle_key(&mut app, CTRL_X, &cmd_tx, None).await.unwrap();
        }
        assert!(cmd_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn clear_chat_command_clears_channel_messages() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let mut app = test_chat_app(20);
        assert!(!app.visible_lines().is_empty());

        app.input = "/clear".into();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key(&mut app, enter, &cmd_tx, None).await.unwrap();

        assert_eq!(cmd_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert_eq!(app.visible_lines().len(), 1);
    }
}
