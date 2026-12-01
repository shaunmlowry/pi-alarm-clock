//! Single-threaded backlight controller with precedence stack (slice 4).
//!
//! Owns sysfs `brightness` and `bl_power` (boot-time discovery, no-op fallback
//! if absent), computes the effective display policy each tick from four inputs
//! by precedence: `Strobe > BedtimeOff > Override > Dynamic`. Only the winner
//! writes hardware.

use chrono::{DateTime, Datelike, Local, NaiveTime, Weekday};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::{info, warn};

// ── Backlight sysfs discovery ─────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct BacklightHandle {
    path: PathBuf,
    max_brightness: u32,
}

impl BacklightHandle {
    fn discover() -> Option<Self> {
        let entries = match fs::read_dir("/sys/class/backlight") {
            Ok(e) => e,
            Err(_) => {
                info!("display: no /sys/class/backlight — no-op controller");
                return None;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let max_path = path.join("max_brightness");
            match fs::read_to_string(&max_path) {
                Ok(s) => {
                    if let Ok(max) = s.trim().parse::<u32>() {
                        info!(
                            "display: discovered backlight at {} (max={})",
                            path.display(),
                            max
                        );
                        return Some(Self {
                            path,
                            max_brightness: max,
                        });
                    }
                }
                Err(e) => warn!("display: failed to read max_brightness: {e}"),
            }
        }
        info!("display: no backlight device found — no-op controller");
        None
    }

    fn set_brightness(&self, value: u32) {
        let clamped = value.min(self.max_brightness);
        let p = self.path.join("brightness");
        if let Err(e) = fs::write(&p, clamped.to_string()) {
            warn!("display: failed to write brightness {clamped}: {e}");
        }
    }

    /// Write `bl_power` (0 = on, 1 = off). Returns `true` on success so the
    /// caller can fall back to zeroing `brightness` when the attribute is not
    /// writable by the app's user (e.g. the panel exposes it root-owned).
    fn set_bl_power(&self, on: bool) -> bool {
        let p = self.path.join("bl_power");
        let val = if on { "0" } else { "1" };
        match fs::write(&p, val) {
            Ok(()) => true,
            Err(e) => {
                warn!("display: failed to write bl_power {val}: {e}");
                false
            }
        }
    }

    fn current_brightness(&self) -> u8 {
        let p = self.path.join("brightness");
        match fs::read_to_string(&p) {
            Ok(s) => {
                let raw: u32 = s.trim().parse().unwrap_or(0);
                if self.max_brightness == 0 {
                    return 0;
                }
                ((raw as f64 / self.max_brightness as f64) * 100.0) as u8
            }
            Err(e) => {
                warn!("display: failed to read brightness: {e}");
                0
            }
        }
    }
}

// ── Bedtime configuration ────────────────────────────────────────────────────

/// Parse a bedroom window from either an inline JSON object
/// (`{"start":"22:00","end":"06:00"}`) or a legacy nested JSON *string*.
fn parse_window(v: &serde_json::Value) -> Option<BedtimeWindow> {
    if let Some(s) = v.as_str() {
        return BedtimeWindow::from_json(s);
    }
    BedtimeWindow::from_json(&v.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BedtimeWindow {
    pub start: NaiveTime,
    pub end: NaiveTime,
}

impl BedtimeWindow {
    pub fn contains(&self, now: NaiveTime) -> bool {
        if self.end == self.start {
            // Zero-length window is empty (previously interpreted as 24/7).
            false
        } else if self.end > self.start {
            now >= self.start && now < self.end
        } else {
            now >= self.start || now < self.end
        }
    }

    /// Serialize to JSON string for persistence.
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "start": self.start.format("%H:%M").to_string(),
            "end": self.end.format("%H:%M").to_string(),
        })
        .to_string()
    }

    /// Deserialize from JSON string.
    pub fn from_json(s: &str) -> Option<Self> {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
            let start_str = v.get("start")?.as_str()?;
            let end_str = v.get("end")?.as_str()?;
            let start = NaiveTime::parse_from_str(start_str, "%H:%M").ok()?;
            let end = NaiveTime::parse_from_str(end_str, "%H:%M").ok()?;
            Some(Self { start, end })
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedtimeConfig {
    pub weekday: BedtimeWindow,
    pub weekend: BedtimeWindow,
}

impl BedtimeConfig {
    fn window_for(&self, weekday: Weekday) -> &BedtimeWindow {
        match weekday {
            Weekday::Fri | Weekday::Sat | Weekday::Sun => &self.weekend,
            _ => &self.weekday,
        }
    }

    pub fn is_bedtime(&self, now: DateTime<Local>) -> bool {
        let window = self.window_for(now.weekday());
        window.contains(now.time())
    }

    /// Serialize to a JSON string for persistence in kv_config.
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "weekday": { "start": self.weekday.start.format("%H:%M").to_string(), "end": self.weekday.end.format("%H:%M").to_string() },
            "weekend": { "start": self.weekend.start.format("%H:%M").to_string(), "end": self.weekend.end.format("%H:%M").to_string() },
        }).to_string()
    }

    /// Deserialize from a JSON string stored in kv_config.
    pub fn from_json(s: Option<&str>) -> Self {
        match s {
            None | Some("") => Self::default(),
            Some(s) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
                    let wd = parse_window(&v["weekday"]);
                    let we = parse_window(&v["weekend"]);
                    if let (Some(wd), Some(we)) = (wd, we) {
                        return Self {
                            weekday: wd,
                            weekend: we,
                        };
                    }
                }
                Self::default()
            }
        }
    }
}

