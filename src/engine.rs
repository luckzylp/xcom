//! Time-based transmission, off the UI thread.
//!
//! # Why a thread
//!
//! Every timed send used to be driven from the UI pass: eframe calls
//! `App::logic` before each frame, and the multi-send loop, 定时发送, file
//! transfer and the protocol state machine lived there.  That only works while
//! frames arrive, and frames stop as soon as the compositor stops presenting —
//! on Wayland a minimized window gets no frame callbacks and Mesa blocks
//! `eglSwapBuffers` waiting for one, so the whole event loop froze.  eframe
//! cannot compensate: on Wayland winit reports neither visibility nor
//! minimization, so its "window is hidden, run logic only" path never triggers.
//!
//! The engine therefore owns its own clock and its own thread.  It keeps
//! sending whatever the window is doing; the UI is a view that renders what the
//! engine reports.
//!
//! # Shape
//!
//! [`SendEngine`] is the state machine: no threads, no clocks of its own, just
//! `tick(now)`.  That keeps it deterministic and testable without a serial port
//! or an egui context.  [`EngineHandle`] runs it on a thread and talks to the UI
//! with two channels: [`Command`] in, [`Event`] out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, after, select, unbounded};

use crate::i18n::tr;
use crate::protocol::{ProtocolConfig, ProtocolEngine, ProtocolEvent, TaskKind};

/// How often the protocol state machine is polled while a transfer runs.
const PROTOCOL_TICK: Duration = Duration::from_millis(5);
/// How often a visible protocol panel polls for unsolicited frames.
const PROTOCOL_IDLE_TICK: Duration = Duration::from_millis(50);
/// File transfer chunk cadence.
const FILE_TICK: Duration = Duration::from_millis(2);
/// Retry interval when the writer queue is full.
const BUSY_RETRY: Duration = Duration::from_millis(5);

/// One entry of the multi-send list, already turned into bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlannedEntry {
    /// 条目编号, i.e. the index in the settings list.
    pub index: usize,
    /// Whether the entry has anything to send (trimmed text is not empty).
    pub sendable: bool,
    /// The encoded payload, when it could be encoded.
    pub encoded: Option<Vec<u8>>,
    /// Why encoding failed, when it did.
    pub error: Option<String>,
    /// Delay applied after this entry, in milliseconds.
    pub delay_ms: u64,
    /// Whether it takes part in runs.
    pub enabled: bool,
}

/// A snapshot of the multi-send panel, as the engine sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiPlan {
    pub entries: Vec<PlannedEntry>,
    pub loop_count: Option<u32>,
}

impl MultiPlan {
    /// The delay to apply after `index`, read live so edits retime the run.
    fn delay_of(&self, index: usize) -> u64 {
        self.entries.get(index).map_or(0, |entry| entry.delay_ms)
    }

    /// The checked, sendable entries, in list order.
    fn checked(&self) -> Vec<usize> {
        self.entries
            .iter()
            .filter(|entry| entry.enabled && entry.sendable)
            .map(|entry| entry.index)
            .collect()
    }
}

/// 定时发送: the payload and the period it repeats at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedSend {
    pub period: Duration,
    pub bytes: Vec<u8>,
}

/// Everything the UI shares with the engine, refreshed when settings change.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inputs {
    pub multi: MultiPlan,
    pub timed: Option<TimedSend>,
    /// Whether the protocol panel is on screen (it delimits unsolicited frames).
    pub protocol_visible: bool,
}

/// Why a multi-send run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// A one-shot "send checked" finished its round.
    Completed,
    /// The configured loop count was reached.
    LimitReached,
    /// Every entry was unchecked while the run was under way.
    NoEntries,
    /// The port closed.
    LinkClosed,
    /// The user pressed stop.
    Stopped,
}

/// Why a file transmission stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEnd {
    /// The user pressed stop.
    Aborted,
    /// The port closed under it.
    LinkClosed,
}

/// What a refused write was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    Multi,
    Timed,
    Protocol,
}

