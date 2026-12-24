use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, ErrorKind, FromSample, SampleFormat, SizedSample, Stream, SupportedStreamConfig,
    SupportedStreamConfigRange,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
// Opening every device to list its formats is slow, so reuse the answer for a while.
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
const STALL_TIMEOUT: Duration = Duration::from_secs(3);
const BUFFER_MILLISECONDS: usize = 250;

pub struct Capture {
    host: cpal::Host,
    devices: BTreeMap<String, InputDevice>,
    streams: BTreeMap<String, InputStream>,
    last_scan: Option<Instant>,
    probed: HashMap<String, Instant>,
    retry_after: BTreeMap<String, Instant>,
    pub issues: HashMap<String, &'static str>,
    pub scan_issue: Option<&'static str>,
}

struct InputDevice {
    device: Device,
    name: String,
    configs: Vec<SupportedStreamConfig>,
}

struct InputStream {
    _stream: Stream,
    reader: Reader,
    failed: Arc<AtomicBool>,
    received_samples: Arc<AtomicBool>,
    last_data: Instant,
}

#[derive(Clone)]
pub struct Reader {
    ring: Arc<AudioRing>,
    channels: usize,
    rate: u32,
}

struct AudioRing {
    samples: Box<[AtomicU32]>,
    channels: usize,
    capacity: usize,
    read_at: AtomicUsize,
    written_at: AtomicUsize,
    largest_push: AtomicUsize,
    // Readers may be cloned, so serialize their consumption. The producer never locks.
    reader_lock: Mutex<()>,
}

impl Capture {
    pub fn new() -> Self {
        Self {
            host: cpal::default_host(),
            devices: BTreeMap::new(),
            streams: BTreeMap::new(),
            last_scan: None,
            probed: HashMap::new(),
            retry_after: BTreeMap::new(),
            issues: HashMap::new(),
            scan_issue: None,
        }
    }

    pub fn force_scan(&mut self) {
        self.last_scan = None;
        self.probed.clear();
    }

    pub fn devices(&self) -> Vec<(String, String, usize)> {
        self.devices
            .iter()
            .map(|(id, device)| {
                let channels = self.streams.get(id).map_or_else(
                    || usize::from(device.configs[0].channels()),
                    |stream| stream.reader.channels,
                );
                (id.clone(), device.name.clone(), channels)
            })
            .collect()
    }

    pub fn tick(&mut self, wanted: &[String]) {
        let now = Instant::now();
        self.issues.retain(|id, _| wanted.contains(id));
        self.streams.retain(|id, stream| {
            if stream.received_samples.swap(false, Ordering::Relaxed) {
                stream.last_data = now;
                self.issues.remove(id);
            }
            if !wanted.contains(id) {
                return false;
            }
            if stream.failed.load(Ordering::Relaxed)
                || now.duration_since(stream.last_data) >= STALL_TIMEOUT
            {
                self.issues.insert(
                    id.clone(),
                    "Ljudingången slutade lämna ljud. Appen försöker ansluta igen.",
                );
                self.retry_after.insert(id.clone(), now + POLL_INTERVAL);
                return false;
            }
            true
        });
        self.retry_after
            .retain(|id, until| *until > now && wanted.contains(id));

        if self
            .last_scan
            .is_none_or(|last| now.duration_since(last) >= POLL_INTERVAL)
        {
            self.last_scan = Some(now);
            self.scan(wanted, now);
        }

        for id in wanted {
            if self.streams.contains_key(id) || self.retry_after.contains_key(id) {
                continue;
            }
            let Some(input) = self.devices.get(id) else {
                continue;
            };
            match InputStream::open(input) {
                Ok(stream) => {
                    self.streams.insert(id.clone(), stream);
                }
                Err(error) => {
                    self.issues
                        .insert(id.clone(), input_error_hint(error.kind()));
                    self.retry_after.insert(id.clone(), now + STALL_TIMEOUT);
                }
            }
        }
    }