impl Default for BedtimeConfig {
    fn default() -> Self {
        Self {
            weekday: BedtimeWindow {
                start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(6, 0, 0).unwrap(),
            },
            weekend: BedtimeWindow {
                start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
            },
        }
    }
}

// ── VisualConfig (task 2.1) ──────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisualConfig {
    Off,
    On {
        brightness: u8,
        pulse_period_ms: u64,
        color: String,
    },
}

impl VisualConfig {
    pub fn to_json(&self) -> Option<String> {
        match self {
            VisualConfig::Off => None,
            VisualConfig::On { brightness, pulse_period_ms, color } => {
                Some(serde_json::json!({ "brightness": brightness, "pulse_period_ms": pulse_period_ms, "color": color }).to_string())
            }
        }
    }

    pub fn from_json(json: Option<&str>) -> Self {
        match json {
            None | Some("") | Some("null") => VisualConfig::Off,
            Some(s) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
                    let brightness = v
                        .get("brightness")
                        .and_then(|x| x.as_u64())
                        .map(|x| x as u8)
                        .unwrap_or(100);
                    let pulse_period_ms = v
                        .get("pulse_period_ms")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(1000);
                    let color = v
                        .get("color")
                        .and_then(|x| x.as_str())
                        .unwrap_or("white")
                        .to_string();
                    VisualConfig::On {
                        brightness,
                        pulse_period_ms,
                        color,
                    }
                } else {
                    VisualConfig::Off
                }
            }
        }
    }

    pub fn is_on(&self) -> bool {
        matches!(self, VisualConfig::On { .. })
    }
}

impl Default for VisualConfig {
    fn default() -> Self {
        VisualConfig::Off
    }
}

// ──── Wake-on-touch state ─────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum WakeState {
    Off,
    Wake { deadline: Instant, paused: bool },
    EpisodeSuspended,
}

impl Default for WakeState {
    fn default() -> Self {
        WakeState::Off
    }
}

// ──── Strobe state machine ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum StrobeState {
    Idle,
    Pending {
        fire_time: Instant,
        floor: u8,
        ceil: u8,
        period_ms: u64,
    },
    Active {
        floor: u8,
        ceil: u8,
        period_ms: u64,
        last_toggle: Instant,
        at_ceil: bool,
    },
}

impl Default for StrobeState {
    fn default() -> Self {
        StrobeState::Idle
    }
}

// ──── Dynamic brightness interpolator ────────────────────────────────────────

#[derive(Debug, Clone)]
struct DynamicBrightness {
    target: f64,
    current: f64,
    ramp_start: Instant,
    ramp_start_target: f64,
    ramp_duration: Duration,
}

impl DynamicBrightness {
    fn new(default_target: f64) -> Self {
        let now = Instant::now();
        Self {
            target: default_target,
            current: default_target,
            ramp_start: now,
            ramp_start_target: default_target,
            ramp_duration: Duration::from_secs(120),
        }
    }

    fn set_target(&mut self, target: f64) {
        self.ramp_start = Instant::now();
        self.ramp_start_target = self.current;
        self.target = target;
    }

    /// Jump straight to `target` with no interpolation.
    fn set_immediate(&mut self, target: f64) {
        self.target = target;
        self.current = target;
        self.ramp_start_target = target;
        self.ramp_start = Instant::now();
    }

    /// Configured target level (percentage), used to report the brightness floor.
    fn target(&self) -> u8 {
        self.target.round().clamp(1.0, 100.0) as u8
    }

    /// Current interpolated level as a hardware-safe percentage in 1..=100.
    /// Callers never see the raw float or the clamping.
    fn level(&self) -> u8 {
        self.current.round().clamp(1.0, 100.0) as u8
    }

