//! Run-scoped ownership transfer. The audio thread never enters the control gate.
// CLI uses the transport and initial DSP endpoints without exposing a submitter.
#![cfg_attr(not(feature = "desktop"), allow(dead_code))]
use crate::{
    audio::{DspChain, DspSettings, ProcessError},
    backend::BackendKind,
    cli::Options,
    dsp::Sample,
    mute::{Mute, MuteFader},
};
use std::{
    cell::UnsafeCell,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::*},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const PHASE: u8 = 7;
const EMPTY: u8 = 0;
const READY: u8 = 1;
const FADING: u8 = 2;
const INSTALLED: u8 = 3;
const COMPLETED: u8 = 4;
const RUNNING: u8 = 8;
const CLOSED: u8 = 16;
const REVOKED: u8 = 32;
const FAULT: u8 = 64;
const BLOCKED: u8 = CLOSED | REVOKED | FAULT;

static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
static NATIVE_RETAINED: AtomicBool = AtomicBool::new(false);

pub(crate) fn native_resources_retained() -> bool {
    NATIVE_RETAINED.load(Acquire)
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransportSnapshot {
    pub backend: BackendKind,
    pub device: String,
    pub output_device: String,
    pub preview_device: String,
    pub input_channel: usize,
    pub output_channels: Vec<usize>,
    pub sample_rate: u32,
    pub frames: u32,
}

impl From<&Options> for TransportSnapshot {
    fn from(options: &Options) -> Self {
        let mut output_channels = options.output_channels.clone();
        output_channels.sort_unstable();
        Self {
            backend: options.backend,
            device: options.device.clone(),
            output_device: options.output_device.clone(),
            preview_device: options.preview_device.clone(),
            input_channel: options.input_channel,
            output_channels,
            sample_rate: options.sample_rate,
            frames: options.frames,
        }
    }
}

/// This intentionally owns no DSP or native state. Late ASIO events may retain it.
#[derive(Default)]
pub(crate) struct RunSignals {
    word: AtomicU8,
    preview_state: AtomicU8,
}

impl RunSignals {
    pub(crate) fn fault(&self) {
        self.word.fetch_or(FAULT, Release);
    }

    pub(crate) fn revoke(&self) {
        self.word.fetch_or(REVOKED, Release);
    }

    pub(crate) fn preview_enabled(&self) -> bool {
        self.preview_state.load(Acquire) == 1
    }

    pub(crate) fn enable_preview(&self) {
        let _ = self.preview_state.compare_exchange(0, 1, Release, Relaxed);
    }

    pub(crate) fn disable_preview(&self) {
        self.preview_state.swap(2, Release);
    }

    pub(crate) fn processing(&self) -> bool {
        processing(self.word.load(Acquire))
    }
}

fn pending(word: u8) -> bool {
    matches!(word & PHASE, READY | FADING | INSTALLED)
}

fn processing(word: u8) -> bool {
    word & (CLOSED | FAULT) == 0 && !(word & REVOKED != 0 && pending(word))
}

#[derive(Clone, Debug)]
pub(crate) struct DspMetadata {
    pub(crate) algorithm: &'static str,
    pub(crate) voice_enabled: bool,
    pub(crate) wet_samples: usize,
    pub(crate) neutral_samples: usize,
    pub(crate) active_samples: usize,
}

impl From<&DspSettings> for DspMetadata {
    fn from(settings: &DspSettings) -> Self {
        Self {
            algorithm: settings.pitch.algorithm.name(),
            voice_enabled: settings.voice_enabled,
            wet_samples: settings.pitch.latency(),
            neutral_samples: settings.pitch.neutral_latency(settings.voice_enabled),
            active_samples: settings.pitch.active_latency(settings.voice_enabled),
        }
    }
}

struct ChainNode {
    revision: u64,
    prime: usize,
    chain: DspChain,
}

#[derive(Default)]
struct Slots {
    command: UnsafeCell<Option<Box<ChainNode>>>,
    retired: UnsafeCell<Option<Box<ChainNode>>>,
    retired_full: AtomicBool,
    ack: AtomicU64,
}
// SAFETY: A single producer accesses command under the gate through Ready publication.
// Only the RT endpoint can take it after the acquire Ready->Fading CAS. It cannot
// be rewritten until Completed and retired drained (or read after callback quiescence).
// RT alone writes retired before the release full flag; the control endpoint alone
// takes it after acquiring full, and clears full before another reservation.
// The stream owner retains the RT storage through quiescence. No slot drops on RT.
unsafe impl Sync for Slots {}

struct ControlEndpoint(Arc<Slots>);
struct RtEndpoint(Arc<Slots>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NativePath {
    pub(crate) format: &'static str,
    pub(crate) rate: u32,
    pub(crate) frames: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub(crate) backend: BackendKind,
    pub(crate) input: NativePath,
    pub(crate) main: NativePath,
    pub(crate) preview: Option<NativePath>,
}

#[derive(Clone, Copy)]
struct Profile {
    name: &'static str,
    prime: usize,
    source_shift_ms: Option<f64>,
    gap_ms: Option<f64>,
}

#[derive(Clone, Copy)]
struct VerifiedTransition {
    route: Route,
    dsp_rate: u32,
    accepts: fn(&DspSettings, &DspSettings) -> bool,
    profile: Profile,
}

// Each entry is bounded to the configurations exercised by the Release
// transition harness. Source displacement and gap remain unmeasured on hardware.
const CPAL_48K: NativePath = NativePath {
    format: "f32",
    rate: 48_000,
    frames: Some((512, 512)),
};
const ASIO_48K: NativePath = NativePath {
    format: "i32",
    ..CPAL_48K
};

const VERIFIED_TRANSITIONS: &[VerifiedTransition] = &[
    VerifiedTransition {
        route: Route {
            backend: BackendKind::Cpal,
            input: CPAL_48K,
            main: CPAL_48K,
            preview: None,
        },
        dsp_rate: 48_000,
        accepts: release_transition,
        profile: Profile {
            name: "CPAL 48 kHz / 512",
            prime: 0,
            source_shift_ms: None,
            gap_ms: None,
        },
    },
    VerifiedTransition {
        route: Route {
            backend: BackendKind::Cpal,
            input: CPAL_48K,
            main: CPAL_48K,
            preview: Some(CPAL_48K),
        },
        dsp_rate: 48_000,
        accepts: release_transition,
        profile: Profile {
            name: "CPAL 48 kHz / 512 + preview",
            prime: 0,
            source_shift_ms: None,
            gap_ms: None,
        },
    },
    VerifiedTransition {
        route: Route {
            backend: BackendKind::Asio,
            input: ASIO_48K,
            main: ASIO_48K,
            preview: None,
        },
        dsp_rate: 48_000,
        accepts: release_transition,
        profile: Profile {
            name: "ASIO 48 kHz / 512",
            prime: 0,
            source_shift_ms: None,
            gap_ms: None,
        },
    },
];

fn release_transition(old: &DspSettings, new: &DspSettings) -> bool {
    use crate::pitch::PitchAlgorithm::PhaseLocked;
    static BASE: std::sync::OnceLock<DspSettings> = std::sync::OnceLock::new();
    let base = BASE.get_or_init(|| DspSettings::from(&Options::default()));

    let path = |settings: &DspSettings| {
        let semitones = settings.pitch.semitones;
        let synthesis = settings.pitch.windows.synthesis;
        if settings.pitch.algorithm != PhaseLocked
            || !matches!((semitones, synthesis), (0.0, 512) | (3.0, 512 | 2048))
        {
            return None;
        }
        let mut normalized = settings.clone();
        normalized.pitch.windows.synthesis = base.pitch.windows.synthesis;
        normalized.pitch.semitones = base.pitch.semitones;
        if settings.eq.enabled && settings.eq.output_db == -3.0 {
            normalized.eq.enabled = false;
            normalized.eq.output_db = 0.0;
        }
        (normalized == *base).then_some((synthesis, semitones))
    };
    let (Some(old_path), Some(new_path)) = (path(old), path(new)) else {
        return false;
    };
    old_path == new_path || old_path.1 == 0.0 || new_path.1 == 0.0
}

fn profile_for(
    profiles: &[VerifiedTransition],
    old: &DspSettings,
    new: &DspSettings,
    rate: u32,
    route: Route,
) -> Option<Profile> {
    profiles.iter().find_map(|entry| {
        let matches = |actual: NativePath, verified: NativePath| {
            actual.format == verified.format
                && actual.rate == verified.rate
                && actual
                    .frames
                    .zip(verified.frames)
                    .is_some_and(|((lo, hi), (min, max))| min <= lo && hi <= max)
        };
        (entry.dsp_rate == rate
            && entry.route.backend == route.backend
            && matches(route.input, entry.route.input)
            && matches(route.main, entry.route.main)
            && match (route.preview, entry.route.preview) {
                (None, None) => true,
                (Some(actual), Some(verified)) => matches(actual, verified),
                _ => false,
            }
            && (entry.accepts)(old, new)
            && entry.profile.prime * 1000 <= rate as usize * 12)
            .then_some(entry.profile)
    })
}

#[derive(Clone, Debug)]
pub(crate) struct ApplyResult {
    pub(crate) revision: u64,
    pub(crate) applied: bool,
    pub(crate) switching: bool,
    pub(crate) reason: Option<String>,
    pub(crate) previous_samples: usize,
    pub(crate) active_samples: usize,
    pub(crate) rate: u32,
    pub(crate) profile: &'static str,
    pub(crate) source_shift_ms: Option<f64>,
    pub(crate) gap_ms: Option<f64>,
    pub(crate) preview: bool,
}

struct Publication {
    revision: u64,
    time: Instant,
    settings: Option<DspSettings>,
    metadata: DspMetadata,
    route: Route,
    profile: Profile,
}

#[derive(Default)]
struct ControlGate {
    endpoint: Option<ControlEndpoint>,
    active: Option<DspSettings>,
    metadata: Option<DspMetadata>,
    rate: Option<u32>,
    route: Option<Route>,
    reservation: Option<u64>,
    publication: Option<Publication>,
    revision: u64,
    active_revision: u64,
    outcome: Option<ApplyResult>,
    ended: bool,
    native_retained: bool,
    inspection_finished_at: Option<Instant>,
}

pub struct RunControl {
    id: u64,
    pub transport: TransportSnapshot,
    inspect: bool,
    initial: DspSettings,
    profiles: Box<[VerifiedTransition]>,
    pub(crate) signals: Arc<RunSignals>,
    #[cfg(all(windows, feature = "asio"))]
    native_retained_flag: &'static AtomicBool,
    #[cfg(all(test, feature = "desktop-tests"))]
    frozen_deadline_time: Option<Instant>,
    gate: Mutex<ControlGate>,
}

impl RunControl {
    pub fn new(options: &Options) -> Result<Arc<Self>, String> {
        Self::with_profiles(options, VERIFIED_TRANSITIONS)
    }

    fn with_profiles(
        options: &Options,
        profiles: &[VerifiedTransition],
    ) -> Result<Arc<Self>, String> {
        let id = NEXT_RUN
            .try_update(Relaxed, Relaxed, |id| id.checked_add(1))
            .map_err(|_| "Run IDs exhausted")?;
        Ok(Arc::new(Self {
            id,
            transport: options.into(),
            inspect: options.inspect,
            initial: options.into(),
            profiles: profiles.into(),
            signals: Arc::default(),
            #[cfg(all(windows, feature = "asio"))]
            native_retained_flag: &NATIVE_RETAINED,
            #[cfg(all(test, feature = "desktop-tests"))]
            frozen_deadline_time: None,
            gate: Mutex::default(),
        }))
    }

    #[cfg(all(test, feature = "desktop-tests"))]
    pub(crate) fn test_with_frozen_deadlines(options: &Options) -> Arc<Self> {
        let mut run = Self::new(options).unwrap();
        Arc::get_mut(&mut run).unwrap().frozen_deadline_time = Some(Instant::now());
        run
    }

    pub(crate) fn deadline_now(&self) -> Instant {
        #[cfg(all(test, feature = "desktop-tests"))]
        if let Some(time) = self.frozen_deadline_time {
            return time;
        }
        Instant::now()
    }

    #[cfg(all(test, windows, feature = "asio"))]
    pub(crate) fn test_with_native_retention(flag: &'static AtomicBool) -> Arc<Self> {
        let mut run = Self::new(&Options::default()).unwrap();
        Arc::get_mut(&mut run).unwrap().native_retained_flag = flag;
        run
    }

    #[cfg(test)]
    pub(crate) fn test_with_profiles(options: &Options, rate: u32, routes: &[Route]) -> Arc<Self> {
        let entries: Vec<_> = routes
            .iter()
            .map(|&route| VerifiedTransition {
                route,
                dsp_rate: rate,
                accepts: |old, new| old != new,
                profile: Profile {
                    name: "simulated",
                    prime: 0,
                    source_shift_ms: None,
                    gap_ms: None,
                },
            })
            .collect();
        Self::with_profiles(options, &entries).unwrap()
    }

    pub(crate) fn configure(
        &self,
        settings: DspSettings,
        rate: u32,
        route: Route,
        mute: Arc<Mute>,
    ) -> Result<LiveDsp, Box<dyn std::error::Error>> {
        let chain = DspChain::with_sample_rate(settings.clone(), rate)?;
        let slots = Arc::new(Slots::default());
        let active = Box::new(ChainNode {
            revision: 0,
            prime: 0,
            chain,
        });
        let mut gate = self.gate.lock().unwrap();
        if gate.endpoint.is_some() || self.inspect {
            return Err("DSP endpoint already configured or unavailable".into());
        }
        gate.endpoint = Some(ControlEndpoint(slots.clone()));
        gate.metadata = Some((&settings).into());
        gate.active = Some(settings);
        gate.rate = Some(rate);
        gate.route = Some(route);
        Ok(LiveDsp {
            endpoint: RtEndpoint(slots),
            signals: Arc::clone(&self.signals),
            active,
            candidate: None,
            fade: ((rate as f64 * 0.003).round() as usize).max(1),
            stage: Stage::Idle,
            position: 0,
            mute: MuteFader::new(mute, rate),
            #[cfg(test)]
            at: |_, _| {},
        })
    }

    pub(crate) fn allow_opening_call(&self) -> bool {
        let _gate = self.gate.lock().unwrap();
        self.signals.word.fetch_or(0, Acquire) & (CLOSED | FAULT | RUNNING) == 0
    }

    pub(crate) fn publish_running(&self, prepare: impl FnOnce()) -> bool {
        let gate = self.gate.lock().unwrap();
        if self.inspect || gate.endpoint.is_none() {
            self.signals.word.fetch_or(CLOSED, AcqRel);
            return false;
        }
        let mut word = self.signals.word.load(Acquire);
        loop {
            if word & (PHASE | CLOSED | FAULT | RUNNING) != EMPTY {
                self.signals.word.fetch_or(CLOSED, AcqRel);
                return false;
            }
            match self
                .signals
                .word
                .compare_exchange(word, word | RUNNING, AcqRel, Acquire)
            {
                Ok(_) => {
                    prepare();
                    return true;
                }
                Err(observed) => word = observed,
            }
        }
    }

    pub(crate) fn stop(&self) {
        let _gate = self.gate.lock().unwrap();
        self.signals.word.fetch_or(CLOSED, AcqRel);
    }

    #[cfg(all(windows, feature = "asio"))]
    pub(crate) fn retain_native(&self) {
        self.gate.lock().unwrap().native_retained = true;
        self.native_retained_flag.store(true, Release);
    }

    pub(crate) fn native_retained(&self) -> bool {
        self.gate.lock().unwrap().native_retained
    }

    pub(crate) fn ended(&self) {
        self.gate.lock().unwrap().ended = true;
    }

    pub(crate) fn closed(&self) -> bool {
        self.signals.word.load(Acquire) & CLOSED != 0
    }

    pub(crate) fn observation<T>(
        self: &Arc<Self>,
        read: impl FnOnce(
            &'static str,
            Option<RunningDspHandle>,
            Option<u32>,
            &DspSettings,
            Option<(u64, &DspMetadata)>,
        ) -> T,
    ) -> T {
        let gate = self.gate.lock().unwrap();
        let word = self.signals.word.fetch_or(0, Acquire);
        let phase = if gate.ended {
            "ended"
        } else if word & CLOSED != 0 {
            "stopping"
        } else if self.inspect {
            "inspect"
        } else if word & RUNNING == 0 {
            "opening"
        } else if word & FAULT != 0 {
            "stopping"
        } else {
            "running"
        };
        let handle = (phase == "running").then(|| RunningDspHandle {
            run: Arc::clone(self),
            run_id: self.id,
        });
        read(
            phase,
            handle,
            gate.rate,
            gate.active.as_ref().unwrap_or(&self.initial),
            gate.metadata
                .as_ref()
                .map(|meta| (gate.active_revision, meta)),
        )
    }

    #[cfg(test)]
    fn active_settings(&self) -> DspSettings {
        self.gate
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap_or(&self.initial)
            .clone()
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn inspection_finished_at(&self) -> Option<Instant> {
        self.gate.lock().unwrap().inspection_finished_at
    }

    pub(crate) fn inspection_finished(&self) {
        self.gate
            .lock()
            .unwrap()
            .inspection_finished_at
            .get_or_insert_with(Instant::now);
    }

    pub(crate) fn inspect(&self) -> bool {
        self.inspect
    }

    #[cfg(test)]
    pub(crate) fn test_age_publication(&self, age: Duration) {
        self.gate.lock().unwrap().publication.as_mut().unwrap().time = self.deadline_now() - age;
    }

    #[cfg(test)]
    pub(crate) fn test_publish(self: &Arc<Self>, settings: DspSettings) -> PublishedDsp {
        let handle = self.observation(|_, handle, _, _, _| handle.unwrap());
        let reservation = handle.reserve(&settings).unwrap().unwrap();
        let prepared = reservation.prepare(settings).unwrap();
        reservation.publish(prepared).unwrap()
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn metadata(&self) -> Option<(u64, u32, DspMetadata)> {
        let gate = self.gate.lock().unwrap();
        Some((gate.active_revision, gate.rate?, gate.metadata.clone()?))
    }

    pub(crate) fn maintain(&self, quiesced: bool, reason: Option<&str>) -> Option<&'static str> {
        let mut gate = self.gate.lock().unwrap();
        let mut word = self.signals.word.load(Acquire);
        let mut failure = None;
        if !quiesced {
            loop {
                if word & CLOSED != 0 {
                    break;
                }
                if word & FAULT != 0 || (word & REVOKED != 0 && pending(word)) {
                    failure = Some(if word & FAULT != 0 {
                        "Audio processing fault"
                    } else {
                        "Callback period left the live DSP profile"
                    });
                    word = self.signals.word.fetch_or(CLOSED, AcqRel) | CLOSED;
                    break;
                }
                if !pending(word)
                    || !gate
                        .publication
                        .as_ref()
                        .is_some_and(|p| self.deadline_now() - p.time >= Duration::from_secs(2))
                {
                    break;
                }
                match self
                    .signals
                    .word
                    .compare_exchange(word, word | CLOSED, AcqRel, Acquire)
                {
                    Ok(_) => {
                        word |= CLOSED;
                        failure = Some("Live DSP transition timed out");
                        break;
                    }
                    Err(observed) => word = observed,
                }
            }
        }
        let Some(publication) = gate.publication.as_ref() else {
            return failure;
        };
        let revision = publication.revision;
        let metadata = publication.metadata.clone();
        let profile = publication.profile;
        let preview = publication.route.preview.is_some();
        let slots = &gate
            .endpoint
            .as_ref()
            .expect("published without DSP endpoint")
            .0;
        let applied = slots.ack.load(Acquire) == revision;
        let completed = word & PHASE == COMPLETED;
        let retired = if (applied || quiesced) && slots.retired_full.load(Acquire) {
            // SAFETY: ack/full synchronizes with RT writing the slot, and gate serializes consumers.
            let retired = unsafe { (&mut *slots.retired.get()).take() };
            slots.retired_full.store(false, Release);
            retired
        } else {
            None
        };
        let command = if quiesced && word & PHASE == READY {
            // SAFETY: Closed forbids new submissions, and the processing entry has quiesced.
            unsafe { (&mut *slots.command.get()).take() }
        } else {
            None
        };
        let previous_samples = gate
            .outcome
            .as_ref()
            .filter(|outcome| outcome.revision == revision)
            .map_or_else(
                || gate.metadata.as_ref().unwrap().active_samples,
                |outcome| outcome.previous_samples,
            );
        if applied && gate.active_revision != revision {
            let settings = gate.publication.as_mut().unwrap().settings.take();
            gate.active = settings;
            gate.active_revision = revision;
            gate.metadata = Some(metadata.clone());
        }
        if applied || quiesced {
            gate.outcome = Some(ApplyResult {
                revision,
                applied,
                switching: !completed && !quiesced,
                reason: (quiesced && !completed)
                    .then(|| reason.unwrap_or("音声が停止しました。").to_owned()),
                previous_samples,
                active_samples: metadata.active_samples,
                rate: gate.rate.unwrap(),
                profile: profile.name,
                source_shift_ms: profile.source_shift_ms,
                gap_ms: profile.gap_ms,
                preview,
            });
        }
        drop(gate);
        drop(command);
        drop(retired);
        if completed || quiesced {
            self.gate.lock().unwrap().publication = None;
        }
        failure
    }

    pub(crate) fn apply_result(&self, revision: u64) -> Option<(ApplyResult, bool)> {
        let gate = self.gate.lock().unwrap();
        gate.outcome
            .as_ref()
            .filter(|r| r.revision == revision)
            .map(|r| (r.clone(), gate.publication.is_none()))
    }
}

#[derive(Clone)]
pub(crate) struct RunningDspHandle {
    run: Arc<RunControl>,
    run_id: u64,
}

impl RunningDspHandle {
    pub(crate) fn reserve(&self, candidate: &DspSettings) -> Result<Option<Reservation>, String> {
        let mut gate = self.run.gate.lock().unwrap();
        let signals = &self.run.signals;
        let word = signals.word.fetch_or(0, Acquire);
        if self.run_id != self.run.id || word & (RUNNING | CLOSED | FAULT) != RUNNING {
            return Err("音声の状態が変わりました。停止後に再試行してください。".into());
        }
        let active = gate.active.as_ref().expect("Running without initial DSP");
        if active == candidate {
            return Ok(None);
        }
        let rate = gate.rate.unwrap();
        let mut route = gate.route.unwrap();
        let profile = loop {
            let preview_state = signals.preview_state.load(Acquire);
            let enabled = preview_state == 1;
            route.preview = if enabled {
                gate.route.unwrap().preview
            } else {
                None
            };
            let profile = profile_for(&self.run.profiles, active, candidate, rate, route);
            if route.backend != BackendKind::Cpal
                || signals
                    .preview_state
                    .compare_exchange(preview_state, preview_state, Acquire, Acquire)
                    .is_ok()
            {
                break profile;
            }
        };
        let Some(profile) = profile else {
            return Err("この DSP 変更は音声を停止してから保存してください。".into());
        };
        if gate.reservation.is_some() || gate.publication.is_some() {
            return Err("保存・反映処理中".into());
        }
        if word & BLOCKED != 0 || !matches!(word & PHASE, EMPTY | COMPLETED) {
            return Err("ライブ適用資格がありません。音声を停止してから保存してください。".into());
        }
        let revision = gate
            .revision
            .checked_add(1)
            .ok_or("DSP revisions exhausted")?;
        signals
            .word
            .compare_exchange(word, word & !PHASE, AcqRel, Acquire)
            .map_err(|_| "音声の状態が変わりました。停止後に再試行してください。")?;
        gate.revision = revision;
        gate.reservation = Some(revision);
        Ok(Some(Reservation {
            run: Arc::clone(&self.run),
            revision,
            rate,
            profile,
            route,
        }))
    }
}

pub(crate) struct Reservation {
    run: Arc<RunControl>,
    revision: u64,
    rate: u32,
    profile: Profile,
    route: Route,
}

impl Reservation {
    pub(crate) fn prepare(&self, settings: DspSettings) -> Result<PreparedDsp, String> {
        let metadata = (&settings).into();
        let chain =
            DspChain::with_sample_rate(settings.clone(), self.rate).map_err(|e| e.to_string())?;
        Ok(PreparedDsp {
            node: Box::new(ChainNode {
                revision: self.revision,
                prime: self.profile.prime,
                chain,
            }),
            settings,
            metadata,
        })
    }

    pub(crate) fn publish(self, prepared: PreparedDsp) -> Result<PublishedDsp, &'static str> {
        let mut gate = self.run.gate.lock().unwrap();
        let word = self.run.signals.word.fetch_or(0, Acquire);
        if gate.reservation != Some(self.revision) || word != RUNNING | EMPTY {
            return Err(publication_rejection(word));
        }
        let slots = &gate.endpoint.as_ref().unwrap().0;
        // SAFETY: gate owns the empty command until the release CAS publishes Ready.
        unsafe { *slots.command.get() = Some(prepared.node) };
        if let Err(observed) =
            self.run
                .signals
                .word
                .compare_exchange(word, word | READY, AcqRel, Acquire)
        {
            // SAFETY: publication failed; RT cannot access the unpublished payload.
            let unpublished = unsafe { (&mut *slots.command.get()).take() };
            drop(gate);
            drop(unpublished);
            return Err(publication_rejection(observed));
        }
        gate.reservation = None;
        gate.publication = Some(Publication {
            revision: self.revision,
            time: self.run.deadline_now(),
            settings: Some(prepared.settings),
            metadata: prepared.metadata,
            profile: self.profile,
            route: self.route,
        });
        Ok(PublishedDsp {
            run: Arc::clone(&self.run),
            revision: self.revision,
        })
    }
}

fn publication_rejection(word: u8) -> &'static str {
    if word & FAULT != 0 {
        "音声処理に障害が発生しました。"
    } else if word & REVOKED != 0 {
        "コールバック周期がライブ適用範囲を外れました。"
    } else {
        "音声が停止しました。"
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut gate = self.run.gate.lock().unwrap();
        if gate.reservation == Some(self.revision) {
            gate.reservation = None;
        }
    }
}

pub(crate) struct PreparedDsp {
    node: Box<ChainNode>,
    settings: DspSettings,
    metadata: DspMetadata,
}

pub(crate) struct PublishedDsp {
    pub(crate) run: Arc<RunControl>,
    pub(crate) revision: u64,
}

#[derive(Clone, Copy)]
enum Stage {
    Idle,
    Out,
    Prime,
    In,
    Silent,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RtPoint {
    Acquire,
    Install,
    Installed,
    Commit,
    Committed,
}

pub(crate) struct LiveDsp {
    endpoint: RtEndpoint,
    signals: Arc<RunSignals>,
    active: Box<ChainNode>,
    candidate: Option<Box<ChainNode>>,
    fade: usize,
    stage: Stage,
    position: usize,
    mute: MuteFader,
    #[cfg(test)]
    pub(crate) at: fn(RtPoint, &RunSignals),
}

impl LiveDsp {
    #[cfg(all(test, windows, feature = "asio"))]
    pub(crate) fn test_chain(&mut self) -> &mut DspChain {
        &mut self.active.chain
    }

    /// Call once, directly before the first valid DSP sample of a native callback.
    pub(crate) fn begin_callback(&mut self) -> bool {
        let word = self.signals.word.load(Acquire);
        if !processing(word) {
            return false;
        }
        if word == RUNNING | READY {
            if self.endpoint.0.retired_full.load(Acquire) || self.candidate.is_some() {
                self.signals.fault();
                return false;
            }
            #[cfg(test)]
            (self.at)(RtPoint::Acquire, &self.signals);
            match self
                .signals
                .word
                .compare_exchange(word, RUNNING | FADING, AcqRel, Acquire)
            {
                Ok(_) => {
                    // SAFETY: this endpoint alone consumes command after its successful acquire CAS.
                    self.candidate = unsafe { (&mut *self.endpoint.0.command.get()).take() };
                    self.stage = Stage::Out;
                    self.position = 0;
                }
                Err(observed) => return processing(observed),
            }
        }
        true
    }

    fn install(&mut self) -> bool {
        #[cfg(test)]
        (self.at)(RtPoint::Install, &self.signals);
        if self
            .signals
            .word
            .compare_exchange(RUNNING | FADING, RUNNING | INSTALLED, AcqRel, Acquire)
            .is_err()
        {
            return false;
        }
        let Some(candidate) = self.candidate.take() else {
            self.signals.fault();
            return false;
        };
        let old = std::mem::replace(&mut self.active, candidate);
        // SAFETY: capacity checked on acquire; no other writer and no consumer before full.
        unsafe { *self.endpoint.0.retired.get() = Some(old) };
        self.endpoint.0.retired_full.store(true, Release);
        self.stage = if self.active.prime == 0 {
            Stage::In
        } else {
            Stage::Prime
        };
        self.position = 0;
        #[cfg(test)]
        (self.at)(RtPoint::Installed, &self.signals);
        true
    }

    pub(crate) fn process<I: Sample, O: Sample>(
        &mut self,
        input: &[I],
        output: &mut [O],
        scratch: &mut [f64],
        convert: impl Fn(I, f64) -> O,
    ) -> Result<u64, ProcessError> {
        if matches!(self.stage, Stage::Idle) {
            return Ok(crate::audio::process_steady(
                &mut self.active.chain,
                &mut self.mute,
                input,
                output,
                scratch,
                convert,
            ));
        }
        let scratch = &mut scratch[..input.len()];
        let mut offset = 0;
        // At most Out, the first new sample, Prime, In, and Idle/Silent.
        let mut gains = [(0, Stage::Idle, 0); 5];
        let mut segments = 0;
        let mut first = false;
        let mut complete = false;
        while offset < input.len() {
            if matches!(self.stage, Stage::Out) && self.position == self.fade {
                first = self.install();
                if !first {
                    self.stage = Stage::Silent;
                }
            }
            let limit = match self.stage {
                Stage::Idle | Stage::Silent => input.len() - offset,
                Stage::Out | Stage::In => self.fade - self.position,
                Stage::Prime => self.active.prime - self.position,
            };
            let len = (input.len() - offset).min(if first { 1 } else { limit });
            let end = offset + len;
            if matches!(self.stage, Stage::Silent) {
                scratch[offset..end].fill(0.0);
            } else {
                if first && self.signals.word.load(Acquire) & FAULT != 0 {
                    output.fill(O::default());
                    return Err(ProcessError::Disabled);
                }
                self.active
                    .chain
                    .process_normalized(&input[offset..end], &mut scratch[offset..end]);
                if first {
                    first = false;
                    #[cfg(test)]
                    (self.at)(RtPoint::Commit, &self.signals);
                    if self.signals.word.fetch_or(0, Acquire) & FAULT != 0 {
                        output.fill(O::default());
                        return Err(ProcessError::Disabled);
                    }
                    #[cfg(test)]
                    (self.at)(RtPoint::Committed, &self.signals);
                    self.endpoint.0.ack.store(self.active.revision, Release);
                }
            }
            gains[segments] = (end, self.stage, self.position);
            segments += 1;
            offset = end;
            self.position += len;
            match self.stage {
                Stage::Prime if self.position == self.active.prime => {
                    self.stage = Stage::In;
                    self.position = 0;
                }
                Stage::In if self.position == self.fade => {
                    complete = true;
                    self.stage = Stage::Idle;
                    self.position = 0;
                }
                Stage::Idle | Stage::Silent => self.position = 0,
                _ => {}
            }
        }
        self.mute.apply(scratch);
        offset = 0;
        for (end, stage, position) in gains.into_iter().take(segments) {
            for index in offset..end {
                let tick = position + index - offset + 1;
                let gain = match stage {
                    Stage::Idle => 1.0,
                    Stage::Out => 1.0 - tick as f64 / self.fade as f64,
                    Stage::In => tick as f64 / self.fade as f64,
                    Stage::Prime | Stage::Silent => 0.0,
                };
                output[index] = if gain == 0.0 {
                    O::default()
                } else if gain == 1.0 {
                    convert(input[index], scratch[index])
                } else {
                    O::from_normalized(scratch[index] * gain)
                };
            }
            offset = end;
        }
        if complete {
            let _ = self.signals.word.compare_exchange(
                RUNNING | INSTALLED,
                RUNNING | COMPLETED,
                AcqRel,
                Acquire,
            );
        }
        Ok(input.iter().filter(|s| **s != I::default()).count() as u64)
    }
}

#[cfg(test)]
pub(crate) fn assert_mute_overlap_at_backend_boundary<T: Sample>(
    backend: BackendKind,
    unit: usize,
    process: impl Fn(Arc<RunControl>, LiveDsp, &mut [T]),
) {
    use std::cell::RefCell;
    thread_local! {
        static MUTE_AT_INSTALL: RefCell<Option<(Arc<Mute>, bool)>> = const { RefCell::new(None) };
    }

    for target in [false, true] {
        let options = Options {
            voice_enabled: false,
            ..Options::default()
        };
        let path = NativePath {
            format: "f32",
            rate: 48_000,
            frames: Some((1, 512)),
        };
        let route = Route {
            backend,
            input: path,
            main: path,
            preview: None,
        };
        let run = RunControl::test_with_profiles(&options, 48_000, &[route]);
        let control = Mute::shared();
        control.set_muted(target);
        let mut dsp = run
            .configure((&options).into(), 48_000, route, control.clone())
            .unwrap();
        let reference_control = Mute::shared();
        reference_control.set_muted(target);
        let mut reference = MuteFader::new(reference_control.clone(), 48_000);

        // Reverse the target and advance only 17 of 240 mute-ramp samples
        // before the live fade starts. Both retargets happen mid-ramp.
        control.set_muted(!target);
        reference_control.set_muted(!target);
        assert!(dsp.begin_callback());
        dsp.process(
            &[0.25; 17],
            &mut [0.0; 17],
            &mut [0.0; 17],
            crate::audio::preserve_sample,
        )
        .unwrap();
        reference.apply(&mut [0.25; 17]);
        assert!(run.publish_running(|| {}));
        let mut candidate = DspSettings::from(&options);
        candidate.pitch.semitones = 1.0;
        let change = run.test_publish(candidate);
        MUTE_AT_INSTALL.with(|hook| *hook.borrow_mut() = Some((control, target)));
        dsp.at = |point, _| {
            if point == RtPoint::Installed {
                MUTE_AT_INSTALL.with(|hook| {
                    let hook = hook.borrow();
                    let (mute, target) = hook.as_ref().unwrap();
                    mute.set_muted(*target);
                });
            }
        };

        let mut observed = [T::default(); 512];
        process(run.clone(), dsp, &mut observed);
        MUTE_AT_INSTALL.with(|hook| hook.borrow_mut().take());
        run.maintain(false, None);
        assert!(run
            .apply_result(change.revision)
            .is_some_and(|(ack, done)| ack.applied && done));

        let mut expected = [0.25; 512];
        for (index, block) in expected.chunks_mut(unit).enumerate() {
            let start = index * unit;
            if (start..start + block.len()).contains(&144) {
                reference_control.set_muted(target);
            }
            reference.apply(block);
            for (index, sample) in block.iter_mut().enumerate() {
                let tick = start + index + 1;
                let envelope = match tick {
                    1..=144 => 1.0 - tick as f64 / 144.0,
                    145..=288 => (tick - 144) as f64 / 144.0,
                    _ => 1.0,
                };
                *sample *= envelope;
            }
        }
        for (index, (actual, expected)) in observed.into_iter().zip(expected).enumerate() {
            assert!(
                actual == T::from_normalized(expected),
                "{backend:?}, target {target}, unit {unit}, sample {index}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::preserve_sample,
        dsp::test_alloc::{COUNT, DEALLOCATIONS},
    };

    fn fixture() -> (Arc<RunControl>, LiveDsp, Arc<Mute>, DspSettings) {
        let options = Options {
            voice_enabled: false,
            ..Options::default()
        };
        let mute = Mute::shared();
        let native = NativePath {
            format: "f32",
            rate: 48_000,
            frames: Some((1, 512)),
        };
        let route = Route {
            backend: BackendKind::Cpal,
            input: native,
            main: native,
            preview: Some(native),
        };
        let run = RunControl::test_with_profiles(
            &options,
            48_000,
            &[
                route,
                Route {
                    preview: None,
                    ..route
                },
            ],
        );
        let dsp = run
            .configure((&options).into(), 48_000, route, mute.clone())
            .unwrap();
        let mut candidate = DspSettings::from(&options);
        candidate.pitch.semitones = 1.0;
        (run, dsp, mute, candidate)
    }

    fn running(run: &Arc<RunControl>) -> RunningDspHandle {
        assert!(run.publish_running(|| {}));
        run.observation(|phase, handle, rate, _, _| {
            assert_eq!(phase, "running");
            assert_eq!(rate, Some(48_000));
            handle.unwrap()
        })
    }

    fn stage(handle: &RunningDspHandle, settings: DspSettings) -> PublishedDsp {
        let reservation = handle.reserve(&settings).unwrap().unwrap();
        let node = reservation.prepare(settings).unwrap();
        reservation.publish(node).unwrap()
    }

    fn audio(runtime: &mut LiveDsp, output: &mut [f64]) {
        assert!(output.len() <= 512);
        let input = [0.25; 512];
        let mut scratch = [0.0; 512];
        COUNT.with(|count| count.set(Some(0)));
        DEALLOCATIONS.with(|count| count.set(Some(0)));
        if runtime.begin_callback() {
            runtime
                .process(
                    &input[..output.len()],
                    output,
                    &mut scratch,
                    preserve_sample,
                )
                .unwrap();
        } else {
            output.fill(0.0);
        }
        assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
        assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
    }

    #[test]
    fn fault_before_running_never_exposes_capability() {
        let (run, _, _, _) = fixture();
        run.signals.fault();
        run.observation(|phase, handle, _, _, _| {
            assert_eq!(phase, "opening");
            assert!(handle.is_none());
        });
        assert!(!run.publish_running(|| {}));
        run.observation(|phase, handle, _, _, _| {
            assert_eq!(phase, "stopping");
            assert!(handle.is_none());
        });

        let (run, _, _, candidate) = fixture();
        run.signals.revoke();
        let handle = running(&run);
        assert!(handle.reserve(&candidate).is_err());
        assert!(!run.closed());
    }

    #[test]
    fn a_fault_after_running_closes_admission_before_the_worker_polls() {
        let (run, _, _, candidate) = fixture();
        let handle = running(&run);
        run.signals.fault();
        run.observation(|phase, handle, _, _, _| {
            assert_eq!(phase, "stopping");
            assert!(handle.is_none());
        });
        assert!(!run.closed());
        assert!(handle.reserve(&candidate).is_err());
        assert!(run.maintain(false, None).is_some());
        assert!(run.closed());
    }

    #[test]
    fn close_rejects_old_reservation_and_handle_even_after_another_run_starts() {
        let (run, _, _, candidate) = fixture();
        let handle = running(&run);
        let reservation = handle.reserve(&candidate).unwrap().unwrap();
        let prepared = reservation.prepare(candidate.clone()).unwrap();
        run.stop();
        let (next, _, _, _) = fixture();
        let new_handle = running(&next);
        assert_ne!(handle.run_id, new_handle.run_id);
        assert!(reservation.publish(prepared).is_err());
        assert!(handle.reserve(&candidate).is_err());
        assert_eq!(next.metadata().unwrap().0, 0);
    }

    #[test]
    fn fade_crosses_block_boundaries_and_retirement_precedes_next_reservation() {
        let (run, mut dsp, _, candidate) = fixture();
        let handle = running(&run);
        assert!(handle.reserve(&run.active_settings()).unwrap().is_none());
        let transaction = stage(&handle, candidate.clone());
        let mut output = [0.0; 320];
        for block in [0..17, 17..143, 143..144, 144..145] {
            audio(&mut dsp, &mut output[block]);
        }
        assert_eq!(run.maintain(false, None), None);
        let (ack, terminal) = run.apply_result(transaction.revision).unwrap();
        assert!(ack.applied && ack.switching && !terminal);
        assert!(handle
            .reserve(&DspSettings::from(&Options::default()))
            .is_err());
        assert_eq!(run.metadata().unwrap().0, 1);
        audio(&mut dsp, &mut output[145..]);
        assert_eq!(run.maintain(false, None), None);
        let (ack, terminal) = run.apply_result(transaction.revision).unwrap();
        assert!(ack.applied && !ack.switching && terminal);
        for (index, observed) in output.into_iter().enumerate() {
            let gain = match index {
                0..=143 => 1.0 - (index + 1) as f64 / 144.0,
                144..=287 => (index - 143) as f64 / 144.0,
                _ => 1.0,
            };
            assert_eq!(observed, 0.25 * gain, "sample {index}");
        }
        assert!(handle.reserve(&candidate).unwrap().is_none());
    }

    #[test]
    fn revocation_before_install_cancels_and_no_candidate_reaches_output() {
        let (run, mut dsp, _, candidate) = fixture();
        let handle = running(&run);
        let transaction = stage(&handle, candidate);
        let mut output = [1.0; 144];
        audio(&mut dsp, &mut output);
        assert_eq!(output[143], 0.0);
        run.signals.revoke();
        audio(&mut dsp, &mut output);
        assert!(output.iter().all(|&sample| sample == 0.0));
        assert!(run.maintain(false, None).is_some());
        run.maintain(true, Some("period changed"));
        let (result, terminal) = run.apply_result(transaction.revision).unwrap();
        assert!(!result.applied && terminal);
        assert_eq!(result.reason.as_deref(), Some("period changed"));
        assert_eq!(run.metadata().unwrap().0, 0);
    }

    #[test]
    fn timeout_and_completed_use_the_same_commit_point() {
        for complete_first in [true, false] {
            let (run, mut dsp, _, candidate) = fixture();
            let handle = running(&run);
            let transaction = stage(&handle, candidate);
            audio(&mut dsp, &mut [0.0; 145]);
            run.gate.lock().unwrap().publication.as_mut().unwrap().time =
                Instant::now() - Duration::from_secs(3);
            if complete_first {
                audio(&mut dsp, &mut [0.0; 143]);
            }
            let timeout = run.maintain(false, None);
            assert_eq!(timeout.is_none(), complete_first);
            if !complete_first {
                assert!(run.closed());
                run.maintain(true, timeout);
            }
            let (ack, terminal) = run.apply_result(transaction.revision).unwrap();
            assert!(ack.applied && terminal && !ack.switching);
            assert_eq!(ack.reason.is_none(), complete_first);
        }
    }

    #[test]
    fn full_mute_and_mute_history_continue_across_swap() {
        let (run, mut dsp, mute, candidate) = fixture();
        let handle = running(&run);
        mute.set_muted(true);
        audio(&mut dsp, &mut [0.0; 512]);
        stage(&handle, candidate);
        let mut output = [1.0; 290];
        audio(&mut dsp, &mut output);
        assert!(output.iter().all(|&sample| sample.to_bits() == 0));
        mute.set_muted(false);
        audio(&mut dsp, &mut output);
        assert_eq!(output[0], 0.25 / 240.0);
        assert_eq!(output[289], 0.25);
    }

    #[test]
    fn stop_revoke_and_preview_fault_respect_the_install_commit_order() {
        type Injection = fn(RtPoint, &RunSignals);
        let cases: [(Injection, bool, bool); 4] = [
            (
                |point, signals| {
                    if point == RtPoint::Install {
                        signals.revoke();
                    }
                },
                false,
                false,
            ),
            (
                |point, signals| {
                    if point == RtPoint::Installed {
                        signals.revoke();
                    }
                },
                true,
                false,
            ),
            (
                |point, signals| {
                    if point == RtPoint::Installed {
                        signals.word.fetch_or(CLOSED, AcqRel);
                    }
                },
                true,
                false,
            ),
            (
                |point, signals| {
                    if point == RtPoint::Installed {
                        signals.disable_preview();
                    }
                },
                true,
                true,
            ),
        ];
        for (inject, applied, completed) in cases {
            let (run, mut dsp, _, settings) = fixture();
            run.signals.enable_preview();
            let handle = running(&run);
            let change = stage(&handle, settings);
            dsp.at = inject;
            let mut output = [0.0; 512];
            audio(&mut dsp, &mut output);
            assert_eq!(output[143], 0.0);
            assert_eq!(output[144] > 0.0, applied);
            assert_eq!(
                run.signals.word.load(Acquire) & PHASE == COMPLETED,
                completed
            );
            if !completed {
                run.stop();
            }
            run.maintain(!completed, None);
            let (result, terminal) = run.apply_result(change.revision).unwrap();
            assert_eq!(result.applied, applied);
            assert!(terminal);
        }
    }

    #[test]
    fn preview_route_is_checked_on_reserve_and_pinned_through_publish() {
        let (reference, _, mute, settings) = fixture();
        let route = reference.gate.lock().unwrap().route.unwrap();
        let options = Options {
            voice_enabled: false,
            ..Options::default()
        };
        for match_preview in [false, true] {
            let verified = if match_preview {
                route
            } else {
                Route {
                    preview: None,
                    ..route
                }
            };
            let run = RunControl::test_with_profiles(&options, 48_000, &[verified]);
            let mut dsp = run
                .configure((&options).into(), 48_000, route, mute.clone())
                .unwrap();
            run.signals.enable_preview();
            let handle = running(&run);
            let initial = handle.reserve(&settings);
            assert_eq!(initial.is_ok(), match_preview);
            run.signals.disable_preview();
            let reserved = if match_preview {
                initial
            } else {
                handle.reserve(&settings)
            };
            let reservation = reserved.unwrap().unwrap();
            let prepared = reservation.prepare(settings.clone()).unwrap();
            let change = reservation.publish(prepared).unwrap();
            audio(&mut dsp, &mut [0.0; 288]);
            run.maintain(false, None);
            let (result, terminal) = run.apply_result(change.revision).unwrap();
            assert!(result.applied && terminal);
            assert_eq!(result.preview, match_preview);
        }
    }

    #[test]
    fn high_cold_start_transition_feeds_the_same_input_as_a_fresh_wet_chain() {
        let (run, mut live, mute, mut wet) = fixture();
        let handle = running(&run);
        let neutral = run.active_settings();
        wet.voice_enabled = true;
        wet.pitch.semitones = 3.0;
        wet.pitch.algorithm = crate::pitch::PitchAlgorithm::Pvsola;
        assert!(wet.pitch.active_latency(true) > 1200);

        let run_transition = |live: &mut LiveDsp, from: usize, to: DspSettings| {
            let change = stage(&handle, to.clone());
            let input: Vec<_> = (from..from + 8192)
                .map(|i| 0.15 * (i as f64 * std::f64::consts::TAU * 220.0 / 48_000.0).sin())
                .collect();
            let mut actual = vec![0.0; input.len()];
            let mut expected = vec![0.0; input.len() - 144];
            let mut reference =
                crate::audio::AudioProcessor::new(48_000, 127, to, mute.clone()).unwrap();
            for (source, output) in input.chunks(127).zip(actual.chunks_mut(127)) {
                let mut scratch = [0.0; 127];
                assert!(live.begin_callback());
                live.process(source, output, &mut scratch, preserve_sample)
                    .unwrap();
            }
            for (source, output) in input[144..].chunks(127).zip(expected.chunks_mut(127)) {
                reference.process_block(source, output).unwrap();
            }
            assert_eq!(actual[143], 0.0);
            assert_eq!(&actual[288..], &expected[144..]);
            assert!(actual
                .iter()
                .all(|sample| sample.is_finite() && sample.abs() <= 1.0));
            assert!(actual[7000..].iter().any(|sample| sample.abs() > 0.01));
            run.maintain(false, None);
            assert!(run.apply_result(change.revision).unwrap().1);
        };

        run_transition(&mut live, 0, wet);
        run_transition(&mut live, 8192, neutral);
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn release_profiles_measure_backend_recovery_clicks_and_source_sequence() {
        const RATE: usize = 48_000;
        const WARMUP: usize = 12_288;
        const TAIL: usize = 12_288;
        const HALF_FADE: usize = 144;
        const WINDOW: usize = 48;

        fn settings(path: usize, trim: bool) -> DspSettings {
            let mut settings = DspSettings::from(&Options::default());
            if path != 0 {
                settings.pitch.semitones = 3.0;
            }
            if path == 2 {
                settings.pitch.windows.synthesis = 2048;
            }
            if trim {
                settings.eq.enabled = true;
                settings.eq.output_db = -3.0;
            }
            settings
        }
        fn rms<T: Sample>(samples: &[T]) -> f64 {
            (samples
                .iter()
                .map(|sample| sample.normalized().powi(2))
                .sum::<f64>()
                / samples.len() as f64)
                .sqrt()
        }
        fn first_recovery<T: Sample>(samples: &[T], threshold: f64) -> usize {
            samples
                .chunks_exact(WINDOW)
                .collect::<Vec<_>>()
                .windows(3)
                .position(|windows| windows.iter().all(|window| rms(window) >= threshold))
                .unwrap()
                * WINDOW
        }
        fn max_step<T: Sample>(samples: &[T]) -> f64 {
            samples
                .windows(2)
                .map(|pair| (pair[1].normalized() - pair[0].normalized()).abs())
                .fold(0.0, f64::max)
        }
        type Render = fn(Route, DspSettings, &[f64], Option<(usize, DspSettings)>) -> Vec<Vec<f64>>;

        fn sequence(profile: &VerifiedTransition, render: Render) -> Vec<[usize; 3]> {
            let ramp: Vec<_> = (0..WARMUP + TAIL)
                .map(|id| (id + 1) as f64 / 32_768.0)
                .collect();
            let actual = render(
                profile.route,
                settings(0, false),
                &ramp,
                Some((WARMUP, settings(0, true))),
            );
            let gain = crate::dsp::gain::amplitude(-3.0);
            let expected: Vec<f64> = ramp
                .iter()
                .enumerate()
                .map(|(id, value)| {
                    fn quantize(format: &str, value: f64) -> f64 {
                        match format {
                            "f32" => f64::from(value as f32),
                            "i32" => i32::from_normalized(value).normalized(),
                            _ => unreachable!(),
                        }
                    }
                    let source = quantize(profile.route.input.format, *value);
                    let relative = id.checked_sub(WARMUP);
                    let result = match relative {
                        None => source,
                        Some(i) if i < HALF_FADE => {
                            source * (1.0 - (i + 1) as f64 / HALF_FADE as f64)
                        }
                        Some(i) if i < HALF_FADE * 2 => {
                            source * gain * ((i - HALF_FADE + 1) as f64 / HALF_FADE as f64)
                        }
                        Some(_) => source * gain,
                    };
                    quantize(profile.route.main.format, result)
                })
                .collect();
            assert!(
                actual[0] == expected,
                "main remapped, repeated, or skipped a source ID"
            );
            let reference = render(profile.route, settings(0, false), &expected, None);
            for (channel, (actual, reference)) in actual.iter().zip(&reference).enumerate() {
                assert_eq!(actual.len(), ramp.len());
                assert!(
                    actual == reference,
                    "output {channel} changed sequence across publish"
                );
            }
            let timeline = render(profile.route, settings(0, false), &ramp, None);
            timeline
                .into_iter()
                .map(|samples| {
                    [WARMUP, WARMUP + HALF_FADE, WARMUP + HALF_FADE * 2]
                        .map(|input| samples.partition_point(|sample| *sample < ramp[input]))
                })
                .collect()
        }

        fn cold_signal<T: Sample>(
            settings: DspSettings,
            source: &[f64],
            install_sample: usize,
        ) -> Vec<f64> {
            // Start the candidate's DSP state at the install sample. Put its
            // quantized output on the same transport schedule as the switch.
            let mut dsp =
                crate::audio::AudioProcessor::new(RATE as u32, 512, settings, Mute::shared())
                    .unwrap();
            let mut quantized = [T::default(); 512];
            let mut rendered = [T::default(); 512];
            let mut signal = vec![0.0; source.len()];
            for (input, output) in source[install_sample..]
                .chunks(512)
                .zip(signal[install_sample..].chunks_mut(512))
            {
                let count = input.len();
                for (dest, sample) in quantized.iter_mut().zip(input) {
                    *dest = T::from_normalized(*sample);
                }
                dsp.process_block(&quantized[..count], &mut rendered[..count])
                    .unwrap();
                for (dest, sample) in output.iter_mut().zip(&rendered) {
                    *dest = sample.normalized();
                }
            }
            signal
        }

        fn evaluate(profile: &VerifiedTransition, render: Render) {
            let boundaries = sequence(profile, render);
            let mut measured = 0;
            let mut max_cold = 0;
            let mut max_gap = 0;
            let mut max_added_gap = 0;
            for material in 0..3 {
                let input: Vec<f64> = (0..WARMUP + TAIL)
                    .map(|tick| {
                        let t = tick as f64 / RATE as f64;
                        let rad = std::f64::consts::TAU * t;
                        match material {
                            0 => 10.0f64.powf(-18.0 / 20.0) * (440.0 * rad).sin(),
                            1 => 10.0f64.powf(-6.0 / 20.0) * (1000.0 * rad).sin(),
                            _ => {
                                (0.18 * (140.0 * rad).sin()
                                    + 0.08 * (280.0 * rad).sin()
                                    + 0.04 * (420.0 * rad).sin())
                                    * (0.9 + 0.1 * (5.0 * rad).sin())
                                    + if tick % 2093 < 48 {
                                        0.02 * (6500.0 * rad).sin()
                                    } else {
                                        0.0
                                    }
                            }
                        }
                    })
                    .collect();
                let steady: Vec<_> = (0..6)
                    .map(|state| {
                        render(
                            profile.route,
                            settings(state / 2, state % 2 == 1),
                            &input,
                            None,
                        )
                    })
                    .collect();
                for old in 0..6 {
                    for new in 0..6 {
                        if old == new || (old / 2 != new / 2 && old >= 2 && new >= 2) {
                            continue;
                        }
                        let old_settings = settings(old / 2, old % 2 == 1);
                        let new_settings = settings(new / 2, new % 2 == 1);
                        let actual = render(
                            profile.route,
                            old_settings,
                            &input,
                            Some((WARMUP, new_settings.clone())),
                        );
                        let install = WARMUP + HALF_FADE;
                        let cold_input = match profile.route.main.format {
                            "f32" => cold_signal::<f32>(new_settings, &input, install),
                            "i32" => cold_signal::<i32>(new_settings, &input, install),
                            _ => unreachable!(),
                        };
                        let cold = render(profile.route, settings(0, false), &cold_input, None);
                        for (channel, (actual, cold)) in actual.iter().zip(&cold).enumerate() {
                            let [start, swap, end] = boundaries[channel];
                            let transition = &actual[start..];
                            let cold = &cold[swap..];
                            let label = (profile.profile.name, channel, material, old, new);
                            assert_eq!(
                                rms(&actual[..start - 4]),
                                rms(&steady[old][channel][..start - 4]),
                                "{label:?}"
                            );
                            assert!(
                                transition
                                    .iter()
                                    .all(|sample| sample.normalized().abs() < 1.0),
                                "unexpected clipping: {label:?}"
                            );
                            let steady_rms = rms(&steady[new][channel][input.len() - 4800..]);
                            assert!(
                                steady_rms >= 10.0f64.powf(-36.0 / 20.0),
                                "insufficient steady RMS: {label:?}, rms={steady_rms}"
                            );
                            let threshold = steady_rms * 10.0f64.powf(-3.0 / 20.0);
                            let cold_delay = first_recovery(&cold, threshold);
                            let gap = swap - start + first_recovery(&actual[swap..], threshold);
                            measured += 1;
                            max_cold = max_cold.max(cold_delay);
                            max_gap = max_gap.max(gap);
                            max_added_gap = max_added_gap.max(gap.saturating_sub(cold_delay));
                            assert!(
                                gap <= cold_delay + 480,
                                "{label:?}: cold={cold_delay} gap={gap}"
                            );
                            if new < 4 && cold_delay <= 1200 {
                                assert!(gap <= 1200, "{label:?}: {gap}");
                            }
                            for window in transition[gap..gap + 960].chunks_exact(WINDOW) {
                                assert!(
                                    rms(window) > steady_rms * 0.1,
                                    "{label:?}: dropout after recovery"
                                );
                            }
                            for center in [start, swap, end] {
                                let steady_step =
                                    max_step(&steady[old][channel][center - 960..center + 960])
                                        .max(max_step(
                                            &steady[new][channel][center - 960..center + 960],
                                        ));
                                assert!(
                                    max_step(&actual[center - WINDOW..center + WINDOW])
                                        <= steady_step + 0.02,
                                    "click: {label:?}, output sample={center}"
                                );
                            }
                            if material == 1 {
                                assert!(max_step(&actual[swap - 1..=swap]) <= 0.05, "{label:?}");
                            }
                        }
                    }
                }
            }
            assert!(
                max_cold > 1200,
                "expected the long window to exceed 25 ms cold"
            );
            eprintln!(
                "{}: {measured} transitions; max cold {:.2} ms, max gap {:.2} ms, max added gap {:.2} ms",
                profile.profile.name, max_cold as f64 / 48.0, max_gap as f64 / 48.0,
                max_added_gap as f64 / 48.0
            );
        }

        for profile in VERIFIED_TRANSITIONS {
            match profile.route.backend {
                #[cfg(feature = "cpal-backend")]
                BackendKind::Cpal => evaluate(profile, crate::cpal_backend::render_profile),
                #[cfg(all(windows, feature = "asio"))]
                BackendKind::Asio => evaluate(profile, crate::asio::render_profile),
                BackendKind::Auto => unreachable!(),
                #[allow(unreachable_patterns)]
                _ => {}
            }
        }
    }

    #[test]
    fn ten_thousand_commands_cross_threads_in_revision_order() {
        let (run, mut dsp, _, candidate) = fixture();
        let handle = running(&run);
        let original = run.active_settings();
        let (send, receive) = std::sync::mpsc::sync_channel::<u64>(0);
        let (done, ack) = std::sync::mpsc::sync_channel(0);
        let rt = std::thread::spawn(move || {
            while let Ok(revision) = receive.recv() {
                audio(&mut dsp, &mut [0.0; 288]);
                assert_eq!(dsp.active.revision, revision);
                done.send(revision).unwrap();
            }
            dsp
        });
        for revision in 1..=10_000 {
            let settings = if revision % 2 == 0 {
                &original
            } else {
                &candidate
            };
            let transaction = stage(&handle, settings.clone());
            assert_eq!(transaction.revision, revision);
            send.send(revision).unwrap();
            assert_eq!(ack.recv().unwrap(), revision);
            run.maintain(false, None);
            assert_eq!(run.metadata().unwrap().0, revision);
            assert!(run.gate.lock().unwrap().publication.is_none());
        }
        run.stop();
        drop(send);
        drop(rt.join().unwrap());
    }
}