/// Something the engine did, for the UI to render.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A multi-send entry went out; the UI echoes it into the log.
    MultiSent {
        index: usize,
        ordinal: usize,
        round_len: usize,
        bytes: Vec<u8>,
    },
    /// The entry could not be encoded and was skipped.
    MultiFailed { index: usize, error: String },
    /// The run is waiting out `index`'s delay.
    MultiWaiting { index: usize, started_at: Instant },
    /// A full pass finished.
    MultiCycle { cycles: u32 },
    /// The run ended.
    MultiFinished {
        cycles: u32,
        sent: usize,
        reason: Finish,
    },
    /// 定时发送 wrote its payload.
    TimedSent { bytes: Vec<u8> },
    /// File transfer progress.
    FileProgress { sent: usize, total: usize },
    /// File transfer completed.
    FileFinished { total: usize },
    /// File transfer stopped early.
    FileStopped { reason: FileEnd },
    /// The protocol transfer started or finished.
    ProtocolState {
        running: bool,
        task: Option<TaskKind>,
    },
    /// A protocol frame went out.
    ProtocolWrite {
        bytes: Vec<u8>,
        sequence: u8,
        attempt: u32,
    },
    /// Something the protocol state machine reported.
    Protocol(ProtocolEvent),
    /// A write was refused (queue full) or impossible (port closed).
    WriteRefused { what: WriteKind, error: String },
}

/// An instruction from the UI.
pub enum Command {
    /// Settings changed; the engine should use this snapshot from now on.
    Sync(Box<Inputs>),
    /// The serial writer, while a port is open.
    Writer(Option<Sender<Vec<u8>>>),
    /// Send the checked entries once, or loop.
    StartMulti { looping: bool, now: Instant },
    /// Abandon the running sequence.
    StopMulti,
    /// Stream a file in chunks.
    StartFile { data: Vec<u8>, chunk: usize },
    /// Stop streaming the file.
    AbortFile,
    /// Protocol settings changed.
    ProtocolConfig(ProtocolConfig),
    /// The port's baud rate changed.
    ProtocolBaud(u32),
    /// Start a protocol transfer.
    ProtocolStart {
        kind: TaskKind,
        data: Vec<u8>,
        now: Instant,
    },
    /// Stop the protocol transfer.
    ProtocolStop(String),
    /// Bytes arrived from the port, for the protocol state machine.
    ProtocolRx(Vec<u8>),
    /// Stop the thread.
    Shutdown,
}

/// A multi-send sequence in progress.
struct Run {
    /// Entries of the current round, by settings index.
    queue: Vec<usize>,
    position: usize,
    /// When the next entry may go out.
    next_at: Instant,
    /// The delay being waited out, if any.
    wait: Option<Wait>,
    looping: bool,
}

struct Wait {
    index: usize,
    started_at: Instant,
}

/// A chunked file transmission.
struct FileState {
    data: Vec<u8>,
    offset: usize,
    chunk: usize,
    last: Instant,
}

/// What a write attempt did.
enum WriteError {
    /// The writer queue is saturated; try again shortly.
    Refused(String),
    /// The port is gone.
    Closed(String),
}

/// What sending one multi-send entry did.
enum Outcome {
    Sent(Vec<u8>),
    /// Empty or unchecked: move on silently.
    Skipped,
    /// Encoding failed; reported, then move on.
    Failed(String),
    /// Writer queue full: hold the position and retry.
    Refused(String),
    /// Port gone: stop the run.
    Closed(String),
}

/// The timing state machine.  Tick it with a clock; it never reads one.
pub struct SendEngine {
    inputs: Inputs,
    /// Whether the port is open.  Set synchronously by the UI before the link
    /// is closed, so no write can slip into the queue of a dead writer.
    link_open: Arc<AtomicBool>,
    writer: Option<Sender<Vec<u8>>>,
    run: Option<Run>,
    cycles: u32,
    timed_due: Option<Instant>,
    timed_active: bool,
    file: Option<FileState>,
    protocol: ProtocolEngine,
    published: (bool, Option<TaskKind>),
    events: Vec<Event>,
    wake: Option<Instant>,
}

impl Default for SendEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SendEngine {
    pub fn new() -> Self {
        Self {
            inputs: Inputs::default(),
            link_open: Arc::new(AtomicBool::new(false)),
            writer: None,
            run: None,
            cycles: 0,
            timed_due: None,
            timed_active: false,
            file: None,
            protocol: ProtocolEngine::new(ProtocolConfig::default(), 115200),
            published: (false, None),
            events: Vec::new(),
            wake: None,
        }
    }

