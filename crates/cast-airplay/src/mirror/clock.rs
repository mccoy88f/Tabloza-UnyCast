//! The clock of a mirroring session. The receiver reads it over NTP from the sender and shows
//! each frame at the time written in it: both sides must use one clock that never jumps, so it
//! is the monotonic one, not the time of day.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const SECOND: u64 = 1_000_000_000;
/// Seconds from 1900 to 1970, added in NTP and audio sync packets but not in video headers.
const EPOCH: u64 = 2_208_988_800;
/// Start of the clock, away from zero as on a machine that has been on for a day.
const START: u64 = 100_000 * SECOND;
/// How long the smallest delay from the host stays valid.
const WINDOW: i64 = 2_000_000_000;

/// Nanoseconds of the session clock.
pub(crate) fn now() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    START + ORIGIN.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// 32.32 fixed point seconds, as video headers carry them.
pub(crate) fn fixed(ns: u64) -> u64 {
    ((ns / SECOND) << 32) | (((ns % SECOND) << 32) / SECOND)
}

/// The same with the 1900 epoch, as NTP and audio sync packets carry it.
pub(crate) fn ntp(ns: u64) -> u64 {
    fixed(ns + EPOCH * SECOND)
}

/// Answer (0xD3) to a receiver's timing request (0xD2); None for anything else.
pub(crate) fn timing_reply(request: &[u8], received: u64) -> Option<[u8; 32]> {
    if request.len() < 32 || request[1] != 0xD2 {
        return None;
    }
    let mut reply = [0u8; 32];
    reply[0] = 0x80;
    reply[1] = 0xD3;
    reply[2..8].copy_from_slice(&request[2..8]);
    reply[8..16].copy_from_slice(&request[24..32]);
    reply[16..24].copy_from_slice(&ntp(received).to_be_bytes());
    reply[24..32].copy_from_slice(&ntp(now()).to_be_bytes());
    Some(reply)
}

/// A timing request from our port to the receiver's: firewalls that only let answers in then
/// accept the receiver's own requests.
pub(crate) fn timing_request() -> [u8; 32] {
    let mut request = [0u8; 32];
    request[..4].copy_from_slice(&[0x80, 0xD2, 0, 7]);
    request[24..].copy_from_slice(&ntp(now()).to_be_bytes());
    request
}

/// Clock readings from the receiver kept to follow its drift: a minute of feedback answers.
const READINGS: usize = 30;

/// The receiver's own clock (`timingProtocol` PTP), on which Apple receivers want the times of
/// pictures and sound. They name it in the answer to SETUP and date every answer with it, so
/// reading those dates is enough. Unset, times stay on the session clock, read over NTP.
#[derive(Default)]
pub(crate) struct Timeline {
    id: AtomicU64,
    /// Receiver clock minus session clock.
    offset: AtomicI64,
    readings: Mutex<VecDeque<i64>>,
    /// The session was set up on the receiver's clock.
    wanted: AtomicBool,
}

impl Timeline {
    /// Name of the receiver's clock, 0 if times are on the session clock.
    pub fn id(&self) -> u64 {
        self.id.load(Ordering::Relaxed)
    }

    pub fn has_readings(&self) -> bool {
        self.readings
            .lock()
            .is_ok_and(|readings| !readings.is_empty())
    }

    /// Whether the session is on the receiver's clock; if not, names given later are ignored.
    pub fn want(&self, wanted: bool) {
        self.wanted.store(wanted, Ordering::SeqCst);
        if !wanted {
            self.id.store(0, Ordering::SeqCst);
        }
    }

    pub fn follow(&self, id: u64) {
        if self.wanted.load(Ordering::SeqCst) {
            self.id.store(id, Ordering::SeqCst);
        }
    }

    /// The receiver's clock said `receiver_ms` in an answer that arrived at `arrived`. The way
    /// back only makes a reading look late: the largest difference is the closest.
    pub fn read(&self, receiver_ms: u64, arrived: u64) {
        let Ok(receiver) = i64::try_from(receiver_ms.saturating_mul(1_000_000)) else {
            return;
        };
        if let Ok(mut readings) = self.readings.lock() {
            if readings.len() == READINGS {
                readings.pop_front();
            }
            readings.push_back(receiver - arrived as i64);
            let best = readings.iter().max().copied().unwrap_or_default();
            self.offset.store(best, Ordering::Relaxed);
        }
    }

