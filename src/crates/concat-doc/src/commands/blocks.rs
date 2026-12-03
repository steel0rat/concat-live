// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat Live contributors

//! A portable fragment of a project, placed in one document transaction.

use std::collections::{BTreeMap, BTreeSet};

use crate::file;
use crate::id::TypedId;
use crate::model::ids::known;
use crate::model::{
    Background, Content, Entry, Item, ItemId, LaneId, MediaId, MediaKind, Model, SequenceId, Take,
    tick_in_range,
};
use crate::time::{Tick, TickDur};
use crate::{Document, Origin, Revision};

use super::place::Stack;
use super::{CommandError, Ed};

/// Why an unselected clip must be included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// A picture and the sound detached from it.
    DetachedAudio,
    /// Two clips participating in the same cut or transition layer.
    Transition,
}

/// A related clip displayed in the capture preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequiredClip {
    /// The clip to include.
    pub id: ItemId,
    /// The missing clip's display name.
    pub name: String,
    /// The selection that depends on the missing clip.
    pub linked_to: String,
    /// The relationship that would be lost.
    pub link: Link,
}

/// Why the requested block could not be saved or placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A block requires a selection.
    EmptySelection,
    /// A selected clip is missing from the timeline.
    MissingClip(String),
    /// A selected clip's lane is missing.
    MissingTrack(String),
    /// A selected clip needs a missing media item.
    MissingMedia(String),
    /// A transition would lose a side of its cut.
    MissingTransitionSource(String),
    /// The selection needs more clips.
    RequiredClips(Vec<RequiredClip>),
    /// The block's clip positions are outside the timeline.
    InvalidTime,
    /// The snapshot is not a complete native block.
    InvalidDocument,
    /// A different font already uses this family.
    FontConflict(String),
    /// A file at the same path uses different settings.
    MediaConflict(String),
}

/// The selected native records with their own tracks, media and fonts.
#[derive(Clone, Debug)]
pub struct Block {
    document: Document<Model>,
    main: SequenceId,
}

impl PartialEq for Block {
    fn eq(&self, other: &Self) -> bool {
        self.main == other.main && self.document.same_content(&other.document)
    }
}

