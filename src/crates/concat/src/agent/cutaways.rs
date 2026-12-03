// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat Live contributors

use std::collections::BTreeSet;
use std::path::Path;

use concat_doc::model::{Content, Item, MediaId, MediaKind, Model};

use crate::doc_view::{self, Kind};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CutawayError {
    SelectCaption,
    NoMedia,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CutawayBrief<'a> {
    timeline_id: String,
    caption_id: String,
    caption: String,
    caption_start: f64,
    caption_end: f64,
    candidates: Vec<Candidate<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Candidate<'a> {
    media_id: MediaId,
    name: &'a str,
    kind: &'static str,
    source_duration: Option<f64>,
    source_in: f64,
    timeline_in: f64,
    duration: f64,
}

impl<'a> CutawayBrief<'a> {
    pub(super) fn capture(
        project: &'a Model,
        selection: &[String],
        folder: &Path,
    ) -> Result<Self, CutawayError> {
        let timeline = doc_view::showing(project).ok_or(CutawayError::SelectCaption)?;
        let (caption, caption_text) =
            selected_caption(project, selection).ok_or(CutawayError::SelectCaption)?;

        let start = doc_view::start_s(caption);
        let end = doc_view::end_s(caption);
        let frame = 1.0 / doc_view::rate(project);
        if !start.is_finite() || start < 0.0 || !end.is_finite() || end - start < frame {
            return Err(CutawayError::SelectCaption);
        }

        let words = keywords(caption_text);
        let on_screen: BTreeSet<MediaId> = doc_view::items_of(project, timeline)
            .into_iter()
            .filter(|(_, clip)| matches!(doc_view::kind(project, clip), Kind::Video | Kind::Image))
            .filter(|(_, clip)| doc_view::start_s(clip) < end && doc_view::end_s(clip) > start)
            .filter_map(|(_, clip)| match &clip.content {
                Content::Media(cut) => Some(cut.media),
                _ => None,
            })
            .collect();
        let mut candidates = doc_view::bin(project)
            .filter(|(_, item)| !item.placeholder && !item.path.is_empty())
            .filter(|(id, _)| !on_screen.contains(id))
            .filter_map(|(id, item)| {
                let preferred = 3.0_f64.min(end - start);
                let (duration, available, kind) = match item.kind {
                    MediaKind::Image => (preferred, None, "image"),
                    MediaKind::Video => {
                        let available = item
                            .length
                            .map(doc_view::len_secs)
                            .filter(|d| *d >= frame)?;
                        (preferred.min(available), Some(available), "video")
                    }
                    MediaKind::Audio | MediaKind::Unknown(_) => return None,
                };
                let filename = Path::new(&item.name);
                let stem = filename
                    .file_stem()
                    .and_then(|word| word.to_str())
                    .unwrap_or(&item.name);
                let score = words.intersection(&keywords(stem)).count();
                Some((
                    score,
                    Candidate {
                        media_id: id,
                        name: &item.name,
                        kind,
                        source_duration: available,
                        source_in: 0.0,
                        timeline_in: start + ((end - start) - duration) * 0.5,
                        duration,
                    },
                    item.path.as_str(),
                ))
            })
            .collect::<Vec<_>>();
        candidates.sort_by(|(left_score, left, _), (right_score, right, _)| {
            right_score
                .cmp(left_score)
                .then_with(|| right.duration.total_cmp(&left.duration))
                .then_with(|| left.name.cmp(right.name))
                .then_with(|| left.media_id.cmp(&right.media_id))
        });
        let candidates = candidates
            .into_iter()
            .filter(|(_, _, path)| folder.join(path).is_file())
            .take(16)
            .map(|(_, candidate, _)| candidate)
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Err(CutawayError::NoMedia);
        }

        Ok(Self {
            timeline_id: timeline.to_string(),
            caption_id: selection[0].clone(),
            caption: caption_text.chars().take(2400).collect(),
            caption_start: start,
            caption_end: end,
            candidates,
        })
    }
}