    fn tick(&mut self, now: Instant) -> f64 {
        let elapsed = now.duration_since(self.ramp_start);
        let progress = (elapsed.as_secs_f64() / self.ramp_duration.as_secs_f64()).min(1.0);
        self.current = self.ramp_start_target + (self.target - self.ramp_start_target) * progress;
        self.current
    }
}

// ──── User brightness override ──────────────────────────────────────────────

#[derive(Debug, Clone)]
struct UserOverride {
    brightness: u8,
    deadline: Instant,
}

impl UserOverride {
    fn new(brightness: u8, timeout: Duration) -> Self {
        Self {
            brightness,
            deadline: Instant::now() + timeout,
        }
    }

    fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

// ──── Resolved display state (single hardware writer) ───────────────────────

/// The outcome of the precedence resolver: what the hardware should be right
/// now. Computed each tick; the *only* value ever written to sysfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Display {
    Off,
    Lit(u8),
}

// ──── DisplayController ─────────────────────────────────────────────────────

/// How long a touch keeps the display lit before bedtime (and whenever the
/// always-off toggle is on): 1 minute.
const PRE_BEDTIME_WAKE: Duration = Duration::from_secs(60);
/// How long a touch keeps the display lit during the bedtime window: 10 s.
const BEDTIME_WAKE: Duration = Duration::from_secs(10);

pub struct DisplayController {
    backlight: Option<BacklightHandle>,
    bedtime: BedtimeConfig,
    dynamic: DynamicBrightness,
    user_override: Option<UserOverride>,
    wake: WakeState,
    strobe: StrobeState,
    episode_active: bool,
    current_brightness: u8,
    display_on: bool,
    /// Latest shortwave radiation value from weather
    shortwave_radiation: Option<f64>,
    /// "Screen off most of the time": when true the display is off except
    /// during a touch-wake, independent of the bedtime window.
    always_off: bool,
    /// Brightness cap applied while woken during the bedtime window.
    bedtime_max_brightness: u8,
}

impl DisplayController {
    pub fn new() -> Self {
        Self::with_initial_brightness(60.0)
    }

    pub fn with_initial_brightness(initial_brightness: f64) -> Self {
        let backlight = BacklightHandle::discover();
        Self {
            backlight,
            bedtime: BedtimeConfig::default(),
            dynamic: DynamicBrightness::new(initial_brightness),
            user_override: None,
            wake: WakeState::Off,
            strobe: StrobeState::Idle,
            episode_active: false,
            current_brightness: initial_brightness as u8,
            display_on: true,
            shortwave_radiation: None,
            always_off: false,
            bedtime_max_brightness: 20,
        }
    }

    pub fn is_bedtime(&self, now: DateTime<Local>) -> bool {
        self.bedtime.is_bedtime(now)
    }

    pub fn bedtime_config(&self) -> &BedtimeConfig {
        &self.bedtime
    }

    pub fn set_bedtime_config(&mut self, config: BedtimeConfig) {
        self.bedtime = config;
    }

    pub fn brightness_floor(&self) -> u8 {
        self.dynamic.target()
    }

    pub fn set_brightness_target(&mut self, target: u8) {
        self.dynamic.set_target(target.min(100) as f64);
    }

    /// Apply a brightness level immediately (no 120 s ramp). Used by the
    /// quick-controls slider so the screen tracks the finger directly instead
    /// of drifting toward the target over minutes.
    pub fn set_brightness_immediate(&mut self, target: u8) {
        self.dynamic.set_immediate(target.min(100) as f64);
        self.refresh();
    }

    pub fn current_brightness(&self) -> u8 {
        if let Some(ref bh) = self.backlight {
            bh.current_brightness()
        } else {
            self.current_brightness
        }
    }

    // ── Always-off mode / bedtime brightness ─────────────────────────────

    pub fn always_off(&self) -> bool {
        self.always_off
    }

    pub fn set_always_off(&mut self, on: bool) {
        self.always_off = on;
        info!(
            "display: always-off {}",
            if on { "enabled" } else { "disabled" }
        );
        self.refresh();
    }

    pub fn bedtime_max_brightness(&self) -> u8 {
        self.bedtime_max_brightness
    }

    pub fn set_bedtime_max_brightness(&mut self, level: u8) {
        self.bedtime_max_brightness = level.min(100);
        self.refresh();
    }

    /// How long a touch should keep the display lit. 10 s during the bedtime
    /// window, otherwise 1 minute. This drives both the bedtime wake and the
    /// always-off mode's touch-wake.
    fn wake_duration(&self, wall: DateTime<Local>) -> Duration {
        if self.bedtime.is_bedtime(wall) {
            BEDTIME_WAKE
        } else {
            PRE_BEDTIME_WAKE
        }
    }

