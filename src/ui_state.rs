use std::collections::VecDeque;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use truce::core::custom_state::State as StateTrait;
use truce::prelude::PluginContext;

use crate::TruceAnalyzerParams;
use crate::core::{DB_FLOOR, SpectrumData};
use crate::registry::{self, InstanceId};
use crate::shmem::{self, SpectrumSource};

// ---------------------------------------------------------------------------
// View mode
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Both = 0,
    Normal = 1,
    Diff = 2,
}

impl ViewMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Normal,
            2 => Self::Diff,
            _ => Self::Both,
        }
    }
}

// ---------------------------------------------------------------------------
// Tagged frame history
// ---------------------------------------------------------------------------

/// Tagged frames kept per side for pairing. Two aligned instances close
/// the same hop at about the same time, but the GUI polls each one on
/// its own schedule, and an instance the host runs before the leader
/// while stopped closes each hop up to a host block late, so the newest
/// frames of the two often hold different hops. Eight hops (~370 ms at
/// 44.1 kHz) covers blocks far larger than any host uses.
const HISTORY: usize = 8;

/// Local frames that may arrive without pairing, while the source is
/// delivering frames too, before the diff falls back to comparing the
/// latest frames (~0.37 s at 44.1 kHz): a source in the same process that
/// isn't on this grid (an instance from a build without hop alignment, or
/// one whose clock slot was taken), so the diff keeps moving instead of
/// freezing. Counted in frames rather than repaints, which come at
/// whatever rate the editor is redrawn. Twice the history: by then no
/// frame either side still holds can pair.
const UNPAIRED_FRAMES: u64 = 2 * HISTORY as u64;

struct Frame {
    /// Arrival order within its history, to tell new frames from ones
    /// already diffed even when a hop tag repeats (a looping transport).
    serial: u64,
    tag: u32,
    bins: Vec<f32>,
}

/// The last few whole, tagged frames read from one spectrum.
#[derive(Default)]
struct FrameHistory {
    frames: VecDeque<Frame>,
    serial: u64,
}

impl FrameHistory {
    /// Keep a copy of `bins` as hop `tag` (0, untagged or torn, is not
    /// kept).
    fn push(&mut self, tag: u32, bins: &[f32]) {
        if tag == 0 {
            return;
        }
        self.serial += 1;
        let mut reuse = if self.frames.len() >= HISTORY {
            self.frames.pop_front().map(|f| f.bins)
        } else {
            None
        }
        .unwrap_or_default();
        reuse.clear();
        reuse.extend_from_slice(bins);
        self.frames.push_back(Frame {
            serial: self.serial,
            tag,
            bins: reuse,
        });
    }

    /// The serial of the newest frame (0 when none).
    fn latest(&self) -> u64 {
        self.serial
    }

    /// The newest frame of hop `tag`.
    fn find(&self, tag: u32) -> Option<&Frame> {
        self.frames.iter().rev().find(|f| f.tag == tag)
    }
}

// ---------------------------------------------------------------------------
// Remote spectrum cache
// ---------------------------------------------------------------------------

pub struct RemoteCache {
    pub id: InstanceId,
    pub spectrum: Arc<dyn SpectrumSource>,
    pub bins: Vec<f32>,
    pub last_version: u32,
    /// Hop tag of `bins`; see [`SpectrumSource::read_frame`]. `None` for a
    /// source that doesn't tag its frames (another process).
    frame: Option<u32>,
    history: FrameHistory,
    pub diff_bins: Vec<f32>,
    diff_local_version: u32,
    diff_remote_version: u32,
    /// Serials of the local and remote frames last diffed.
    diff_local_serial: u64,
    diff_remote_serial: u64,
    /// Serials of the newest local and remote frames when a hop last
    /// paired (or the source was selected), to count frames since.
    paired_local_serial: u64,
    paired_remote_serial: u64,
}

impl RemoteCache {
    /// Whether the diff compares the latest frames instead of frames of
    /// the same hop: for a source in another process (untagged), or one
    /// whose hops haven't met ours for [`UNPAIRED_FRAMES`].
    fn unpaired(&self, local: &FrameHistory) -> bool {
        self.frame.is_none()
            || (local.latest() - self.paired_local_serial >= UNPAIRED_FRAMES
                && self.history.latest() > self.paired_remote_serial)
    }
}

