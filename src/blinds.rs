//! The controller every transport goes through: channel selection, estimated
//! positions, and timed partial moves. There are no position sensors: `up`
//! means 100, `down` means 0, and a target in between is reached by driving
//! for a proportional time, then sending `stop`.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{watch, Mutex};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

use crate::config::{self, Timing};
use crate::model::{Blind, Button, Channel, Percent, Request};
use crate::rts::Transmitter;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Position {
    pub current: Percent,
    pub target: Percent,
}

impl Position {
    pub const fn at(value: Percent) -> Self {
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

/// A timed move in flight, with what it takes to estimate where it has got to.
struct Running {
    task: AbortHandle,
    travel: Move,
    started: Instant,
}

#[derive(Default)]
struct Moves {
    running: [Option<Running>; 4],
    tasks: JoinSet<()>,
    /// Set by [`Blinds::finish_moves`]: no new move may escape the drain.
    closing: bool,
}

impl Moves {
    fn admit(&self) -> Result<()> {
        if self.closing {
            bail!("shutting down");
        }
        Ok(())
    }

    /// Abort `blind`'s timed move, returning whether one was running.
    fn cancel(&mut self, blind: Blind) -> bool {
        self.running[blind.index()].take().map(|r| r.task.abort()).is_some()
    }
}

impl Blinds {
    pub fn new(radio: Transmitter, timings: [Timing; 4], positions_file: PathBuf) -> Arc<Self> {
        let saved: BTreeMap<String, u8> = std::fs::read_to_string(&positions_file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        // Keys are HomeKit accessory ids (blind number + 1), kept for compatibility.
        let blinds = Blind::EVERY.map(|b| {
            let saved = saved.get(&(b.number() + 1).to_string()).copied().and_then(|v| Percent::try_from(v).ok());
            Position::at(saved.unwrap_or(Percent::OPEN))
        });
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
                let targets: Vec<_> = channel.unwrap_or(selected).blinds().iter().map(|&b| (b, value)).collect();
                self.move_to(&targets).await
            }
        }
    }

    /// Where `blind` is now: along its timed move if one is running.
    fn estimate(&self, moves: &Moves, blind: Blind) -> Percent {
        let i = blind.index();
        match &moves.running[i] {
            Some(r) => self.timings[i].reached(r.travel.from, r.travel.to, r.started.elapsed()),
            None => self.snapshot().blinds[i].current,
        }
    }

    /// Send one button press and fold it into the position estimate.
    async fn press(&self, channel: Channel, button: Button) -> Result<()> {
        let mut moves = self.moves.lock().await;
        moves.admit()?;
        self.send(channel, button).await?;
        let settle = match button {
            Button::Up => Some(Percent::OPEN),
            Button::Down => Some(Percent::CLOSED),
            // Without sensors, an early stop can only freeze the estimate.
            Button::Stop => None,
            Button::Prog | Button::ProgLong => return Ok(()),
        };
        let settled: Vec<_> =
            channel.blinds().iter().map(|&b| (b, settle.unwrap_or_else(|| self.estimate(&moves, b)))).collect();
        for &(b, _) in &settled {
            moves.cancel(b);
        }
        self.update(|blinds| {
            for &(b, at) in &settled {
                blinds[b.index()] = Position::at(at);
            }
        });
        Ok(())
    }

    /// Drive blinds to percentage targets: one RF frame when the whole group
    /// heads the same way, then a timed `stop` for every interior target. Each
    /// blind's timer starts as soon as its own frame is out, and its previous
    /// move is only replaced once that frame was sent. When a blind appears
    /// more than once, its last target wins.
    pub async fn move_to(self: &Arc<Self>, targets: &[(Blind, Percent)]) -> Result<()> {
        let mut moves = self.moves.lock().await;
        moves.admit()?;
        let mut wanted = [None; 4];
        for &(blind, to) in targets {
            wanted[blind.index()] = Some(to);
        }
        let now = self.snapshot().blinds;
        let mut travel = Vec::new();
        for (blind, to) in Blind::EVERY.into_iter().zip(wanted).filter_map(|(b, to)| Some((b, to?))) {
            if now[blind.index()].target == to {
                continue;
            }
            let here = self.estimate(&moves, blind);
            if here == to {
                // Already there: halt the move heading elsewhere.
                if moves.running[blind.index()].is_some() {
                    self.send(blind.channel(), Button::Stop).await?;
                    moves.cancel(blind);
                }
                self.update(|blinds| blinds[blind.index()] = Position::at(to));
            } else {
                travel.push(Move { blind, from: here, to });
            }
        }
        match travel.as_slice() {
            [first, ..] if travel.len() == 4 && travel.iter().all(|m| m.button() == first.button()) => {
                self.send(Channel::All, first.button()).await?;
                for m in travel {
                    self.start(&mut moves, m);
                }
            }
            _ => {
                for m in travel {
                    self.send(m.blind.channel(), m.button()).await?;
                    self.start(&mut moves, m);
                }
            }
        }
        Ok(())
    }

    /// Record a move whose frame just went out and schedule its end.
    fn start(self: &Arc<Self>, moves: &mut Moves, m: Move) {
        moves.cancel(m.blind);
        while moves.tasks.try_join_next().is_some() {}
        self.update(|blinds| blinds[m.blind.index()] = Position { current: m.from, target: m.to });
        let this = Arc::clone(self);
        let delay = self.timings[m.blind.index()].travel(m.from, m.to);
        let task = moves.tasks.spawn(async move {
            tokio::time::sleep(delay).await;
            this.finish_move(m).await;
        });
        moves.running[m.blind.index()] = Some(Running { task, travel: m, started: Instant::now() });
    }

    async fn finish_move(&self, m: Move) {
        let mut moves = self.moves.lock().await;
        moves.running[m.blind.index()] = None;
        // The motor stops by itself at either end of its travel, and runs on to
        // one if the stop is lost.
        let end = if m.button() == Button::Up { Percent::OPEN } else { Percent::CLOSED };
        let settled = if m.to == end {
            end
        } else if let Err(e) = self.send(m.blind.channel(), Button::Stop).await {
            tracing::warn!("failed to stop blind {} at {}%: {e:#}", m.blind.number(), m.to.get());
            end
        } else {
            m.to
        };
        self.update(|blinds| blinds[m.blind.index()] = Position::at(settled));
    }

    /// Refuse new commands, then wait (up to `grace`) for timed moves, so a
    /// restart mid-move still sends the final `stop` and saves the result.
    /// Returns whether all finished.
    pub async fn finish_moves(&self, grace: Duration) -> bool {
        let mut tasks = {
            let mut moves = self.moves.lock().await;
            moves.closing = true;
            std::mem::take(&mut moves.tasks)
        };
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
            let saved: BTreeMap<String, u8> =
                Blind::EVERY.iter().map(|b| ((b.number() + 1).to_string(), blinds[b.index()].current.get())).collect();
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

/// One blind's planned travel.
#[derive(Copy, Clone, Debug)]
struct Move {
    blind: Blind,
    from: Percent,
    to: Percent,
}

impl Move {
    fn button(self) -> Button {
        if self.to > self.from {
            Button::Up
        } else {
            Button::Down
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blinds(dir: &tempfile::TempDir) -> Arc<Blinds> {
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"))
    }

    fn p(value: u8) -> Percent {
        value.try_into().unwrap()
    }

    fn target(value: u8, channel: Channel) -> Request {
        Request::Target { value: value.try_into().unwrap(), channel: Some(channel) }
    }

    #[tokio::test(start_paused = true)]
    async fn interior_target_drives_then_stops() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(50, Channel::L2)).await.unwrap();
        assert_eq!(b.snapshot().blinds[1], Position { current: p(100), target: p(50) });
        assert_eq!(b.snapshot().blinds[1].state(), 0);
        assert_eq!(b.next_code(Channel::L2), 2); // down

        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds[1], Position::at(p(50)));
        assert_eq!(b.next_code(Channel::L2), 3); // stop
        assert_eq!(b.next_code(Channel::All), 1);

        let reloaded = blinds(&dir);
        assert_eq!(reloaded.snapshot().blinds[1], Position::at(p(50)));
    }

    #[tokio::test(start_paused = true)]
    async fn whole_group_moving_together_uses_one_frame_and_no_stop() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(0, Channel::All)).await.unwrap();
        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds, [Position::at(p(0)); 4]);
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
        assert_eq!(b.snapshot().blinds[0], Position::at(p(100)));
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
        assert_eq!(b.snapshot().blinds, [Position::at(p(0)); 4]);
        assert_eq!(b.next_code(Channel::All), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn retargeting_mid_move_starts_from_the_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(0, Channel::L1)).await.unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
        b.handle(target(25, Channel::L1)).await.unwrap();
        assert_eq!(b.snapshot().blinds[0], Position { current: p(50), target: p(25) });

