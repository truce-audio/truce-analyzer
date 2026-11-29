mod clock;
mod core;
mod registry;
mod shmem;
mod ui_state;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

// Mode 2: audio buffer stays at the host's `f32` wire format but
// `param.read()` returns `f64` for stable intermediate gain math.
// The analyzer narrows once at the buffer-write site (`.to_f32()`).
use truce::prelude64m::*;
use truce_core::cast::{discrete_norm, len_u32};
use truce_egui::EguiEditor;

use crate::clock::{CLOCKS, HopClock};
use crate::core::{
    AnalyzerCore, DB_FLOOR, DB_GRID, FREQ_GRID, FREQ_MAX, FREQ_MIN, MODE_BOTH, MODE_DIFF,
    MODE_LEFT, MODE_RIGHT, MODE_SUM, SpectrumData, cqt_center_frequencies, db_to_y, format_freq,
    freq_to_x, hop_tag_from_sample, hop_tag_to_sample, x_to_freq,
};
use crate::registry::InstanceId;
use crate::shmem::{FileRegistry, SharedMemoryWriter};
use crate::ui_state::{PersistentState, UiState, ViewMode};

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

#[derive(ParamEnum)]
pub enum ChannelMode {
    Sum,
    Both,
    Left,
    Right,
    Diff,
}

impl ChannelMode {
    fn as_mode_u8(self) -> u8 {
        match self {
            Self::Left => MODE_LEFT,
            Self::Right => MODE_RIGHT,
            Self::Sum => MODE_SUM,
            Self::Diff => MODE_DIFF,
            Self::Both => MODE_BOTH,
        }
    }
}

/// Plugin-owned state the receiverless `editor(params)` needs but that
/// isn't a parameter: the live spectrum the worker writes and this
/// instance's registry id. The analyzer's `init` fills it (see the
/// `#[skip]` field on the params below).
struct EditorBridge {
    spectrum: Arc<SpectrumData>,
    instance_id: InstanceId,
}

/// Neither parameter is chunked: truce would otherwise split a host block
/// at every automation point, and a call that is only part of a host block
/// can't tell where in the block it sits, which the stopped-transport hop
/// grid needs (see `crate::clock`). Gain is smoothed anyway, and the
/// channel mode only matters per analysis frame.
#[derive(Params)]
pub struct TruceAnalyzerParams {
    #[param(
        name = "Gain",
        range = "linear(-60, 6)",
        unit = "dB",
        smooth = "exp(5)",
        chunk = false
    )]
    pub gain: FloatParam,

    #[param(name = "Channel", chunk = false)]
    pub channel: EnumParam<ChannelMode>,

    /// Shared editor bridge. `#[skip]` = not a parameter: the plugin
    /// populates it in `new()` so the receiverless `editor(params)` can
    /// reach the spectrum + instance id through the shared `Arc<Params>`.
    #[skip]
    editor_bridge: Arc<OnceLock<EditorBridge>>,

    /// The audio->worker tap + the CQT worker state, shared so the
    /// receiverless `run_task(task, &params)` reaches them. A `#[skip]`
    /// field (not a parameter); its `Default` builds the tap, registers
    /// the instance, and creates the shared-memory mirror.
    #[skip]
    pub worker: Arc<AnalyzerShared>,
}

/// Sample-rate reset signal to the analysis thread. `reset` writes the
/// new rate and bumps `version`; the worker calls `AnalyzerCore::reset`
/// the next time it sees a version it hasn't applied. The core lives in
/// the worker thread, so this atomic hand-off is how the audio side
/// reaches it without a lock.
#[derive(Default)]
struct AnalyzerReset {
    sample_rate_bits: AtomicU32,
    version: AtomicU32,
}

/// Interleaved-stereo tap plus the dedicated analysis thread, shared
/// between the audio thread (`push_frames` in `process`) and the worker
/// (which drains the tap and runs the CQT). Lives on the params as a
/// `#[skip]` field so `process` reaches it through `&params` - the same
/// shared-`Arc` mechanism as the editor bridge above.
pub struct AnalyzerShared {
    tap: Arc<AudioTap<f32>>,
    reset: Arc<AnalyzerReset>,
    /// The dedicated consumer thread; owns the `AnalyzerCore` and joins on
    /// drop. Kept alive by this field, not read directly.
    _worker: StreamWorker,
    /// A clone of the spectrum the core writes, handed to `editor(params)`.
    spectrum: Arc<SpectrumData>,
    instance_id: InstanceId,
}

/// Tap ring capacity, in frames (left, right and hop tag each). 32768
/// frames is ~170 ms at 192 kHz and >700 ms at 44.1 kHz - more than any
/// realistic scheduling gap for the analysis thread, with drop-on-full as
/// the safety net if it stalls.
const TAP_CAPACITY_FRAMES: usize = 32 * 1024;

/// Tap frame layout: left, right, and the hop tag of that sample (0
/// unless it closes a hop; see [`crate::clock`]).
const TAP_CHANNELS: usize = 3;

impl Default for AnalyzerShared {
    fn default() -> Self {
        let freqs = cqt_center_frequencies();
        let spectrum = Arc::new(SpectrumData::new(freqs));
        let instance_id = registry::register(None, spectrum.clone());
        let instance_name = registry::name_of(instance_id).unwrap_or_default();
        CLOCKS.claim(instance_id.0);
        let mut core = AnalyzerCore::new(spectrum.clone());
        if let Some(shmem) =
            SharedMemoryWriter::create(instance_id.0, &instance_name, spectrum.num_bins())
        {
            core.set_shmem_writer(shmem);
        }
        let mut file_reg = FileRegistry::load();
        file_reg.add(instance_id.0, &instance_name);

        let tap = Arc::new(AudioTap::new(TAP_CAPACITY_FRAMES, TAP_CHANNELS));
        let reset = Arc::new(AnalyzerReset::default());
        let reset_worker = Arc::clone(&reset);
        let mut applied_version = 0;
        // The core is owned entirely by this thread: it is the only
        // reader/writer, so no lock. `push_frames` unparks it each block.
        let worker = tap.clone().spawn_worker("truce-analyzer", move |chunk| {
            let version = reset_worker.version.load(Ordering::Acquire);
            if version != applied_version {
                applied_version = version;
                let sr = f64::from(f32::from_bits(
                    reset_worker.sample_rate_bits.load(Ordering::Relaxed),
                ));
                if sr > 0.0 {
                    core.reset(sr);
                }
            }
            for &[left, right, hop] in chunk.as_chunks::<TAP_CHANNELS>().0 {
                core.process_frame(left, right, hop_tag_from_sample(hop));
            }
        });

        Self {
            tap,
            reset,
            _worker: worker,
            spectrum,
            instance_id,
        }
    }
}