/// `out[i] = a[i] - b[i]` over the bins all three have.
fn subtract(out: &mut [f32], a: &[f32], b: &[f32]) {
    for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
        *o = a - b;
    }
}

// ---------------------------------------------------------------------------
// Persistent state — serialized as JSON to keep wire-format simple and
// stable across truce upgrades. truce v0.36.1's `#[derive(State)]` macro
// still emits a `usize + u32` mismatch in the generated deserializer,
// so we hand-roll the StateTrait impl.
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct PersistentState {
    pub instance_name: String,
    pub selected_remote_names: Vec<String>,
    pub view_mode: u8,
}

impl StateTrait for PersistentState {
    fn serialize_into(&self, buf: &mut Vec<u8>) {
        buf.clear();
        let _ = serde_json::to_writer(&mut *buf, self);
    }

    fn deserialize(data: &[u8]) -> Option<Self> {
        serde_json::from_slice(data).ok()
    }
}

// ---------------------------------------------------------------------------
// UiState — all mutable GUI state
// ---------------------------------------------------------------------------

pub struct UiState {
    // Local spectrum
    pub spectrum: Arc<SpectrumData>,
    pub bins_a: Vec<f32>,
    pub bins_b: Vec<f32>,
    pub last_version: u32,
    /// The local frames, by hop, for pairing with remote ones.
    local_history: FrameHistory,

    // Remote sources
    pub selected_ids: Vec<InstanceId>,
    pub remotes: Vec<RemoteCache>,

    // View
    pub view_mode: ViewMode,

    // Instance identity
    pub instance_id: InstanceId,
    pub instance_name: String,
    pub editing_name: bool,
}

impl UiState {
    pub fn new(spectrum: Arc<SpectrumData>, instance_id: InstanceId) -> Self {
        let num_bins = spectrum.num_bins();
        let instance_name = registry::name_of(instance_id).unwrap_or_default();

        Self {
            spectrum,
            bins_a: vec![DB_FLOOR; num_bins],
            bins_b: vec![DB_FLOOR; num_bins],
            last_version: 0,
            local_history: FrameHistory::default(),
            selected_ids: Vec::new(),
            remotes: Vec::new(),
            view_mode: ViewMode::Both,
            instance_id,
            instance_name,
            editing_name: false,
        }
    }

    /// Apply state from the plugin (called on open and on `state_changed`).
    pub fn apply_state(&mut self, state: &PluginContext<TruceAnalyzerParams>) {
        let data = state.get_state();
        if data.is_empty() {
            return;
        }
        let Some(ps) = <PersistentState as StateTrait>::deserialize(&data) else {
            return;
        };
        if !ps.instance_name.is_empty() && !self.editing_name {
            self.instance_name = ps.instance_name;
        }
        self.view_mode = ViewMode::from_u8(ps.view_mode);
        self.selected_ids = ps
            .selected_remote_names
            .iter()
            .filter_map(|name| registry::find_by_name(name))
            .collect();
        self.spectrum.set_has_remotes(!self.selected_ids.is_empty());
    }

    /// Write current UI state back to the plugin.
    pub fn sync_to_plugin(&self, state: &PluginContext<TruceAnalyzerParams>) {
        self.spectrum.set_has_remotes(!self.selected_ids.is_empty());
        let ps = PersistentState {
            instance_name: self.instance_name.clone(),
            selected_remote_names: self
                .selected_ids
                .iter()
                .filter_map(|id| registry::name_of(*id))
                .collect(),
            view_mode: self.view_mode as u8,
        };
        state.set_state(StateTrait::serialize(&ps));
    }

    /// Read local spectrum if version changed.
    pub fn update_local(&mut self) {
        let version = self.spectrum.version();
        if version != self.last_version {
            self.last_version = version;
            let tag = self.spectrum.read_frame(&mut self.bins_a);
            self.local_history.push(tag, &self.bins_a);
            if self.spectrum.is_both() {
                self.spectrum.read_all_b(&mut self.bins_b);
            }
        }
    }

