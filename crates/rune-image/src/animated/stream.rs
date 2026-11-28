//! Streamed animations: frames 1.. of an animation too large to keep, decoded on demand by one
//! shared `rune-anim` thread that owns every decoder (`image::Frames` isn't `Send`), started on
//! the first request and gone after [`WORKER_IDLE_TIMEOUT`] without one.
//!
//! The UI side ([`StreamSlot::frame_for`], [`StreamSlot::trim_idle`]) and the worker meet in each
//! slot's [`SlotState`], whose transitions are explicit:
//!
//! - `request`: the UI wants a frame (the latest wish wins) and queues the slot once;
//! - `begin`: the worker takes the wish for one turn;
//! - `finish`: the turn ends with the frame, with progress toward it, or with a failure;
//! - `trim`: the animation left the screen, so what was asked or decoded before is obsolete.
//!
//! Each trim starts a new *generation*. A turn remembers the generation it began in: its frame
//! is kept only while the current generation still wants it, and a trim's release closes the
//! decoder only if no turn of a newer generation has used it since. A turn decodes at most
//! [`MAX_SKIPS_PER_TURN`] frames on the way to its target before going to the back of the queue,
//! so one animation rewinding never holds up the others.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use rune_core::live::Source;
use rune_core::time::Instant;

use super::{FrameMips, Kind, Mip, icc, mips_bytes, open_frames, process_frame};

/// Frames a turn may decode and discard on the way to its target before it yields the worker.
const MAX_SKIPS_PER_TURN: usize = 4;

/// How long a decoder stays open untouched, and how long the worker waits for work before it
/// closes its last decoder and exits.
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(3);

/// One streamed animation, shared by its [`super::Motion`] and the worker's queue.
pub(crate) struct StreamSlot {
    id: u64,
    bytes: Arc<[u8]>,
    kind: Kind,
    max_px: Option<u32>,
    icc_profile: Option<Vec<u8>>,
    /// One RGBA canvas at the animation's full size: what an open decoder is estimated to hold.
    canvas_bytes: usize,
    total_frames: usize,
    state: Mutex<SlotState>,
}

/// What the UI side and the worker know about one slot. The fields change only through the
/// transitions below.
#[derive(Default)]
struct SlotState {
    /// Bumped by `trim`; a turn of an older generation is obsolete.
    generation: u64,
    /// The frame shown last and the one decoded ahead of it.
    current: Option<(usize, Arc<Vec<Mip>>)>,
    next: Option<(usize, Arc<Vec<Mip>>)>,
    /// The frame the UI wants decoded, always of the current generation.
    pending: Option<usize>,
    /// Whether a `Decode` for this slot waits in the worker's queue.
    queued: bool,
    /// The turn the worker is running.
    in_flight: Option<Turn>,
    /// Whether the worker holds an open decoder for this slot (set by the worker alone).
    decoder_open: bool,
    /// The first frame that failed to decode: it and every later frame don't play.
    failed_from: Option<usize>,
    /// Woken when a frame the UI waits for lands; of the current generation.
    wake: Option<Weak<Source>>,
}

/// One unit of the worker's work on a slot: toward `frame`, asked in `generation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Turn {
    frame: usize,
    generation: u64,
}

/// How a turn ended.
enum Outcome {
    /// The frame decoded.
    Frame(Arc<Vec<Mip>>),
    /// The turn used its skips before reaching the frame; the decoder kept its place.
    Behind,
    /// Frame `at` failed to decode (or the stream ended before it).
    Failed { at: usize },
}

/// What the worker does after a turn.
#[derive(Default)]
struct Finished {
    /// Put the slot back at the end of the queue.
    requeue: bool,
    /// Wake whoever waits for the frame that landed.
    wake: Option<Weak<Source>>,
    /// The frame was kept for this generation, so the decoder now serves it.
    kept_for: Option<u64>,
}

impl SlotState {
    /// Frames that play: all `total`, or those before the first that failed.
    fn playable(&self, total: usize) -> usize {
        self.failed_from.map_or(total, |failed| failed.min(total))
    }

    fn holds(&self, frame: usize) -> bool {
        let is = |kept: &Option<(usize, Arc<Vec<Mip>>)>| kept.as_ref().is_some_and(|(f, _)| *f == frame);
        is(&self.current) || is(&self.next)
    }

    /// The UI wants `frame` decoded, `wake` waiting for it when given. Returns whether the slot
    /// must be queued (it wasn't yet).
    fn request(&mut self, frame: usize, playable: usize, wake: Option<Weak<Source>>) -> bool {
        if frame == 0 || frame >= playable || self.holds(frame) {
            return false;
        }
        if let Some(wake) = wake {
            self.wake = Some(wake);
        }
        if self.in_flight == Some(Turn { frame, generation: self.generation }) {
            // The running turn is for this very frame and this generation: wait for it.
            self.pending = None;
            return false;
        }
        self.pending = Some(frame);
        !std::mem::replace(&mut self.queued, true)
    }