impl Drop for AnalyzerShared {
    fn drop(&mut self) {
        registry::deregister(self.instance_id);
        CLOCKS.release(self.instance_id.0);
        let mut file_reg = FileRegistry::load();
        file_reg.remove(self.instance_id.0);
    }
}

use TruceAnalyzerParamsParamId as P;

// ---------------------------------------------------------------------------
// Plugin
// ---------------------------------------------------------------------------

/// Stateless descriptor - the analyzer's per-instance state lives on the
/// params (`AnalyzerShared`, the tap + CQT worker) and in the
/// shell-owned [`TruceAnalyzerDsp`] (the audio-thread scratch + persisted
/// UI state).
pub struct TruceAnalyzer;

pub struct TruceAnalyzerDsp {
    /// Scratch for one process block's worth of tap frames (left, right,
    /// hop tag), pre-sized in `reset()` so `AudioTap::push_frames` never
    /// allocates.
    scratch: Vec<f32>,
    /// Where this instance's hops fall; see [`HopClock`].
    clock: HopClock,
    /// This instance's registry id, copied from `params.worker` in
    /// `init`. `load_state` uses it to rename the registry entry.
    instance_id: InstanceId,
    state: PersistentState,
}

impl Default for TruceAnalyzerDsp {
    fn default() -> Self {
        // A placeholder id; `init` overwrites it with the registered id
        // from `params.worker`. The leaf trait only requires `Default`,
        // but the analyzer overrides `init`, which is what actually runs.
        Self {
            scratch: Vec::new(),
            clock: HopClock::default(),
            instance_id: InstanceId(0),
            state: PersistentState::default(),
        }
    }
}

impl PluginLogic for TruceAnalyzer {
    type Params = TruceAnalyzerParams;
    type DspState = TruceAnalyzerDsp;

    fn init(params: &Self::Params, _cx: &InitContext) -> Self::DspState {
        let shared = &params.worker;
        // Hand the spectrum + id to the shared params so the
        // receiverless `editor(params)` can build the GUI without `self`.
        let _ = params.editor_bridge.set(EditorBridge {
            spectrum: shared.spectrum.clone(),
            instance_id: shared.instance_id,
        });
        TruceAnalyzerDsp {
            scratch: Vec::new(),
            clock: HopClock::default(),
            instance_id: shared.instance_id,
            state: PersistentState {
                instance_name: registry::name_of(shared.instance_id).unwrap_or_default(),
                ..PersistentState::default()
            },
        }
    }

    fn reset(state: &mut Self::DspState, params: &Self::Params, config: &AudioConfig) {
        // The shell sets the params sample rate + snaps smoothers before
        // this runs, so we only handle plugin-owned DSP state here.
        //
        // Size the push scratch to one block of tap frames so the whole
        // block pushes into the tap in one `push_frames` call.
        let len = config.max_block_size * TAP_CHANNELS;
        if state.scratch.capacity() < len {
            state.scratch = Vec::with_capacity(len);
        }
        // Hand the new sample rate to the analysis thread; it resets the
        // CQT on its next drain (the core lives in that thread).
        let reset = &params.worker.reset;
        reset
            .sample_rate_bits
            .store(config.sample_rate.to_f32().to_bits(), Ordering::Relaxed);
        reset.version.fetch_add(1, Ordering::Release);
    }

    fn process(
        state: &mut Self::DspState,
        params: &Self::Params,
        buffer: &mut AudioBuffer,
        _events: &EventList,
        context: &mut ProcessContext,
    ) -> ProcessStatus {
        let channels = buffer.channels();
        if channels == 0 {
            return ProcessStatus::Normal;
        }
        let shared = &params.worker;
        // The consumer reads `mode()` itself; the audio thread only needs
        // to update the shared value in response to param / remote
        // changes.
        let mode = if shared.spectrum.has_remotes() {
            MODE_SUM
        } else {
            params.channel.value().as_mode_u8()
        };
        shared.spectrum.set_mode(mode);

        let num_samples = buffer.num_samples();
        // While the transport plays, the host timeline is the hop grid
        // every instance shares; stopped, they follow a leader.
        let transport = context.transport;
        let timeline = transport.playing.then_some(transport.position_samples);
        state
            .clock
            .sync(&CLOCKS, shared.instance_id.0, num_samples as u64, timeline);

        state.scratch.clear();
        for i in 0..num_samples {
            // `.read()` returns `f64` under `prelude64m` - the gain
            // multiply runs in `f64`, then narrows once when we write
            // back into the `f32` host buffer.
            let gain = db_to_linear(params.gain.read());

            let mut left = 0.0f32;
            let mut right = 0.0f32;
            for ch in 0..channels {
                let (inp, out) = buffer.io(ch);
                out[i] = (f64::from(inp[i]) * gain).to_f32();
                match ch {
                    0 => left = out[i],
                    1 => right = out[i],
                    _ => {}
                }
            }
            if channels < 2 {
                right = left;
            }

            // `scratch` was sized to one block of tap frames in reset, so
            // the push here never reallocates under normal host block
            // sizes. If a host exceeds the last-reset block size we flush
            // early (the tap's push is wait-free) rather than allocate.
            if state.scratch.len() + TAP_CHANNELS > state.scratch.capacity() {
                shared.tap.push_frames(&state.scratch);
                state.scratch.clear();
            }
            state.scratch.push(left);
            state.scratch.push(right);
            state.scratch.push(hop_tag_to_sample(state.clock.tick()));
        }
        if !state.scratch.is_empty() {
            // `push_frames` unparks the analysis thread, so a separate
            // wake is unnecessary.
            shared.tap.push_frames(&state.scratch);
        }
        CLOCKS.publish(shared.instance_id.0, state.clock.aligned());
        ProcessStatus::Normal
    }

    fn snapshot_into(state: &Self::DspState, buf: &mut Vec<u8>) -> bool {
        StateTrait::serialize_into(&state.state, buf);
        true
    }

    fn load_state(state: &mut Self::DspState, data: &[u8]) -> Result<(), StateLoadError> {
        match <PersistentState as StateTrait>::deserialize(data) {
            Some(ps) => {
                if !ps.instance_name.is_empty() {
                    registry::rename(state.instance_id, &ps.instance_name);
                }
                state.state = ps;
                Ok(())
            }
            None => Err(StateLoadError::Malformed("PersistentState")),
        }
    }

