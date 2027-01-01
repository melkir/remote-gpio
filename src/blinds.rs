//! The controller every transport goes through: channel selection, estimated
//! positions, and timed partial moves. There are no position sensors: `up`
//! means 100, `down` means 0, and a target in between is reached by driving
//! for a proportional time, then sending `stop`.

use anyhow::{anyhow, Context, Result};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{watch, Mutex};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

use crate::config::Timing;
use crate::model::{Blind, Button, Channel, Percent, Request};
use crate::positions;
use crate::rts::{DeliveryUnknown, Transmitter};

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
    pub health: Health,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Health {
    pub uncertain: [bool; 4],
    pub last_send_ok: Option<bool>,
    pub send_failures: u64,
    pub storage_error: bool,
    pub draining: bool,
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
        let (blinds, uncertain) = positions::load(&positions_file);
        let health = Health { uncertain, ..Health::default() };
        Arc::new(Self {
            radio: Arc::new(StdMutex::new(radio)),
            timings,
            state: watch::Sender::new(Snapshot { selected: Channel::L1, blinds, health }),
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
    /// A blind already at rest takes `stop` as "go to my position", which is
    /// unknown here, so its estimate becomes uncertain.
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
        if let Some(direction) = direction {
            moves.tasks()?;
            let targets = channel.blinds().iter().map(|&b| (b, direction.end()));
            return self.drive(&mut moves, channel, direction, targets).await;
        }
        self.send_motion(&mut moves, channel, button).await?;
        self.state.send_if_modified(|s| {
            let before = s.health.uncertain;
            for b in channel.blinds() {
                s.health.uncertain[b.index()] |= moves.running[b.index()].is_none();
            }
            before != s.health.uncertain
        });
        let settled: Vec<_> = channel.blinds().iter().map(|&b| (b, self.estimate(&moves, b))).collect();
        for &(b, _) in &settled {
            moves.cancel(b);
        }
        self.settle(&moves, |blinds| {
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
        // Validate the entire request before sending any frames.
        for b in Blind::EVERY {
            if now.health.uncertain[b.index()]
                && wanted[b.index()].is_some_and(|to| to != Percent::OPEN && to != Percent::CLOSED)
            {
                anyhow::bail!(
                    "position uncertain on {}; fully open or close before setting a partial target",
                    b.channel()
                );
            }
        }
        let mut plan = Vec::new();
        for (blind, to) in Blind::EVERY.into_iter().zip(wanted).filter_map(|(b, to)| Some((b, to?))) {
            // An interrupted move may have left the blind anywhere, even
            // when the requested end stop matches the saved estimate.
            let uncertain = now.health.uncertain[blind.index()];
            if now.blind(blind).target == to && (!uncertain || moves.running[blind.index()].is_some()) {
                continue;
            }
            if uncertain {
                let direction = if to == Percent::OPEN { Direction::Up } else { Direction::Down };
                plan.push((blind, to, direction));
                continue;
            }
            let here = self.estimate(&moves, blind);
            if here == to {
                // Already there: halt the move heading elsewhere. (A `stop` to a
                // blind at rest would send it to its "my" position instead.)
                if moves.running[blind.index()].is_some() {
                    self.send_motion(&mut moves, blind.channel(), Button::Stop).await?;
                    moves.cancel(blind);
                }
                self.settle(&moves, |blinds| blinds[blind.index()] = Position::at(to));
            } else {
                plan.push((blind, to, Direction::toward(here, to)));
            }
        }
        match plan.as_slice() {
            [(_, _, first), ..] if plan.len() == 4 && plan.iter().all(|p| p.2 == *first) => {
                let direction = *first;
                let targets = plan.into_iter().map(|(b, to, _)| (b, to));
                self.drive(&mut moves, Channel::All, direction, targets).await?;
            }
            _ => {
                for (blind, to, direction) in plan {
                    self.drive(&mut moves, blind.channel(), direction, [(blind, to)]).await?;
                }
            }
        }
        Ok(())
    }

    // An ambiguous press invalidates old timers: a later Stop could recall
    // "my" if the motor already stopped. A pre-transmit error leaves them intact.
    async fn send_motion(&self, moves: &mut Moves, channel: Channel, button: Button) -> Result<()> {
        let result = self.send(channel, button).await;
        if let Err(error) = &result {
            if error.is::<DeliveryUnknown>() {
                self.invalidate(moves, channel);
            } else if button != Button::Stop {
                // Undo the write-ahead flag when no direction frame went out.
                self.save_positions(self.pending(moves));
            }
        }
        result
    }

    fn invalidate(&self, moves: &mut Moves, channel: Channel) {
        for &b in channel.blinds() {
            moves.cancel(b);
            moves.timed_stop[b.index()] = None;
        }
        self.state.send_modify(|s| {
            for b in channel.blinds() {
                let i = b.index();
                s.health.uncertain[i] = true;
                s.blinds[i] = Position::at(s.blinds[i].current);
            }
        });
        self.save_positions(self.pending(moves));
    }

    // Persist before sending: a crash during transmission is ambiguous too.
    async fn drive(
        self: &Arc<Self>,
        moves: &mut Moves,
        channel: Channel,
        direction: Direction,
        targets: impl IntoIterator<Item = (Blind, Percent)>,
    ) -> Result<()> {
        let before = self.snapshot();
        let mut pending = self.pending(moves);
        for b in channel.blinds() {
            pending[b.index()] = true;
        }
        self.save_positions(pending);
        self.send_motion(moves, channel, direction.button()).await?;
        for (blind, to) in targets {
            self.start(moves, blind, to, direction, channel)?;
        }
        // End-stop presses can finish immediately, and retargeting can change the estimate.
        let after = self.pending(moves);
        if pending != after || before.blinds.map(|p| p.current) != self.snapshot().blinds.map(|p| p.current) {
            self.save_positions(after);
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
        let recalibrating = self.snapshot().health.uncertain[blind.index()] && to == direction.end();
        if from == to && to == direction.end() && !recalibrating {
            self.update(|blinds| blinds[blind.index()] = Position::at(to));
            return Ok(());
        }
        let tasks = moves.tasks()?;
        while tasks.try_join_next().is_some() {}
        self.update(|blinds| blinds[blind.index()] = Position { current: from, target: to });
        let timing = self.timings[blind.index()];
        let delay = if recalibrating {
            timing.full_travel(to == Percent::OPEN)
        } else if from == to {
            // An interior target crossed during transmission still needs its stop.
            Duration::ZERO
        } else {
            timing.travel(from, to)
        };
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
            tracing::info!(%channel, late_ms = done.deadline.elapsed().as_millis(), "timed stop");
            if let Err(e) = self.send_motion(&mut moves, channel, Button::Stop).await {
                tracing::warn!("failed to stop {channel}: {e:#}");
                if e.is::<DeliveryUnknown>() {
                    return;
                }
                for (_, m) in &mut ending {
                    m.to = m.direction.end();
                }
            } else {
                for (b, _) in &ending {
                    moves.timed_stop[b.index()] = Some(Instant::now());
                }
            }
        }
        if !interior(&done.travel) && self.snapshot().health.uncertain[blind.index()] {
            self.state.send_modify(|s| s.health.uncertain[blind.index()] = false);
        }
        self.settle(&moves, |blinds| {
            for (b, m) in &ending {
                blinds[b.index()] = Position::at(m.to);
            }
        });
    }

    /// Accept only `stop` from now on, then wait (up to `grace`) for timed
    /// moves, so a restart mid-move still sends the final `stop` and saves the
    /// result. Returns whether all finished; see [`Blinds::abandon_moves`].
    pub async fn finish_moves(&self, grace: Duration) -> bool {
        self.state.send_modify(|s| s.health.draining = true);
        let tasks = self.moves.lock().await.tasks.take();
        let mut tasks = tasks.unwrap_or_default();
        tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} }).await.is_ok()
    }

    /// Give up on timed moves that did not finish: without their `stop` the
    /// motors run on to their end stops, so record that.
    pub async fn abandon_moves(&self) {
        let mut moves = self.moves.lock().await;
        let left: Vec<_> = Blind::EVERY.into_iter().filter_map(|b| Some((b, moves.cancel(b)?))).collect();
        self.settle(&moves, |blinds| {
            for (b, m) in &left {
                blinds[b.index()] = Position::at(m.direction.end());
            }
        });
    }

    async fn send(&self, channel: Channel, button: Button) -> Result<()> {
        let radio = Arc::clone(&self.radio);
        let started = Instant::now();
        let result = tokio::task::spawn_blocking(move || {
            radio.lock().map_err(|_| anyhow!("radio mutex poisoned"))?.send(channel, button)
        })
        .await
        .context("radio task panicked")
        .and_then(std::convert::identity)
        .with_context(|| format!("sending {button:?} on {channel}"));
        tracing::info!(%channel, ?button, elapsed_ms = started.elapsed().as_millis(), success = result.is_ok(), "radio command");
        self.state.send_if_modified(|s| {
            s.health.send_failures += u64::from(result.is_err());
            s.health.last_send_ok.replace(result.is_ok()) != Some(result.is_ok()) || result.is_err()
        });
        result
    }

    fn pending(&self, moves: &Moves) -> [bool; 4] {
        let uncertain = self.snapshot().health.uncertain;
        std::array::from_fn(|i| uncertain[i] || moves.running[i].is_some())
    }

    fn save_positions(&self, pending: [bool; 4]) {
        let result = positions::save(&self.positions_file, self.snapshot().blinds, pending);
        let failed = result.is_err();
        if let Err(e) = result {
            tracing::warn!("failed to persist movement state: {e:#}");
        }
        self.state.send_if_modified(|s| std::mem::replace(&mut s.health.storage_error, failed) != failed);
    }

    fn settle(&self, moves: &Moves, edit: impl FnOnce(&mut [Position; 4])) {
        self.update(edit);
        self.save_positions(self.pending(moves));
    }

    fn update(&self, edit: impl FnOnce(&mut [Position; 4])) {
        self.state.send_if_modified(|s| {
            let before = s.blinds;
            edit(&mut s.blinds);
            before != s.blinds
        });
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
    async fn interrupted_group_recovers_only_after_full_travel() {
        let dir = tempfile::tempdir().unwrap();
        let original = blinds(&dir);
        original.handle(target(40, Channel::All)).await.unwrap();
        original.moves.lock().await.tasks.take(); // simulate losing the timers
        let b = blinds(&dir);
        assert_eq!(b.snapshot().health.uncertain, [true; 4]);
        assert_eq!(b.snapshot().health.last_send_ok, None);
        // The last saved estimate is already open. Still send and wait the full stroke.
        b.handle(target(100, Channel::L2)).await.unwrap();
        b.handle(target(100, Channel::L2)).await.unwrap();
        assert_eq!(b.next_code(Channel::L2), 2);
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(b.snapshot().health.uncertain[1]);
        assert!(b.finish_moves(Duration::from_secs(15)).await);
        let restored = blinds(&dir);
        assert_eq!(restored.snapshot().health.uncertain, [true, false, true, true]);
    }

    #[tokio::test(start_paused = true)]
    async fn manual_stop_keeps_partial_targets_blocked_until_recalibration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("positions.json"),
            r#"{
            "2":{"position":200,"uncertain":false},
            "3":{"position":35,"uncertain":false},
            "4":{"position":20,"uncertain":false},
            "5":{"position":0,"uncertain":false}
        }"#,
        )
        .unwrap();
        let b = blinds(&dir);
        assert_eq!(b.snapshot().health.uncertain, [true, false, false, false]);
        assert_eq!(b.snapshot().blind(Blind::B2), Position::at(p(35)));
        b.handle(target(0, Channel::L1)).await.unwrap();
        b.handle(Request::Stop { channel: Some(Channel::L1) }).await.unwrap();
        assert!(b.handle(target(60, Channel::L1)).await.is_err());
        assert!(b.handle(target(60, Channel::All)).await.is_err());
        assert_eq!(b.next_code(Channel::L1), 3);
        assert_eq!(b.next_code(Channel::L2), 1);
        assert!(b.finish_moves(Duration::from_secs(20)).await);
        let restored = blinds(&dir);
        assert!(restored.snapshot().health.uncertain[0]);
        assert_eq!(restored.snapshot().blind(Blind::B1), Position::at(p(100)));
    }

    #[tokio::test(start_paused = true)]
    async fn clean_moves_and_repeated_endpoints_leave_no_uncertainty() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(Request::Up { channel: Some(Channel::All) }).await.unwrap();
        assert_eq!(blinds(&dir).snapshot().health.uncertain, [false; 4]);
        b.handle(target(40, Channel::L1)).await.unwrap();
        b.handle(target(70, Channel::L3)).await.unwrap();
        assert!(b.finish_moves(Duration::from_secs(15)).await);
        let restored = blinds(&dir);
        assert_eq!(restored.snapshot().health.uncertain, [false; 4]);
        assert_eq!(restored.snapshot().blind(Blind::B1), Position::at(p(40)));
        assert_eq!(restored.snapshot().blind(Blind::B3), Position::at(p(70)));
    }

    #[tokio::test]
    async fn failed_position_write_degrades_health_without_disabling_the_remote() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        let path = dir.path().join("positions.json");
        std::fs::create_dir(&path).unwrap();
        b.handle(target(0, Channel::L1)).await.unwrap();
        assert!(b.snapshot().health.storage_error);
        assert_eq!(b.next_code(Channel::L1), 2);
        b.handle(Request::Stop { channel: Some(Channel::L1) }).await.unwrap();
        assert_eq!(b.next_code(Channel::L1), 3);
        std::fs::remove_dir(path).unwrap();
        b.handle(Request::Stop { channel: Some(Channel::L1) }).await.unwrap();
        assert!(!b.snapshot().health.storage_error);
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
        assert!(!b.snapshot().health.uncertain[0]);
        tokio::time::advance(STOP_BATCH).await;
        b.handle(stop).await.unwrap();
        assert_eq!(b.next_code(Channel::L1), 4);
        assert!(b.snapshot().health.uncertain[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_stop_makes_only_resting_blinds_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(0, Channel::L2)).await.unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        b.handle(Request::Stop { channel: Some(Channel::All) }).await.unwrap();
        assert_eq!(b.snapshot().blind(Blind::B2), Position::at(p(70)));
        let restored = blinds(&dir);
        assert_eq!(restored.snapshot().health.uncertain, [true, false, true, true]);
        // The saved estimate is already open, but only a real trip restores trust.
        restored.handle(target(100, Channel::L1)).await.unwrap();
        assert!(restored.finish_moves(Duration::from_secs(15)).await);
        assert_eq!(restored.next_code(Channel::L1), 2);
        assert!(!restored.snapshot().health.uncertain[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn ambiguous_delivery_cancels_stale_stops_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let b = blinds(&dir);
        b.handle(target(50, Channel::L1)).await.unwrap();
        {
            let mut moves = b.moves.lock().await;
            b.invalidate(&mut moves, Channel::L1);
        }
        assert!(b.finish_moves(Duration::from_secs(15)).await);
        assert_eq!(b.next_code(Channel::L1), 2); // only the initial Down
        let restored = blinds(&dir);
        assert_eq!(restored.snapshot().health.uncertain, [true, false, false, false]);
        assert!(restored.handle(target(75, Channel::L1)).await.is_err());
        restored.handle(target(0, Channel::L1)).await.unwrap();
        restored.handle(target(100, Channel::L1)).await.unwrap();
        assert!(restored.finish_moves(Duration::from_secs(15)).await);
        assert!(!restored.snapshot().health.uncertain[0]);
    }
}
