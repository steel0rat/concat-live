// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

use std::collections::BTreeSet;
use std::sync::Arc;

use concat_doc::commands::{self, Command, ItemPatch};
use concat_doc::model::{
    Content, Item, ItemId, LinkKind, Media, MediaId, MediaKind, Model, Sequence, SequenceId, Sound,
    Take,
};
use concat_doc::{Document, Revision, Tick, TickDur};

use crate::doc_view;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TakeError {
    Stale,
    Unsupported,
    SeparateAudio,
    Incompatible,
    UnknownLength,
    InvalidInPoint,
    TooShort,
    MissingStream,
    Preview,
}

#[derive(Clone)]
pub(super) struct TakeSlot {
    sequence: SequenceId,
    item: ItemId,
    original_id: MediaId,
    pub clip: Arc<Item>,
    pub original: Arc<Media>,
}

impl TakeSlot {
    pub fn capture(doc: &Model, item: ItemId) -> Result<Self, TakeError> {
        let sequence = doc_view::showing(doc).ok_or(TakeError::Stale)?;
        let clip = doc.items.get(item).ok_or(TakeError::Stale)?;
        if doc_view::sequence_of(doc, clip) != Some(sequence) {
            return Err(TakeError::Stale);
        }
        if has_separate_audio(doc, item, clip) {
            return Err(TakeError::SeparateAudio);
        }
        let Content::Media(cut) = &clip.content else {
            return Err(TakeError::Unsupported);
        };
        let original = doc.media.get(cut.media).ok_or(TakeError::Unsupported)?;
        if cut.take != Take::Whole
            || !matches!(original.kind, MediaKind::Video | MediaKind::Audio)
            || original.placeholder
            || original.path.is_empty()
        {
            return Err(TakeError::Unsupported);
        }
        Ok(Self {
            sequence,
            item,
            original_id: cut.media,
            clip: Arc::clone(clip),
            original: Arc::clone(original),
        })
    }

    pub fn matches(&self, doc: &Model) -> bool {
        doc_view::showing(doc) == Some(self.sequence)
            && doc.items.get(self.item) == Some(&self.clip)
            && doc.media.get(self.original_id) == Some(&self.original)
            && !has_separate_audio(doc, self.item, &self.clip)
    }

    pub fn accepts(&self, id: MediaId, media: &Media) -> bool {
        id != self.original_id
            && media.kind == self.original.kind
            && !media.placeholder
            && !media.path.is_empty()
    }

    pub fn limit(&self, id: MediaId, media: &Media) -> Result<Tick, TakeError> {
        self.window(id, media).map(|(limit, _)| limit)
    }

    fn stream(&self) -> Option<u32> {
        match &self.clip.content {
            Content::Media(cut) => cut.stream,
            _ => None,
        }
    }

    fn window(&self, id: MediaId, media: &Media) -> Result<(Tick, TickDur), TakeError> {
        if !self.accepts(id, media) {
            return Err(TakeError::Incompatible);
        }
        if let Some(index) = self.stream()
            && !media.streams.iter().any(|stream| stream.index == index)
        {
            return Err(TakeError::MissingStream);
        }
        let length = media.length.ok_or(TakeError::UnknownLength)?;
        let (_, travelled) = doc_view::covered(&self.clip).ok_or(TakeError::Unsupported)?;
        let head = (-travelled).max(TickDur::ZERO);
        let needed = travelled.max(head);
        if needed == TickDur::ZERO || needed > TickDur::from(length) {
            return Err(TakeError::TooShort);
        }
        Ok(((Tick::ZERO + length) - needed, head))
    }

    pub fn preview_project(
        &self,
        doc: &Document<Model>,
        alternative: Option<(MediaId, &Media, Tick)>,
    ) -> Result<Document<Model>, TakeError> {
        if !self.matches(doc) {
            return Err(TakeError::Stale);
        }
        let replace = alternative
            .map(|(id, media, start)| {
                self.replacement(doc, id, media, start)
                    .map(|(command, in_point)| (id, command, in_point))
            })
            .transpose()?;
        let original = doc.sequences.get(self.sequence).ok_or(TakeError::Stale)?;
        let mut sequence = Sequence::new(original.name.clone(), original.frame.clone());
        sequence.background.clone_from(&original.background);
        let mut lane = doc_view::lane(doc, self.clip.lane)
            .ok_or(TakeError::Stale)?
            .clone();
        lane.visible = true;
        lane.muted = false;
        let mut clip = self.clip.as_ref().clone();
        clip.start = Tick::ZERO;
        clip.cut_in = None;
        clip.link = None;
        clip.sound = Sound {
            keep_pitch: clip.sound.keep_pitch,
            ..Sound::default()
        };
        clip.filters.clear();

        let mut media: BTreeSet<_> = clip.media().chain(sequence.background.media()).collect();
        if let Some((id, _, _)) = &replace {
            media.insert(*id);
        }
        let mut preview = Model::default();
        preview.view.showing = Some(self.sequence);
        preview.view.tabs = vec![self.sequence];
        preview.fonts.clone_from(&doc.fonts);
        preview
            .sequences
            .insert(self.sequence, sequence)
            .map_err(|_| TakeError::Preview)?;
        preview
            .lanes
            .insert(clip.lane, lane)
            .map_err(|_| TakeError::Preview)?;
        preview
            .items
            .insert(self.item, clip)
            .map_err(|_| TakeError::Preview)?;
        for id in media {
            let file = doc.media.get(id).cloned().ok_or(TakeError::Stale)?;
            preview
                .media
                .insert(id, file)
                .map_err(|_| TakeError::Preview)?;
        }
        let draft = Document::load(preview, doc.mint().clone(), Revision(0))
            .map_err(|_| TakeError::Preview)?;
        if let Some((id, command, in_point)) = replace {
            let (preview, _) = commands::made(&draft, &command).map_err(|_| TakeError::Preview)?;
            if !self.is_replacement(&preview, id, in_point) {
                return Err(TakeError::InvalidInPoint);
            }
            return Ok(preview);
        }
        Ok(draft)
    }

