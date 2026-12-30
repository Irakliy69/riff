//! Deterministic unload policy: no clock, no I/O, no side effects.

use std::time::Duration;

const MIB: u64 = 1 << 20;

/// What the application knows about playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Playback {
    /// Sound is playing or about to play.
    Playing,
    /// The player has positively confirmed that it is paused.
    Paused,
    /// Anything else: loading, no answer, stale answer. Never leads to an unload.
    Unknown,
}

/// Input of one [`Watchdog::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// Monotonic time since any fixed moment, e.g. `Instant::elapsed()`.
    pub now: Duration,
    /// The player window may be seen by the user. Pass `true` if unsure.
    pub visible: bool,
    /// Current playback state.
    pub playback: Playback,
    /// The user is signing in, or the page is not known to be the player.
    /// Blocks unloading and restarts the idle timer.
    pub sign_in_active: bool,
    /// Usually `TreeSnapshot::footprint_bytes`; `None` if the measurement failed.
    pub memory_bytes: Option<u64>,
}

/// Why unloading is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnloadReason {
    /// Hidden and paused for [`WatchdogConfig::idle_unload_after`].
    Idle,
    /// Hidden and paused for a shorter time, but using too much memory.
    MemoryPressure,
}

/// Output of one [`Watchdog::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Run normally.
    Normal,
    /// Save resources without affecting playback: the window is hidden or memory
    /// usage is high.
    Economy,
    /// The web process may be destroyed right now, keeping the profile on disk.
    ///
    /// This is issued once and starts the cooldown whether or not it is used. It
    /// describes the state passed to this tick, so do not act on it later.
    AllowUnload(UnloadReason),
}

/// Limits of a [`Watchdog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchdogConfig {
    /// Continuous hidden and paused time that is enough by itself.
    pub idle_unload_after: Duration,
    /// Continuous hidden and paused time required under memory pressure.
    pub pressure_unload_after: Duration,
    /// Minimum time between two unload permissions.
    pub cooldown: Duration,
    /// Samples at or above this count towards memory pressure.
    pub pressure_enter_bytes: u64,
    /// A sample below this ends pressure. Values above `pressure_enter_bytes` are
    /// treated as equal to it.
    pub pressure_exit_bytes: u64,
    /// High samples needed, without a sample below the exit limit in between.
    pub pressure_samples: u32,
    /// Samples closer together than this count as one.
    pub min_sample_spacing: Duration,
    /// After a longer silence (system sleep, stalled application) the state in
    /// between is unknown, so idle time and pressure are established anew.
    pub max_gap: Duration,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            idle_unload_after: Duration::from_secs(15 * 60),
            pressure_unload_after: Duration::from_secs(2 * 60),
            cooldown: Duration::from_secs(30 * 60),
            pressure_enter_bytes: 900 * MIB,
            pressure_exit_bytes: 700 * MIB,
            pressure_samples: 3,
            min_sample_spacing: Duration::from_secs(20),
            max_gap: Duration::from_secs(2 * 60),
        }
    }
}

/// Decides when the web view may be unloaded. Constant size, no allocations.
///
/// Call [`tick`](Self::tick) about every 30 seconds, and additionally whenever
/// visibility, playback or sign-in changes: a short playback between two ticks is
/// otherwise invisible to the idle timer.
#[derive(Debug, Clone, Default)]
pub struct Watchdog {
    config: WatchdogConfig,
    last_tick: Option<Duration>,
    idle_since: Option<Duration>,
    last_permission: Option<Duration>,
    last_high_sample: Option<Duration>,
    high_samples: u32,
    under_pressure: bool,
}

impl Watchdog {
    /// Creates a watchdog with custom limits.
    pub fn new(config: WatchdogConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// Whether memory usage is currently considered high, with hysteresis applied.
    pub fn under_pressure(&self) -> bool {
        self.under_pressure
    }

    /// Processes one observation. Time running backwards is treated as standing
    /// still, which can only delay an unload.
    pub fn tick(&mut self, input: &Observation) -> Action {
        let last = self.last_tick.unwrap_or(input.now);
        let now = last.max(input.now);
        self.last_tick = Some(now);
        if now - last > self.config.max_gap {
            self.forget_evidence();
        }

        self.update_pressure(now, input.memory_bytes);

        let idle = !input.visible && input.playback == Playback::Paused && !input.sign_in_active;
        if !idle {
            self.idle_since = None;
        } else if let Some(reason) = self.unload_reason(now) {
            self.last_permission = Some(now);
            self.forget_evidence();
            return Action::AllowUnload(reason);
        }

        if self.under_pressure || !input.visible {
            Action::Economy
        } else {
            Action::Normal
        }
    }

    /// Called only while idle.
    fn unload_reason(&mut self, now: Duration) -> Option<UnloadReason> {
        let idle_for = now - *self.idle_since.get_or_insert(now);
        let cooling = self
            .last_permission
            .is_some_and(|at| now - at < self.config.cooldown);
        if cooling {
            None
        } else if idle_for >= self.config.idle_unload_after {
            Some(UnloadReason::Idle)
        } else if self.under_pressure && idle_for >= self.config.pressure_unload_after {
            Some(UnloadReason::MemoryPressure)
        } else {
            None
        }
    }

    fn update_pressure(&mut self, now: Duration, memory: Option<u64>) {
        let enter = self.config.pressure_enter_bytes;
        let exit = self.config.pressure_exit_bytes.min(enter);
        match memory {
            Some(bytes) if bytes >= enter => {
                let counts = self
                    .last_high_sample
                    .map_or(true, |at| now - at >= self.config.min_sample_spacing);
                if counts {
                    self.last_high_sample = Some(now);
                    self.high_samples = self.high_samples.saturating_add(1);
                    self.under_pressure |= self.high_samples >= self.config.pressure_samples;
                }
            }
            // Between the limits nothing changes: that is the hysteresis.
            Some(bytes) if bytes >= exit => {}
            // Low, or unknown: never unload on the strength of old numbers.
            _ => self.clear_pressure(),
        }
    }

    fn clear_pressure(&mut self) {
        self.high_samples = 0;
        self.under_pressure = false;
    }

    fn forget_evidence(&mut self) {
        self.idle_since = None;
        self.clear_pressure();
    }
}