    /// Queueing the slot failed (no worker could start): nothing is asked.
    fn request_dropped(&mut self) {
        self.queued = false;
        self.pending = None;
    }

    /// The worker takes the slot off the queue; `None` when nothing is wanted any more.
    fn begin(&mut self) -> Option<Turn> {
        self.queued = false;
        let frame = self.pending.take()?;
        if self.holds(frame) {
            return None;
        }
        let turn = Turn { frame, generation: self.generation };
        self.in_flight = Some(turn);
        Some(turn)
    }

    /// `turn` ended with `outcome`.
    fn finish(&mut self, turn: Turn, outcome: Outcome) -> Finished {
        self.in_flight = None;
        let current = turn.generation == self.generation;
        let mut wake = None;
        let mut kept_for = None;
        match outcome {
            Outcome::Frame(mips) => {
                // A trim made the turn obsolete, unless the frame was asked for again since.
                let asked_again = self.pending == Some(turn.frame);
                if current || asked_again {
                    if asked_again {
                        self.pending = None;
                    }
                    self.next = Some((turn.frame, mips));
                    wake = self.wake.take();
                    kept_for = Some(self.generation);
                }
            }
            Outcome::Behind => {
                if current && self.pending.is_none() {
                    self.pending = Some(turn.frame);
                }
            }
            Outcome::Failed { at } => {
                self.failed_from = Some(self.failed_from.map_or(at, |failed| failed.min(at)));
                if self.pending.is_some_and(|frame| frame >= at) {
                    self.pending = None;
                }
                // Nothing lands for a waiter now; the next paint clamps to what plays, so no
                // wake (a wake per failure could otherwise redraw in a loop).
                if self.pending.is_none() {
                    self.wake = None;
                }
            }
        }
        let requeue = self.pending.is_some() && !self.queued;
        if requeue {
            self.queued = true;
        }
        Finished { requeue, wake, kept_for }
    }

    /// The animation is no longer drawn: its frames and wishes go. Returns the generation a
    /// release must be older than to close the decoder, when one may be open or opening.
    fn trim(&mut self) -> Option<u64> {
        self.generation += 1;
        self.current = None;
        self.next = None;
        self.pending = None;
        self.wake = None;
        (self.decoder_open || self.in_flight.is_some()).then_some(self.generation)
    }
}

impl StreamSlot {
    pub(super) fn new(
        bytes: Arc<[u8]>,
        kind: Kind,
        max_px: Option<u32>,
        icc_profile: Option<Vec<u8>>,
        (w, h): (u32, u32),
        total_frames: usize,
    ) -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            bytes,
            kind,
            max_px,
            icc_profile,
            canvas_bytes: (w as usize).saturating_mul(h as usize).saturating_mul(4),
            total_frames,
            state: Mutex::new(SlotState::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Frames that play: all, or those before the first that failed to decode.
    pub(super) fn playable_frames(&self) -> usize {
        self.lock().playable(self.total_frames)
    }

    /// Bytes kept for this animation: the encoded file, its ICC profile and the decoded frames
    /// it holds (exact), plus one canvas of the animation's full size while the worker has its
    /// decoder open (an estimate: decoder internals and a frame's transient buffers aren't
    /// counted).
    pub(super) fn retained_bytes(&self) -> usize {
        let state = self.lock();
        let kept = |kept: &Option<(usize, Arc<Vec<Mip>>)>| kept.as_ref().map_or(0, |(_, mips)| mips_bytes(mips));
        let canvas = if state.decoder_open { self.canvas_bytes } else { 0 };
        self.bytes
            .len()
            .saturating_add(self.icc_profile.as_ref().map_or(0, Vec::len))
            .saturating_add(kept(&state.current))
            .saturating_add(kept(&state.next))
            .saturating_add(canvas)
    }

    /// No longer drawn: frames and wishes go, and the worker closes the decoder unless the
    /// animation is asked for again first.
    pub(super) fn trim_idle(&self) {
        let mut state = self.lock();
        // Queued while the state is held (state, then queue: the one lock order), so a request
        // after this trim is queued behind the release.
        if let Some(generation) = state.trim() {
            push_if_running(AnimCmd::Release { id: self.id, generation });
        }
    }

    /// Frame `i` (or the last that plays), given frame 0's mips, and the frame they are. A frame
    /// not decoded yet is asked for, `source` woken when it lands, and the frame held meanwhile
    /// is shown; the one after a shown frame is asked for ahead.
    pub(super) fn frame_for<'a>(self: &Arc<Self>, first: &'a [Mip], i: usize, source: &Arc<Source>) -> (usize, FrameMips<'a>) {
        let mut state = self.lock();
        let playable = state.playable(self.total_frames);
        if playable <= 1 {
            return (0, FrameMips::Borrowed(first));
        }
        let target = i.min(playable - 1);
        let after = if target + 1 < playable { target + 1 } else { 0 };
        let shown = if target == 0 {
            Some((0, FrameMips::Borrowed(first)))
        } else if let Some((_, mips)) = state.current.as_ref().filter(|(frame, _)| *frame == target) {
            Some((target, FrameMips::Owned(Arc::clone(mips))))
        } else if let Some((frame, mips)) = state.next.take_if(|(frame, _)| *frame == target) {
            state.current = Some((frame, Arc::clone(&mips)));
            Some((target, FrameMips::Owned(mips)))
        } else {
            None
        };
        if let Some(shown) = shown {
            self.ask(&mut state, after, playable, None);
            return shown;
        }
        self.ask(&mut state, target, playable, Some(Arc::downgrade(source)));
        match &state.current {
            Some((frame, mips)) => (*frame, FrameMips::Owned(Arc::clone(mips))),
            None => (0, FrameMips::Borrowed(first)),
        }
    }

