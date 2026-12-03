// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat Live contributors

//! Regression coverage for edits carried over to the document model.

mod fixture;

use concat_doc::commands::{self, ClipMove, ClipPause, Command, blocks::Block};
use concat_doc::model::{Content, Item, Model, TimeMap, Title};
use concat_doc::sections::{Section, SectionAnchor, SectionTiming, publication_chapters};
use concat_doc::{Budget, Entry, History, Origin, file, srt};
use fixture::{at, cut, fixture, len, place};

fn record(history: &mut History<Model, Command, ()>, command: Command) {
    let outcome = commands::run(history.current(), &command, Origin(0)).expect("command is valid");
    let commit = outcome.commit.expect("the edit changed the document");
    history
        .record(commit, Entry::new(vec![command], (), ()))
        .expect("the commit is current");
}

#[test]
fn section_anchors_follow_moved_clips_and_round_trip_with_undo() {
    let mut fx = fixture();
    place(&mut fx.doc, cut(fx.low, 0.0, 5.0, fx.video));
    let second = place(&mut fx.doc, cut(fx.low, 5.0, 5.0, fx.video));
    let sections = vec![
        Section {
            id: 1,
            name: " Начало ".into(),
            anchor: SectionAnchor::Time { at: 0.0 },
            planned: Some(5.0),
        },
        Section {
            id: 2,
            name: "Монтаж".into(),
            anchor: SectionAnchor::Clip {
                clip_id: second.to_string(),
                offset: 0.0,
                fallback: 5.0,
            },
            planned: Some(5.0),
        },
    ];
    let mut history = History::new(fx.doc.clone(), Budget::default());
    record(
        &mut history,
        Command::SetTimelineSections {
            sequence: fx.seq,
            sections,
        },
    );
    let row = history.current().sequences.get(fx.seq).unwrap();
    let timings = SectionTiming::on_timeline(&row.sections, history.current(), fx.seq);
    assert_eq!(
        publication_chapters(&timings).unwrap(),
        [(0, "Начало"), (5, "Монтаж")]
    );
    let moves = vec![ClipMove {
        item: second,
        start: at(7.5),
        lane: None,
    }];
    record(&mut history, Command::MoveClips { moves });
    let bytes = file::write(history.current());
    let saved = file::read(bytes.as_bytes()).unwrap();
    let row = saved.document.sequences.get(fx.seq).unwrap();
    let timings = SectionTiming::on_timeline(&row.sections, &saved.document, fx.seq);
    assert_eq!(timings[0].duration(), 7.5);
    assert_eq!(
        publication_chapters(&timings).unwrap(),
        [(0, "Начало"), (7, "Монтаж")]
    );
    history.undo().unwrap();
    history.undo().unwrap();
    assert!(history.current().same_content(&fx.doc));
    history.redo().unwrap();
    assert_eq!(
        history
            .current()
            .sequences
            .get(fx.seq)
            .unwrap()
            .sections
            .len(),
        2
    );
}

#[test]
fn a_montage_block_saves_only_the_captured_caption_with_its_translation() {
    let mut fx = fixture();
    let mut titles = Vec::new();
    for (time, words) in [(2.0, "Фрагмент"), (6.0, "Другая часть сцены")] {
        let title = Title {
            content: words.into(),
            ..Title::default()
        };
        titles.push(place(
            &mut fx.doc,
            Item::new(fx.high, at(time), len(1.0), Content::Title(title)),
        ));
    }
    let cues = [
        srt::Cue {
            start: at(2.0),
            end: at(3.0),
            text: "Reusable".into(),
        },
        srt::Cue {
            start: at(6.0),
            end: at(7.0),
            text: "Elsewhere".into(),
        },
    ];
    let (source, _) = commands::made(
        &fx.doc,
        &Command::ImportCaptionTranslation {
            sequence: fx.seq,
            lane: fx.high,
            language: "en".into(),
            srt: srt::write(&cues),
        },
    )
    .unwrap();
    assert_eq!(
        source
            .sequences
            .get(fx.seq)
            .unwrap()
            .caption_translations
            .export(&source, fx.high, Some("en"))
            .unwrap(),
        cues
    );
    let block = Block::capture(&source, &titles[..1]).unwrap();
    assert_eq!(block.clip_count(), 1);
    let block = Block::from_document(&block.document()).unwrap();

    let destination = fixture();
    let (after, applied) = commands::made(
        &destination.doc,
        &Command::InsertBlock {
            block: Box::new(block),
            start: at(9.5),
        },
    )
    .unwrap();
    let placed = applied.selection.unwrap()[0];
    let clip = after.items.get(placed).unwrap();
    assert_eq!((clip.start, clip.start + clip.len), (at(9.5), at(10.5)));
    let translations = &after
        .sequences
        .get(destination.seq)
        .unwrap()
        .caption_translations;
    assert_eq!(
        translations.export(&after, clip.lane, Some("en")).unwrap(),
        [srt::Cue {
            start: at(9.5),
            end: at(10.5),
            text: "Reusable".into()
        }]
    );
}