    fn editor(params: Arc<TruceAnalyzerParams>) -> Box<dyn truce_core::editor::Editor> {
        // The plugin's `new()` populated this before any editor can open.
        let bridge = params
            .editor_bridge
            .get()
            .expect("editor built before the plugin instance was constructed");
        let spectrum = bridge.spectrum.clone();
        let instance_id = bridge.instance_id;

        // iPhone-portrait hosts (AUM is the canonical one) hand the
        // plug-in a logical-pixel canvas in the ~375 pt band; the
        // desktop 800-wide editor would clip on the right with no
        // way for the host to scroll. Narrowing the iOS variant to
        // 400 wide keeps the spectrum legible inside AUM's
        // portrait mixer strip without affecting any other host.
        #[cfg(target_os = "ios")]
        let size = (400, 400);
        #[cfg(not(target_os = "ios"))]
        let size = (800, 400);

        EguiEditor::with_ui(
            params.clone(),
            size,
            AnalyzerEditorUi {
                ui: UiState::new(spectrum, instance_id),
            },
        )
        .with_visuals(truce_egui::theme::dark())
        .with_font(truce_gui::font::JETBRAINS_MONO)
        // Floor at 500x250 so the dB axis labels and kHz markers
        // stay legible; ceiling lets a 4K display open the
        // spectrum edge-to-edge. `EguiRenderer::resize` clamps
        // the physical extent against the adapter-reported
        // `max_texture_dimension_2d`, so even if the host pushes
        // past the GPU limit we land at the highest supported
        // size instead of panicking inside `surface.configure`.
        .resizable(true)
        .min_size((500, 250))
        .max_size((3840, 2160))
        .into_editor()
    }
}

// ---------------------------------------------------------------------------
// EditorUi impl — bridges UiState with truce's state lifecycle
// ---------------------------------------------------------------------------

struct AnalyzerEditorUi {
    ui: UiState,
}

impl truce_egui::EditorUi<TruceAnalyzerParams> for AnalyzerEditorUi {
    fn ui(&mut self, ui: &mut egui::Ui, state: &PluginContext<TruceAnalyzerParams>) {
        self.ui.update_local();
        self.ui.update_remotes();
        self.ui.update_diff();
        analyzer_ui(ui, state, &mut self.ui);
    }

    fn opened(&mut self, state: &PluginContext<TruceAnalyzerParams>) {
        self.ui.apply_state(state);
    }

    fn state_changed(&mut self, state: &PluginContext<TruceAnalyzerParams>) {
        self.ui.apply_state(state);
    }
}

truce::plugin! {
    logic: TruceAnalyzer,
    params: TruceAnalyzerParams,
}

truce::enable_rt_paranoid!();

// ---------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------

const LEFT_MARGIN: f32 = 45.0;
const TOP_MARGIN: f32 = 10.0;
const RIGHT_MARGIN: f32 = 10.0;
const BOTTOM_MARGIN: f32 = 20.0;

use truce_egui::theme;

const GRID_COLOR: egui::Color32 = egui::Color32::from_rgb(42, 42, 74);
const STROKE_L: egui::Color32 = egui::Color32::from_rgb(106, 176, 255);
const FILL_L: egui::Color32 = egui::Color32::from_rgba_premultiplied(30, 58, 87, 50);
const STROKE_R: egui::Color32 = egui::Color32::from_rgb(255, 140, 90);
const FILL_R: egui::Color32 = egui::Color32::from_rgba_premultiplied(87, 45, 25, 50);
#[allow(dead_code)]
const STROKE_GHOST: egui::Color32 = egui::Color32::from_rgba_premultiplied(180, 180, 180, 120);
#[allow(dead_code)]
const FILL_GHOST: egui::Color32 = egui::Color32::from_rgba_premultiplied(100, 100, 100, 25);
const STROKE_DIFF_POS: egui::Color32 = egui::Color32::from_rgb(230, 80, 80);
const FILL_DIFF_POS: egui::Color32 = egui::Color32::from_rgba_premultiplied(90, 30, 30, 50);
const STROKE_DIFF_NEG: egui::Color32 = egui::Color32::from_rgb(80, 200, 120);
const FILL_DIFF_NEG: egui::Color32 = egui::Color32::from_rgba_premultiplied(30, 80, 45, 50);

const GHOST_PALETTE: &[(egui::Color32, egui::Color32)] = &[
    (
        egui::Color32::from_rgba_premultiplied(180, 180, 180, 120),
        egui::Color32::from_rgba_premultiplied(100, 100, 100, 25),
    ),
    (
        egui::Color32::from_rgba_premultiplied(255, 200, 100, 120),
        egui::Color32::from_rgba_premultiplied(100, 80, 30, 25),
    ),
    (
        egui::Color32::from_rgba_premultiplied(150, 255, 150, 120),
        egui::Color32::from_rgba_premultiplied(40, 90, 40, 25),
    ),
    (
        egui::Color32::from_rgba_premultiplied(200, 150, 255, 120),
        egui::Color32::from_rgba_premultiplied(70, 50, 100, 25),
    ),
];

fn analyzer_ui(
    ui: &mut egui::Ui,
    state: &PluginContext<TruceAnalyzerParams>,
    ui_state: &mut UiState,
) {
    draw_header(ui, state, ui_state);
    draw_central(ui, ui_state);
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(33));
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

