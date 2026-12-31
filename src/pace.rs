//! How fast to send requests, so that Drive accepts nearly all of them.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The speed at which requests were accepted is measured over this much time.
const WINDOW: Duration = Duration::from_secs(10);
/// The rate stays below this many times the speed really reached. Otherwise it
/// would rise unnoticed while something else holds us up, and end in a burst.
const AHEAD: f64 = 1.25;
/// Without a refusal for this long there is no need for a limit.
const FORGET: Duration = Duration::from_secs(300);
const SLOWEST: f64 = 2.0;

/// Requests go out evenly spaced: a little slower after each refusal, a little
/// faster while they are accepted. Until the first refusal there is no limit.
#[derive(Default)]
pub struct Pace {
    /// Requests per second.
    rate: Option<f64>,
    /// The rate at the last refusal.
    ceiling: f64,
    next: Option<Instant>,
    slowed: Option<Instant>,
    /// First refusal since anything was accepted.
    stuck: Option<Instant>,
    accepted: VecDeque<Instant>,
    /// Seconds until a reply, on average of late.
    delay: f64,
}

impl Pace {
    pub fn is_limited(&self) -> bool {
        self.rate.is_some()
    }

    pub fn rate(&self) -> f64 {
        self.rate.unwrap_or(f64::INFINITY)
    }

    /// Take the next turn, or learn how long to wait before asking again.
    pub fn turn(&mut self, now: Instant) -> Option<Duration> {
        if self.slowed.is_some_and(|t| now.saturating_duration_since(t) > FORGET) {
            (self.rate, self.slowed, self.next) = (None, None, None);
        }
        let rate = self.rate?;
        let next = self.next.unwrap_or(now);
        if next > now {
            return Some(next - now);
        }
        // Time that was not used is lost: catching up would be a burst.
        self.next = Some(now.max(next) + Duration::from_secs_f64(1.0 / rate));
        None
    }

    /// How many requests to have under way to reach the rate. More of them would
    /// only wait in line and use memory.
    pub fn useful(&self) -> usize {
        // Three times what the average needs: replies are uneven, and an upload
        // may look at the folder first.
        self.rate.map_or(usize::MAX, |rate| (rate * self.delay * 3.0).ceil() as usize + 8)
    }

    /// A request sent at that time was accepted.
    pub fn accepted(&mut self, sent: Instant, now: Instant) {
        self.stuck = None;
        self.delay += (now.saturating_duration_since(sent).as_secs_f64() - self.delay) / 20.0;
        self.accepted.push_back(now);
        let reached = self.measured(now);
        if let Some(rate) = self.rate.as_mut().filter(|rate| **rate < reached * AHEAD) {
            // Quickly back to just below where it went wrong, then carefully on,
            // and faster the longer that goes well.
            let calm = self.slowed.map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f64());
            let share = (if *rate < self.ceiling * 0.95 { 0.04 } else { 0.01 }) + calm * 0.003;
            *rate += share; // for each request, so this share of the rate every second
        }
    }

    /// A request sent at that time was refused.
    pub fn refused(&mut self, sent: Instant, now: Instant) {
        self.stuck.get_or_insert(now);
        if self.slowed.is_some_and(|t| sent <= t) {
            return; // sent before the last change, so it says nothing about the new rate
        }
        let measured = self.measured(now);
        let rate = match self.rate {
            // A little slower, or more if it was far from what is possible.
            Some(rate) if rate > measured * AHEAD => measured.max(rate * 0.7).min(rate * 0.85),
            Some(rate) => rate * 0.85,
            None => measured.clamp(10.0, 100.0),
        }.max(SLOWEST);
        self.ceiling = self.rate.unwrap_or(rate);
        (self.rate, self.slowed) = (Some(rate), Some(now));
    }

    /// How long everything has been refused, if so.
    pub fn stuck(&self, now: Instant) -> Duration {
        self.stuck.map_or(Duration::ZERO, |t| now.saturating_duration_since(t))
    }

    /// Requests accepted per second of late.
    fn measured(&mut self, now: Instant) -> f64 {
        while self.accepted.front().is_some_and(|t| now.saturating_duration_since(*t) > WINDOW) {
            self.accepted.pop_front();
        }
        self.accepted.len() as f64 / WINDOW.as_secs_f64()
    }
}

