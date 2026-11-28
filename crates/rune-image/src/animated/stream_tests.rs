//! The slot's transitions and the worker's commands, driven directly: no thread, no clock
//! waits, so every interleaving here is exact.

use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

use image::codecs::gif::{GifEncoder, Repeat};
use image::{Delay, Frame, Rgba, RgbaImage};

use super::*;
use crate::animated::{Frames, Motion, decode};

/// A looping GIF of `frames` frames, `side` px square: a full first frame (which sets the
/// canvas), then sprites of their own colour, each with a transparent pixel, at moving offsets.
fn gif(side: u32, frames: usize) -> Arc<[u8]> {
    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new(&mut out);
        encoder.set_repeat(Repeat::Infinite).unwrap();
        for i in 0..frames {
            let colour = Rgba([(i * 37 % 256) as u8, (i * 91 % 256) as u8, (i * 53 % 256) as u8, 255]);
            let sprite_side = if i == 0 { side } else { (side / 2).max(1) };
            let mut sprite = RgbaImage::from_pixel(sprite_side, sprite_side, colour);
            sprite.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
            let offset = (i as u32 * 3) % (side - sprite_side + 1);
            encoder.encode_frame(Frame::from_parts(sprite, offset, offset, Delay::from_numer_denom_ms(100, 1))).unwrap();
        }
    }
    out.into()
}

/// `bytes` with frame `k`'s LZW minimum code size made invalid, its block structure intact.
fn break_frame(bytes: &[u8], k: usize) -> Arc<[u8]> {
    let mut out = bytes.to_vec();
    let packed = out[10];
    let gct = if packed & 0x80 != 0 { 3usize << ((packed & 0x07) + 1) } else { 0 };
    let mut at = 13 + gct;
    let mut frame = 0;
    loop {
        match out[at] {
            0x21 => at = super::super::skip_gif_sub_blocks(&out, at + 2).unwrap(),
            0x2C => {
                let local = out[at + 9];
                let lct = if local & 0x80 != 0 { 3usize << ((local & 0x07) + 1) } else { 0 };
                let lzw = at + 10 + lct;
                if frame == k {
                    out[lzw] = 0x0F;
                    return out.into();
                }
                at = super::super::skip_gif_sub_blocks(&out, lzw + 1).unwrap();
                frame += 1;
            }
            block => panic!("unexpected GIF block {block:#x}"),
        }
    }
}

fn slot(bytes: Arc<[u8]>, side: u32, frames: usize) -> Arc<StreamSlot> {
    StreamSlot::new(bytes, Kind::Gif, None, None, (side, side), frames)
}

fn counting_source() -> (Arc<Source>, Arc<AtomicUsize>, Arc<rune_core::live::Wake>) {
    let woken = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&woken);
    let wake = rune_core::live::Wake::new(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    let source = Source::new(0);
    source.subscribe(&wake);
    (source, woken, wake)
}

/// The UI asks `slot` for `frame`, queuing it on `queue` as `StreamSlot::ask` would.
fn ask(slot: &Arc<StreamSlot>, queue: &mut VecDeque<AnimCmd>, frame: usize, wake: Option<&Arc<Source>>) {
    let mut state = slot.lock();
    let playable = state.playable(slot.total_frames);
    if state.request(frame, playable, wake.map(Arc::downgrade)) {
        queue.push_back(AnimCmd::Decode(Arc::downgrade(slot)));
    }
}

/// The UI trims `slot`, queuing its release on `queue` as `StreamSlot::trim_idle` would.
fn trim(slot: &Arc<StreamSlot>, queue: &mut VecDeque<AnimCmd>) {
    if let Some(generation) = slot.lock().trim() {
        queue.push_back(AnimCmd::Release { id: slot.id, generation });
    }
}

/// Runs one command as the worker loop does (other commands left in `queue` wait behind it);
/// returns whether it woke anyone.
fn step(worker: &mut Worker, queue: &mut VecDeque<AnimCmd>) -> bool {
    let cmd = queue.pop_front().expect("a queued command");
    let others_waiting = !queue.is_empty();
    let handled = worker.handle(cmd, rune_core::time::now(), &|| others_waiting);
    if let Some(slot) = handled.requeue {
        queue.push_back(AnimCmd::Decode(slot));
    }
    let woke = handled.wake.is_some();
    if let Some(source) = handled.wake.and_then(|wake| wake.upgrade()) {
        source.notify();
    }
    woke
}

