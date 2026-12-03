// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat contributors

//! Checks the effects of an agent edit against its selected tracks and time range.

use std::collections::BTreeSet;

use concat_doc::TableChanges;
use concat_doc::model::{Cover, Item, ItemId, Model, SequenceId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct EditBounds {
    pub(super) timeline: String,
    pub(super) tracks: BTreeSet<String>,
    pub(super) range: Option<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ScopeViolation {
    Timeline,
    SharedAssets,
    Track(String),
    Range(String),
}

impl EditBounds {
    pub(super) fn check(&self, before: &Model, after: &Model) -> Result<(), ScopeViolation> {
        let sequence: SequenceId = self
            .timeline
            .parse()
            .map_err(|_| ScopeViolation::Timeline)?;
        if before.view.showing != Some(sequence)
            || !before.sequences.contains(sequence)
            || before.view != after.view
            || before.sequences != after.sequences
            || before.lanes != after.lanes
        {
            return Err(ScopeViolation::Timeline);
        }

        let media = TableChanges::between(&before.media, &after.media);
        if before.fonts != after.fonts
            || before.cover != after.cover
            || before.residual != after.residual
            || before.held != after.held
            || !media.removed.is_empty()
            || !media.replaced.is_empty()
        {
            return Err(ScopeViolation::SharedAssets);
        }
        // An import cannot turn on a source which a protected item or
        // a timeline background already referenced.
        if media.added.iter().any(|&(id, _)| {
            before.items.index().using_media(id).next().is_some()
                || before
                    .sequences
                    .iter()
                    .any(|(_, sequence)| sequence.background.media() == Some(id))
                || matches!(&before.cover, Some(Cover::Picture { media }) if *media == id)
        }) {
            return Err(ScopeViolation::SharedAssets);
        }

        let clips = TableChanges::between(before.items.rows(), after.items.rows());
        if !clips.is_empty() && before.items.index().nesting(sequence).next().is_some() {
            // The sequence also plays on a timeline outside this scope.
            return Err(ScopeViolation::Timeline);
        }
        for (id, clip) in &clips.removed {
            self.check_clip(*id, clip)?;
            self.check_links(before, *id, clip)?;
        }
        for (id, clip) in &clips.added {
            self.check_clip(*id, clip)?;
            self.check_links(after, *id, clip)?;
        }
        for change in &clips.replaced {
            self.check_clip(change.id, &change.old)?;
            self.check_clip(change.id, &change.new)?;
            if change.old.link != change.new.link {
                self.check_parent(before, &change.old)?;
                self.check_parent(after, &change.new)?;
            }
        }
        Ok(())
    }

    fn check_links(&self, model: &Model, id: ItemId, clip: &Item) -> Result<(), ScopeViolation> {
        self.check_parent(model, clip)?;
        for child in model.items.index().tied_to(id) {
            if let Some(item) = model.items.get(child) {
                self.check_clip(child, item)?;
            }
        }
        Ok(())
    }

    fn check_parent(&self, model: &Model, clip: &Item) -> Result<(), ScopeViolation> {
        if let Some(link) = &clip.link
            && let Some(parent) = model.items.get(link.to)
        {
            self.check_clip(link.to, parent)?;
        }
        Ok(())
    }

    fn check_clip(&self, id: ItemId, clip: &Item) -> Result<(), ScopeViolation> {
        let track = clip.lane.to_string();
        if !self.tracks.contains(&track) {
            return Err(ScopeViolation::Track(track));
        }
        if let Some([start, end]) = self.range {
            // A transition on a cut can begin before its incoming item.
            let lead = clip.cut_in.as_ref().map_or(0.0, |transition| {
                transition.len.min(clip.len).dur().display_seconds() / 2.0
            });
            let first = (clip.start.display_seconds() - lead).max(0.0);
            let last = clip
                .end()
                .map_or(f64::INFINITY, |time| time.display_seconds());
            // In/Out stores f32 to match the playhead.
            if !start.is_finite()
                || !end.is_finite()
                || start >= end
                || !last.is_finite()
                || (first as f32) < start as f32
                || (last as f32) > end as f32
            {
                let name = if clip.name.is_empty() {
                    id.to_string()
                } else {
                    clip.name.clone()
                };
                return Err(ScopeViolation::Range(name));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use concat_doc::commands::{self, Command, Edge};
    use concat_doc::model::{
        Background, Content, Frame, Lane, Link, LinkKind, Media, Nest, OrderKey, Sequence, Title,
    };
    use concat_doc::{Document, Tick, TickDur, TickLen};

    fn scope(range: Option<[f64; 2]>) -> EditBounds {
        EditBounds {
            timeline: "tl1".into(),
            tracks: BTreeSet::from(["t2".into()]),
            range,
        }
    }

    fn model() -> Model {
        let mut model = Model::default();
        let sequence = "tl1".parse().unwrap();
        model
            .sequences
            .insert(sequence, Sequence::new("Timeline", Frame::hd()))
            .unwrap();
        for (id, order) in [("t2", "i"), ("t3", "r")] {
            model
                .lanes
                .insert(
                    id.parse().unwrap(),
                    Lane::new(sequence, OrderKey::parse(order).unwrap()),
                )
                .unwrap();
        }
        model.view.showing = Some(sequence);
        model.view.tabs.push(sequence);
        model
    }

    fn at(seconds: f64) -> Tick {
        Tick::from_display_seconds(seconds).unwrap()
    }

    fn len(seconds: f64) -> TickLen {
        TickLen::new(at(seconds).get()).unwrap()
    }

    fn add_clip(model: &mut Model, id: &str, track: &str, name: &str, start: f64, duration: f64) {
        let mut clip = Item::new(
            track.parse().unwrap(),
            at(start),
            len(duration),
            Content::Shape(Default::default()),
        );
        clip.name = name.to_owned();
        model.items.insert(id.parse().unwrap(), clip).unwrap();
    }

    #[test]
    fn a_move_checks_both_tracks_and_the_full_span_on_both_sides() {
        let mut before = model();
        let clip = "c4".parse().unwrap();
        add_clip(&mut before, "c4", "t2", "clip", 2.0, 2.0);
        let bounds = scope(Some([1.0, 5.0]));
        let mut after = before.clone();
        after
            .items
            .update(clip, |item| item.start = at(3.0))
            .unwrap();
        assert_eq!(bounds.check(&before, &after), Ok(()));

        after
            .items
            .update(clip, |item| item.start = at(3.001))
            .unwrap();
        let outside = Err(ScopeViolation::Range("clip".into()));
        assert_eq!(bounds.check(&before, &after), outside);
        assert_eq!(bounds.check(&after, &before), outside);

        after
            .items
            .update(clip, |item| {
                item.start = at(2.0);
                item.lane = "t3".parse().unwrap();
            })
            .unwrap();
        let protected = Err(ScopeViolation::Track("t3".into()));
        assert_eq!(bounds.check(&before, &after), protected);
        assert_eq!(bounds.check(&after, &before), protected);
    }

    #[test]
    fn a_clip_at_the_marked_edge_uses_the_playheads_precision() {
        let mut before = model();
        add_clip(&mut before, "c4", "t2", "clip", 4.1, 0.1);
        let mut after = before.clone();
        after
            .items
            .update("c4".parse().unwrap(), |item| item.sound.volume.value = 0.5)
            .unwrap();
        let bounds = scope(Some([f64::from(4.1_f32), f64::from(4.2_f32)]));
        assert_eq!(bounds.check(&before, &after), Ok(()));
    }

    #[test]
    fn a_batch_with_a_linked_trim_cannot_move_a_clip_on_a_protected_track() {
        let (empty, _) = commands::made(&Document::<Model>::new(), &Command::AddTimeline).unwrap();
        let sequence = empty.view.showing.unwrap();
        let lanes: Vec<_> = empty
            .lanes
            .index()
            .of(sequence)
            .map(|(lane, _)| lane)
            .collect();
        let (document, imported) = commands::made(
            &empty,
            &Command::AddMedia {
                media: Media {
                    path: "/footage.mov".into(),
                    name: "Footage".into(),
                    length: Some(len(2.0)),
                    ..Media::default()
                },
            },
        )
        .unwrap();
        let media = imported.created.unwrap().typed().unwrap();
        let place = |doc: &Document<Model>, lane, start| {
            let (after, applied) = commands::made(
                doc,
                &Command::AddClip {
                    media,
                    lane,
                    start: at(start),
                    ripple: false,
                },
            )
            .unwrap();
            (after, applied.created.unwrap().typed::<ItemId>().unwrap())
        };
        let (document, selected) = place(&document, lanes[0], 0.0);
        let (before, protected) = place(&document, lanes[1], 3.0);
        let (after, _) = commands::made(
            &before,
            &Command::Batch {
                commands: vec![Command::TrimClip {
                    item: selected,
                    edge: Edge::Tail,
                    delta: TickDur::from_whole_seconds(-1).unwrap(),
                    ripple: true,
                }],
            },
        )
        .unwrap();
        assert_eq!(after.items.get(protected).unwrap().start, at(2.0));
        let bounds = EditBounds {
            timeline: sequence.to_string(),
            tracks: BTreeSet::from([lanes[0].to_string()]),
            range: None,
        };
        assert_eq!(
            bounds.check(&before, &after),
            Err(ScopeViolation::Track(lanes[1].to_string()))
        );
    }

    #[test]
    fn a_protected_lane_cannot_be_reordered() {
        let before = model();
        let mut after = before.clone();
        after
            .lanes
            .update("t3".parse().unwrap(), |lane| {
                lane.order = OrderKey::parse("a").unwrap()
            })
            .unwrap();
        assert_eq!(
            scope(None).check(&before, &after),
            Err(ScopeViolation::Timeline)
        );
    }

    #[test]
    fn removing_a_parent_cannot_change_a_link_from_a_protected_clip() {
        let mut before = model();
        let parent = "c4".parse().unwrap();
        add_clip(&mut before, "c4", "t2", "picture", 0.0, 2.0);
        add_clip(&mut before, "c5", "t3", "sound", 0.0, 2.0);
        before
            .items
            .update("c5".parse().unwrap(), |item| {
                item.link = Some(Link {
                    to: parent,
                    kind: LinkKind::SoundOf,
                });
            })
            .unwrap();

        let mut after = before.clone();
        after.items.remove(parent).unwrap();
        assert_eq!(
            scope(None).check(&before, &after),
            Err(ScopeViolation::Track("t3".into()))
        );
    }

    #[test]
    fn a_caption_version_is_protected_timeline_metadata() {
        let mut before = model();
        let sequence = before.view.showing.unwrap();
        let caption = "c4".parse().unwrap();
        let lane = "t2".parse().unwrap();
        add_clip(&mut before, "c4", "t2", "caption", 1.0, 1.0);
        before
            .items
            .update(caption, |item| {
                item.content = Content::Title(Title {
                    content: "Original".into(),
                    ..Default::default()
                });
            })
            .unwrap();
        let mut translation = before
            .sequences
            .get(sequence)
            .unwrap()
            .caption_translations
            .clone();
        translation
            .set_texts(
                &before,
                lane,
                "fr",
                vec![(caption, "Version française".into())],
            )
            .unwrap();
        let mut after = before.clone();
        after
            .sequences
            .update(sequence, |item| item.caption_translations = translation)
            .unwrap();
        assert_eq!(
            scope(None).check(&before, &after),
            Err(ScopeViolation::Timeline)
        );
    }

    #[test]
    fn imports_append_without_modifying_existing_media_or_project_settings() {
        let mut before = model();
        let existing = "m4".parse().unwrap();
        let imported = "m5".parse().unwrap();
        before.media.insert(existing, Media::default()).unwrap();
        let mut after = before.clone();
        after.media.insert(imported, Media::default()).unwrap();
        let bounds = scope(None);
        assert_eq!(bounds.check(&before, &after), Ok(()));

        after
            .media
            .update(existing, |media| media.path = "/different.mov".into())
            .unwrap();
        assert_eq!(
            bounds.check(&before, &after),
            Err(ScopeViolation::SharedAssets)
        );

        after.media.replace(existing, Media::default()).unwrap();
        let sequence = before.view.showing.unwrap();
        after
            .sequences
            .update(sequence, |item| item.linkage = false)
            .unwrap();
        assert_eq!(bounds.check(&before, &after), Err(ScopeViolation::Timeline));

        before
            .sequences
            .update(sequence, |item| {
                item.background = Background::Image(imported)
            })
            .unwrap();
        after.sequences = before.sequences.clone();
        assert_eq!(
            bounds.check(&before, &after),
            Err(ScopeViolation::SharedAssets)
        );
    }

    #[test]
    fn a_scoped_change_cannot_alter_a_sequence_playing_on_another_timeline() {
        let mut before = model();
        let nested = before.view.showing.unwrap();
        let other = "tl5".parse().unwrap();
        let lane = "t6".parse().unwrap();
        before
            .sequences
            .insert(other, Sequence::new("Output", Frame::hd()))
            .unwrap();
        before
            .lanes
            .insert(lane, Lane::new(other, OrderKey::middle()))
            .unwrap();
        before
            .items
            .insert(
                "c7".parse().unwrap(),
                Item::new(
                    lane,
                    Tick::ZERO,
                    len(1.0),
                    Content::Nest(Nest {
                        sequence: nested,
                        time: Default::default(),
                    }),
                ),
            )
            .unwrap();
        let mut after = before.clone();
        add_clip(&mut after, "c8", "t2", "insert", 0.0, 1.0);
        assert_eq!(
            scope(None).check(&before, &after),
            Err(ScopeViolation::Timeline)
        );
    }
}
