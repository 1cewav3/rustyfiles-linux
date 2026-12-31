//! Sound on Linux: the samples are written to a small player program of the sound system, `pw-cat` (PipeWire), else `pacat`
//! (PulseAudio), else `aplay` (bare ALSA). No library is linked for it and no dependency added, as elsewhere in the Linux port;
//! a PC with none of the three plays the picture without sound, as before.
//!
//! WHY the samples are not simply written as they come: the player hands over up to a fifth of a second ahead of its clock, and a
//! program reading a pipe plays what it gets at once. The sound would run ahead of the picture by that much, and go on for that
//! long after a pause. So [`Pacer`] keeps what was handed over and lets the program have it only [`LEAD`] before the clock gets
//! there, which is the delay the program is asked to play with.

use std::collections::VecDeque;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::audio_out::AudioSink;

const RATE: u32 = 48000;
const CHANNELS: u16 = 2;
/// How far ahead of the clock the program gets its samples, and the delay it is asked for.
const LEAD: Duration = Duration::from_millis(40);
/// How often the samples that are due are written.
const EVERY: Duration = Duration::from_millis(10);

/// What was handed over, what the program has, and the clock: frames count as played in real time while playing, never past what
/// was handed over (the same clock as [`crate::NullSink`]). Every method is told the time, so the tests can say it.
struct Pacer {
    rate: u32,
    channels: usize,
    /// Handed over and not yet with the program.
    queue: VecDeque<f32>,
    written: u64,
    /// The clock's frames when it last stopped or started, and when it started (`None`: paused).
    base: u64,
    since: Option<Duration>,
    /// The frame of the clock the program has samples up to.
    sent: u64,
    /// Frames to leave out: after a jump the program still plays what it had, and what comes next has to be that much shorter
    /// to stay with the picture.
    skip: u64,
}

impl Pacer {
    fn new(rate: u32, channels: u16) -> Self {
        Self { rate, channels: channels.max(1) as usize, queue: VecDeque::new(), written: 0, base: 0, since: None, sent: 0, skip: 0 }
    }

    fn played(&self, now: Duration) -> u64 {
        let run = self.since.map_or(0, |t| (now.saturating_sub(t).as_secs_f64() * self.rate as f64) as u64);
        (self.base + run).min(self.written)
    }

    /// Takes as many frames as fit in a fifth of a second ahead of the clock, and says how many.
    fn write(&mut self, interleaved: &[f32], now: Duration) -> usize {
        let frames = (interleaved.len() / self.channels) as u64;
        let played = self.played(now);
        let n = frames.min((self.rate as u64 / 5).saturating_sub(self.written - played));
        if self.since.is_some() && played == self.written {
            // (the queue had run dry: the clock goes on from the new samples)
            self.base = self.written;
            self.since = Some(now);
            self.sent = self.sent.max(self.written);
        }
        self.queue.extend(&interleaved[..n as usize * self.channels]);
        self.written += n;
        n as usize
    }

    fn pause(&mut self, on: bool, now: Duration) {
        if on {
            self.base = self.played(now);
            self.since = None;
        } else if self.since.is_none() {
            self.since = Some(now);
        }
    }

    /// A jump: what was not yet with the program is dropped.
    fn flush(&mut self, now: Duration) {
        self.base = self.played(now);
        self.written = self.base;
        self.queue.clear();
        // (what the program has beyond the clock it will still play: old sound, at most `LEAD` of it)
        self.skip = self.sent.saturating_sub(self.base);
        self.sent = self.base;
        if self.since.is_some() {
            self.since = Some(now);
        }
    }

    /// The samples the program is due now.
    fn due(&mut self, now: Duration) -> Vec<f32> {
        if self.since.is_none() {
            return Vec::new();
        }
        let lead = (LEAD.as_secs_f64() * self.rate as f64) as u64;
        let upto = (self.played(now) + lead).min(self.written);
        let mut frames = upto.saturating_sub(self.sent);
        self.sent += frames;
        let left_out = frames.min(self.skip);
        self.skip -= left_out;
        self.queue.drain(..left_out as usize * self.channels);
        frames -= left_out;
        self.queue.drain(..frames as usize * self.channels).collect()
    }
}