/// Runs the queue to empty; returns how many commands ran.
fn run(worker: &mut Worker, queue: &mut VecDeque<AnimCmd>) -> usize {
    let mut commands = 0;
    while !queue.is_empty() {
        step(worker, queue);
        commands += 1;
    }
    commands
}

fn next_frame(slot: &StreamSlot) -> Option<usize> {
    slot.lock().next.as_ref().map(|(frame, _)| *frame)
}

fn chain_hash(mips: &[Mip]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    for mip in mips {
        hash.update(&mip.width.to_le_bytes());
        hash.update(&mip.height.to_le_bytes());
        hash.update(&mip.pixels);
    }
    *hash.finalize().as_bytes()
}

fn no_mips() -> Arc<Vec<Mip>> {
    Arc::new(Vec::new())
}

#[test]
fn a_frame_finished_after_a_trim_serves_a_request_for_it_made_since() {
    let mut state = SlotState::default();
    assert!(state.request(9, 20, None));
    let turn = state.begin().unwrap();
    assert_eq!(state.trim(), Some(1), "a running turn needs a release");
    let (source, _woken, _wake) = counting_source();
    assert!(state.request(9, 20, Some(Arc::downgrade(&source))), "the old turn doesn't stand for the new wish");
    let finished = state.finish(turn, Outcome::Frame(no_mips()));
    assert!(finished.wake.is_some(), "the new requester is woken");
    assert_eq!(finished.kept_for, Some(1));
    assert_eq!(state.next.as_ref().map(|(frame, _)| *frame), Some(9));
    assert_eq!(state.pending, None);
    assert!(!finished.requeue, "the queued Decode finds nothing left to do");
}

#[test]
fn a_frame_finished_after_a_trim_is_dropped_and_the_newer_wish_keeps_its_wake() {
    let mut state = SlotState::default();
    state.request(9, 20, None);
    let turn = state.begin().unwrap();
    state.trim();
    let (source, _woken, _wake) = counting_source();
    state.request(12, 20, Some(Arc::downgrade(&source)));
    let finished = state.finish(turn, Outcome::Frame(no_mips()));
    assert!(finished.wake.is_none() && finished.kept_for.is_none());
    assert!(state.next.is_none(), "an obsolete frame isn't revived");
    assert!(state.wake.is_some(), "frame 12's requester still waits");
    assert_eq!(state.pending, Some(12));
}

#[test]
fn a_frame_finished_after_a_trim_with_no_new_wish_revives_nothing() {
    let mut state = SlotState::default();
    state.request(9, 20, None);
    let turn = state.begin().unwrap();
    state.trim();
    let finished = state.finish(turn, Outcome::Frame(no_mips()));
    assert!(finished.wake.is_none() && !finished.requeue && finished.kept_for.is_none());
    assert!(state.next.is_none() && state.current.is_none() && state.pending.is_none());
}

#[test]
fn asking_for_the_frame_in_flight_waits_for_it_rather_than_an_older_wish() {
    let mut state = SlotState::default();
    state.request(5, 20, None);
    let turn = state.begin().unwrap();
    assert!(state.request(3, 20, None));
    assert!(!state.request(5, 20, None), "frame 5 is already being decoded");
    assert_eq!(state.pending, None, "the latest wish wins");
    state.finish(turn, Outcome::Frame(no_mips()));
    assert_eq!(state.next.as_ref().map(|(frame, _)| *frame), Some(5));
}

#[test]
fn a_failure_records_its_frame_and_wakes_nobody() {
    let mut state = SlotState::default();
    let (source, _woken, _wake) = counting_source();
    state.request(7, 20, Some(Arc::downgrade(&source)));
    let turn = state.begin().unwrap();
    let finished = state.finish(turn, Outcome::Failed { at: 4 });
    assert!(finished.wake.is_none() && !finished.requeue);
    assert_eq!(state.failed_from, Some(4));
    assert_eq!(state.playable(20), 4);
    assert!(state.wake.is_none() && state.pending.is_none());
}

#[test]
fn a_turn_alone_goes_straight_to_its_frame() {
    let animation = slot(gif(16, 30), 16, 30);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 20, None);
    assert_eq!(run(&mut worker, &mut queue), 1);
    assert_eq!(next_frame(&animation), Some(20));
}

