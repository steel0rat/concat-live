// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! SubRip (`.srt`) subtitles: read into cues, written from them, and the
//! cues a lane of title clips makes.

use crate::time::{TICKS_PER_SECOND, Tick};

const TICKS_PER_MS: i64 = TICKS_PER_SECOND / 1_000;

/// One subtitle: when it shows, when it goes, and its words. A cue's text
/// may run over several lines.
#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    /// Ticks from the start.
    pub start: Tick,
    /// Ticks from the start; never before `start`.
    pub end: Tick,
    /// The words, a line break between lines.
    pub text: String,
}

/// Why a file could not be read as SubRip, and the line it stopped on,
/// counted from 1.
#[derive(Clone, Debug, PartialEq)]
pub struct SrtError {
    /// The line, counted from 1.
    pub line: usize,
    /// What was wrong with it.
    pub reason: String,
}

/// Reads SubRip text. A byte-order mark, CRLF or CR line ends, a missing
/// blank line at the end, a missing cue number and a dot for the comma
/// before the milliseconds are all taken.
pub fn parse(text: &str) -> Result<Vec<Cue>, SrtError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(at, line)| (at + 1, line))
        .peekable();
    let mut cues = Vec::new();
    loop {
        while lines.next_if(|(_, line)| line.trim().is_empty()).is_some() {}
        let Some((at, first)) = lines.next() else {
            break;
        };
        // The cue's number is optional; its times are not.
        let (at, timing) = if first.contains("-->") {
            (at, first)
        } else if first.trim().parse::<u64>().is_ok() {
            match lines.next_if(|(_, line)| !line.trim().is_empty()) {
                Some(next) => next,
                None => return Err(error(at, "a cue number with no times after it")),
            }
        } else {
            return Err(error(at, "expected a cue number or its times"));
        };
        let (start, end) = times(timing)
            .ok_or_else(|| error(at, "expected times as 00:00:00,000 --> 00:00:00,000"))?;
        if end < start {
            return Err(error(at, "the cue ends before it starts"));
        }
        let mut words = Vec::new();
        while let Some((_, line)) = lines.next_if(|(_, line)| !line.trim().is_empty()) {
            words.push(line.trim_end());
        }
        cues.push(Cue {
            start,
            end,
            text: words.join("\n"),
        });
    }
    Ok(cues)
}

fn error(line: usize, reason: &str) -> SrtError {
    SrtError {
        line,
        reason: reason.to_owned(),
    }
}

/// A timing line's start and end, in seconds. Anything after the end time
/// - the position some writers add - is ignored.
fn times(line: &str) -> Option<(Tick, Tick)> {
    let (start, rest) = line.split_once("-->")?;
    let end = rest.split_whitespace().next()?;
    Some((timestamp(start.trim())?, timestamp(end)?))
}

/// `HH:MM:SS,mmm`, or with a dot, as seconds. Hours may run past two
/// digits; minutes and seconds stay under 60.
fn timestamp(text: &str) -> Option<Tick> {
    let number = |part: &str| {
        (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse::<u64>().ok())
            .flatten()
    };
    let (clock, fraction) = text.split_once([',', '.'])?;
    let mut parts = clock.split(':');
    let (hours, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || fraction.len() > 3 {
        return None;
    }
    let (hours, minutes, seconds) = (number(hours)?, number(minutes)?, number(seconds)?);
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    // ",5" is half a second, as ".5" would be.
    let millis = number(fraction)? * 10u64.pow(3 - fraction.len() as u32);
    let total = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes * 60_000 + seconds * 1_000 + millis)?;
    Some(Tick::new(
        i64::try_from(total).ok()?.checked_mul(TICKS_PER_MS)?,
    ))
}

/// Writes cues as SubRip, numbered from 1. A blank line inside a cue's
/// text would end the cue, so blank lines are left out.
pub fn write(cues: &[Cue]) -> String {
    let mut out = String::new();
    for (index, cue) in cues.iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n",
            index + 1,
            stamp(cue.start),
            stamp(cue.end)
        ));
        for line in cue.text.lines().map(str::trim_end) {
            if !line.is_empty() {
                out.push_str(line);
                out.push('\n');
            }
        }
        out.push('\n');
    }
    out
}

/// Seconds as `HH:MM:SS,mmm`, to the nearest millisecond; below zero is
/// zero.
fn stamp(time: Tick) -> String {
    let millis = time.get().max(0).saturating_add(TICKS_PER_MS / 2) / TICKS_PER_MS;
    format!(
        "{:02}:{:02}:{:02},{:03}",
        millis / 3_600_000,
        millis / 60_000 % 60,
        millis / 1_000 % 60,
        millis % 1_000
    )
}
