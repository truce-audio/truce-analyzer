//! Where each analyzer's hops fall, so that every instance in the process
//! analyses the same windows of the signal and tags them with the same hop
//! number (which is what the diff pairs).
//!
//! Hop boundaries are placed on the audio thread, where sample positions
//! are exact, on a grid every instance shares:
//!
//! - While the host's transport plays, the grid is the host timeline
//!   (`position_samples`): every instance gets the same position for the
//!   same audio, whatever order or thread the host processes them on and
//!   however truce splits a block into chunks, so their hops coincide.
//!   Away from 1x playback (a host that varies its rate) the timeline
//!   moves faster or slower than the audio, so hops come closer together
//!   or further apart and a hop can be analysed twice or skipped; every
//!   instance sees the same timeline, so they still agree with each other.
//! - While it is stopped (live input, a played instrument), there is no
//!   shared position, so the instances follow one of them, the leader:
//!   each publishes its aligned sample position at the end of every call
//!   ([`Clocks`]), and the others line their counts up with the leader's.
//!   An instance the host processes after the leader in a cycle lands on
//!   the leader's grid; one always processed before it reads the leader's
//!   previous block and stays up to one host block late. This assumes each
//!   call is a whole host block: the analyzer's parameters are not chunked
//!   (see `TruceAnalyzerParams`), and a block split anyway (truce splits at
//!   a transport event) is ridden out; see [`HopClock::follow`].
//!
//! Followers know only the leader's id, so a leader that goes away leaves
//! nothing dangling: its slot is released and reads as [`Followed::Nothing`],
//! and the next instance to process takes over. Its grid can be up to a
//! block off the old leader's, so every follower locks onto the new leader
//! afresh rather than keeping a grid it would now read as in step.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::core::hop_tag;

/// What a follower reads of the instance it follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Followed {
    /// Not following, or the leader is gone.
    Nothing,
    /// The leader's aligned clock at the end of its last call.
    Clock(u64),
}

/// Live instances one table can hold before ids share a slot. Ids grow for
/// the life of the process, so two only collide when one was created this
/// many instances after the other and both are still alive; the later one
/// then owns the slot and the earlier one stops publishing, which degrades
/// its followers to unaligned hops, not wrong data.
const SLOTS: usize = 4096;

struct Slot {
    /// The instance id that owns this slot, 0 when free.
    owner: AtomicU32,
    pos: AtomicU64,
}

/// The process's analysis clocks: one slot per instance, keyed by registry
/// id, and the leader. Read and written from audio threads without locks,
/// allocation or reference counts. One table, [`CLOCKS`], serves the
/// plug-in; tests make their own.
pub struct Clocks {
    /// The instance whose clock every other one follows; 0 when there is
    /// none yet (or it was dropped) and the next instance to process takes
    /// over.
    leader: AtomicU32,
    slots: [Slot; SLOTS],
}

/// The plug-in's clocks.
pub static CLOCKS: Clocks = Clocks::new();