    pub fn on_touch(&mut self) {
        let duration = self.wake_duration(Local::now());
        match &mut self.wake {
            WakeState::Off => {
                self.wake = WakeState::Wake {
                    deadline: Instant::now() + duration,
                    paused: false,
                };
                info!("display: wake-on-touch ({duration:?})");
            }
            WakeState::Wake {
                deadline,
                paused: false,
            } => {
                *deadline = Instant::now() + duration;
            }
            WakeState::Wake { paused: true, .. } | WakeState::EpisodeSuspended => {}
        }
        // Apply immediately so the wake is responsive within the 5 s tick.
        self.refresh();
    }

    pub fn suspend_wake_timer(&mut self) {
        if let WakeState::Wake { paused, .. } = &mut self.wake {
            *paused = true;
        }
    }

    pub fn resume_wake_timer(&mut self) {
        let duration = self.wake_duration(Local::now());
        if let WakeState::Wake { paused, deadline } = &mut self.wake {
            *paused = false;
            *deadline = Instant::now() + duration;
        }
    }

    pub fn arm_strobe(&mut self, config: &VisualConfig, force_full: bool) {
        let floor = 0u8;
        let (ceil, period_ms) = match config {
            VisualConfig::On {
                brightness,
                pulse_period_ms,
                ..
            } => (*brightness, *pulse_period_ms),
            _ => (100, 1000),
        };
        let ceil = if force_full { 100 } else { ceil };
        self.strobe = StrobeState::Pending {
            fire_time: Instant::now(),
            floor,
            ceil: ceil.min(100),
            period_ms,
        };
        info!(
            "display: strobe armed (delay 10 s, ceil={}, period={}ms)",
            ceil, period_ms
        );
    }

    pub fn cancel_strobe(&mut self) {
        self.strobe = StrobeState::Idle;
        info!("display: strobe cancelled");
    }

    pub fn force_full(&mut self) {
        self.strobe = StrobeState::Active {
            floor: 0,
            ceil: 100,
            period_ms: 1000,
            last_toggle: Instant::now(),
            at_ceil: true,
        };
        info!("display: forced full-brightness strobe");
        self.refresh();
    }

    pub fn set_episode_active(&mut self, active: bool) {
        let was = self.episode_active;
        self.episode_active = active;
        if active && !was {
            self.wake = WakeState::EpisodeSuspended;
            info!("display: episode active — bedtime suspended");
        } else if !active && was {
            self.cancel_strobe();
            if self.is_bedtime(Local::now()) {
                self.wake = WakeState::Wake {
                    deadline: Instant::now() + Duration::from_secs(10),
                    paused: false,
                };
                info!("display: episode ended — arming 10 s wake grace");
            } else {
                self.wake = WakeState::Off;
            }
        }
        self.refresh();
    }

    pub fn set_user_override(&mut self, brightness: u8) {
        self.user_override = Some(UserOverride::new(
            brightness.min(100),
            Duration::from_secs(30 * 60),
        ));
        info!("display: user override set to {}% for 30 min", brightness);
    }

    pub fn clear_user_override(&mut self) {
        self.user_override = None;
        self.refresh();
    }

    /// Set the shortwave radiation value from weather data
    pub fn set_shortwave_radiation(&mut self, radiation: Option<f64>) {
        self.shortwave_radiation = radiation;
    }

    /// Calculate brightness target based on shortwave radiation using perceptual curve (gamma ~0.5, floor 10%)
    fn calculate_radiation_brightness(&self) -> Option<u8> {
        self.shortwave_radiation.map(|sw| {
            // Perceptual curve: gamma ~0.5 with 10% floor
            let normalized = (sw / 1000.0).clamp(0.0, 1.0); // Normalize to 0-1, assume max 1000 W/m²
            let gamma_corrected = normalized.sqrt(); // Gamma ~0.5
            let brightness = gamma_corrected * 90.0 + 10.0; // Scale to 10-100%
            brightness.round() as u8
        })
    }

    pub fn tick(&mut self) {
        let now = Instant::now();

        self.advance_strobe(now);
        self.expire_wake(now);
        self.expire_override();
        self.dynamic.tick(now);

        self.refresh();
    }

    /// Advance the strobe state machine (Pending → Active, then toggle). Purely
    /// a state transition; the resolved brightness is written by `apply`.
    fn advance_strobe(&mut self, now: Instant) {
        if let StrobeState::Pending {
            fire_time,
            floor,
            ceil,
            period_ms,
        } = self.strobe.clone()
        {
            if now.duration_since(fire_time) >= Duration::from_secs(10) {
                self.strobe = StrobeState::Active {
                    floor,
                    ceil,
                    period_ms,
                    last_toggle: now,
                    at_ceil: true,
                };
                info!("display: strobe active (ceil={})", ceil);
                return;
            }
        }
        if let StrobeState::Active {
            period_ms,
            last_toggle,
            at_ceil,
            ..
        } = &mut self.strobe
        {
            let half_period = Duration::from_millis(*period_ms / 2);
            if now.duration_since(*last_toggle) >= half_period {
                *last_toggle = now;
                *at_ceil = !*at_ceil;
            }
        }
    }

