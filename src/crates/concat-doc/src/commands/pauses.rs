// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat Live contributors

//! Remove approved pauses without moving neighbouring clips.

use std::collections::BTreeMap;

use crate::id::TypedId;
use crate::model::{
    Content, Item, ItemId, LinkKind, MaskSource, MediaKind, Model, SequenceId, Take, tick_in_range,
};
use crate::time::{Tick, TickDur};

use super::{CommandError, Ed, MIN_LEN};

/// One confirmed interval strictly inside an audio or video clip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ClipPause {
    /// The clip as it was reviewed.
    pub item: ItemId,
    /// Where the pause starts on the timeline.
    pub start: Tick,
    /// Where the pause ends on the timeline.
    pub end: Tick,
}

type Windows = BTreeMap<ItemId, Vec<(Tick, Tick)>>;

fn refused(reason: &str) -> CommandError {
    CommandError::Refused(reason.to_owned())
}

/// Validates the complete proposed edit against the current sequence.
pub fn validate_clip_pauses(
    doc: &Model,
    sequence: SequenceId,
    cuts: &[ClipPause],
    scope_end: Option<Tick>,
) -> Result<(), CommandError> {
    windows(doc, sequence, cuts, scope_end).map(|_| ())
}

fn windows(
    doc: &Model,
    sequence: SequenceId,
    cuts: &[ClipPause],
    scope_end: Option<Tick>,
) -> Result<Windows, CommandError> {
    if doc.view.showing != Some(sequence) || !doc.sequences.contains(sequence) {
        return Err(refused(
            "The active timeline changed before the pause cuts could be applied.",
        ));
    }
    if scope_end.is_some_and(|end| !tick_in_range(end)) {
        return Err(refused("The Out point is outside the timeline."));
    }
    let mut windows = Windows::new();
    for cut in cuts {
        if !tick_in_range(cut.start) || !tick_in_range(cut.end) {
            return Err(refused("A pause cut is outside the timeline."));
        }
        windows
            .entry(cut.item)
            .or_default()
            .push((cut.start, cut.end));
    }
    for intervals in windows.values_mut() {
        intervals.sort_unstable();
    }
    for (&id, intervals) in &windows {
        let item = doc
            .items
            .get(id)
            .filter(|item| {
                doc.lanes
                    .get(item.lane)
                    .is_some_and(|lane| lane.sequence == sequence)
            })
            .ok_or_else(|| refused("A clip for the pause cuts is no longer on this timeline."))?;
        let Content::Media(cut) = &item.content else {
            return Err(refused("Pause cuts need an audio or video clip."));
        };
        let kind = doc.media.get(cut.media).map(|media| &media.kind);
        if !matches!(kind, Some(MediaKind::Video | MediaKind::Audio)) {
            return Err(refused("Pause cuts need an audio or video clip."));
        }

        let motion = &item.picture.motion;
        let keyed_mask = |mask: &crate::model::Mask| {
            [
                &mask.x,
                &mask.y,
                &mask.scale,
                &mask.rotation,
                &mask.feather,
                &mask.expand,
                &mask.opacity,
            ]
            .iter()
            .any(|number| !number.keys.is_empty())
                || match &mask.source {
                    MaskSource::Shape {
                        width,
                        height,
                        roundness,
                        ..
                    } => [width, height, roundness]
                        .iter()
                        .any(|number| !number.keys.is_empty()),
                    MaskSource::Unknown(_) => true,
                }
        };
        if motion.enter.is_some()
            || motion.exit.is_some()
            || motion.repeat.is_some()
            || item
                .masks
                .iter()
                .any(|entry| entry.known().is_none_or(keyed_mask))
        {
            return Err(refused(
                "Pause cuts would restart a clip animation or animated mask.",
            ));
        }

        let end = item.start + item.len;
        let cut_until = scope_end.map_or(end, |point| point.min(end));
        if cut_until < end && end - cut_until <= MIN_LEN.dur() {
            return Err(refused(
                "The Out point is too close to the clip end to keep its tail.",
            ));
        }
        if cut_until < end && cut_until > end - item.sound.fade_out {
            return Err(refused("The Out point is inside a clip fade."));
        }
        let mut previous = item.start;
        for &(start, stop) in intervals {
            if start - previous <= MIN_LEN.dur()
                || stop - start <= MIN_LEN.dur()
                || cut_until - stop <= MIN_LEN.dur()
            {
                return Err(refused(
                    "Pause cuts must be separated and leave room between the cut and each clip edge.",
                ));
            }
            if start < item.start + item.sound.fade_in || stop > end - item.sound.fade_out {
                return Err(refused("A pause cut would overlap a clip fade."));
            }
            previous = stop;
        }
        if cut.take != Take::Sound && kind == Some(&MediaKind::Video) {
            check_transitions(doc, sequence, id, item, intervals[0].0, cut_until)?;
        }

        let paired = |other: ItemId| {
            windows.get(&other).is_some_and(|cuts| cuts == intervals)
                && doc
                    .items
                    .get(other)
                    .is_some_and(|other| other.start == item.start && other.len == item.len)
        };
        if item
            .link
            .as_ref()
            .is_some_and(|link| link.kind != LinkKind::SoundOf || !paired(link.to))
            || !doc.items.index().tied_to(id).all(paired)
        {
            return Err(refused(
                "Cut aligned detached audio and its picture together at the same times.",
            ));
        }
    }
    Ok(windows)
}

