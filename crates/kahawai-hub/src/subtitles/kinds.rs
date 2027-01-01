//! What a subtitle track is for, when its file does not say.
//!
//! The probe reads forced / hearing-impaired off the container's flags and the
//! track's name (`SubtitleVariant`). Plenty of files carry neither: three
//! tracks that all read "English, PGS", of which one is four lines of Elvish.
//! By the time anyone looks, the hub holds what those tracks SAY, as extracted
//! text, OCR answers and display sets, and that settles most of them.
//!
//! Measured on a real library (2,459 files with several tracks in one
//! language), the files' own labels being the answer key:
//!
//! - **Forced** is a matter of length. A labelled forced track has a median 2%
//!   of the entries of the longest track beside it. Up to [`FORCED_MAX`] nearly
//!   everything is one; above it come whole programmes with little dialogue,
//!   hence [`PROGRAMME_MIN`] as well. A styled script has a line for every frame
//!   of a moving sign, so beside one a track must also be short in itself.
//! - **Hearing impaired** is a matter of wording: `[door slams]`. At
//!   [`SOUNDS_MIN`] of the lines, and at least twice as often as in another
//!   track beside it, that finds 95% of the labelled ones and wrongly takes
//!   15 of 2,402 others. Signs are bracketed too, so it takes a track at least
//!   half as long as that other one.
//! - Length says something about that in **English only**: there the longer of
//!   two is the SDH one in 1,526 labelled pairs and the shorter in 4. Elsewhere
//!   two full tracks are two regions' translations. It is the fallback while
//!   the wording is not known (no OCR model, or no answer yet).
//!
//! These are findings, not facts: they never reach the stored probe, never
//! override what a file declares, and a listing marks them (`guessed`).
//!
//! Nor are they stored. Working them out costs reading the text of the tracks
//! that share a language with another, a few milliseconds and only when a
//! source's listing is made; a cache of the findings would need invalidating
//! whenever an extraction or an OCR answer lands. The one expensive part is
//! counting a picture track's display sets (up to half a second for a disc
//! with forty of them), and that number never changes for a source revision,
//! so it is kept beside them: see [`keep_count`].

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::tracks::{Track, is_image_format};

/// What the hub worked out about one track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Finding {
    Forced,
    HearingImpaired,
    /// It holds nothing at all, and another track in its language does.
    Empty,
}

/// By track id, and only for tracks there is something to say about.
pub(crate) type Findings = HashMap<i64, Finding>;

/// A forced track has at most this share of the longest track's lines.
const FORCED_MAX: f64 = 0.15;
/// And that track is a programme's worth of them.
const PROGRAMME_MIN: usize = 100;
/// The share of lines that describe a sound in a track that does so.
const SOUNDS_MIN: f64 = 0.03;
/// Fewer lines than this say nothing about the share.
const WORDED_MIN: usize = 20;
/// How much longer the SDH one of two English tracks is, at least.
const ENGLISH_LONGER: f64 = 1.05;

/// What a track's stored artifacts show.
#[derive(Debug, Clone, Default)]
struct Facts {
    language: String,
    image: bool,
    /// An ASS script, whose lines are not all dialogue.
    styled: bool,
    /// The file says what it is, one way or another.
    forced: bool,
    hearing_impaired: bool,
    commentary: bool,
    /// Lines shown. `None` until something has been extracted.
    lines: Option<usize>,
    /// The text, where there is any: how many cues, and how many of them
    /// describe a sound. For pictures that is what OCR made of them, which
    /// can be far fewer than there are, so it never stands in for `lines`.
    words: Option<(usize, usize)>,
}

impl Facts {
    fn undeclared(&self) -> bool {
        !self.forced && !self.hearing_impaired && !self.commentary
    }
    fn len(&self) -> usize {
        self.lines.unwrap_or(0)
    }
    fn sound_share(&self) -> Option<f64> {
        let (cues, sounds) = self.words.filter(|(cues, _)| *cues >= WORDED_MIN)?;
        Some(sounds as f64 / cues as f64)
    }
}

