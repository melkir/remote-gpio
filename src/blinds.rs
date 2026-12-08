//! The controller every transport goes through: channel selection, estimated
//! positions, and timed partial moves. There are no position sensors: `up`
//! means 100, `down` means 0, and a target in between is reached by driving
//! for a proportional time, then sending `stop`.

use anyhow::{anyhow, Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{watch, Mutex};
use tokio::task::{AbortHandle, JoinSet};

use crate::config::{self, Timing};
use crate::model::{Button, Channel, Percent, Request};
use crate::rts::Transmitter;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Position {
    pub current: u8,
    pub target: u8,
}

impl Position {
    const fn at(value: u8) -> Self {
        Self { current: value, target: value }
    }

    /// HomeKit `PositionState`: 0 closing, 1 opening, 2 stopped.
    pub fn state(self) -> u8 {
        match self.target.cmp(&self.current) {
            std::cmp::Ordering::Less => 0,
            std::cmp::Ordering::Greater => 1,
            std::cmp::Ordering::Equal => 2,
        }
    }
}

/// Everything observers see. Cheap to copy; published through a `watch`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub selected: Channel,
    pub blinds: [Position; 4],
}

pub struct Blinds {
    radio: Arc<StdMutex<Transmitter>>,
    timings: [Timing; 4],
    state: watch::Sender<Snapshot>,
    /// Held for the whole of every operation, so commands never interleave.
    moves: Mutex<Moves>,
    positions_file: PathBuf,
}

#[derive(Default)]
struct Moves {
    running: [Option<AbortHandle>; 4],
    tasks: JoinSet<()>,
}

impl Moves {
    /// Abort blind `i`'s timed move, returning whether one was running.
    fn cancel(&mut self, i: usize) -> bool {
        self.running[i].take().map(|task| task.abort()).is_some()
    }
}

impl Blinds {
    pub fn new(radio: Transmitter, timings: [Timing; 4], positions_file: PathBuf) -> Arc<Self> {
        let saved: BTreeMap<String, u8> = std::fs::read_to_string(&positions_file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        // Keys are HomeKit accessory ids (blind index + 2), kept for compatibility.
        let blinds =
            std::array::from_fn(|i| Position::at(saved.get(&(i + 2).to_string()).copied().unwrap_or(100).min(100)));
        Arc::new(Self {
            radio: Arc::new(StdMutex::new(radio)),
            timings,
            state: watch::Sender::new(Snapshot { selected: Channel::L1, blinds }),
            moves: Mutex::default(),
            positions_file,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.state.subscribe()
    }

    pub fn snapshot(&self) -> Snapshot {
        *self.state.borrow()
    }

    pub async fn handle(self: &Arc<Self>, request: Request) -> Result<()> {
        let selected = self.snapshot().selected;
        match request {
            Request::Select { channel } => {
                self.state.send_if_modified(|s| {
                    let next = channel.unwrap_or(s.selected.next());
                    std::mem::replace(&mut s.selected, next) != next
                });
                Ok(())
            }
            Request::Up { channel } => self.press(channel.unwrap_or(selected), Button::Up).await,
            Request::Down { channel } => self.press(channel.unwrap_or(selected), Button::Down).await,
            Request::Stop { channel } => self.press(channel.unwrap_or(selected), Button::Stop).await,
            Request::Prog { channel } => self.press(channel, Button::Prog).await,
            Request::ProgLong { channel } => self.press(channel, Button::ProgLong).await,
            Request::Target { value, channel } => {
                let targets = channel.unwrap_or(selected).blinds().map(|i| (i, value));
                self.move_to(&targets.collect::<Vec<_>>()).await
            }
        }
    }

    /// Send one button press and fold it into the position estimate.
    async fn press(&self, channel: Channel, button: Button) -> Result<()> {
        let mut moves = self.moves.lock().await;
        self.send(channel, button).await?;
        let settle = match button {
            Button::Up => Some(100),
            Button::Down => Some(0),
            Button::Stop => None,
            Button::Prog | Button::ProgLong => return Ok(()),
        };
        self.update(|blinds| {
            for i in channel.blinds() {
                moves.cancel(i);
                // Without sensors, an early stop can only freeze the last estimate.
                blinds[i] = Position::at(settle.unwrap_or(blinds[i].current));
            }
        });
        Ok(())
    }

    /// Drive blinds to percentage targets: one RF frame when the whole group
    /// heads the same way, then a timed `stop` for every interior target.
    pub async fn move_to(self: &Arc<Self>, targets: &[(usize, Percent)]) -> Result<()> {
        let mut moves = self.moves.lock().await;
        let now = self.snapshot().blinds;
        let mut travel = Vec::new();
        for &(i, target) in targets {
            let target = target.get();
            if now[i].target == target {
                continue;
            }
            if now[i].current == target {
                // Already there: halt the move heading elsewhere.
                if moves.cancel(i) {
                    self.send(Channel::of_blind(i), Button::Stop).await?;
                }
                self.update(|blinds| blinds[i] = Position::at(target));
            } else {
                moves.cancel(i);
                travel.push((i, target, if target > now[i].current { Button::Up } else { Button::Down }));
            }
        }
        match travel.as_slice() {
            [] => return Ok(()),
            [(_, _, button), ..] if travel.len() == 4 && travel.iter().all(|t| t.2 == *button) => {
                self.send(Channel::All, *button).await?;
            }
            _ => {
                for &(i, _, button) in &travel {
                    self.send(Channel::of_blind(i), button).await?;
                }
            }
        }
        while moves.tasks.try_join_next().is_some() {}
        for (i, target, _) in travel {
            self.update(|blinds| blinds[i].target = target);
            let delay = self.timings[i].travel(now[i].current, target);
            let this = Arc::clone(self);
            moves.running[i] = Some(moves.tasks.spawn(async move {
                tokio::time::sleep(delay).await;
                this.finish_move(i, target).await;
            }));
        }
        Ok(())
    }

    async fn finish_move(&self, i: usize, target: u8) {
        let mut moves = self.moves.lock().await;
        moves.running[i] = None;
        // The motor stops by itself at either end of its travel.
        if !matches!(target, 0 | 100) {
            if let Err(e) = self.send(Channel::of_blind(i), Button::Stop).await {
                tracing::warn!("failed to stop blind {} at {target}%: {e:#}", i + 1);
                return;
            }
        }
        self.update(|blinds| blinds[i] = Position::at(target));
    }

    /// Wait (up to `grace`) for timed moves, so a restart mid-move still sends
    /// the final `stop` and saves the result. Returns whether all finished.
    pub async fn finish_moves(&self, grace: Duration) -> bool {
        let mut tasks = std::mem::take(&mut self.moves.lock().await.tasks);
        tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} }).await.is_ok()
    }

