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

impl Snapshot {
    pub const fn blind(&self, blind: Blind) -> Position {
        self.blinds[blind.index()]
    }
}

pub struct Blinds {
    radio: Arc<StdMutex<Transmitter>>,
    timings: [Timing; 4],
    state: watch::Sender<Snapshot>,
    /// Held for the whole of every operation, so commands never interleave.
    moves: Mutex<Moves>,
    positions_file: PathBuf,
}

/// Simultaneous interior stops closer together than about one transmission
/// share a single `ALL` frame instead of queueing behind each other.
const STOP_BATCH: Duration = Duration::from_millis(500);

/// A timed move in flight, with what it takes to estimate where it has got to.
struct Running {
    source: Channel,
    task: AbortHandle,
    travel: Move,
    started: Instant,
    deadline: Instant,
}

struct Moves {
    timed_stop: [Option<Instant>; 4],
    running: [Option<Running>; 4],
    /// Timer tasks. `None` once shutdown has taken them to drain: from then
    /// on only `stop` is accepted, so no new timer can escape the drain.
    tasks: Option<JoinSet<()>>,
}

impl Default for Moves {
    fn default() -> Self {
        Self { timed_stop: [None; 4], running: Default::default(), tasks: Some(JoinSet::new()) }
    }
}

impl Moves {
    fn tasks(&mut self) -> Result<&mut JoinSet<()>> {
        self.tasks.as_mut().context("shutting down")
    }