/// The findings for one source's tracks, read from the artifacts in `dir`.
pub(crate) fn findings(dir: &Path, tracks: &[Track]) -> Findings {
    let mut languages: BTreeMap<String, Vec<&Track>> = BTreeMap::new();
    for track in tracks {
        // A sidecar is named by whoever put it there, and is read on demand
        // rather than kept; a download is one explicit choice.
        if track.origin == "embedded"
            && let Some(language) = language(track.language.as_deref())
        {
            languages.entry(language).or_default().push(track);
        }
    }
    let mut out = Findings::new();
    for (language, tracks) in languages {
        // Only a comparison says anything, so a lone track costs no read.
        if tracks.len() < 2 || tracks.iter().all(|t| t.variant != Default::default()) {
            continue;
        }
        let facts: Vec<Facts> = tracks.iter().map(|t| read(dir, t, &language)).collect();
        for (track, finding) in tracks.iter().zip(settle(&facts)) {
            if let Some(finding) = finding {
                out.insert(track.id, finding);
            }
        }
    }
    out
}

/// The primary subtag; `None` for a tag that names no one language.
fn language(tag: Option<&str>) -> Option<String> {
    let tag = tag?.to_ascii_lowercase();
    match tag.split(['-', '_']).next().unwrap_or_default() {
        "" | "und" | "mul" | "mis" | "zxx" => None,
        "eng" => Some("en".into()),
        primary => Some(primary.into()),
    }
}

/// Findings for the tracks of one language, in order.
fn settle(tracks: &[Facts]) -> Vec<Option<Finding>> {
    let mut out = vec![None; tracks.len()];
    let others = |at: usize| {
        tracks
            .iter()
            .enumerate()
            .filter(move |(i, t)| *i != at && !t.commentary)
    };
    for (i, track) in tracks.iter().enumerate() {
        if !track.undeclared() {
            continue;
        }
        let longest = others(i)
            .filter(|(_, t)| !t.forced)
            .map(|(_, t)| t)
            .max_by_key(|t| t.len());
        out[i] = match track.lines {
            Some(0) if others(i).any(|(_, t)| t.len() > 0) => Some(Finding::Empty),
            Some(lines)
                if lines > 0
                    && longest.is_some_and(|longest| {
                        longest.len() >= PROGRAMME_MIN
                            && lines as f64 <= FORCED_MAX * longest.len() as f64
                            && (lines < PROGRAMME_MIN || !longest.styled)
                    }) =>
            {
                Some(Finding::Forced)
            }
            _ => None,
        };
    }

    // The rest are whole programmes, and compared among themselves.
    let full: Vec<usize> = (0..tracks.len())
        .filter(|i| !tracks[*i].forced && !tracks[*i].commentary && out[*i].is_none())
        .collect();
    for &i in &full {
        if tracks[i].undeclared()
            && let Some(share) = tracks[i].sound_share().filter(|s| *s >= SOUNDS_MIN)
            && full.iter().any(|&other| {
                other != i
                    && tracks[i].len() * 2 >= tracks[other].len()
                    && tracks[other]
                        .sound_share()
                        .is_some_and(|plain| plain <= share / 2.0)
            })
        {
            out[i] = Some(Finding::HearingImpaired);
        }
    }

    let described = |out: &[Option<Finding>], i: usize| {
        tracks[i].hearing_impaired || out[i] == Some(Finding::HearingImpaired)
    };
    if tracks.iter().any(|t| t.language == "en") && !full.iter().any(|&i| described(&out, i)) {
        // Text with text and pictures with pictures: the two are not counted
        // alike. And only two of them, neither of which has been read.
        for image in [false, true] {
            let mut pair: Vec<usize> = full
                .iter()
                .copied()
                .filter(|&i| tracks[i].image == image)
                .collect();
            pair.sort_by_key(|&i| tracks[i].len());
            if let [shorter, longer] = pair[..]
                && tracks[shorter].len() > 0
                && [shorter, longer]
                    .iter()
                    .all(|&i| tracks[i].sound_share().is_none())
                && tracks[longer].len() as f64 >= ENGLISH_LONGER * tracks[shorter].len() as f64
            {
                out[longer] = Some(Finding::HearingImpaired);
            }
        }
    }
    out
}

