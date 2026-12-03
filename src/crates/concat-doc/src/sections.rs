// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat Live contributors

//! Editorial sections that supply both timing comparisons and publishing chapters.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::model::{ItemId, Model, SequenceId, TICK_LIMIT};
use crate::time::{TICKS_PER_SECOND, Tick};

const MAX_TIME: f64 = TICK_LIMIT as f64 / TICKS_PER_SECOND as f64;

const MAX_SECTIONS: usize = 1024;
const MAX_NAME: usize = 120;

/// The position a section follows as a timeline is edited.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SectionAnchor {
    /// An absolute position in timeline seconds.
    Time {
        /// The chosen position.
        at: f64,
    },
    /// A position inside a clip, as far into the clip's current length as possible.
    Clip {
        /// The clip whose movement carries the section.
        clip_id: String,
        /// The distance from the front of the clip in timeline seconds.
        offset: f64,
        /// Where the section remains if that clip is removed.
        fallback: f64,
    },
}

impl SectionAnchor {
    fn is_valid(&self) -> bool {
        let valid_at = |at: f64| (0.0..=2.0 * MAX_TIME).contains(&at);
        match self {
            Self::Time { at } => valid_at(*at),
            Self::Clip {
                clip_id,
                offset,
                fallback,
            } => !clip_id.is_empty() && valid_at(*fallback) && (0.0..=MAX_TIME).contains(offset),
        }
    }

    fn resolve(&self, model: &Model, sequence: SequenceId) -> (f64, bool) {
        match self {
            Self::Time { at } => (*at, true),
            Self::Clip {
                clip_id,
                offset,
                fallback,
            } => {
                let resolved = clip_id
                    .parse::<ItemId>()
                    .ok()
                    .and_then(|id| model.items.get(id))
                    .filter(|item| {
                        model
                            .lanes
                            .get(item.lane)
                            .is_some_and(|lane| lane.sequence == sequence)
                    });
                match resolved {
                    Some(item) => (
                        item.start.display_seconds() + offset.min(item.len.dur().display_seconds()),
                        true,
                    ),
                    None => (*fallback, false),
                }
            }
        }
    }
}

/// A named edit section and its optional target duration.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Section {
    /// Stable within this timeline.
    pub id: u32,
    /// A single line for both the timing panel and publishing lists.
    pub name: String,
    /// Position of the first frame of the section.
    pub anchor: SectionAnchor,
    /// Expected duration in seconds.
    pub planned: Option<f64>,
}

impl Section {
    /// Trims names and validates a complete replacement before saving it.
    pub fn normalized(mut sections: Vec<Self>) -> Option<Vec<Self>> {
        if sections.len() > MAX_SECTIONS {
            return None;
        }
        let mut ids = BTreeSet::new();
        for section in &mut sections {
            section.name = section.name.trim().to_owned();
            if !(1..=(i32::MAX as u32)).contains(&section.id)
                || !ids.insert(section.id)
                || section.name.is_empty()
                || section.name.chars().count() > MAX_NAME
                || section.name.chars().any(char::is_control)
                || !section.anchor.is_valid()
                || section
                    .planned
                    .is_some_and(|time| !(0.0..=2.0 * MAX_TIME).contains(&time))
            {
                return None;
            }
        }
        Some(sections)
    }

    /// Retargets legacy clip anchors to the new names minted during import.
    /// A vanished clip retains its saved fallback and remains detached.
    pub fn remap_clip_ids(sections: &mut [Self], mut identify: impl FnMut(&str) -> Option<ItemId>) {
        for section in sections {
            if let SectionAnchor::Clip { clip_id, .. } = &mut section.anchor {
                *clip_id = identify(clip_id)
                    .map_or_else(|| format!("legacy:{clip_id}"), |id| id.to_string());
            }
        }
    }

    pub(crate) fn weight(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.name.len()
            + match &self.anchor {
                SectionAnchor::Time { .. } => 0,
                SectionAnchor::Clip { clip_id, .. } => clip_id.len(),
            }
    }
}

/// Current interval of a named section after applying real clip positions.
pub struct SectionTiming<'a> {
    /// The saved title, plan and anchor.
    pub section: &'a Section,
    /// Current beginning in seconds.
    pub start: f64,
    /// Current end at the following section or at the end of the edit.
    pub end: f64,
    /// True if the original anchor is still present.
    pub attached: bool,
}

impl SectionTiming<'_> {
    /// Current duration on the edit.
    pub fn duration(&self) -> f64 {
        self.end - self.start
    }
}

impl<'a> SectionTiming<'a> {
    /// Resolves section anchors in timeline order on each update.
    pub fn on_timeline(sections: &'a [Section], model: &Model, sequence: SequenceId) -> Vec<Self> {
        let length = model.end_of(sequence).max(Tick::ZERO).display_seconds();
        let mut rows = sections
            .iter()
            .filter(|section| section.anchor.is_valid())
            .map(|section| {
                let (start, attached) = section.anchor.resolve(model, sequence);
                Self {
                    section,
                    start: start.clamp(0.0, length),
                    end: length,
                    attached,
                }
            })
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| {
            left.start
                .total_cmp(&right.start)
                .then_with(|| left.section.id.cmp(&right.section.id))
        });
        for index in 1..rows.len() {
            rows[index - 1].end = rows[index].start;
        }
        rows
    }
}

/// Why the current timeline cannot be represented as a publishing list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChapterError {
    /// A list cannot be made with no named sections.
    Empty,
    /// There is no chapter covering the beginning of the edit.
    MissingBeginning,
    /// A clip-linked marker lost its clip.
    MissingAnchor,
    /// Starts must identify different seconds and leave footage to play.
    AmbiguousTime,
}

/// Returns exactly the current chapter starts and titles with whole-second timestamps.
pub fn publication_chapters<'a>(
    rows: &[SectionTiming<'a>],
) -> Result<Vec<(u64, &'a str)>, ChapterError> {
    let first = rows.first().ok_or(ChapterError::Empty)?;
    if first.start.floor() != 0.0 {
        return Err(ChapterError::MissingBeginning);
    }
    let mut chapters = Vec::with_capacity(rows.len());
    for row in rows {
        if !row.attached {
            return Err(ChapterError::MissingAnchor);
        }
        let time = row.start.floor() as u64;
        if row.end <= row.start
            || chapters
                .last()
                .is_some_and(|(previous, _)| *previous >= time)
        {
            return Err(ChapterError::AmbiguousTime);
        }
        chapters.push((time, row.section.name.as_str()));
    }
    Ok(chapters)
}