    /// Abort `blind`'s timed move, returning it if one was running.
    fn cancel(&mut self, blind: Blind) -> Option<Move> {
        let running = self.running[blind.index()].take()?;
        running.task.abort();
        Some(running.travel)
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
            None => self.snapshot().blind(blind).current,
        }
    }

    /// Send one button press and fold it into the position estimate: `up` and
    /// `down` become timed moves toward the end stop, `stop` freezes the estimate.
    async fn press(self: &Arc<Self>, channel: Channel, button: Button) -> Result<()> {
        let requested = Instant::now();
        let mut moves = self.moves.lock().await;
        // A second Stop immediately after a timed stop can recall the motor's
        // "my" preset. Coalesce only when every addressed blind just stopped.
        if button == Button::Stop
            && channel.blinds().iter().all(|b| {
                moves.timed_stop[b.index()].is_some_and(|at| requested.saturating_duration_since(at) < STOP_BATCH)
            })
        {
            return Ok(());
        }
        let direction = match button {
            Button::Up => Some(Direction::Up),
            Button::Down => Some(Direction::Down),
            Button::Stop => None,
            Button::Prog | Button::ProgLong => {
                moves.tasks()?;
                return self.send(channel, button).await;
            }
        };
        if direction.is_some() {
            moves.tasks()?;
        }
        self.send(channel, button).await?;
        if let Some(direction) = direction {
            for &blind in channel.blinds() {
                self.start(&mut moves, blind, direction.end(), direction, channel)?;
            }
            return Ok(());
        }
        let settled: Vec<_> = channel.blinds().iter().map(|&b| (b, self.estimate(&moves, b))).collect();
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
        moves.tasks()?;
        let mut wanted = [None; 4];
        for &(blind, to) in targets {
            wanted[blind.index()] = Some(to);
        }
        let now = self.snapshot();
        let mut plan = Vec::new();
        for (blind, to) in Blind::EVERY.into_iter().zip(wanted).filter_map(|(b, to)| Some((b, to?))) {
            if now.blind(blind).target == to {
                continue;
            }
            let here = self.estimate(&moves, blind);
            if here == to {
                // Already there: halt the move heading elsewhere. (A `stop` to a
                // blind at rest would send it to its "my" position instead.)
                if moves.running[blind.index()].is_some() {
                    self.send(blind.channel(), Button::Stop).await?;
                    moves.cancel(blind);
                }
                self.update(|blinds| blinds[blind.index()] = Position::at(to));
            } else {
                plan.push((blind, to, Direction::toward(here, to)));
            }
        }
        match plan.as_slice() {
            [(_, _, first), ..] if plan.len() == 4 && plan.iter().all(|p| p.2 == *first) => {
                self.send(Channel::All, first.button()).await?;
                for (blind, to, direction) in plan {
                    self.start(&mut moves, blind, to, direction, Channel::All)?;
                }
            }
            _ => {
                for (blind, to, direction) in plan {
                    self.send(blind.channel(), direction.button()).await?;
                    self.start(&mut moves, blind, to, direction, blind.channel())?;
                }
            }
        }
        Ok(())
    }

    /// Record a move whose frame just went out and schedule its end. The blind
    /// may already have crossed a nearby target during transmission.
    fn start(
        self: &Arc<Self>,
        moves: &mut Moves,
        blind: Blind,
        to: Percent,
        direction: Direction,
        source: Channel,
    ) -> Result<()> {
        moves.timed_stop[blind.index()] = None;
        let from = self.estimate(moves, blind);
        let to = match direction {
            Direction::Up => from.max(to),
            Direction::Down => from.min(to),
        };
        moves.cancel(blind);
        if from == to && to == direction.end() {
            self.update(|blinds| blinds[blind.index()] = Position::at(to));
            return Ok(());
        }
        let tasks = moves.tasks()?;
        while tasks.try_join_next().is_some() {}
        self.update(|blinds| blinds[blind.index()] = Position { current: from, target: to });
        // Only an end stop halts on its own. Keep a timer even at zero
        // distance so the normal stop, batching and failure paths still run.
        let delay = if from == to { Duration::ZERO } else { self.timings[blind.index()].travel(from, to) };
        let this = Arc::clone(self);
        let task = tasks.spawn(async move {
            tokio::time::sleep(delay).await;
            this.finish_move(blind).await;
        });
        let (started, travel) = (Instant::now(), Move { from, to, direction });
        moves.running[blind.index()] = Some(Running { source, task, travel, started, deadline: started + delay });
        Ok(())
    }

    /// A timed move is due: send its `stop` (one `ALL` stop when every blind
    /// is due at an interior target together) and settle the estimate.
    async fn finish_move(&self, blind: Blind) {
        let mut moves = self.moves.lock().await;
        let Some(done) = moves.running[blind.index()].take() else { return };
        let mut ending = vec![(blind, done.travel)];
        let interior = |m: &Move| m.to != m.direction.end();
        if interior(&done.travel) {
            let soon = Instant::now() + STOP_BATCH;
            let together = done.source == Channel::All
                && moves.running.iter().enumerate().all(|(i, r)| {
                    i == blind.index()
                        || r.as_ref()
                            .is_some_and(|r| r.source == Channel::All && r.deadline <= soon && interior(&r.travel))
                });
            if together {
                ending.extend(Blind::EVERY.into_iter().filter_map(|b| Some((b, moves.cancel(b)?))));
            }
            let channel = if ending.len() == 4 { Channel::All } else { blind.channel() };
            if let Err(e) = self.send(channel, Button::Stop).await {
                // The motors run on to their end stops.
                tracing::warn!("failed to stop {channel}: {e:#}");
                for (_, m) in &mut ending {
                    m.to = m.direction.end();
                }
            } else {
                for (b, _) in &ending {
                    moves.timed_stop[b.index()] = Some(Instant::now());
                }
            }
        }
        self.update(|blinds| {
            for (b, m) in &ending {
                blinds[b.index()] = Position::at(m.to);
            }
        });
    }

    /// Accept only `stop` from now on, then wait (up to `grace`) for timed
    /// moves, so a restart mid-move still sends the final `stop` and saves the
    /// result. Returns whether all finished; see [`Blinds::abandon_moves`].
    pub async fn finish_moves(&self, grace: Duration) -> bool {
        let tasks = self.moves.lock().await.tasks.take();
        let mut tasks = tasks.unwrap_or_default();
        tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} }).await.is_ok()
    }

    /// Give up on timed moves that did not finish: without their `stop` the
    /// motors run on to their end stops, so record that.
    pub async fn abandon_moves(&self) {
        let mut moves = self.moves.lock().await;
        let left: Vec<_> = Blind::EVERY.into_iter().filter_map(|b| Some((b, moves.cancel(b)?))).collect();
        self.update(|blinds| {
            for (b, m) in &left {
                blinds[b.index()] = Position::at(m.direction.end());
            }
        });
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

/// Which way a move drives the motor.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Direction {
    Up,
    Down,
}

impl Direction {
    fn toward(from: Percent, to: Percent) -> Self {
        if to > from {
            Self::Up
        } else {
            Self::Down
        }
    }

    const fn button(self) -> Button {
        match self {
            Self::Up => Button::Up,
            Self::Down => Button::Down,
        }
    }