#[test]
fn a_turn_yields_after_a_few_frames_while_others_wait() {
    let animation = slot(gif(16, 30), 16, 30);
    let other = slot(gif(16, 8), 16, 8);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 20, None);
    ask(&other, &mut queue, 1, None);
    step(&mut worker, &mut queue);
    assert_eq!(worker.decoders[&animation.id].live.next_pos, MAX_SKIPS_PER_TURN);
    assert!(matches!(queue.back(), Some(AnimCmd::Decode(_))), "it goes to the back of the queue");
    step(&mut worker, &mut queue);
    assert_eq!(next_frame(&other), Some(1));
    // Alone again, the next turn finishes the way to frame 20.
    assert_eq!(run(&mut worker, &mut queue), 1);
    assert_eq!(next_frame(&animation), Some(20));
}

#[test]
fn a_long_seek_shares_the_worker_with_a_playing_animation() {
    let long = slot(gif(16, 80), 16, 80);
    let playing = slot(gif(16, 8), 16, 8);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&long, &mut queue, 79, None);
    ask(&playing, &mut queue, 1, None);
    let mut commands = 0;
    while next_frame(&playing).is_none() {
        step(&mut worker, &mut queue);
        commands += 1;
    }
    assert_eq!(commands, 2, "one bounded turn of the rewind, then the playing animation's frame");
    run(&mut worker, &mut queue);
    assert_eq!(next_frame(&long), Some(79));
}

#[test]
fn a_release_spares_the_decoder_a_newer_turn_used() {
    let animation = slot(gif(16, 12), 16, 12);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 1, None);
    run(&mut worker, &mut queue);
    // A wish waits in the queue, the animation is trimmed, and asked for again at once.
    ask(&animation, &mut queue, 2, None);
    trim(&animation, &mut queue);
    let (source, woken, _wake) = counting_source();
    ask(&animation, &mut queue, 3, Some(&source));
    assert_eq!(queue.len(), 2, "Decode, then the trim's Release");
    run(&mut worker, &mut queue);
    assert_eq!(next_frame(&animation), Some(3));
    assert_eq!(woken.load(Ordering::SeqCst), 1);
    let decoder = &worker.decoders[&animation.id];
    assert_eq!(decoder.live.next_pos, 4, "the same decoder went on from frame 2: no reopen");
    assert!(animation.lock().decoder_open);
}

#[test]
fn a_release_spares_the_decoder_while_a_newer_wish_waits() {
    let animation = slot(gif(16, 40), 16, 40);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 1, None);
    run(&mut worker, &mut queue);
    trim(&animation, &mut queue);
    ask(&animation, &mut queue, 2, None);
    run(&mut worker, &mut queue);
    assert_eq!(worker.decoders[&animation.id].live.next_pos, 3, "no reopen after a quick return");
}

#[test]
fn a_release_closes_the_decoder_of_an_animation_not_asked_for_again() {
    let animation = slot(gif(16, 12), 16, 12);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 1, None);
    run(&mut worker, &mut queue);
    let before = animation.retained_bytes();
    trim(&animation, &mut queue);
    run(&mut worker, &mut queue);
    assert!(worker.decoders.is_empty());
    assert!(!animation.lock().decoder_open);
    assert!(animation.retained_bytes() < before);
    assert_eq!(animation.retained_bytes(), animation.bytes.len(), "only the encoded file stays");
}

#[test]
fn a_trim_during_a_turn_queues_a_release_and_makes_the_turn_obsolete() {
    let animation = slot(gif(16, 12), 16, 12);
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 1, None);
    // The trim lands while the turn runs: begin it by hand, trim, then let it finish.
    queue.clear();
    let turn = animation.lock().begin().unwrap();
    trim(&animation, &mut queue);
    let finished = animation.lock().finish(turn, Outcome::Frame(no_mips()));
    assert!(finished.kept_for.is_none());
    assert!(matches!(queue.front(), Some(AnimCmd::Release { generation: 1, .. })));
}

#[test]
fn a_seek_past_a_broken_frame_records_the_broken_frame() {
    let bytes = break_frame(&gif(16, 30), 10);
    let animation = slot(bytes, 16, 30);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 25, None);
    run(&mut worker, &mut queue);
    assert_eq!(animation.lock().failed_from, Some(10), "the frame that failed, not the target");
    assert_eq!(animation.playable_frames(), 10);
    assert!(worker.decoders.is_empty(), "a broken decoder isn't kept");
}

