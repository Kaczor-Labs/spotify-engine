//! macOS playback through the system's default-output AudioUnit, which follows
//! the user's output device by itself and resamples in CoreAudio.

use std::{
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicI16, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use librespot_playback::{
    NUM_CHANNELS, SAMPLE_RATE,
    audio_backend::{Sink, SinkError, SinkResult},
    convert::Converter,
    decoder::AudioPacket,
};

/// 16384 stereo frames, 372 ms: what a pause or a skip may still play out.
const RING_SAMPLES: usize = 32_768;
/// A Bluetooth route change can hold the device for seconds; longer than this is a dead output.
const STALL_LIMIT: Duration = Duration::from_secs(4);
const LONGEST_NAP: Duration = Duration::from_millis(20);

/// Single-producer, single-consumer sample queue; the render callback never locks or allocates.
pub(crate) struct Ring {
    samples: Box<[AtomicI16]>,
    read: AtomicUsize,
    written: AtomicUsize,
    pulls: AtomicU64,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        assert!(capacity.is_power_of_two());
        Self {
            samples: (0..capacity).map(|_| AtomicI16::new(0)).collect(),
            read: AtomicUsize::new(0),
            written: AtomicUsize::new(0),
            pulls: AtomicU64::new(0),
        }
    }

    fn len(&self) -> usize {
        self.written
            .load(Ordering::Acquire)
            .wrapping_sub(self.read.load(Ordering::Acquire))
    }

    fn pulls(&self) -> u64 {
        self.pulls.load(Ordering::Relaxed)
    }

    /// Producer side. Returns how many samples fitted.
    fn push(&self, samples: &[i16]) -> usize {
        let written = self.written.load(Ordering::Relaxed);
        let room = self.samples.len() - written.wrapping_sub(self.read.load(Ordering::Acquire));
        let count = samples.len().min(room);
        let mask = self.samples.len() - 1;
        for (offset, sample) in samples[..count].iter().enumerate() {
            self.samples[written.wrapping_add(offset) & mask].store(*sample, Ordering::Relaxed);
        }
        self.written
            .store(written.wrapping_add(count), Ordering::Release);
        count
    }

    /// Consumer side. Returns how many samples were available; the rest of `out` is untouched.
    fn pop(&self, out: &mut [i16]) -> usize {
        let read = self.read.load(Ordering::Relaxed);
        let count = out
            .len()
            .min(self.written.load(Ordering::Acquire).wrapping_sub(read));
        let mask = self.samples.len() - 1;
        for (offset, slot) in out[..count].iter_mut().enumerate() {
            *slot = self.samples[read.wrapping_add(offset) & mask].load(Ordering::Relaxed);
        }
        self.read.store(read.wrapping_add(count), Ordering::Release);
        self.pulls.fetch_add(1, Ordering::Relaxed);
        count
    }

    /// Only while the consumer is stopped.
    fn clear(&self) {
        self.read
            .store(self.written.load(Ordering::Acquire), Ordering::Release);
    }
}

/// The device half of the sink, so the queueing rules are testable without hardware.
pub(crate) trait Output {
    fn start(&mut self, ring: Arc<Ring>) -> Result<(), String>;
    fn stop(&mut self);
}

pub(crate) struct CoreAudioSink<O: Output = AudioUnitOutput> {
    output: O,
    ring: Arc<Ring>,
    running: bool,
    stall_limit: Duration,
}

impl CoreAudioSink {
    pub(crate) fn new() -> Self {
        Self::with_output(AudioUnitOutput::default(), RING_SAMPLES, STALL_LIMIT)
    }
}

impl<O: Output> CoreAudioSink<O> {
    fn with_output(output: O, ring_samples: usize, stall_limit: Duration) -> Self {
        Self {
            output,
            ring: Arc::new(Ring::new(ring_samples)),
            running: false,
            stall_limit,
        }
    }

    fn close(&mut self) {
        self.output.stop();
        self.ring.clear();
        self.running = false;
    }