impl Block {
    /// Captures the selected items from the sequence showing.
    pub fn capture(source: &Document<Model>, selected: &[ItemId]) -> Result<Self, Error> {
        if selected.is_empty() {
            return Err(Error::EmptySelection);
        }
        let main = source.view.showing.ok_or(Error::InvalidDocument)?;
        let selection: BTreeSet<ItemId> = selected.iter().copied().collect();
        let primary = source.sequences.get(main).ok_or(Error::InvalidDocument)?;
        verify_links(source, main, &selection)?;

        let start = selection
            .iter()
            .filter_map(|id| source.items.get(*id))
            .map(|item| item.start)
            .min()
            .ok_or(Error::EmptySelection)?;
        if start < Tick::ZERO {
            return Err(Error::InvalidTime);
        }

        let mut sequence_ids = BTreeSet::from([main]);
        let mut item_ids = selection.clone();
        let mut pending = selected.to_vec();
        while let Some(id) = pending.pop() {
            let item = source
                .items
                .get(id)
                .ok_or_else(|| Error::MissingClip(id.to_string()))?;
            if let Some(nested) = item.nests().filter(|seq| sequence_ids.insert(*seq)) {
                for (lane, _) in source.lanes.index().of(nested) {
                    let child = source.items.index().on_lane(lane).map(|(id, _, _)| id);
                    pending.extend(child.filter(|id| item_ids.insert(*id)));
                }
            }
        }

        let mut captured = Model::default();
        captured.view.showing = Some(main);
        captured.view.tabs = vec![main];
        let ground = source
            .lanes
            .index()
            .of(main)
            .find(|(lane, _)| {
                source.items.index().on_lane(*lane).any(|(id, _, _)| {
                    source
                        .items
                        .get(id)
                        .is_some_and(|item| media_picture(source, item))
                })
            })
            .map(|(id, _)| id);
        let mut media = BTreeSet::new();
        let mut families = BTreeSet::new();
        let mut lanes = BTreeSet::new();
        let mut titles = Vec::new();
        for id in item_ids {
            let mut item = source
                .items
                .get(id)
                .ok_or_else(|| Error::MissingClip(id.to_string()))?
                .as_ref()
                .clone();
            let lane = source
                .lanes
                .get(item.lane)
                .ok_or_else(|| Error::MissingTrack(item.lane.to_string()))?;
            if lane.sequence == main {
                if !tick_in_range(item.start + item.len) {
                    return Err(Error::InvalidTime);
                }
                item.start = Tick::ZERO + (item.start - start);
                if Some(item.lane) == ground
                    && item.picture.background.is_none()
                    && primary.background != Background::None
                    && media_picture(source, &item)
                {
                    item.picture.background = Some(primary.background.clone());
                }
            }
            if let Content::Title(title) = &item.content {
                titles.push(title.font_family.clone());
            }
            media.extend(item.media());
            lanes.insert(item.lane);
            captured
                .items
                .insert(id, item)
                .map_err(|_| Error::InvalidDocument)?;
        }
        families.extend(titles.iter().map(|name| font_family(name)));
        for sequence in sequence_ids {
            let mut row = source
                .sequences
                .get(sequence)
                .ok_or(Error::InvalidDocument)?
                .as_ref()
                .clone();
            if sequence == main {
                let names: Vec<_> = selection.iter().map(ToString::to_string).collect();
                row.caption_translations
                    .retain_clips(&names.iter().map(String::as_str).collect());
                row.sections.clear();
                row.background = Background::None;
                row.markers.clear();
                row.residual = Default::default();
            } else {
                lanes.extend(source.lanes.index().of(sequence).map(|(lane, _)| lane));
                media.extend(row.background.media());
            }
            captured
                .sequences
                .insert(sequence, row)
                .map_err(|_| Error::InvalidDocument)?;
        }
        for lane in lanes {
            let row = source
                .lanes
                .get(lane)
                .ok_or_else(|| Error::MissingTrack(lane.to_string()))?;
            if let Some(look) = &row.captions {
                families.insert(font_family(&look.title.font_family));
            }
            captured
                .lanes
                .insert(lane, row.clone())
                .map_err(|_| Error::InvalidDocument)?;
        }
        for id in media {
            let row = source
                .media
                .get(id)
                .ok_or_else(|| Error::MissingMedia(id.to_string()))?;
            captured
                .media
                .insert(id, row.clone())
                .map_err(|_| Error::InvalidDocument)?;
        }
        captured.fonts = source
            .fonts
            .iter()
            .filter(|font| families.contains(font_family(&font.family)))
            .cloned()
            .collect();
        let document = Document::load(captured, source.mint().clone(), Revision::default())
            .map_err(|_| Error::InvalidDocument)?;
        Ok(Self { document, main })
    }

    /// Converts the fragment of an imported older project into a block.
    pub fn from_project(document: &Document<Model>) -> Result<Self, Error> {
        let main = document.view.showing.ok_or(Error::InvalidDocument)?;
        let selected = document
            .lanes
            .index()
            .of(main)
            .flat_map(|(id, _)| document.items.index().on_lane(id).map(|(id, _, _)| id))
            .collect::<Vec<_>>();
        Self::capture(document, &selected)
    }

    /// Reads the complete native document from the manifest of a block.
    pub fn from_document(value: &serde_json::Value) -> Result<Self, Error> {
        let bytes = serde_json::to_vec(value).map_err(|_| Error::InvalidDocument)?;
        let opened = file::read(&bytes).map_err(|_| Error::InvalidDocument)?;
        if !opened.notes.is_empty() || !opened.document.held.is_empty() {
            return Err(Error::InvalidDocument);
        }
        let block = Self::from_project(&opened.document)?;
        if !block.document.same_content(&opened.document) {
            return Err(Error::InvalidDocument);
        }
        Ok(block)
    }