    /// The end stop the motor reaches on its own.
    const fn end(self) -> Percent {
        match self {
            Self::Up => Percent::OPEN,
            Self::Down => Percent::CLOSED,
        }
    }
}

/// One blind's timed travel.
#[derive(Copy, Clone, Debug)]
struct Move {
    from: Percent,
    to: Percent,
    direction: Direction,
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

    #[tokio::test(start_paused = true)]
    async fn select_cycles_and_actions_follow_it() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(Request::Select { channel: Some(Channel::L4) }).await.unwrap();
        b.handle(Request::Select { channel: None }).await.unwrap();
        assert_eq!(b.snapshot().selected, Channel::All);
        b.handle(Request::Down { channel: None }).await.unwrap();
        assert_eq!(b.snapshot().blinds, [Position { current: p(100), target: p(0) }; 4]);
        assert!(b.finish_moves(Duration::from_secs(60)).await);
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
    async fn retarget_reached_during_transmission_still_stops() {
        for target_at_send in [50, 51] {
            let dir = tempfile::tempdir().unwrap();
            let b = blinds(&dir);
            b.handle(target(0, Channel::L1)).await.unwrap();
            tokio::time::advance(Duration::from_millis(4800)).await;
            let mut moves = b.moves.lock().await;
            assert_eq!(b.estimate(&moves, Blind::B1), p(52));
            b.send(Channel::L1, Button::Down).await.unwrap();
            tokio::time::advance(Duration::from_millis(200)).await;
            b.start(&mut moves, Blind::B1, p(target_at_send), Direction::Down, Channel::L1).unwrap();
            drop(moves);
            assert!(b.finish_moves(Duration::from_millis(50)).await);
            assert_eq!(b.next_code(Channel::L1), 4); // down, down, stop
            assert_eq!(b.snapshot().blind(Blind::B1), Position::at(p(50)));
        }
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

    #[tokio::test(start_paused = true)]
    async fn stop_after_up_records_how_far_it_got() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(0, Channel::L2)).await.unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        b.handle(Request::Up { channel: Some(Channel::L2) }).await.unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        b.handle(Request::Stop { channel: Some(Channel::L2) }).await.unwrap();
        assert_eq!(b.snapshot().blinds[1], Position::at(p(30)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_move_to_an_interior_target_ends_with_one_group_stop() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(50, Channel::All)).await.unwrap();
        assert!(b.finish_moves(Duration::from_secs(60)).await);
        assert_eq!(b.snapshot().blinds, [Position::at(p(50)); 4]);
        assert_eq!(b.next_code(Channel::All), 3); // down, stop
        assert_eq!(b.next_code(Channel::L1), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_still_works_while_shutdown_drains() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(50, Channel::L1)).await.unwrap();
        let drain = tokio::spawn({
            let b = Arc::clone(&b);
            async move { b.finish_moves(Duration::from_secs(60)).await }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(b.handle(target(10, Channel::L1)).await.is_err());
        b.handle(Request::Stop { channel: Some(Channel::L1) }).await.unwrap();
        assert!(drain.await.unwrap());
        assert_eq!(b.snapshot().blinds[0], Position::at(p(80)));
    }

    #[tokio::test(start_paused = true)]
    async fn abandoned_moves_are_recorded_at_their_end_stop() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(50, Channel::L4)).await.unwrap();
        assert!(!b.finish_moves(Duration::from_secs(1)).await);
        b.abandon_moves().await;
        assert_eq!(b.snapshot().blinds[3], Position::at(p(0)));
    }
    #[tokio::test(start_paused = true)]
    async fn separate_remotes_keep_their_own_stops() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        for blind in Blind::EVERY {
            b.handle(target(50, blind.channel())).await.unwrap();
        }
        assert!(b.finish_moves(Duration::from_secs(20)).await);
        assert_eq!(b.next_code(Channel::All), 1);
        for blind in Blind::EVERY {
            assert_eq!(b.next_code(blind.channel()), 3);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn duplicate_stop_is_coalesced_but_later_my_press_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(50, Channel::L1)).await.unwrap();
        assert!(b.finish_moves(Duration::from_secs(20)).await);
        let stop = Request::Stop { channel: Some(Channel::L1) };
        b.handle(stop).await.unwrap();
        assert_eq!(b.next_code(Channel::L1), 3);
        tokio::time::advance(STOP_BATCH).await;
        b.handle(stop).await.unwrap();
        assert_eq!(b.next_code(Channel::L1), 4);
    }
}
