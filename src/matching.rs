//! Recording confidence ranks before quality. The playlist's original order plays no part in ranking.
use crate::models::ImportTrack;
use serde_json::Value;
pub const MIN_SCORE: f64 = 0.65;
fn normalized(text: &str) -> String {
    let mut depth = 0usize;
    let mut clean = String::new();
    for c in text.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if c.is_alphanumeric() {
                    clean.extend(c.to_lowercase())
                } else {
                    clean.push(' ')
                }
            }
            _ => {}
        }
    }
    clean
        .split_whitespace()
        .filter(|word| {
            !matches!(
                *word,
                "remaster"
                    | "remastered"
                    | "deluxe"
                    | "edition"
                    | "feat"
                    | "featuring"
                    | "version"
                    | "mono"
                    | "stereo"
                    | "edit"
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}
fn similarity(a: &str, b: &str) -> f64 {
    let a = normalized(a);
    let b = normalized(b);
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    if a.contains(&b) || b.contains(&a) {
        return 0.85;
    }
    let a: Vec<_> = a.split_whitespace().collect();
    let b: Vec<_> = b.split_whitespace().collect();
    a.iter().filter(|word| b.contains(word)).count() as f64 / a.len().max(b.len()) as f64
}
pub fn quality(candidate: &Value) -> (u8, u64, u64) {
    let q = &candidate["quality"];
    let codec = q["codec"].as_str().unwrap_or_default().to_ascii_lowercase();
    let bits = q["bits"].as_u64().unwrap_or(0);
    let rate = q["rate"].as_u64().unwrap_or(0);
    let tier = if matches!(codec.as_str(), "dsf" | "dff" | "dsd") {
        4
    } else if q["tier"] == "hi_res" || bits > 16 || rate > 48000 {
        3
    } else if matches!(codec.as_str(), "flac" | "alac" | "wav" | "aiff" | "pcm") {
        2
    } else if codec.is_empty() {
        0
    } else {
        1
    };
    (tier, bits, rate)
}
/// Words that tell two takes of a song apart: a live take is not the
/// studio one, nor a remix the original.
const MARKERS: &[&str] = &["live", "remix", "instrumental", "karaoke", "acoustic", "demo"];
/// Words that name a version in a title, in a bracket or after " - ".
/// A remaster or a deluxe edition is the same take; the markers above are not.
const VERSION_WORDS: &[&str] = &[
    "live", "remix", "mix", "instrumental", "karaoke", "acoustic", "demo", "remaster", "remastered",
    "deluxe", "edition", "edit", "version", "mono", "stereo", "anniversary", "unplugged", "session",
];
/// How many other options a song keeps for each destination.
pub const MAX_ALTERNATIVES: usize = 10;

/// A title split into the song and the version it names.
#[derive(Debug, PartialEq)]
pub struct Take {
    /// The title without its version parts.
    pub core: String,
    /// The version parts as the title wrote them, joined by " · ".
    pub label: String,
    /// The [`MARKERS`] the title carries, as whole words.
    pub markers: Vec<&'static str>,
}

fn title_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

fn names_version(text: &str) -> bool {
    title_words(text).iter().any(|word| VERSION_WORDS.contains(&word.as_str()))
}

/// The song and its version: brackets that name a version, and a last
/// " - …" that does, are the version; the rest is the song.
pub fn take(title: &str) -> Take {
    let mut core = String::new();
    let mut label: Vec<String> = Vec::new();
    let mut rest = title;
    while let Some(start) = rest.find(['(', '[']) {
        let close = if rest[start..].starts_with('(') { ')' } else { ']' };
        let Some(length) = rest[start..].find(close) else { break };
        let inner = &rest[start + 1..start + length];
        core.push_str(&rest[..start]);
        if names_version(inner) {
            label.push(inner.trim().to_string());
        } else {
            core.push_str(&rest[start..=start + length]);
        }
        rest = &rest[start + length + 1..];
    }
    core.push_str(rest);
    if let Some((song, suffix)) = core.rsplit_once(" - ") {
        if names_version(suffix) && !song.trim().is_empty() {
            label.push(suffix.trim().to_string());
            core = song.to_string();
        }
    }
    let words = title_words(title);
    let markers = MARKERS.iter().copied().filter(|marker| words.iter().any(|word| word == marker)).collect();
    Take { core: core.split_whitespace().collect::<Vec<_>>().join(" "), label: label.join(" · "), markers }
}

/// How surely a candidate is the song, whatever its version. Without a known
/// artist (a video named only by who uploaded it) the title carries it.
pub fn score(source: &ImportTrack, candidate: &Value) -> f64 {
    if candidate["available"] == false {
        return 0.0;
    }
    if let (Some(a), Some(b)) = (source.isrc.as_deref(), candidate["isrc"].as_str()) {
        if !a.is_empty() && a.eq_ignore_ascii_case(b) {
            return 1.0;
        }
    }
    let title = similarity(&take(&source.title).core, &take(candidate["title"].as_str().unwrap_or_default()).core);
    let mut value = if source.artist.trim().is_empty() {
        title * 0.85
    } else {
        title * 0.6 + similarity(&source.artist, candidate["artist"].as_str().unwrap_or_default()) * 0.3
    };
    if let Some(album) = &source.album {
        value += similarity(album, candidate["album"].as_str().unwrap_or_default()) * 0.1;
    }
    if let (Some(a), Some(b)) = (source.duration_ms, candidate["duration_ms"].as_u64().filter(|n| *n > 0)) {
        let diff = a.abs_diff(b);
        if diff <= 3000 {
            value += 0.05
        } else if diff <= 5000 {
            value += 0.02
        }
    }
    value.min(1.0)
}

/// A song's match and its other options for one destination.
#[derive(Debug, Default)]
pub struct Ranked {
    pub best: Option<Value>,
    pub alternatives: Vec<Value>,
}

/// The best candidate of the same take (recording confidence first, then
/// quality, then the library's own), and the rest as options: the same take
/// from other sources first, then other takes, each with its version.
pub fn rank(source: &ImportTrack, candidates: impl IntoIterator<Item = Value>) -> Ranked {
    let mine = take(&source.title);
    let (mut same, mut other): (Vec<Value>, Vec<Value>) = (Vec::new(), Vec::new());
    let mut seen = std::collections::HashSet::new();
    for mut candidate in candidates {
        let confidence = score(source, &candidate);
        if confidence < MIN_SCORE {
            continue;
        }
        let key = (candidate["source"].as_str().unwrap_or_default().to_string(), candidate["ref"].as_str().unwrap_or_default().to_string());
        if !key.1.is_empty() && !seen.insert(key) {
            continue;
        }
        let theirs = take(candidate["title"].as_str().unwrap_or_default());
        candidate["confidence"] = serde_json::json!(confidence);
        if !theirs.label.is_empty() {
            candidate["version"] = serde_json::json!(theirs.label);
        }
        let identical = confidence >= 1.0 && candidate["isrc"].is_string();
        if identical || theirs.markers == mine.markers { same.push(candidate) } else { other.push(candidate) }
    }
    let order = |c: &Value| std::cmp::Reverse(((c["confidence"].as_f64().unwrap_or(0.0) * 100.0).round() as u16, quality(c), c["source"] == "local"));
    same.sort_by_key(order);
    other.sort_by_key(order);
    let mut same = same.into_iter();
    let best = same.next();
    let alternatives = same.chain(other).take(MAX_ALTERNATIVES).collect();
    Ranked { best, alternatives }
}

/// The match alone, for callers that need no options.
pub fn best(source: &ImportTrack, candidates: impl IntoIterator<Item = Value>) -> Option<Value> {
    rank(source, candidates).best
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn original() -> ImportTrack {
        ImportTrack { uploader: None,
            title: "Song".into(),
            artist: "Band".into(),
            album: None,
            duration_ms: Some(180000),
            isrc: Some("ABC".into()),
            provider_id: None,
            provider_url: None,
        }
    }
    #[test]
    fn quality_wins_between_the_same_recording_without_choosing_a_live_version() {
        let base = json!({"ref":"track:1","source":"a","title":"Song","artist":"Band","duration_ms":180000,"isrc":"ABC","quality":{"codec":"flac","bits":16,"rate":44100}});
        let mut hires = base.clone();
        hires["ref"] = json!("track:2");
        hires["quality"]["bits"] = json!(24);
        let mut live = hires.clone();
        live["title"] = json!("Song (Live)");
        live["isrc"] = json!("OTHER");
        live["quality"]["rate"] = json!(192000);
        assert_eq!(
            best(&original(), [base, hires, live]).unwrap()["ref"],
            "track:2"
        );
    }
    #[test]
    fn unavailable_and_unrelated_tracks_do_not_match() {
        assert!(
            best(
                &original(),
                [
                    json!({"title":"Different","artist":"Someone"}),
                    json!({"title":"Song","artist":"Band","isrc":"ABC","available":false})
                ]
            )
            .is_none()
        );
    }
    #[test]
    fn missing_availability_is_not_a_rejection_and_unicode_survives() {
        assert_eq!(normalized("Björk"), "björk");
        assert!(best(&original(), [json!({"title":"Song","artist":"Band"})]).is_some());
    }
    fn candidate(reference: &str, source: &str, title: &str, bits: u64) -> Value {
        json!({"ref":reference,"source":source,"title":title,"artist":"Band","duration_ms":180000,"quality":{"codec":"flac","bits":bits,"rate":44100}})
    }
    #[test]
    fn another_take_is_an_option_and_never_the_default() {
        let ranked = rank(&original(), [candidate("t:1", "a", "Song", 16), candidate("t:2", "b", "Song (Live)", 24)]);
        assert_eq!(ranked.best.unwrap()["ref"], "t:1");
        assert_eq!(ranked.alternatives.len(), 1);
        assert_eq!(ranked.alternatives[0]["ref"], "t:2");
        assert_eq!(ranked.alternatives[0]["version"], "Live");
    }
    #[test]
    fn a_remaster_is_the_same_take_and_another_source_is_an_option() {
        let ranked = rank(&original(), [candidate("t:1", "a", "Song - 2011 Remaster", 24), candidate("t:2", "b", "Song", 16)]);
        assert_eq!(ranked.best.unwrap()["ref"], "t:1", "the same take, in better quality");
        assert_eq!(ranked.alternatives[0]["ref"], "t:2");
    }
    #[test]
    fn only_other_takes_leave_the_song_unmatched_with_options() {
        let ranked = rank(&original(), [candidate("t:1", "a", "Song (Live at the Hall)", 24)]);
        assert!(ranked.best.is_none());
        assert_eq!(ranked.alternatives[0]["version"], "Live at the Hall");
    }
    #[test]
    fn a_song_without_a_known_artist_matches_on_its_title() {
        let mut song = original();
        song.artist = String::new();
        song.isrc = None;
        let ranked = rank(&song, [json!({"ref":"t:1","source":"a","title":"Song","artist":"Somebody","duration_ms":180000})]);
        assert!(ranked.best.is_some());
    }
    #[test]
    fn options_stop_at_ten_and_never_repeat_the_choice() {
        let many: Vec<Value> = (0..14).map(|i| candidate(&format!("t:{i}"), "a", "Song", 16)).collect();
        let ranked = rank(&original(), many);
        let chosen = ranked.best.unwrap()["ref"].clone();
        assert_eq!(ranked.alternatives.len(), 10);
        assert!(ranked.alternatives.iter().all(|c| c["ref"] != chosen));
    }
    #[test]
    fn a_take_names_its_version_and_keeps_its_core() {
        let live = take("Song (Live at the Hall) [2011 Remaster]");
        assert_eq!(live.core, "Song");
        assert!(live.markers.contains(&"live"));
        assert_eq!(live.label, "Live at the Hall · 2011 Remaster");
        assert!(take("Alive").markers.is_empty(), "a word inside another is no marker");
        assert_eq!(take("Song (feat. Someone)").label, "");
        assert_eq!(take("Song - Radio Edit").core, "Song");
    }
}
