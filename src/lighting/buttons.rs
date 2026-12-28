//! Listens to the mute button and the polar-pattern knob on the microphone.

use std::{
    collections::HashSet,
    hash::Hash,
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use super::{hid_api, is_supported_lighting_device};
use crate::{
    logging::log_event,
    model::{HidEvent, PolarPattern},
};

/// First wait before re-looking for the lighting HID after it could not be opened.
const HID_RETRY_MIN: Duration = Duration::from_millis(500);

/// Longest wait between attempts. Reached by doubling while the mic stays unplugged, so an
/// absent device costs one cheap enumeration every few seconds instead of a busy loop.
const HID_RETRY_MAX: Duration = Duration::from_secs(4);

/// Consecutive read failures treated as "the handle is dead" rather than a transient hiccup.
///
/// Unplugging the mic makes every subsequent read fail, so the listener must give the
/// handles up and re-enumerate instead of logging the same error forever.
const HID_READ_ERROR_LIMIT: u32 = 3;

/// How long the handles have to work before losing them counts as a replug. Shorter than
/// that, the device opens but cannot be used, and reopening it at once would never end.
const HID_HEALTHY_AFTER: Duration = Duration::from_secs(5);

/// Why the read pump gave up on its currently open handles.
#[derive(Clone, Copy, PartialEq)]
enum HidPumpExit {
    /// The handles stopped responding after this long; re-enumerate and try to reattach.
    DeviceLost(Duration),
    /// The GUI dropped the receiver, so there is nobody left to notify.
    ReceiverGone,
}

/// Watch the physical mute button and polar-pattern switch, across replugs.
///
/// The returned receiver stays valid for the life of the app: the worker reattaches by
/// itself whenever the QuadCast S appears, so it also covers the case where the mic is not
/// plugged in when the GUI starts.
pub(crate) fn spawn_hid_event_listener() -> Receiver<HidEvent> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        keep_listening(
            open_hid_event_devices,
            |devices, quiet| pump_hid_events(devices, &sender, quiet),
            thread::sleep,
        );
        log_event("info", "hid.listener.stop", &[]);
    });
    receiver
}

/// Attach, listen until the device is lost, and attach again, until nobody listens.
///
/// The wait doubles while there is no working device. Only one that worked for a while is
/// reopened at once. `open` and `pump` are told whether the attempt before failed in the same
/// way, so that an absent or a faulty device is logged once and not with every attempt.
fn keep_listening<D>(
    open: impl Fn(bool) -> Option<D>,
    pump: impl Fn(&D, bool) -> HidPumpExit,
    mut wait: impl FnMut(Duration),
) {
    let mut retry = HID_RETRY_MIN;
    let mut quiet = false;
    let mut faulty = false;
    loop {
        let exit = open(quiet).map(|devices| pump(&devices, faulty));
        faulty = matches!(exit, Some(HidPumpExit::DeviceLost(time)) if time < HID_HEALTHY_AFTER);
        match exit {
            Some(HidPumpExit::ReceiverGone) => return,
            Some(HidPumpExit::DeviceLost(worked_for)) if worked_for >= HID_HEALTHY_AFTER => {
                // Usually a replug, and the device may already be back.
                log_event("warn", "hid.listener.detached", &[]);
                retry = HID_RETRY_MIN;
                quiet = false;
                continue;
            }
            Some(HidPumpExit::DeviceLost(_)) | None => {}
        }
        if !quiet {
            log_event("info", "hid.listener.waiting", &[]);
        }
        quiet = true;
        wait(retry);
        retry = (retry * 2).min(HID_RETRY_MAX);
    }
}

/// Supported HID entries to read button events from, one per device path.
///
/// macOS lists every top-level collection of an interface under that interface's single
/// path, so opening each entry would open the same device twice and deliver every report
/// twice. Windows gives each collection its own path, so nothing is dropped there.
pub(super) fn event_interfaces(api: &hidapi::HidApi) -> Vec<&hidapi::DeviceInfo> {
    first_per_key(
        api.device_list()
            .filter(|device| is_supported_lighting_device(device)),
        |device| device.path().to_owned(),
    )
}

/// Keep the first item for each key, preserving order.
fn first_per_key<T, K: Eq + Hash>(
    items: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> K,
) -> Vec<T> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(key(item)))
        .collect()
}