    /// A time of the session clock on the clock the receiver follows.
    pub fn at(&self, ns: u64) -> u64 {
        if self.id() == 0 {
            return ns;
        }
        ns.saturating_add_signed(self.offset.load(Ordering::Relaxed))
    }
}

/// Puts the host's presentation times on the session clock. The host pushes each frame some time
/// after it was captured, with jitter that only adds delay: the smallest `arrival - pts` of the
/// last two seconds is the steady part.
#[derive(Default)]
pub(crate) struct PtsMapper {
    offsets: VecDeque<(i64, i64)>,
}

impl PtsMapper {
    /// Record a frame that arrives now and return its time on the session clock.
    pub fn observe(&mut self, pts_us: u64, arrival: u64) -> u64 {
        let arrival = arrival as i64;
        let offset = arrival - (pts_us * 1000) as i64;
        while self.offsets.back().is_some_and(|(_, last)| *last >= offset) {
            self.offsets.pop_back();
        }
        self.offsets.push_back((arrival, offset));
        while self
            .offsets
            .front()
            .is_some_and(|(at, _)| *at < arrival - WINDOW)
        {
            self.offsets.pop_front();
        }
        self.map(pts_us).unwrap_or(arrival as u64)
    }

    /// Time of `pts_us` on the session clock, once a frame has been observed.
    pub fn map(&self, pts_us: u64) -> Option<u64> {
        let (_, offset) = self.offsets.front()?;
        u64::try_from((pts_us * 1000) as i64 + offset).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_timing_requests_only() {
        let mut request = timing_request();
        request[2..4].copy_from_slice(&[1, 2]);
        let received = now();
        let reply = timing_reply(&request, received).unwrap();
        assert_eq!(&reply[..4], &[0x80, 0xD3, 1, 2]);
        assert_eq!(reply[8..16], request[24..32]);
        assert_eq!(reply[16..24], ntp(received).to_be_bytes());
        assert!(timing_reply(&reply, received).is_none());
        assert!(timing_reply(&request[..20], received).is_none());
    }

    #[test]
    fn follows_the_receivers_clock_by_its_fastest_answers() {
        let timeline = Timeline::default();
        timeline.read(5_000, 1_000_000_000);
        assert_eq!(timeline.at(7), 7, "no receiver clock");
        timeline.follow(9);
        assert_eq!(timeline.at(7), 7, "not asked for");
        timeline.want(true);
        timeline.follow(9);
        assert_eq!(timeline.at(1_000_000_000), 5_000_000_000);
        // 30 ms on the way back: not believed. 2 ms less than the first: better.
        timeline.read(6_000, 2_030_000_000);
        assert_eq!(timeline.at(1_000_000_000), 5_000_000_000);
        timeline.read(7_000, 2_998_000_000);
        assert_eq!(timeline.at(1_000_000_000), 5_002_000_000);
        // A slower receiver clock is followed once the old readings are gone.
        for n in 0..READINGS as u64 {
            timeline.read(8_000 + n * 1000, 4_010_000_000 + n * SECOND);
        }
        assert_eq!(timeline.at(1_000_000_000), 4_990_000_000);
    }

    #[test]
    fn fixed_point_times_keep_the_fraction() {
        assert_eq!(fixed(1_500_000_000), (1 << 32) | (1 << 31));
        assert_eq!(ntp(0) >> 32, EPOCH);
    }

    #[test]
    fn mapping_ignores_jitter_and_follows_a_lasting_delay() {
        let mut mapper = PtsMapper::default();
        let ms = 1_000_000u64;
        assert_eq!(mapper.map(0), None);
        assert_eq!(mapper.observe(0, START), START);
        // Pushed 15 ms late: its time does not move.
        assert_eq!(mapper.observe(40_000, START + 55 * ms), START + 40 * ms);
        // Every frame 50 ms late from here on: adopted once the window has passed.
        let mut mapped = 0;
        for n in 2..100u64 {
            mapped = mapper.observe(n * 40_000, START + (n * 40 + 50) * ms);
        }
        assert_eq!(mapped, START + (99 * 40 + 50) * ms);
    }
}