    fn scan(&mut self, wanted: &[String], now: Instant) {
        let devices = match self.host.devices() {
            Ok(devices) => devices,
            Err(error) => {
                self.scan_issue = Some(input_error_hint(error.kind()));
                return;
            }
        };
        self.scan_issue = None;

        let mut found = BTreeMap::new();
        let mut probed = HashMap::new();
        for device in devices {
            let Ok(id) = device.id() else {
                continue;
            };
            let id = id.to_string();
            if probed.contains_key(&id) {
                continue;
            }
            let last_probe = self.probed.get(&id).copied();

            // ALSA may refuse a second open for probing while we already capture.
            if self.streams.contains_key(&id)
                && let Some(input) = self.devices.remove(&id)
            {
                probed.insert(id.clone(), last_probe.unwrap_or(now));
                found.insert(id, input);
                continue;
            }

            // A wanted device that is not open yet may just have become available.
            if let Some(at) = last_probe
                && !probe_due(at, now, wanted.contains(&id))
            {
                probed.insert(id.clone(), at);
                if let Some(input) = self.devices.remove(&id) {
                    found.insert(id, input);
                }
                continue;
            }
            probed.insert(id.clone(), now);

            // Some hosts can provide the default even if listing supported formats fails.
            let configs = input_configs(
                device.default_input_config().ok(),
                device.supported_input_configs().into_iter().flatten(),
            );
            if configs.is_empty() {
                continue;
            }
            let name = device
                .description()
                .map(|description| description.name().to_owned())
                .unwrap_or_else(|_| id.clone());
            found.insert(
                id,
                InputDevice {
                    device,
                    name,
                    configs,
                },
            );
        }

        self.streams.retain(|id, _| found.contains_key(id));
        self.issues.retain(|id, _| found.contains_key(id));
        self.devices = found;
        self.probed = probed;
    }

    pub fn readers(&self) -> HashMap<String, Reader> {
        self.streams
            .iter()
            .map(|(id, stream)| (id.clone(), stream.reader.clone()))
            .collect()
    }
}

fn probe_due(last: Instant, now: Instant, waiting: bool) -> bool {
    waiting || now.duration_since(last) >= PROBE_INTERVAL
}

fn input_error_hint(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::PermissionDenied => {
            "Ge Mötessändare åtkomst till mikrofonen i datorns integritetsinställningar."
        }
        ErrorKind::DeviceBusy => "Ljudingången är upptagen. Stäng andra program som använder den.",
        ErrorKind::UnsupportedConfig | ErrorKind::InvalidInput => {
            "Ljudenhetens format stöds inte. Kontrollera enhetens ljudinställningar."
        }
        ErrorKind::DeviceNotAvailable => {
            "Ljudenheten är frånkopplad. Anslut den igen eller välj en annan ljudingång."
        }
        _ => {
            "Datorns ljudingång kunde inte öppnas. Kontrollera enhetens anslutning och datorns ljudinställningar."
        }
    }
}

impl Reader {
    pub fn same_stream(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.ring, &other.ring)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Frames to queue before playback starts, so that a full callback period
    /// can pass without an underrun. Ordinary periods fit in the usual 30 ms.
    pub fn prebuffer_frames(&self) -> usize {
        let rate = self.rate as usize;
        let normal = rate * 30 / 1000;
        let period = self.ring.largest_push.load(Ordering::Relaxed);
        if period <= 2 * normal {
            return normal;
        }
        (period + rate / 50).min(self.ring.capacity * 3 / 4)
    }

    pub fn queued_frames(&self) -> Option<usize> {
        let _reader = self.ring.reader_lock.lock().ok()?;
        let read = self.ring.read_at.load(Ordering::Relaxed);
        let written = self.ring.written_at.load(Ordering::Acquire);
        Some(written.wrapping_sub(read))
    }

    pub fn read(&self, frames: usize) -> Option<(Vec<f32>, usize, u32)> {
        let samples = self.ring.read(frames)?;
        Some((samples, self.channels, self.rate))
    }
}

impl AudioRing {
    fn new(channels: usize, minimum_frames: usize) -> Self {
        let capacity = minimum_frames
            .max(1)
            .checked_next_power_of_two()
            .unwrap_or(1);
        let total = capacity.checked_mul(channels).unwrap_or(0);
        let capacity = if total == 0 { 0 } else { capacity };
        Self {
            samples: (0..total).map(|_| AtomicU32::new(0)).collect(),
            channels,
            capacity,
            read_at: AtomicUsize::new(0),
            written_at: AtomicUsize::new(0),
            largest_push: AtomicUsize::new(0),
            reader_lock: Mutex::new(()),
        }
    }

