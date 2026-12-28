//! Tells the QuadCast S apart from other audio devices.
//!
//! The name alone is not enough: other HyperX microphones and headsets share the vendor's
//! name, and muting one of those would leave the QuadCast S live. The USB id decides
//! whenever the platform gives one.

/// Vendor and product of a USB device.
pub(super) type UsbId = (u16, u16);

/// The audio function of the QuadCast S, as recorded in `captures/`. Later revisions may use
/// another id; those are recognised by name.
const QUADCAST_AUDIO_IDS: [UsbId; 1] = [(0x0951, 0x171d)];

/// What is known about one audio device before it is chosen.
pub(super) struct Candidate<D> {
    pub(super) device: D,
    /// `None` when it could not be read, as for a device that was just unplugged.
    pub(super) name: Option<String>,
    pub(super) usb_id: Option<UsbId>,
}

/// How sure it is that a device is the QuadCast S, least sure first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    /// The name only tells the vendor, and there is no USB id to check it with.
    Vendor,
    Name,
    UsbId,
}

fn match_of(name: Option<&str>, usb_id: Option<UsbId>) -> Option<Match> {
    if usb_id.is_some_and(|id| QUADCAST_AUDIO_IDS.contains(&id)) {
        return Some(Match::UsbId);
    }
    let name = name?.to_ascii_lowercase();
    if name.contains("quadcast") {
        return Some(Match::Name);
    }
    let vendor = name.contains("hyperx") || name.contains("kingston");
    (vendor && usb_id.is_none()).then_some(Match::Vendor)
}

/// The QuadCast S among `candidates`: the surest match, the first one if there are several.
///
/// A device that only carries the vendor's name is taken when it is the only one, because
/// some driver packages leave the model out. With two of them it would be a guess.
pub(super) fn choose_quadcast<D>(candidates: impl IntoIterator<Item = Candidate<D>>) -> Option<D> {
    let matches = candidates
        .into_iter()
        .filter_map(|candidate| {
            match_of(candidate.name.as_deref(), candidate.usb_id)
                .map(|kind| (kind, candidate.device))
        })
        .collect::<Vec<_>>();
    let best = matches.iter().map(|(kind, _)| *kind).max()?;
    if best == Match::Vendor && matches.len() > 1 {
        return None;
    }
    matches
        .into_iter()
        .find_map(|(kind, device)| (kind == best).then_some(device))
}

/// The USB id in a Windows device path such as `{2}.\\?\usb#vid_0951&pid_171d&mi_00#…`.
#[cfg(any(windows, test))]
pub(super) fn usb_id_in_device_path(path: &str) -> Option<UsbId> {
    let path = path.to_ascii_lowercase();
    let number_after = |key: &str| {
        let start = path.find(key)? + key.len();
        hex_id(path.get(start..start + 4)?)
    };
    Some((number_after("vid_")?, number_after("pid_")?))
}

/// The USB id at the end of a macOS model UID such as `HyperX QuadCast S:0951:171D`.
#[cfg(any(target_os = "macos", test))]
pub(super) fn usb_id_in_model_uid(uid: &str) -> Option<UsbId> {
    let mut parts = uid.rsplit(':');
    let product = hex_id(parts.next()?)?;
    let vendor = hex_id(parts.next()?)?;
    Some((vendor, product))
}

fn hex_id(text: &str) -> Option<u16> {
    (text.len() == 4)
        .then(|| u16::from_str_radix(text, 16).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUADCAST: UsbId = (0x0951, 0x171d);
    const HEADSET: UsbId = (0x0951, 0x16a4);

    fn device(name: &'static str, usb_id: Option<UsbId>) -> Candidate<&'static str> {
        Candidate {
            device: name,
            name: Some(name.to_string()),
            usb_id,
        }
    }

    #[test]
    fn the_quadcast_is_chosen_even_when_a_hyperx_headset_comes_first() {
        let found = choose_quadcast([
            device("HyperX Cloud II", None),
            device("HyperX QuadCast S", None),
        ]);

        assert_eq!(found, Some("HyperX QuadCast S"));
    }

    #[test]
    fn a_device_whose_usb_id_is_another_product_is_never_chosen() {
        assert_eq!(
            choose_quadcast([device("HyperX Cloud II", Some(HEADSET))]),
            None
        );
    }

    #[test]
    fn the_usb_id_outranks_a_name() {
        let found = choose_quadcast([
            device("My QuadCast mix", None),
            device("USB microphone", Some(QUADCAST)),
        ]);

        assert_eq!(found, Some("USB microphone"));
    }

    #[test]
    fn a_vendor_name_counts_only_when_it_is_the_only_match() {
        assert_eq!(
            choose_quadcast([
                device("Microphone (Kingston)", None),
                device("Built-in", None)
            ]),
            Some("Microphone (Kingston)")
        );
        assert_eq!(
            choose_quadcast([
                device("HyperX Cloud II", None),
                device("HyperX SoloCast", None)
            ]),
            None
        );
    }

    #[test]
    fn quadcast_vendor_spellings_are_matched() {
        for name in [
            "Microphone (HyperX QuadCast S)",
            "Headphones (HyperX QuadCast S)",
            "Microphone (Kingston HyperX QuadCast S)",
            "microphone (quadcast s)",
            // macOS names the device without the endpoint prefix.
            "HyperX QuadCast S",
        ] {
            assert_eq!(choose_quadcast([device(name, None)]), Some(name));
        }
    }

    #[test]
    fn foreign_microphones_are_not_matched() {
        // Every one of these has been the Windows default at some point on the dev machine;
        // the app must not treat any of them as the QuadCast S.
        for name in [
            "Microphone (Creative Pebble X Plus)",
            "Microphone (Realtek(R) Audio)",
            "Microphone (USB Webcam)",
            "Line In (High Definition Audio Device)",
            "Unknown microphone",
            "MacBook Pro Microphone",
            "Razer Kiyo",
        ] {
            assert_eq!(choose_quadcast([device(name, None)]), None, "{name}");
        }
    }

    #[test]
    fn devices_whose_name_cannot_be_read_are_skipped() {
        let unreadable = Candidate {
            device: "gone",
            name: None,
            usb_id: None,
        };

        let found = choose_quadcast([unreadable, device("HyperX QuadCast S", None)]);

        assert_eq!(found, Some("HyperX QuadCast S"));
    }

    #[test]
    fn the_usb_id_is_read_from_a_windows_device_path() {
        let path = r"{2}.\\?\usb#vid_0951&pid_171d&mi_00#7&1a2b3c&0&0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\global";

        assert_eq!(usb_id_in_device_path(path), Some(QUADCAST));
        assert_eq!(usb_id_in_device_path(r"\\?\hdaudio#func_01"), None);
        assert_eq!(usb_id_in_device_path("vid_09"), None);
    }

    #[test]
    fn the_usb_id_is_read_from_a_macos_model_uid() {
        assert_eq!(
            usb_id_in_model_uid("HyperX QuadCast S:0951:171D"),
            Some(QUADCAST)
        );
        assert_eq!(usb_id_in_model_uid("Digital Mic"), None);
        assert_eq!(usb_id_in_model_uid("odd:name:here"), None);
    }
}