    /// Refresh remote caches.
    pub fn update_remotes(&mut self) {
        self.remotes.retain(|r| self.selected_ids.contains(&r.id));

        for &id in &self.selected_ids {
            if self.remotes.iter().any(|r| r.id == id) {
                continue;
            }
            let source: Option<Arc<dyn SpectrumSource>> = registry::get(id)
                .map(|s| s as Arc<dyn SpectrumSource>)
                .or_else(|| {
                    shmem::open_shared_spectrum(id.0).map(|s| s as Arc<dyn SpectrumSource>)
                });
            if let Some(spectrum) = source {
                let num_bins = spectrum.num_bins();
                self.remotes.push(RemoteCache {
                    id,
                    spectrum,
                    bins: vec![DB_FLOOR; num_bins],
                    last_version: 0,
                    frame: None,
                    history: FrameHistory::default(),
                    diff_bins: vec![0.0; num_bins],
                    diff_local_version: 0,
                    diff_remote_version: 0,
                    diff_local_serial: 0,
                    diff_remote_serial: 0,
                    paired_local_serial: self.local_history.latest(),
                    paired_remote_serial: 0,
                });
            }
        }

        for remote in &mut self.remotes {
            let v = remote.spectrum.version();
            if v != remote.last_version {
                remote.last_version = v;
                remote.frame = remote.spectrum.read_frame(&mut remote.bins);
                if let Some(tag) = remote.frame {
                    remote.history.push(tag, &remote.bins);
                }
            }
        }
    }

    /// Recompute diffs for all remotes. Instances in this process share
    /// one hop grid (see `crate::clock`), so the diff compares frames of
    /// the same hop: the newest hop both sides have, from the last few
    /// frames of each. A source in another process runs on its own grid
    /// and is compared whenever both sides have a new frame, as is one in
    /// this process whose hops never meet ours.
    pub fn update_diff(&mut self) {
        let local_v = self.last_version;
        let local = &self.local_history;
        for remote in &mut self.remotes {
            if remote.frame.is_some() {
                let pair = local
                    .frames
                    .iter()
                    .rev()
                    .take_while(|l| l.serial > remote.diff_local_serial)
                    .find_map(|l| remote.history.find(l.tag).map(|r| (l, r)));
                if let Some((l, r)) = pair {
                    remote.diff_local_serial = l.serial;
                    remote.diff_remote_serial = r.serial;
                    remote.paired_local_serial = local.latest();
                    remote.paired_remote_serial = remote.history.latest();
                    subtract(&mut remote.diff_bins, &l.bins, &r.bins);
                    continue;
                }
            }
            if remote.unpaired(local)
                && local_v > remote.diff_local_version
                && remote.last_version > remote.diff_remote_version
            {
                subtract(&mut remote.diff_bins, &self.bins_a, &remote.bins);
                remote.diff_local_version = local_v;
                remote.diff_remote_version = remote.last_version;
                remote.diff_local_serial = local.latest();
                remote.diff_remote_serial = remote.history.latest();
            }
        }
    }

    /// Toggle a remote source on/off.
    pub fn toggle_source(&mut self, id: InstanceId, state: &PluginContext<TruceAnalyzerParams>) {
        if let Some(pos) = self.selected_ids.iter().position(|&x| x == id) {
            self.selected_ids.remove(pos);
        } else {
            self.selected_ids.push(id);
        }
        self.sync_to_plugin(state);
    }

    /// Change view mode.
    pub fn set_view_mode(&mut self, mode: ViewMode, state: &PluginContext<TruceAnalyzerParams>) {
        self.view_mode = mode;
        self.sync_to_plugin(state);
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "the diffs compared are differences of small whole numbers of dB, exact in f32"
)]
mod tests {
    use super::*;
    use crate::core::cqt_center_frequencies;

    /// A local analyzer with one selected source, both in this process.
    struct Pair {
        ui: UiState,
        local: Arc<SpectrumData>,
        remote: Arc<SpectrumData>,
        ids: [InstanceId; 2],
    }

    impl Pair {
        fn new() -> Self {
            let local = Arc::new(SpectrumData::new(cqt_center_frequencies()));
            let remote = Arc::new(SpectrumData::new(cqt_center_frequencies()));
            let local_id = registry::register(None, local.clone());
            let remote_id = registry::register(None, remote.clone());
            let mut ui = UiState::new(local.clone(), local_id);
            ui.selected_ids.push(remote_id);
            Pair {
                ui,
                local,
                remote,
                ids: [local_id, remote_id],
            }
        }

        fn poll(&mut self) {
            self.ui.update_local();
            self.ui.update_remotes();
            self.ui.update_diff();
        }

