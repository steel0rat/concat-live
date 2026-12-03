// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

use std::collections::BTreeMap;

use concat_doc::model::{Item, ItemId, LaneId, Model};
use concat_doc::{
    Document, TickDur,
    commands::{Command, ItemPatch},
};

use crate::doc_view::{self, Kind};

const FADE: f64 = 0.005;
const TOUCH: f64 = 0.000_001;
const MIN_STEP: f64 = 1_800.0;
const SEAM_SLACK: usize = 2;
const CONTEXT: usize = 32;

#[derive(Clone, PartialEq, Debug)]
pub(super) struct Join {
    pub at: f64,
    pub track: usize,
    pub track_id: LaneId,
    pub left_id: ItemId,
    pub right_id: ItemId,
}

pub(super) struct Review {
    original: Document<Model>,
    pub joins: Vec<Join>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum FadeError {
    ProjectChanged,
    TrackLocked,
    UnknownJoin,
    NothingToChange,
}

impl Review {
    pub fn capture(project: &Document<Model>, locked: impl Fn(LaneId) -> bool) -> Self {
        let has_audio = |clip: &Item| {
            matches!(doc_view::kind(project, clip), Kind::Audio | Kind::Video)
                && !clip.sound.muted
                && doc_view::media_of(project, clip).is_some_and(|media| {
                    media.has_sound && !media.placeholder && !media.path.is_empty()
                })
        };
        let mut joins = Vec::new();
        for (index, track) in doc_view::lanes(project).into_iter().enumerate() {
            if doc_view::lane(project, track).is_none_or(|lane| lane.muted) || locked(track) {
                continue;
            }
            let clips: Vec<_> = doc_view::on_lane(project, track)
                .filter(|(_, clip)| has_audio(clip))
                .collect();
            for pair in clips.windows(2) {
                let ((left_id, left), (right_id, right)) = (pair[0], pair[1]);
                let distance = doc_view::end(left) - right.start;
                if distance.get().abs() > doc_view::dur(TOUCH).get()
                    || (left.sound.fade_out >= wanted_fade(left)
                        && right.sound.fade_in >= wanted_fade(right))
                {
                    continue;
                }
                joins.push(Join {
                    at: doc_view::start_s(right),
                    track: index,
                    track_id: track,
                    left_id,
                    right_id,
                });
            }
        }
        joins.sort_by(|a, b| a.at.total_cmp(&b.at).then(a.track.cmp(&b.track)));
        Self {
            original: project.clone(),
            joins,
        }
    }

    pub fn is_current(&self, project: &Document<Model>) -> bool {
        self.original.same_content(project)
    }