    /// The self-contained snapshot as a native document.
    pub fn document(&self) -> serde_json::Value {
        serde_json::from_str(&file::write(&self.document)).expect("the native document is JSON")
    }

    /// The fragment's sequences, assets and fonts.
    pub fn model(&self) -> &Model {
        self.document.tables()
    }

    /// Files that should be packaged with the block.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.document
            .media
            .values()
            .map(|file| file.path.as_str())
            .chain(self.document.fonts.iter().map(|font| font.path.as_str()))
    }

    /// Replace local asset paths after preparing a complete private copy.
    pub fn map_files<E: From<Error>>(
        &mut self,
        mut map: impl FnMut(&mut String) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut draft = self.document.begin("Rebase block files", Origin(0));
        for (id, file) in self.document.media.iter() {
            let mut path = file.path.clone();
            map(&mut path)?;
            draft
                .media
                .update(id, |file| file.path = path)
                .map_err(|_| Error::InvalidDocument)?;
        }
        for font in &mut draft.fonts {
            map(&mut font.path)?;
        }
        self.document = draft
            .commit()
            .map_err(|_| Error::InvalidDocument)?
            .into_document();
        Ok(())
    }

    /// Effect, filter and transition packages the fragment needs.
    pub fn effects(&self) -> BTreeSet<&str> {
        self.document
            .items
            .iter()
            .flat_map(|(_, item)| {
                let transition = match &item.content {
                    Content::Transition(effect) => Some(effect),
                    _ => None,
                };
                known(&item.effects)
                    .chain(known(&item.filters))
                    .chain(transition)
                    .chain(item.cut_in.iter().map(|cut| &cut.effect))
                    .map(|effect| effect.package.as_str())
            })
            .collect()
    }

    /// How many clips land on the destination timeline.
    pub fn clip_count(&self) -> usize {
        self.document
            .lanes
            .index()
            .of(self.main)
            .map(|(lane, _)| self.document.items.index().on_lane(lane).count())
            .sum()
    }

    /// The duration of the selected fragment in seconds.
    pub fn span(&self) -> f64 {
        self.document.end_of(self.main).display_seconds()
    }

    /// Whether this fragment fits in the document's time range at this start.
    pub fn fits_at(&self, start: Tick) -> bool {
        start >= Tick::ZERO
            && start
                .checked_add(self.document.end_of(self.main) - Tick::ZERO)
                .is_some_and(tick_in_range)
    }
}

