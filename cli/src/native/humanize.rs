//! Human-like input behaviour for stealth.
//!
//! When chrome-use drives a real Chrome over CDP, the input events it
//! dispatches are already `isTrusted` — but a click that teleports the cursor
//! straight to an element's exact centre, with no approach path and zero delay
//! between move/press/release, is a behavioural tell that advanced anti-bot
//! vendors (Akamai, PerimeterX, DataDome) look for.
//!
//! This module produces **human-like motion plans** — curved, eased cursor
//! trajectories and variable keystroke timing — as *pure data*. It performs no
//! I/O and knows nothing about CDP: callers turn the returned steps into
//! `Input.dispatchMouseEvent` / `dispatchKeyEvent` calls. Keeping the maths pure
//! makes the easing/jitter/detection logic unit-testable and deterministic
//! (every randomised value comes from a caller-supplied seed).
//!
//! Design (see brainstorm 2026-06-11):
//! - Three levels: [`HumanizeLevel::Off`] (instant, today's behaviour),
//!   `Fast` (a few cheap eased steps), `Human` (full curved trajectory + jitter).
//! - Baseline is `Off`; the daemon escalates a session to `Human` when
//!   [`detect_level`] spots a known anti-bot vendor on the page. `--humanize` /
//!   `AGENT_BROWSER_HUMANIZE` force a fixed level.
//! - Humanization only changes *how* the cursor reaches a target, never *which*
//!   element is hit: the landing jitter stays inside the caller-provided bounds.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// ---- daemon-wide runtime state -------------------------------------------
//
// The pure motion maths above are stateless. The daemon drives one active page
// at a time, so we keep the *current* humanize level and last cursor position
// in process-global slots rather than threading them through every call site.
// (The adaptive detector flips the level per navigation; `dispatch_click` reads
// the level + cursor here, so no signature in the click/type call graph has to
// change.)

/// `AGENT_BROWSER_HUMANIZE` forces a fixed level, overriding the adaptive
/// detector. Parsed once.
fn env_override() -> Option<HumanizeLevel> {
    static OVERRIDE: OnceLock<Option<HumanizeLevel>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("AGENT_BROWSER_HUMANIZE")
            .ok()
            .and_then(|s| HumanizeLevel::parse(&s))
    })
}

fn session_level() -> &'static Mutex<HumanizeLevel> {
    static LEVEL: OnceLock<Mutex<HumanizeLevel>> = OnceLock::new();
    LEVEL.get_or_init(|| Mutex::new(HumanizeLevel::Fast))
}

fn last_cursor_slot() -> &'static Mutex<(f64, f64)> {
    static CURSOR: OnceLock<Mutex<(f64, f64)>> = OnceLock::new();
    CURSOR.get_or_init(|| Mutex::new((0.0, 0.0)))
}

fn last_move_slot() -> &'static Mutex<Option<Instant>> {
    static MOVED: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    MOVED.get_or_init(|| Mutex::new(None))
}

/// A pointer chrome-use has not moved for this long is at rest: the next move
/// starts a new reach, as when a hand goes back to the mouse. Commands arrive
/// seconds apart, so nearly every command's first move starts from rest;
/// moves inside one command (wheel-into-view loops, header recovery) do not.
pub const REST_AFTER: Duration = Duration::from_millis(300);

/// True when no pointer move has been recorded in this process for
/// [`REST_AFTER`], or none ever was.
pub fn pointer_at_rest() -> bool {
    last_move_slot()
        .lock()
        .unwrap()
        .is_none_or(|t| t.elapsed() >= REST_AFTER)
}

/// The level that should apply right now: the env override if set, else the
/// level the detector last chose for the active page.
pub fn active_level() -> HumanizeLevel {
    env_override().unwrap_or_else(|| *session_level().lock().unwrap())
}

/// Set by the adaptive detector after navigation. Ignored while an env override
/// is in force (so `--humanize` always wins).
pub fn set_detected_level(level: HumanizeLevel) {
    *session_level().lock().unwrap() = level;
}

/// Where the virtual cursor currently sits, so the next move starts from there
/// instead of teleporting.
pub fn last_cursor() -> (f64, f64) {
    *last_cursor_slot().lock().unwrap()
}

/// Record the cursor landing point after a move/click. Also marks the pointer
/// as just moved, for [`pointer_at_rest`].
pub fn set_last_cursor(p: (f64, f64)) {
    *last_cursor_slot().lock().unwrap() = p;
    *last_move_slot().lock().unwrap() = Some(Instant::now());
}