/// Open every supported lighting HID interface, or `None` if none could be opened.
fn open_hid_event_devices(quiet: bool) -> Option<Vec<hidapi::HidDevice>> {
    let log = |level: &str, event: &str, fields: &[(&str, String)]| {
        if !quiet {
            log_event(level, event, fields);
        }
    };
    // A fresh context per attempt on purpose: `HidApi` caches its device list at
    // construction, so a long-lived one would never see a mic plugged in later.
    let api = match hid_api() {
        Ok(api) => api,
        Err(error) => {
            log(
                "warn",
                "hid.listener.init.error",
                &[("message", error.to_string())],
            );
            return None;
        }
    };

    let mut devices = Vec::new();
    for info in event_interfaces(&api) {
        match api.open_path(info.path()) {
            Ok(device) => {
                if let Err(error) = device.set_blocking_mode(false) {
                    log(
                        "warn",
                        "hid.listener.nonblocking.error",
                        &[
                            ("interface", info.interface_number().to_string()),
                            ("usage_page", format!("{:04x}", info.usage_page())),
                            ("usage", format!("{:04x}", info.usage())),
                            ("message", error.to_string()),
                        ],
                    );
                }
                log(
                    "info",
                    "hid.listener.open",
                    &[
                        ("interface", info.interface_number().to_string()),
                        ("usage_page", format!("{:04x}", info.usage_page())),
                        ("usage", format!("{:04x}", info.usage())),
                    ],
                );
                devices.push(device);
            }
            Err(error) => {
                log(
                    "warn",
                    "hid.listener.open.error",
                    &[
                        ("interface", info.interface_number().to_string()),
                        ("usage_page", format!("{:04x}", info.usage_page())),
                        ("usage", format!("{:04x}", info.usage())),
                        ("message", error.to_string()),
                    ],
                );
            }
        }
    }

    (!devices.is_empty()).then_some(devices)
}