#[test]
fn an_animation_plays_only_the_frames_before_a_broken_one() {
    let bytes = break_frame(&gif(16, 30), 10);
    let animation = slot(bytes, 16, 30);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&animation, &mut queue, 12, None);
    run(&mut worker, &mut queue);
    let ends = super::super::scan_gif_ends(&animation.bytes).unwrap();
    assert_eq!(ends.len(), 30, "the block structure still names 30 frames");
    let streamed = Motion { frames: Vec::new(), stream: Some(Arc::clone(&animation)), ends, plays: None };
    // An eager decode of the same file stops at the broken frame: it plays frames 0..10.
    let eager = decode(Arc::clone(&animation.bytes), None, Frames::Eager, &|| true).unwrap().unwrap();
    let eager = eager.motion.unwrap();
    assert_eq!(eager.ends.len(), 10);
    for tenth in 0..40 {
        let t = f64::from(tenth) * 0.07;
        assert_eq!(streamed.at(t), eager.at(t), "at {t} s");
    }
}

#[test]
fn a_paint_shows_a_frame_that_landed_late_rather_than_holding_an_older_one() {
    let mut state = SlotState { current: Some((3, no_mips())), next: Some((5, no_mips())), ..SlotState::default() };
    let (shown, wish) = state.show(8, 60);
    assert_eq!(shown.map(|(frame, _)| frame), Some(5), "5 is between 3 and 8");
    assert_eq!(wish, Wish::Waiting);
    // Past the target in play order: kept for later, not shown.
    state.next = Some((9, no_mips()));
    let (shown, _) = state.show(8, 60);
    assert_eq!(shown.map(|(frame, _)| frame), Some(5));
    assert_eq!(next_frame_of(&state), Some(9));
    // Across the loop's wrap: 1 is between 58 and 3.
    state.current = Some((58, no_mips()));
    state.next = Some((1, no_mips()));
    let (shown, _) = state.show(3, 60);
    assert_eq!(shown.map(|(frame, _)| frame), Some(1));
    // The frame asked for shows and the one after it is asked ahead.
    state.next = Some((3, no_mips()));
    let (shown, wish) = state.show(3, 60);
    assert_eq!(shown.map(|(frame, _)| frame), Some(3));
    assert_eq!(wish, Wish::Ahead(4));
}

fn next_frame_of(state: &SlotState) -> Option<usize> {
    state.next.as_ref().map(|(frame, _)| *frame)
}

#[test]
fn the_sweep_keeps_a_decoder_whose_slot_waits_for_a_turn() {
    let waiting = slot(gif(16, 12), 16, 12);
    let idle = slot(gif(16, 12), 16, 12);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    ask(&waiting, &mut queue, 1, None);
    ask(&idle, &mut queue, 1, None);
    run(&mut worker, &mut queue);
    ask(&waiting, &mut queue, 2, None);
    worker.sweep(rune_core::time::now() + WORKER_IDLE_TIMEOUT + Duration::from_secs(1));
    assert!(worker.decoders.contains_key(&waiting.id), "its turn is queued");
    assert!(!worker.decoders.contains_key(&idle.id));
    assert!(!idle.lock().decoder_open);
}

#[test]
fn streamed_frames_equal_eager_frames_in_order_and_after_rewinds() {
    let bytes = gif(48, 24);
    let eager = decode(Arc::clone(&bytes), None, Frames::Eager, &|| true).unwrap().unwrap();
    let eager = eager.motion.unwrap();
    assert_eq!(eager.frames.len(), 23);
    let animation = slot(bytes, 48, 24);
    let mut worker = Worker::default();
    let mut queue = VecDeque::new();
    let mut order: Vec<usize> = (1..24).collect();
    order.extend([23, 1, 12, 2, 22, 7]);
    for frame in order {
        animation.lock().trim();
        ask(&animation, &mut queue, frame, None);
        run(&mut worker, &mut queue);
        let state = animation.lock();
        let (landed, mips) = state.next.as_ref().unwrap();
        assert_eq!(*landed, frame);
        assert_eq!(chain_hash(mips), chain_hash(&eager.frames[frame - 1]), "frame {frame}");
    }
}

#[test]
fn the_streaming_policy_streams_past_the_cached_budget_and_the_eager_one_keeps_every_frame() {
    // 128 px square: about 85 KiB a frame with mips, so 60 frames pass 4 MiB.
    let bytes = gif(128, 60);
    let streamed = decode(Arc::clone(&bytes), None, Frames::Streaming, &|| true).unwrap().unwrap();
    let streamed = streamed.motion.unwrap();
    assert!(streamed.stream.is_some() && streamed.frames.is_empty());
    assert_eq!(streamed.ends.len(), 60);
    let eager = decode(bytes, None, Frames::Eager, &|| true).unwrap().unwrap();
    let eager = eager.motion.unwrap();
    assert!(eager.stream.is_none());
    assert_eq!(eager.frames.len(), 59);
    assert_eq!(eager.ends, streamed.ends, "the GIF's scanned frame times are the decoder's");
}
