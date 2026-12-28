//! The one thread that writes to the lighting controller.
//!
//! Effects, the mute light and saves all go through it, so their packets never mix, and a
//! failed write is retried where the state of the stream is known.

use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use super::{
    LightingError, LightingFrame, LightingProgram, frames::LightShow, live_mute_lighting_color,
    save_through, send_frame,
};
use crate::{lighting_port::LightingPort, logging::log_event};

/// Failed attempts in a row after which an effect is given up. With the doubling wait this
/// is a little under half a minute, long enough for a replug or for NGENUITY to be closed.
const MAX_FAILURES: u32 = 7;
/// Wait after the first failed write; it doubles with every further one.
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(500);
const LONGEST_RETRY_DELAY: Duration = Duration::from_secs(8);
/// Frames in a row that make earlier failures count as over. Resetting on the first one would
/// let a controller that keeps failing be retried quickly for ever.
const FRAMES_UNTIL_HEALTHY: u32 = 50;

pub(crate) enum LightingCommand {
    /// Show a program until the next one or `Stop`.
    Show {
        run: u64,
        program: LightingProgram,
    },
    Stop,
    ShowMute(Option<MuteLight>),
    Save,
}

/// The mute state for the lights to show: red while muted, and green while live as long as
/// no effect is running.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MuteLight {
    pub(crate) muted: bool,
    pub(crate) brightness: u8,
}

impl MuteLight {
    fn frame(self) -> LightingFrame {
        super::frames::solid_frame(super::frames::scale_color(
            live_mute_lighting_color(!self.muted),
            self.brightness,
        ))
    }
}

/// What became of the commands. Events about an effect carry the number of its run, so that
/// a late one is not taken for the effect that replaced it.
#[derive(Debug, PartialEq)]
pub(crate) enum LightingEvent {
    /// The first frame reached the microphone, or the first one after an interruption.
    Started(u64),
    /// A write failed. The worker keeps trying for a while.
    Interrupted(u64, String),
    /// The writes kept failing, so the effect ended.
    Failed(u64, String),
    Saved,
    SaveFailed(String),
}

/// The app's handle on the lighting thread, which ends when the handle is dropped.
pub(crate) struct LightingWorker {
    commands: Sender<LightingCommand>,
    events: Receiver<LightingEvent>,
    last_run: u64,
}

impl LightingWorker {
    pub(crate) fn start() -> Self {
        Self::start_with(LightingPort::open, FIRST_RETRY_DELAY)
    }

    fn start_with<P: Port>(
        open: impl Fn() -> Result<P, LightingError> + Send + 'static,
        first_retry_delay: Duration,
    ) -> Self {
        let (commands, receiver) = mpsc::channel();
        let (events, event_receiver) = mpsc::channel();
        thread::spawn(move || {
            // The VU Meter asks WASAPI for the level from this thread.
            #[cfg(windows)]
            let _com = crate::com::ComApartment::init().inspect_err(|error| {
                log_event(
                    "warn",
                    "lighting.com_init.error",
                    &[("message", error.to_string())],
                );
            });
            Stream {
                open,
                events,
                first_retry_delay,
                effect: None,
                mute: None,
            }
            .run(&receiver);
        });
        Self {
            commands,
            events: event_receiver,
            last_run: 0,
        }
    }

    /// A handle without a thread: the test receives the commands and sends the events.
    #[cfg(test)]
    pub(crate) fn detached() -> (Self, Receiver<LightingCommand>, Sender<LightingEvent>) {
        let (commands, receiver) = mpsc::channel();
        let (sender, events) = mpsc::channel();
        let worker = Self {
            commands,
            events,
            last_run: 0,
        };
        (worker, receiver, sender)
    }

    /// Show `program` instead of whatever runs now, and return the number of this run.
    pub(crate) fn show(&mut self, program: LightingProgram) -> u64 {
        self.last_run += 1;
        self.send(LightingCommand::Show {
            run: self.last_run,
            program,
        });
        self.last_run
    }

    pub(crate) fn stop(&self) {
        self.send(LightingCommand::Stop);
    }

    /// Show the mute state from now on, or leave the lights to the effect with `None`.
    pub(crate) fn show_mute(&self, mute: Option<MuteLight>) {
        self.send(LightingCommand::ShowMute(mute));
    }

    /// Write the lighting to the microphone's memory.
    pub(crate) fn save(&self) {
        self.send(LightingCommand::Save);
    }

    /// The next event, if there is one. Never waits.
    pub(crate) fn try_event(&self) -> Option<LightingEvent> {
        self.events.try_recv().ok()
    }

    fn send(&self, command: LightingCommand) {
        if self.commands.send(command).is_err() {
            log_event("error", "lighting.worker.gone", &[]);
        }
    }
}