    async fn send(&self, channel: Channel, button: Button) -> Result<()> {
        let radio = Arc::clone(&self.radio);
        tokio::task::spawn_blocking(move || {
            radio.lock().map_err(|_| anyhow!("radio mutex poisoned"))?.send(channel, button)
        })
        .await
        .context("radio task panicked")?
        .with_context(|| format!("sending {button:?} on {channel}"))
    }

    /// Edit positions, publish if anything changed, and save new currents.
    fn update(&self, edit: impl FnOnce(&mut [Position; 4])) {
        let mut moved = None;
        self.state.send_if_modified(|s| {
            let before = s.blinds;
            edit(&mut s.blinds);
            if before.map(|p| p.current) != s.blinds.map(|p| p.current) {
                moved = Some(s.blinds);
            }
            before != s.blinds
        });
        if let Some(blinds) = moved {
            let saved: BTreeMap<String, u8> = (0..4).map(|i| ((i + 2).to_string(), blinds[i].current)).collect();
            let result = serde_json::to_vec_pretty(&saved)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| config::write_atomic(&self.positions_file, &bytes, 0o600));
            if let Err(e) = result {
                tracing::warn!("failed to save positions: {e:#}");
            }
        }
    }

    #[cfg(test)]
    fn next_code(&self, channel: Channel) -> u16 {
        self.radio.lock().unwrap().next_code(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blinds(dir: &tempfile::TempDir) -> Arc<Blinds> {
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let timing = Timing { open_ms: 10_000, close_ms: 10_000, slack_ms: 0 };
        Blinds::new(radio, [timing; 4], dir.path().join("positions.json"))
    }

    fn target(value: u8, channel: Channel) -> Request {
        Request::Target { value: value.try_into().unwrap(), channel: Some(channel) }
    }

    #[tokio::test(start_paused = true)]
    async fn interior_target_drives_then_stops() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(50, Channel::L2)).await.unwrap();
        assert_eq!(b.snapshot().blinds[1], Position { current: 100, target: 50 });
        assert_eq!(b.snapshot().blinds[1].state(), 0);
        assert_eq!(b.next_code(Channel::L2), 2); // down

        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds[1], Position::at(50));
        assert_eq!(b.next_code(Channel::L2), 3); // stop
        assert_eq!(b.next_code(Channel::All), 1);

        let reloaded = blinds(&dir);
        assert_eq!(reloaded.snapshot().blinds[1], Position::at(50));
    }

    #[tokio::test(start_paused = true)]
    async fn whole_group_moving_together_uses_one_frame_and_no_stop() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(0, Channel::All)).await.unwrap();
        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds, [Position::at(0); 4]);
        assert_eq!(b.next_code(Channel::All), 2);
        assert_eq!(b.next_code(Channel::L1), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_button_press_cancels_the_timed_move() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(30, Channel::L1)).await.unwrap();
        b.handle(Request::Up { channel: Some(Channel::L1) }).await.unwrap();
        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds[0], Position::at(100));
        assert_eq!(b.next_code(Channel::L1), 3); // down, up — no late stop
    }

    #[tokio::test]
    async fn select_cycles_and_actions_follow_it() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(Request::Select { channel: Some(Channel::L4) }).await.unwrap();
        b.handle(Request::Select { channel: None }).await.unwrap();
        assert_eq!(b.snapshot().selected, Channel::All);
        b.handle(Request::Down { channel: None }).await.unwrap();
        assert_eq!(b.snapshot().blinds, [Position::at(0); 4]);
        assert_eq!(b.next_code(Channel::All), 2);
    }
}