    /// Apply one instruction from the UI.
    pub fn handle(&mut self, command: Command) {
        match command {
            Command::Sync(inputs) => self.inputs = *inputs,
            Command::Writer(writer) => {
                self.writer = writer;
                if self.writer.is_none() {
                    // Nothing can go out any more: end the run states and say
                    // why, rather than letting them fail write by write.
                    if let Some(run) = self.run.take() {
                        self.events.push(Event::MultiFinished {
                            cycles: self.cycles,
                            sent: run.queue.len(),
                            reason: Finish::LinkClosed,
                        });
                    }
                    if self.file.take().is_some() {
                        self.events.push(Event::FileStopped {
                            reason: FileEnd::LinkClosed,
                        });
                    }
                    if self.protocol.is_running() {
                        self.protocol_stop(tr("串口已关闭"));
                    }
                    self.timed_due = None;
                    self.timed_active = false;
                }
            }
            Command::StartMulti { looping, now } => self.start_multi(looping, now),
            Command::StopMulti => {
                if let Some(run) = self.run.take() {
                    self.events.push(Event::MultiFinished {
                        cycles: self.cycles,
                        sent: run.queue.len(),
                        reason: Finish::Stopped,
                    });
                }
            }
            Command::StartFile { data, chunk } => {
                self.file = Some(FileState {
                    data,
                    offset: 0,
                    chunk: chunk.max(1),
                    last: Instant::now(),
                });
            }
            Command::AbortFile => {
                if self.file.take().is_some() {
                    self.events.push(Event::FileStopped {
                        reason: FileEnd::Aborted,
                    });
                }
            }
            Command::ProtocolConfig(config) => self.protocol.set_config(config),
            Command::ProtocolBaud(baud) => self.protocol.set_baud(baud),
            Command::ProtocolStart { kind, data, now } => {
                let protocol = &mut self.protocol;
                match kind {
                    TaskKind::Single => protocol.start_single(data, now),
                    TaskKind::Auto => protocol.start_auto(data, now),
                    TaskKind::File => protocol.start_file(data, now),
                }
            }
            Command::ProtocolStop(reason) => self.protocol_stop(&reason),
            Command::ProtocolRx(bytes) => {
                let now = Instant::now();
                if self.protocol.is_running() || self.inputs.protocol_visible {
                    self.protocol.on_bytes(&bytes, now);
                }
            }
            Command::Shutdown => {}
        }
        self.drain_protocol_events();
        self.publish_protocol();
    }

    /// Advance every timer.  Returns when the engine next needs a tick.
    pub fn tick(&mut self, now: Instant) -> Option<Instant> {
        self.wake = None;
        self.tick_timed(now);
        self.tick_multi(now);
        self.tick_file(now);
        self.tick_protocol(now);
        self.drain_protocol_events();
        self.publish_protocol();
        self.wake
    }

    /// Everything that happened since the last call.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// Whether a multi-send run is under way.
    #[cfg(test)]
    pub fn multi_running(&self) -> bool {
        self.run.is_some()
    }

    // -- timed send ---------------------------------------------------------

    fn tick_timed(&mut self, now: Instant) {
        let Some(timed) = self.inputs.timed.clone() else {
            self.timed_active = false;
            self.timed_due = None;
            return;
        };
        if !self.timed_active {
            // Enabling sends immediately, like the checkbox always did.
            self.timed_active = true;
            self.timed_due = Some(now);
        }
        let due = self.timed_due.unwrap_or(now);
        if now >= due {
            match self.write(timed.bytes.clone()) {
                Ok(()) => {
                    self.events.push(Event::TimedSent {
                        bytes: timed.bytes.clone(),
                    });
                    self.timed_due = Some(now + timed.period);
                }
                Err(WriteError::Refused(error)) => {
                    self.events.push(Event::WriteRefused {
                        what: WriteKind::Timed,
                        error,
                    });
                    self.timed_due = Some(now + BUSY_RETRY);
                }
                Err(WriteError::Closed(error)) => {
                    self.events.push(Event::WriteRefused {
                        what: WriteKind::Timed,
                        error,
                    });
                    self.timed_due = None;
                }
            }
        }
        self.at(self.timed_due);
    }

    // -- multi send ---------------------------------------------------------

