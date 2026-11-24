//! YouTube and YouTube Music playlist import.
//!
//! A public list is read the way the YouTube Music web page reads it: the
//! page gives a visitor id and its client version, and `youtubei/v1/browse`
//! returns the list in pages of about a hundred. A song row carries its
//! artists, album and length; a video row may carry only its title and its
//! channel, so its title is cleaned of what videos add to it ("Official
//! Video", "Lyrics", "HD") and split into artist and title when it says both.
//! The rows are read as in ytmusicapi's `parse_playlist_item`.

use serde_json::{json, Value};

use crate::errors::PlaylistImportError;
use crate::http::http;
use crate::models::{ImportPlaylist, ImportProvider, ImportTrack};

const ORIGIN: &str = "https://music.youtube.com";
/// The browser this reads as; YouTube Music serves its page to a desktop one.
const BROWSER: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0";
/// A YouTube playlist holds at most 5,000 videos, about 100 per page.
const MAX_TRACKS: usize = 5_000;
const MAX_PAGES: usize = 60;
/// A page of a long list weighs about 1.2 MB; more than this is no page.
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;
const SONG: &str = "MUSIC_VIDEO_TYPE_ATV";
/// Words a video adds to a song's title, as web-scrobbler's metadata filter
/// lists them for YouTube. A bracket holding one of them goes.
const FLUFF: &[&str] = &[
    "official", "oficial", "video", "videoclip", "clip", "audio", "lyric", "lyrics", "letra",
    "visualizer", "visualiser", "hd", "hq", "4k", "1080p", "720p", "mv",
];

/// Whether a link is a YouTube or YouTube Music list this reads.
pub fn detect_resource(url: &str) -> Option<super::MusicResource> {
    parse_playlist_id(url).map(|_| super::MusicResource::Playlist { provider: super::MusicProvider::YouTube })
}

/// The list a link names: `list=` of a playlist or watch link, a YouTube
/// Music `browse/VL…` link, or an album's `browse/MPREb_…` link, whose list
/// is found when it is read. Private lists (`LM`, `WL`, `LL`) are too short to
/// pass; mixes (`RD…`) pass, to be refused with their own reason.
pub fn parse_playlist_id(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    if !matches!(host, "youtube.com" | "music.youtube.com" | "youtu.be") {
        return None;
    }
    let id = parsed.query_pairs().find(|(key, _)| key == "list").map(|(_, value)| value.into_owned()).or_else(|| {
        let mut parts = parsed.path_segments()?;
        if parts.next()? != "browse" {
            return None;
        }
        let id = parts.next()?;
        Some(id.strip_prefix("VL").unwrap_or(id).to_string())
    })?;
    let shaped = id.len() >= 12 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    shaped.then_some(id)
}

/// A mix or a radio is a queue made on the fly from one song, not a list.
/// YouTube Music's editorial lists share the prefix and are lists.
fn generated(id: &str) -> bool {
    id.starts_with("RD") && !id.starts_with("RDCLAK5uy_")
}

pub async fn fetch_playlist(id: &str) -> Result<ImportPlaylist, PlaylistImportError> {
    if generated(id) {
        return Err(PlaylistImportError::YouTubeMix);
    }
    let client = Client::start().await?;
    let id = if id.starts_with("MPREb_") { client.album_list(id).await? } else { id.to_string() };
    let first = client.browse(json!({"browseId": format!("VL{id}")})).await?;
    let shelf = find(&first, "musicPlaylistShelfRenderer").ok_or(PlaylistImportError::YouTubeLayout)?;
    let mut rows = shelf["contents"].as_array().cloned().unwrap_or_default();
    let mut tracks = tracks_of(&rows);
    let mut pages = 1;
    while let Some(token) = continuation(&rows) {
        if pages >= MAX_PAGES || tracks.len() >= MAX_TRACKS {
            break;
        }
        let page = client.browse(json!({"continuation": token})).await?;
        rows = continuation_rows(&page);
        if rows.is_empty() {
            break;
        }
        tracks.extend(tracks_of(&rows));
        pages += 1;
    }
    tracks.truncate(MAX_TRACKS);
    if tracks.is_empty() {
        return Err(PlaylistImportError::EmptyPlaylist);
    }
    // An album's list has no header of its own: its tracks name the album.
    let name = header_title(&first)
        .or_else(|| tracks.iter().find_map(|track| track.album.clone()))
        .unwrap_or_else(|| "YouTube playlist".into());
    Ok(ImportPlaylist { provider: ImportProvider::YouTube, provider_id: id, name, description: header_description(&first), tracks })
}