    /// Waits while the device keeps pulling. False once it has pulled nothing for `stall_limit`.
    fn wait_while(&self, mut waiting: impl FnMut(&Ring) -> Option<usize>) -> bool {
        let mut pulls = self.ring.pulls();
        let mut last_pull = Instant::now();
        while let Some(samples) = waiting(&self.ring) {
            let seen = self.ring.pulls();
            if seen != pulls {
                pulls = seen;
                last_pull = Instant::now();
            } else if last_pull.elapsed() >= self.stall_limit {
                return false;
            }
            thread::sleep(nap_for(samples).min(self.stall_limit));
        }
        true
    }
}

/// How long the device needs to play `samples`, so a full queue costs about one wake-up per packet.
fn nap_for(samples: usize) -> Duration {
    let per_second = u64::from(SAMPLE_RATE) * u64::from(NUM_CHANNELS);
    Duration::from_micros(samples as u64 * 1_000_000 / per_second)
        .clamp(Duration::from_millis(1), LONGEST_NAP)
}

impl<O: Output> Sink for CoreAudioSink<O> {
    fn start(&mut self) -> SinkResult<()> {
        if self.running {
            return Ok(());
        }
        self.ring.clear();
        self.output
            .start(Arc::clone(&self.ring))
            .map_err(SinkError::ConnectionRefused)?;
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> SinkResult<()> {
        if !self.running {
            return Ok(());
        }
        // Other backends drain on stop; a dead device simply ends the wait.
        self.wait_while(|ring| (ring.len() > 0).then(|| ring.len()));
        self.close();
        Ok(())
    }

    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        if !self.running {
            return Err(SinkError::NotConnected(
                "the audio output is not running".into(),
            ));
        }
        let samples = packet
            .samples()
            .map_err(|error| SinkError::OnWrite(error.to_string()))?;
        let pcm = converter.f64_to_s16(samples);
        let mut rest = &pcm[..];
        loop {
            rest = &rest[self.ring.push(rest)..];
            if rest.is_empty() {
                return Ok(());
            }
            let capacity = self.ring.samples.len();
            let needed = rest.len().min(capacity);
            if !self.wait_while(|ring| (ring.len() == capacity).then_some(needed)) {
                self.close();
                return Err(SinkError::NotConnected(
                    "the audio output stopped taking samples".into(),
                ));
            }
        }
    }
}

type AudioUnit = *mut c_void;
type OsStatus = i32;

const OUTPUT_TYPE: u32 = u32::from_be_bytes(*b"auou");
const DEFAULT_OUTPUT_SUBTYPE: u32 = u32::from_be_bytes(*b"def ");
const APPLE: u32 = u32::from_be_bytes(*b"appl");
const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const SIGNED_INTEGER_PACKED: u32 = 0x4 | 0x8;
const STREAM_FORMAT_PROPERTY: u32 = 8;
const RENDER_CALLBACK_PROPERTY: u32 = 23;
const INPUT_SCOPE: u32 = 1;

#[repr(C)]
struct ComponentDescription {
    component_type: u32,
    sub_type: u32,
    manufacturer: u32,
    flags: u32,
    flags_mask: u32,
}

#[repr(C)]
struct StreamDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 1],
}

