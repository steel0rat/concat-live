// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use concat_doc::{
    commands::{Command, KeyProperty},
    model::{Ease, Frame, Item, ItemId, Media, MediaId, SequenceId},
};
use concat_export::ExportClip;
use concat_host::object_follow::{
    self, FollowError, FollowRequest, FollowResult, FollowSample, ObjectOffset, ObjectRegion,
};
use slint::ComponentHandle;

use crate::doc_view::{self, Kind};
use crate::format::frames_timecode;
use crate::host::{self, project_epoch};
use crate::i18n::{t, tf};
use crate::studio::Studio;
use crate::ui::{App, ObjectFollowUi};

#[derive(Default)]
pub(crate) struct ObjectFollowState {
    selecting: Option<Target>,
    job: Option<Arc<AtomicBool>>,
    progress: f32,
}

impl ObjectFollowState {
    fn cancel(&mut self) {
        self.selecting = None;
        if let Some(job) = self.job.take() {
            job.store(true, Ordering::Relaxed);
        }
        self.progress = 0.0;
    }

    fn has_job(&self, token: &Arc<AtomicBool>) -> bool {
        self.job.as_ref().is_some_and(|job| Arc::ptr_eq(job, token))
    }
}

impl Drop for ObjectFollowState {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Target {
    sequence: SequenceId,
    video: Frame,
    graphic: (ItemId, Arc<Item>),
    subject: (ItemId, Arc<Item>),
    media: (MediaId, Arc<Media>),
    scene: Arc<Vec<ExportClip>>,
    start: f64,
    end: f64,
}

struct Selection<'a> {
    sequence: SequenceId,
    graphic: (ItemId, &'a Arc<Item>),
    subject: (ItemId, &'a Arc<Item>),
    media: (MediaId, &'a Arc<Media>),
}

fn available(studio: &Studio) -> Option<Selection<'_>> {
    studio.session.as_ref()?;
    if studio.voiceover.recording() {
        return None;
    }
    let [selected] = studio.selection.as_slice() else {
        return None;
    };
    let doc = studio.doc();
    let sequence = doc_view::showing(doc)?;
    let time = doc_view::tick(f64::from(studio.playhead));
    let graphic_id = doc_view::parse(selected)?;
    let graphic = doc.items.get(graphic_id)?;
    let lane = doc_view::lane(doc, graphic.lane)?;
    if lane.sequence != sequence
        || !lane.visible
        || studio.lane_locked(graphic.lane)
        || !matches!(
            doc_view::kind(doc, graphic),
            Kind::Text | Kind::Shape | Kind::Image
        )
        || time < graphic.start
        || time >= doc_view::end(graphic)
    {
        return None;
    }
    let (subject, media) = doc
        .lanes
        .index()
        .of(sequence)
        .filter(|(id, order)| {
            *order > &lane.order && doc_view::lane(doc, *id).is_some_and(|lane| lane.visible)
        })
        .flat_map(|(id, _)| doc.items.index().on_lane(id))
        .filter(|(_, start, end)| *start <= time && time < *end)
        .find_map(|(id, _, _)| {
            let item = doc.items.get(id)?;
            if doc_view::kind(doc, item) != Kind::Video {
                return None;
            }
            let media_id = doc_view::media_id(item)?;
            let media = doc.media.get(media_id)?;
            (!media.placeholder && !media.path.is_empty())
                .then_some(((id, item), (media_id, media)))
        })?;
    Some(Selection {
        sequence,
        graphic: (graphic_id, graphic),
        subject,
        media,
    })
}

impl Target {
    fn at_anchor(&self, studio: &Studio) -> bool {
        studio.source.is_none()
            && (self.start - studio.preview_time()).abs() <= 1e-6
            && self.still_matches(studio)
    }

    fn still_matches(&self, studio: &Studio) -> bool {
        let doc = studio.doc();
        let Some(sequence) = doc_view::sequence(doc) else {
            return false;
        };
        if doc_view::showing(doc) != Some(self.sequence)
            || sequence.frame != self.video
            || studio.lane_locked(self.graphic.1.lane)
            || doc.items.get(self.graphic.0) != Some(&self.graphic.1)
            || doc.items.get(self.subject.0) != Some(&self.subject.1)
            || doc.media.get(self.media.0) != Some(&self.media.1)
        {
            return false;
        }
        doc_view::lane(doc, self.graphic.1.lane)
            .zip(doc_view::lane(doc, self.subject.1.lane))
            .is_some_and(|(graphic, subject)| {
                graphic.visible && subject.visible && graphic.order < subject.order
            })
    }
}

pub(crate) fn selecting_preview(studio: &Studio) -> Option<(Arc<Vec<ExportClip>>, Frame)> {
    let target = studio.object_follow.selecting.as_ref()?;
    target
        .at_anchor(studio)
        .then(|| (Arc::clone(&target.scene), target.video.clone()))
}

pub(crate) fn begin(studio: &mut Studio) {
    if studio.object_follow.job.is_some() || studio.object_follow.selecting.is_some() {
        return;
    }
    let Some(selection) = available(studio) else {
        studio.notify(&t("objectFollow.chooseClips"), true);
        return;
    };
    let Some(session) = studio.session.as_ref() else {
        return;
    };
    let scene = concat_export::flatten::clips_of(
        studio.doc(),
        selection.sequence,
        Some(&[selection.subject.0]),
        Some(Path::new(session.path())),
    );
    if scene.is_empty() {
        studio.notify(&t("objectFollow.chooseClips"), true);
        return;
    }
    let target = Target {
        sequence: selection.sequence,
        video: session.frame(),
        graphic: (selection.graphic.0, Arc::clone(selection.graphic.1)),
        subject: (selection.subject.0, Arc::clone(selection.subject.1)),
        media: (selection.media.0, Arc::clone(selection.media.1)),
        scene: Arc::new(scene),
        start: f64::from(studio.playhead),
        end: doc_view::end_s(selection.graphic.1).min(doc_view::end_s(selection.subject.1)),
    };
    studio.stop_glide();
    studio.pause();
    studio.end_hover();
    studio.close_source();
    studio.object_follow.selecting = Some(target);
    studio.request_preview();
}

pub(crate) fn cancel(studio: &mut Studio) {
    let was_selecting = studio.object_follow.selecting.is_some();
    studio.object_follow.cancel();
    if was_selecting {
        studio.request_preview();
    }
}

pub(crate) fn choose_region(studio: &mut Studio, x1: f32, y1: f32, x2: f32, y2: f32) {
    let Some(region) =
        ObjectRegion::new(f64::from(x1), f64::from(y1), f64::from(x2), f64::from(y2))
    else {
        return;
    };
    let Some(target) = studio.object_follow.selecting.take() else {
        return;
    };
    studio.request_preview();
    if !target.at_anchor(studio) {
        studio.notify(&t("objectFollow.editChanged"), true);
        return;
    }
    let request = FollowRequest {
        clip: target.scene[0].clone(),
        video: target.video.clone(),
        region,
        start: target.start,
        end: target.end,
    };
    let epoch = project_epoch();
    let job = Arc::new(AtomicBool::new(false));
    studio.object_follow.job = Some(Arc::clone(&job));
    studio.object_follow.progress = 0.0;
    let worker = Arc::clone(&job);
    host::spawn_long_in_project(
        move || {
            object_follow::analyse(&request, &worker, |progress| {
                let token = Arc::clone(&worker);
                host::on_ui_in_project(epoch, move |studio, _, _| {
                    if studio.object_follow.has_job(&token) {
                        studio.object_follow.progress = progress;
                    }
                });
            })
        },
        move |studio, _, _, result| {
            if studio.object_follow.has_job(&job) {
                studio.object_follow.job = None;
                studio.object_follow.progress = 0.0;
                finish(studio, target, result);
            }
        },
    );
}

fn finish(studio: &mut Studio, target: Target, result: Result<FollowResult, FollowError>) {
    let result = match result {
        Ok(result) => result,
        Err(FollowError::Cancelled) => return,
        Err(FollowError::NoInterval) => {
            studio.notify(&t("objectFollow.noInterval"), true);
            return;
        }
        Err(FollowError::NoFeatures) => {
            studio.notify(&t("objectFollow.noFeatures"), true);
            return;
        }
        Err(FollowError::ReadFrame(error)) => {
            log::warn!("object tracking: could not read a frame: {error}");
            studio.notify(&t("objectFollow.readFailed"), true);
            return;
        }
    };
    if !target.still_matches(studio) {
        studio.notify(&t("objectFollow.editChanged"), true);
        return;
    }
    let lost = result
        .lost_at
        .map(|time| frames_timecode(time as f32, target.video.rate.display_per_second() as f32));
    let commands = offset_keys(target.graphic.0, &target.graphic.1, &result.samples);
    if commands.is_empty() {
        let message = lost.as_ref().map_or_else(
            || t("objectFollow.noInterval"),
            |time| tf("objectFollow.lostBeforeKeys", &[time]),
        );
        studio.notify(&message, true);
        return;
    }
    if studio.try_apply(Command::Batch { commands }).is_err() {
        studio.notify(&t("objectFollow.applyFailed"), true);
        return;
    }
    let message = lost.as_ref().map_or_else(
        || t("objectFollow.finished"),
        |time| tf("objectFollow.partial", &[time]),
    );
    studio.notify(&message, false);
}

fn offset_keys(id: ItemId, graphic: &Item, samples: &[FollowSample]) -> Vec<Command> {
    if samples.len() < 2 {
        return Vec::new();
    }
    let content_at =
        |sample: &FollowSample| doc_view::content_at(graphic, doc_view::tick(sample.time));
    let first = content_at(&samples[0]);
    let last = content_at(&samples[samples.len() - 1]);
    let in_range = |at| first <= at && at <= last;
    let mut commands = Vec::new();
    for (property, number) in [
        (KeyProperty::OffsetX, &graphic.picture.offset_x),
        (KeyProperty::OffsetY, &graphic.picture.offset_y),
    ] {
        let mut moments: Vec<_> = samples
            .iter()
            .filter_map(|sample| {
                let at = content_at(sample);
                let at = doc_view::key_near(&number.keys, at).map_or(at, |key| key.at);
                in_range(at).then_some(at)
            })
            .chain(
                number
                    .keys
                    .iter()
                    .map(|key| key.at)
                    .filter(|at| in_range(*at)),
            )
            .collect();
        moments.sort_unstable();
        moments.dedup();
        for at in moments {
            let seconds = doc_view::secs(doc_view::timeline_at(graphic, at));
            let offset = offset_at(samples, seconds);
            let delta = if property == KeyProperty::OffsetX {
                offset.x
            } else {
                offset.y
            };
            let ease =
                doc_view::key_near(&number.keys, at).map_or(Ease::LINEAR, |key| key.ease.clone());
            commands.push(Command::SetClipKey {
                item: id,
                property,
                at,
                value: doc_view::value_at(number, at) + delta,
                ease,
            });
        }
    }
    commands
}

fn offset_at(samples: &[FollowSample], seconds: f64) -> ObjectOffset {
    let right = samples
        .partition_point(|sample| sample.time < seconds)
        .clamp(1, samples.len() - 1);
    let a = samples[right - 1];
    let b = samples[right];
    let fraction = ((seconds - a.time) / (b.time - a.time)).clamp(0.0, 1.0);
    ObjectOffset {
        x: a.offset.x + (b.offset.x - a.offset.x) * fraction,
        y: a.offset.y + (b.offset.y - a.offset.y) * fraction,
    }
}

pub(crate) fn publish(studio: &Studio, app: &App) {
    let ui = app.global::<ObjectFollowUi>();
    ui.set_can_start(available(studio).is_some());
    ui.set_selecting(studio.object_follow.selecting.is_some());
    ui.set_running(studio.object_follow.job.is_some());
    ui.set_progress(studio.object_follow.progress);
}

#[cfg(test)]
mod tests {
    use concat_host::session::{ProjectSettings, Session};

    use super::*;

    #[test]
    fn applies_both_axes_to_an_existing_graphic_and_undoes_them_in_one_step() {
        let folder =
            std::env::temp_dir().join(format!("concat-object-follow-{}", std::process::id()));
        let mut editor = Session::open(
            folder.to_str().unwrap(),
            ProjectSettings {
                name: "Tracking".into(),
                frame: Frame::hd(),
            },
        )
        .unwrap();
        let id = editor
            .apply(&Command::AddShapeClip {
                lane: None,
                above: false,
                start: doc_view::tick(1.0),
                len: Some(doc_view::len(4.0)),
                style: None,
                name: "Label".into(),
            })
            .unwrap()
            .applied
            .created
            .unwrap()
            .typed::<ItemId>()
            .unwrap();
        let before = editor.document();
        let graphic = before.items.get(id).unwrap();
        let midway = doc_view::at_share(graphic, 0.5);
        let quarter = doc_view::at_share(graphic, 0.25);
        let three_quarters = doc_view::at_share(graphic, 0.75);
        let manual_ease = doc_view::ease_of([0.42, 0.0, 0.58, 1.0]);
        editor
            .apply(&Command::SetClipKey {
                item: id,
                property: KeyProperty::OffsetX,
                at: midway,
                value: 0.2,
                ease: manual_ease.clone(),
            })
            .unwrap();
        editor
            .apply(&Command::SetClipKey {
                item: id,
                property: KeyProperty::Scale,
                at: quarter,
                value: 1.1,
                ease: Ease::LINEAR,
            })
            .unwrap();
        let before = editor.document();
        let original = before.items.get(id).unwrap();
        let path = [
            FollowSample {
                time: 2.0,
                offset: ObjectOffset::default(),
            },
            FollowSample {
                time: 4.0,
                offset: ObjectOffset { x: -0.1, y: 0.04 },
            },
        ];
        editor
            .apply(&Command::Batch {
                commands: offset_keys(id, original, &path),
            })
            .unwrap();
        let after = editor.document();
        let picture = &after.items.get(id).unwrap().picture;
        assert!((doc_view::value_at(&picture.offset_x, midway) - 0.15).abs() < 1e-9);
        assert!((doc_view::value_at(&picture.offset_y, three_quarters) - 0.04).abs() < 1e-9);
        let manual = doc_view::key_near(&picture.offset_x.keys, midway).unwrap();
        assert_eq!(manual.ease, manual_ease);
        assert_eq!(doc_view::value_at(&picture.scale, quarter), 1.1);
        editor.undo().unwrap();
        assert_eq!(editor.document().items.get(id), Some(original));
    }
}