        /// The diff, which these tests keep flat.
        fn diff(&self) -> f32 {
            let d = &self.ui.remotes[0].diff_bins;
            assert!(
                d.iter().all(|v| v.to_bits() == d[0].to_bits()),
                "a diff mixing two frames"
            );
            d[0]
        }
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            for id in self.ids {
                registry::deregister(id);
            }
        }
    }

    fn write(spectrum: &SpectrumData, db: f32, tag: u32) {
        spectrum.write_frame(&vec![db; spectrum.num_bins()], tag);
        spectrum.bump_version();
    }

    #[test]
    fn pairs_the_newest_common_hop_when_one_side_lags() {
        // Each frame's level is its hop, the source 3 dB under: a diff of
        // the same hop reads 3, any other pairing doesn't. The newest
        // frames never hold the same hop, which froze the diff before.
        for lag in [-3i16, -1, 1, 3] {
            let mut p = Pair::new();
            for t in 10..60i16 {
                let (l, r) = if lag > 0 { (t, t - lag) } else { (t + lag, t) };
                write(&p.local, f32::from(l), u32::try_from(l).unwrap());
                write(&p.remote, f32::from(r) - 3.0, u32::try_from(r).unwrap());
                p.poll();
                if t > 10 + lag.abs() {
                    assert_eq!(p.diff(), 3.0, "lag {lag}, hop {t}");
                }
            }
        }
    }

    #[test]
    fn pairs_a_hop_the_source_delivers_after_ours() {
        // Polled between the two writes of the same hop.
        let mut p = Pair::new();
        write(&p.local, -10.0, 7);
        p.poll();
        assert_eq!(p.diff(), 0.0, "nothing to pair yet");
        write(&p.remote, -16.0, 7);
        p.poll();
        assert_eq!(p.diff(), 6.0);
    }

    #[test]
    fn falls_back_to_the_latest_frames_when_hops_never_meet() {
        // A source in this process that isn't on our grid. The editor
        // repaints at its own rate (here three polls per frame, the
        // first between the two writes): the fallback counts frames.
        let mut p = Pair::new();
        let mut frames = 0;
        for t in 1..=u32::try_from(UNPAIRED_FRAMES).unwrap() + 4 {
            write(&p.local, -10.0, t);
            p.poll();
            write(&p.remote, -14.0, t + 1000);
            p.poll();
            p.poll();
            frames += 1;
            if frames < UNPAIRED_FRAMES {
                assert_eq!(p.diff(), 0.0, "fell back after {frames} frames");
            }
        }
        assert_eq!(p.diff(), 4.0, "the diff froze");
        // Once the hops meet again the diff pairs them.
        write(&p.local, -10.0, 5000);
        write(&p.remote, -11.0, 5000);
        p.poll();
        assert_eq!(p.diff(), 1.0);
        assert!(!p.ui.remotes[0].unpaired(&p.ui.local_history));
    }

    #[test]
    fn repaints_alone_do_not_bring_the_fallback_on() {
        let mut p = Pair::new();
        for t in 1..=4 {
            write(&p.local, -10.0, t);
            write(&p.remote, -14.0, t + 1000);
            for _ in 0..100 {
                p.poll();
            }
        }
        assert_eq!(p.diff(), 0.0);
    }

    #[test]
    fn a_source_selected_late_starts_counting_from_then() {
        // The local history is already full of frames when the source is
        // selected: they don't count as unpaired.
        let mut p = Pair::new();
        p.ui.selected_ids.clear();
        for t in 1..=40 {
            write(&p.local, -10.0, t);
            p.poll();
        }
        p.ui.selected_ids.push(p.ids[1]);
        write(&p.remote, -14.0, 5000);
        p.poll();
        assert_eq!(p.diff(), 0.0, "fell back on selection");
        write(&p.local, -10.0, 41);
        write(&p.remote, -12.0, 41);
        p.poll();
        assert_eq!(p.diff(), 2.0);
    }

    #[test]
    fn a_torn_frame_is_not_paired() {
        let mut p = Pair::new();
        write(&p.local, -10.0, 7);
        // The source is mid-write when the GUI reads it.
        p.remote.begin_frame_for_test();
        for q in 0..p.remote.num_bins() {
            p.remote.write_bin(q, -12.0);
        }
        p.remote.bump_version();
        p.poll();
        assert_eq!(p.ui.remotes[0].frame, Some(0));
        assert_eq!(p.diff(), 0.0);
        p.remote.end_frame_for_test(7);
        p.remote.bump_version();
        p.poll();
        assert_eq!(p.diff(), 2.0);
    }
}