/// The visitor id and client version the web page gives, sent with each read.
struct Client {
    visitor: String,
    version: String,
}

impl Client {
    async fn start() -> Result<Self, PlaylistImportError> {
        let page = read(http().get(ORIGIN).header("User-Agent", BROWSER).header("Accept-Language", "en")).await?;
        let config = page_config(&String::from_utf8_lossy(&page)).ok_or(PlaylistImportError::YouTubeLayout)?;
        let visitor = config["VISITOR_DATA"].as_str().unwrap_or_default().to_string();
        let version = config["INNERTUBE_CLIENT_VERSION"].as_str().unwrap_or_default().to_string();
        if visitor.is_empty() || version.is_empty() {
            return Err(PlaylistImportError::YouTubeLayout);
        }
        Ok(Self { visitor, version })
    }

    async fn browse(&self, mut body: Value) -> Result<Value, PlaylistImportError> {
        body["context"] = json!({"client": {"clientName": "WEB_REMIX", "clientVersion": self.version, "hl": "en"}});
        let request = http()
            .post(format!("{ORIGIN}/youtubei/v1/browse?alt=json&prettyPrint=false"))
            .header("User-Agent", BROWSER)
            .header("Origin", ORIGIN)
            .header("X-Goog-Visitor-Id", &self.visitor)
            .json(&body);
        serde_json::from_slice(&read(request).await?).map_err(|_| PlaylistImportError::YouTubeLayout)
    }

    /// An album page names its list as its canonical address.
    async fn album_list(&self, browse_id: &str) -> Result<String, PlaylistImportError> {
        let page = self.browse(json!({"browseId": browse_id})).await?;
        album_list_of(&page).ok_or(PlaylistImportError::YouTubeLayout)
    }
}