#[allow(
    clippy::too_many_lines,
    reason = "header is a single visual concern; splitting fragments the egui layout flow"
)]
fn draw_header(
    ui: &mut egui::Ui,
    state: &PluginContext<TruceAnalyzerParams>,
    ui_state: &mut UiState,
) {
    egui::Panel::top("header")
        .exact_size(30.0)
        .frame(egui::Frame::NONE.fill(theme::HEADER_BG))
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.add_space(10.0);

                // Editable instance name (no fixed product-name
                // prefix — the host already shows the plug-in name
                // in its track header, so duplicating it here just
                // burns horizontal space on iPhone-portrait layouts
                // where the editor is already width-constrained).
                if ui_state.editing_name {
                    // `text_edit_singleline` defaults to expanding
                    // the full remaining horizontal space, which on
                    // the narrowed iOS editor (~400 pt) means the
                    // edit field draws over the right-aligned
                    // Channel / View dropdowns rendered later in
                    // the same horizontal row. Cap the width on iOS
                    // so the field reserves space for them; desktop
                    // keeps the auto-expanding behaviour because the
                    // 800 pt editor has room for both.
                    let edit = egui::TextEdit::singleline(&mut ui_state.instance_name);
                    #[cfg(target_os = "ios")]
                    let edit = edit.desired_width(110.0);
                    let resp = ui.add(edit);
                    if resp.lost_focus() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        ui_state.editing_name = false;
                        registry::rename(ui_state.instance_id, &ui_state.instance_name);
                        ui_state.sync_to_plugin(state);
                    }
                } else {
                    let label = ui.label(
                        egui::RichText::new(&ui_state.instance_name)
                            .size(14.0)
                            .color(theme::PRIMARY)
                            .strong(),
                    );
                    if label.double_clicked() {
                        ui_state.editing_name = true;
                    }
                }

                // Right-aligned controls
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);

                    let dim = |s| egui::RichText::new(s).size(10.0).color(theme::TEXT_DIM);

                    let channel_id: u32 = P::Channel.into();

                    // Channel (hidden when comparison sources are selected)
                    if ui_state.selected_ids.is_empty() {
                        let current_ch = state.format_param(channel_id);
                        let ch_options = ["Sum", "Both", "Left", "Right", "Diff"];
                        egui::ComboBox::from_id_salt("channel_mode")
                            .selected_text(current_ch)
                            .width(55.0)
                            .show_ui(ui, |ui| {
                                for (i, &label) in ch_options.iter().enumerate() {
                                    let norm = discrete_norm(i, ch_options.len());
                                    let sel = (state.get_param(channel_id) - norm).abs() < 0.01;
                                    if ui.selectable_label(sel, label).clicked() {
                                        state.automate(channel_id, norm);
                                    }
                                }
                            });
                        ui.label(dim("Channel"));
                    }

                    // View (hidden when no remotes selected)
                    if !ui_state.selected_ids.is_empty() {
                        ui.add_space(4.0);
                        let view_label = match ui_state.view_mode {
                            ViewMode::Both => "Both",
                            ViewMode::Normal => "Normal",
                            ViewMode::Diff => "Diff",
                        };
                        egui::ComboBox::from_id_salt("view_mode")
                            .selected_text(view_label)
                            .width(60.0)
                            .show_ui(ui, |ui| {
                                for &(mode, label) in &[
                                    (ViewMode::Both, "Both"),
                                    (ViewMode::Normal, "Normal"),
                                    (ViewMode::Diff, "Diff"),
                                ] {
                                    if ui
                                        .selectable_label(ui_state.view_mode == mode, label)
                                        .clicked()
                                    {
                                        ui_state.set_view_mode(mode, state);
                                    }
                                }
                            });
                        ui.label(dim("View"));
                    }

                    ui.add_space(4.0);

                    // Source
                    let current_pid = std::process::id();
                    let mut all_instances = registry::list();
                    let file_reg = FileRegistry::load();
                    for entry in &file_reg.instances {
                        if entry.pid == current_pid {
                            continue;
                        }
                        let id = InstanceId(entry.id);
                        if !all_instances.iter().any(|(i, _)| *i == id) {
                            all_instances.push((id, entry.name.clone()));
                        }
                    }
                    let other_instances: Vec<_> = all_instances
                        .iter()
                        .filter(|(id, _)| *id != ui_state.instance_id)
                        .collect();

                    let source_label = if ui_state.selected_ids.is_empty() {
                        "Self".to_string()
                    } else if ui_state.selected_ids.len() == 1 {
                        registry::name_of(ui_state.selected_ids[0])
                            .unwrap_or_else(|| "?".to_string())
                    } else {
                        format!("{} sources", ui_state.selected_ids.len())
                    };

                    egui::ComboBox::from_id_salt("source_select")
                        .selected_text(&source_label)
                        .width(90.0)
                        .show_ui(ui, |ui| {
                            if other_instances.is_empty() {
                                ui.label(
                                    egui::RichText::new("No other instances")
                                        .color(theme::TEXT_DIM),
                                );
                            }
                            for (id, name) in &other_instances {
                                let checked = ui_state.selected_ids.contains(id);
                                if ui.selectable_label(checked, name).clicked() {
                                    ui_state.toggle_source(*id, state);
                                }
                            }
                        });
                    ui.label(dim("Source"));
                });
            });
        });
}

// ---------------------------------------------------------------------------
// Central panel
// ---------------------------------------------------------------------------

fn draw_central(ui: &mut egui::Ui, ui_state: &UiState) {
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(theme::BACKGROUND))
        .show(ui, |ui| {
            let (response, painter) =
                ui.allocate_painter(ui.available_size(), egui::Sense::hover());
            let rect = response.rect;

            let spec = egui::Rect::from_min_max(
                egui::pos2(rect.left() + LEFT_MARGIN, rect.top() + TOP_MARGIN),
                egui::pos2(rect.right() - RIGHT_MARGIN, rect.bottom() - BOTTOM_MARGIN),
            );

            let center_freqs = ui_state.spectrum.center_freqs_slice();

            draw_grid(&painter, spec);

            match ui_state.view_mode {
                ViewMode::Normal => {
                    for (idx, remote) in ui_state.remotes.iter().enumerate() {
                        let (stroke, fill) = GHOST_PALETTE[idx % GHOST_PALETTE.len()];
                        draw_spectrum(&painter, center_freqs, &remote.bins, spec, stroke, fill);
                    }
                    if ui_state.spectrum.is_both() {
                        draw_spectrum(
                            &painter,
                            center_freqs,
                            &ui_state.bins_b,
                            spec,
                            STROKE_R,
                            FILL_R,
                        );
                    }
                    draw_spectrum(
                        &painter,
                        center_freqs,
                        &ui_state.bins_a,
                        spec,
                        STROKE_L,
                        FILL_L,
                    );
                }
                ViewMode::Diff => {
                    if ui_state.remotes.is_empty() {
                        draw_spectrum(
                            &painter,
                            center_freqs,
                            &ui_state.bins_a,
                            spec,
                            STROKE_L,
                            FILL_L,
                        );
                    } else {
                        for remote in &ui_state.remotes {
                            draw_diff_spectrum(&painter, center_freqs, &remote.diff_bins, spec);
                        }
                    }
                }
                ViewMode::Both => {
                    for (idx, remote) in ui_state.remotes.iter().enumerate() {
                        let (stroke, fill) = GHOST_PALETTE[idx % GHOST_PALETTE.len()];
                        draw_spectrum(&painter, center_freqs, &remote.bins, spec, stroke, fill);
                    }
                    draw_spectrum(
                        &painter,
                        center_freqs,
                        &ui_state.bins_a,
                        spec,
                        STROKE_L,
                        FILL_L,
                    );
                    for remote in &ui_state.remotes {
                        draw_diff_spectrum(&painter, center_freqs, &remote.diff_bins, spec);
                    }
                }
            }

            draw_labels(&painter, spec);
            draw_legend(&painter, ui_state, spec);

            if let Some(pos) = response.hover_pos()
                && spec.contains(pos)
            {
                draw_hover(&painter, pos, ui_state, spec);
            }
        });
}

// ---------------------------------------------------------------------------
// Grid
// ---------------------------------------------------------------------------

fn draw_grid(painter: &egui::Painter, rect: egui::Rect) {
    let stroke = egui::Stroke::new(0.5_f32, GRID_COLOR);

    for &db in DB_GRID {
        let y = db_to_y(db, rect.top(), rect.height());
        painter.line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            stroke,
        );
    }

    for &freq in FREQ_GRID {
        let x = freq_to_x(freq, rect.left(), rect.width());
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            stroke,
        );
    }
}