/// Nothing stored yet, or nothing readable, is nothing known. Never an error:
/// a listing without a finding is the listing there was before.
fn read(dir: &Path, track: &Track, language: &str) -> Facts {
    let mut facts = Facts {
        language: language.into(),
        image: is_image_format(&track.format),
        styled: matches!(track.format.as_str(), "ass" | "ssa"),
        forced: track.variant.forced,
        hearing_impaired: track.variant.hearing_impaired,
        commentary: track.variant.commentary,
        ..Default::default()
    };
    let Some(stored) = stored(dir, track) else {
        return facts;
    };
    let words = |path: &Path| -> Option<(usize, usize)> {
        serde_json::from_slice::<Words>(&std::fs::read(path).ok()?)
            .inspect_err(|error| tracing::debug!(%error, path = %path.display(), "unreadable subtitle artifact"))
            .ok()
            .map(|w| (w.cues.len(), w.sounds()))
    };
    if facts.image {
        // PGS shows a line with one set and clears it with the next.
        facts.lines = count(&stored.with_extension("sets")).map(|sets| {
            if track.format == "pgs" {
                sets.div_ceil(2)
            } else {
                sets
            }
        });
        facts.words = super::catalogue::path(dir, track, "ocr.json")
            .ok()
            .and_then(|path| words(&path));
    } else {
        facts.words = words(&stored.with_extension("json"));
        facts.lines = facts.words.map(|(cues, _)| cues);
    }
    facts
}

/// Keep how many display sets a `.sets` file holds beside it. Written when one
/// lands, and on first use for those that landed before this existed. It shares
/// their directory, so whatever evicts a source's artifacts evicts it too.
pub(super) fn keep_count(sets: &Path, count: usize) -> anyhow::Result<()> {
    super::recovery::publish(&sets.with_extension("count"), count.to_string().as_bytes())
}

fn count(sets: &Path) -> Option<usize> {
    if let Some(kept) = std::fs::read_to_string(sets.with_extension("count"))
        .ok()
        .and_then(|n| n.parse().ok())
    {
        return Some(kept);
    }
    let count = kahawai_media::burnin::count_sets(sets).ok()?;
    if let Err(error) = keep_count(sets, count) {
        tracing::warn!(%error, path = %sets.display(), "keeping a subtitle track's length");
    }
    Some(count)
}

/// A track's extraction in the cache, its extension still to come.
fn stored(dir: &Path, track: &Track) -> Option<PathBuf> {
    let source = track.physical.as_ref()?;
    let key = if is_image_format(&track.format) {
        format!("i{}", track.stream_index?)
    } else {
        track.internal_key()
    };
    Some(dir.join(super::cache_key(
        &source.module_id,
        &source.collection_id,
        &source.root_token,
        &source.path_rel,
        &key,
        track.source_revision().ok()?,
    )))
}

/// The cues of an `Extracted`, without the script beside them.
#[derive(Deserialize)]
struct Words {
    cues: Vec<Line>,
}
#[derive(Deserialize)]
struct Line {
    text: String,
}
impl Words {
    fn sounds(&self) -> usize {
        self.cues
            .iter()
            .filter(|c| describes_sound(&c.text))
            .count()
    }
}