    fn ask(self: &Arc<Self>, state: &mut SlotState, frame: usize, playable: usize, wake: Option<Weak<Source>>) {
        if state.request(frame, playable, wake) && !push(AnimCmd::Decode(Arc::downgrade(self))) {
            state.request_dropped();
        }
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        push_if_running(AnimCmd::Close(self.id));
    }
}

/// The worker's commands.
enum AnimCmd {
    /// Run a turn for the slot's wish.
    Decode(Weak<StreamSlot>),
    /// Close the slot's decoder unless a turn of `generation` or newer used it, or a wish for
    /// the slot waits.
    Release { id: u64, generation: u64 },
    /// The slot is gone: close its decoder.
    Close(u64),
}

struct Queue {
    cmds: VecDeque<AnimCmd>,
    running: bool,
}

static QUEUE: (Mutex<Queue>, Condvar) = (Mutex::new(Queue { cmds: VecDeque::new(), running: false }), Condvar::new());

fn lock_queue() -> MutexGuard<'static, Queue> {
    QUEUE.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Queues `cmd`, starting the worker if it isn't running; `false` when it couldn't start.
fn push(cmd: AnimCmd) -> bool {
    let mut queue = lock_queue();
    queue.cmds.push_back(cmd);
    if queue.running {
        QUEUE.1.notify_one();
        return true;
    }
    queue.running = true;
    drop(queue);
    if rune_core::task::spawn("rune-anim", worker_loop).is_err() {
        let mut queue = lock_queue();
        queue.running = false;
        queue.cmds.clear();
        return false;
    }
    true
}

/// Queues `cmd` for a running worker; a stopped worker holds no decoder to close.
fn push_if_running(cmd: AnimCmd) {
    let mut queue = lock_queue();
    if queue.running {
        queue.cmds.push_back(cmd);
        QUEUE.1.notify_one();
    }
}

/// Decoding state for one slot, owned by the worker.
struct LiveStream {
    frames: image::Frames<'static>,
    /// The frame `frames.next()` yields next.
    next_pos: usize,
    transform: Option<icc::Transform>,
}

impl LiveStream {
    fn open(slot: &StreamSlot) -> Option<Self> {
        let frames = open_frames(Cursor::new(Arc::clone(&slot.bytes)), slot.kind)?;
        let transform = slot.icc_profile.as_deref().and_then(icc::Transform::to_srgb);
        Some(Self { frames, next_pos: 0, transform })
    }

    /// Steps toward `target` (reopening to go back), decoding and discarding at most
    /// [`MAX_SKIPS_PER_TURN`] frames on the way.
    fn advance(&mut self, slot: &StreamSlot, target: usize) -> Outcome {
        if target < self.next_pos {
            let Some(fresh) = Self::open(slot) else { return Outcome::Failed { at: 1 } };
            *self = fresh;
        }
        let mut skipped = 0;
        while self.next_pos < target {
            if skipped == MAX_SKIPS_PER_TURN {
                return Outcome::Behind;
            }
            let Some(Ok(_)) = self.frames.next() else { return Outcome::Failed { at: self.next_pos } };
            self.next_pos += 1;
            skipped += 1;
        }
        let Some(Ok(frame)) = self.frames.next() else { return Outcome::Failed { at: self.next_pos } };
        self.next_pos += 1;
        match process_frame(frame, self.transform.as_ref(), slot.max_px) {
            Ok(mips) => Outcome::Frame(Arc::new(mips)),
            Err(_) => Outcome::Failed { at: target },
        }
    }
}