// ---------------------------------------------------------------------------
// Spectrum curve (filled mesh + stroke)
// ---------------------------------------------------------------------------

#[allow(
    clippy::cast_possible_truncation,
    reason = "px is a screen-space x coordinate; rect width fits in i32"
)]
fn draw_spectrum(
    painter: &egui::Painter,
    center_freqs: &[f32],
    bins: &[f32],
    rect: egui::Rect,
    stroke_color: egui::Color32,
    fill_color: egui::Color32,
) {
    let mut curve_points: Vec<egui::Pos2> = Vec::with_capacity(bins.len());

    let mut last_px = -1i32;
    for (i, &db) in bins.iter().enumerate().take(center_freqs.len()) {
        let freq = center_freqs[i];
        if !(FREQ_MIN..=FREQ_MAX).contains(&freq) {
            continue;
        }
        let x = freq_to_x(freq, rect.left(), rect.width());
        let px = x as i32;
        if px == last_px {
            continue;
        }
        last_px = px;
        let y = db_to_y(db, rect.top(), rect.height());
        curve_points.push(egui::pos2(x, y));
    }

    if curve_points.len() < 2 {
        return;
    }

    let mut mesh = egui::Mesh::default();
    for (idx, &point) in curve_points.iter().enumerate() {
        mesh.colored_vertex(point, fill_color);
        mesh.colored_vertex(egui::pos2(point.x, rect.bottom()), fill_color);
        if idx > 0 {
            let i = len_u32(idx * 2);
            mesh.add_triangle(i - 2, i - 1, i);
            mesh.add_triangle(i - 1, i + 1, i);
        }
    }
    painter.add(egui::Shape::mesh(mesh));

    painter.add(egui::Shape::line(
        curve_points,
        egui::Stroke::new(1.5_f32, stroke_color),
    ));
}

// ---------------------------------------------------------------------------
// Diff spectrum
// ---------------------------------------------------------------------------

#[allow(
    clippy::cast_possible_truncation,
    reason = "px is a screen-space x coordinate; rect width fits in i32"
)]
fn draw_diff_spectrum(
    painter: &egui::Painter,
    center_freqs: &[f32],
    diff_bins: &[f32],
    rect: egui::Rect,
) {
    let diff_range = 45.0f32;
    let center_y = rect.center().y;
    let half_h = rect.height() / 2.0;

    painter.line_segment(
        [
            egui::pos2(rect.left(), center_y),
            egui::pos2(rect.right(), center_y),
        ],
        egui::Stroke::new(0.5_f32, egui::Color32::from_white_alpha(60)),
    );

    let n = diff_bins.len().min(center_freqs.len());
    let mut stroke_points: Vec<egui::Pos2> = Vec::with_capacity(n);
    let mut last_px = -1i32;

    for i in 0..n {
        let freq = center_freqs[i];
        if !(FREQ_MIN..=FREQ_MAX).contains(&freq) {
            continue;
        }
        let x = freq_to_x(freq, rect.left(), rect.width());
        let px = x as i32;
        if px == last_px {
            continue;
        }
        last_px = px;

        let clamped = diff_bins[i].clamp(-diff_range, diff_range);
        let y = center_y - (clamped / diff_range) * half_h;
        stroke_points.push(egui::pos2(x, y));
    }

    if stroke_points.len() < 2 {
        return;
    }

    let mut mesh = egui::Mesh::default();
    for (idx, &point) in stroke_points.iter().enumerate() {
        let color = if point.y <= center_y {
            FILL_DIFF_POS
        } else {
            FILL_DIFF_NEG
        };
        mesh.colored_vertex(point, color);
        mesh.colored_vertex(egui::pos2(point.x, center_y), color);
        if idx > 0 {
            let i = len_u32(idx * 2);
            mesh.add_triangle(i - 2, i - 1, i);
            mesh.add_triangle(i - 1, i + 1, i);
        }
    }
    painter.add(egui::Shape::mesh(mesh));

    painter.add(egui::Shape::line(
        stroke_points,
        egui::Stroke::new(1.5_f32, STROKE_GHOST),
    ));
}

// ---------------------------------------------------------------------------
// Legend
// ---------------------------------------------------------------------------

fn draw_legend(painter: &egui::Painter, ui_state: &UiState, spec: egui::Rect) {
    let font = egui::FontId::monospace(10.0);
    let line_h = 14.0;
    let swatch_w = 12.0;
    let pad = 6.0;
    let mut y = spec.top() + pad;
    let x = spec.left() + pad;

    let mut entries: Vec<(&str, egui::Color32)> = Vec::new();

    match ui_state.view_mode {
        ViewMode::Diff => {
            if !ui_state.remotes.is_empty() {
                entries.push(("Boost", STROKE_DIFF_POS));
                entries.push(("Cut", STROKE_DIFF_NEG));
            }
        }
        ViewMode::Normal => {
            if ui_state.spectrum.is_both() {
                entries.push(("L", STROKE_L));
                entries.push(("R", STROKE_R));
            } else {
                entries.push((&ui_state.instance_name, STROKE_L));
            }
        }
        ViewMode::Both => {
            entries.push((&ui_state.instance_name, STROKE_L));
            if !ui_state.remotes.is_empty() {
                entries.push(("Boost", STROKE_DIFF_POS));
                entries.push(("Cut", STROKE_DIFF_NEG));
            }
        }
    }

    for (label, color) in &entries {
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(x, y + 2.0), egui::vec2(swatch_w, 8.0)),
            0.0,
            *color,
        );
        painter.text(
            egui::pos2(x + swatch_w + 4.0, y),
            egui::Align2::LEFT_TOP,
            *label,
            font.clone(),
            theme::TEXT_DIM,
        );
        y += line_h;
    }

    if matches!(ui_state.view_mode, ViewMode::Normal | ViewMode::Both) {
        for (idx, remote) in ui_state.remotes.iter().enumerate() {
            let (stroke, _) = GHOST_PALETTE[idx % GHOST_PALETTE.len()];
            let name = registry::name_of(remote.id).unwrap_or_else(|| format!("#{}", remote.id.0));
            painter.rect_filled(
                egui::Rect::from_min_size(egui::pos2(x, y + 2.0), egui::vec2(swatch_w, 8.0)),
                0.0,
                stroke,
            );
            painter.text(
                egui::pos2(x + swatch_w + 4.0, y),
                egui::Align2::LEFT_TOP,
                &name,
                font.clone(),
                theme::TEXT_DIM,
            );
            y += line_h;
        }
    }
}