/// Where frames go: the controller, or a stand-in for it in tests.
trait Port {
    fn show_frame(&self, frame: LightingFrame) -> Result<(), LightingError>;
    fn save(&self) -> Result<(), LightingError>;
}

impl Port for LightingPort {
    fn show_frame(&self, frame: LightingFrame) -> Result<(), LightingError> {
        send_frame(self, frame, false)
    }

    fn save(&self) -> Result<(), LightingError> {
        save_through(self, false)
    }
}

/// The effect being shown.
struct RunningEffect<P> {
    run: u64,
    show: LightShow,
    port: Option<P>,
    next_frame_at: Instant,
    /// Whether the app has been told that this effect runs.
    announced: bool,
    failures: u32,
    good_frames: u32,
}

struct Stream<P, O> {
    open: O,
    events: Sender<LightingEvent>,
    first_retry_delay: Duration,
    effect: Option<RunningEffect<P>>,
    mute: Option<MuteLight>,
}

impl<P: Port, O: Fn() -> Result<P, LightingError>> Stream<P, O> {
    fn run(mut self, commands: &Receiver<LightingCommand>) {
        loop {
            let command = match &self.effect {
                Some(effect) => {
                    let wait = effect
                        .next_frame_at
                        .saturating_duration_since(Instant::now());
                    commands.recv_timeout(wait)
                }
                None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match command {
                Ok(command) => self.apply(command),
                Err(RecvTimeoutError::Timeout) => self.write_next_frame(),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn apply(&mut self, command: LightingCommand) {
        match command {
            LightingCommand::Show { run, program } => self.start_effect(run, program),
            LightingCommand::Stop => self.effect = None,
            LightingCommand::ShowMute(mute) => {
                self.mute = mute;
                if self.effect.is_none()
                    && let Some(mute) = mute
                {
                    self.show_mute_once(mute);
                }
            }
            LightingCommand::Save => {
                let event = match self.save() {
                    Ok(()) => LightingEvent::Saved,
                    Err(error) => LightingEvent::SaveFailed(error.to_string()),
                };
                self.report(event);
            }
        }
    }

    fn start_effect(&mut self, run: u64, program: LightingProgram) {
        // The open port moves on to the new effect, so there is no gap between the two.
        let port = self.effect.take().and_then(|effect| effect.port);
        match LightShow::new(program) {
            Ok(show) => {
                self.effect = Some(RunningEffect {
                    run,
                    show,
                    port,
                    next_frame_at: Instant::now(),
                    announced: false,
                    failures: 0,
                    good_frames: 0,
                });
            }
            Err(error) => self.report(LightingEvent::Failed(run, error.to_string())),
        }
    }

    fn write_next_frame(&mut self) {
        let Some(mut effect) = self.effect.take() else {
            return;
        };
        let muted = self.mute.filter(|mute| mute.muted);
        let frame = muted.map_or_else(|| effect.show.next_frame(), MuteLight::frame);
        match self.write(&mut effect.port, frame) {
            Ok(()) => {
                effect.good_frames = effect.good_frames.saturating_add(1);
                if effect.good_frames >= FRAMES_UNTIL_HEALTHY {
                    effect.failures = 0;
                }
                if !effect.announced {
                    effect.announced = true;
                    self.report(LightingEvent::Started(effect.run));
                }
                effect.next_frame_at = Instant::now() + effect.show.frame_delay();
                self.effect = Some(effect);
            }
            Err(error) => self.effect = self.after_failure(effect, &error),
        }
    }

    fn write(&self, port: &mut Option<P>, frame: LightingFrame) -> Result<(), LightingError> {
        let open = match port.take() {
            Some(open) => open,
            None => (self.open)()?,
        };
        open.show_frame(frame)?;
        // Only a port that works is kept; the next attempt opens a new one.
        *port = Some(open);
        Ok(())
    }

    /// The effect to continue with after a failed write, or `None` to give up.
    fn after_failure(
        &self,
        effect: RunningEffect<P>,
        error: &LightingError,
    ) -> Option<RunningEffect<P>> {
        let failures = effect.failures + 1;
        if failures >= MAX_FAILURES {
            self.report(LightingEvent::Failed(effect.run, error.to_string()));
            return None;
        }
        // Told once per interruption, not with every attempt.
        if effect.announced || failures == 1 {
            self.report(LightingEvent::Interrupted(effect.run, error.to_string()));
        }
        let delay = self
            .first_retry_delay
            .saturating_mul(1 << (failures - 1))
            .min(LONGEST_RETRY_DELAY);
        Some(RunningEffect {
            next_frame_at: Instant::now() + delay,
            announced: false,
            failures,
            good_frames: 0,
            ..effect
        })
    }

    fn show_mute_once(&self, mute: MuteLight) {
        if let Err(error) = self.write(&mut None, mute.frame()) {
            log_event(
                "warn",
                "lighting.live_mute.error",
                &[("message", error.to_string())],
            );
        }
    }

    fn save(&mut self) -> Result<(), LightingError> {
        let Some(effect) = &mut self.effect else {
            return (self.open)()?.save();
        };
        let port = match effect.port.take() {
            Some(port) => port,
            None => (self.open)()?,
        };
        if self.mute.is_some_and(|mute| mute.muted) {
            // The microphone may remember what it shows, and that should be the effect.
            port.show_frame(effect.show.next_frame())?;
        }
        port.save()?;
        effect.port = Some(port);
        Ok(())
    }

    fn report(&self, event: LightingEvent) {
        let (level, name, message) = match &event {
            LightingEvent::Started(_) => ("info", "lighting.apply.running", None),
            LightingEvent::Interrupted(_, error) => {
                ("warn", "lighting.apply.interrupted", Some(error))
            }
            LightingEvent::Failed(_, error) => ("error", "lighting.apply.error", Some(error)),
            LightingEvent::Saved => ("info", "lighting.save.done", None),
            LightingEvent::SaveFailed(error) => ("error", "lighting.save.error", Some(error)),
        };
        let fields = message.map(|message| ("message", message.clone()));
        log_event(level, name, fields.as_slice());
        // Without a receiver the app is closing, and this thread ends with its next command.
        let _ = self.events.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        lighting::zone_colors,
        model::{Effect, LightTarget},
    };
    use std::sync::{Arc, Mutex};

    const PATIENCE: Duration = Duration::from_secs(5);
    const RED: [u8; 3] = [255, 0, 28];
    const GREEN: [u8; 3] = [0, 255, 70];
    const BLUE: [u8; 3] = [0, 0, 255];

    #[derive(Clone, Debug, PartialEq)]
    enum Written {
        Opened,
        Frame([u8; 3]),
        SaveBegan,
        SaveEnded,
    }

    /// A controller that records what it is sent and fails as often as it is told to.
    #[derive(Clone, Default)]
    struct FakeController {
        written: Arc<Mutex<Vec<Written>>>,
        failures_left: Arc<Mutex<u32>>,
    }

    impl FakeController {
        fn failing(times: u32) -> Self {
            Self {
                failures_left: Arc::new(Mutex::new(times)),
                ..Self::default()
            }
        }

        fn record(&self, entry: Written) {
            self.written.lock().expect("lock").push(entry);
        }

        fn written(&self) -> Vec<Written> {
            self.written.lock().expect("lock").clone()
        }

        fn wait_for(&self, entry: &Written) {
            wait_until(|| self.written().contains(entry), &format!("{entry:?}"));
        }

        fn worker(&self) -> LightingWorker {
            let controller = self.clone();
            LightingWorker::start_with(
                move || {
                    controller.record(Written::Opened);
                    Ok(controller.clone())
                },
                Duration::from_millis(1),
            )
        }
    }

    impl Port for FakeController {
        fn show_frame(&self, frame: LightingFrame) -> Result<(), LightingError> {
            let mut left = self.failures_left.lock().expect("lock");
            if *left > 0 {
                *left -= 1;
                return Err(LightingError::Hid("write failed".to_string()));
            }
            self.record(Written::Frame(zone_colors(&frame).0));
            Ok(())
        }

        fn save(&self) -> Result<(), LightingError> {
            self.record(Written::SaveBegan);
            thread::sleep(Duration::from_millis(60));
            self.record(Written::SaveEnded);
            Ok(())
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn next_event(worker: &LightingWorker) -> LightingEvent {
        worker.events.recv_timeout(PATIENCE).expect("an event")
    }

    fn solid(color: [u8; 3]) -> LightingProgram {
        LightingProgram {
            effect: Effect::Solid,
            target: LightTarget::All,
            split_layers: false,
            top_effect: Effect::Solid,
            bottom_effect: Effect::Solid,
            colors: vec![color],
            speed: 100,
            brightness: 100,
            shared_peak_bits: None,
        }
    }

    fn mute_light(muted: bool) -> Option<MuteLight> {
        Some(MuteLight {
            muted,
            brightness: 100,
        })
    }

    fn write_error() -> String {
        "write failed".to_string()
    }

    #[test]
    fn an_effect_is_reported_as_running_once_its_first_frame_is_sent() {
        let controller = FakeController::default();
        let mut worker = controller.worker();

        let run = worker.show(solid(BLUE));

        assert_eq!(next_event(&worker), LightingEvent::Started(run));
        assert!(controller.written().contains(&Written::Frame(BLUE)));
    }

    #[test]
    fn an_effect_continues_after_a_failed_write() {
        let controller = FakeController::failing(1);
        let mut worker = controller.worker();

        let run = worker.show(solid(BLUE));

        assert_eq!(
            next_event(&worker),
            LightingEvent::Interrupted(run, write_error())
        );
        assert_eq!(next_event(&worker), LightingEvent::Started(run));
    }

    #[test]
    fn an_effect_is_given_up_after_repeated_failures() {
        let controller = FakeController::failing(u32::MAX);
        let mut worker = controller.worker();

        let run = worker.show(solid(BLUE));

        assert_eq!(
            next_event(&worker),
            LightingEvent::Interrupted(run, write_error())
        );
        assert_eq!(
            next_event(&worker),
            LightingEvent::Failed(run, write_error())
        );
        thread::sleep(Duration::from_millis(50));
        let attempts = controller.written().len();
        assert_eq!(
            attempts, MAX_FAILURES as usize,
            "no attempt after giving up"
        );
    }

    #[test]
    fn frames_stop_after_stop() {
        let controller = FakeController::default();
        let mut worker = controller.worker();
        let run = worker.show(solid(BLUE));
        assert_eq!(next_event(&worker), LightingEvent::Started(run));

        worker.stop();
        // The save is done after the stop, so whatever follows it came too late.
        worker.save();
        assert_eq!(next_event(&worker), LightingEvent::Saved);
        thread::sleep(Duration::from_millis(100));

        assert_eq!(controller.written().last(), Some(&Written::SaveEnded));
    }

    #[test]
    fn a_new_effect_replaces_the_old_one_on_the_same_port() {
        let controller = FakeController::default();
        let mut worker = controller.worker();
        worker.show(solid(BLUE));
        controller.wait_for(&Written::Frame(BLUE));

        worker.show(solid([9, 9, 9]));
        controller.wait_for(&Written::Frame([9, 9, 9]));
        thread::sleep(Duration::from_millis(80));

        let written = controller.written();
        let switched = written
            .iter()
            .position(|entry| *entry == Written::Frame([9, 9, 9]))
            .expect("the new effect");
        assert!(!written[switched..].contains(&Written::Frame(BLUE)));
        let opened = written.iter().filter(|entry| **entry == Written::Opened);
        assert_eq!(opened.count(), 1);
    }

    #[test]
    fn a_save_uses_the_open_port_and_no_frame_is_sent_meanwhile() {
        let controller = FakeController::default();
        let mut worker = controller.worker();
        worker.show(solid(BLUE));
        controller.wait_for(&Written::Frame(BLUE));

        worker.save();
        controller.wait_for(&Written::SaveEnded);

        let written = controller.written();
        let began = written
            .iter()
            .position(|entry| *entry == Written::SaveBegan)
            .expect("a save");
        assert_eq!(written[began + 1], Written::SaveEnded);
        let opened = written.iter().filter(|entry| **entry == Written::Opened);
        assert_eq!(opened.count(), 1);
    }

    #[test]
    fn a_save_while_muted_is_made_of_the_effect() {
        let controller = FakeController::default();
        let mut worker = controller.worker();
        worker.show(solid(BLUE));
        worker.show_mute(mute_light(true));
        controller.wait_for(&Written::Frame(RED));

        worker.save();
        controller.wait_for(&Written::SaveEnded);

        let written = controller.written();
        let began = written
            .iter()
            .position(|entry| *entry == Written::SaveBegan)
            .expect("a save");
        assert_eq!(written[began - 1], Written::Frame(BLUE));
    }

    #[test]
    fn a_running_effect_gives_way_to_the_mute_colour_and_returns() {
        let controller = FakeController::default();
        let mut worker = controller.worker();
        worker.show(solid(BLUE));
        controller.wait_for(&Written::Frame(BLUE));

        worker.show_mute(mute_light(true));
        controller.wait_for(&Written::Frame(RED));
        worker.show_mute(mute_light(false));

        wait_until(
            || controller.written().last() == Some(&Written::Frame(BLUE)),
            "the effect to return",
        );
        assert!(!controller.written().contains(&Written::Frame(GREEN)));
    }

    #[test]
    fn without_an_effect_a_change_of_the_mute_state_is_shown_once() {
        let controller = FakeController::default();
        let worker = controller.worker();

        worker.show_mute(mute_light(false));
        controller.wait_for(&Written::Frame(GREEN));
        thread::sleep(Duration::from_millis(80));

        assert_eq!(
            controller.written(),
            [Written::Opened, Written::Frame(GREEN)]
        );
    }

    #[test]
    fn the_thread_ends_when_the_handle_is_dropped() {
        let controller = FakeController::default();
        let mut worker = controller.worker();
        worker.show(solid(BLUE));
        controller.wait_for(&Written::Frame(BLUE));

        drop(worker);

        // The test holds two references: `written` itself and, through its clone, the
        // thread's. Once the thread has ended only the first is left.
        wait_until(
            || Arc::strong_count(&controller.written) == 1,
            "the thread to end",
        );
    }
}