impl Ed<'_> {
    pub(crate) fn insert_block(&mut self, block: &Block, start: Tick) -> Result<(), CommandError> {
        let at = self.showing()?;
        let source = &block.document;
        if !block.fits_at(start) {
            return Err(block_error(Error::InvalidTime));
        }

        for font in &source.fonts {
            let family = font_family(&font.family);
            let mut held = self
                .d
                .fonts
                .iter()
                .filter(|held| font_family(&held.family) == family);
            if held.clone().any(|held| {
                !source
                    .fonts
                    .iter()
                    .any(|other| font_family(&other.family) == family && other.path == held.path)
            }) {
                return Err(block_error(Error::FontConflict(font.family.clone())));
            }
            if !held.any(|held| held.path == font.path) {
                self.d.fonts.push(font.clone());
            }
        }

        let mut media = BTreeMap::new();
        for (id, file) in source.media.iter() {
            let matched = self
                .d
                .media
                .iter()
                .find(|(_, other)| other.path == file.path)
                .map(|(id, other)| (id, other.clone()));
            let target = match matched {
                Some((existing, held)) if held == *file => existing,
                Some(_) => return Err(block_error(Error::MediaConflict(file.path.clone()))),
                None => {
                    let id = self.mint::<MediaId>()?;
                    self.d.media.insert(id, file.clone())?;
                    id
                }
            };
            media.insert(id, target);
        }

        let mut sequences = BTreeMap::from([(block.main, at)]);
        for id in source.sequences.ids().filter(|id| *id != block.main) {
            sequences.insert(id, self.mint::<SequenceId>()?);
        }
        let mut items = BTreeMap::new();
        for id in source.items.ids() {
            items.insert(id, self.mint::<ItemId>()?);
        }
        let mut lanes = BTreeMap::new();
        for (id, _) in source.sequences.iter() {
            let target = sequences[&id];
            for (lane, _) in source.lanes.index().of(id) {
                let held = source
                    .lanes
                    .get(lane)
                    .ok_or_else(|| block_error(Error::InvalidDocument))?;
                let placed = if id == block.main {
                    let fresh = self.new_lane(at, Stack::Top)?;
                    self.d.lanes.update(fresh, |row| {
                        row.visible = held.visible;
                        row.muted = held.muted;
                        row.captions.clone_from(&held.captions);
                        row.residual.clone_from(&held.residual);
                    })?;
                    fresh
                } else {
                    let mut row = held.as_ref().clone();
                    row.sequence = target;
                    let fresh = self.mint::<LaneId>()?;
                    self.d.lanes.insert(fresh, row)?;
                    fresh
                };
                lanes.insert(lane, placed);
            }
        }

        let identify = |id: &str| {
            id.parse()
                .ok()
                .and_then(|id: ItemId| items.get(&id).copied())
        };
        for (id, row) in source.sequences.iter() {
            let mut translations = row.caption_translations.clone();
            translations.remap_clip_ids(identify);
            if id == block.main {
                self.d.sequences.update(at, |destination| {
                    destination.caption_translations.merge(translations)
                })?;
                continue;
            }
            let mut nested = row.as_ref().clone();
            nested.caption_translations = translations;
            crate::sections::Section::remap_clip_ids(&mut nested.sections, identify);
            nested.markers.retain(|entry| entry.known().is_some());
            for marker in nested.markers.iter_mut().filter_map(Entry::known_mut) {
                marker.id = self.mint()?;
                marker.residual.derived = None;
            }
            if let Background::Image(old) = &mut nested.background {
                *old = media[old];
            }
            nested.residual.derived = None;
            self.d.sequences.insert(sequences[&id], nested)?;
        }

        let mut placed = Vec::new();
        for (id, item) in source.items.iter() {
            let mut copy = self.copy_of(item)?;
            copy.lane = lanes[&item.lane];
            if source
                .lanes
                .get(item.lane)
                .is_some_and(|lane| lane.sequence == block.main)
            {
                copy.start = start + (item.start - Tick::ZERO);
                placed.push(items[&id]);
            }
            if let Content::Media(cut) = &mut copy.content {
                cut.media = media[&cut.media];
                if let Some(converted) = &mut cut.enhanced {
                    converted.copy = media[&converted.copy];
                }
            } else if let Content::Nest(nest) = &mut copy.content {
                nest.sequence = sequences[&nest.sequence];
            }
            if let Some(Background::Image(old)) = &mut copy.picture.background {
                *old = media[old];
            }
            if let Some(link) = &mut copy.link {
                link.to = items[&link.to];
            }
            self.d.items.insert(items[&id], copy)?;
        }
        self.out.created = placed.first().map(|id| id.any());
        self.out.selection = Some(placed);
        Ok(())
    }
}

fn block_error(error: Error) -> CommandError {
    CommandError::Refused(format!(
        "The montage block could not be inserted: {error:?}"
    ))
}

/// The family as titles name it, ignoring surrounding whitespace and quotes.
pub fn font_family(family: &str) -> &str {
    family.trim().trim_matches('"').trim_matches('\'')
}

fn media_picture(doc: &Model, item: &Item) -> bool {
    matches!(&item.content, Content::Media(cut) if cut.take == Take::Whole
        && doc.media.get(cut.media).is_some_and(|media| matches!(media.kind, MediaKind::Image | MediaKind::Video)))
}