    fn start_multi(&mut self, looping: bool, now: Instant) {
        let queue = self.inputs.multi.checked();
        if queue.is_empty() {
            self.events.push(Event::MultiFinished {
                cycles: 0,
                sent: 0,
                reason: Finish::NoEntries,
            });
            return;
        }
        self.cycles = 0;
        self.run = Some(Run {
            queue,
            position: 0,
            next_at: now,
            wait: None,
            looping,
        });
        self.wake = Some(now);
    }

    /// Advance the running sequence.  Sends at most one entry per call.
    fn tick_multi(&mut self, now: Instant) {
        let Some(run) = self.run.as_ref() else {
            return;
        };

        // The wait is derived from the entry's *current* delay on every pass,
        // never from a duration captured when it was scheduled: editing 延迟
        // while the run waits retimes the wait already in progress, and the
        // countdown bar reads the same value.
        let due = match run.wait.as_ref() {
            Some(wait) => {
                wait.started_at + Duration::from_millis(self.inputs.multi.delay_of(wait.index))
            }
            None => run.next_at,
        };
        if now < due {
            if let Some(run) = self.run.as_mut() {
                run.next_at = due;
            }
            self.at(Some(due));
            return;
        }

        let run = self.run.as_ref().expect("checked above");
        let index = run.queue[run.position];
        let position = run.position;
        let end_of_round = position + 1 == run.queue.len();
        let queue_len = run.queue.len();
        let looping = run.looping;

        // An entry unchecked while the run is under way is skipped from the
        // moment its turn comes; the next round also stops including it.
        let outcome = match self.inputs.multi.entries.get(index) {
            Some(entry) if entry.sendable && entry.enabled => {
                match (&entry.encoded, &entry.error) {
                    (Some(bytes), _) => match self.write(bytes.clone()) {
                        Ok(()) => Outcome::Sent(bytes.clone()),
                        Err(WriteError::Refused(error)) => Outcome::Refused(error),
                        Err(WriteError::Closed(error)) => Outcome::Closed(error),
                    },
                    (None, Some(error)) => Outcome::Failed(error.clone()),
                    (None, None) => Outcome::Skipped,
                }
            }
            _ => Outcome::Skipped,
        };
        let delay = Duration::from_millis(self.inputs.multi.delay_of(index));

        // `Refused` (the writer queue is saturated) holds the position so the
        // entry is retried once the writer drains, instead of being skipped.
        // `Sent` and `Skipped` both advance: a round is complete once we move
        // past its last entry, whether or not that entry went out.
        let advanced = !matches!(outcome, Outcome::Refused(_) | Outcome::Closed(_));

        if let Outcome::Failed(error) = &outcome {
            self.events.push(Event::MultiFailed {
                index,
                error: error.clone(),
            });
        }
        if let Outcome::Refused(error) = &outcome {
            self.events.push(Event::WriteRefused {
                what: WriteKind::Multi,
                error: error.clone(),
            });
        }
        if let Outcome::Closed(error) = &outcome {
            self.run = None;
            self.events.push(Event::MultiFinished {
                cycles: self.cycles,
                sent: queue_len,
                reason: Finish::LinkClosed,
            });
            self.events.push(Event::WriteRefused {
                what: WriteKind::Multi,
                error: error.clone(),
            });
            return;
        }

        let mut stop_looping = false;
        let mut no_entries_left = false;
        let mut next_round: Option<Vec<usize>> = None;
        if advanced && end_of_round && looping {
            self.cycles += 1;
            self.events.push(Event::MultiCycle {
                cycles: self.cycles,
            });
            if self
                .inputs
                .multi
                .loop_count
                .is_some_and(|limit| self.cycles >= limit)
            {
                stop_looping = true;
            } else {
                // A new round re-reads the checked set, so entries checked or
                // unchecked during the finished round take effect now.
                let queue = self.inputs.multi.checked();
                if queue.is_empty() {
                    no_entries_left = true;
                } else {
                    next_round = Some(queue);
                }
            }
        }

        if stop_looping {
            let completed = self.cycles;
            self.run = None;
            self.events.push(Event::MultiFinished {
                cycles: completed,
                sent: queue_len,
                reason: Finish::LimitReached,
            });
            return;
        }
        if no_entries_left {
            self.run = None;
            self.events.push(Event::MultiFinished {
                cycles: self.cycles,
                sent: queue_len,
                reason: Finish::NoEntries,
            });
            return;
        }

        if let Outcome::Sent(bytes) = outcome {
            self.events.push(Event::MultiSent {
                index,
                ordinal: position + 1,
                round_len: queue_len,
                bytes,
            });
        }

        let next_at = if let Some(run) = self.run.as_mut() {
            if advanced {
                match next_round {
                    Some(queue) => {
                        run.queue = queue;
                        run.position = 0;
                    }
                    // A round wraps after its last entry, but the last entry's
                    // own delay still applies — there is no separate round gap.
                    None => run.position = if end_of_round { 0 } else { position + 1 },
                }
                run.wait = Some(Wait {
                    index,
                    started_at: now,
                });
                self.events.push(Event::MultiWaiting {
                    index,
                    started_at: now,
                });
                run.next_at = now + delay;
            } else {
                // Queue saturated: nudge the next attempt just far enough
                // ahead that the run does not spin.
                run.wait = None;
                run.next_at = now + BUSY_RETRY;
            }
            run.next_at
        } else {
            now + BUSY_RETRY
        };
        self.wake_at(next_at);

        if advanced && end_of_round && !looping && self.run.is_some() {
            self.run = None;
            self.events.push(Event::MultiFinished {
                cycles: self.cycles,
                sent: queue_len,
                reason: Finish::Completed,
            });
        }
    }