/// A fresh seed per action so repeated clicks on the same point still vary.
/// The sequence starts from a random point per process: a fixed start gave
/// every daemon the same first trajectories and keystroke gaps, a pattern
/// that repeats across runs. The motion maths stay pure and take the seed as
/// an argument, so tests that need determinism pass their own.
pub fn next_seed() -> u64 {
    static COUNTER: OnceLock<AtomicU64> = OnceLock::new();
    COUNTER
        .get_or_init(|| {
            let mut b = [0u8; 8];
            let start = match getrandom::getrandom(&mut b) {
                Ok(()) => u64::from_le_bytes(b),
                Err(_) => uuid::Uuid::new_v4().as_u64_pair().0,
            };
            AtomicU64::new(start)
        })
        .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
        .rotate_left(17)
}

/// Raises the level to at least `floor` until dropped, then puts back the
/// level that was set before. An `AGENT_BROWSER_HUMANIZE` override still wins.
/// For input a site adapter asks for (`args.ui`), which goes to sites such as
/// Douyin or Bilibili whose own bot checks the vendor detector does not know.
pub struct LevelFloor(HumanizeLevel);

pub fn floor_level(floor: HumanizeLevel) -> LevelFloor {
    let mut slot = session_level().lock().unwrap();
    let prev = *slot;
    if rank(floor) > rank(prev) {
        *slot = floor;
    }
    LevelFloor(prev)
}

impl Drop for LevelFloor {
    fn drop(&mut self) {
        *session_level().lock().unwrap() = self.0;
    }
}

fn rank(level: HumanizeLevel) -> u8 {
    match level {
        HumanizeLevel::Off => 0,
        HumanizeLevel::Fast => 1,
        HumanizeLevel::Human => 2,
    }
}

/// How human-like input motion should be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HumanizeLevel {
    /// Instant: a single move to the exact point, no delays. From rest a
    /// long move becomes a few unslept reports (see [`move_path_at_rest`]).
    #[default]
    Off,
    /// A few eased steps with small delays — cheap cover for ordinary sites.
    Fast,
    /// Full curved, decelerating trajectory with landing jitter and press
    /// dwell — for pages guarded by behavioural anti-bot systems.
    Human,
}

impl HumanizeLevel {
    /// Parse a user-supplied level (`--humanize` / `AGENT_BROWSER_HUMANIZE`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "instant" | "0" => Some(Self::Off),
            "fast" | "light" | "low" => Some(Self::Fast),
            "human" | "full" | "high" | "max" => Some(Self::Human),
            _ => None,
        }
    }

    pub fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }
}

/// One step of a humanized cursor move: dispatch `mouseMoved` to (`x`, `y`),
/// then sleep for `delay` before the next step. The final step's point is where
/// the press/release should land.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoveStep {
    pub x: f64,
    pub y: f64,
    pub delay: Duration,
}

/// Tiny deterministic PRNG (xorshift64*). Seeded by the caller so trajectories
/// are reproducible in tests; we avoid pulling in the `rand` crate and never
/// call a wall-clock/global RNG (which would also break workflow replay).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Avoid the zero state, which xorshift cannot escape.
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        // Top 53 bits → f64 mantissa.
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in [-1, 1).
    fn signed(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }
}

/// Smootherstep ease (zero velocity at both ends) — used to bias the per-step
/// timing so the cursor accelerates away from the start and decelerates into
/// the target, the way a hand does.
fn ease(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Cubic Bézier point at parameter `t`.
fn bezier(p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64), t: f64) -> (f64, f64) {
    let u = 1.0 - t;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    (
        a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
        a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
    )
}

/// Pick a landing point inside `bbox` (`x`, `y`, `width`, `height`). `Off`
/// returns the exact centre; `Fast`/`Human` jitter around the centre but stay
/// well inside the element so the click still lands on it.
pub fn landing_point(bbox: (f64, f64, f64, f64), level: HumanizeLevel, seed: u64) -> (f64, f64) {
    let (bx, by, bw, bh) = bbox;
    let cx = bx + bw / 2.0;
    let cy = by + bh / 2.0;
    if level.is_off() || bw <= 1.0 || bh <= 1.0 {
        return (cx, cy);
    }
    // Keep within the inner 60% so jitter never lands on a neighbouring element
    // or the element's padding/edge.
    let spread = match level {
        HumanizeLevel::Human => 0.30,
        _ => 0.15,
    };
    let mut rng = Rng::new(seed);
    (
        cx + rng.signed() * bw * spread,
        cy + rng.signed() * bh * spread,
    )
}

/// Largest share of the distance one step of an `n`-step smootherstep path
/// covers: the curve's peak slope, 15/8, over `n`.
const EASE_PEAK_SLOPE: f64 = 1.875;

/// Steps an eased path over `dist` needs so that no single report moves more
/// than about `max_report_px`, within `min..=max`.
fn steps_for_report_cap(dist: f64, max_report_px: f64, min: usize, max: usize) -> usize {
    ((dist * EASE_PEAK_SLOPE / max_report_px).ceil() as usize).clamp(min, max)
}