type RenderCallback = extern "C" fn(
    context: *mut c_void,
    flags: *mut u32,
    timestamp: *const c_void,
    bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> OsStatus;

#[repr(C)]
struct RenderCallbackStruct {
    callback: RenderCallback,
    context: *mut c_void,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(
        after: *mut c_void,
        description: *const ComponentDescription,
    ) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, unit: *mut AudioUnit) -> OsStatus;
    fn AudioComponentInstanceDispose(unit: AudioUnit) -> OsStatus;
    fn AudioUnitSetProperty(
        unit: AudioUnit,
        property: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> OsStatus;
    fn AudioUnitInitialize(unit: AudioUnit) -> OsStatus;
    fn AudioUnitUninitialize(unit: AudioUnit) -> OsStatus;
    fn AudioOutputUnitStart(unit: AudioUnit) -> OsStatus;
    fn AudioOutputUnitStop(unit: AudioUnit) -> OsStatus;
}

extern "C" fn render(
    context: *mut c_void,
    _flags: *mut u32,
    _timestamp: *const c_void,
    _bus: u32,
    _frames: u32,
    data: *mut AudioBufferList,
) -> OsStatus {
    // SAFETY: `context` is the ring `AudioUnitOutput::start` leaked for this unit, and CoreAudio
    // hands the callback one interleaved buffer of 16-bit samples, as the stream format asks.
    // A null list, an empty list or a buffer with no bytes has nothing to fill, so it is left alone.
    let (ring, out) = unsafe {
        if context.is_null() || data.is_null() || (*data).count == 0 {
            return 0;
        }
        let buffer = &(*data).buffers[0];
        if buffer.data.is_null() || buffer.byte_size == 0 {
            return 0;
        }
        let out = std::slice::from_raw_parts_mut(
            buffer.data.cast::<i16>(),
            buffer.byte_size as usize / size_of::<i16>(),
        );
        (&*context.cast::<Ring>(), out)
    };
    let filled = ring.pop(out);
    out[filled..].fill(0);
    0
}

fn checked(status: OsStatus, step: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("CoreAudio could not {step} (status {status})"))
    }
}

/// The real device: one default-output unit per start, so a restart always binds the current device.
pub(crate) struct AudioUnitOutput {
    unit: AudioUnit,
    ring: *const Ring,
}

impl Default for AudioUnitOutput {
    fn default() -> Self {
        Self {
            unit: std::ptr::null_mut(),
            ring: std::ptr::null(),
        }
    }
}

impl AudioUnitOutput {
    fn open(&mut self) -> Result<(), String> {
        let description = ComponentDescription {
            component_type: OUTPUT_TYPE,
            sub_type: DEFAULT_OUTPUT_SUBTYPE,
            manufacturer: APPLE,
            flags: 0,
            flags_mask: 0,
        };
        let channels = u32::from(NUM_CHANNELS);
        let frame_bytes = channels * size_of::<i16>() as u32;
        let format = StreamDescription {
            sample_rate: f64::from(SAMPLE_RATE),
            format_id: LINEAR_PCM,
            format_flags: SIGNED_INTEGER_PACKED,
            bytes_per_packet: frame_bytes,
            frames_per_packet: 1,
            bytes_per_frame: frame_bytes,
            channels_per_frame: channels,
            bits_per_channel: 16,
            reserved: 0,
        };
        let callback = RenderCallbackStruct {
            callback: render,
            context: self.ring.cast_mut().cast(),
        };
        // SAFETY: every pointer outlives its call, the sizes match the structs passed, and
        // `self.unit` is only used after `AudioComponentInstanceNew` filled it in.
        unsafe {
            let component = AudioComponentFindNext(std::ptr::null_mut(), &description);
            if component.is_null() {
                return Err("CoreAudio has no default output unit".into());
            }
            checked(
                AudioComponentInstanceNew(component, &mut self.unit),
                "create the output unit",
            )?;
            checked(
                AudioUnitSetProperty(
                    self.unit,
                    STREAM_FORMAT_PROPERTY,
                    INPUT_SCOPE,
                    0,
                    (&raw const format).cast(),
                    size_of::<StreamDescription>() as u32,
                ),
                "set the stream format",
            )?;
            checked(
                AudioUnitSetProperty(
                    self.unit,
                    RENDER_CALLBACK_PROPERTY,
                    INPUT_SCOPE,
                    0,
                    (&raw const callback).cast(),
                    size_of::<RenderCallbackStruct>() as u32,
                ),
                "set the render callback",
            )?;
            checked(AudioUnitInitialize(self.unit), "open the output device")?;
            checked(AudioOutputUnitStart(self.unit), "start the output device")
        }
    }
}

impl Output for AudioUnitOutput {
    fn start(&mut self, ring: Arc<Ring>) -> Result<(), String> {
        self.stop();
        self.ring = Arc::into_raw(ring);
        let opened = self.open();
        if opened.is_err() {
            self.stop();
        }
        opened
    }