    // -- file send ----------------------------------------------------------

    fn tick_file(&mut self, now: Instant) {
        let Some(send) = self.file.as_mut() else {
            return;
        };
        if send.offset >= send.data.len() {
            let total = send.data.len();
            self.file = None;
            self.events.push(Event::FileFinished { total });
            return;
        }
        // The first chunk is due immediately; the rest are paced.
        if send.offset > 0 && now.duration_since(send.last) < FILE_TICK {
            let next = send.last + FILE_TICK;
            self.wake_at(next);
            return;
        }
        let end = (send.offset + send.chunk).min(send.data.len());
        let chunk = send.data[send.offset..end].to_vec();
        send.last = now;
        send.offset = end;
        let sent = send.offset;
        let total = send.data.len();
        match self.writer.as_ref() {
            Some(writer) => match writer.try_send(chunk) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    self.wake_at(now + BUSY_RETRY);
                    return;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.file = None;
                    self.events.push(Event::FileStopped {
                        reason: FileEnd::LinkClosed,
                    });
                    return;
                }
            },
            None => {
                self.file = None;
                self.events.push(Event::FileStopped {
                    reason: FileEnd::LinkClosed,
                });
                return;
            }
        }
        self.events.push(Event::FileProgress { sent, total });
        self.wake_at(now + FILE_TICK);
    }

    // -- protocol -----------------------------------------------------------

    fn tick_protocol(&mut self, now: Instant) {
        if !self.protocol.is_running() {
            // Still let the engine delimit and report unsolicited frames.
            if self.inputs.protocol_visible {
                let _ = self.protocol.tick(now);
                self.wake_at(now + PROTOCOL_IDLE_TICK);
            }
            return;
        }
        let protocol = &mut self.protocol;
        if let Some(bytes) = protocol.tick(now) {
            let sequence = protocol.outstanding_sequence().unwrap_or(0);
            let attempt = protocol.outstanding_attempt().unwrap_or(1);
            match self.write(bytes.clone()) {
                Ok(()) => {}
                Err(WriteError::Refused(error)) | Err(WriteError::Closed(error)) => {
                    self.events.push(Event::WriteRefused {
                        what: WriteKind::Protocol,
                        error,
                    });
                }
            }
            self.events.push(Event::ProtocolWrite {
                bytes,
                sequence,
                attempt,
            });
        }
        self.wake_at(now + PROTOCOL_TICK);
    }

    fn drain_protocol_events(&mut self) {
        let events = self.protocol.drain_events();
        if !events.is_empty() {
            self.events.extend(events.into_iter().map(Event::Protocol));
        }
    }

    /// Tell the UI when the transfer starts or ends.
    fn publish_protocol(&mut self) {
        let state = (self.protocol.is_running(), self.protocol.task_kind());
        if state != self.published {
            self.published = state;
            self.events.push(Event::ProtocolState {
                running: state.0,
                task: state.1,
            });
        }
    }

    fn protocol_stop(&mut self, reason: &str) {
        if self.protocol.is_running() {
            self.protocol.stop(reason);
        }
    }

    // -- helpers ------------------------------------------------------------

    /// Queue bytes for the writer.
    fn write(&self, bytes: Vec<u8>) -> Result<(), WriteError> {
        if !self.link_open.load(Ordering::Relaxed) {
            return Err(WriteError::Closed(tr("串口未打开").to_owned()));
        }
        let Some(writer) = self.writer.as_ref() else {
            return Err(WriteError::Closed(tr("串口未打开").to_owned()));
        };
        if bytes.is_empty() {
            return Ok(());
        }
        match writer.try_send(bytes) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(WriteError::Refused(
                tr("发送队列已满，请降低发送速率").to_owned(),
            )),
            Err(TrySendError::Disconnected(_)) => {
                Err(WriteError::Closed(tr("串口已关闭").to_owned()))
            }
        }
    }

    /// Record a wake-up time, keeping the earliest.
    fn at(&mut self, when: Option<Instant>) {
        if let Some(when) = when {
            self.wake_at(when);
        }
    }

    fn wake_at(&mut self, when: Instant) {
        self.wake = Some(self.wake.map_or(when, |current| current.min(when)));
    }
}