/// Build the cursor path from `from` to `to`. The last [`MoveStep`] is the
/// landing point. `Off` yields a single zero-delay step at `to` (today's
/// teleport), so callers can use one code path for every level. This is the
/// path for a pointer already in motion; see [`move_path_at_rest`].
pub fn move_path(
    from: (f64, f64),
    to: (f64, f64),
    level: HumanizeLevel,
    seed: u64,
) -> Vec<MoveStep> {
    move_path_at_rest(from, to, level, seed, false)
}

/// [`move_path`] for a pointer that may be at rest ([`pointer_at_rest`]).
///
/// From rest, a hand accelerates away: the first report is small and the
/// distance is spread over several reports. `Human` already moves that way.
/// `Off` used to teleport the whole distance in one report and `Fast`'s 3–6
/// steps put up to ~29% of the distance in one report (#771), so from rest:
///
/// - `Off` takes 3–6 eased reports with no added sleeps (each still waits for
///   Chrome's acknowledgement, about one frame on a page with pointer
///   listeners), sized toward 120 px each;
/// - `Fast` takes 4–12 reports sized toward 80 px each; its sleeps shrink in
///   proportion to the added reports, whose acknowledgements pace the move,
///   so a click takes about as long as before.
pub fn move_path_at_rest(
    from: (f64, f64),
    to: (f64, f64),
    level: HumanizeLevel,
    seed: u64,
    at_rest: bool,
) -> Vec<MoveStep> {
    let dist = (to.0 - from.0).hypot(to.1 - from.1);
    // A short hop is one report even from rest: a hand covers it in a frame.
    let rest_path = at_rest && dist >= REST_SINGLE_REPORT_PX;
    if (level.is_off() && !rest_path) || dist < 1.0 {
        return vec![MoveStep {
            x: to.0,
            y: to.1,
            delay: Duration::ZERO,
        }];
    }

    let (steps, total_ms, arc) = match level {
        HumanizeLevel::Off => (steps_for_report_cap(dist, 120.0, 3, 6), 0.0, 0.03),
        HumanizeLevel::Fast => {
            let moving = ((dist / 120.0).round() as usize).clamp(3, 6);
            let budget = (dist * 0.35).clamp(40.0, 130.0);
            if rest_path {
                // Every report waits for Chrome's acknowledgement (about a
                // frame on a page with pointer listeners), so the extra
                // reports already take time: shrink the sleeps in proportion
                // to keep the move about as long as the in-motion path.
                let s = steps_for_report_cap(dist, 80.0, 4, 12).max(moving);
                (s, budget * moving as f64 / s as f64, 0.06)
            } else {
                (moving, budget, 0.06)
            }
        }
        HumanizeLevel::Human => {
            let s = ((dist / 45.0).round() as usize).clamp(8, 24);
            (s, (dist * 0.9).clamp(140.0, 650.0), 0.16)
        }
    };

    let mut rng = Rng::new(seed);

    // Two control points along the line, pushed perpendicular to it to bow the
    // path into a gentle, slightly asymmetric arc.
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let (nx, ny) = (-dy / dist, dx / dist); // unit normal
    let bow = dist * arc * rng.signed();
    let ctrl = |frac: f64, jitter: f64, rng: &mut Rng| {
        let base = (from.0 + dx * frac, from.1 + dy * frac);
        let off = bow * (1.0 + jitter * rng.signed());
        (base.0 + nx * off, base.1 + ny * off)
    };
    let p1 = ctrl(0.33, 0.4, &mut rng);
    let p2 = ctrl(0.66, 0.4, &mut rng);

    let mut out = Vec::with_capacity(steps);
    let mut prev_ease = 0.0;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        // Ease maps wall-time progress so most points cluster near the ends
        // (slow start, slow finish, fast middle).
        let te = ease(t);
        let (x, y) = bezier(from, p1, p2, to, te);
        let frac = te - prev_ease;
        prev_ease = te;
        out.push(MoveStep {
            x,
            y,
            delay: Duration::from_micros((total_ms * frac * 1000.0).max(0.0) as u64),
        });
    }
    // Guarantee the final point is exactly the target.
    if let Some(last) = out.last_mut() {
        last.x = to.0;
        last.y = to.1;
    }
    out
}

/// Below this distance a move from rest is still a single report.
const REST_SINGLE_REPORT_PX: f64 = 40.0;

/// Split a wheel scroll of (`total_dx`, `total_dy`) into eased segments. `Off`
/// returns a single instant segment (today's one-shot scroll); `Fast`/`Human`
/// break it into several accelerate-then-decelerate chunks with small,
/// jittered inter-segment delays, the way a trackpad/wheel flick actually
/// lands. The segment deltas always sum to the requested total.
pub fn scroll_segments(
    total_dx: f64,
    total_dy: f64,
    level: HumanizeLevel,
    seed: u64,
) -> Vec<(f64, f64, Duration)> {
    if level.is_off() {
        return vec![(total_dx, total_dy, Duration::ZERO)];
    }
    let (segs, base_ms) = match level {
        HumanizeLevel::Fast => (4usize, 18.0),
        _ => (9usize, 28.0),
    };
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(segs);
    let mut prev = 0.0;
    for i in 1..=segs {
        let f = ease(i as f64 / segs as f64);
        let frac = f - prev;
        prev = f;
        let jitter = 1.0 + 0.3 * rng.signed();
        out.push((
            total_dx * frac,
            total_dy * frac,
            Duration::from_millis((base_ms * jitter).max(4.0) as u64),
        ));
    }
    out
}