    /// Expire the wake-on-touch timer. State-only: the resolver decides whether
    /// that means powering off or staying in bedtime-off.
    fn expire_wake(&mut self, now: Instant) {
        if let WakeState::Wake { deadline, paused } = &self.wake {
            if !paused && now >= *deadline && !self.episode_active {
                self.wake = WakeState::Off;
                info!("display: wake timer expired");
            }
        }
    }

    fn expire_override(&mut self) {
        if self
            .user_override
            .as_ref()
            .is_some_and(UserOverride::is_expired)
        {
            self.user_override = None;
            info!("display: user override expired");
        }
    }

    /// Resolve the effective display state from the precedence stack:
    /// `Strobe > BedtimeOff / AlwaysOff > Override > Radiation > Dynamic`.
    fn resolve(&self, wall: DateTime<Local>) -> Display {
        if let StrobeState::Active {
            ceil,
            floor,
            at_ceil,
            ..
        } = &self.strobe
        {
            return Display::Lit(if *at_ceil { *ceil } else { *floor });
        }
        let bedtime = self.is_bedtime(wall);
        // Power-off when either the bedtime window is active (unless an alarm
        // episode is running) or "always off" is enabled — in both cases a
        // touch-wake keeps the display lit for its grace period.
        let power_off_window = (bedtime && !self.episode_active) || self.always_off;
        if power_off_window && !self.wake_grants_power() {
            return Display::Off;
        }
        // Brightness selection (override > radiation > dynamic), then capped
        // to the bedtime maximum while inside the bedtime window.
        let level = if let Some(uo) = &self.user_override {
            uo.brightness
        } else if let Some(b) = self.calculate_radiation_brightness() {
            b
        } else {
            self.dynamic.level()
        };
        Display::Lit(self.apply_bedtime_cap(level, bedtime))
    }

    /// While inside the bedtime window, brightness never exceeds the configured
    /// bedtime maximum.
    fn apply_bedtime_cap(&self, level: u8, bedtime: bool) -> u8 {
        if bedtime {
            level.min(self.bedtime_max_brightness)
        } else {
            level
        }
    }

    fn wake_grants_power(&self) -> bool {
        matches!(self.wake, WakeState::Wake { .. })
    }

    /// Single hardware writer: resolve the current state and apply it.
    fn refresh(&mut self) {
        self.apply(self.resolve(Local::now()));
    }

    // ── Hardware access ──────────────────────────────────────────────

    /// The single sysfs writer: applies a resolved [`Display`] state. All
    /// public entry points funnel here via [`Self::refresh`].
    fn apply(&mut self, state: Display) {
        match state {
            Display::Off => self.power_off(),
            Display::Lit(pct) => {
                self.power_on();
                self.write_brightness(pct);
            }
        }
    }

    fn power_on(&mut self) {
        if self.display_on {
            return;
        }
        self.display_on = true;
        if let Some(ref bh) = self.backlight {
            bh.set_bl_power(true);
        }
    }

    fn power_off(&mut self) {
        if !self.display_on {
            return;
        }
        self.display_on = false;
        if let Some(ref bh) = self.backlight {
            // `bl_power` is the spec'd power transition, but on some panels it
            // is root-owned while `brightness` is group-writable. If we cannot
            // power the panel down that way, zero the backlight instead so the
            // screen still goes dark rather than staying lit all night.
            if !bh.set_bl_power(false) {
                bh.set_brightness(0);
                self.current_brightness = 0;
            }
        }
    }

    fn write_brightness(&mut self, pct: u8) {
        if pct == self.current_brightness {
            return;
        }
        self.current_brightness = pct;
        if let Some(ref bh) = self.backlight {
            let raw = (pct as f64 / 100.0 * bh.max_brightness as f64) as u32;
            bh.set_brightness(raw);
        }
    }
}