/// Have this many seconds' worth of files under way. More of them would not arrive
/// any sooner, only all of them late.
const UNDER_WAY: f64 = 20.0;
/// As long as the speed of the connection is not known.
const UNKNOWN: u64 = 16_000_000;
/// They are held in memory.
const MOST: u64 = 256_000_000;
/// The best speed within this time counts: it drops too when there is little to send.
const REMEMBER: Duration = Duration::from_secs(60);

/// How many bytes of files to send at once, by the speed of the connection.
#[derive(Default)]
pub struct Flow {
    /// Bytes sent until recent moments.
    sent: VecDeque<(Instant, u64)>,
    /// Bytes per second: the best one first, then the best one after that, and so on.
    best: VecDeque<(Instant, f64)>,
}

impl Flow {
    /// Whether it is time to measure again.
    pub fn is_due(&self, now: Instant) -> bool {
        self.sent.back().is_none_or(|(t, _)| now.saturating_duration_since(*t) >= Duration::from_millis(100))
    }

    pub fn measure(&mut self, now: Instant, sent: u64) {
        while self.sent.len() > 1 && now.saturating_duration_since(self.sent[1].0) >= Duration::from_secs(2) {
            self.sent.pop_front();
        }
        self.sent.push_back((now, sent));
        let (then, before) = self.sent[0];
        let seconds = now.saturating_duration_since(then).as_secs_f64();
        let speed = sent.saturating_sub(before) as f64 / seconds.max(0.001);
        while self.best.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > REMEMBER) {
            self.best.pop_front();
        }
        if seconds >= 0.5 && speed > 0.0 {
            while self.best.back().is_some_and(|(_, s)| *s <= speed) {
                self.best.pop_back();
            }
            self.best.push_back((now, speed));
        }
    }

    pub fn room(&self) -> u64 {
        self.best.front().map_or(UNKNOWN, |(_, speed)| ((speed * UNDER_WAY) as u64).min(MOST))
    }
}

/// So many downloads at once in the beginning: even a slow line brings small files in time.
const BEGIN: usize = 24;
/// And always this many.
const FEW: usize = 8;
/// While downloads take no longer than this, more of them at once do no harm.
const QUICK: Duration = Duration::from_secs(2);
/// And when they take longer than this, there are too many for the connection.
const SLOW: Duration = Duration::from_secs(5);

/// How many downloads to have under way. On a slow line many at once would all
/// take so long that they are cut off and begin again.
#[derive(Clone, Copy)]
pub struct Downloads(usize);

impl Default for Downloads {
    fn default() -> Self {
        Downloads(BEGIN)
    }
}

impl Downloads {
    pub fn useful(&self) -> usize {
        self.0
    }