/// Pause after the pointer arrives and before a regular click presses the
/// button. A hand settles on the target before pressing: `Human` waits
/// 60–200 ms, `Fast` 15–55 ms (it used to press ~6 ms after the last move,
/// faster than any hand). `Off` keeps its instant press. Seeded, never fixed.
pub fn settle_before_press(level: HumanizeLevel, seed: u64) -> Duration {
    let (lo, span) = match level {
        HumanizeLevel::Off => return Duration::ZERO,
        HumanizeLevel::Fast => (15_000, 40_001),
        HumanizeLevel::Human => (60_000, 140_001),
    };
    let mut rng = Rng::new(seed ^ 0xD1B5_4A32_D192_ED03);
    Duration::from_micros(lo + rng.next_u64() % span)
}

/// Pause between two input actions sent back to back (one MCP batch): a
/// person looks at the page before the next click or keystroke. `Fast`
/// waits 180–520 ms, `Human` 350–1100 ms and now and then up to 0.9 s
/// more. `Off` waits nothing; callers that must never send input back to
/// back floor the level at `Fast`. Seeded, never fixed.
pub fn pause_between_actions(level: HumanizeLevel, seed: u64) -> Duration {
    let (lo, span, look_chance, look_extra) = match level {
        HumanizeLevel::Off => return Duration::ZERO,
        HumanizeLevel::Fast => (180_000, 340_001, 0.0, 0.0),
        HumanizeLevel::Human => (350_000, 750_001, 0.1, 900_000.0),
    };
    let mut rng = Rng::new(seed ^ 0x8CB9_2BA7_2F3D_8DD7);
    let mut micros = lo + rng.next_u64() % span;
    if rng.unit() < look_chance {
        micros += (rng.unit() * look_extra) as u64;
    }
    Duration::from_micros(micros)
}

/// Dwell between `mousePressed` and `mouseReleased` (a real click isn't
/// instantaneous). Zero for `Off`.
pub fn press_dwell(level: HumanizeLevel, seed: u64) -> Duration {
    match level {
        HumanizeLevel::Off => Duration::ZERO,
        HumanizeLevel::Fast => Duration::from_millis(20 + (seed % 30)),
        HumanizeLevel::Human => Duration::from_millis(50 + (seed % 90)),
    }
}

/// How long a key is held between `keyDown` and `keyUp`. A real key press
/// lasts tens of milliseconds; back-to-back CDP events give ~2 ms, which
/// detectors score as injected (`key-press-dwell-duration`). Log-normal, the
/// shape measured typing dwell has: `Fast` roughly 30–70 ms (median ~46),
/// `Human` roughly 50–140 ms (median ~84). Zero for `Off`.
pub fn key_dwell(level: HumanizeLevel, seed: u64) -> Duration {
    let (median, sigma, lo, hi) = match level {
        HumanizeLevel::Off => return Duration::ZERO,
        HumanizeLevel::Fast => (46.0_f64, 0.22, 30.0, 70.0),
        HumanizeLevel::Human => (84.0_f64, 0.25, 50.0, 140.0),
    };
    let mut rng = Rng::new(seed);
    // Box-Muller: a standard normal from two uniforms. `1 - unit()` is in
    // (0, 1], so the log is finite.
    let z = (-2.0 * (1.0 - rng.unit()).ln()).sqrt() * (std::f64::consts::TAU * rng.unit()).cos();
    let ms = (median * (sigma * z).exp()).clamp(lo, hi);
    Duration::from_micros((ms * 1000.0) as u64)
}

/// The pause after a key is released, before the next key goes down, when
/// the key was held for `dwell` and the cadence asked for `gap` between
/// presses. The dwell comes out of the gap so typing speed is unchanged
/// wherever the gap is longer than the dwell. Where it is not (most of
/// `Fast`'s ~25 ms cadence), the press-to-press time becomes the dwell plus a
/// small jittered floor: a keyUp and the next keyDown in the same
/// millisecond is a tell of its own. Zero for `Off` and for a zero gap.
pub fn flight_after_dwell(
    gap: Duration,
    dwell: Duration,
    level: HumanizeLevel,
    seed: u64,
) -> Duration {
    if level.is_off() || gap.is_zero() {
        return gap.saturating_sub(dwell);
    }
    let floor = Duration::from_millis(4 + seed % 9);
    gap.saturating_sub(dwell).max(floor)
}