    pub fn replacement(
        &self,
        doc: &Model,
        id: MediaId,
        media: &Media,
        start: Tick,
    ) -> Result<(Command, Tick), TakeError> {
        if !self.matches(doc) || doc_view::media(doc, id) != Some(media) {
            return Err(TakeError::Stale);
        }
        let (limit, head) = self.window(id, media)?;
        if !(Tick::ZERO..=limit).contains(&start) {
            return Err(TakeError::InvalidInPoint);
        }
        // A reversed clip visits the selected source range from its far edge.
        let in_point = start + head;
        let mut command = Command::ReplaceClipMedia {
            item: self.item,
            file: media.clone(),
            source_start: Some(in_point),
            enhanced: false,
            copy_start: TickDur::ZERO,
        };
        if let Some(stream) = self.stream() {
            command = Command::Batch {
                commands: vec![
                    command,
                    Command::UpdateClip {
                        item: self.item,
                        patch: ItemPatch {
                            stream: Some(Some(stream)),
                            ..ItemPatch::default()
                        },
                    },
                ],
            };
        }
        Ok((command, in_point))
    }

    pub fn is_replacement(&self, doc: &Model, media: MediaId, at: Tick) -> bool {
        doc_view::item(doc, self.item).is_some_and(|clip| {
            matches!(&clip.content, Content::Media(cut)
                if cut.media == media
                    && cut.stream == self.stream()
                    && cut.time.source_of(clip.offset) == Some(at))
        })
    }
}