// ---------------------------------------------------------------------------
// Axis labels
// ---------------------------------------------------------------------------

#[allow(
    clippy::cast_possible_truncation,
    reason = "DB_GRID values are small finite integers; f32 -> i32 is exact"
)]
fn draw_labels(painter: &egui::Painter, spec: egui::Rect) {
    let font = egui::FontId::monospace(10.0);

    for &db in DB_GRID {
        let y = db_to_y(db, spec.top(), spec.height());
        painter.text(
            egui::pos2(spec.left() - 4.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{}", db as i32),
            font.clone(),
            theme::TEXT_DIM,
        );
    }

    for &freq in FREQ_GRID {
        let x = freq_to_x(freq, spec.left(), spec.width());
        painter.text(
            egui::pos2(x, spec.bottom() + 4.0),
            egui::Align2::CENTER_TOP,
            format_freq(freq),
            font.clone(),
            theme::TEXT_DIM,
        );
    }
}

// ---------------------------------------------------------------------------
// Hover crosshair + readout
// ---------------------------------------------------------------------------

#[allow(
    clippy::cast_precision_loss,
    reason = "lines.len() is a small visible-line count that fits in f32 mantissa"
)]
fn draw_hover(painter: &egui::Painter, pos: egui::Pos2, ui_state: &UiState, rect: egui::Rect) {
    let crosshair = egui::Color32::from_white_alpha(40);
    painter.line_segment(
        [
            egui::pos2(pos.x, rect.top()),
            egui::pos2(pos.x, rect.bottom()),
        ],
        egui::Stroke::new(0.5_f32, crosshair),
    );
    painter.line_segment(
        [
            egui::pos2(rect.left(), pos.y),
            egui::pos2(rect.right(), pos.y),
        ],
        egui::Stroke::new(0.5_f32, crosshair),
    );

    let freq = x_to_freq(pos.x, rect.left(), rect.width());
    let bin = ui_state.spectrum.nearest_bin(freq);
    let db_local = ui_state.bins_a[bin];
    let font = egui::FontId::monospace(11.0);

    let freq_str = if freq >= 1000.0 {
        format!("{:.1} kHz", freq / 1000.0)
    } else {
        format!("{freq:.0} Hz")
    };

    let mut lines: Vec<String> = vec![freq_str];

    if ui_state.spectrum.is_both() && ui_state.view_mode == ViewMode::Normal {
        let db_b = ui_state.bins_b[bin];
        lines.push(format!("L {db_local:.1} dB  R {db_b:.1} dB"));
    } else {
        lines.push(format!("{}: {db_local:.1} dB", ui_state.instance_name));
    }

    for remote in &ui_state.remotes {
        let name = registry::name_of(remote.id).unwrap_or_else(|| format!("#{}", remote.id.0));
        let db = remote.bins.get(bin).copied().unwrap_or(DB_FLOOR);
        if matches!(ui_state.view_mode, ViewMode::Diff | ViewMode::Both) {
            let diff = remote.diff_bins.get(bin).copied().unwrap_or(0.0);
            lines.push(format!("{name}: {db:.1} dB  \u{0394} {diff:+.1} dB"));
        } else {
            lines.push(format!("{name}: {db:.1} dB"));
        }
    }

    let text = lines.join("\n");

    let text_width = painter
        .layout_no_wrap(text.clone(), font.clone(), egui::Color32::WHITE)
        .rect
        .width();
    let margin = 10.0;
    let line_h = 14.0;
    let text_height = lines.len() as f32 * line_h;

    let fits_right = pos.x + margin + text_width < rect.right();
    let (anchor_x, align) = if fits_right {
        (pos.x + margin, egui::Align2::LEFT_TOP)
    } else {
        (pos.x - margin, egui::Align2::RIGHT_TOP)
    };

    let anchor_y = if pos.y - text_height - margin < rect.top() {
        pos.y + margin
    } else {
        pos.y - text_height - 4.0
    };

    painter.text(
        egui::pos2(anchor_x, anchor_y),
        align,
        text,
        font,
        egui::Color32::WHITE,
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use truce::prelude::Editor;
    use truce_core::screenshot::{DEFAULT_SCREENSHOT_SCALE, load_png, save_png};
    use truce_test::assertions::assert_no_nans;
    use truce_test::{InputSource, driver};

    use super::*;
    use crate::core::{AnalyzerCore, HOP_SIZE, SpectrumData, cqt_center_frequencies, hop_tag};

    #[test]
    fn builds_and_runs() {
        let _clocks = clock_lock();
        let result = driver!(Plugin)
            .duration(Duration::from_millis(50))
            .input(InputSource::Constant(0.5))
            .run();
        assert_no_nans(&result);
    }

    /// `process` makes no allocation, free, or truce-typed lock on the audio
    /// thread. Meaningful under `--features rt-paranoid`; vacuous otherwise.
    #[test]
    fn process_is_realtime_clean() {
        let _clocks = clock_lock();
        truce_test::assert_realtime_clean(|| {
            driver!(Plugin)
                .duration(Duration::from_millis(50))
                .input(InputSource::Constant(0.5))
                .run()
        });
    }

    /// Build a headless `EguiEditor` wrapping a pre-populated `UiState` and
    /// drive `Editor::screenshot()` to grab the rendered pixels. Pins the
    /// editor's content scale to `DEFAULT_SCREENSHOT_SCALE` (2.0) so the
    /// rendered output stays at the same physical resolution regardless of
    /// the host's reported display DPI — virtualized GHA runners report 1.0,
    /// Retina dev machines report 2.0, and we want one baseline per OS.
    /// Mirrors the contract `truce_core::screenshot::render_pixels_for_at_scale`
    /// applies for `cargo truce screenshot`.
    fn capture_editor_pixels(editor_ui: AnalyzerEditorUi) -> (Vec<u8>, u32, u32) {
        let params = Arc::new(TruceAnalyzerParams::new());
        let mut editor = EguiEditor::with_ui(params.clone(), (800, 400), editor_ui)
            .with_visuals(truce_egui::theme::dark())
            .with_font(truce_gui::font::JETBRAINS_MONO);
        editor.set_scale_factor(DEFAULT_SCREENSHOT_SCALE);
        let dyn_params: Arc<dyn truce::params::Params> = params;
        Editor::screenshot(&mut editor, dyn_params).expect("editor returned no screenshot pixels")
    }

    /// Per-channel "different enough to count" threshold. Sub-perceptual
    /// AA wobble across egui / wgpu rasterizers (and across CI / dev
    /// machines) lands well below this; real visual regressions blow past.
    const SCREENSHOT_PIXEL_THRESHOLD: u8 = 8;

    /// Max pixels allowed to exceed `SCREENSHOT_PIXEL_THRESHOLD`. A 1600×800
    /// frame holds 1.28M pixels — 0.05% leaves room for rasterizer drift
    /// without hiding meaningful visual changes.
    const SCREENSHOT_TOLERANCE_PIXELS: usize = 800;

    /// Per-OS suffix on the reference PNG filename. Each runner gates
    /// against pixels rasterized on its own egui / wgpu / fontconfig
    /// stack — cross-platform pixel parity isn't achievable with the
    /// `pixel_threshold` budget. Mirrors the convention truce uses for
    /// its example crates.
    const OS_SUFFIX: &str = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    };

    /// Compare freshly-rendered RGBA pixels against a reference PNG under
    /// `<crate>/screenshots/<name>_<os>.png`. On mismatch (or missing
    /// baseline) drop the failing render alongside the reference and
    /// panic with the `cp` command to promote it.
    ///
    /// When `BAKE_SCREENSHOTS=1` is set in the environment, the helper
    /// writes the current render directly to the reference path and
    /// passes — used by the `bake-screenshots.yml` workflow to refresh
    /// per-OS baselines. The same env-driven shape lets a developer
    /// re-bake locally with `BAKE_SCREENSHOTS=1 cargo test --release`.
    fn assert_pixels_match_ref(name: &str, pixels: &[u8], width: u32, height: u32) {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let ref_name = format!("{name}_{OS_SUFFIX}.png");
        let ref_path = manifest_dir.join("screenshots").join(&ref_name);
        let render_path = manifest_dir.join("target/screenshots").join(&ref_name);

        if let Some(parent) = ref_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Some(parent) = render_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        if std::env::var_os("BAKE_SCREENSHOTS").is_some() {
            save_png(&ref_path, pixels, width, height);
            eprintln!("[bake] wrote {}", ref_path.display());
            return;
        }

        if !ref_path.exists() {
            save_png(&render_path, pixels, width, height);
            panic!(
                "no screenshot baseline at {}. Rendered to {}. Promote with:\n  cp '{}' '{}'\n\
                 Or run the `Bake screenshots` workflow on this branch.",
                ref_path.display(),
                render_path.display(),
                render_path.display(),
                ref_path.display(),
            );
        }

        let (ref_pixels, ref_w, ref_h) = load_png(&ref_path);
        if (width, height) != (ref_w, ref_h) {
            save_png(&render_path, pixels, width, height);
            panic!(
                "screenshot size changed for {name}: reference {ref_w}x{ref_h}, current {width}x{height}. \
                 Regenerate with:\n  cp '{}' '{}'",
                render_path.display(),
                ref_path.display(),
            );
        }

        let mut diff_count = 0usize;
        let mut max_delta: u8 = 0;
        for (cur, refp) in pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(ref_pixels.as_chunks::<4>().0)
        {
            let delta = cur
                .iter()
                .zip(refp.iter())
                .map(|(c, r)| c.abs_diff(*r))
                .max()
                .unwrap_or(0);
            if delta > SCREENSHOT_PIXEL_THRESHOLD {
                diff_count += 1;
            }
            if delta > max_delta {
                max_delta = delta;
            }
        }

        if diff_count > SCREENSHOT_TOLERANCE_PIXELS {
            save_png(&render_path, pixels, width, height);
            panic!(
                "screenshot mismatch for {name}: {diff_count} pixels differ above threshold \
                 {SCREENSHOT_PIXEL_THRESHOLD} (max allowed: {SCREENSHOT_TOLERANCE_PIXELS}; \
                 largest channel delta seen: {max_delta}).\nReference: {}\nCurrent:   {}\n\
                 Promote the new render with:\n  cp '{}' '{}'",
                ref_path.display(),
                render_path.display(),
                render_path.display(),
                ref_path.display(),
            );
        }
    }

    // Use low sample rate in tests to keep kernel generation fast in debug builds.
    // At 8kHz: FFT size ~16384 vs ~262144 at 44.1kHz. ~16x faster.
    const TEST_SR: f64 = 22050.0;

    /// Generate pink noise into a spectrum via CQT.
    /// Pink noise = equal energy per octave = flat in CQT.
    /// Uses a Voss-McCartney algorithm (sum of octave-shifted random sources).
    #[allow(
        clippy::cast_precision_loss,
        reason = "rows.len() is the constant 12, well within f32 precision"
    )]
    fn generate_pink_noise(spectrum: &Arc<SpectrumData>) {
        let mut core = AnalyzerCore::new(spectrum.clone());
        core.reset(TEST_SR);
        core.wait_for_kernels();

        // Voss-McCartney pink noise: 12 octave rows
        let mut rng = 0x1234_5678_u32;
        let mut rows = [0.0f32; 12];
        let mut running_sum = 0.0f32;

        let xorshift = |state: &mut u32| -> f32 {
            *state ^= *state << 13;
            *state ^= *state >> 17;
            *state ^= *state << 5;
            // Map a 32-bit RNG output to f32 in [-1, 1]; the precision loss
            // in u32 -> f32 is the desired noise-floor floor.
            #[allow(
                clippy::cast_precision_loss,
                reason = "noise value's low bits don't matter for the audible signal"
            )]
            let v = (*state as f32 / u32::MAX as f32) * 2.0 - 1.0;
            v
        };

        // Initialize rows
        for row in &mut rows {
            *row = xorshift(&mut rng);
            running_sum += *row;
        }

        for i in 0..66_000u32 {
            // Update one row per sample based on trailing zeros of counter
            let tz = i.trailing_zeros() as usize;
            if tz < rows.len() {
                running_sum -= rows[tz];
                rows[tz] = xorshift(&mut rng);
                running_sum += rows[tz];
            }
            let white = xorshift(&mut rng);
            let pink = (running_sum + white) / (rows.len() as f32 + 1.0);
            let sample = pink * 0.5;
            core.process_frame(sample, sample, hop_tag(u64::from(i) + 1));
        }
    }

    #[test]
    fn gui_screenshot() {
        let freqs = cqt_center_frequencies();
        let spectrum = Arc::new(SpectrumData::new(freqs));
        generate_pink_noise(&spectrum);

        let instance_id = registry::register(Some("Test"), spectrum.clone());
        let editor_ui = AnalyzerEditorUi {
            ui: UiState::new(spectrum, instance_id),
        };

        let (pixels, w, h) = capture_editor_pixels(editor_ui);
        assert_pixels_match_ref("analyzer_spectrum", &pixels, w, h);

        registry::deregister(instance_id);
    }

    #[test]
    fn gui_screenshot_diff() {
        let freqs = cqt_center_frequencies();
        let num_bins = freqs.len();

        // "Before EQ" — pink noise (flat in CQT)
        let spec_before = Arc::new(SpectrumData::new(freqs.clone()));
        generate_pink_noise(&spec_before);
        let id_before = registry::register(Some("Before EQ"), spec_before.clone());

        // "After EQ" — simulate a warm EQ: boost lows, gentle mid scoop, cut highs
        let spec_after = Arc::new(SpectrumData::new(freqs));
        for i in 0..num_bins {
            let freq = spec_before.center_freqs_slice()[i];
            let original = spec_before.read_bin(i);
            // Log-linear tilt: +4 dB at 30 Hz, 0 dB at ~500 Hz, -10 dB at 10 kHz
            // Mid scoop centered at 800 Hz + high shelf boost above 4 kHz.
            // Two Gaussian-like bells.
            let scoop = -8.0 * (-((freq / 800.0).log2()).powi(2) / (2.0 * 0.6_f32.powi(2))).exp();
            let high_boost =
                6.0 * (-((freq / 8000.0).log2()).powi(2) / (2.0 * 0.7_f32.powi(2))).exp();
            let eq_db = scoop + high_boost;
            spec_after.write_bin(i, (original + eq_db).clamp(DB_FLOOR, 0.0));
        }
        // The same hop as the "before" frame it was derived from, as an
        // aligned follower would tag it.
        spec_after.set_frame(spec_before.frame());
        spec_after.bump_version();
        let id_after = registry::register(Some("After EQ"), spec_after.clone());

        let editor_ui = AnalyzerEditorUi {
            ui: {
                let mut ui = UiState::new(spec_after, id_after);
                ui.instance_name = "After EQ".to_string();
                ui.selected_ids.push(id_before);
                ui.view_mode = ViewMode::Both;
                ui.spectrum.set_has_remotes(true);
                ui
            },
        };

        let (pixels, w, h) = capture_editor_pixels(editor_ui);
        assert_pixels_match_ref("analyzer_diff", &pixels, w, h);

        registry::deregister(id_before);
        registry::deregister(id_after);
    }

    #[test]
    fn hop_tags_survive_a_tap_sample_and_the_clock_wrap() {
        // A tag rides the tap as an f32 sample: whole numbers up to 2^24
        // are exact there.
        for pos in [
            HOP_SIZE,
            HOP_SIZE * 0xFF_FFFF,
            HOP_SIZE * 0x100_0000,
            u64::MAX - (HOP_SIZE - 1),
        ] {
            let tag = hop_tag(pos);
            assert_ne!(tag, 0, "{pos} closes a hop");
            assert_eq!(hop_tag_from_sample(hop_tag_to_sample(tag)), tag);
        }
        assert_eq!(hop_tag(HOP_SIZE + 1), 0);
        assert_eq!(hop_tag_from_sample(0.0), 0);
        // A wrapping clock keeps whole hops: the grid is a power of two.
        let mut clock = HopClock::default();
        clock.pos = u64::MAX - 3;
        let tags: Vec<u32> = (0..8).map(|_| clock.tick()).collect();
        assert_eq!(tags.iter().filter(|&&t| t != 0).count(), 1);
    }

    /// Tests that process audio share the plug-in's clocks (and so its
    /// leader): they run one at a time.
    fn clock_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// One analyzer instance processed block by block through
    /// `PluginLogic::process`, as a host's format wrapper calls it.
    struct Instance {
        params: TruceAnalyzerParams,
        state: TruceAnalyzerDsp,
    }

    impl Instance {
        fn new() -> Self {
            let params = TruceAnalyzerParams::default();
            let state = TruceAnalyzer::init(&params, &InitContext::new(None));
            Instance { params, state }
        }

        fn block(&mut self, n: usize, transport: &TransportInfo) {
            let input = vec![0.25f32; n];
            let (mut left, mut right) = (vec![0.0f32; n], vec![0.0f32; n]);
            let inputs: [&[f32]; 2] = [&input, &input];
            let mut outputs: [&mut [f32]; 2] = [&mut left, &mut right];
            // SAFETY: the slices are disjoint, `n` long, and outlive the
            // buffer, which doesn't escape this call.
            let mut buffer = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, n) };
            let events = EventList::growable_with_capacity(0);
            let mut out_events = EventList::growable_with_capacity(0);
            let mut context = ProcessContext::new(transport, 44_100.0, n, &mut out_events);
            TruceAnalyzer::process(
                &mut self.state,
                &self.params,
                &mut buffer,
                &events,
                &mut context,
            );
        }

        fn aligned(&self) -> u64 {
            self.state.clock.aligned()
        }
    }

    #[test]
    fn instances_share_one_hop_grid_through_process() {
        // The wiring in `process`: the transport goes to the clock, the
        // clock is published to `CLOCKS`, and the leader is followed.
        let _clocks = clock_lock();
        let (mut up, mut down) = (Instance::new(), Instance::new());
        let n = 512;
        let stopped = TransportInfo::default();
        // Stopped, downstream after upstream: the leader's grid exactly.
        for _ in 0..40 {
            up.block(n, &stopped);
            down.block(n, &stopped);
            assert_eq!(down.aligned(), up.aligned());
        }
        // Playing, in the other order: both on the timeline.
        let start = 1_234_567i64;
        for k in 0..40 {
            let transport = TransportInfo {
                playing: true,
                position_samples: start + k * 512,
                ..TransportInfo::default()
            };
            down.block(n, &transport);
            up.block(n, &transport);
            let end = (transport.position_samples + 512).cast_unsigned();
            assert_eq!((down.aligned(), up.aligned()), (end, end), "block {k}");
        }
        // Stopped again, still in that order: the grid the timeline left.
        for _ in 0..40 {
            down.block(n, &stopped);
            up.block(n, &stopped);
            assert_eq!(down.aligned(), up.aligned());
        }
    }

    #[test]
    fn no_parameter_splits_a_block() {
        // A call that is only part of a host block can't line up with the
        // leader while stopped (see `crate::clock`).
        for info in TruceAnalyzerParams::param_infos_static() {
            assert!(
                !info.flags.contains(ParamFlags::CHUNKED),
                "{} is chunked",
                info.name
            );
        }
    }

    #[test]
    fn registry_round_trip() {
        let freqs = cqt_center_frequencies();
        let spectrum = Arc::new(SpectrumData::new(freqs));
        let id = registry::register(Some("Test Instance"), spectrum.clone());

        let list = registry::list();
        assert!(list.iter().any(|(i, n)| *i == id && n == "Test Instance"));
        assert!(registry::get(id).is_some());

        registry::rename(id, "Renamed");
        assert_eq!(registry::name_of(id), Some("Renamed".to_string()));
        assert_eq!(registry::find_by_name("Renamed"), Some(id));

        registry::deregister(id);
        assert!(registry::get(id).is_none());
    }
}