impl Default for DisplayController {
    fn default() -> Self {
        Self::new()
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn dt_wd(year: i32, month: u32, day: u32, h: u32, m: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(year, month, day, h, m, 0).unwrap()
    }

    // ── BedtimeWindow tests ─────────────────────────────────────────────

    #[test]
    fn same_day_window_contains_time() {
        let w = BedtimeWindow {
            start: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
        };
        assert!(w.contains(NaiveTime::from_hms_opt(12, 0, 0).unwrap()));
        assert!(!w.contains(NaiveTime::from_hms_opt(8, 59, 59).unwrap()));
        assert!(!w.contains(NaiveTime::from_hms_opt(17, 0, 0).unwrap()));
    }

    #[test]
    fn cross_midnight_window_contains_time() {
        let w = BedtimeWindow {
            start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(6, 0, 0).unwrap(),
        };
        assert!(w.contains(NaiveTime::from_hms_opt(23, 0, 0).unwrap()));
        assert!(w.contains(NaiveTime::from_hms_opt(5, 59, 59).unwrap()));
        assert!(!w.contains(NaiveTime::from_hms_opt(6, 0, 0).unwrap()));
        assert!(!w.contains(NaiveTime::from_hms_opt(12, 0, 0).unwrap()));
    }

    // ── BedtimeConfig tests ─────────────────────────────────────────────

    #[test]
    fn weekday_bedtime_uses_weekday_window() {
        let cfg = BedtimeConfig::default();
        // A Thursday (Jun 4, 2026 is a Thursday)
        let thu = dt_wd(2026, 6, 4, 23, 0);
        assert!(cfg.is_bedtime(thu));

        let thu_day = dt_wd(2026, 6, 4, 12, 0);
        assert!(!cfg.is_bedtime(thu_day));
    }

    #[test]
    fn weekend_bedtime_uses_weekend_window() {
        let cfg = BedtimeConfig::default();
        // A Saturday (Jun 6, 2026 is a Saturday)
        let sat = dt_wd(2026, 6, 6, 23, 0);
        assert!(cfg.is_bedtime(sat));

        // Weekend window ends at 08:00
        let sat_late = dt_wd(2026, 6, 7, 7, 30);
        assert!(cfg.is_bedtime(sat_late));
    }

    // ── Precedence tests (task 1.7) ─────────────────────────────────────

    /// Bedtime window covering every possible wall-clock time.
    fn all_day() -> BedtimeConfig {
        BedtimeConfig {
            weekday: BedtimeWindow {
                start: NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(23, 59, 59).unwrap(),
            },
            weekend: BedtimeWindow {
                start: NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(23, 59, 59).unwrap(),
            },
        }
    }

    #[test]
    fn strobe_masks_bedtime_off() {
        let mut dc = DisplayController::new();
        dc.bedtime = all_day();
        dc.set_episode_active(true); // suspend bedtime
        let config = VisualConfig::On {
            brightness: 80,
            pulse_period_ms: 1000,
            color: "white".into(),
        };
        dc.arm_strobe(&config, false);
        // Force the strobe straight to Active.
        dc.strobe = StrobeState::Active {
            floor: 0,
            ceil: 80,
            period_ms: 1000,
            last_toggle: Instant::now(),
            at_ceil: true,
        };
        assert_eq!(
            dc.resolve(Local::now()),
            Display::Lit(80),
            "strobe outranks bedtime"
        );
    }

    #[test]
    fn override_does_not_defeat_bedtime() {
        let mut dc = DisplayController::new();
        dc.bedtime = all_day();
        dc.set_user_override(80);
        assert_eq!(
            dc.resolve(Local::now()),
            Display::Off,
            "bedtime-off outranks override"
        );
    }

    #[test]
    fn wake_grants_power_during_bedtime() {
        let mut dc = DisplayController::new();
        dc.bedtime = all_day();
        dc.on_touch();
        let resolved = dc.resolve(Local::now());
        assert!(
            matches!(resolved, Display::Lit(_)),
            "wake-on-touch keeps the display lit during bedtime"
        );
    }

    #[test]
    fn wake_expiry_returns_to_bedtime_off() {
        let mut dc = DisplayController::new();
        dc.bedtime = all_day();
        dc.on_touch();
        // Force the wake deadline into the past and let tick expire it.
        dc.wake = WakeState::Wake {
            deadline: Instant::now() - Duration::from_secs(1),
            paused: false,
        };
        dc.tick();
        assert!(matches!(dc.wake, WakeState::Off), "wake should expire");
        assert_eq!(
            dc.resolve(Local::now()),
            Display::Off,
            "expired wake returns to bedtime-off"
        );
    }

    #[test]
    fn wake_suspended_during_episode_does_not_power_on() {
        let mut dc = DisplayController::new();
        dc.bedtime = all_day();
        dc.set_episode_active(true);
        dc.on_touch(); // ignored while episode-suspended
        assert!(matches!(dc.wake, WakeState::EpisodeSuspended { .. }));
    }

    /// Bedtime window that never matches (zero-length).
    fn never() -> BedtimeConfig {
        BedtimeConfig {
            weekday: BedtimeWindow {
                start: NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            },
            weekend: BedtimeWindow {
                start: NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            },
        }
    }

    #[test]
    fn always_off_powers_off_outside_bedtime() {
        let mut dc = DisplayController::new();
        dc.bedtime = never();
        dc.set_always_off(true);
        assert_eq!(
            dc.resolve(Local::now()),
            Display::Off,
            "always-off powers off outside bedtime"
        );
    }

    #[test]
    fn always_off_lights_on_touch() {
        let mut dc = DisplayController::new();
        dc.bedtime = never();
        dc.set_always_off(true);
        dc.on_touch();
        assert!(
            matches!(dc.resolve(Local::now()), Display::Lit(_)),
            "touch lights the screen in always-off"
        );
    }

    #[test]
    fn always_off_off_leaves_display_lit() {
        let mut dc = DisplayController::new();
        dc.bedtime = never();
        // Toggle defaults off — display stays lit outside bedtime.
        assert!(matches!(dc.resolve(Local::now()), Display::Lit(_)));
    }

    #[test]
    fn wake_duration_is_60s_before_bedtime() {
        let mut dc = DisplayController::new();
        dc.bedtime = never();
        dc.on_touch();
        if let WakeState::Wake { deadline, .. } = dc.wake {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                remaining > Duration::from_secs(55),
                "pre-bedtime wake ~60s, got {remaining:?}"
            );
        } else {
            panic!("expected Wake state");
        }
    }