struct Decoder {
    slot: Weak<StreamSlot>,
    live: LiveStream,
    /// The generation of the last turn that used it.
    generation: u64,
    last_used: Instant,
}

/// What the worker loop does after a command.
#[derive(Default)]
struct Handled {
    requeue: Option<Weak<StreamSlot>>,
    wake: Option<Weak<Source>>,
}

/// The worker's decoders and how it handles each command, apart from the thread and queue that
/// drive it.
#[derive(Default)]
struct Worker {
    decoders: HashMap<u64, Decoder>,
}

impl Worker {
    fn handle(&mut self, cmd: AnimCmd, now: Instant) -> Handled {
        match cmd {
            AnimCmd::Decode(weak) => self.turn(weak, now),
            AnimCmd::Release { id, generation } => {
                let obsolete = self.decoders.get(&id).is_some_and(|decoder| {
                    decoder.generation < generation
                        && decoder.slot.upgrade().is_none_or(|slot| slot.lock().pending.is_none())
                });
                if obsolete {
                    self.close(id);
                }
                Handled::default()
            }
            AnimCmd::Close(id) => {
                self.decoders.remove(&id);
                Handled::default()
            }
        }
    }

    fn turn(&mut self, weak: Weak<StreamSlot>, now: Instant) -> Handled {
        let Some(slot) = weak.upgrade() else { return Handled::default() };
        let Some(turn) = slot.lock().begin() else { return Handled::default() };
        let outcome = match self.decoders.entry(slot.id) {
            Entry::Occupied(mut entry) => {
                let decoder = entry.get_mut();
                decoder.generation = turn.generation;
                decoder.last_used = now;
                decoder.live.advance(&slot, turn.frame)
            }
            Entry::Vacant(entry) => match LiveStream::open(&slot) {
                Some(live) => {
                    let decoder = Decoder { slot: weak.clone(), live, generation: turn.generation, last_used: now };
                    entry.insert(decoder).live.advance(&slot, turn.frame)
                }
                None => Outcome::Failed { at: 1 },
            },
        };
        // A decoder that failed can't go on; a later wish reopens it.
        if matches!(outcome, Outcome::Failed { .. }) {
            self.decoders.remove(&slot.id);
        }
        let open = self.decoders.contains_key(&slot.id);
        let finished = {
            let mut state = slot.lock();
            state.decoder_open = open;
            state.finish(turn, outcome)
        };
        if let Some(generation) = finished.kept_for
            && let Some(decoder) = self.decoders.get_mut(&slot.id)
        {
            decoder.generation = generation;
        }
        Handled { requeue: finished.requeue.then_some(weak), wake: finished.wake }
    }

    fn close(&mut self, id: u64) {
        if let Some(decoder) = self.decoders.remove(&id)
            && let Some(slot) = decoder.slot.upgrade()
        {
            slot.lock().decoder_open = false;
        }
    }

    /// Closes decoders untouched for [`WORKER_IDLE_TIMEOUT`].
    fn sweep(&mut self, now: Instant) {
        let idle: Vec<u64> = self
            .decoders
            .iter()
            .filter(|(_, decoder)| now.saturating_duration_since(decoder.last_used) >= WORKER_IDLE_TIMEOUT)
            .map(|(id, _)| *id)
            .collect();
        for id in idle {
            self.close(id);
        }
    }
}

fn worker_loop() {
    let mut worker = Worker::default();
    let mut last_sweep = rune_core::time::now();
    loop {
        let cmd = {
            let mut queue = lock_queue();
            loop {
                if let Some(cmd) = queue.cmds.pop_front() {
                    break Some(cmd);
                }
                if worker.decoders.is_empty() {
                    queue.running = false;
                    return;
                }
                let (guard, waited) = QUEUE.1.wait_timeout(queue, WORKER_IDLE_TIMEOUT).unwrap_or_else(PoisonError::into_inner);
                queue = guard;
                if waited.timed_out() && queue.cmds.is_empty() {
                    break None;
                }
            }
        };
        let now = rune_core::time::now();
        if cmd.is_none() || now.saturating_duration_since(last_sweep) >= WORKER_IDLE_TIMEOUT {
            worker.sweep(now);
            last_sweep = now;
        }
        let Some(cmd) = cmd else { continue };
        let handled = worker.handle(cmd, now);
        if let Some(slot) = handled.requeue {
            push(AnimCmd::Decode(slot));
        }
        if let Some(source) = handled.wake.and_then(|wake| wake.upgrade()) {
            source.notify();
        }
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