/// `[door slams]`, `(SCREAMS)`, `（音楽）`: something in brackets, markup aside.
fn describes_sound(text: &str) -> bool {
    let (mut markup, mut inside) = (None, None::<usize>);
    for c in text.chars() {
        if let Some(end) = markup {
            if c == end {
                markup = None;
            }
            continue;
        }
        match c {
            '{' => markup = Some('}'),
            '<' => markup = Some('>'),
            '[' | '(' | '（' | '【' if inside.is_none() => inside = Some(0),
            ']' | ')' | '）' | '】' => {
                if inside.take().is_some_and(|n| n >= 2) {
                    return true;
                }
            }
            _ => inside = inside.map(|n| n + 1),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worded(lines: usize, sounds: usize) -> Facts {
        Facts {
            language: "en".into(),
            lines: Some(lines),
            words: Some((lines, sounds)),
            ..Default::default()
        }
    }
    fn counted(lines: usize) -> Facts {
        Facts {
            words: None,
            image: true,
            ..worded(lines, 0)
        }
    }
    use Finding::{Empty, Forced, HearingImpaired};

    #[test]
    fn three_unlabelled_tracks_are_told_apart() {
        // The Rings of Power S02E03, as OCR read it.
        assert_eq!(
            settle(&[worded(4, 0), worded(542, 0), worded(626, 130)]),
            [Some(Forced), None, Some(HearingImpaired)]
        );
        // And with no OCR model installed.
        assert_eq!(
            settle(&[counted(4), counted(542), counted(626)]),
            [Some(Forced), None, Some(HearingImpaired)]
        );
    }

    #[test]
    fn a_short_programme_is_not_a_forced_track() {
        // I Am Groot: 12 lines of dialogue beside 69 with the sounds.
        assert_eq!(
            settle(&[worded(12, 0), worded(69, 50)])[0],
            None,
            "the other track is no programme's worth"
        );
        assert_eq!(settle(&[worded(80, 0), worded(480, 0)])[0], None);
    }

    #[test]
    fn a_styled_scripts_lines_are_not_all_dialogue() {
        let styled = Facts {
            styled: true,
            ..worded(5000, 0)
        };
        assert_eq!(settle(&[worded(350, 0), styled.clone()]), [None, None]);
        assert_eq!(settle(&[worded(14, 0), styled]), [Some(Forced), None]);
    }

    #[test]
    fn bracketed_signs_are_not_sounds() {
        assert_eq!(settle(&[worded(400, 0), worded(80, 60)]), [None, None]);
    }

    #[test]
    fn what_the_file_declares_stands() {
        let labelled = |mut facts: Facts, forced: bool| {
            facts.forced = forced;
            facts.hearing_impaired = !forced;
            facts
        };
        // A long "forced" track and an SDH one without a single sound.
        assert_eq!(
            settle(&[
                labelled(worded(900, 0), true),
                worded(880, 0),
                labelled(worded(910, 0), false)
            ]),
            [None, None, None]
        );
        // Next to a declared SDH track, longer is just another translation.
        assert_eq!(
            settle(&[counted(1000), counted(1200), labelled(counted(1300), false)]),
            [None, None, None]
        );
        let commentary = Facts {
            commentary: true,
            ..worded(3000, 0)
        };
        assert_eq!(settle(&[worded(400, 0), commentary]), [None, None]);
    }

    #[test]
    fn length_only_means_sdh_in_english_and_only_unread() {
        let spanish = |facts: Facts| Facts {
            language: "es".into(),
            ..facts
        };
        assert_eq!(
            settle(&[spanish(counted(500)), spanish(counted(600))]),
            [None, None]
        );
        // Both read, neither describes a sound: a dub's subtitles, say.
        assert_eq!(settle(&[worded(500, 0), worded(600, 0)]), [None, None]);
        // Wording counts in any language.
        assert_eq!(
            settle(&[spanish(worded(500, 0)), spanish(worded(510, 90))]),
            [None, Some(HearingImpaired)]
        );
        // Three is a crowd, and nearly equal is equal.
        assert_eq!(
            settle(&[counted(500), counted(600), counted(700)]),
            [None, None, None]
        );
        assert_eq!(settle(&[counted(682), counted(690)]), [None, None]);
    }

    #[test]
    fn pictures_ocr_could_not_read_still_count() {
        // Dark City's trivia track: 113 cues out of 1,821 pictures.
        let trivia = Facts {
            words: Some((113, 1)),
            ..counted(910)
        };
        assert_eq!(settle(&[worded(1280, 0), trivia]), [None, None]);
    }

    #[test]
    fn two_tracks_that_both_describe_sounds_are_not_one_of_each() {
        assert_eq!(
            settle(&[worded(1148, 110), worded(1150, 112)]),
            [None, None]
        );
    }

    #[test]
    fn an_empty_track_is_only_empty_beside_one_that_is_not() {
        assert_eq!(settle(&[counted(1300), counted(0)]), [None, Some(Empty)]);
        assert_eq!(settle(&[counted(0), counted(0)]), [None, None]);
        // Not extracted yet is not empty.
        let unknown = Facts {
            lines: None,
            ..counted(0)
        };
        assert_eq!(settle(&[counted(1300), unknown]), [None, None]);
    }

    /// Four identical-looking tracks, from what is stored to what is listed.
    #[test]
    fn a_listing_names_what_the_file_does_not() {
        use crate::sessions::{FileId, PartSource, catalogue};
        use kahawai_core::media::{MediaInfo, SubtitleStream};
        use kahawai_media::subtitles::{Cue, Extracted};
        let part = PartSource {
            file_id: FileId::Catalogue("file".into()),
            module_id: "host".into(),
            collection_id: "series".into(),
            root_token: "root".into(),
            path_rel: "episode.mkv".into(),
            size: 10,
            mtime_unix: 1,
            head_xxh3: 12,
            tail_xxh3: 34,
            base_ms: 0,
            duration_ms: 1000,
        };
        let pgs = SubtitleStream {
            format: "pgs".into(),
            language: Some("en".into()),
            ..Default::default()
        };
        let mut info = MediaInfo {
            subtitles: vec![pgs; 4],
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let physical = catalogue::tracks("episode", &part, &info);
        let list = |info: &MediaInfo| {
            let physical = catalogue::tracks("episode", &part, info);
            let captured = catalogue::CatalogueSession {
                library_id: String::new(),
                parent_id: String::new(),
                track: false,
                media_entry_id: String::new(),
                copy_id: String::new(),
                source_id: 1,
                item_ids: vec![],
                segments: vec![],
                findings: findings(dir.path(), &physical),
                subtitles: super::super::catalogue::cached(dir.path(), &physical).unwrap(),
            };
            catalogue::listing(
                "episode",
                std::slice::from_ref(&part),
                info,
                &Default::default(),
                &Default::default(),
                &captured,
            )
            .into_iter()
            .map(|row| {
                let v = row.track.variant;
                let of = row.track.derived_from.unwrap_or(row.track.id);
                (of, v.forced, v.hearing_impaired, row.guessed)
            })
            .collect::<Vec<_>>()
        };
        let plain = |id| (id, false, false, false);
        assert_eq!(
            list(&info),
            [plain(1), plain(2), plain(3), plain(4)],
            "nothing is claimed before anything has landed"
        );

        for (track, (lines, sounds)) in physical.iter().zip([(4, 0), (500, 0), (600, 90), (0, 0)]) {
            let sets = stored(dir.path(), track).unwrap().with_extension("sets");
            keep_count(&sets, lines * 2).unwrap();
            let answer = Extracted {
                cues: (0..lines)
                    .map(|n| Cue {
                        start_ms: n as u64 * 1000,
                        end_ms: n as u64 * 1000 + 500,
                        text: if n < sounds { "[wind]" } else { "Hello." }.into(),
                    })
                    .collect(),
                ass: None,
            };
            super::super::recovery::publish(
                &super::super::catalogue::path(dir.path(), track, "ocr.json").unwrap(),
                &serde_json::to_vec(&answer).unwrap(),
            )
            .unwrap();
        }
        let (forced, sdh) = ((1, true, false, true), (3, false, true, true));
        // The empty one is gone, and OCR's reading of each says the same.
        assert_eq!(list(&info), [forced, plain(2), sdh, forced, plain(2), sdh]);
        // What the file says itself is not a guess.
        info.subtitles[2].variant.hearing_impaired = true;
        assert!(list(&info).contains(&(3, false, true, false)));
    }

    #[test]
    fn a_picture_tracks_length_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let sets = dir.path().join("0-i0.sets");
        assert_eq!(count(&sets), None, "nothing extracted yet");
        let blocks = vec![(0u64, None, vec![1u8]); 3];
        std::fs::write(
            &sets,
            kahawai_media::burnin::encode_sets_zstd("S_HDMV/PGS", None, &blocks),
        )
        .unwrap();
        assert_eq!(count(&sets), Some(3));
        std::fs::remove_file(&sets).unwrap();
        assert_eq!(count(&sets), Some(3), "read from beside it");
    }

    #[test]
    fn sounds_are_bracketed_and_markup_is_not() {
        for sound in [
            "[door slams]",
            "-(GIRL SCREAMS)\n-Run!",
            "{\\an8}(music)",
            "（音楽）",
        ] {
            assert!(describes_sound(sound), "{sound}");
        }
        for line in [
            "Run!",
            "<i>Run!</i>",
            "{\\pos(10,20)}Run!",
            "item (1)",
            "a) b",
        ] {
            assert!(!describes_sound(line), "{line}");
        }
    }

    #[test]
    fn regions_share_a_language_and_unknown_is_none() {
        assert_eq!(language(Some("es-419")), language(Some("es-ES")));
        assert_eq!(language(Some("eng")).as_deref(), Some("en"));
        assert_ne!(language(Some("est")), language(Some("es")));
        for unknown in [None, Some("und"), Some("")] {
            assert_eq!(language(unknown), None);
        }
    }
}