    #[test]
    fn wake_duration_is_10s_during_bedtime() {
        let mut dc = DisplayController::new();
        dc.bedtime = all_day();
        dc.on_touch();
        if let WakeState::Wake { deadline, .. } = dc.wake {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                remaining <= Duration::from_secs(10),
                "bedtime wake <=10s, got {remaining:?}"
            );
        } else {
            panic!("expected Wake state");
        }
    }

    #[test]
    fn bedtime_wake_honours_max_brightness() {
        let mut dc = DisplayController::new();
        dc.bedtime = all_day();
        dc.set_bedtime_max_brightness(15);
        dc.set_user_override(90); // would otherwise be 90
        dc.on_touch();
        assert_eq!(
            dc.resolve(Local::now()),
            Display::Lit(15),
            "bedtime wake caps at bedtime max brightness"
        );
    }

    #[test]
    fn toggle_persists_fields() {
        let mut dc = DisplayController::new();
        dc.set_always_off(true);
        dc.set_bedtime_max_brightness(30);
        assert!(dc.always_off());
        assert_eq!(dc.bedtime_max_brightness(), 30);
        // Values above 100 are clamped.
        dc.set_bedtime_max_brightness(250);
        assert_eq!(dc.bedtime_max_brightness(), 100);
    }

    #[test]
    fn cross_midnight_bedtime() {
        let mut dc = DisplayController::new();
        dc.bedtime = BedtimeConfig {
            weekday: BedtimeWindow {
                start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(7, 0, 0).unwrap(),
            },
            weekend: BedtimeWindow {
                start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            },
        };
        // 03:00 on a weekday — should be bedtime
        let t = dt_wd(2026, 6, 3, 3, 0); // Wednesday
        assert!(
            dc.is_bedtime(t),
            "cross-midnight should be bedtime at 03:00"
        );
        // 21:00 — should not be bedtime
        let t2 = dt_wd(2026, 6, 3, 21, 0);
        assert!(!dc.is_bedtime(t2), "cross-midnight not yet at 21:00");
    }

    // ── VisualConfig round-trip tests ───────────────────────────────────

    #[test]
    fn bedtime_config_round_trips() {
        let cfg = BedtimeConfig {
            weekday: BedtimeWindow {
                start: NaiveTime::from_hms_opt(21, 30, 0).unwrap(),
                end: NaiveTime::from_hms_opt(6, 15, 0).unwrap(),
            },
            weekend: BedtimeWindow {
                start: NaiveTime::from_hms_opt(23, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
            },
        };
        assert_eq!(BedtimeConfig::from_json(Some(&cfg.to_json())), cfg);
    }

    #[test]
    fn bedtime_config_reads_inline_object_shape() {
        // Exactly what `to_json` writes and what the live DB holds.
        let json = r#"{"weekday":{"end":"06:00","start":"22:00"},"weekend":{"end":"08:00","start":"22:00"}}"#;
        let cfg = BedtimeConfig::from_json(Some(json));
        assert_eq!(
            cfg.weekday.start,
            NaiveTime::from_hms_opt(22, 0, 0).unwrap()
        );
        assert_eq!(cfg.weekend.end, NaiveTime::from_hms_opt(8, 0, 0).unwrap());
    }

    #[test]
    fn bedtime_config_reads_legacy_string_shape() {
        // Legacy: weekday/weekend stored as nested JSON strings.
        let json = r#"{"weekday":"{\"start\":\"21:00\",\"end\":\"05:00\"}","weekend":"{\"start\":\"23:30\",\"end\":\"09:00\"}"}"#;
        let cfg = BedtimeConfig::from_json(Some(json));
        assert_eq!(
            cfg.weekday.start,
            NaiveTime::from_hms_opt(21, 0, 0).unwrap()
        );
        assert_eq!(
            cfg.weekend.start,
            NaiveTime::from_hms_opt(23, 30, 0).unwrap()
        );
    }

    #[test]
    fn visual_config_off_round_trips() {
        assert_eq!(
            VisualConfig::from_json(VisualConfig::Off.to_json().as_deref()),
            VisualConfig::Off
        );
    }

    #[test]
    fn visual_config_on_round_trips() {
        let vc = VisualConfig::On {
            brightness: 80,
            pulse_period_ms: 1000,
            color: "red".into(),
        };
        let json = vc.to_json();
        assert_eq!(VisualConfig::from_json(json.as_deref()), vc);
    }

    #[test]
    fn visual_config_null_is_off() {
        assert_eq!(VisualConfig::from_json(None), VisualConfig::Off);
        assert_eq!(VisualConfig::from_json(Some("null")), VisualConfig::Off);
        assert_eq!(VisualConfig::from_json(Some("")), VisualConfig::Off);
    }

    // ── Dynamic brightness interpolator tests ──────────────────────────

    #[test]
    fn interpolator_ramps_toward_target() {
        let mut db = DynamicBrightness::new(60.0);
        db.set_target(80.0);
        // After ~60 s (half the ramp), should be halfway between 60 and 80 = 70
        let mid = Instant::now() + Duration::from_secs(60);
        let val = db.tick(mid);
        assert!(
            (val - 70.0).abs() < 5.0,
            "expected ~70 at midpoint, got {val}"
        );
    }

    #[test]
    fn interpolator_completes_ramp() {
        let mut db = DynamicBrightness::new(60.0);
        db.set_target(100.0);
        let later = Instant::now() + Duration::from_secs(180);
        let val = db.tick(later);
        assert!(
            (val - 100.0).abs() < 1.0,
            "expected ~100 after ramp completes, got {val}"
        );
    }

    #[test]
    fn interpolator_set_immediate_jumps_to_target() {
        let mut db = DynamicBrightness::new(60.0);
        db.set_immediate(30.0);
        // No tick needed: current is already at the target.
        assert_eq!(
            db.level(),
            30,
            "set_immediate should jump straight to target"
        );
        // A subsequent tick stays at target rather than ramping.
        let later = Instant::now() + Duration::from_millis(50);
        db.tick(later);
        assert_eq!(db.level(), 30);
    }

    #[test]
    fn interpolator_level_is_clamped_and_never_zero() {
        let mut db = DynamicBrightness::new(0.4); // A sub-1.0 current (e.g. mid-ramp from off) never truncates to 0.
        assert_eq!(db.level(), 1, "level must clamp to at least 1%");
        db.set_target(150.0);
        let later = Instant::now() + Duration::from_secs(300);
        db.tick(later);
        assert_eq!(db.level(), 100, "level never exceeds 100%");
    }

    // ── Wake timer tests ───────────────────────────────────────────────

    #[test]
    fn touch_resets_wake_timer() {
        let mut dc = DisplayController::new();
        // Start from off
        dc.wake = WakeState::Off;
        dc.on_touch();
        assert!(
            matches!(dc.wake, WakeState::Wake { .. }),
            "touch should start wake timer"
        );
        // Another touch while in Wake should reset deadline
        if let WakeState::Wake { deadline: d1, .. } = &dc.wake {
            let d1_val = *d1;
            std::thread::sleep(Duration::from_millis(10));
            dc.on_touch();
            if let WakeState::Wake { deadline: d2, .. } = &dc.wake {
                assert!(*d2 > d1_val, "second touch should extend deadline");
            } else {
                panic!("should still be in Wake after touch");
            }
        }
    }

    #[test]
    fn suspend_and_resume_wake_timer() {
        let mut dc = DisplayController::new();
        dc.wake = WakeState::Wake {
            deadline: Instant::now() + Duration::from_secs(10),
            paused: false,
        };
        dc.suspend_wake_timer();
        if let WakeState::Wake { paused, .. } = &dc.wake {
            assert!(*paused, "timer should be paused");
        } else {
            panic!("should be in Wake state");
        }
        dc.resume_wake_timer();
        if let WakeState::Wake { paused, .. } = &dc.wake {
            assert!(!*paused, "timer should be resumed");
        } else {
            panic!("should be in Wake state");
        }
    }
}