/// Per-character delays for typing `len` characters. `Off` is all-zero (use a
/// single `Input.insertText`); `Fast`/`Human` produce variable inter-keystroke
/// gaps with the occasional longer "think" pause, like a real typist.
pub fn keystroke_delays(len: usize, level: HumanizeLevel, seed: u64) -> Vec<Duration> {
    if level.is_off() || len == 0 {
        return vec![Duration::ZERO; len];
    }
    let (mean, jitter, pause_chance, pause_extra) = match level {
        HumanizeLevel::Fast => (25.0, 15.0, 0.0, 0.0),
        _ => (95.0, 55.0, 0.06, 220.0),
    };
    let mut rng = Rng::new(seed);
    (0..len)
        .map(|_| {
            let mut ms = (mean + rng.signed() * jitter).max(8.0);
            if pause_chance > 0.0 && rng.unit() < pause_chance {
                ms += rng.unit() * pause_extra;
            }
            Duration::from_millis(ms as u64)
        })
        .collect()
}

/// Page signals sampled after navigation, used to decide whether to escalate a
/// session to [`HumanizeLevel::Human`]. All strings are matched case-insensitively.
#[derive(Debug, Default, Clone)]
pub struct DetectSignals {
    /// Cookie names present on the document (e.g. `_abck`, `datadome`).
    pub cookie_names: Vec<String>,
    /// `src` of loaded scripts.
    pub script_urls: Vec<String>,
    /// Names of suspicious globals on `window` (e.g. `_px`, `bmak`).
    pub window_globals: Vec<String>,
}

/// Known behavioural anti-bot fingerprints: (substring, vendor). Matched against
/// cookie names, script URLs, and window globals.
const VENDOR_MARKERS: &[(&str, &str)] = &[
    ("_abck", "akamai"),
    ("bm_sz", "akamai"),
    ("ak_bmsc", "akamai"),
    ("bmak", "akamai"),
    ("_px", "perimeterx"),
    ("perimeterx", "perimeterx"),
    ("px-cloud", "perimeterx"),
    ("datadome", "datadome"),
    ("kpsdk", "kasada"),
    ("incap_ses", "imperva"),
    ("visid_incap", "imperva"),
    ("reese84", "imperva"),
    ("__cf_bm", "cloudflare-bot-mgmt"),
];

/// The anti-bot vendors whose markers appear in `signals`, deduped, in marker
/// order (for `site analyze`).
pub fn detected_vendors(signals: &DetectSignals) -> Vec<&'static str> {
    let hay: Vec<String> = signals
        .cookie_names
        .iter()
        .chain(signals.script_urls.iter())
        .chain(signals.window_globals.iter())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let mut out: Vec<&'static str> = Vec::new();
    for (marker, vendor) in VENDOR_MARKERS {
        if hay.iter().any(|h| h.contains(marker)) && !out.contains(vendor) {
            out.push(vendor);
        }
    }
    out
}

/// Sites that run their own bot checks the vendor markers do not reveal
/// (ByteDance, Xiaohongshu, Bilibili, X...): input there is always `Human`.
/// Matched on the host and its parent domains.
pub const HIGH_RISK_HOSTS: &[&str] = &[
    "douyin.com",
    "tiktok.com",
    "xiaohongshu.com",
    "bilibili.com",
    "x.com",
    "twitter.com",
    "weibo.com",
    "kuaishou.com",
    "zhihu.com",
    "taobao.com",
    "tmall.com",
    "jd.com",
    "pinduoduo.com",
    "instagram.com",
    "facebook.com",
    "linkedin.com",
    "youtube.com",
];

/// The level a page starts at before vendor markers are looked at: `Human`
/// on a [`HIGH_RISK_HOSTS`] site, else `Fast` (stealth by default: curved
/// pointer paths, landing jitter, key presses, at a small cost in speed).
pub fn host_baseline(host: &str) -> HumanizeLevel {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if HIGH_RISK_HOSTS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
    {
        HumanizeLevel::Human
    } else {
        HumanizeLevel::Fast
    }
}