/// Forward decoded control events until the handles die or the receiver is dropped.
fn pump_hid_events(
    devices: &[hidapi::HidDevice],
    sender: &mpsc::Sender<HidEvent>,
    quiet: bool,
) -> HidPumpExit {
    if !quiet {
        log_event(
            "info",
            "hid.listener.attached",
            &[("interfaces", devices.len().to_string())],
        );
    }
    let attached = Instant::now();
    let mut buffers = vec![[0u8; 65]; devices.len()];
    // Counted across the whole interface set, not per device: an unplug kills all of them at
    // once, and one flaky interface should not by itself force a reattach.
    let mut consecutive_errors = 0u32;
    let mut error_logged = quiet;
    loop {
        let mut read_failed = false;
        for (index, device) in devices.iter().enumerate() {
            match device.read_timeout(&mut buffers[index], 10) {
                Ok(0) => {}
                Ok(count) => {
                    let Some(event) = decode_hid_event(&buffers[index][..count]) else {
                        continue;
                    };
                    match event {
                        HidEvent::Mute(is_live) => log_event(
                            "info",
                            "hid.listener.event.mute",
                            &[("live", is_live.to_string())],
                        ),
                        HidEvent::Pattern(pattern) => log_event(
                            "info",
                            "hid.listener.event.pattern",
                            &[("pattern", pattern.label().to_string())],
                        ),
                    }
                    if sender.send(event).is_err() {
                        return HidPumpExit::ReceiverGone;
                    }
                }
                Err(error) => {
                    read_failed = true;
                    if !error_logged {
                        error_logged = true;
                        log_event(
                            "warn",
                            "hid.listener.read.error",
                            &[("message", error.to_string())],
                        );
                    }
                }
            }
        }

        if read_failed {
            consecutive_errors += 1;
            if consecutive_errors >= HID_READ_ERROR_LIMIT {
                return HidPumpExit::DeviceLost(attached.elapsed());
            }
        } else {
            // Reset on any clean sweep, including idle timeouts. Counting only failures
            // without ever clearing them would eventually trip the limit on a healthy
            // device that hiccupped a few times over a long session.
            consecutive_errors = 0;
            error_logged = false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn decode_hid_event(report: &[u8]) -> Option<HidEvent> {
    match hid_event_payload(report)? {
        [0x05, 0x10, value, ..] => Some(HidEvent::Mute(*value == 1)),
        [0x05, 0x11, value, ..] => Some(HidEvent::Pattern(PolarPattern::from_report(*value))),
        _ => None,
    }
}

fn hid_event_payload(report: &[u8]) -> Option<&[u8]> {
    if matches!(report, [0x05, 0x10 | 0x11, ..]) {
        Some(report)
    } else if matches!(report, [_, 0x05, 0x10 | 0x11, ..]) {
        Some(&report[1..])
    } else {
        None
    }
}

pub(super) fn decode_hid_report(report: &[u8]) -> Option<String> {
    match decode_hid_event(report)? {
        HidEvent::Mute(is_live) => Some(format!(
            "mute={}",
            if is_live { "live/unmuted" } else { "muted" }
        )),
        HidEvent::Pattern(pattern) => Some(format!("pattern={}", pattern.label())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// Run the listener against a device whose handles last as long as each entry says, and
    /// give back the waits between the attempts.
    fn waits_with(lifetimes: &[Option<Duration>]) -> Vec<Duration> {
        let attempt = Cell::new(0);
        let waits = RefCell::new(Vec::new());
        keep_listening(
            |_| Some(()),
            |(), _| {
                let lifetime = lifetimes.get(attempt.get()).copied().flatten();
                attempt.set(attempt.get() + 1);
                lifetime.map_or(HidPumpExit::ReceiverGone, HidPumpExit::DeviceLost)
            },
            |wait| waits.borrow_mut().push(wait),
        );
        waits.into_inner()
    }

    #[test]
    fn a_device_that_opens_but_never_works_is_retried_ever_more_slowly() {
        let broken = Some(Duration::from_millis(60));

        let waits = waits_with(&[broken; 5]);

        let millis = waits.iter().map(Duration::as_millis);
        assert_eq!(millis.collect::<Vec<_>>(), [500, 1000, 2000, 4000, 4000]);
    }

    #[test]
    fn a_device_that_worked_is_reopened_at_once() {
        let waits = waits_with(&[Some(HID_HEALTHY_AFTER)]);

        assert!(waits.is_empty(), "{waits:?}");
    }

    #[test]
    fn only_the_first_failed_attempt_is_logged() {
        let quiet = RefCell::new(Vec::new());
        keep_listening(
            |is_quiet| {
                quiet.borrow_mut().push(is_quiet);
                (quiet.borrow().len() == 3).then_some(())
            },
            |(), _| HidPumpExit::ReceiverGone,
            |_| {},
        );

        assert_eq!(quiet.into_inner(), [false, true, true]);
    }

    #[test]
    fn a_faulty_device_is_logged_once_and_a_plugged_in_one_every_time() {
        let faulty = Some(HidPumpExit::DeviceLost(Duration::from_millis(60)));
        let worked = Some(HidPumpExit::DeviceLost(HID_HEALTHY_AFTER));
        let attempts = [
            None,
            faulty,
            faulty,
            None,
            worked,
            None,
            Some(HidPumpExit::ReceiverGone),
        ];
        let next = Cell::new(0);
        let quiet = RefCell::new(Vec::new());

        keep_listening(
            |_| {
                next.set(next.get() + 1);
                attempts[next.get() - 1]
            },
            |exit, is_quiet| {
                quiet.borrow_mut().push(is_quiet);
                *exit
            },
            |_| {},
        );

        assert_eq!(quiet.into_inner(), [false, true, false, false]);
    }

    #[test]
    fn decodes_mute_hid_event_with_and_without_report_id() {
        assert!(matches!(
            decode_hid_event(&[0x05, 0x10, 1]),
            Some(HidEvent::Mute(true))
        ));
        assert!(matches!(
            decode_hid_event(&[0x00, 0x05, 0x10, 0]),
            Some(HidEvent::Mute(false))
        ));
    }

    #[test]
    fn decodes_pattern_hid_event() {
        assert!(matches!(
            decode_hid_event(&[0x05, 0x11, 2]),
            Some(HidEvent::Pattern(_))
        ));
    }

    #[test]
    fn duplicate_device_paths_are_opened_once() {
        let entries = [("path-a", 0x000c), ("path-a", 0xffff), ("path-b", 0xff90)];

        let kept = first_per_key(entries, |(path, _)| *path);

        assert_eq!(kept, [("path-a", 0x000c), ("path-b", 0xff90)]);
    }

    #[test]
    fn ignores_unrelated_hid_reports() {
        assert!(decode_hid_event(&[0x01, 0x02, 0x03]).is_none());
        assert!(decode_hid_event(&[]).is_none());
    }
}