fn check_transitions(
    doc: &Model,
    sequence: SequenceId,
    id: ItemId,
    item: &Item,
    first: Tick,
    until: Tick,
) -> Result<(), CommandError> {
    let Some(lane) = doc.lanes.get(item.lane).filter(|lane| lane.visible) else {
        return Ok(());
    };
    let frame = doc
        .sequences
        .get(sequence)
        .and_then(|row| row.frame.rate.frame_len());
    let Some(frame) = frame else { return Ok(()) };
    let half_frame = TickDur::new(frame.get() / 2);
    let end = item.start + item.len;
    let adjacent =
        |left: Tick, right: Tick| (left - right).get().unsigned_abs() < half_frame.get() as u64;
    let incoming = item.cut_in.as_ref().is_some_and(|cut| {
        doc.items
            .index()
            .on_lane(item.lane)
            .any(|(other, _, stop)| {
                other != id
                    && adjacent(stop, item.start)
                    && doc.items.get(other).is_some_and(|other| {
                        let length = cut.len.min(item.len).min(other.len);
                        visible_picture(doc, other)
                            && length >= frame
                            && first - item.start < length.dur()
                    })
            })
    });
    let outgoing = doc
        .items
        .index()
        .on_lane(item.lane)
        .any(|(other, start, _)| {
            other != id
                && adjacent(start, end)
                && doc.items.get(other).is_some_and(|other| {
                    visible_picture(doc, other)
                        && other.cut_in.as_ref().is_some_and(|cut| {
                            let length = cut.len.min(item.len).min(other.len);
                            length >= frame && end - until < length.dur()
                        })
                })
        });
    let placed = doc.lanes.index().of(sequence).any(|(upper, _)| {
        doc.lanes
            .get(upper)
            .is_some_and(|upper| upper.visible && upper.order > lane.order)
            && !doc
                .items
                .index()
                .transitions_overlapping(upper, first - half_frame, until + half_frame)
                .is_empty()
    });
    if incoming || outgoing || placed {
        return Err(refused("A pause cut would change a transition."));
    }
    Ok(())
}

pub(super) fn visible_picture(doc: &Model, item: &Item) -> bool {
    match &item.content {
        Content::Media(cut) => {
            cut.take != Take::Sound
                && doc
                    .media
                    .get(cut.media)
                    .is_some_and(|media| matches!(media.kind, MediaKind::Video | MediaKind::Image))
        }
        Content::Title(_) | Content::Shape(_) | Content::Nest(_) => true,
        _ => false,
    }
}

impl Ed<'_> {
    pub(crate) fn trim_clip_pauses(
        &mut self,
        sequence: SequenceId,
        cuts: &[ClipPause],
        scope_end: Option<Tick>,
    ) -> Result<(), CommandError> {
        let windows = windows(self.d, sequence, cuts, scope_end)?;
        let mut pieces = BTreeMap::new();
        let mut links = BTreeMap::new();
        for (&id, intervals) in &windows {
            let clip = self.item(id)?;
            let end = clip.start + clip.len;
            if let Some(link) = &clip.link {
                links.insert(id, link.to);
            }
            let outside = scope_end
                .filter(|out| *out < end)
                .map(|out| self.pause_split(id, out))
                .transpose()?;
            let mut tails = Vec::with_capacity(intervals.len());
            // Work back to front so every split still uses original positions.
            for &(start, end) in intervals.iter().rev() {
                tails.push(self.pause_split(id, end)?);
                let pause = self.pause_split(id, start)?;
                self.d.items.remove(pause)?;
            }
            tails.reverse();
            let mut removed = TickDur::ZERO;
            for (&(start, end), &tail) in intervals.iter().zip(&tails) {
                removed = removed + (end - start);
                self.update(tail, |item| item.start = end - removed)?;
            }
            pieces.insert(
                id,
                std::iter::once(id)
                    .chain(tails)
                    .chain(outside)
                    .collect::<Vec<_>>(),
            );
        }
        for (sound, picture) in links {
            // Aligned pairs were validated together, so each surviving sound
            // segment has the corresponding picture segment.
            for (&sound, &picture) in pieces[&sound].iter().zip(&pieces[&picture]).skip(1) {
                self.update(sound, |item| {
                    if let Some(link) = &mut item.link {
                        link.to = picture;
                    }
                })?;
            }
        }
        self.out.created = pieces
            .values()
            .next_back()
            .and_then(|ids| ids.get(1))
            .map(|id| id.any());
        Ok(())
    }

    fn pause_split(&mut self, id: ItemId, at: Tick) -> Result<ItemId, CommandError> {
        self.split_one(id, at, MIN_LEN.dur())?
            .ok_or_else(|| refused("A clip could not be split at the proposed pause boundary."))
    }
}