#[test]
fn a_montage_block_can_reuse_multiple_files_of_one_font_family() {
    let font = |family: &str, path: &str| Command::AddFont {
        family: family.into(),
        path: path.into(),
    };
    let add_family = |family: &str| Command::Batch {
        commands: vec![font(family, "regular.ttf"), font(family, "bold.ttf")],
    };
    let mut fx = fixture();
    let title = Title {
        content: "Title".into(),
        font_family: "Inter".into(),
        ..Title::default()
    };
    let id = place(
        &mut fx.doc,
        Item::new(fx.high, at(0.0), len(1.0), Content::Title(title)),
    );
    let (source, _) = commands::made(&fx.doc, &add_family("Inter")).unwrap();
    let block = Block::capture(&source, &[id]).unwrap();
    assert_eq!(block.model().fonts.len(), 2);

    let (destination, _) = commands::made(&fixture().doc, &add_family("'Inter'")).unwrap();
    let command = Command::InsertBlock {
        block: Box::new(block),
        start: at(1.0),
    };
    let (placed, _) = commands::made(&destination, &command).unwrap();
    assert_eq!(placed.fonts, destination.fonts);

    let (conflicting, _) = commands::made(&destination, &font("Inter", "different.ttf")).unwrap();
    let refused = commands::made(&conflicting, &command).unwrap_err();
    assert!(refused.to_string().contains("FontConflict"));
}

#[test]
fn placing_source_ranges_keeps_in_points_and_rejects_the_whole_invalid_run() {
    let mut fx = fixture();
    let original = place(&mut fx.doc, cut(fx.low, 0.0, 10.0, fx.video));
    let before = fx.doc.clone();
    let mut history = History::new(fx.doc, Budget::default());
    record(
        &mut history,
        Command::AddSourceRanges {
            media: fx.video,
            ranges: vec![[at(6.25), at(7.0)], [at(1.5), at(2.75)]],
            start: at(2.0),
        },
    );
    let current = history.current();
    let mut made: Vec<_> = current
        .items
        .iter()
        .filter(|(id, _)| *id != original)
        .map(|(_, item)| item)
        .collect();
    made.sort_unstable_by_key(|item| item.start);
    assert_eq!(made.len(), 2);
    assert_eq!(made[0].lane, made[1].lane);
    assert_ne!(made[0].lane, fx.low);
    for (clip, (start, span, expected_source)) in
        made.into_iter().zip([(2.0, 0.75, 6.25), (2.75, 1.25, 1.5)])
    {
        let Content::Media(cut) = &clip.content else {
            panic!("a source cut")
        };
        assert!(
            matches!(cut.time, TimeMap::Linear { src_in, .. } if src_in == at(expected_source))
        );
        assert_eq!((clip.start, clip.len), (at(start), len(span)));
    }
    history.undo().unwrap();
    assert!(history.current().same_content(&before));
    assert!(
        commands::made(
            &before,
            &Command::AddSourceRanges {
                media: fx.video,
                ranges: vec![[at(1.0), at(2.0)], [at(9.5), at(10.01)]],
                start: at(0.0),
            }
        )
        .is_err()
    );
}

#[test]
fn trimming_pauses_keeps_source_continuity_the_outside_and_undo() {
    let mut fx = fixture();
    let id = place(&mut fx.doc, cut(fx.low, 0.0, 10.0, fx.video));
    let next = place(&mut fx.doc, cut(fx.low, 12.0, 1.0, fx.video));
    let mut history = History::new(fx.doc.clone(), Budget::default());
    record(
        &mut history,
        Command::TrimClipPauses {
            sequence: fx.seq,
            cuts: vec![ClipPause {
                item: id,
                start: at(2.0),
                end: at(3.0),
            }],
            scope_end: Some(at(8.0)),
        },
    );
    let model = history.current();
    let pieces: Vec<_> = model.items.index().on_lane(fx.low).collect();
    assert_eq!(pieces.len(), 4);
    assert_eq!(pieces[0], (id, at(0.0), at(2.0)));
    let later = model.items.get(pieces[1].0).unwrap();
    assert_eq!(
        (later.start, later.len, later.offset),
        (at(2.0), len(5.0), at(3.0))
    );
    let outside = model.items.get(pieces[2].0).unwrap();
    assert_eq!(
        (outside.start, outside.len, outside.offset),
        (at(8.0), len(2.0), at(8.0))
    );
    assert_eq!(pieces[3], (next, at(12.0), at(13.0)));
    history.undo().unwrap();
    assert!(history.current().same_content(&fx.doc));
}
