// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat Live contributors

//! Caption translations retain the clip identity and the original words
//! the translator worked from. Times always come from the live timeline.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    model::{Content, Item, ItemId, LaneId, Model, TICK_LIMIT},
    srt::{self, Cue},
    time::{TICKS_PER_SECOND, Tick},
};
use serde::{Deserialize, Serialize};

/// Text versions for this timeline keyed by language tag and stable clip ID.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct CaptionTranslations(BTreeMap<String, BTreeMap<String, Translation>>);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Translation {
    source: String,
    text: String,
}

/// The translation status for the active caption lane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// The cue has a translation of its current original.
    pub ready: usize,
    /// The clip has never had a version in this language.
    pub missing: usize,
    /// The original has changed since the translation was entered.
    pub stale: usize,
}

/// The two times that identify a cue in a SubRip file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Span {
    /// First millisecond on the source timeline.
    pub start_ms: u64,
    /// End time from the beginning of the source timeline.
    pub end_ms: u64,
}

/// A subtitle version could not be imported or exported yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A language tag does not match the format used for caption versions.
    InvalidLanguage,
    /// The requested language has no saved version on this timeline.
    MissingLanguage(String),
    /// There are no text clips on the chosen lane.
    EmptyTrack,
    /// The file or the edit contains no translated cues.
    EmptyImport,
    /// The file does not follow SubRip syntax.
    InvalidSrt {
        /// One-based line number.
        line: usize,
        /// Parser diagnostic for the log.
        reason: String,
    },
    /// A cue is outside the timeline's valid time range.
    InvalidTimes,
    /// More than one original cue uses these two times.
    AmbiguousSource(Span),
    /// The translated file supplies more than one cue for these times.
    RepeatedCue(Span),
    /// None of the original cues on the chosen track uses these times.
    UnmatchedCue(Span),
    /// A caption no longer exists on the chosen track.
    UnknownClip(String),
    /// The named clip has no translated words in the submission.
    EmptyTranslation(String),
    /// The submission names the same clip more than once.
    RepeatedClip(String),
    /// The translation has cues that still need an update.
    Incomplete(Coverage),
}

impl CaptionTranslations {
    /// Whether the timeline has no recorded translations.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Keeps only captions included in a captured montage fragment.
    pub(crate) fn retain_clips(&mut self, ids: &BTreeSet<&str>) {
        self.0.retain(|_, entries| {
            entries.retain(|id, _| ids.contains(id.as_str()));
            !entries.is_empty()
        });
    }

    pub(crate) fn merge(&mut self, other: Self) {
        for (language, translations) in other.0 {
            self.0.entry(language).or_default().extend(translations);
        }
    }

    /// Retargets all saved translations to the new names minted during import.
    pub fn remap_clip_ids(&mut self, mut identify: impl FnMut(&str) -> Option<ItemId>) {
        for entries in self.0.values_mut() {
            *entries = std::mem::take(entries)
                .into_iter()
                .map(|(id, translation)| {
                    let mapped =
                        identify(&id).map_or_else(|| format!("legacy:{id}"), |id| id.to_string());
                    (mapped, translation)
                })
                .collect();
        }
    }

    pub(crate) fn weight(&self) -> usize {
        self.0
            .iter()
            .map(|(language, entries)| {
                language.len()
                    + entries
                        .iter()
                        .map(|(id, translation)| {
                            std::mem::size_of::<Translation>()
                                + id.len()
                                + translation.source.len()
                                + translation.text.len()
                        })
                        .sum::<usize>()
            })
            .sum()
    }

    /// Applies only the named IDs. Each update records the current
    /// original so later source edits can be reviewed before export.
    pub fn set_texts(
        &mut self,
        model: &Model,
        lane: LaneId,
        language: &str,
        texts: Vec<(ItemId, String)>,
    ) -> Result<(), Error> {
        let language = language_code(language)?;
        if texts.is_empty() {
            return Err(Error::EmptyImport);
        }
        let clips: BTreeMap<_, _> = cue_clips(model, lane)
            .map(|(id, _, source)| (id, source))
            .collect();
        if clips.is_empty() {
            return Err(Error::EmptyTrack);
        }
        let mut staged = BTreeMap::new();
        for (id, text) in texts {
            let source = clips
                .get(&id)
                .ok_or_else(|| Error::UnknownClip(id.to_string()))?;
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            let text = text.trim();
            if text.is_empty() {
                return Err(Error::EmptyTranslation(id.to_string()));
            }
            let entry = Translation {
                source: (*source).to_owned(),
                text: text.to_owned(),
            };
            if staged.insert(id.to_string(), entry).is_some() {
                return Err(Error::RepeatedClip(id.to_string()));
            }
        }
        self.0.entry(language).or_default().extend(staged);
        Ok(())
    }