struct Shared {
    pacer: Pacer,
    volume: f32,
    stop: bool,
}

pub struct PipeSink {
    shared: Arc<Mutex<Shared>>,
    t0: Instant,
}

/// The sound output of Linux. It always answers: without a player program the samples go nowhere and the clock still runs.
pub fn pipe_sink() -> Box<dyn AudioSink> {
    let shared = Arc::new(Mutex::new(Shared { pacer: Pacer::new(RATE, CHANNELS), volume: 1.0, stop: false }));
    let t0 = Instant::now();
    let theirs = shared.clone();
    // (without the thread the samples go nowhere, and the clock still runs)
    let _ = std::thread::Builder::new().name("rf-sound-out".into()).spawn(move || feed(&theirs, t0));
    Box::new(PipeSink { shared, t0 })
}

/// The player programs, the first that starts and takes samples wins. All read raw 32-bit float samples from their input.
fn programs() -> Vec<(&'static str, Vec<String>)> {
    let (rate, channels, ms) = (RATE.to_string(), CHANNELS.to_string(), LEAD.as_millis());
    vec![
        ("pw-cat", vec!["--playback".into(), "--raw".into(), "--format=f32".into(), format!("--rate={rate}"), format!("--channels={channels}"), format!("--latency={ms}ms"), "-".into()]),
        ("pacat", vec!["--playback".into(), "--raw".into(), "--format=float32le".into(), format!("--rate={rate}"), format!("--channels={channels}"), format!("--latency-msec={ms}"), "--client-name=rustyfiles".into()]),
        ("aplay", vec!["--quiet".into(), "-t".into(), "raw".into(), "-f".into(), "FLOAT_LE".into(), "-r".into(), rate, "-c".into(), channels, "-".into()]),
    ]
}