    /// Three more for each quick one, so on a fast line there are soon many.
    pub fn ended(&mut self, took: Duration, most: usize) {
        if took <= QUICK {
            self.0 = (self.0 + 3).min(most.max(FEW));
        } else if took >= SLOW {
            self.0 = (self.0 - 1).max(FEW);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files of this size over a line of this speed; the rest of each download takes
    /// 300 ms. Returns the most at once and the seconds for all of them.
    fn simulate_downloads(files: usize, size: f64, speed: f64, begin: usize) -> (usize, f64) {
        let (mut now, mut left, mut most, mut downloads) = (0.0, files, 0, Downloads(begin));
        let mut active: Vec<(f64, f64)> = Vec::new(); // when it began, bytes left
        while left > 0 || !active.is_empty() {
            while left > 0 && active.len() < downloads.useful() {
                active.push((now, size));
                left -= 1;
            }
            most = most.max(active.len());
            now += 0.05;
            let busy = active.iter().filter(|(begun, _)| now - begun > 0.3).count().max(1) as f64;
            active.retain_mut(|(begun, rest)| {
                *rest -= if now - *begun > 0.3 { speed * 0.05 / busy } else { 0.0 };
                if *rest <= 0.0 {
                    downloads.ended(Duration::from_secs_f64(now - *begun), 200);
                }
                *rest > 0.0
            });
        }
        (most, now)
    }

    #[test]
    fn as_many_downloads_as_the_line_can_take() {
        // On a very slow line only a few, which takes no longer than the line needs.
        let (most, seconds) = simulate_downloads(200, 40_000.0, 60_000.0, BEGIN);
        assert!(most == BEGIN && seconds < 145.0, "{most} {seconds}");
        // On a fast line soon all, and nearly as fast as all of them from the start.
        let (most, seconds) = simulate_downloads(5000, 3_000.0, 50_000_000.0, BEGIN);
        let (_, all) = simulate_downloads(5000, 3_000.0, 50_000_000.0, 200);
        assert!(most == 200 && seconds < all + 2.5, "{most} {seconds} {all}");
        // In between, still as fast as the line allows.
        let (most, seconds) = simulate_downloads(2000, 40_000.0, 1_000_000.0, BEGIN);
        let (_, all) = simulate_downloads(2000, 40_000.0, 1_000_000.0, 200);
        assert!((20..150).contains(&most) && seconds < all + 2.5, "{most} {seconds} {all}");

        let mut downloads = Downloads::default();
        (0..50).for_each(|_| downloads.ended(QUICK, 30));
        assert_eq!(downloads.useful(), 30, "never more than wanted");
        (0..50).for_each(|_| downloads.ended(SLOW, 30));
        assert_eq!(downloads.useful(), FEW);
    }

    #[test]
    fn as_much_under_way_as_the_line_can_take() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut flow = Flow::default();
        assert_eq!(flow.room(), UNKNOWN);
        let mut sent = 0;
        // Bytes per second, seconds, and what there is room for in the end.
        let mut ms = 0;
        for (speed, seconds, room) in [(1_000_000, 5, 20_000_000), (100_000_000, 5, MOST), (1_000_000, 30, MOST),
                                       (1_000_000, 40, 20_000_000), (0, 30, 20_000_000), (0, 40, UNKNOWN), (5_000_000, 5, 100_000_000)] {
            for _ in 0..seconds * 5 {
                (ms, sent) = (ms + 200, sent + speed / 5);
                assert!(flow.is_due(at(ms)));
                flow.measure(at(ms), sent);
                assert!(!flow.is_due(at(ms + 50)));
            }
            assert!(flow.room().abs_diff(room) <= room / 100, "{speed} for {seconds} s: {}", flow.room());
        }
        assert!(flow.sent.len() < 15 && flow.best.len() < 400);
    }

    /// Two minutes against a server that accepts only so many requests per
    /// second. Returns the share of them that was used, and the share refused
    /// after the first half minute: the opening burst comes before any refusal.
    fn simulate(workers: usize, limit: f64, latency: u64) -> (f64, f64) {
        let start = Instant::now();
        let mut pace = Pace::default();
        // For each worker: when it is free, and a request (time, accepted) under way.
        let mut all: Vec<(u64, Option<(u64, bool)>, u32)> = vec![(0, None, 0); workers];
        let (mut tokens, mut good, mut bad, mut later) = (30.0_f64, 0, 0, 0);
        for ms in 0..120_000u64 {
            let now = start + Duration::from_millis(ms);
            tokens = (tokens + limit / 1000.0).min(30.0);
            let sleeping = all.iter().filter(|(free, request, tries)| *free > ms && request.is_none() && *tries > 0).count();
            let mut room = pace.useful().saturating_add(sleeping)
                .saturating_sub(all.iter().filter(|(_, request, tries)| request.is_some() || *tries > 0).count());
            for (free, request, tries) in &mut all {
                if *free > ms { continue }
                match request.take() {
                    Some((sent, true)) => { pace.accepted(start + Duration::from_millis(sent), now); good += 1; later += usize::from(ms > 30_000); *tries = 0 }
                    Some((sent, false)) => {
                        pace.refused(start + Duration::from_millis(sent), now);
                        if ms > 30_000 { bad += 1 }
                        *free = ms + (1000 << (*tries).min(4));
                        *tries += 1;
                        assert!(*tries < 9, "gave up");
                    }
                    None if (*tries > 0 || room > 0) && pace.turn(now).is_none() => {
                        room -= usize::from(*tries == 0);
                        let ok = tokens >= 1.0;
                        if ok { tokens -= 1.0 }
                        (*request, *free) = (Some((ms, ok)), ms + latency);
                    }
                    None => {}
                }
            }
        }
        (good as f64 / (limit * 120.0 + 30.0), bad as f64 / (later + bad) as f64)
    }

    #[test]
    fn finds_the_limit_and_stays_just_below() {
        for workers in [16, 64, 200] {
            for limit in [5.0, 15.0, 40.0] {
                for latency in [300, 1000] {
                    let (used, refused) = simulate(workers, limit, latency);
                    println!("{workers:>3} at once, limit {limit:>2}/s, {latency:>4} ms: {:.0}% used, {:.1}% refused", used * 100.0, refused * 100.0);
                    let reachable = (workers as f64 * 1000.0 / latency as f64 / limit).min(1.0);
                    assert!(used > 0.8 * reachable && refused < 0.1, "{workers} {limit} {latency}: {used} {refused}");
                }
            }
        }
    }

    /// Like the real thing: replies take from a fraction of a second to several
    /// seconds, now and then all of them are late, and the limit itself moves.
    /// Returns the used share, the refused share, and the range of the rate.
    fn simulate_uneven(workers: usize, limit: f64, seed: u64) -> (f64, f64, f64, f64) {
        let (start, mut pace, mut random) = (Instant::now(), Pace::default(), seed);
        let mut next = |n: u64| { random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (random >> 33) % n };
        let mut all: Vec<(u64, Option<(u64, bool)>, u32)> = vec![(0, None, 0); workers];
        let (mut tokens, mut offered, mut good, mut bad) = (30.0_f64, 0.0, 0, 0);
        let (mut low, mut high) = (f64::INFINITY, 0.0_f64);
        for ms in 0..300_000u64 {
            let now = start + Duration::from_millis(ms);
            let current = limit * if (ms / 40_000) % 2 == 0 { 1.0 } else { 0.7 };
            tokens = (tokens + current / 1000.0).min(30.0);
            let steady = ms > 60_000;
            if steady {
                offered += current / 1000.0;
                (low, high) = (low.min(pace.rate()), high.max(pace.rate()));
            }
            let sleeping = all.iter().filter(|(free, request, tries)| *free > ms && request.is_none() && *tries > 0).count();
            let mut room = pace.useful().saturating_add(sleeping)
                .saturating_sub(all.iter().filter(|(_, request, tries)| request.is_some() || *tries > 0).count());
            for (free, request, tries) in &mut all {
                if *free > ms { continue }
                match request.take() {
                    Some((sent, true)) => { pace.accepted(start + Duration::from_millis(sent), now); good += u32::from(steady); *tries = 0 }
                    Some((sent, false)) => {
                        pace.refused(start + Duration::from_millis(sent), now);
                        bad += u32::from(steady);
                        *free = ms + (1000 << (*tries).min(4));
                        *tries += 1;
                        assert!(*tries < 9, "gave up");
                    }
                    None if (*tries > 0 || room > 0) && pace.turn(now).is_none() => {
                        room -= usize::from(*tries == 0);
                        let ok = tokens >= 1.0;
                        if ok { tokens -= 1.0 }
                        let late = if ms % 30_000 > 26_000 { 4_000 } else { 0 };
                        let latency = 300 + if next(10) == 0 { next(6_000) } else { next(1_500) } + late;
                        (*request, *free) = (Some((ms, ok)), ms + latency);
                    }
                    None => {}
                }
            }
        }
        (f64::from(good) / offered, f64::from(bad) / f64::from(good + bad), low, high)
    }

    #[test]
    fn stays_steady_when_replies_are_uneven() {
        for workers in [16, 64, 200] {
            for (limit, seed) in [(15.0, 1), (15.0, 2), (30.0, 3)] {
                let (used, refused, low, high) = simulate_uneven(workers, limit, seed);
                println!("uneven: {workers:>3} at once, limit {limit}/s: {:.0}% used, {:.1}% refused, rate {low:.0} to {high:.0}", used * 100.0, refused * 100.0);
                // Sixteen at once cannot reach the higher speeds with such slow replies.
                let reachable = (workers as f64 / 1.9 / limit).min(1.0);
                assert!(used > 0.8 * reachable && refused < 0.1 && (high < limit * 2.0 || low.is_infinite()) && low > limit * 0.3);
            }
        }
    }

    #[test]
    fn only_so_many_at_once_are_useful() {
        let (start, mut pace) = (Instant::now(), Pace::default());
        let at = |ms: u64| start + Duration::from_millis(ms);
        for i in 0..200 {
            pace.accepted(at(i * 50), at(i * 50 + 1000)); // 20 per second, 1 s each
        }
        assert_eq!(pace.useful(), usize::MAX);
        pace.refused(at(10_000), at(11_000));
        assert!((55..=70).contains(&pace.useful()), "{}", pace.useful());
    }

    #[test]
    fn there_is_no_limit_without_a_refusal() {
        let (now, mut pace) = (Instant::now(), Pace::default());
        assert!((0..1000).all(|_| pace.turn(now).is_none()));
        pace.refused(now, now);
        assert!(pace.turn(now).is_none() && pace.turn(now).is_some());
        assert!(pace.turn(now + FORGET * 2).is_none() && !pace.is_limited());
        assert_eq!(pace.useful(), usize::MAX);
    }
}