    // Only the CPAL data callback calls push. Release/Acquire transfers the complete frames.
    fn push<T: Copy>(&self, input: &[T])
    where
        f32: FromSample<T>,
    {
        if self.channels == 0 || self.capacity == 0 {
            return;
        }
        let written = self.written_at.load(Ordering::Relaxed);
        let read = self.read_at.load(Ordering::Acquire);
        let available = self.capacity - written.wrapping_sub(read);
        let received = input.len() / self.channels;
        self.largest_push.fetch_max(received, Ordering::Relaxed);
        let frames = received.min(available);
        let start = written & (self.capacity - 1);
        let first = frames.min(self.capacity - start) * self.channels;
        let offset = start * self.channels;
        let last = frames * self.channels - first;
        for (slot, &sample) in self.samples[offset..offset + first]
            .iter()
            .chain(&self.samples[..last])
            .zip(input)
        {
            let sample = f32::from_sample_(sample);
            let sample = if sample.is_finite() { sample } else { 0.0 };
            slot.store(sample.to_bits(), Ordering::Relaxed);
        }
        self.written_at
            .store(written.wrapping_add(frames), Ordering::Release);
    }

    fn read(&self, frames: usize) -> Option<Vec<f32>> {
        if self.channels == 0 || self.capacity == 0 {
            return Some(Vec::new());
        }
        let _reader = self.reader_lock.lock().ok()?;
        let read = self.read_at.load(Ordering::Relaxed);
        let written = self.written_at.load(Ordering::Acquire);
        let frames = frames.min(written.wrapping_sub(read));
        let start = read & (self.capacity - 1);
        let first = frames.min(self.capacity - start) * self.channels;
        let offset = start * self.channels;
        let last = frames * self.channels - first;
        let samples = self.samples[offset..offset + first]
            .iter()
            .chain(&self.samples[..last])
            .map(|slot| f32::from_bits(slot.load(Ordering::Relaxed)))
            .collect();
        self.read_at
            .store(read.wrapping_add(frames), Ordering::Release);
        Some(samples)
    }
}

fn input_configs(
    default: Option<SupportedStreamConfig>,
    ranges: impl IntoIterator<Item = SupportedStreamConfigRange>,
) -> Vec<SupportedStreamConfig> {
    let preferred_rate = default
        .as_ref()
        .map(SupportedStreamConfig::sample_rate)
        .filter(|&rate| rate > 0)
        .unwrap_or(48_000);
    let mut configs = Vec::new();
    if let Some(config) = default.filter(|config| {
        config.channels() > 0 && config.sample_rate() > 0 && pcm(config.sample_format())
    }) {
        configs.push(config);
    }
    configs.extend(ranges.into_iter().filter_map(|range| {
        if range.channels() == 0
            || !pcm(range.sample_format())
            || range.min_sample_rate() > range.max_sample_rate()
            || range.max_sample_rate() == 0
        {
            return None;
        }
        let rate = preferred_rate.clamp(range.min_sample_rate().max(1), range.max_sample_rate());
        range.try_with_sample_rate(rate)
    }));

    // Preserve all hardware channels first, and use the device's native rate when possible.
    configs.sort_by_key(|config| {
        (
            std::cmp::Reverse(config.channels()),
            config.sample_rate().abs_diff(preferred_rate),
            format_rank(config.sample_format()),
        )
    });
    configs.dedup();
    configs
}

/// ALSA lists 8-bit formats first, so rank by how much of the signal survives.
fn format_rank(format: SampleFormat) -> u8 {
    match format {
        SampleFormat::F32 => 0,
        SampleFormat::F64 => 1,
        SampleFormat::I32 | SampleFormat::U32 => 2,
        SampleFormat::I24 | SampleFormat::U24 => 3,
        SampleFormat::I64 | SampleFormat::U64 => 4,
        SampleFormat::I16 | SampleFormat::U16 => 5,
        _ => 6,
    }
}

fn pcm(format: SampleFormat) -> bool {
    matches!(
        format,
        SampleFormat::I8
            | SampleFormat::I16
            | SampleFormat::I24
            | SampleFormat::I32
            | SampleFormat::I64
            | SampleFormat::U8
            | SampleFormat::U16
            | SampleFormat::U24
            | SampleFormat::U32
            | SampleFormat::U64
            | SampleFormat::F32
            | SampleFormat::F64
    )
}

impl InputStream {
    fn open(input: &InputDevice) -> Result<Self, cpal::Error> {
        let mut error = cpal::Error::from(ErrorKind::UnsupportedConfig);
        for config in &input.configs {
            match Self::build(&input.device, config) {
                Ok(stream) => return Ok(stream),
                Err(cause) => {
                    let try_next = matches!(
                        cause.kind(),
                        ErrorKind::UnsupportedConfig | ErrorKind::InvalidInput
                    );
                    error = cause;
                    if !try_next {
                        break;
                    }
                }
            }
        }
        Err(error)
    }

