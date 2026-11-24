//! A preview survives matching and writing; the source is fetched only once.
use crate::{broker::Host, models::ImportPlaylist};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Mutex;
mod read;
mod workflow;
#[derive(Default)]
pub(super) struct State {
    phase: String,
    error: String,
    preview: Option<ImportPlaylist>,
    targets: Vec<String>,
    sources: Vec<Value>,
    rows: Vec<Value>,
    outputs: Vec<Value>,
    warnings: Vec<String>,
    log: Vec<String>,
    config: Value,
    completed: usize,
    total_work: usize,
    matched: usize,
    current: String,
    cancel: Arc<AtomicBool>,
    generation: u64,
}
impl State {
    fn busy(&self) -> bool {
        matches!(
            self.phase.as_str(),
            "fetching" | "matching" | "creating" | "adding"
        )
    }
    /// The listener's pick among a song's options for one destination: the
    /// option becomes the match and the match it replaces leads the options.
    fn choose(&mut self, input: &Value) -> Result<Value, String> {
        if self.phase != "ready" {
            return Err("Choose another match while the review is open.".into());
        }
        let target = input["target"].as_str().unwrap_or_default();
        if !self.targets.iter().any(|t| t == target) {
            return Err("That destination is not part of this import.".into());
        }
        let index = input["index"].as_u64().ok_or("That song is not in the list.")?;
        let targets = &self.targets;
        let row = self.rows.iter_mut().find(|row| row["index"].as_u64() == Some(index)).ok_or("That song is not in the list.")?;
        let mut options = row["alternatives"][target].as_array().cloned().unwrap_or_default();
        let at = options
            .iter()
            .position(|option| option["source"] == input["source"] && option["ref"] == input["ref"])
            .ok_or("That is not one of the song's options.")?;
        let chosen = options.remove(at);
        let previous = row["matches"][target].take();
        if !previous.is_null() {
            options.insert(0, previous);
        }
        row["matches"][target] = chosen;
        row["alternatives"][target] = json!(options);
        let failed = row["errors"].as_object().is_some_and(|errors| !errors.is_empty());
        let complete = targets.iter().all(|t| !row["matches"][t.as_str()].is_null());
        row["status"] = json!(if failed { "error" } else if complete { "matched" } else { "unmatched" });
        Ok(json!({"chosen":true}))
    }
    fn note(&mut self, text: String) {
        self.log.push(text);
        if self.log.len() > 200 {
            self.log.remove(0);
        }
    }
    fn snapshot(&self, input: &Value) -> Value {
        let offset = input["offset"].as_u64().unwrap_or(0) as usize;
        let filter = input["filter"].as_str().unwrap_or("all");
        let unmatched = |row: &Value| self.targets.iter().any(|target| row["matches"][target].is_null());
        let found = |row: &Value| !self.targets.is_empty() && !unmatched(row);
        let failed = |row: &Value| row["errors"].as_object().is_some_and(|errors| !errors.is_empty());
        let optioned = |row: &Value| {
            row["alternatives"].as_object().is_some_and(|by| by.values().any(|options| options.as_array().is_some_and(|o| !o.is_empty())))
        };
        let rows: Vec<_> = self
            .rows
            .iter()
            .filter(|row| match filter {
                "unmatched" => unmatched(*row),
                "error" => failed(*row),
                "found" => found(*row),
                "options" => optioned(*row),
                _ => true,
            })
            .collect();
        let count = |test: &dyn Fn(&Value) -> bool| self.rows.iter().filter(|row| test(*row)).count();
        let counts = json!({"all":self.rows.len(),"found":count(&found),"options":count(&optioned),"not_found":count(&unmatched),"error":count(&failed)});
        let mut source_errors = serde_json::Map::new();
        for source in self.rows.iter().filter_map(|row| row["errors"].as_object()).flat_map(|errors| errors.keys()) {
            let seen = source_errors.get(source).and_then(Value::as_u64).unwrap_or(0);
            source_errors.insert(source.clone(), json!(seen + 1));
        }
        // The first songs of what was read, to see it before choosing where it goes.
        let head = |p: &ImportPlaylist| {
            p.tracks.iter().take(8).map(|track| {
                let mut song = json!({"title":track.title,"artist":track.artist});
                if let Some(uploader) = &track.uploader { song["uploader"] = json!(uploader); }
                song
            }).collect::<Vec<_>>()
        };
        let preview=self.preview.as_ref().map(|p|json!({"name":p.name,"description":p.description,"provider":p.provider.as_str(),"total":p.tracks.len(),"head":head(p)}));
        json!({"phase":if self.phase.is_empty(){"input"}else{&self.phase},"busy":self.busy(),"error":self.error,"preview":preview,
            "sources":self.sources,"targets":self.targets,"settings":{"title":self.config["title"],"description":self.config["description"],"public":self.config["public"],"folder":self.config["folder"]},"rows":rows.iter().skip(offset).take(200).collect::<Vec<_>>(),"row_count":rows.len(),"offset":offset,
            "counts":counts,"source_errors":source_errors,"outputs":self.outputs,"warnings":self.warnings,"log":self.log,"completed":self.completed,"total_work":self.total_work,"matched":self.matched,"current":self.current})
    }
}
pub struct Service {
    host: Host,
    state: Mutex<State>,
}
impl Service {
    pub fn new(host: Host) -> Arc<Self> {
        Arc::new(Self {
            host,
            state: Mutex::new(State::default()),
        })
    }
    pub async fn handle(self: &Arc<Self>, method: &str, input: Value) -> Result<Value, String> {
        match method {
            "initialize" => Ok(json!({"protocol":1,"capabilities":{"playlist_import":1}})),
            "import.options" => Ok(read::options()),
            // What a link of another service is, for the host's "Open music
            // link": the kind, the title and the artist, or null.
            "link.identify" => Ok(crate::identify::identify(input["url"].as_str().unwrap_or_default()).await),
            "import.choices" => read::choices(&input).await,
            "import.status" => Ok(self.state.lock().await.snapshot(&input)),
            "import.preview" => {
                let generation = {
                    let mut state = self.state.lock().await;
                    if state.busy() {
                        return Err("An import is already running.".into());
                    }
                    let generation = state.generation + 1;
                    *state = State {
                        phase: "fetching".into(),
                        generation,
                        ..Default::default()
                    };
                    generation
                };
                let service = self.clone();
                tokio::spawn(async move {
                    let result = read::resolve(&input).await;
                    let mut state = service.state.lock().await;
                    if state.generation != generation {
                        return;
                    }
                    match result {
                        Ok(preview) => {
                            state.rows=preview.tracks.iter().enumerate().map(|(i,track)|json!({"index":i+1,"original":track,"status":"pending","matches":{},"errors":{}})).collect();
                            state.warnings = read::warnings(&preview);
                            state.preview = Some(preview);
                            state.phase = "preview".into();
                        }
                        Err(error) => {
                            state.error = error;
                            state.phase = "input".into();
                        }
                    }
                });
                Ok(json!({"started":true}))
            }
            "import.match" => {
                let sources = self.host.call("sources.list", json!({})).await?["sources"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                {
                    let mut state = self.state.lock().await;
                    if state.busy() {
                        return Err("An import is already running.".into());
                    }
                    if state.preview.is_none() {
                        return Err("Read a playlist first.".into());
                    }
                    let mut targets: Vec<String> = input["targets"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    targets.sort();
                    targets.dedup();
                    if targets.is_empty() || targets.len() > sources.len() + 2 {
                        return Err("Select at least one destination.".into());
                    }
                    for target in &targets {
                        if !matches!(target.as_str(), "local" | "mixed")
                            && !sources
                                .iter()
                                .any(|s| s["id"] == *target && s["writable"] == true)
                        {
                            return Err(
                                "A selected destination is not connected or writable.".into()
                            );
                        }
                    }
                    state.targets = targets;
                    state.sources = sources;
                    state.config = input;
                    state.phase = "matching".into();
                    state.error.clear();
                    state.outputs.clear();
                    state.completed = 0;
                    state.total_work = state.rows.len();
                    state.matched = 0;
                    state.cancel = Arc::new(AtomicBool::new(false));
                    state.note("Matching tracks against the selected catalogs.".into());
                }
                let service = self.clone();
                tokio::spawn(async move {
                    workflow::match_tracks(service).await;
                });
                Ok(json!({"started":true}))
            }
            "import.commit" => {
                {
                    let mut state = self.state.lock().await;
                    if state.phase != "ready" {
                        return Err("Match and review the tracks before creating playlists.".into());
                    }
                    if input["grant"].as_str().is_none_or(|v| v.is_empty()) {
                        return Err("Chilpa did not authorize these destinations.".into());
                    }
                    for key in ["title", "description", "public", "folder"] {
                        if let Some(value) = input.get(key) {
                            state.config[key] = value.clone();
                        }
                    }
                    state.config["grant"] = input["grant"].clone();
                    state.phase = "creating".into();
                    state.completed = 0;
                    state.error.clear();
                    state.cancel = Arc::new(AtomicBool::new(false));
                }
                let service = self.clone();
                tokio::spawn(async move {
                    workflow::write(service).await;
                });
                Ok(json!({"started":true}))
            }
            "import.cancel" => {
                let mut state = self.state.lock().await;
                state.cancel.store(true, Ordering::Release);
                if state.phase == "fetching" {
                    state.generation += 1;
                    state.phase = "cancelled".into();
                } else if !state.busy() {
                    state.phase = "cancelled".into();
                }
                state.note("Cancellation requested. Already created playlists are kept.".into());
                Ok(json!({"cancelled":true}))
            }
            "import.choose" => self.state.lock().await.choose(&input),
            "import.reset" => {
                let mut state = self.state.lock().await;
                if state.busy() {
                    return Err("Wait for the running operation or cancel it.".into());
                }
                let generation = state.generation + 1;
                *state = State {
                    generation,
                    ..Default::default()
                };
                Ok(json!({}))
            }
            _ => Err("Unknown importer method.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn final_missing_list_keeps_tracks_whose_catalog_request_failed() {
        let state = State {
            targets: vec!["a".into()],
            rows: vec![json!({"status":"error","matches":{},"errors":{"a":"Disconnected"}})],
            ..Default::default()
        };
        let missing = state.snapshot(&json!({"filter":"unmatched"}));
        assert_eq!(missing["rows"].as_array().unwrap().len(), 1);
        assert_eq!(missing["rows"][0]["errors"]["a"], "Disconnected");
        assert_eq!(state.snapshot(&json!({"filter":"error"}))["row_count"], 1);
    }
    fn row(index: u64, matched: bool, options: usize, failed: bool) -> Value {
        let option = |n: usize| json!({"source":"b","ref":format!("b:{index}:{n}"),"title":"Song (Live)","version":"Live"});
        json!({"index":index,"status":if failed {"error"} else if matched {"matched"} else {"unmatched"},
            "matches":if matched {json!({"a":{"source":"a","ref":format!("a:{index}"),"title":"Song"}})} else {json!({})},
            "alternatives":if options > 0 {json!({"a":(0..options).map(option).collect::<Vec<_>>()})} else {json!({})},
            "errors":if failed {json!({"c":"Disconnected"})} else {json!({})}})
    }
    fn reviewed(rows: Vec<Value>) -> State {
        State { phase: "ready".into(), targets: vec!["a".into()], rows, ..Default::default() }
    }
    #[test]
    fn counts_and_filters_cover_every_row_not_only_the_page() {
        let state = reviewed(vec![row(1, true, 2, false), row(2, false, 1, true), row(3, false, 0, true), row(4, true, 0, false)]);
        let all = state.snapshot(&json!({}));
        assert_eq!(all["counts"], json!({"all":4,"found":2,"options":2,"not_found":2,"error":2}));
        assert_eq!(all["source_errors"], json!({"c":2}));
        assert_eq!(state.snapshot(&json!({"filter":"found"}))["row_count"], 2);
        assert_eq!(state.snapshot(&json!({"filter":"options"}))["row_count"], 2);
        assert_eq!(state.snapshot(&json!({"filter":"options","offset":1}))["counts"]["all"], 4, "counts are of the list, not the page");
    }
    #[test]
    fn choosing_an_option_swaps_it_with_the_match() {
        let mut state = reviewed(vec![row(1, true, 2, false)]);
        state.choose(&json!({"index":1,"target":"a","source":"b","ref":"b:1:1"})).unwrap();
        assert_eq!(state.rows[0]["matches"]["a"]["ref"], "b:1:1");
        let options: Vec<_> = state.rows[0]["alternatives"]["a"].as_array().unwrap().iter().map(|o| o["ref"].clone()).collect();
        assert_eq!(options, vec![json!("a:1"), json!("b:1:0")], "the match it replaced leads the options");
    }
    #[test]
    fn a_song_without_a_match_takes_an_option_and_counts_as_found() {
        let mut state = reviewed(vec![row(1, false, 1, false)]);
        state.choose(&json!({"index":1,"target":"a","source":"b","ref":"b:1:0"})).unwrap();
        assert_eq!(state.rows[0]["status"], "matched");
        assert_eq!(state.snapshot(&json!({}))["counts"]["found"], 1);
    }
    #[test]
    fn a_choice_is_one_of_the_songs_options_and_waits_for_the_review() {
        let mut state = reviewed(vec![row(1, true, 1, false)]);
        assert!(state.choose(&json!({"index":1,"target":"a","source":"b","ref":"elsewhere"})).is_err());
        assert!(state.choose(&json!({"index":9,"target":"a","source":"b","ref":"b:1:0"})).is_err());
        state.phase = "creating".into();
        assert!(state.choose(&json!({"index":1,"target":"a","source":"b","ref":"b:1:0"})).is_err());
        assert_eq!(state.rows[0]["matches"]["a"]["ref"], "a:1", "nothing changed");
    }
    #[test]
    fn the_preview_shows_its_first_eight_songs() {
        let tracks = (1..=10).map(|n| crate::models::ImportTrack {
            title: format!("Song {n}"), artist: "Band".into(), album: None, duration_ms: None, isrc: None,
            provider_id: None, provider_url: None, uploader: None }).collect();
        let state = State { preview: Some(ImportPlaylist { provider: crate::models::ImportProvider::File, provider_id: "f".into(),
            name: "List".into(), description: None, tracks }), ..Default::default() };
        let head = state.snapshot(&json!({}))["preview"]["head"].clone();
        assert_eq!(head.as_array().unwrap().len(), 8);
        assert_eq!(head[0], json!({"title":"Song 1","artist":"Band"}));
    }
}
