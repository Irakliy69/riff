use std::time::Duration;

use player_memory::{Action, Observation, Playback, UnloadReason, Watchdog, WatchdogConfig};

const MIB: u64 = 1 << 20;
const IDLE: Action = Action::AllowUnload(UnloadReason::Idle);
const PRESSURE: Action = Action::AllowUnload(UnloadReason::MemoryPressure);

/// Hidden, confirmed pause, moderate memory.
fn idle(seconds: u64) -> Observation {
    Observation {
        now: Duration::from_secs(seconds),
        visible: false,
        playback: Playback::Paused,
        sign_in_active: false,
        memory_bytes: Some(400 * MIB),
    }
}

/// Ticks every 30 s in `from..=to` and returns the permissions with their times.
fn run(
    dog: &mut Watchdog,
    from: u64,
    to: u64,
    input: impl Fn(u64) -> Observation,
) -> Vec<(u64, Action)> {
    (from..=to)
        .step_by(30)
        .map(|t| (t, dog.tick(&input(t))))
        .filter(|(_, action)| matches!(action, Action::AllowUnload(_)))
        .collect()
}

#[test]
fn unloads_after_fifteen_idle_minutes_then_cools_down() {
    let mut dog = Watchdog::default();
    let permissions = run(&mut dog, 0, 5000, idle);
    assert_eq!(permissions, [(900, IDLE), (2700, IDLE), (4500, IDLE)]);
}

#[test]
fn never_unloads_unless_hidden_paused_and_signed_in() {
    type Change = fn(&mut Observation);
    let blockers: [Change; 4] = [
        |o| o.visible = true,
        |o| o.playback = Playback::Playing,
        |o| o.playback = Playback::Unknown,
        |o| o.sign_in_active = true,
    ];
    for block in blockers {
        let blocked = |t| {
            let mut o = idle(t);
            o.memory_bytes = Some(5000 * MIB);
            block(&mut o);
            o
        };
        let mut dog = Watchdog::default();
        assert_eq!(run(&mut dog, 0, 86_400, blocked), []);
        assert_eq!(dog.tick(&blocked(86_430)), Action::Economy);

        // One such moment restarts the idle timer.
        let mut dog = Watchdog::default();
        let interrupted = |t| {
            let mut o = idle(t);
            if t == 870 {
                block(&mut o);
            }
            o
        };
        assert_eq!(run(&mut dog, 0, 1800, interrupted), [(1800, IDLE)]);
    }
}

#[test]
fn pressure_needs_several_samples_and_has_hysteresis() {
    let mut dog = Watchdog::default();
    let mut tick = |t: u64, mib: Option<u64>| {
        let mut o = idle(t);
        o.visible = true;
        o.memory_bytes = mib.map(|m| m * MIB);
        dog.tick(&o)
    };
    let script = [
        (Some(950), Action::Normal),
        (Some(950), Action::Normal),
        (Some(600), Action::Normal), // drops below the exit limit: start over
        (Some(950), Action::Normal),
        (Some(800), Action::Normal), // between the limits: no change
        (Some(950), Action::Normal),
        (Some(950), Action::Economy),
        (Some(701), Action::Economy), // still above the exit limit
        (Some(699), Action::Normal),
        (Some(950), Action::Normal),
        (Some(950), Action::Normal),
        (None, Action::Normal), // unknown: start over
        (Some(950), Action::Normal),
    ];
    for (index, (memory, expected)) in script.into_iter().enumerate() {
        assert_eq!(tick(index as u64 * 30, memory), expected, "step {index}");
    }
}

#[test]
fn pressure_unloads_early_but_respects_the_pause_and_cooldown() {
    let mut dog = Watchdog::default();
    let high = |t| Observation {
        memory_bytes: Some(1000 * MIB),
        ..idle(t)
    };
    let playing = |t| Observation {
        playback: Playback::Playing,
        ..high(t)
    };
    assert_eq!(run(&mut dog, 0, 570, playing), []);
    assert!(dog.under_pressure());
    assert_eq!(
        run(&mut dog, 600, 4000, high),
        [(720, PRESSURE), (2520, IDLE)]
    );
}

#[test]
fn growth_of_five_mib_per_minute() {
    // 400 MiB reaches the 900 MiB limit after 100 minutes.
    let memory = |t: u64| Some(400 * MIB + t * 5 * MIB / 60);
    let mut dog = Watchdog::default();
    let playing = |t| Observation {
        playback: Playback::Playing,
        memory_bytes: memory(t),
        ..idle(t)
    };
    assert_eq!(run(&mut dog, 0, 6030, playing), []);
    assert!(!dog.under_pressure());
    assert_eq!(run(&mut dog, 6060, 24 * 3600, playing), []);
    assert!(dog.under_pressure());

    // Pausing at last frees it after two minutes, not after fifteen.
    let start = 24 * 3600 + 30;
    let paused = |t| Observation {
        memory_bytes: memory(t),
        ..idle(t)
    };
    assert_eq!(
        run(&mut dog, start, start + 600, paused),
        [(start + 120, PRESSURE)]
    );
}