    fn build(device: &Device, config: &SupportedStreamConfig) -> Result<Self, cpal::Error> {
        let channels = usize::from(config.channels());
        let rate = config.sample_rate();
        let minimum_frames = ((rate as usize / 1_000) * BUFFER_MILLISECONDS).max(1);
        let ring = Arc::new(AudioRing::new(channels, minimum_frames));
        let failed = Arc::new(AtomicBool::new(false));
        let received_samples = Arc::new(AtomicBool::new(false));

        let error_flag = Arc::clone(&failed);
        let on_error = move |error: cpal::Error| {
            if !matches!(error.kind(), ErrorKind::Xrun | ErrorKind::RealtimeDenied) {
                error_flag.store(true, Ordering::Relaxed);
            }
        };

        macro_rules! stream {
            ($sample:ty) => {
                device.build_input_stream(
                    config.config(),
                    input_callback::<$sample>(Arc::clone(&ring), Arc::clone(&received_samples)),
                    on_error,
                    None,
                )
            };
        }

        let stream = match config.sample_format() {
            SampleFormat::I8 => stream!(i8),
            SampleFormat::I16 => stream!(i16),
            SampleFormat::I24 => stream!(cpal::I24),
            SampleFormat::I32 => stream!(i32),
            SampleFormat::I64 => stream!(i64),
            SampleFormat::U8 => stream!(u8),
            SampleFormat::U16 => stream!(u16),
            SampleFormat::U24 => stream!(cpal::U24),
            SampleFormat::U32 => stream!(u32),
            SampleFormat::U64 => stream!(u64),
            SampleFormat::F32 => stream!(f32),
            SampleFormat::F64 => stream!(f64),
            _ => return Err(ErrorKind::UnsupportedConfig.into()),
        }?;
        stream.play()?;

        Ok(Self {
            _stream: stream,
            reader: Reader {
                ring,
                channels,
                rate,
            },
            failed,
            received_samples,
            last_data: Instant::now(),
        })
    }
}