/// Runs a [`SendEngine`] on its own thread.
pub struct EngineHandle {
    commands: Sender<Command>,
    events: Receiver<Event>,
    link_open: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EngineHandle {
    /// Start the engine thread.
    pub fn spawn() -> Self {
        let (commands, command_rx) = unbounded();
        let (event_tx, events) = unbounded();
        let link_open = Arc::new(AtomicBool::new(false));
        let engine_link = Arc::clone(&link_open);
        let thread = std::thread::Builder::new()
            .name("xcom-engine".to_owned())
            .spawn(move || {
                let mut engine = SendEngine::new();
                engine.link_open = engine_link;
                let mut wake = Instant::now();
                loop {
                    let timeout = wake.saturating_duration_since(Instant::now());
                    let stop = select! {
                        recv(command_rx) -> message => match message {
                            Ok(Command::Shutdown) | Err(_) => true,
                            Ok(command) => {
                                engine.handle(command);
                                false
                            }
                        },
                        recv(after(timeout)) -> _ => false,
                    };
                    if stop {
                        return;
                    }
                    wake = engine.tick(Instant::now()).unwrap_or_else(|| {
                        // Nothing scheduled: sleep until a command arrives.
                        Instant::now() + Duration::from_secs(3600)
                    });
                    for event in engine.take_events() {
                        if event_tx.send(event).is_err() {
                            return;
                        }
                    }
                }
            })
            .expect("spawn the send engine");
        Self {
            commands,
            events,
            link_open,
            thread: Some(thread),
        }
    }

    /// Tell the engine whether the port is open.
    ///
    /// Synchronous on purpose: it must take effect before the link's writer
    /// goes away, or a run could enqueue bytes nobody will ever write.
    pub fn set_link_open(&self, open: bool) {
        self.link_open.store(open, Ordering::Relaxed);
    }

    /// Send one instruction.
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// Everything the engine reported since the last call.
    pub fn poll(&self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            out.push(event);
        }
        out
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;

    fn plan(entries: &[(&str, u64, bool)]) -> MultiPlan {
        MultiPlan {
            entries: Vec::new(),
            loop_count: None,
        }
        .with(entries)
    }

    impl MultiPlan {
        fn with(mut self, entries: &[(&str, u64, bool)]) -> Self {
            self.entries = entries
                .iter()
                .enumerate()
                .map(|(index, (text, delay, enabled))| PlannedEntry {
                    index,
                    sendable: !text.is_empty(),
                    encoded: Some(text.as_bytes().to_vec()),
                    error: None,
                    delay_ms: *delay,
                    enabled: *enabled,
                })
                .collect();
            self
        }
    }

    struct Harness {
        engine: SendEngine,
        writes: Receiver<Vec<u8>>,
    }

    impl Harness {
        fn new(multi: MultiPlan) -> Self {
            let mut engine = SendEngine::new();
            engine.link_open.store(true, Ordering::Relaxed);
            let (tx, writes) = unbounded();
            engine.writer = Some(tx);
            engine.handle(Command::Sync(Box::new(Inputs {
                multi,
                timed: None,
                protocol_visible: false,
            })));
            Self { engine, writes }
        }

        fn start(&mut self, looping: bool, now: Instant) {
            self.engine.handle(Command::StartMulti { looping, now });
        }

        /// Push a changed list, keeping the loop limit as the UI would.
        fn update(&mut self, entries: &[(&str, u64, bool)]) {
            let mut multi = plan(entries);
            multi.loop_count = self.engine.inputs.multi.loop_count;
            let mut inputs = self.engine.inputs.clone();
            inputs.multi = multi;
            self.engine.handle(Command::Sync(Box::new(inputs)));
        }

        fn tick(&mut self, now: Instant) -> Vec<Event> {
            self.engine.tick(now);
            self.engine.take_events()
        }

        /// Everything written to the port since the last call.
        fn written(&mut self) -> String {
            let mut out = Vec::new();
            while let Ok(bytes) = self.writes.try_recv() {
                out.extend_from_slice(&bytes);
            }
            String::from_utf8_lossy(&out).into_owned()
        }
    }

    #[test]
    fn a_sequence_waits_each_entry_delay_before_the_next() {
        let start = Instant::now();
        let mut h = Harness::new(plan(&[("A", 60, true), ("B", 0, true)]));
        h.start(false, start);

        h.tick(start);
        assert_eq!(h.written(), "A");
        // Well inside A's delay, so B must not have gone out yet.
        h.tick(start + Duration::from_millis(30));
        assert_eq!(h.written(), "");
        h.tick(start + Duration::from_millis(70));
        assert_eq!(h.written(), "B");
        assert!(!h.engine.multi_running(), "the sequence finished");
    }

    #[test]
    fn looping_waits_the_last_entry_delay_and_stops_at_the_configured_count() {
        let start = Instant::now();
        let mut multi = plan(&[("A", 50, true)]);
        multi.loop_count = Some(2);
        let mut h = Harness::new(multi);
        h.start(true, start);

        h.tick(start);
        h.tick(start + Duration::from_millis(20));
        assert_eq!(h.written(), "A", "the delay was not respected");
        assert!(h.engine.multi_running(), "still looping");

        let events = h.tick(start + Duration::from_millis(60));
        assert_eq!(h.written(), "A");
        assert!(!h.engine.multi_running(), "stopped after two rounds");
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::MultiFinished {
                    reason: Finish::LimitReached,
                    ..
                }
            )),
            "the limit must be reported"
        );
    }

    #[test]
    fn editing_the_delay_retimes_a_wait_already_running() {
        let start = Instant::now();
        let mut h = Harness::new(plan(&[("A", 500, true), ("B", 0, true)]));
        h.start(false, start);
        h.tick(start);
        assert_eq!(h.written(), "A");

        // The UI pushes the new plan; the wait in progress must follow it.
        h.update(&[("A", 30, true), ("B", 0, true)]);
        h.tick(start + Duration::from_millis(40));
        assert_eq!(h.written(), "B");
        assert!(!h.engine.multi_running());
    }

    #[test]
    fn unchecking_an_entry_stops_it_in_the_round_already_running() {
        let start = Instant::now();
        let mut multi = plan(&[("A", 0, true), ("B", 0, true)]);
        multi.loop_count = Some(1);
        let mut h = Harness::new(multi);
        h.start(true, start);
        h.tick(start);

        h.update(&[("A", 0, true), ("B", 0, false)]);
        h.tick(start);
        assert_eq!(h.written(), "A", "B was unchecked before its turn");
        assert!(!h.engine.multi_running());
    }

    #[test]
    fn checking_an_entry_mid_round_adds_it_to_the_next_round() {
        let start = Instant::now();
        let mut multi = plan(&[("A", 0, true), ("B", 0, false), ("C", 0, true)]);
        multi.loop_count = Some(2);
        let mut h = Harness::new(multi);
        h.start(true, start);

        h.tick(start); // A, queue is [0, 2]
        h.update(&[("A", 0, true), ("B", 0, true), ("C", 0, true)]);
        h.tick(start); // C ends round 1; queue becomes [0, 1, 2]
        h.tick(start); // A
        h.tick(start); // B
        h.tick(start); // C ends round 2, the limit stops it

        assert_eq!(h.written(), "ACABC");
        assert!(!h.engine.multi_running());
    }

    #[test]
    fn a_full_writer_holds_the_entry_and_retries_it() {
        let start = Instant::now();
        let mut h = Harness::new(plan(&[("A", 0, true)]));
        // A zero-capacity queue refuses everything until someone drains it.
        let (full_tx, full_rx) = bounded(0);
        h.engine.writer = Some(full_tx);
        h.start(false, start);

        let events = h.tick(start);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, Event::MultiSent { .. })),
            "a refused write must not be reported as sent"
        );

        // Once the writer drains, the same entry goes out.
        let (tx, writes) = unbounded();
        h.engine.writer = Some(tx);
        h.writes = writes;
        h.tick(start + Duration::from_millis(10));
        assert_eq!(h.written(), "A");
        drop(full_rx);
    }

    #[test]
    fn a_closed_link_stops_the_run_and_says_why() {
        let start = Instant::now();
        let mut multi = plan(&[("A", 0, true), ("B", 0, true)]);
        multi.loop_count = Some(1);
        let mut h = Harness::new(multi);
        h.start(true, start);
        h.tick(start);
        assert_eq!(h.written(), "A");

        h.engine.handle(Command::Writer(None));
        let events = h.engine.take_events();
        assert!(!h.engine.multi_running());
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::MultiFinished {
                    reason: Finish::LinkClosed,
                    ..
                }
            )),
            "the stop must be reported: {events:?}"
        );
    }

    #[test]
    fn nothing_checked_finishes_without_sending() {
        let start = Instant::now();
        let mut h = Harness::new(plan(&[("A", 0, false)]));
        h.start(false, start);
        let events = h.engine.take_events();
        assert_eq!(h.written(), "");
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::MultiFinished {
                    reason: Finish::NoEntries,
                    ..
                }
            )),
            "{events:?}"
        );
    }

    #[test]
    fn an_entry_that_cannot_be_encoded_is_reported_and_skipped() {
        let start = Instant::now();
        let mut multi = plan(&[("A", 0, true)]);
        multi.entries.push(PlannedEntry {
            index: 1,
            sendable: true,
            encoded: None,
            error: Some("bad hex".to_owned()),
            delay_ms: 0,
            enabled: true,
        });
        let mut h = Harness::new(multi);
        h.start(false, start);
        h.tick(start);
        let events = h.tick(start);
        assert_eq!(h.written(), "A");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::MultiFailed { index: 1, .. })),
            "{events:?}"
        );
    }

    #[test]
    fn timed_send_repeats_on_its_period() {
        let start = Instant::now();
        let mut h = Harness::new(plan(&[]));
        let mut inputs = h.engine.inputs.clone();
        inputs.timed = Some(TimedSend {
            period: Duration::from_millis(100),
            bytes: b"T".to_vec(),
        });
        h.engine.handle(Command::Sync(Box::new(inputs)));

        h.tick(start);
        assert_eq!(h.written(), "T", "enabling sends immediately");
        h.tick(start + Duration::from_millis(50));
        assert_eq!(h.written(), "");
        h.tick(start + Duration::from_millis(100));
        assert_eq!(h.written(), "T");
    }

    #[test]
    fn a_file_goes_out_in_chunks() {
        let start = Instant::now();
        let mut h = Harness::new(plan(&[]));
        h.engine.handle(Command::StartFile {
            data: b"0123456789".to_vec(),
            chunk: 4,
        });

        h.tick(start);
        assert_eq!(h.written(), "0123");
        h.tick(start + Duration::from_millis(2));
        assert_eq!(h.written(), "4567");
        h.tick(start + Duration::from_millis(4));
        assert_eq!(h.written(), "89");
        let events = h.tick(start + Duration::from_millis(6));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::FileFinished { total: 10 })),
            "{events:?}"
        );
    }

    #[test]
    fn a_protocol_transfer_publishes_its_state() {
        let start = Instant::now();
        let mut h = Harness::new(plan(&[]));
        h.engine
            .handle(Command::ProtocolConfig(ProtocolConfig::default()));
        h.engine.handle(Command::ProtocolStart {
            kind: TaskKind::Single,
            data: vec![0, 0, 0, 0x0A],
            now: start,
        });
        let events = h.tick(start);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ProtocolState { running: true, .. })),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ProtocolWrite { .. })),
            "the frame must be written"
        );
        assert!(!h.written().is_empty());

        h.engine.handle(Command::ProtocolStop("done".to_owned()));
        let events = h.tick(start);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ProtocolState { running: false, .. })),
            "{events:?}"
        );
    }
}