    pub fn fades(
        &self,
        project: &Document<Model>,
        chosen: &[usize],
        locked: impl Fn(LaneId) -> bool,
    ) -> Result<Command, FadeError> {
        if !self.is_current(project) {
            return Err(FadeError::ProjectChanged);
        }
        let mut edits: BTreeMap<ItemId, ItemPatch> = BTreeMap::new();
        for &index in chosen {
            let join = self.joins.get(index).ok_or(FadeError::UnknownJoin)?;
            if locked(join.track_id) {
                return Err(FadeError::TrackLocked);
            }
            let left = doc_view::item(project, join.left_id).ok_or(FadeError::UnknownJoin)?;
            let right = doc_view::item(project, join.right_id).ok_or(FadeError::UnknownJoin)?;
            let tail = wanted_fade(left);
            if tail > left.sound.fade_out {
                edits.entry(join.left_id).or_default().fade_out = Some(tail);
            }
            let head = wanted_fade(right);
            if head > right.sound.fade_in {
                edits.entry(join.right_id).or_default().fade_in = Some(head);
            }
        }
        if edits.is_empty() {
            return Err(FadeError::NothingToChange);
        }
        Ok(Command::Batch {
            commands: edits
                .into_iter()
                .map(|(item, patch)| Command::UpdateClip { item, patch })
                .collect(),
        })
    }
}

fn wanted_fade(clip: &Item) -> TickDur {
    doc_view::dur(FADE).min(TickDur::new(clip.len.get() / 2))
}

/// The largest unusually abrupt step within two samples of the cut, in
/// i16 sample units. Measure each channel against its own nearby motion.
pub(super) fn discontinuity(stereo: &[[i16; 2]], cut: usize) -> Option<u32> {
    if cut < CONTEXT + SEAM_SLACK + 1 || stereo.len().saturating_sub(cut) < CONTEXT + SEAM_SLACK + 1
    {
        return None;
    }
    let first = cut - SEAM_SLACK;
    let last = cut + SEAM_SLACK;
    (0..2)
        .filter_map(|channel| {
            let step = |i: usize| i16::abs_diff(stereo[i][channel], stereo[i - 1][channel]);
            let nearby = (first - CONTEXT..first).chain(last + 1..=last + CONTEXT);
            let energy: f64 = nearby.map(|i| f64::from(step(i)).powi(2)).sum();
            let normal = (energy / (2 * CONTEXT) as f64).sqrt();
            let jump = (first..=last).map(step).max()?;
            (f64::from(jump) >= MIN_STEP.max(normal * 4.0 + 300.0)).then_some(u32::from(jump))
        })
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use concat_doc::model::{Content, Media, MediaCut, MediaKind};
    use concat_doc::{Budget, Entry, History, Origin, commands};

    fn tone(frames: usize, phase_step: bool) -> Vec<[i16; 2]> {
        (0..frames)
            .map(|i| {
                let theta = (i as f64 / 48_000.0) * 440.0 * std::f64::consts::TAU;
                let signal = (theta.cos() * 11_000.0) as i16;
                [
                    signal,
                    if phase_step && i >= frames / 2 {
                        -signal
                    } else {
                        signal
                    },
                ]
            })
            .collect()
    }

    #[test]
    fn pcm_step_in_one_channel_is_found_at_the_join() {
        let stereo = tone(4_800, true);
        assert!(discontinuity(&stereo, 2_400).unwrap() > 20_000);
        assert_eq!(discontinuity(&tone(4_800, false), 2_400), None);
        assert_eq!(discontinuity(&[[0, 0]; 100], 50), None);
    }

    fn project() -> (Document<Model>, Vec<ItemId>) {
        let (empty, _) = commands::made(&Document::new(), &Command::AddTimeline).unwrap();
        let lane = doc_view::lanes(&empty)[0];
        let mut draft = empty.begin("Clicks", Origin(0));
        let media = draft.mint().unwrap();
        draft
            .media
            .insert(
                media,
                Media {
                    path: "/qa/tone.wav".into(),
                    kind: MediaKind::Audio,
                    length: Some(doc_view::len(12.0)),
                    has_sound: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut ids = Vec::new();
        for start in [0.0, 1.0, 2.0, 6.0] {
            let mut item = Item::new(
                lane,
                doc_view::tick(start),
                doc_view::len(1.0),
                Content::Media(MediaCut::whole(media)),
            );
            if ids.is_empty() {
                item.sound.fade_out = doc_view::dur(0.01);
            }
            let id = draft.mint().unwrap();
            draft.items.insert(id, item).unwrap();
            ids.push(id);
        }
        (draft.commit().unwrap().into_document(), ids)
    }

    #[test]
    fn selected_edits_preserve_long_fades_and_are_one_undo_step() {
        let (before, ids) = project();
        let mut history: History<Model, Command, ()> =
            History::new(before.clone(), Budget::default());
        let review = Review::capture(history.current(), |_| false);
        assert_eq!(
            review.joins.iter().map(|join| join.at).collect::<Vec<_>>(),
            [1.0, 2.0]
        );
        let edit = review.fades(history.current(), &[0, 1], |_| false).unwrap();
        let result = commands::run(history.current(), &edit, Origin(0)).unwrap();
        history
            .record(result.commit.unwrap(), Entry::new(vec![edit], (), ()))
            .unwrap();
        let sound = |index: usize| &doc_view::item(history.current(), ids[index]).unwrap().sound;
        let fade = doc_view::dur(FADE);
        assert_eq!(sound(0).fade_out, doc_view::dur(0.01));
        assert_eq!(sound(1).fade_in, fade);
        assert_eq!(sound(1).fade_out, fade);
        assert_eq!(sound(2).fade_in, fade);
        assert_eq!(sound(3).fade_in, TickDur::ZERO);
        assert!(history.undo().is_some());
        assert!(history.current().same_content(&before));
        assert!(!history.can_undo());
    }

    #[test]
    fn changing_either_clip_or_lock_refuses_the_plan() {
        let (project, ids) = project();
        let review = Review::capture(&project, |_| false);
        assert_eq!(
            review.fades(&project, &[0], |_| true),
            Err(FadeError::TrackLocked)
        );
        let mut draft = project.begin("Move source", Origin(0));
        draft
            .items
            .update(ids[1], |item| item.offset = doc_view::tick(1.0))
            .unwrap();
        let project = draft.commit().unwrap().into_document();
        assert_eq!(
            review.fades(&project, &[0], |_| false),
            Err(FadeError::ProjectChanged)
        );
    }
}