#[test]
fn hide_and_show_cycles_do_not_accumulate_idle_time() {
    let mut dog = Watchdog::default();
    // 14 minutes hidden, one tick visible, for about a week.
    let cycle = |t| Observation {
        visible: t % 870 == 0,
        ..idle(t)
    };
    assert_eq!(run(&mut dog, 0, 604_800, cycle), []);
    assert_eq!(dog.tick(&idle(604_830)), Action::Economy);
}

#[test]
fn sleep_stalls_and_bad_clocks_only_delay() {
    let mut dog = Watchdog::default();
    assert_eq!(run(&mut dog, 0, 600, idle), []);
    // Eight hours of silence prove nothing about the pause.
    assert_eq!(run(&mut dog, 29_400, 30_270, idle), []);
    assert_eq!(dog.tick(&idle(30_300)), IDLE);

    // A clock that jumps back neither panics nor ends the cooldown early.
    assert_eq!(run(&mut dog, 0, 30_000, idle), []);
    assert_eq!(run(&mut dog, 30_330, 32_100, idle), [(32_100, IDLE)]);

    let mut extreme = idle(0);
    extreme.now = Duration::MAX;
    extreme.memory_bytes = Some(u64::MAX);
    assert_eq!(dog.tick(&extreme), Action::Economy);
    assert_eq!(dog.tick(&extreme), Action::Economy);
}

#[test]
fn a_burst_of_ticks_is_one_memory_sample() {
    let mut dog = Watchdog::new(WatchdogConfig {
        pressure_unload_after: Duration::ZERO,
        ..Default::default()
    });
    let burst = Observation {
        memory_bytes: Some(2000 * MIB),
        ..idle(5)
    };
    for _ in 0..1000 {
        assert_eq!(dog.tick(&burst), Action::Economy);
    }
    assert!(!dog.under_pressure());
}

/// Ten thousand pseudo-random events per seed, checked by an independent model.
#[test]
fn stress_random_events_keep_the_safety_rules() {
    let (mut by_idle, mut by_pressure) = (0, 0);
    for seed in 1..=20u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut random = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };
        let mut dog = Watchdog::default();
        let mut now = 0;
        let mut input = idle(0);
        // Model: the start of the current gapless idle run and the last permission.
        let (mut idle_from, mut permitted_at) = (None, None);

        for _ in 0..10_000 {
            let step = match random(200) {
                0 => 200 + random(20_000), // sleep
                1..=20 => random(5),       // an extra tick caused by an event
                _ => 28 + random(5),
            };
            now += step;
            input.now = Duration::from_secs(now);
            if random(40) == 0 {
                input.visible = random(3) == 0;
            }
            if random(40) == 0 {
                input.playback = [Playback::Paused, Playback::Playing, Playback::Unknown]
                    [random(6).saturating_sub(3) as usize];
            }
            input.sign_in_active = random(100) == 0;
            input.memory_bytes = (random(50) != 0).then(|| (500 + random(700)) * MIB);

            let is_idle =
                !input.visible && input.playback == Playback::Paused && !input.sign_in_active;
            if !is_idle || step > 120 {
                idle_from = None;
            }
            if is_idle && idle_from.is_none() {
                idle_from = Some(now);
            }

            match dog.tick(&input) {
                Action::AllowUnload(reason) => {
                    let idle_for = now - idle_from.expect("unload while not idle");
                    match reason {
                        UnloadReason::Idle => {
                            assert!(idle_for >= 900);
                            by_idle += 1;
                        }
                        UnloadReason::MemoryPressure => {
                            assert!((120..900).contains(&idle_for));
                            assert!(input.memory_bytes.unwrap() >= 700 * MIB);
                            by_pressure += 1;
                        }
                    }
                    assert!(permitted_at.map_or(true, |at| now - at >= 1800));
                    permitted_at = Some(now);
                    idle_from = None;
                }
                Action::Economy => assert!(!input.visible || dog.under_pressure()),
                Action::Normal => assert!(input.visible && !dog.under_pressure()),
            }
        }
    }
    // The rules above would also hold for a watchdog that never does anything.
    assert!(by_idle > 20 && by_pressure > 20, "{by_idle} {by_pressure}");
}