async fn read(request: reqwest::RequestBuilder) -> Result<Vec<u8>, PlaylistImportError> {
    let mut response = request.send().await.map_err(|error| PlaylistImportError::Http(error.to_string()))?;
    if !response.status().is_success() {
        return Err(PlaylistImportError::Http(format!("YouTube Music answered {}", response.status())));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| PlaylistImportError::Http(error.to_string()))? {
        if body.len() + chunk.len() > MAX_PAGE_BYTES {
            return Err(PlaylistImportError::Http("YouTube Music sent more than a playlist page".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The first `ytcfg.set({…});` of the page that carries a visitor id.
fn page_config(page: &str) -> Option<Value> {
    page.split("ytcfg.set(").skip(1).find_map(|rest| {
        let end = rest.find("});")?;
        let config: Value = serde_json::from_str(&rest[..=end]).ok()?;
        config.get("VISITOR_DATA").is_some().then_some(config)
    })
}

fn album_list_of(page: &Value) -> Option<String> {
    find(page, "urlCanonical").and_then(Value::as_str).and_then(parse_playlist_id).filter(|id| id.starts_with("OLAK5uy_"))
}

fn continuation_rows(page: &Value) -> Vec<Value> {
    page.pointer("/onResponseReceivedActions/0/appendContinuationItemsAction/continuationItems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The token for the next page, in the last row: directly, or among the
/// commands a row runs (as ytmusicapi's `get_continuation_token` reads it).
fn continuation(rows: &[Value]) -> Option<String> {
    let last = rows.last()?.get("continuationItemRenderer")?;
    let endpoint = &last["continuationEndpoint"];
    if let Some(token) = endpoint.pointer("/continuationCommand/token").and_then(Value::as_str) {
        return Some(token.to_string());
    }
    endpoint.pointer("/commandExecutorCommand/commands")?.as_array()?.iter().find_map(|command| {
        let request = command.pointer("/continuationCommand/request").and_then(Value::as_str);
        (request == Some("CONTINUATION_REQUEST_TYPE_BROWSE"))
            .then(|| command.pointer("/continuationCommand/token").and_then(Value::as_str).map(str::to_string))
            .flatten()
    })
}

fn tracks_of(rows: &[Value]) -> Vec<ImportTrack> {
    rows.iter().filter_map(|row| row.get("musicResponsiveListItemRenderer")).filter_map(track).collect()
}

fn joined(runs: &[Value]) -> String {
    runs.iter().filter_map(|run| run["text"].as_str()).collect::<String>().trim().to_string()
}

fn page_type(run: &Value) -> Option<&str> {
    run.pointer("/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str)
}

/// One row as a track to match. An unavailable row keeps its title, artist
/// and album in columns 0, 1 and 2 without links; it is still on the list
/// and may be found elsewhere.
fn track(row: &Value) -> Option<ImportTrack> {
    let columns: Vec<&[Value]> = row["flexColumns"]
        .as_array()?
        .iter()
        .map(|column| {
            column.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
        })
        .collect();
    let unavailable = row["musicItemRendererDisplayPolicy"] == "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT";
    let (mut title, mut artist, mut album, mut channel, mut loose) = (None, None, None, None, None);
    let mut from_artist_page = false;
    if unavailable {
        title = columns.first().map(|runs| joined(runs));
        artist = columns.get(1).map(|runs| joined(runs));
        album = columns.get(2).map(|runs| joined(runs));
    } else {
        for (index, runs) in columns.iter().enumerate() {
            let Some(first) = runs.first() else { continue };
            if first.pointer("/navigationEndpoint/watchEndpoint").is_some() {
                title.get_or_insert_with(|| joined(runs));
                continue;
            }
            let kinds: Vec<&str> = runs.iter().filter_map(page_type).collect();
            if kinds.iter().any(|kind| matches!(*kind, "MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_UNKNOWN")) {
                if artist.is_none() {
                    artist = Some(before_dot(&joined(runs)));
                    from_artist_page = true;
                }
            } else if kinds.iter().any(|kind| matches!(*kind, "MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK")) {
                album.get_or_insert_with(|| joined(runs));
            } else if kinds.contains(&"MUSIC_PAGE_TYPE_USER_CHANNEL") {
                channel = Some(before_dot(&joined(runs)));
            } else if index > 0 && loose.is_none() && !looks_like_duration(&joined(runs)) {
                loose = Some(before_dot(&joined(runs)));
            }
        }
        title = title.or_else(|| columns.first().map(|runs| joined(runs)));
        artist = artist.or(loose).or(channel);
    }
    let title = title.filter(|title| !title.is_empty() && title != "Song deleted")?;
    let song = find(row, "musicVideoType").and_then(Value::as_str) == Some(SONG);
    let (artist, title, uploader) = if song || unavailable { (artist, title, None) } else { named(artist, &title, from_artist_page) };
    let video = row.pointer("/playlistItemData/videoId").or_else(|| find(row, "videoId")).and_then(Value::as_str).map(str::to_string);
    Some(ImportTrack {
        title,
        artist: artist.unwrap_or_default(),
        album: album.filter(|album| !album.is_empty()),
        duration_ms: duration(row),
        isrc: None,
        provider_url: video.as_ref().map(|id| format!("{ORIGIN}/watch?v={id}")),
        provider_id: video,
        uploader,
    })
}

/// The length in the row's fixed column, "3:47" or "1:02:03".
fn duration(row: &Value) -> Option<u64> {
    let text = row.pointer("/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text")?;
    let text = text["simpleText"].as_str().map(str::to_string).or_else(|| text["runs"].as_array().map(|runs| joined(runs)))?;
    let mut seconds = 0u64;
    for part in text.trim().split(':') {
        seconds = seconds * 60 + part.parse::<u64>().ok()?;
    }
    Some(seconds * 1000)
}

fn looks_like_duration(text: &str) -> bool {
    text.contains(':') && text.chars().all(|c| c.is_ascii_digit() || c == ':')
}

/// A channel column reads "Name • 1.2M views": the name is before the dot.
fn before_dot(text: &str) -> String {
    text.split(" • ").next().unwrap_or_default().trim().to_string()
}

/// A video's artist, title and uploader: its title cleaned, and split when
/// it reads "Artist - Title" (or "Title - Artist", told apart by the artist
/// it has). An artist taken from an artist page stays, and so does an
/// artist's own channel ("… - Topic", "…VEVO"); any other channel only
/// uploaded the video, so with no artist in the title the artist is not
/// known and the channel stays as the uploader.
fn named(artist: Option<String>, title: &str, from_artist_page: bool) -> (Option<String>, String, Option<String>) {
    let channel = artist.as_deref().map(str::trim).unwrap_or_default();
    let artists_own = channel.ends_with(" - Topic") || channel.ends_with("VEVO");
    let artist = artist.map(|artist| tidy_artist(&artist)).filter(|artist| !artist.is_empty());
    let cleaned = clean_title(title);
    let Some((left, right)) = sides(&cleaned) else {
        return if from_artist_page || artists_own { (artist, cleaned, None) } else { (None, cleaned, artist) };
    };
    let same = |side: &str| artist.as_deref().is_some_and(|artist| artist.eq_ignore_ascii_case(side));
    if same(&left) {
        (artist, right, None)
    } else if same(&right) {
        (artist, left, None)
    } else if from_artist_page {
        (artist, cleaned, None)
    } else {
        (Some(left), right, None)
    }
}

fn tidy_artist(artist: &str) -> String {
    let artist = artist.trim();
    let artist = artist.strip_suffix(" - Topic").unwrap_or(artist);
    artist.strip_suffix("VEVO").unwrap_or(artist).trim().to_string()
}

/// The two sides of "A - B" at the first separator a title uses for it.
fn sides(title: &str) -> Option<(String, String)> {
    [" - ", " – ", " — ", " ~ "].iter().find_map(|separator| {
        let (left, right) = title.split_once(separator)?;
        let (left, right) = (left.trim(), right.trim());
        (!left.is_empty() && !right.is_empty()).then(|| (left.to_string(), right.to_string()))
    })
}

/// A title without what a video adds to it: brackets that hold one of the
/// [`FLUFF`] words ("(Official Video)", "[Lyrics]", "【MV】") and a trailing
/// "| …". A live video keeps "(Live)", so it is still told from the studio
/// take.
pub(crate) fn clean_title(title: &str) -> String {
    let title = title.split(" | ").next().unwrap_or(title);
    let mut out = String::new();
    let mut rest = title;
    while let Some(start) = rest.find(['(', '[', '【', '（']) {
        let open = rest[start..].chars().next().unwrap_or('(');
        let close = match open { '(' => ')', '[' => ']', '【' => '】', _ => '）' };
        let Some(length) = rest[start..].find(close) else { break };
        let inner = &rest[start + open.len_utf8()..start + length];
        out.push_str(&rest[..start]);
        if is_fluff(inner) {
            if words(inner).any(|word| word == "live") {
                out.push_str("(Live)");
            }
        } else {
            out.push_str(&rest[start..start + length + close.len_utf8()]);
        }
        rest = &rest[start + length + close.len_utf8()..];
    }
    out.push_str(rest);
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    out.trim_end_matches([' ', '-', '–', '—']).trim().to_string()
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).map(str::to_lowercase)
}

fn is_fluff(inner: &str) -> bool {
    inner.to_lowercase().contains("m/v") || words(inner).any(|word| FLUFF.contains(&word.as_str()))
}

fn header_title(page: &Value) -> Option<String> {
    let runs = find(page, "musicResponsiveHeaderRenderer")?.pointer("/title/runs")?.as_array()?;
    Some(joined(runs)).filter(|title| !title.is_empty())
}

fn header_description(page: &Value) -> Option<String> {
    let runs = find(page, "musicDescriptionShelfRenderer")?.pointer("/description/runs")?.as_array()?;
    Some(joined(runs)).filter(|text| !text.is_empty())
}

/// The first value under `key` anywhere below `value`.
fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(key).or_else(|| map.values().find_map(|child| find(child, key))),
        Value::Array(items) => items.iter().find_map(|child| find(child, key)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let text = match name {
            "editorial" => include_str!("../../tests/fixtures/youtube/editorial.json"),
            "playlist" => include_str!("../../tests/fixtures/youtube/playlist.json"),
            "continuation" => include_str!("../../tests/fixtures/youtube/continuation.json"),
            "album" => include_str!("../../tests/fixtures/youtube/album.json"),
            _ => include_str!("../../tests/fixtures/youtube/album-page.json"),
        };
        serde_json::from_str(text).unwrap()
    }
    fn first_page(name: &str) -> Vec<Value> {
        find(&fixture(name), "musicPlaylistShelfRenderer").unwrap()["contents"].as_array().unwrap().clone()
    }

    #[test]
    fn the_links_a_list_is_shared_with_name_it() {
        let cases = [
            ("https://music.youtube.com/playlist?list=PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm", Some("PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm")),
            ("https://www.youtube.com/playlist?list=PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm&si=abc", Some("PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm")),
            ("https://m.youtube.com/watch?v=1k8craCGpgs&list=PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm", Some("PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm")),
            ("https://youtu.be/1k8craCGpgs?list=PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm", Some("PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm")),
            ("https://music.youtube.com/browse/VLRDCLAK5uy_lWy02cQBnTVTlwuRauaGKeUDH3L6PXNxI", Some("RDCLAK5uy_lWy02cQBnTVTlwuRauaGKeUDH3L6PXNxI")),
            ("https://music.youtube.com/playlist?list=OLAK5uy_n0x1TMX8DL2eli2g_LysCSg-6Nq5YQa1g", Some("OLAK5uy_n0x1TMX8DL2eli2g_LysCSg-6Nq5YQa1g")),
            ("https://music.youtube.com/browse/MPREb_AV1uPDAwazo", Some("MPREb_AV1uPDAwazo")),
            ("https://music.youtube.com/playlist?list=LM", None),
            ("https://www.youtube.com/watch?v=1k8craCGpgs", None),
            ("https://example.com/playlist?list=PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm", None),
        ];
        for (url, id) in cases {
            assert_eq!(parse_playlist_id(url).as_deref(), id, "{url}");
        }
    }

    #[test]
    fn a_mix_is_refused_and_an_editorial_list_is_not() {
        assert!(generated("RDAMVM1k8craCGpgs"));
        assert!(generated("RD1k8craCGpgs"));
        assert!(!generated("RDCLAK5uy_lWy02cQBnTVTlwuRauaGKeUDH3L6PXNxI"));
        assert!(!generated("PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm"));
    }

    #[test]
    fn a_video_title_loses_what_videos_add_and_keeps_what_tells_takes_apart() {
        let cases = [
            ("Don't Stop Believin' (Official Audio)", "Don't Stop Believin'"),
            ("Song [Official Music Video]", "Song"),
            ("Song (Official Live Video)", "Song (Live)"),
            ("Song (feat. Someone) (Lyrics)", "Song (feat. Someone)"),
            ("Song | Official Video", "Song"),
            ("Song (Remastered 2011)", "Song (Remastered 2011)"),
            ("Song【MV】", "Song"),
            ("Song (HD)", "Song"),
            ("Song (M/V)", "Song"),
            ("Song (Shadow Mix)", "Song (Shadow Mix)"),
        ];
        for (title, clean) in cases {
            assert_eq!(clean_title(title), clean, "{title}");
        }
    }

    #[test]
    fn a_video_title_gives_its_artist_when_the_channel_is_only_the_uploader() {
        assert_eq!(named(Some("Journey".into()), "Journey - Don't Stop Believin' (Official Video)", true), (Some("Journey".into()), "Don't Stop Believin'".into(), None));
        assert_eq!(named(Some("Seshlehem".into()), "Big Big Sesh - Seshlehem", false), (Some("Seshlehem".into()), "Big Big Sesh".into(), None));
        assert_eq!(named(Some("Some Uploader".into()), "Band - Song (Lyrics)", false), (Some("Band".into()), "Song".into(), None));
        assert_eq!(named(Some("Band".into()), "Song - Live at the Hall", true), (Some("Band".into()), "Song - Live at the Hall".into(), None));
        assert_eq!(named(Some("BandVEVO".into()), "Song", false), (Some("Band".into()), "Song".into(), None));
        assert_eq!(named(Some("Band - Topic".into()), "Song", false), (Some("Band".into()), "Song".into(), None));
        assert_eq!(named(Some("edujohan".into()), "HYOGA'S THEME", false), (None, "HYOGA'S THEME".into(), Some("edujohan".into())),
            "a fan's upload names no artist: the song is matched on its title");
    }

    #[test]
    fn an_editorial_list_reads_its_songs_and_its_videos() {
        let page = fixture("editorial");
        assert_eq!(header_title(&page).as_deref(), Some("Feel-Good Classic Rock"));
        let tracks = tracks_of(&first_page("editorial"));
        assert_eq!(tracks.len(), 3);
        assert_eq!((tracks[0].artist.as_str(), tracks[0].title.as_str()), ("Journey", "Don't Stop Believin'"));
        assert_eq!(tracks[0].duration_ms, Some(251_000));
        assert_eq!(tracks[0].provider_id.as_deref(), Some("1k8craCGpgs"));
        assert_eq!((tracks[2].artist.as_str(), tracks[2].title.as_str(), tracks[2].album.as_deref()), ("Blondie", "One Way Or Another", Some("Parallel Lines")));
        assert_eq!(continuation(&first_page("editorial")), None, "a list of one page has no next one");
    }

    #[test]
    fn a_users_list_names_songs_and_an_uploaded_video_and_has_a_next_page() {
        let rows = first_page("playlist");
        let tracks = tracks_of(&rows);
        assert_eq!((tracks[0].artist.as_str(), tracks[0].title.as_str(), tracks[0].album.as_deref()),
            ("The Alchemist", "I Hate Everything (feat. Action Bronson)", Some("The Food Villain")));
        assert_eq!(tracks[1].artist, "Punkinloveee & h3artcrush", "every artist of a song");
        assert_eq!((tracks[2].artist.as_str(), tracks[2].title.as_str()), ("Seshlehem", "Big Big Sesh"));
        assert!(continuation(&rows).is_some());
    }

    #[test]
    fn a_next_page_reads_its_rows_and_keeps_an_unavailable_song() {
        let rows = continuation_rows(&fixture("continuation"));
        let tracks = tracks_of(&rows);
        assert_eq!((tracks[0].artist.as_str(), tracks[0].title.as_str()), ("Duffy", "Warwick Avenue"));
        assert_eq!((tracks[1].title.as_str(), tracks[1].album.as_deref(), tracks[1].duration_ms),
            ("Sometimes", Some("Cheat Codes"), Some(131_000)));
        assert!(tracks[1].artist.starts_with("Danger Mouse"));
        assert!(continuation(&rows).is_some());
    }

    #[test]
    fn an_album_list_is_named_by_its_tracks_and_found_from_its_page() {
        let page = fixture("album");
        assert_eq!(header_title(&page), None);
        let tracks = tracks_of(&first_page("album"));
        assert_eq!(tracks[0].album.as_deref(), Some("Revival"));
        assert_eq!(album_list_of(&fixture("album-page")).as_deref(), Some("OLAK5uy_n0x1TMX8DL2eli2g_LysCSg-6Nq5YQa1g"));
    }

    #[test]
    fn the_page_config_is_the_one_with_a_visitor() {
        let page = r#"<script>ytcfg.set({"A":1});ytcfg.set({"VISITOR_DATA":"v1","INNERTUBE_CLIENT_VERSION":"1.2"});</script>"#;
        let config = page_config(page).unwrap();
        assert_eq!(config["VISITOR_DATA"], "v1");
        assert_eq!(config["INNERTUBE_CLIENT_VERSION"], "1.2");
    }

    #[tokio::test]
    #[ignore = "reads YouTube Music"]
    async fn a_public_list_reads_whole_from_youtube_music() {
        let list = fetch_playlist("PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm").await.unwrap();
        assert!(list.tracks.len() > 100, "more than one page: {}", list.tracks.len());
        let album = fetch_playlist("MPREb_AV1uPDAwazo").await.unwrap();
        assert_eq!(album.name, "Revival");
        assert!(matches!(fetch_playlist("RDAMVM1k8craCGpgs").await, Err(PlaylistImportError::YouTubeMix)));
    }
}
