use pocket_abi::splitmix64;
use pocket_abi::time::Instant;
use std::sync::{Arc, Mutex};

use pocket_abi::{Clock, Timestamp, lock};

/// How a sandbox reads time: the [`Clock`] asked for, `Realtime` (a time of
/// day) or `Monotonic` (steady, from an arbitrary start), gives a timestamp.
pub(crate) type ClockFn = Arc<dyn Fn(Clock) -> Timestamp + Send + Sync>;

/// The host's clocks. `Monotonic` counts from when this was called.
pub(crate) fn system_clock() -> ClockFn {
  let start = Instant::now();
  Arc::new(move |clock| match clock {
    Clock::Realtime => Timestamp::now(),
    Clock::Monotonic => Timestamp::from_nanos(start.elapsed().as_nanos()),
  })
}

/// A clock that stands still until it's moved, for virtual time and tests.
/// Cloning it gives another handle on the same clock.
#[derive(Debug, Clone)]
pub struct ManualClock {
  now: Arc<Mutex<Timestamp>>,
}

impl ManualClock {
  /// A clock reading `now`.
  pub fn new(now: Timestamp) -> Self {
    Self {
      now: Arc::new(Mutex::new(now)),
    }
  }

  /// Sets the time.
  pub fn set(&self, now: Timestamp) {
    *lock(&self.now) = now;
  }

  /// Moves the time forward by `millis` milliseconds.
  pub fn advance_millis(&self, millis: u64) {
    let mut now = lock(&self.now);
    *now = advance(*now, u128::from(millis) * 1_000_000);
  }

  pub(crate) fn advance_to(&self, deadline: Timestamp) {
    let mut now = lock(&self.now);
    *now = (*now).max(deadline);
  }

  /// The time now.
  pub fn now(&self) -> Timestamp {
    *lock(&self.now)
  }

  /// A clock function, as [`Builder::clock`](crate::Builder::clock) takes,
  /// that reads this clock, for `Realtime` and `Monotonic` alike.
  pub fn function(&self) -> ClockFn {
    let clock = self.clone();
    Arc::new(move |_| clock.now())
  }
}

#[derive(Debug, Clone)]
pub(crate) enum Entropy {
  System,
  Seeded(u64),
}

impl Entropy {
  pub(crate) fn snapshot(&self) -> crate::kernel::EntropyState {
    match self {
      Self::System => crate::kernel::EntropyState::System,
      Self::Seeded(state) => crate::kernel::EntropyState::Seeded(*state),
    }
  }

  pub(crate) fn restore(state: &crate::kernel::EntropyState) -> Self {
    match state {
      crate::kernel::EntropyState::System => Self::System,
      crate::kernel::EntropyState::Seeded(state) => Self::Seeded(*state),
    }
  }

  pub(crate) fn fill(&mut self, buffer: &mut [u8]) -> Result<(), String> {
    match self {
      Self::System => getrandom::fill(buffer).map_err(|error| error.to_string()),
      Self::Seeded(state) => {
        for chunk in buffer.chunks_mut(8) {
          let value = splitmix64(state);
          chunk.copy_from_slice(&value.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
      }
    }
  }
}

#[derive(Clone)]
pub(crate) struct RuntimeClock {
  source: ClockFn,
  host_virtual: bool,
  mode: Arc<Mutex<ClockMode>>,
}

#[derive(Clone)]
enum ClockMode {
  Native {
    anchor: Option<(Timestamp, Timestamp)>,
  },
  Virtual(ManualClock),
}

impl RuntimeClock {
  pub(crate) fn new(source: ClockFn, virtual_time: Option<ManualClock>) -> Self {
    let host_virtual = virtual_time.is_some();
    let source = if host_virtual { system_clock() } else { source };
    Self {
      source,
      host_virtual,
      mode: Arc::new(Mutex::new(
        virtual_time.map_or(ClockMode::Native { anchor: None }, ClockMode::Virtual),
      )),
    }
  }

  pub(crate) fn now(&self, clock: Clock) -> Timestamp {
    let mode = lock(&self.mode).clone();
    match &mode {
      ClockMode::Virtual(clock) => clock.now(),
      ClockMode::Native { anchor } => {
        let now = (self.source)(clock);
        if let (Clock::Monotonic, Some((saved, base))) = (clock, anchor) {
          advance(*saved, now.as_nanos().saturating_sub(base.as_nanos()))
        } else {
          now
        }
      }
    }
  }

  pub(crate) fn function(&self) -> ClockFn {
    let clock = self.clone();
    Arc::new(move |kind| clock.now(kind))
  }

  pub(crate) fn virtual_time(&self) -> Option<ManualClock> {
    match &*lock(&self.mode) {
      ClockMode::Virtual(clock) => Some(clock.clone()),
      ClockMode::Native { .. } => None,
    }
  }

  pub(crate) fn snapshot(&self) -> crate::kernel::ClockState {
    if let Some(clock) = self.virtual_time() {
      let now = clock.now();
      return crate::kernel::ClockState {
        realtime: now,
        monotonic: now,
        virtual_time: true,
      };
    }
    crate::kernel::ClockState {
      realtime: self.now(Clock::Realtime),
      monotonic: self.now(Clock::Monotonic),
      virtual_time: false,
    }
  }

  pub(crate) fn restore(&self, state: &crate::kernel::ClockState) {
    if state.virtual_time {
      *lock(&self.mode) = ClockMode::Virtual(ManualClock::new(state.monotonic));
    } else if self.host_virtual {
      if let Some(clock) = self.virtual_time()
        && clock.now() < state.monotonic
      {
        clock.set(state.monotonic);
      }
    } else {
      let anchor = (self.source)(Clock::Monotonic);
      *lock(&self.mode) = ClockMode::Native {
        anchor: Some((state.monotonic, anchor)),
      };
    }
  }
}

fn advance(base: Timestamp, nanos: u128) -> Timestamp {
  let maximum = Timestamp {
    seconds: u64::MAX,
    nanos: 999_999_999,
  }
  .as_nanos();
  Timestamp::from_nanos(base.as_nanos().saturating_add(nanos).min(maximum))
}