/// Decide the level for a page. Returns `Human` if any known anti-bot vendor is
/// present, otherwise `baseline`. Misses just stay at baseline and false hits
/// only cost a little latency, so matching is deliberately liberal.
pub fn detect_level(signals: &DetectSignals, baseline: HumanizeLevel) -> HumanizeLevel {
    let hay: Vec<String> = signals
        .cookie_names
        .iter()
        .chain(signals.script_urls.iter())
        .chain(signals.window_globals.iter())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let matched = VENDOR_MARKERS
        .iter()
        .any(|(marker, _)| hay.iter().any(|h| h.contains(marker)));
    if matched {
        HumanizeLevel::Human
    } else {
        baseline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_between_actions_vary_within_their_level_and_never_repeat() {
        assert_eq!(pause_between_actions(HumanizeLevel::Off, 7), Duration::ZERO);
        let fast: Vec<Duration> = (0..200)
            .map(|seed| pause_between_actions(HumanizeLevel::Fast, seed))
            .collect();
        assert!(fast.iter().all(|d| (180..=520).contains(&d.as_millis())));
        let human: Vec<Duration> = (0..200)
            .map(|seed| pause_between_actions(HumanizeLevel::Human, seed))
            .collect();
        assert!(human.iter().all(|d| (350..=2000).contains(&d.as_millis())));
        // Jittered, not a fixed sleep.
        let distinct: std::collections::HashSet<_> = fast.iter().collect();
        assert!(distinct.len() > 150);
    }

    #[test]
    fn parse_accepts_known_levels_and_rejects_junk() {
        assert_eq!(HumanizeLevel::parse("off"), Some(HumanizeLevel::Off));
        assert_eq!(HumanizeLevel::parse(" FAST "), Some(HumanizeLevel::Fast));
        assert_eq!(HumanizeLevel::parse("Human"), Some(HumanizeLevel::Human));
        assert_eq!(HumanizeLevel::parse("max"), Some(HumanizeLevel::Human));
        assert_eq!(HumanizeLevel::parse("wat"), None);
    }

    #[test]
    fn off_level_teleports_in_one_step() {
        let path = move_path((0.0, 0.0), (100.0, 50.0), HumanizeLevel::Off, 1);
        assert_eq!(path.len(), 1);
        assert_eq!((path[0].x, path[0].y), (100.0, 50.0));
        assert_eq!(path[0].delay, Duration::ZERO);
    }

    #[test]
    fn humanized_path_is_multi_step_and_lands_exactly_on_target() {
        let to = (640.0, 480.0);
        let path = move_path((10.0, 10.0), to, HumanizeLevel::Human, 42);
        assert!(path.len() >= 8, "human path should have many steps");
        let last = path.last().unwrap();
        assert_eq!((last.x, last.y), to, "final point must equal the target");
        // Path must actually leave the straight line at some point (it's a curve).
        let straight = path.iter().all(|s| {
            let t = (s.x - 10.0) / (to.0 - 10.0);
            (s.y - (10.0 + t * (to.1 - 10.0))).abs() < 0.5
        });
        assert!(!straight, "human path should bow off the straight line");
    }

    #[test]
    fn fast_path_is_shorter_than_human() {
        let fast = move_path((0.0, 0.0), (500.0, 500.0), HumanizeLevel::Fast, 7);
        let human = move_path((0.0, 0.0), (500.0, 500.0), HumanizeLevel::Human, 7);
        assert!(fast.len() < human.len());
        assert!((3..=6).contains(&fast.len()));
    }

    #[test]
    fn move_path_is_deterministic_for_a_seed() {
        let a = move_path((1.0, 2.0), (300.0, 400.0), HumanizeLevel::Human, 99);
        let b = move_path((1.0, 2.0), (300.0, 400.0), HumanizeLevel::Human, 99);
        assert_eq!(a, b);
        let c = move_path((1.0, 2.0), (300.0, 400.0), HumanizeLevel::Human, 100);
        assert_ne!(a, c, "different seeds should differ");
    }

    #[test]
    fn landing_point_stays_inside_bounds_and_centres_when_off() {
        let bbox = (100.0, 100.0, 40.0, 20.0);
        assert_eq!(landing_point(bbox, HumanizeLevel::Off, 1), (120.0, 110.0));
        for seed in 0..200 {
            let (x, y) = landing_point(bbox, HumanizeLevel::Human, seed);
            assert!(x > 100.0 && x < 140.0, "x {x} escaped bbox");
            assert!(y > 100.0 && y < 120.0, "y {y} escaped bbox");
        }
    }

    #[test]
    fn keystroke_delays_zero_when_off_and_positive_otherwise() {
        assert!(keystroke_delays(5, HumanizeLevel::Off, 1)
            .iter()
            .all(|d| *d == Duration::ZERO));
        let human = keystroke_delays(20, HumanizeLevel::Human, 3);
        assert_eq!(human.len(), 20);
        assert!(human.iter().all(|d| *d >= Duration::from_millis(8)));
    }

    #[test]
    fn scroll_segments_sum_to_total_and_single_when_off() {
        let off = scroll_segments(0.0, 600.0, HumanizeLevel::Off, 1);
        assert_eq!(off.len(), 1);
        assert_eq!((off[0].0, off[0].1), (0.0, 600.0));
        assert_eq!(off[0].2, Duration::ZERO);

        let human = scroll_segments(0.0, 600.0, HumanizeLevel::Human, 5);
        assert!(human.len() >= 5);
        let total_dy: f64 = human.iter().map(|s| s.1).sum();
        assert!(
            (total_dy - 600.0).abs() < 1e-6,
            "segments must sum to total"
        );
        assert!(human.iter().all(|s| s.2 >= Duration::from_millis(4)));
    }

    #[test]
    fn detect_escalates_on_known_vendor_else_baseline() {
        let mut s = DetectSignals::default();
        assert_eq!(detect_level(&s, HumanizeLevel::Off), HumanizeLevel::Off);

        s.cookie_names = vec!["sessionid".into(), "_abck".into()];
        assert_eq!(detect_level(&s, HumanizeLevel::Off), HumanizeLevel::Human);

        let s2 = DetectSignals {
            script_urls: vec!["https://cdn.example.com/DataDome-tags.js".into()],
            ..Default::default()
        };
        assert_eq!(detect_level(&s2, HumanizeLevel::Off), HumanizeLevel::Human);

        let s3 = DetectSignals {
            window_globals: vec!["_pxAppId".into()],
            ..Default::default()
        };
        assert_eq!(detect_level(&s3, HumanizeLevel::Fast), HumanizeLevel::Human);

        // Unknown signals keep the baseline.
        let s4 = DetectSignals {
            cookie_names: vec!["cart".into(), "theme".into()],
            ..Default::default()
        };
        assert_eq!(detect_level(&s4, HumanizeLevel::Fast), HumanizeLevel::Fast);
    }

    #[test]
    fn key_dwell_is_zero_off_and_human_sized_otherwise() {
        assert_eq!(key_dwell(HumanizeLevel::Off, 7), Duration::ZERO);
        for (level, lo, hi) in [
            (HumanizeLevel::Fast, 30.0, 70.0),
            (HumanizeLevel::Human, 50.0, 140.0),
        ] {
            let ms: Vec<f64> = (0..2000u64)
                .map(|seed| key_dwell(level, seed.wrapping_mul(0x9E37_79B9)).as_secs_f64() * 1000.0)
                .collect();
            assert!(
                ms.iter().all(|&m| (lo..=hi).contains(&m)),
                "{level:?} out of range"
            );
            let mut sorted = ms.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let median = sorted[sorted.len() / 2];
            assert!(
                median > lo + 5.0 && median < hi - 10.0,
                "{level:?} median {median}"
            );
            // Spread, not a constant: a fixed dwell is as much a tell as 2 ms.
            assert!(sorted[sorted.len() * 9 / 10] - sorted[sorted.len() / 10] > 10.0);
            // Seeded: the same seed gives the same dwell.
            assert_eq!(key_dwell(level, 99), key_dwell(level, 99));
        }
    }

    #[test]
    fn flight_after_dwell_keeps_the_cadence() {
        let ms = Duration::from_millis;
        // A gap longer than the dwell: the press-to-press time is unchanged.
        assert_eq!(
            flight_after_dwell(ms(120), ms(80), HumanizeLevel::Human, 1),
            ms(40)
        );
        // A gap shorter than the dwell never puts keyUp and the next keyDown
        // in the same millisecond.
        let f = flight_after_dwell(ms(20), ms(50), HumanizeLevel::Fast, 3);
        assert!(f >= ms(4) && f <= ms(12), "{f:?}");
        // Off has no dwell and keeps an explicit delay as is.
        assert_eq!(
            flight_after_dwell(ms(30), Duration::ZERO, HumanizeLevel::Off, 1),
            ms(30)
        );
        assert_eq!(
            flight_after_dwell(Duration::ZERO, Duration::ZERO, HumanizeLevel::Off, 1),
            Duration::ZERO
        );
    }
}

#[cfg(test)]
mod click_settle_tests {
    use super::*;

    #[test]
    fn settle_is_seeded_jittered_and_bounded_per_level() {
        let mut gaps = std::collections::HashSet::new();
        let mut fast_gaps = std::collections::HashSet::new();
        for seed in 0..100 {
            let gap = settle_before_press(HumanizeLevel::Human, seed);
            assert!((60..=200).contains(&gap.as_millis()));
            assert_eq!(gap, settle_before_press(HumanizeLevel::Human, seed));
            gaps.insert(gap);
            assert_eq!(
                settle_before_press(HumanizeLevel::Off, seed),
                Duration::ZERO
            );
            let fast = settle_before_press(HumanizeLevel::Fast, seed);
            assert!((15..=55).contains(&fast.as_millis()), "{fast:?}");
            assert_eq!(fast, settle_before_press(HumanizeLevel::Fast, seed));
            fast_gaps.insert(fast);
        }
        assert!(gaps.len() > 50, "Human settle must be jittered");
        assert!(fast_gaps.len() > 50, "Fast settle must be jittered");
    }

    #[test]
    fn human_settle_median_is_well_above_a_frame() {
        let mut gaps: Vec<u128> = (0..400)
            .map(|seed| settle_before_press(HumanizeLevel::Human, seed).as_millis())
            .collect();
        gaps.sort_unstable();
        let median = gaps[gaps.len() / 2];
        assert!((100..=160).contains(&median), "median {median}ms");
    }
}

#[cfg(test)]
mod rest_path_tests {
    use super::*;

    fn max_report(from: (f64, f64), path: &[MoveStep]) -> f64 {
        let mut prev = from;
        let mut max = 0.0_f64;
        for s in path {
            max = max.max((s.x - prev.0).hypot(s.y - prev.1));
            prev = (s.x, s.y);
        }
        max
    }

    fn first_report(from: (f64, f64), path: &[MoveStep]) -> f64 {
        (path[0].x - from.0).hypot(path[0].y - from.1)
    }

    #[test]
    fn off_from_rest_is_a_short_unslept_path_not_one_jump() {
        let from = (20.0_f64, 20.0_f64);
        for (to, seed) in [
            ((760.0_f64, 325.0_f64), 1),
            ((330.0, 180.0), 2),
            ((1200.0, 700.0), 3),
        ] {
            let dist = (to.0 - from.0).hypot(to.1 - from.1);
            let path = move_path_at_rest(from, to, HumanizeLevel::Off, seed, true);
            assert!((3..=6).contains(&path.len()), "{} steps", path.len());
            assert_eq!(*path.last().map(|s| (s.x, s.y)).as_ref().unwrap(), to);
            assert!(path.iter().all(|s| s.delay.is_zero()), "Off must not sleep");
            assert!(
                first_report(from, &path) < dist * 0.1,
                "first report {} of {dist}",
                first_report(from, &path)
            );
            assert!(max_report(from, &path) < dist * 0.65);
        }
    }

    #[test]
    fn off_in_motion_or_short_hop_still_teleports() {
        let path = move_path_at_rest((0.0, 0.0), (400.0, 300.0), HumanizeLevel::Off, 4, false);
        assert_eq!(path.len(), 1);
        let hop = move_path_at_rest((0.0, 0.0), (20.0, 25.0), HumanizeLevel::Off, 4, true);
        assert_eq!(hop.len(), 1);
        assert_eq!((hop[0].x, hop[0].y), (20.0, 25.0));
    }

    #[test]
    fn fast_from_rest_caps_each_report_and_scales_its_sleeps() {
        let from = (20.0_f64, 20.0_f64);
        for (to, seed) in [
            ((760.0_f64, 325.0_f64), 5),
            ((330.0, 180.0), 6),
            ((380.0, 40.0), 7),
        ] {
            let dist = (to.0 - from.0).hypot(to.1 - from.1);
            let moving = move_path_at_rest(from, to, HumanizeLevel::Fast, seed, false);
            let rest = move_path_at_rest(from, to, HumanizeLevel::Fast, seed, true);
            assert!((4..=12).contains(&rest.len()), "{} steps", rest.len());
            assert!(rest.len() >= moving.len());
            assert_eq!(*rest.last().map(|s| (s.x, s.y)).as_ref().unwrap(), to);
            // The bow can stretch a report a little past the cap.
            let cap = if dist * EASE_PEAK_SLOPE / 80.0 <= 12.0 {
                95.0
            } else {
                dist * 0.18
            };
            assert!(
                max_report(from, &rest) <= cap,
                "{} > {cap}",
                max_report(from, &rest)
            );
            assert!(first_report(from, &rest) < 30.0);
            // Sleeps shrink by the step ratio: the added reports' own
            // acknowledgements pay for the extra steps.
            let total = |p: &[MoveStep]| p.iter().map(|s| s.delay).sum::<Duration>();
            let (a, b) = (total(&moving), total(&rest));
            let expected = a.mul_f64(moving.len() as f64 / rest.len() as f64);
            assert!(
                b.abs_diff(expected) <= Duration::from_millis(1),
                "{a:?} vs {b:?}"
            );
        }
    }

    #[test]
    fn fast_in_motion_keeps_its_old_step_count() {
        let path = move_path_at_rest((0.0, 0.0), (500.0, 500.0), HumanizeLevel::Fast, 7, false);
        assert_eq!(
            path,
            move_path((0.0, 0.0), (500.0, 500.0), HumanizeLevel::Fast, 7)
        );
        assert!((3..=6).contains(&path.len()));
    }

    #[test]
    fn human_path_does_not_depend_on_rest() {
        let a = move_path_at_rest((1.0, 2.0), (600.0, 400.0), HumanizeLevel::Human, 9, true);
        let b = move_path_at_rest((1.0, 2.0), (600.0, 400.0), HumanizeLevel::Human, 9, false);
        assert_eq!(a, b);
    }

    #[test]
    fn pointer_rests_after_the_threshold() {
        *last_move_slot().lock().unwrap() = Some(Instant::now());
        assert!(!pointer_at_rest());
        *last_move_slot().lock().unwrap() = Instant::now().checked_sub(REST_AFTER);
        assert!(pointer_at_rest());
    }
}
