// SPDX-License-Identifier: GPL-3.0-only
//! The audio player's words (files2-view-audio): the times either side of the seek bar, "Artist · Album", the
//! format line under the buttons and the footer; and when the shell's media session (TP3) hears from the player again.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// The footer (nt-files-player, FA9 M1b): the track plays on in the background, the panel controls it.
pub const FOOTER: &str = "Keeps playing when you leave Files. Control it from the panel.";

/// How far the position may be from where the shell's bar has run to on its own before Files tells it again.
const DRIFT_MS: u64 = 2000;

/// What Files last told the shell's media session (`MEDIA`), or would tell it now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Told {
    /// The player's request number (another track, or the same one loaded again).
    pub track: u32,
    /// The session's state (`media::state`) and modes (`media::modes`: shuffle, repeat).
    pub state: u8,
    pub modes: u8,
    /// The shell moves the bar on by itself (Playing).
    pub moving: bool,
    pub pos_ms: u64,
    /// When `pos_ms` was true, unix ms.
    pub at_ms: u64,
}

/// Tell the shell again: the first time, another track, state or mode, or a jump (a seek) of more than 2 s from where the
/// shell's bar is now.
pub fn tell_again(last: Option<&Told>, now: &Told) -> bool {
    let Some(l) = last else { return true };
    if (l.track, l.state, l.modes) != (now.track, now.state, now.modes) {
        return true;
    }
    let bar = if l.moving {
        l.pos_ms + now.at_ms.saturating_sub(l.at_ms)
    } else {
        l.pos_ms
    };
    bar.abs_diff(now.pos_ms) > DRIFT_MS
}

/// `1:12`, `4:05`, `1:02:03`.
pub fn time(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The title: the tag's, else the file's name without its extension.
pub fn title(tag: &str, file: &str) -> String {
    if !tag.is_empty() {
        return tag.into();
    }
    match file.rfind('.') {
        Some(i) if i > 0 => file[..i].into(),
        _ => file.into(),
    }
}

/// "Artist · Album", either alone, or "Unknown artist".
pub fn sub(artist: &str, album: &str) -> String {
    match (artist.is_empty(), album.is_empty()) {
        (false, false) => format!("{artist} · {album}"),
        (false, true) => artist.into(),
        (true, false) => album.into(),
        (true, true) => "Unknown artist".into(),
    }
}

/// "MP3 · 320 kbps · 44.1 kHz · 4.1 MB · E:\Music" (the folder without its last `\`).
pub fn meta(format: &str, kbps: u32, rate: u32, bytes: u64, dir: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(format.into());
    if kbps > 0 {
        parts.push(format!("{kbps} kbps"));
    }
    if rate > 0 {
        let k = rate / 100;
        parts.push(if k.is_multiple_of(10) {
            format!("{} kHz", k / 10)
        } else {
            format!("{}.{} kHz", k / 10, k % 10)
        });
    }
    parts.push(files_core::size_text(bytes));
    let d = dir.strip_suffix('\\').unwrap_or(dir);
    if !d.is_empty() {
        parts.push(d.into());
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        assert_eq!(time(72_400), "1:12");
        assert_eq!(time(245_000), "4:05");
        assert_eq!(time(3_723_000), "1:02:03");
        assert_eq!(time(0), "0:00");
        assert_eq!(title("", "Yerevan Nights.mp3"), "Yerevan Nights");
        assert_eq!(title("Live", "a.mp3"), "Live");
        assert_eq!(title("", ".hidden"), ".hidden");
        assert_eq!(
            sub("Lusine Trio", "Live at the Café"),
            "Lusine Trio · Live at the Café"
        );
        assert_eq!(sub("", ""), "Unknown artist");
        assert_eq!(
            meta("MP3", 320, 44_100, 4_300_000, "E:\\Music\\"),
            "MP3 · 320 kbps · 44.1 kHz · 4.1 MB · E:\\Music"
        );
        assert_eq!(meta("WAV", 0, 48_000, 100, ""), "WAV · 48 kHz · 100 B");
    }

    #[test]
    fn telling_the_session() {
        let playing = Told {
            track: 1,
            state: 1,
            modes: 0,
            moving: true,
            pos_ms: 10_000,
            at_ms: 1_000_000,
        };
        assert!(tell_again(None, &playing));
        // playing on: the shell's bar keeps up by itself
        let later = Told {
            pos_ms: 15_400,
            at_ms: 1_005_000,
            ..playing
        };
        assert!(!tell_again(Some(&playing), &later));
        // a seek
        let sought = Told {
            pos_ms: 90_000,
            ..later
        };
        assert!(tell_again(Some(&playing), &sought));
        // shuffle turned on
        assert!(tell_again(Some(&playing), &Told { modes: 1, ..later }));
        // paused, then another track
        let paused = Told {
            state: 2,
            moving: false,
            ..later
        };
        assert!(tell_again(Some(&playing), &paused));
        let still = Told {
            at_ms: 1_060_000,
            ..paused
        };
        assert!(!tell_again(Some(&paused), &still));
        assert!(tell_again(Some(&paused), &Told { track: 2, ..paused }));
        // a seek while paused
        assert!(tell_again(
            Some(&paused),
            &Told {
                pos_ms: 0,
                ..paused
            }
        ));
    }
}