impl Clocks {
    #[allow(
        clippy::large_stack_arrays,
        reason = "const-evaluated into the static; tests box their tables"
    )]
    pub const fn new() -> Self {
        Clocks {
            leader: AtomicU32::new(0),
            slots: [const {
                Slot {
                    owner: AtomicU32::new(0),
                    pos: AtomicU64::new(0),
                }
            }; SLOTS],
        }
    }

    fn slot(&self, id: u32) -> &Slot {
        &self.slots[id as usize % SLOTS]
    }

    /// The current leader (0 for none).
    pub fn leader(&self) -> u32 {
        self.leader.load(Ordering::Acquire)
    }

    /// Make `me` the leader if the leader is still `from`. When several
    /// instances find the leader gone at once, the first one wins and the
    /// others follow it.
    pub fn take_lead(&self, from: u32, me: u32) {
        let _ = self
            .leader
            .compare_exchange(from, me, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// Take the slot for instance `id` (on creation).
    pub fn claim(&self, id: u32) {
        let slot = self.slot(id);
        slot.pos.store(0, Ordering::Relaxed);
        slot.owner.store(id, Ordering::Release);
    }

    /// Free the slot of instance `id` (on drop), unless a later instance
    /// owns it now, and give up the lead if it held it.
    pub fn release(&self, id: u32) {
        let _ = self
            .slot(id)
            .owner
            .compare_exchange(id, 0, Ordering::AcqRel, Ordering::Relaxed);
        self.take_lead(id, 0);
    }

    /// Publish instance `id`'s aligned clock.
    pub fn publish(&self, id: u32, pos: u64) {
        let slot = self.slot(id);
        if slot.owner.load(Ordering::Relaxed) == id {
            slot.pos.store(pos, Ordering::Release);
        }
    }

    /// Read the clock of instance `id` (0 for none).
    pub fn read(&self, id: u32) -> Followed {
        if id == 0 {
            return Followed::Nothing;
        }
        let slot = self.slot(id);
        if slot.owner.load(Ordering::Acquire) == id {
            Followed::Clock(slot.pos.load(Ordering::Acquire))
        } else {
            Followed::Nothing
        }
    }
}

impl Default for Clocks {
    fn default() -> Self {
        Clocks::new()
    }
}

/// How long the leader's clock may stand still while a follower keeps
/// processing before the follower takes the lead (~0.7 s at 44.1 kHz).
/// Hosts stop calling plug-ins on idle tracks, and the leader may be on
/// one; well above any block size, so a leader running larger blocks than
/// its followers isn't mistaken for a stopped one.
pub const LEADER_STALL_SAMPLES: u64 = 16 * crate::core::HOP_SIZE;

/// Leader readings a proposed re-phase waits for a second reading that
/// agrees with it, before it is dropped as a one-off.
const CONFIRM_WITHIN: u8 = 8;

/// One instance's place on the shared hop grid: its sample count and the
/// offset that puts the count on the grid. See the module docs.
#[derive(Default, Debug, Clone)]
pub struct HopClock {
    /// Samples this instance has processed since it was created.
    pub pos: u64,
    /// Added (wrapping) to `pos` to land on the shared grid.
    pub offset: u64,
    /// Whether `offset` has been set from the current leader or the
    /// timeline yet.
    locked: bool,
    /// The leader `offset` was locked to (0 for none), to lock afresh when
    /// the lead passes on.
    following: u32,
    /// The leader's clock when last read, to tell a leader that is running
    /// from one that has stopped processing.
    last_source: Option<u64>,
    /// Samples processed since the leader's clock last moved.
    pub stalled: u64,
    /// A re-phase one reading asked for, with the readings left for
    /// another to confirm it; see [`Self::follow`].
    pending: Option<(u64, u8)>,
    /// The timeline position of the last call, to tell a playing host whose
    /// position advances from one that reports `playing` with a position
    /// that never moves.
    last_timeline: Option<i64>,
}

impl HopClock {
    /// Line up with the shared grid before a call of `n` samples. `me` is
    /// this instance's id; `timeline` the host's `position_samples` while
    /// its transport plays (else `None`).
    pub fn sync(&mut self, clocks: &Clocks, me: u32, n: u64, timeline: Option<i64>) {
        let leader = clocks.leader();
        if leader != self.following {
            // A new leader: its grid can be up to a block off the last one's.
            self.following = leader;
            self.locked = false;
            self.last_source = None;
            self.pending = None;
        }
        let source = if leader == me {
            Followed::Nothing
        } else {
            clocks.read(leader)
        };
        let advancing = timeline.is_some() && timeline != self.last_timeline;
        self.last_timeline = timeline;
        if let (Some(p), true) = (timeline, advancing) {
            // Playing: the timeline is the grid. Every instance gets this
            // position for this audio, so nothing else is needed. A leader
            // is still kept for when the transport stops.
            self.offset = p.cast_unsigned().wrapping_sub(self.pos);
            self.locked = true;
            self.last_source = None;
            self.stalled = 0;
            if leader != me && source == Followed::Nothing {
                clocks.take_lead(leader, me);
            }
            return;
        }
        if leader == me {
            self.follow(Followed::Nothing, n);
            return;
        }
        self.follow(source, n);
        if source == Followed::Nothing || self.stalled >= LEADER_STALL_SAMPLES {
            // Gone, or stopped processing: lead from here. This instance is
            // within a block of the old leader's grid (it may have locked a
            // block late), so the grid moves by at most that, not a hop; the
            // others lock onto this instance afresh.
            clocks.take_lead(leader, me);
        }
    }

    /// Re-phase onto the leader's clock before a call of `n` samples.
    ///
    /// The target assumes the leader has already processed this host
    /// cycle and that this call is the whole cycle's block, so the
    /// leader's clock reads the aligned position at the end of this call.
    /// That is exact when the leader ran first. When it runs after this
    /// instance it reads one block (this cycle's, so `n`) short of that.
    /// So a reading is in step with the current grid when it lands
    /// anywhere from exactly on it to `n` short of it: an instance the host
    /// runs before the leader holds whatever lateness it locked with, up to
    /// a block, even when the host varies its block size from call to call
    /// (which moves where such readings land).
    ///
    /// Any other reading proposes a re-phase onto its target, taken only
    /// when a second reading within the next few proposes the same target.
    /// A genuine change (an instance that locked late and now sees the
    /// leader run first, or one later than this cycle's block) proposes
    /// the same target on every such reading, while a call that isn't a
    /// whole block (a block split at a transport event) proposes one that
    /// the next whole block doesn't repeat, so it can't move the grid.
    /// Under varying host order an instance that locked late moves onto the
    /// leader's grid; one the host always runs before the leader stays late
    /// by at most a block (the timeline makes it exact while playing).
    pub fn follow(&mut self, source: Followed, n: u64) {
        let Followed::Clock(src) = source else {
            self.last_source = None;
            self.stalled = 0;
            self.pending = None;
            return;
        };
        if self.last_source == Some(src) {
            // The leader hasn't processed since; nothing new to line up with.
            self.stalled = self.stalled.saturating_add(n);
            return;
        }
        self.last_source = Some(src);
        self.stalled = 0;
        let target = src.wrapping_sub(self.pos.wrapping_add(n));
        if !self.locked {
            self.offset = target;
            self.locked = true;
            return;
        }
        if self.offset.wrapping_sub(target) <= n {
            // In step; a proposal still waiting keeps waiting.
            if let Some((t, left)) = self.pending {
                self.pending = (left > 1).then(|| (t, left - 1));
            }
            return;
        }
        if self.pending.is_some_and(|(t, _)| t == target) {
            self.offset = target;
            self.pending = None;
        } else {
            self.pending = Some((target, CONFIRM_WITHIN));
        }
    }

    /// The aligned clock: what this instance publishes and tags hops on.
    pub fn aligned(&self) -> u64 {
        self.pos.wrapping_add(self.offset)
    }

    /// Count one sample; returns its hop tag (0 unless it closes a hop).
    pub fn tick(&mut self) -> u32 {
        self.pos = self.pos.wrapping_add(1);
        hop_tag(self.aligned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::HOP_SIZE;

    fn clock_of(clocks: &Clocks, id: u32) -> Option<u64> {
        match clocks.read(id) {
            Followed::Clock(pos) => Some(pos),
            Followed::Nothing => None,
        }
    }

    /// One instance in a test host: its id, its clock, and the tags it
    /// emitted, by the absolute sample each closed on.
    struct Inst {
        id: u32,
        clock: HopClock,
        /// (absolute sample index, tag) of every hop.
        hops: Vec<(u64, u32)>,
    }

    impl Inst {
        fn new(clocks: &Clocks, id: u32) -> Self {
            clocks.claim(id);
            Inst {
                id,
                clock: HopClock::default(),
                hops: Vec::new(),
            }
        }

        /// Process `n` samples starting at absolute sample `at`, as
        /// `process` does: sync, tick, publish.
        fn call(&mut self, clocks: &Clocks, at: u64, n: u64, timeline: Option<i64>) {
            self.clock.sync(clocks, self.id, n, timeline);
            for i in 0..n {
                let t = self.clock.tick();
                if t != 0 {
                    self.hops.push((at + i + 1, t));
                }
            }
            clocks.publish(self.id, self.clock.aligned());
        }

        /// Where this instance's hop tags fall relative to `other`'s, in
        /// samples (positive: later), at their newest common tag.
        fn lag_behind(&self, other: &Inst) -> Option<i64> {
            let last = self
                .hops
                .iter()
                .rev()
                .find(|(_, t)| other.hops.iter().any(|(_, o)| o == t))?;
            let theirs = other.hops.iter().rev().find(|(_, o)| *o == last.1)?;
            Some(last.0.cast_signed() - theirs.0.cast_signed())
        }
    }

    /// A small deterministic generator for host orders and block sizes.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
    }

    #[test]
    fn slots_follow_their_owner() {
        // A table of its own: no other test's instances can share a slot.
        let clocks = Box::new(Clocks::new());
        let a = 7;
        let later = a + u32::try_from(SLOTS).unwrap();
        assert_eq!(clock_of(&clocks, 0), None);
        assert_eq!(clock_of(&clocks, a), None, "unclaimed");

        clocks.claim(a);
        clocks.publish(a, 42);
        assert_eq!(clock_of(&clocks, a), Some(42));

        // A later id with the same id % SLOTS takes the slot over; the
        // earlier one stops publishing and reads as gone instead of as the
        // newcomer's clock.
        clocks.claim(later);
        clocks.publish(a, 7);
        assert_eq!(clock_of(&clocks, a), None);
        assert_eq!(clock_of(&clocks, later), Some(0));
        clocks.release(a);
        assert_eq!(
            clock_of(&clocks, later),
            Some(0),
            "release by a non-owner is a no-op"
        );

        clocks.release(later);
        assert_eq!(clock_of(&clocks, later), None);
    }

    #[test]
    fn the_lead_goes_to_the_first_contender_only() {
        let clocks = Box::new(Clocks::new());
        clocks.take_lead(0, 7);
        assert_eq!(clocks.leader(), 7);
        // A second instance that also saw "no leader" loses.
        clocks.take_lead(0, 9);
        assert_eq!(clocks.leader(), 7);
        // Taking over a stalled leader works once, from the leader seen.
        clocks.take_lead(7, 9);
        clocks.take_lead(7, 11);
        assert_eq!(clocks.leader(), 9);
        // Releasing gives up the lead only when it held it.
        clocks.claim(9);
        clocks.release(7);
        assert_eq!(clocks.leader(), 9);
        clocks.release(9);
        assert_eq!(clocks.leader(), 0);
    }

    #[test]
    fn a_follower_run_after_the_leader_hops_with_it() {
        // Upstream leader, inserted earlier (an odd count, out of phase
        // with a fresh instance), then the follower, processed after it.
        let clocks = Box::new(Clocks::new());
        let (mut l, mut f) = (Inst::new(&clocks, 1), Inst::new(&clocks, 2));
        let n = 128;
        let mut at = 0;
        for _ in 0..77 {
            l.call(&clocks, at, n, None);
            at += n;
        }
        for _ in 0..300 {
            l.call(&clocks, at, n, None);
            f.call(&clocks, at, n, None);
            at += n;
        }
        assert_eq!(clocks.leader(), 1);
        assert_eq!(f.lag_behind(&l), Some(0));
    }

    #[test]
    fn a_follower_always_run_first_is_one_block_late_while_stopped_and_exact_while_playing() {
        // The downstream instance was inserted first and leads; the
        // upstream one always runs before it. Stopped, there is no shared
        // position: it locks one block late (documented). Playing, the
        // timeline puts both on the same samples.
        for n in [512u64, 2048, 4096] {
            let clocks = Box::new(Clocks::new());
            let (mut l, mut f) = (Inst::new(&clocks, 1), Inst::new(&clocks, 2));
            let mut at = 0;
            for _ in 0..13 {
                l.call(&clocks, at, n, None);
                at += n;
            }
            for _ in 0..200 {
                f.call(&clocks, at, n, None);
                l.call(&clocks, at, n, None);
                at += n;
            }
            assert_eq!(
                f.lag_behind(&l),
                Some(n.cast_signed()),
                "stopped, block {n}"
            );

            let start = 1_000_003i64;
            for k in 0..200u64 {
                let pos = Some(start + (k * n).cast_signed());
                f.call(&clocks, at, n, pos);
                l.call(&clocks, at, n, pos);
                at += n;
            }
            assert_eq!(f.lag_behind(&l), Some(0), "playing, block {n}");
        }
    }

    #[test]
    fn varying_host_order_converges_on_the_leaders_grid() {
        // The host runs the follower before or after the leader at random:
        // the asymmetric rule snaps forward on a leader-first reading and
        // holds through the late ones.
        for seed in 1..=50u64 {
            let clocks = Box::new(Clocks::new());
            let (mut l, mut f) = (Inst::new(&clocks, 1), Inst::new(&clocks, 2));
            let mut rng = Lcg(seed);
            let n = 1024;
            let mut at = 0;
            for _ in 0..=(rng.next() % 40) {
                l.call(&clocks, at, n, None);
                at += n;
            }
            for _ in 0..400 {
                if rng.next().is_multiple_of(2) {
                    f.call(&clocks, at, n, None);
                    l.call(&clocks, at, n, None);
                } else {
                    l.call(&clocks, at, n, None);
                    f.call(&clocks, at, n, None);
                }
                at += n;
            }
            assert_eq!(f.lag_behind(&l), Some(0), "seed {seed}");
        }
    }

    impl Inst {
        /// One host block of `n` samples at `at`, split into calls of
        /// `first` and the rest (as truce splits at a transport event).
        fn split_call(&mut self, clocks: &Clocks, at: u64, n: u64, first: u64) {
            self.call(clocks, at, first, None);
            self.call(clocks, at + first, n - first, None);
        }
    }

    #[test]
    fn a_split_block_does_not_move_the_follower() {
        // One block of the follower's is split into a short call and the
        // rest. The short call reads the leader as if it ended where the
        // whole block does, so it asks to re-phase by the rest of the
        // block; the next whole block doesn't agree, so the grid stays.
        let n = 1024;
        for first in [32u64, 256, 512, 992] {
            for leader_first in [true, false] {
                let clocks = Box::new(Clocks::new());
                let (mut l, mut f) = (Inst::new(&clocks, 1), Inst::new(&clocks, 2));
                let mut at = 0;
                let block = |l: &mut Inst, f: &mut Inst, at: u64, split: bool| {
                    if leader_first {
                        l.call(&clocks, at, n, None);
                    }
                    if split {
                        f.split_call(&clocks, at, n, first);
                    } else {
                        f.call(&clocks, at, n, None);
                    }
                    if !leader_first {
                        l.call(&clocks, at, n, None);
                    }
                };
                for _ in 0..50 {
                    block(&mut l, &mut f, at, false);
                    at += n;
                }
                let (lag, offset) = (f.lag_behind(&l), f.clock.offset);
                block(&mut l, &mut f, at, true);
                at += n;
                for _ in 0..500 {
                    block(&mut l, &mut f, at, false);
                    at += n;
                }
                let order = if leader_first {
                    "leader first"
                } else {
                    "follower first"
                };
                assert_eq!(f.clock.offset, offset, "{order}, first call {first}");
                assert_eq!(f.lag_behind(&l), lag, "{order}, first call {first}");
            }
        }
    }

    #[test]
    fn occasional_split_blocks_under_varying_order_keep_the_leaders_grid() {
        // Random host order, and one block in ten of the follower's split
        // at a random sample: the follower still ends on the leader's grid.
        for seed in 1..=50u64 {
            let clocks = Box::new(Clocks::new());
            let (mut l, mut f) = (Inst::new(&clocks, 1), Inst::new(&clocks, 2));
            let mut rng = Lcg(seed);
            let n = 1024;
            let mut at = 0;
            for _ in 0..=(rng.next() % 40) {
                l.call(&clocks, at, n, None);
                at += n;
            }
            for k in 0..450 {
                let leader_first = rng.next().is_multiple_of(2);
                // The last 50 blocks aren't split, so the check below
                // reads the grid the splits left, not one mid-split.
                let split = k < 400 && rng.next().is_multiple_of(10);
                let first = 32 + rng.next() % (n - 64);
                if leader_first {
                    l.call(&clocks, at, n, None);
                }
                if split {
                    f.split_call(&clocks, at, n, first);
                } else {
                    f.call(&clocks, at, n, None);
                }
                if !leader_first {
                    l.call(&clocks, at, n, None);
                }
                at += n;
            }
            assert_eq!(f.lag_behind(&l), Some(0), "seed {seed}");
        }
    }

    #[test]
    fn varying_block_sizes_do_not_move_the_grid() {
        // A host that varies its block size from call to call (eight
        // sizes, 64 to 1024 here): run before the leader, a follower holds the lateness it
        // locked with (it can only shrink, when a shorter block keeps
        // reading ahead of it); run after, it stays on the leader's grid;
        // in a varying order it ends on it.
        for (order, seeds) in [
            ("follower first", 0u64),
            ("leader first", 1),
            ("varying", 2),
        ] {
            for seed in 1..=20u64 {
                let clocks = Box::new(Clocks::new());
                let (mut l, mut f) = (Inst::new(&clocks, 1), Inst::new(&clocks, 2));
                let mut rng = Lcg(seed * 3 + seeds);
                let mut at = 0;
                // The leader was inserted first (an odd count, so the
                // follower's own count is out of phase with it).
                for _ in 0..(5 + seed) {
                    l.call(&clocks, at, 333, None);
                    at += 333;
                }
                let (mut rephases, mut last_offset, mut last_lag) = (0, None, None);
                for k in 0..2000 {
                    // Hosts that vary the size reuse a handful of them.
                    let n = [64, 128, 192, 256, 384, 512, 768, 1024][(rng.next() % 8) as usize];
                    let leader_first = match order {
                        "follower first" => false,
                        "leader first" => true,
                        _ => rng.next().is_multiple_of(2),
                    };
                    if leader_first {
                        l.call(&clocks, at, n, None);
                        f.call(&clocks, at, n, None);
                    } else {
                        f.call(&clocks, at, n, None);
                        l.call(&clocks, at, n, None);
                    }
                    at += n;
                    if k < 20 {
                        continue;
                    }
                    if last_offset.is_some_and(|o| o != f.clock.offset) {
                        rephases += 1;
                    }
                    last_offset = Some(f.clock.offset);
                    if let Some(lag) = f.lag_behind(&l) {
                        assert!((0..=1024).contains(&lag), "{order}, seed {seed}: lag {lag}");
                        if order == "follower first" {
                            assert!(
                                last_lag.is_none_or(|last| lag <= last),
                                "{order}, seed {seed}: lag grew to {lag}"
                            );
                        }
                        last_lag = Some(lag);
                    }
                }
                assert_eq!(clocks.leader(), l.id);
                assert!(rephases <= 5, "{order}, seed {seed}: {rephases} re-phases");
                if order != "follower first" {
                    assert_eq!(f.lag_behind(&l), Some(0), "{order}, seed {seed}");
                }
            }
        }
    }

    #[test]
    fn a_new_leader_is_locked_onto_afresh() {
        // Upstream, leader and downstream, processed in that order. The
        // upstream instance is a block late; downstream is on the leader's
        // grid. The leader is deleted, upstream takes over, and downstream
        // (now run after its leader) lines up with it exactly, as a fresh
        // instance there would, instead of staying a block early.
        let clocks = Box::new(Clocks::new());
        let mut l = Inst::new(&clocks, 1);
        let n = 512;
        let mut at = 0;
        for _ in 0..7 {
            l.call(&clocks, at, n, None);
            at += n;
        }
        let (mut up, mut down) = (Inst::new(&clocks, 2), Inst::new(&clocks, 3));
        for _ in 0..50 {
            up.call(&clocks, at, n, None);
            l.call(&clocks, at, n, None);
            down.call(&clocks, at, n, None);
            at += n;
        }
        assert_eq!(up.lag_behind(&l), Some(512));
        assert_eq!(down.lag_behind(&l), Some(0));
        clocks.release(l.id);
        let mut fresh = Inst::new(&clocks, 4);
        for _ in 0..50 {
            up.call(&clocks, at, n, None);
            down.call(&clocks, at, n, None);
            fresh.call(&clocks, at, n, None);
            at += n;
        }
        assert_eq!(clocks.leader(), up.id);
        assert_eq!(down.lag_behind(&up), Some(0));
        assert_eq!(fresh.lag_behind(&up), Some(0));
    }

    #[test]
    fn the_lead_passes_on_when_the_leader_stops() {
        let clocks = Box::new(Clocks::new());
        let mut l = Inst::new(&clocks, 1);
        let (mut a, mut b) = (Inst::new(&clocks, 2), Inst::new(&clocks, 3));
        let n = 128;
        let mut at = 0;
        for _ in 0..50 {
            l.call(&clocks, at, n, None);
            a.call(&clocks, at, n, None);
            b.call(&clocks, at, n, None);
            at += n;
        }
        assert_eq!(b.lag_behind(&a), Some(0));
        // The leader's track goes idle: it stops being called. One of the
        // followers takes over after the stall; the other follows it.
        for _ in 0..(LEADER_STALL_SAMPLES / n + 50) {
            a.call(&clocks, at, n, None);
            b.call(&clocks, at, n, None);
            at += n;
        }
        assert_ne!(clocks.leader(), 1, "the stall never handed over the lead");
        let after = b.lag_behind(&a).unwrap();
        assert!(
            after.abs() <= n.cast_signed(),
            "followers {after} apart after the handoff"
        );
        // The old leader comes back as a follower and rejoins the grid.
        for _ in 0..20 {
            a.call(&clocks, at, n, None);
            b.call(&clocks, at, n, None);
            l.call(&clocks, at, n, None);
            at += n;
        }
        assert!(l.lag_behind(&a).unwrap().abs() <= n.cast_signed());
    }

    #[test]
    fn a_stopped_source_leaves_the_grid_alone() {
        let mut follower = HopClock::default();
        follower.follow(Followed::Clock(5_000), 64);
        let offset = follower.offset;
        for _ in 0..50 {
            // Same clock every call: the source isn't processing.
            follower.follow(Followed::Clock(5_000), 64);
            follower.pos += 64;
        }
        assert_eq!(follower.offset, offset);
        assert_eq!(follower.stalled, 50 * 64);
    }

    #[test]
    fn a_timeline_that_never_moves_is_not_trusted() {
        // A host reporting `playing` with a fixed position: the grid falls
        // back to the leader instead of re-tagging the same samples.
        let clocks = Box::new(Clocks::new());
        let (mut l, mut f) = (Inst::new(&clocks, 1), Inst::new(&clocks, 2));
        let n = 512;
        let mut at = 0;
        for _ in 0..100 {
            l.call(&clocks, at, n, Some(0));
            f.call(&clocks, at, n, Some(0));
            at += n;
        }
        // About one hop per four 512-sample blocks, not one per block.
        let hops = f.hops.len() as u64;
        assert!(hops <= 100 * n / HOP_SIZE + 2, "{hops} hops");
        assert_eq!(f.lag_behind(&l), Some(0));
    }
}