    fn stop(&mut self) {
        if !self.unit.is_null() {
            // SAFETY: `self.unit` came from `AudioComponentInstanceNew` and is disposed once;
            // stopping returns only after the last render callback has finished.
            unsafe {
                AudioOutputUnitStop(self.unit);
                AudioUnitUninitialize(self.unit);
                AudioComponentInstanceDispose(self.unit);
            }
            self.unit = std::ptr::null_mut();
        }
        if !self.ring.is_null() {
            // SAFETY: the pointer came from `Arc::into_raw` in `start`, and no callback runs now.
            drop(unsafe { Arc::from_raw(self.ring) });
            self.ring = std::ptr::null();
        }
    }
}

impl Drop for AudioUnitOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    const SHORT_STALL: Duration = Duration::from_millis(30);

    #[derive(Default)]
    struct Stalled {
        starts: usize,
        stops: usize,
    }
    impl Output for Stalled {
        fn start(&mut self, _ring: Arc<Ring>) -> Result<(), String> {
            self.starts += 1;
            Ok(())
        }
        fn stop(&mut self) {
            self.stops += 1;
        }
    }

    struct Missing;
    impl Output for Missing {
        fn start(&mut self, _ring: Arc<Ring>) -> Result<(), String> {
            Err("no output device".into())
        }
        fn stop(&mut self) {}
    }

    #[derive(Default)]
    struct Draining {
        stop: Arc<AtomicBool>,
        played: Arc<AtomicUsize>,
        thread: Option<thread::JoinHandle<()>>,
    }
    impl Output for Draining {
        fn start(&mut self, ring: Arc<Ring>) -> Result<(), String> {
            let (stop, played) = (Arc::clone(&self.stop), Arc::clone(&self.played));
            self.thread = Some(thread::spawn(move || {
                let mut out = [0_i16; 64];
                while !stop.load(Ordering::Relaxed) {
                    played.fetch_add(ring.pop(&mut out), Ordering::Relaxed);
                    thread::yield_now();
                }
            }));
            Ok(())
        }
        fn stop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
        }
    }

    fn packet(samples: usize) -> AudioPacket {
        AudioPacket::Samples(vec![0.25; samples])
    }

    #[test]
    fn the_ring_never_holds_more_than_its_capacity() {
        let ring = Ring::new(8);
        assert_eq!(ring.push(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]), 8);
        assert_eq!(ring.push(&[13]), 0);

        let mut out = [0_i16; 5];
        assert_eq!(ring.pop(&mut out), 5);
        assert_eq!(out, [1, 2, 3, 4, 5]);
        assert_eq!(ring.push(&[9, 10, 11, 12, 13, 14]), 5);

        let mut rest = [0_i16; 16];
        assert_eq!(ring.pop(&mut rest), 8);
        assert_eq!(rest[..8], [6, 7, 8, 9, 10, 11, 12, 13]);
        assert_eq!(ring.len(), 0);
    }

    #[test]
    fn a_long_write_finishes_once_the_output_drains() {
        let output = Draining::default();
        let played = Arc::clone(&output.played);
        let mut sink = CoreAudioSink::with_output(output, 64, SHORT_STALL);
        let mut converter = Converter::new(None);

        sink.start().unwrap();
        sink.write(packet(1024), &mut converter).unwrap();
        sink.stop().unwrap();

        assert_eq!(played.load(Ordering::Relaxed), 1024);
    }

    #[test]
    fn a_stalled_output_fails_the_write_and_closes_the_sink() {
        let mut sink = CoreAudioSink::with_output(Stalled::default(), 64, SHORT_STALL);
        let mut converter = Converter::new(None);
        sink.start().unwrap();

        let error = sink.write(packet(65), &mut converter).unwrap_err();

        assert!(matches!(error, SinkError::NotConnected(_)));
        assert_eq!(sink.output.stops, 1);
        assert_eq!(sink.ring.len(), 0);
        assert!(matches!(
            sink.write(packet(1), &mut converter),
            Err(SinkError::NotConnected(_))
        ));
    }

    #[test]
    fn stop_returns_when_the_output_never_drains() {
        let mut sink = CoreAudioSink::with_output(Stalled::default(), 64, SHORT_STALL);
        let mut converter = Converter::new(None);
        sink.start().unwrap();
        sink.write(packet(32), &mut converter).unwrap();

        sink.stop().unwrap();

        assert_eq!(sink.output.stops, 1);
        assert_eq!(sink.ring.len(), 0);
    }

    #[test]
    fn starting_after_a_stall_opens_the_output_again() {
        let mut sink = CoreAudioSink::with_output(Stalled::default(), 64, SHORT_STALL);
        let mut converter = Converter::new(None);
        sink.start().unwrap();
        sink.write(packet(65), &mut converter).unwrap_err();

        sink.start().unwrap();

        assert_eq!(sink.output.starts, 2);
        sink.write(packet(8), &mut converter).unwrap();
    }

    #[test]
    fn a_missing_output_device_is_an_error_not_a_panic() {
        let mut sink = CoreAudioSink::with_output(Missing, 64, SHORT_STALL);
        let mut converter = Converter::new(None);

        assert!(matches!(
            sink.start(),
            Err(SinkError::ConnectionRefused(message)) if message == "no output device"
        ));
        assert!(matches!(
            sink.write(packet(1), &mut converter),
            Err(SinkError::NotConnected(_))
        ));
        sink.stop().unwrap();
    }

    #[test]
    fn render_leaves_a_missing_or_empty_buffer_alone() {
        let ring = Ring::new(8);
        let context = (&raw const ring).cast_mut().cast::<c_void>();
        let call = |data| render(context, std::ptr::null_mut(), std::ptr::null(), 0, 0, data);
        let list = |byte_size, data| AudioBufferList {
            count: 1,
            buffers: [AudioBuffer {
                channels: 2,
                byte_size,
                data,
            }],
        };
        let mut samples = [7_i16; 2];

        assert_eq!(call(std::ptr::null_mut()), 0);
        assert_eq!(call(&mut list(4, std::ptr::null_mut())), 0);
        assert_eq!(call(&mut list(0, samples.as_mut_ptr().cast())), 0);
        assert_eq!((ring.pulls(), samples), (0, [7, 7]));

        assert_eq!(call(&mut list(4, samples.as_mut_ptr().cast())), 0);
        assert_eq!((ring.pulls(), samples), (1, [0, 0]));
    }

    #[test]
    #[ignore = "opens this Mac's real output device and plays 250 ms of silence"]
    fn the_default_output_unit_pulls_what_is_written() {
        let mut sink = CoreAudioSink::new();
        let mut converter = Converter::new(None);

        sink.start().unwrap();
        let quarter_second = SAMPLE_RATE as usize * NUM_CHANNELS as usize / 4;
        sink.write(
            AudioPacket::Samples(vec![0.0; quarter_second]),
            &mut converter,
        )
        .unwrap();
        sink.stop().unwrap();

        assert!(sink.ring.pulls() > 0);
        assert_eq!(sink.ring.len(), 0);
    }

    #[test]
    #[ignore = "opens this Mac's real output device and plays 250 ms of silence"]
    fn a_stopped_sink_holds_no_output_unit_and_gets_no_callbacks() {
        let mut sink = CoreAudioSink::new();
        let mut converter = Converter::new(None);
        sink.start().unwrap();
        let quarter_second = SAMPLE_RATE as usize * NUM_CHANNELS as usize / 4;
        sink.write(
            AudioPacket::Samples(vec![0.0; quarter_second]),
            &mut converter,
        )
        .unwrap();

        sink.stop().unwrap();
        let pulls = sink.ring.pulls();
        std::thread::sleep(Duration::from_millis(150));

        assert!(sink.output.unit.is_null());
        assert_eq!(sink.ring.pulls(), pulls);
    }
}