        // Back to where it is now: just stop there.
        tokio::time::advance(Duration::from_secs(1)).await;
        b.handle(target(40, Channel::L1)).await.unwrap();
        assert_eq!(b.snapshot().blinds[0], Position::at(p(40)));
        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds[0], Position::at(p(40)));
        assert_eq!(b.next_code(Channel::L1), 4); // down, down, stop
    }

    #[tokio::test(start_paused = true)]
    async fn stop_freezes_the_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(0, Channel::L3)).await.unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        b.handle(Request::Stop { channel: Some(Channel::L3) }).await.unwrap();
        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds[2], Position::at(p(70)));
        assert_eq!(b.next_code(Channel::L3), 3); // down, stop — no late stop
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_writes_to_one_blind_never_use_the_group_remote() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.move_to(&[(Blind::B1, p(50)); 4]).await.unwrap();
        assert_eq!(b.next_code(Channel::All), 1);
        assert_eq!(b.next_code(Channel::L1), 2);
        assert_eq!(b.snapshot().blinds[1], Position::at(p(100)));
    }

    #[tokio::test(start_paused = true)]
    async fn commands_are_refused_once_shutdown_drains() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        assert!(b.finish_moves(Duration::from_secs(1)).await);
        assert!(b.handle(target(50, Channel::L1)).await.is_err());
        assert!(b.handle(Request::Up { channel: None }).await.is_err());
        assert_eq!(b.next_code(Channel::L1), 1);
    }
}