pub(super) fn selected_caption<'a>(
    project: &'a Model,
    selection: &[String],
) -> Option<(&'a Item, &'a str)> {
    let [selected] = selection else {
        return None;
    };
    let caption = doc_view::item_by(project, selected)?;
    if doc_view::sequence_of(project, caption) != doc_view::showing(project) {
        return None;
    }
    let Content::Title(title) = &caption.content else {
        return None;
    };
    let text = title.content.trim();
    (!text.is_empty()).then_some((caption, text))
}

fn keywords(text: &str) -> BTreeSet<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.chars().count() >= 3)
        .map(|word| word.to_lowercase().replace('ё', "е"))
        .collect()
}

#[cfg(test)]
mod tests {
    use concat_doc::model::{Frame, Lane, Media, MediaCut, OrderKey, Sequence, Title};

    use super::*;

    fn fixture() -> Model {
        let mut model = Model::default();
        let sequence = "tl1".parse().unwrap();
        let lane = "t1".parse().unwrap();
        model
            .sequences
            .insert(sequence, Sequence::new("Film", Frame::hd()))
            .unwrap();
        model
            .lanes
            .insert(lane, Lane::new(sequence, OrderKey::middle()))
            .unwrap();
        model.view.showing = Some(sequence);
        let title = Title {
            content: "Утром мы увидели маяк.".into(),
            ..Title::default()
        };
        model
            .items
            .insert(
                "c1".parse().unwrap(),
                Item::new(
                    lane,
                    doc_view::tick(17.0),
                    doc_view::len(6.0),
                    Content::Title(title),
                ),
            )
            .unwrap();
        model
    }

    #[test]
    fn ranks_relevant_files_with_real_ranges_and_keeps_the_caption_intact() {
        let mut project = fixture();
        let path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for (id, name, kind, duration) in [
            ("m1", "Маяк_панорама.mp4", MediaKind::Video, Some(1.5)),
            ("m2", "pier.jpg", MediaKind::Image, None),
            ("m3", "Маяк.wav", MediaKind::Audio, Some(50.0)),
            ("m4", "Маяк_на_экране.mp4", MediaKind::Video, Some(50.0)),
            ("m5", "without_duration.mp4", MediaKind::Video, None),
        ] {
            project
                .media
                .insert(
                    id.parse().unwrap(),
                    Media {
                        name: name.into(),
                        kind,
                        length: duration.map(doc_view::len),
                        path: path.clone(),
                        ..Media::default()
                    },
                )
                .unwrap();
        }
        let sequence = doc_view::showing(&project).unwrap();
        let lane = "t2".parse().unwrap();
        let first = OrderKey::middle();
        let above = OrderKey::between(Some(&first), None).unwrap();
        project
            .lanes
            .insert(lane, Lane::new(sequence, above))
            .unwrap();
        project
            .items
            .insert(
                "c2".parse().unwrap(),
                Item::new(
                    lane,
                    doc_view::tick(10.0),
                    doc_view::len(30.0),
                    Content::Media(MediaCut::whole("m4".parse().unwrap())),
                ),
            )
            .unwrap();
        let selection = vec!["c1".into()];
        let brief = CutawayBrief::capture(&project, &selection, Path::new("/")).unwrap();
        assert_eq!(brief.caption, "Утром мы увидели маяк.");
        assert_eq!(brief.candidates.len(), 2);
        assert_eq!(brief.candidates[0].media_id.to_string(), "m1");
        assert_eq!(brief.candidates[0].duration, 1.5);
        assert_eq!(brief.candidates[0].timeline_in, 19.25);
        assert_eq!(brief.candidates[1].media_id.to_string(), "m2");
        assert_eq!(brief.candidates[1].duration, 3.0);
    }

    #[test]
    fn requires_one_nonempty_caption_and_an_existing_candidate() {
        let project = fixture();
        let folder = Path::new("/");
        assert_eq!(
            CutawayBrief::capture(&project, &[], folder).err(),
            Some(CutawayError::SelectCaption)
        );
        assert_eq!(
            CutawayBrief::capture(&project, &["c1".into()], folder).err(),
            Some(CutawayError::NoMedia)
        );
    }
}