fn input_callback<T>(
    ring: Arc<AudioRing>,
    received_samples: Arc<AtomicBool>,
) -> impl FnMut(&[T], &cpal::InputCallbackInfo) + Send + 'static
where
    T: SizedSample,
    f32: FromSample<T>,
{
    move |input, _| {
        if input.len() < ring.channels {
            return;
        }
        received_samples.store(true, Ordering::Relaxed);
        ring.push(input);
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_reader(channels: usize, minimum_frames: usize, rate: u32) -> Reader {
    Reader {
        ring: Arc::new(AudioRing::new(channels, minimum_frames)),
        channels,
        rate,
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_push_f32(reader: &Reader, samples: &[f32]) {
    reader.ring.push(samples);
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_push_i16(reader: &Reader, samples: &[i16]) {
    reader.ring.push(samples);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{AudioRing, POLL_INTERVAL, PROBE_INTERVAL, Reader, input_configs, probe_due};
    use cpal::{
        SampleFormat, SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange,
    };
    use std::{sync::Arc, time::Instant};

    pub(crate) fn synthetic_reader(channels: usize, rate: u32) -> Reader {
        Reader {
            ring: Arc::new(AudioRing::new(channels, 16_384)),
            channels,
            rate,
        }
    }

    pub(crate) fn feed(reader: &Reader, samples: &[f32]) {
        reader.ring.push(samples);
    }

    #[test]
    fn input_selection_preserves_hardware_channels_then_prefers_native_rate() {
        let buffer = SupportedBufferSize::Unknown;
        let stereo = SupportedStreamConfig::new(2, 44_100, buffer, SampleFormat::I16);
        let range = |channels, min, max, format| {
            SupportedStreamConfigRange::new(channels, min, max, buffer, format)
        };
        let configs = input_configs(
            Some(stereo),
            [
                range(32, 48_000, 96_000, SampleFormat::F32),
                range(32, 32_000, 48_000, SampleFormat::I24),
                range(64, 44_100, 44_100, SampleFormat::DsdU8),
                range(0, 44_100, 44_100, SampleFormat::I16),
                range(2, 44_100, 48_000, SampleFormat::I16),
            ],
        );
        assert_eq!(
            configs,
            [
                SupportedStreamConfig::new(32, 44_100, buffer, SampleFormat::I24),
                SupportedStreamConfig::new(32, 48_000, buffer, SampleFormat::F32),
                stereo,
            ]
        );
    }

    #[test]
    fn input_selection_never_prefers_eight_bit_audio_over_better_formats() {
        let buffer = SupportedBufferSize::Unknown;
        let range = |format| SupportedStreamConfigRange::new(64, 48_000, 48_000, buffer, format);
        // The default has fewer channels, and ALSA lists the narrow formats first.
        let configs = input_configs(
            Some(SupportedStreamConfig::new(
                2,
                48_000,
                buffer,
                SampleFormat::F32,
            )),
            [
                SampleFormat::I8,
                SampleFormat::U8,
                SampleFormat::I16,
                SampleFormat::I24,
                SampleFormat::I32,
                SampleFormat::F32,
            ]
            .map(range),
        );
        let formats: Vec<_> = configs.iter().map(|c| c.sample_format()).collect();
        assert_eq!(
            formats[..4],
            [
                SampleFormat::F32,
                SampleFormat::I32,
                SampleFormat::I24,
                SampleFormat::I16
            ]
        );
    }

    #[test]
    fn devices_are_probed_again_when_waiting_or_after_the_interval() {
        let start = Instant::now();
        let soon = start + POLL_INTERVAL;
        assert!(!probe_due(start, soon, false));
        assert!(probe_due(start, soon, true));
        assert!(probe_due(start, start + PROBE_INTERVAL, false));
    }

    #[test]
    fn input_selection_uses_available_format_when_one_probe_fails() {
        let range = SupportedStreamConfigRange::new(
            2,
            44_100,
            96_000,
            SupportedBufferSize::Unknown,
            SampleFormat::F32,
        );
        let expected = range.with_sample_rate(48_000);
        assert_eq!(input_configs(None, [range]), [expected]);
        assert_eq!(input_configs(Some(expected), []), [expected]);
        assert!(input_configs(None, []).is_empty());
    }

    #[test]
    fn cloned_readers_share_consumption_and_pcm_is_normalized() {
        let reader = synthetic_reader(2, 48_000);
        reader.ring.push(&[i16::MIN, 0, 16_384, -16_384]);
        let clone = reader.clone();

        assert_eq!(reader.queued_frames(), Some(2));
        assert_eq!(clone.read(1), Some((vec![-1.0, 0.0], 2, 48_000)));
        assert_eq!(reader.queued_frames(), Some(1));
        assert_eq!(reader.read(8), Some((vec![0.5, -0.5], 2, 48_000)));
        assert_eq!(clone.queued_frames(), Some(0));
    }

    #[test]
    fn nonfinite_capture_samples_are_silent_without_affecting_other_channels() {
        let reader = synthetic_reader(2, 48_000);
        let samples = [
            f32::NAN,
            0.25,
            f32::INFINITY,
            -0.5,
            -0.75,
            f32::NEG_INFINITY,
        ];
        feed(&reader, &samples);
        assert_eq!(
            reader.read(3).unwrap().0,
            [0.0, 0.25, 0.0, -0.5, -0.75, 0.0]
        );
    }

    #[test]
    fn overflow_preserves_existing_frames_and_wraps_in_channel_order() {
        let ring = AudioRing::new(2, 4);
        ring.push(&[1f32, 10., 2., 20., 3., 30.]);
        assert_eq!(ring.read(2).unwrap(), [1., 10., 2., 20.]);
        ring.push(&[4f32, 40., 5., 50., 6., 60., 7., 70.]);
        assert_eq!(ring.read(8).unwrap(), [3., 30., 4., 40., 5., 50., 6., 60.]);
        ring.push(&[8f32, 80., 9.]);
        assert_eq!(ring.read(8).unwrap(), [8., 80.]);
    }

    #[test]
    fn skips_inverted_or_zero_rate_ranges_and_handles_degenerate_rings() {
        let buffer = SupportedBufferSize::Unknown;
        let inverted =
            SupportedStreamConfigRange::new(2, 96_000, 44_100, buffer, SampleFormat::F32);
        let zero_rate = SupportedStreamConfigRange::new(2, 0, 0, buffer, SampleFormat::F32);
        let valid = SupportedStreamConfigRange::new(2, 44_100, 96_000, buffer, SampleFormat::F32);
        let bad_default = SupportedStreamConfig::new(2, 0, buffer, SampleFormat::F32);
        assert_eq!(
            input_configs(Some(bad_default), [inverted, zero_rate, valid]),
            [valid.with_sample_rate(48_000)]
        );

        for (channels, minimum_frames) in [(0, 8), (0, 0), (usize::MAX, 8)] {
            let ring = AudioRing::new(channels, minimum_frames);
            ring.push(&[0.5_f32, -0.5]);
            assert_eq!(ring.read(4), Some(Vec::new()));
        }
        let ring = AudioRing::new(2, usize::MAX);
        ring.push(&[0.5_f32, -0.5]);
        assert_eq!(ring.read(4), Some(vec![0.5, -0.5]));
    }
}