/// The output's thread: starts a player program with the first samples and writes what is due every [`EVERY`]. A program that
/// ends or takes nothing (`pw-cat` on a PC where PipeWire does not run) is followed by the next one; after the last, silence.
fn feed(shared: &Mutex<Shared>, t0: Instant) {
    let mut left = programs().into_iter();
    let mut child: Option<Child> = None;
    loop {
        std::thread::sleep(EVERY);
        let (samples, volume) = {
            let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
            if s.stop {
                break;
            }
            (s.pacer.due(t0.elapsed()), s.volume)
        };
        if samples.is_empty() {
            continue;
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|s| (s * volume).to_le_bytes()).collect();
        loop {
            if child.is_none() {
                let Some((program, args)) = left.next() else { break };
                // (one that is not installed is passed over)
                child = Command::new(program).args(&args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok();
                if child.is_none() {
                    continue;
                }
            }
            let Some(c) = child.as_mut() else { break };
            match c.stdin.as_mut().map(|i| i.write_all(&bytes)) {
                Some(Ok(())) => break,
                // (it ended or closed its input: the next one gets these samples)
                _ => end(child.take()),
            }
        }
    }
    end(child);
}

fn end(child: Option<Child>) {
    if let Some(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
}

impl PipeSink {
    fn with<R>(&self, f: impl FnOnce(&mut Shared, Duration) -> R) -> R {
        let now = self.t0.elapsed();
        f(&mut self.shared.lock().unwrap_or_else(|e| e.into_inner()), now)
    }
}

impl AudioSink for PipeSink {
    fn sample_rate(&self) -> u32 {
        RATE
    }
    fn channels(&self) -> u16 {
        CHANNELS
    }
    fn write(&mut self, interleaved: &[f32]) -> usize {
        self.with(|s, now| s.pacer.write(interleaved, now))
    }
    fn played_frames(&self) -> u64 {
        self.with(|s, now| s.pacer.played(now))
    }
    fn pause(&mut self, on: bool) {
        self.with(|s, now| s.pacer.pause(on, now))
    }
    fn set_volume(&mut self, v: f32) {
        self.with(|s, _| s.volume = v.clamp(0.0, 1.0))
    }
    fn flush(&mut self) {
        self.with(|s, now| s.pacer.flush(now))
    }
}

impl Drop for PipeSink {
    fn drop(&mut self) {
        // (the thread sees it within `EVERY` and ends the player program)
        self.with(|s, _| s.stop = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A pacer at 1000 frames a second with one channel: a frame is a millisecond.
    fn pacer() -> Pacer {
        Pacer::new(1000, 1)
    }

    #[test]
    fn a_fifth_of_a_second_is_taken_ahead_of_the_clock() {
        let mut p = pacer();
        p.pause(false, ms(0));
        assert_eq!(p.write(&[0.5; 500], ms(0)), 200);
        assert_eq!(p.write(&[0.5; 500], ms(0)), 0);
        assert_eq!(p.played(ms(50)), 50);
        assert_eq!(p.write(&[0.5; 500], ms(50)), 50);
        // the clock never passes what was handed over
        assert_eq!(p.played(ms(5000)), 250);
    }

    #[test]
    fn the_program_gets_its_samples_only_a_little_before_they_are_due() {
        let mut p = pacer();
        p.pause(false, ms(0));
        p.write(&[0.5; 200], ms(0));
        assert_eq!(p.due(ms(0)).len(), 40);
        assert_eq!(p.due(ms(0)).len(), 0);
        assert_eq!(p.due(ms(10)).len(), 10);
        // all of it at the end, and nothing that was not handed over
        assert_eq!(p.due(ms(1000)).len(), 150);
        assert_eq!(p.due(ms(2000)).len(), 0);
    }

    #[test]
    fn a_pause_stops_the_samples_and_the_clock() {
        let mut p = pacer();
        p.pause(false, ms(0));
        p.write(&[0.5; 200], ms(0));
        p.due(ms(20));
        p.pause(true, ms(20));
        assert_eq!(p.due(ms(500)).len(), 0);
        assert_eq!(p.played(ms(500)), 20);
        p.pause(false, ms(500));
        // (the program has the frames up to 60 already)
        assert_eq!(p.due(ms(510)).len(), 10);
        assert_eq!(p.played(ms(510)), 30);
    }

    #[test]
    fn a_jump_drops_what_waits_and_shortens_what_follows_by_what_the_program_still_plays() {
        let mut p = pacer();
        p.pause(false, ms(0));
        p.write(&[0.1; 200], ms(0));
        assert_eq!(p.due(ms(100)).len(), 140);
        p.flush(ms(100));
        assert_eq!((p.played(ms(100)), p.queue.len()), (100, 0));
        // the program still plays 40 old frames: of the new sound the first 40 are left out, and the rest is on time
        p.write(&[0.9; 200], ms(100));
        let first = p.due(ms(100));
        assert_eq!(first.len(), 0);
        let next = p.due(ms(110));
        assert_eq!(next, vec![0.9; 10]);
        assert_eq!(p.played(ms(110)), 110);
    }

    #[test]
    fn a_queue_that_ran_dry_starts_the_clock_at_the_new_samples() {
        let mut p = pacer();
        p.pause(false, ms(0));
        p.write(&[0.5; 100], ms(0));
        p.due(ms(1000));
        assert_eq!(p.played(ms(1000)), 100);
        p.write(&[0.5; 100], ms(1000));
        assert_eq!(p.played(ms(1010)), 110);
        assert_eq!(p.due(ms(1010)).len(), 50);
    }

    #[test]
    fn two_channels_are_counted_in_frames() {
        let mut p = Pacer::new(1000, 2);
        p.pause(false, ms(0));
        assert_eq!(p.write(&[0.5; 100], ms(0)), 50);
        assert_eq!(p.due(ms(0)).len(), 80);
    }
}