fn has_separate_audio(doc: &Model, id: ItemId, clip: &Item) -> bool {
    let detached = |item: &Item| {
        item.link
            .as_ref()
            .is_some_and(|link| link.kind == LinkKind::SoundOf)
    };
    detached(clip)
        || doc
            .items
            .index()
            .tied_to(id)
            .filter_map(|id| doc_view::item(doc, id))
            .any(detached)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_view::{bench::Bench, len, tick};
    use concat_doc::Origin;
    use concat_doc::model::{Animated, SoundStream, Speed, TimeCurve, TimeMap, TimePoint};

    struct Fixture {
        doc: Document<Model>,
        item: ItemId,
        original: MediaId,
        alternative: MediaId,
    }

    fn fixture(kind: MediaKind) -> Fixture {
        let mut bench = Bench::new();
        let lane = bench.main_lane();
        let original = bench.add_media("original", kind.clone(), 14.0);
        let alternative = bench.add_media("alternative", kind, 8.0);
        let item = bench.add_clip(original, lane, 9.0);
        let mut draft = bench.document.begin("Adjust sample", Origin(0));
        draft.lanes.update(lane, |lane| lane.muted = true).unwrap();
        for id in [original, alternative] {
            draft
                .media
                .update(id, |media| {
                    media.streams.push(SoundStream {
                        index: 3,
                        ..SoundStream::default()
                    });
                })
                .unwrap();
        }
        draft
            .items
            .update(item, |clip| {
                clip.name = "Voice".into();
                clip.len = len(3.0);
                clip.sound.fade_in = TickDur::from_millis(200).unwrap();
                clip.sound.volume = Animated::fixed(0.30);
                let Content::Media(cut) = &mut clip.content else {
                    unreachable!("fixture is a media item");
                };
                cut.time = TimeMap::from_in(tick(2.0));
                cut.stream = Some(3);
            })
            .unwrap();
        Fixture {
            doc: draft.commit().unwrap().into_document(),
            item,
            original,
            alternative,
        }
    }

    #[test]
    fn previews_a_take_in_the_same_local_interval_with_audible_sound() {
        let fx = fixture(MediaKind::Audio);
        let slot = TakeSlot::capture(&fx.doc, fx.item).unwrap();
        let media = doc_view::media(&fx.doc, fx.alternative).unwrap();
        let audition = slot
            .preview_project(&fx.doc, Some((fx.alternative, media, tick(1.25))))
            .unwrap();
        let clip = doc_view::item(&audition, fx.item).unwrap();
        assert_eq!((clip.start, clip.len), (Tick::ZERO, len(3.0)));
        assert!(slot.is_replacement(&audition, fx.alternative, tick(1.25)));
        assert_eq!(clip.sound, Sound::default());
        assert!(!doc_view::lane(&audition, clip.lane).unwrap().muted);
        assert!(doc_view::lane(&fx.doc, clip.lane).unwrap().muted);
        assert_eq!(doc_view::media_id(&slot.clip), Some(fx.original));
        assert_eq!(doc_view::in_point(&slot.clip), tick(2.0));
    }

    #[test]
    fn a_speed_curve_sets_the_amount_of_source_needed() {
        let fx = fixture(MediaKind::Video);
        let mut draft = fx.doc.begin("Speed curve", Origin(0));
        draft
            .media
            .update(fx.alternative, |media| media.length = Some(len(5.5)))
            .unwrap();
        draft
            .items
            .update(fx.item, |clip| {
                let Content::Media(cut) = &mut clip.content else {
                    unreachable!("fixture is a media item");
                };
                cut.time = TimeMap::Keyed {
                    first: TimePoint {
                        at: tick(0.0),
                        source: tick(2.0),
                    },
                    rest: vec![
                        (
                            TimeCurve::Linear,
                            TimePoint {
                                at: tick(1.0),
                                source: tick(3.0),
                            },
                        ),
                        (
                            TimeCurve::Linear,
                            TimePoint {
                                at: tick(3.0),
                                source: tick(9.0),
                            },
                        ),
                    ],
                    drawn: None,
                };
            })
            .unwrap();
        let doc = draft.commit().unwrap().into_document();
        let slot = TakeSlot::capture(&doc, fx.item).unwrap();
        let media = doc_view::media(&doc, fx.alternative).unwrap();
        assert_eq!(slot.limit(fx.alternative, media), Err(TakeError::TooShort));
        assert_eq!(
            slot.replacement(&doc, fx.alternative, media, Tick::ZERO),
            Err(TakeError::TooShort)
        );
    }

    #[test]
    fn replacement_keeps_an_edit_and_its_id_and_refuses_stale_revisions() {
        let fx = fixture(MediaKind::Video);
        let slot = TakeSlot::capture(&fx.doc, fx.item).unwrap();
        let media = doc_view::media(&fx.doc, fx.alternative).unwrap();
        let (command, at) = slot
            .replacement(&fx.doc, fx.alternative, media, tick(1.25))
            .unwrap();
        let (after, _) = commands::made(&fx.doc, &command).unwrap();
        let mut wanted = slot.clip.as_ref().clone();
        let Content::Media(cut) = &mut wanted.content else {
            unreachable!("fixture is a media item");
        };
        cut.media = fx.alternative;
        cut.time = TimeMap::from_in(tick(1.25));
        assert_eq!(doc_view::item(&after, fx.item), Some(&wanted));
        assert!(slot.is_replacement(&after, fx.alternative, at));
        assert_eq!(after.media.len(), 2);
        assert_eq!(
            slot.replacement(&after, fx.alternative, media, Tick::ZERO),
            Err(TakeError::Stale)
        );
    }

    #[test]
    fn a_separately_detached_track_cannot_be_swapped_in_isolation() {
        let fx = fixture(MediaKind::Video);
        let (doc, _) = commands::made(&fx.doc, &Command::DetachAudio { item: fx.item }).unwrap();
        assert!(matches!(
            TakeSlot::capture(&doc, fx.item),
            Err(TakeError::SeparateAudio)
        ));
    }

    #[test]
    fn a_reverse_take_keeps_the_chosen_interval_and_direction() {
        let fx = fixture(MediaKind::Video);
        let mut draft = fx.doc.begin("Reverse", Origin(0));
        draft
            .items
            .update(fx.item, |clip| {
                let Content::Media(cut) = &mut clip.content else {
                    unreachable!("fixture is a media item");
                };
                cut.time = TimeMap::Linear {
                    src_in: tick(8.0),
                    speed: Speed::new(-1, 1).unwrap(),
                };
            })
            .unwrap();
        let doc = draft.commit().unwrap().into_document();
        let slot = TakeSlot::capture(&doc, fx.item).unwrap();
        let media = doc_view::media(&doc, fx.alternative).unwrap();
        assert_eq!(slot.limit(fx.alternative, media), Ok(tick(5.0)));
        let audition = slot
            .preview_project(&doc, Some((fx.alternative, media, tick(1.25))))
            .unwrap();
        let clip = doc_view::item(&audition, fx.item).unwrap();
        assert_eq!(
            doc_view::covered(clip),
            Some((tick(4.25), -TickDur::from(len(3.0))))
        );
    }
}