fn verify_links(
    doc: &Model,
    sequence: SequenceId,
    selected: &BTreeSet<ItemId>,
) -> Result<(), Error> {
    let tracks = doc
        .lanes
        .index()
        .of(sequence)
        .enumerate()
        .map(|(rank, (id, _))| (id, rank))
        .collect::<BTreeMap<_, _>>();
    let clips: BTreeMap<_, _> = doc
        .items
        .iter()
        .filter(|(_, item)| tracks.contains_key(&item.lane))
        .map(|(id, item)| (id, item.as_ref()))
        .collect();
    for id in selected {
        if !clips.contains_key(id) {
            return Err(Error::MissingClip(id.to_string()));
        }
    }
    let half_frame = doc
        .sequences
        .get(sequence)
        .and_then(|row| row.frame.rate.frame_len())
        .map_or(TickDur::ZERO, |len| TickDur::new(len.get() / 2));
    let pictures: Vec<_> = clips
        .iter()
        .filter_map(|(&id, &item)| {
            (doc.lanes.get(item.lane).is_some_and(|lane| lane.visible)
                && super::pauses::visible_picture(doc, item))
            .then_some((id, item))
        })
        .collect();
    let mut previous = BTreeMap::new();
    for &(id, incoming) in &pictures {
        if let Some(&(before, _)) = pictures.iter().find(|(other, picture)| {
            *other != id
                && picture.lane == incoming.lane
                && (picture.start + picture.len - incoming.start)
                    .get()
                    .unsigned_abs()
                    <= half_frame.get() as u64
        }) {
            previous.insert(id, before);
        }
    }

    let mut neighbors: BTreeMap<ItemId, Vec<(ItemId, Link)>> = BTreeMap::new();
    let mut unresolved = BTreeMap::new();
    let mut connect = |one, other, link| {
        neighbors.entry(one).or_default().push((other, link));
        neighbors.entry(other).or_default().push((one, link));
    };
    for (&id, &item) in &clips {
        if let Some(link) = &item.link {
            if clips.contains_key(&link.to) {
                connect(id, link.to, Link::DetachedAudio);
            } else {
                unresolved.insert(id, Error::MissingClip(link.to.to_string()));
            }
        }
        if item.cut_in.is_some()
            && doc.lanes.get(item.lane).is_some_and(|lane| lane.visible)
            && super::pauses::visible_picture(doc, item)
        {
            if let Some(before) = previous.get(&id) {
                connect(id, *before, Link::Transition);
            } else {
                unresolved.insert(id, Error::MissingTransitionSource(id.to_string()));
            }
        }
        if !item.is_transition() || !doc.lanes.get(item.lane).is_some_and(|lane| lane.visible) {
            continue;
        }
        let from = item.start;
        let to = from + item.len;
        let mid = from + TickDur::new(item.len.get() / 2);
        let below = |candidate: &Item| tracks[&candidate.lane] < tracks[&item.lane];
        let cut = pictures
            .iter()
            .filter(|(candidate, picture)| {
                below(picture)
                    && picture.start >= from - half_frame
                    && picture.start <= to + half_frame
                    && previous.contains_key(candidate)
            })
            .min_by_key(|(_, picture)| {
                (
                    (picture.start - mid).get().unsigned_abs(),
                    std::cmp::Reverse(tracks[&picture.lane]),
                )
            });
        if let Some((incoming, _)) = cut {
            connect(id, *incoming, Link::Transition);
            connect(id, previous[incoming], Link::Transition);
        } else {
            for &(source, picture) in &pictures {
                if below(picture) && picture.start < to && picture.start + picture.len > from {
                    connect(id, source, Link::Transition);
                }
            }
        }
    }

    let mut todo: Vec<_> = selected.iter().copied().collect();
    let mut seen = selected.clone();
    let mut missing = BTreeMap::new();
    while let Some(id) = todo.pop() {
        if let Some(error) = unresolved.remove(&id) {
            return Err(error);
        }
        for &(required, link) in neighbors.get(&id).into_iter().flatten() {
            if seen.insert(required) {
                missing.insert(
                    required,
                    RequiredClip {
                        id: required,
                        name: clips[&required].name.clone(),
                        linked_to: clips[&id].name.clone(),
                        link,
                    },
                );
                todo.push(required);
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Error::RequiredClips(missing.into_values().collect()))
    }
}