    /// Associates translated cues with the original lane by exact
    /// millisecond boundaries. This is the same timing precision as the
    /// existing original SRT export, including sub-frame clip edges.
    pub fn import_srt(
        &mut self,
        model: &Model,
        lane: LaneId,
        language: &str,
        text: &str,
    ) -> Result<(), Error> {
        let cues = srt::parse(text).map_err(|error| Error::InvalidSrt {
            line: error.line,
            reason: error.reason,
        })?;
        if cues.is_empty() {
            return Err(Error::EmptyImport);
        }
        let mut targets = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for (id, clip, _) in cue_clips(model, lane) {
            let key = span(clip.start, clip.start + clip.len)?;
            if targets.insert(key, id).is_some() {
                ambiguous.insert(key);
            }
        }
        if targets.is_empty() {
            return Err(Error::EmptyTrack);
        }
        let mut seen = BTreeSet::new();
        let mut mapped = Vec::with_capacity(cues.len());
        for cue in cues {
            let key = span(cue.start, cue.end)?;
            if !seen.insert(key) {
                return Err(Error::RepeatedCue(key));
            }
            if ambiguous.contains(&key) {
                return Err(Error::AmbiguousSource(key));
            }
            let id = targets.get(&key).ok_or(Error::UnmatchedCue(key))?;
            mapped.push((*id, cue.text));
        }
        self.set_texts(model, lane, language, mapped)
    }

    /// Which versions address at least one current caption on this lane.
    pub fn languages(&self, model: &Model, lane: LaneId) -> Vec<(&str, Coverage)> {
        let clips: Vec<_> = cue_clips(model, lane).collect();
        self.0
            .iter()
            .filter_map(|(language, entries)| {
                let presence = coverage(clips.iter().copied(), entries);
                (presence.ready + presence.stale > 0).then_some((language.as_str(), presence))
            })
            .collect()
    }

    /// None uses the normal original-language SubRip export. A translated
    /// export is complete only when every original cue has current words.
    pub fn export(
        &self,
        model: &Model,
        lane: LaneId,
        language: Option<&str>,
    ) -> Result<Vec<Cue>, Error> {
        let clips: Vec<_> = cue_clips(model, lane).collect();
        if clips.is_empty() {
            return Err(Error::EmptyTrack);
        }
        let Some(language) = language else {
            return Ok(clips
                .into_iter()
                .map(|(_, clip, source)| Cue {
                    start: clip.start,
                    end: clip.start + clip.len,
                    text: source.to_owned(),
                })
                .collect());
        };
        let language = language_code(language)?;
        let entries = self
            .0
            .get(&language)
            .ok_or_else(|| Error::MissingLanguage(language.clone()))?;
        let status = coverage(clips.iter().copied(), entries);
        if status.missing + status.stale > 0 {
            return Err(Error::Incomplete(status));
        }
        Ok(clips
            .into_iter()
            .map(|(id, clip, _)| Cue {
                start: clip.start,
                end: clip.start + clip.len,
                text: entries[&id.to_string()].text.clone(),
            })
            .collect())
    }
}

fn cue_clips(model: &Model, lane: LaneId) -> impl Iterator<Item = (ItemId, &Item, &str)> {
    model
        .items
        .index()
        .on_lane(lane)
        .filter_map(move |(id, _, _)| {
            let item = model.items.get(id)?.as_ref();
            match &item.content {
                Content::Title(title) => Some((id, item, title.content.as_str())),
                _ => None,
            }
        })
}

fn coverage<'a>(
    clips: impl Iterator<Item = (ItemId, &'a Item, &'a str)>,
    entries: &BTreeMap<String, Translation>,
) -> Coverage {
    let mut result = Coverage::default();
    for (id, _, source) in clips {
        match entries.get(&id.to_string()) {
            Some(entry) if entry.source == source && !entry.text.trim().is_empty() => {
                result.ready += 1
            }
            Some(_) => result.stale += 1,
            None => result.missing += 1,
        }
    }
    result
}

fn span(start: Tick, end: Tick) -> Result<Span, Error> {
    if !(0..=TICK_LIMIT).contains(&start.get()) || !(start.get()..=TICK_LIMIT).contains(&end.get())
    {
        return Err(Error::InvalidTimes);
    }
    let per_ms = TICKS_PER_SECOND / 1_000;
    let ms = |time: Tick| ((time.get() + per_ms / 2) / per_ms) as u64;
    Ok(Span {
        start_ms: ms(start),
        end_ms: ms(end),
    })
}

/// Common language tags such as ru, en-GB, zh-Hant and es-419.
pub fn language_code(value: &str) -> Result<String, Error> {
    let mut parts = value.trim().split('-');
    let alpha = |value: &str| value.bytes().all(|byte| byte.is_ascii_alphabetic());
    let primary = parts.next().unwrap_or_default();
    if !(2..=3).contains(&primary.len()) || !alpha(primary) {
        return Err(Error::InvalidLanguage);
    }
    let mut normalized = primary.to_ascii_lowercase();
    let mut script = false;
    let mut region = false;
    let mut variants = BTreeSet::new();
    for part in parts {
        let fixed = if alpha(part) && part.len() == 4 && !script && !region && variants.is_empty() {
            script = true;
            let mut fixed = part.to_ascii_lowercase();
            fixed[0..1].make_ascii_uppercase();
            fixed
        } else if ((alpha(part) && part.len() == 2)
            || (part.len() == 3 && part.bytes().all(|byte| byte.is_ascii_digit())))
            && !region
            && variants.is_empty()
        {
            region = true;
            part.to_ascii_uppercase()
        } else if ((5..=8).contains(&part.len())
            || part.len() == 4 && part.as_bytes()[0].is_ascii_digit())
            && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            let fixed = part.to_ascii_lowercase();
            if !variants.insert(fixed.clone()) {
                return Err(Error::InvalidLanguage);
            }
            fixed
        } else {
            return Err(Error::InvalidLanguage);
        };
        normalized.push('-');
        normalized.push_str(&fixed);
    }
    Ok(normalized)
}
