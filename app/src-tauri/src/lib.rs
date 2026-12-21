//! OpenSmith desktop app: the Tauri shell around the game session (engine-rt/session).
//!
//! The session runs on its own thread with the CoreAudio engine; the web view polls it every
//! frame for the song time and the game events, and renders the note highway.

mod cloud;
mod compose;
mod google;
mod import;

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use import::{Importer, Job, JobState, Origin, Pipeline, Queue, ORIGIN};
use opensmith_audio::{list_devices, Engine, EngineConfig, InputKind, Track};
use opensmith_dsp::{AmpKnobs, AmpModel, ChainParams};
use opensmith_game::chart::Techniques;
use opensmith_game::Chart;
use opensmith_session::{load_track, load_track_with_stem, metronome, read_excerpt, Command, Devices, EngineBackend, Judging, RiffLoop, SessionConfig, SessionHandle, UiEvent};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, State};

/// Seconds of count-in before the song starts.
const COUNT_IN: f64 = 3.0;
/// The player's progress, in the library folder.
const PROGRESS: &str = "progress.json";
const CAREER: &str = "career.json";

struct App {
    session: SessionHandle,
    library: PathBuf,
    sample_rate: u32,
    charts: Charts,
    /// Previews asked for: one still being read plays only if none was asked for since.
    previews: Arc<AtomicU64>,
}

/// Songs read from their chart, kept while the chart file is unchanged: the library is read
/// again after each import, and a few hundred charts take seconds to parse.
type Charts = Arc<Mutex<HashMap<PathBuf, Parsed>>>;

#[derive(Clone)]
struct Parsed {
    stamp: (SystemTime, u64),
    entry: SongEntry,
    /// The song file's name, as the chart says.
    file: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SongEntry {
    id: String,
    title: String,
    artist: String,
    duration: f64,
    tuning: String,
    arrangement: String,
    /// What it plays: "lead", "rhythm", "combo", "bass".
    arrangement_type: String,
    notes: usize,
    chords: usize,
    /// The song's picture (library path), when it has one.
    cover: Option<String>,
    album: Option<String>,
    year: Option<i32>,
    /// Where the notes come from: "audio" (transcribed), "guitarpro", "synth", a plugin's…
    source: String,
    /// A recording is available. A Guitar Pro part without one can still be synthesized.
    has_audio: bool,
    max_difficulty: u32,
    /// Phrase names in order of first appearance (rests aside).
    phrases: Vec<String>,
    phrase_sections: Vec<String>,
    /// Notes and chords played at each level 0..max_difficulty.
    level_notes: Vec<usize>,
    /// Notes and chords played with each technique at the hardest level, by the chart's name for
    /// it ("hammerOn", "palmMute"…; "slide" for a slide).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    techniques: BTreeMap<&'static str, usize>,
    /// The chords strummed at the hardest level, by name, in the order they first come.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chord_names: Vec<String>,
    /// The song's other arrangements: the charts beside this one (`song_chart.<part>.json`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    others: Vec<SongEntry>,
}

#[derive(Serialize)]
struct PollView {
    time: f64,
    playing: bool,
    events: Vec<UiEvent>,
    /// Loudest guitar sample since the last poll (level meter).
    peak: f32,
    /// Playback speed (song seconds per second).
    rate: f64,
}

/// How the player's guitar stays tuned between songs: songs a few semitones away are
/// transposed to it instead of asking for a retune.
#[derive(Deserialize)]
struct GuitarTuning {
    name: String,
    strings: Vec<i32>,
}

/// The player's guitar settings, kept by the app and sent at start and on every change.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InputSettings {
    #[serde(default)]
    input_channel: usize,
    #[serde(default)]
    monitor: Option<bool>,
    input_gain_db: f32,
    input_offset_ms: f64,
    /// Linear gains.
    backing_volume: f32,
    monitor_volume: f32,
    /// The song's own guitar, when the import kept it as a stem (MP3 imports, feedpak).
    #[serde(default)]
    stem_volume: f32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AudioStatus {
    input_channel: usize,
    input_channels: u16,
    ready: bool,
    error: Option<String>,
    input: Option<String>,
    rocksmith: bool,
    output: Option<String>,
    monitor: bool,
    /// Why the last change of output failed (the previous output still plays).
    switch_error: Option<String>,
    round_trip_ms: Option<f64>,
    library: String,
    /// Song to start right away (`OPENSMITH_AUTOPLAY`, development).
    autoplay: Option<String>,
    /// File to convert right away (`OPENSMITH_IMPORT`, development).
    autoimport: Option<String>,
    /// Click through the menus and time them (`OPENSMITH_TOUR`: 1, or menu actions; development).
    tour: Option<String>,
}

/// A song file of the music folder, and its chart once converted.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MusicFile {
    path: String,
    name: String,
    size: u64,
    song: Option<String>,
    /// Songs made from the file: one, or several for an archive of songs (a plugin's).
    songs: usize,
    /// Guitar Pro tab of the same song next to the file, placed on the recording at conversion.
    tab: Option<String>,
    /// The converted song's chart comes from that tab (as it is now).
    tab_placed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Dropped {
    jobs: Vec<Job>,
    folders: Vec<String>,
    ignored: Vec<String>,
}

/// The library: every `song_chart.json` under its folder, and which song file each came from.
#[derive(Default)]
struct Index {
    songs: Vec<SongEntry>,
    by_source: HashMap<String, Vec<String>>,
    by_name: HashMap<String, Vec<String>>,
}

impl Index {
    /// Charts already read in `charts` are taken from there; the others are read and kept.
    fn of(root: &Path, charts: &Charts) -> Index {
        let mut index = Index::default();
        let mut seen = HashMap::new();
        let mut known = std::mem::take(&mut *charts.lock().unwrap());
        index.scan(root, root, 0, &mut known, &mut seen);
        *charts.lock().unwrap() = seen;
        index
    }

    fn scan(&mut self, root: &Path, dir: &Path, depth: usize, known: &mut HashMap<PathBuf, Parsed>, seen: &mut HashMap<PathBuf, Parsed>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                if depth < 4 {
                    self.scan(root, &path, depth + 1, known, seen);
                }
                continue;
            }
            if path.file_name().is_none_or(|n| n != "song_chart.json") {
                continue;
            }
            let Some(parsed) = cached(root, &path, known) else { continue };
            let mut entry = parsed.entry.clone();
            for other in paths_beside(&path) {
                if let Some(p) = cached(root, &other, known) {
                    entry.others.push(p.entry.clone());
                    seen.insert(other, p);
                }
            }
            let id = entry.id.clone();
            let origin = fs::read_to_string(path.with_file_name(ORIGIN)).ok().and_then(|t| serde_json::from_str::<Origin>(&t).ok());
            if let Some(o) = origin {
                self.by_source.entry(o.source).or_default().push(id.clone());
            }
            self.by_name.entry(parsed.file.clone()).or_default().push(id);
            self.songs.push(entry);
            seen.insert(path, parsed);
        }
    }

    /// The charts made from `path`: same file, else same file name.
    fn converted(&self, path: &Path) -> &[String] {
        let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        self.by_source.get(path.to_string_lossy().as_ref()).or_else(|| self.by_name.get(name.as_ref())).map_or(&[], Vec::as_slice)
    }
}

/// The chart at `path`, from `known` when it did not change since it was read.
fn cached(root: &Path, path: &Path, known: &mut HashMap<PathBuf, Parsed>) -> Option<Parsed> {
    let stamp = fs::metadata(path).ok().and_then(|m| Some((m.modified().ok()?, m.len())))?;
    match known.remove(path).filter(|p| p.stamp == stamp) {
        Some(p) => Some(p),
        None => parse_entry(root, path, stamp),
    }
}

/// The song's other arrangements beside its `song_chart.json`: `song_chart.<part>.json`, sorted.
fn paths_beside(chart: &Path) -> Vec<PathBuf> {
    let Some(Ok(entries)) = chart.parent().map(fs::read_dir) else { return Vec::new() };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().map(|n| n.to_string_lossy()).is_some_and(|n| n.starts_with("song_chart.") && n.ends_with(".json") && n != "song_chart.json")
        })
        .collect();
    out.sort();
    out
}

/// A library song as its chart describes it.
fn parse_entry(root: &Path, path: &Path, stamp: (SystemTime, u64)) -> Option<Parsed> {
    let chart = Chart::from_json(&fs::read_to_string(path).ok()?).ok()?;
    let cover = path.with_file_name("cover.jpg");
    let phrases = phrase_names(&chart);
    let phrase_sections = phrase_sections(&chart, &phrases);
    let level_notes = level_notes(&chart);
    let techniques = techniques_played(&chart);
    let chord_names = chord_names(&chart);
    let has_audio = if chart.meta.source.kind == "guitarpro" {
        recording(path, &chart, false).is_some()
    } else {
        chart.audio.backing.is_some()
    };
    let entry = SongEntry {
        cover: cover.is_file().then(|| library_id(root, &cover)),
        id: library_id(root, path),
        title: chart.meta.title,
        artist: chart.meta.artist,
        duration: chart.meta.duration,
        tuning: chart.arrangement.tuning.name,
        arrangement: chart.arrangement.name,
        arrangement_type: chart.arrangement.kind,
        notes: chart.notes.len(),
        chords: chart.chords.len(),
        album: chart.meta.album.clone(),
        year: chart.meta.year,
        source: chart.meta.source.kind.clone(),
        has_audio,
        max_difficulty: chart.arrangement.max_difficulty,
        phrases,
        phrase_sections,
        level_notes,
        techniques,
        chord_names,
        others: Vec::new(),
    };
    Some(Parsed { stamp, entry, file: chart.meta.source.file })
}

/// Phrase names in order of first appearance, rests aside.
fn phrase_names(chart: &Chart) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for p in &chart.phrases {
        if !p.name.starts_with("rest") && !names.contains(&p.name) {
            names.push(p.name.clone());
        }
    }
    names
}

/// Notes and chords played with each technique at the hardest level.
fn techniques_played(chart: &Chart) -> BTreeMap<&'static str, usize> {
    let top = chart.arrangement.max_difficulty;
    let mut out = BTreeMap::new();
    let played = chart.notes.iter().filter(|n| n.levels[1] >= top).map(|n| &n.techniques);
    let strummed = chart.chords.iter().filter(|c| c.levels[1] >= top).map(|c| &c.techniques);
    for t in played.chain(strummed).flatten() {
        for name in technique_names(t) {
            *out.entry(name).or_insert(0) += 1;
        }
    }
    out
}

/// The techniques `t` asks for, by the chart's names.
fn technique_names(t: &Techniques) -> impl Iterator<Item = &'static str> {
    let on = |x: Option<bool>| x == Some(true);
    [
        ("hammerOn", on(t.hammer_on)),
        ("pullOff", on(t.pull_off)),
        ("slide", t.slide_to.is_some()),
        ("bend", t.bend.is_some_and(|b| b > 0.0)),
        ("vibrato", on(t.vibrato)),
        ("palmMute", on(t.palm_mute)),
        ("mute", on(t.mute)),
        ("harmonic", on(t.harmonic)),
        ("pinchHarmonic", on(t.pinch_harmonic)),
        ("tremolo", on(t.tremolo)),
        ("tap", on(t.tap)),
    ]
    .into_iter()
    .filter_map(|(name, used)| used.then_some(name))
}

/// The chords strummed at the hardest level, by name, in the order they first come.
fn chord_names(chart: &Chart) -> Vec<String> {
    let top = chart.arrangement.max_difficulty;
    let mut names: Vec<String> = Vec::new();
    for c in chart.chords.iter().filter(|c| c.levels[1] >= top) {
        let Some(name) = chart.chord_templates.get(c.template).map(|t| t.name.trim()) else { continue };
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Notes and chords played at each level 0..max_difficulty.
fn level_notes(chart: &Chart) -> Vec<usize> {
    let top = chart.arrangement.max_difficulty as usize;
    let mut out = vec![0; top + 1];
    let ranges = chart.notes.iter().map(|n| n.levels).chain(chart.chords.iter().map(|c| c.levels));
    for [lo, hi] in ranges {
        for count in out.iter_mut().take((hi as usize).min(top) + 1).skip(lo as usize) {
            *count += 1;
        }
    }
    out
}

/// The part of the song (section name, as written) where each phrase of `names` is first played.
fn phrase_sections(chart: &Chart, names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|name| {
            let start = chart.phrases.iter().find(|p| &p.name == name).map_or(0.0, |p| p.start);
            chart.sections.iter().find(|s| s.start <= start + 1e-6 && start < s.end - 1e-6).map_or_else(String::new, |s| s.name.clone())
        })
        .collect()
}

fn library_id(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// Song files under `dir` (sub-folders too): audio, feedpaks, and what the pipeline's plugins
/// import.
fn music_files(dir: &Path, depth: usize, importer: &Importer, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for path in entries.flatten().map(|e| e.path()) {
        let hidden = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if hidden {
            continue;
        }
        if path.is_dir() && import::kind_of(&path).is_none() {
            if depth < 4 {
                music_files(&path, depth + 1, importer, out);
            }
        } else if path.is_dir() {
            out.push(path); // a song packed as a folder (feedpak): its stems are not songs
        } else if matches!(import::kind_of(&path), Some("audio" | "feedpak")) || (import::kind_of(&path).is_none() && importer.accepts(&path)) {
            out.push(path);
        }
    }
}

/// `id` inside the library, never outside it.
fn resolve(root: &Path, id: &str) -> Result<PathBuf, String> {
    let rel = Path::new(id);
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(format!("chemin de morceau invalide : {id}"));
    }
    Ok(root.join(rel))
}

/// A chord of an MP3's chord chart: how many beats strum it, how many of those muted (the
/// recognition was unsure). In order of first appearance.
#[derive(Serialize)]
struct SongChord {
    name: String,
    beats: u32,
    muted: u32,
}

/// The chords the player may correct: those of a chord chart made from an MP3 (none otherwise).
#[tauri::command]
async fn song_chords(app: State<'_, App>, id: String) -> Result<Vec<SongChord>, String> {
    let path = resolve(&app.library, &id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let chart = opensmith_game::Chart::load(&path).map_err(|e| e.to_string())?;
        let mut out: Vec<SongChord> = Vec::new();
        if !chart.transcribed() || !chart.arrangement.name.eq_ignore_ascii_case("chords") {
            return Ok(out);
        }
        for c in chart.chords.iter().filter(|c| c.levels[1] == chart.arrangement.max_difficulty) {
            let name = &chart.chord_templates[c.template].name;
            let muted = c.techniques.as_ref().and_then(|t| t.mute) == Some(true);
            match out.iter_mut().find(|s| &s.name == name) {
                Some(s) => {
                    s.beats += 1;
                    s.muted += muted as u32;
                }
                None => out.push(SongChord { name: name.clone(), beats: 1, muted: muted as u32 }),
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Replaces chords everywhere in an MP3's chord chart (`changes`: "G=Em"…); how many beats changed.
#[tauri::command]
async fn fix_chords(app: State<'_, App>, importer: State<'_, Importer>, id: String, changes: Vec<String>) -> Result<u32, String> {
    let path = resolve(&app.library, &id)?;
    let importer = importer.inner().clone();
    tauri::async_runtime::spawn_blocking(move || importer.fix_chords(&path, &changes)).await.map_err(|e| e.to_string())?
}

/// The rules of an MP3's chord chart today (`chord_chart.RULES` in the converter), at the end of
/// its generator: a song imported with older ones is charted again.
const CHORD_RULES: &str = "chords/2";

/// Library folders of the MP3 songs to chart again: their chord chart is missing or made with
/// older rules, and their guitar stem is there to make it from.
fn outdated_charts(root: &Path, songs: &[SongEntry]) -> Vec<PathBuf> {
    let read = |path: &Path| fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let mut out = Vec::new();
    for song in songs.iter().filter(|s| s.source == "audio") {
        let Ok(chart) = resolve(root, &song.id) else { continue };
        let Some(folder) = chart.parent() else { continue };
        let current = read(&folder.join("song_chart.chords.json"))
            .and_then(|c| c["meta"]["generator"].as_str().map(|g| g.ends_with(&format!(" {CHORD_RULES}"))))
            .unwrap_or(false);
        let stem = read(&chart).and_then(|c| c["audio"]["guitar"].as_str().map(|g| folder.join(g).is_file())).unwrap_or(false);
        if !current && stem {
            out.push(folder.to_path_buf());
        }
    }
    out
}

/// Queues charting again the MP3 songs imported with older rules (`outdated_charts`): how many.
#[tauri::command]
async fn refresh_charts(app: State<'_, App>, importer: State<'_, Importer>) -> Result<usize, String> {
    let (root, charts) = (app.library.clone(), app.charts.clone());
    let importer = importer.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let folders = outdated_charts(&root, &Index::of(&root, &charts).songs);
        for folder in &folders {
            importer.refresh(folder);
        }
        folders.len()
    })
    .await
    .map_err(|e| e.to_string())
}

/// The song of chart `id` (its folder: every part, its audio and cover) as a `.feedpak` at `path`.
#[tauri::command]
async fn export_feedpak(app: State<'_, App>, importer: State<'_, Importer>, id: String, path: String) -> Result<(), String> {
    let chart = resolve(&app.library, &id)?;
    let folder = chart.parent().ok_or("chemin de morceau invalide")?.to_path_buf();
    let importer = importer.inner().clone();
    tauri::async_runtime::spawn_blocking(move || importer.export_feedpak(&folder, Path::new(&path))).await.map_err(|e| e.to_string())?
}

/// A song Riffroad writes and records in `style` (rock, punk, blues, metal, ballad), put in the
/// library: its id. A few seconds.
#[tauri::command]
async fn compose_song(app: State<'_, App>, style: String) -> Result<String, String> {
    let style = opensmith_session::songwriter::Style::from_name(&style).ok_or_else(|| format!("style inconnu : {style}"))?;
    let seed = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let root = app.library.clone();
    let library = root.clone();
    let path = tauri::async_runtime::spawn_blocking(move || compose::compose(&library, style, seed)).await.map_err(|e| e.to_string())??;
    eprintln!("morceau composé : {}", path.display());
    Ok(library_id(&root, &path))
}

/// Read off the main thread: imports land while a song is played.
#[tauri::command]
async fn cloud_status(cloud: State<'_, cloud::Cloud>) -> Result<cloud::Status, String> {
    Ok(cloud.status().await)
}

#[tauri::command]
async fn cloud_sign_in(cloud: State<'_, cloud::Cloud>, email: String, password: String, create: bool, lang: String) -> Result<cloud::Status, String> {
    cloud.sign_in(&email, &password, create, &lang).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_sign_out(cloud: State<'_, cloud::Cloud>) -> Result<(), String> {
    cloud.sign_out().await;
    Ok(())
}

#[tauri::command]
async fn cloud_reset_password(cloud: State<'_, cloud::Cloud>, email: String, lang: String) -> Result<(), String> {
    cloud.reset_password(&email, &lang).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_events(cloud: State<'_, cloud::Cloud>) -> Result<Vec<opensmith_cloud::Event>, String> {
    cloud.events().await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_profile(cloud: State<'_, cloud::Cloud>) -> Result<opensmith_cloud::Profile, String> {
    cloud.profile().await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_set_name(cloud: State<'_, cloud::Cloud>, name: String) -> Result<opensmith_cloud::Profile, String> {
    cloud.set_name(&name).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_board(cloud: State<'_, cloud::Cloud>) -> Result<opensmith_cloud::Board, String> {
    cloud.board().await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_friends(cloud: State<'_, cloud::Cloud>) -> Result<opensmith_cloud::Friends, String> {
    cloud.friends().await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_add_friend(cloud: State<'_, cloud::Cloud>, code: String) -> Result<opensmith_cloud::Friends, String> {
    cloud.add_friend(&code).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_remove_friend(cloud: State<'_, cloud::Cloud>, code: String) -> Result<opensmith_cloud::Friends, String> {
    cloud.remove_friend(&code).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_set_card(cloud: State<'_, cloud::Cloud>, card: opensmith_cloud::Card) -> Result<(), String> {
    cloud.set_card(&card).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_rival(cloud: State<'_, cloud::Cloud>) -> Result<Option<opensmith_cloud::Rival>, String> {
    cloud.rival().await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_submit(cloud: State<'_, cloud::Cloud>, run: opensmith_cloud::Score) -> Result<opensmith_cloud::Board, String> {
    cloud.submit(&run).await.map_err(|e| e.code())
}

/// Signed in with Google: the browser opens Google's page, then comes back to the app.
#[tauri::command]
async fn cloud_sign_in_google(cloud: State<'_, cloud::Cloud>, lang: String) -> Result<cloud::Status, String> {
    let id_token = google::id_token(&reqwest::Client::new(), &lang).await.map_err(|e| e.code())?;
    cloud.sign_in_idp(&id_token).await.map_err(|e| e.code())
}

/// Whether the e-mail is confirmed now (after its link was clicked).
#[tauri::command]
async fn cloud_check(cloud: State<'_, cloud::Cloud>) -> Result<cloud::Status, String> {
    cloud.check().await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_send_verification(cloud: State<'_, cloud::Cloud>, lang: String) -> Result<(), String> {
    cloud.send_verification(&lang).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_pull(cloud: State<'_, cloud::Cloud>, slot: String) -> Result<Option<opensmith_cloud::Save>, String> {
    cloud.pull(&slot).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_push(cloud: State<'_, cloud::Cloud>, slot: String, data: serde_json::Value, base_version: u64) -> Result<cloud::Pushed, String> {
    cloud.push(&slot, data, base_version).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_history(cloud: State<'_, cloud::Cloud>, slot: String) -> Result<Vec<opensmith_cloud::Version>, String> {
    cloud.history(&slot).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_restore(cloud: State<'_, cloud::Cloud>, slot: String, version: u64) -> Result<opensmith_cloud::Save, String> {
    cloud.restore(&slot, version).await.map_err(|e| e.code())
}

#[tauri::command]
async fn cloud_delete_account(cloud: State<'_, cloud::Cloud>) -> Result<(), String> {
    cloud.delete_account().await.map_err(|e| e.code())
}

/// The library as read now, under a version (a hash of its list); its songs only when that
/// version is not the one the page already holds (`known`): a thousand songs weigh 2 MB to parse.
#[derive(Serialize)]
struct LibraryRead {
    version: String,
    songs: Option<Vec<SongEntry>>,
}

#[tauri::command]
async fn library(app: State<'_, App>, known: Option<String>) -> Result<LibraryRead, String> {
    let (root, charts) = (app.library.clone(), app.charts.clone());
    let (songs, version) = tauri::async_runtime::spawn_blocking(move || {
        let songs = Index::of(&root, &charts).songs;
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        serde_json::to_string(&songs).unwrap_or_default().hash(&mut hash);
        (songs, format!("{:016x}", hash.finish()))
    })
    .await
    .map_err(|e| e.to_string())?;
    let fresh = known.as_deref() != Some(&version);
    if fresh {
        eprintln!("bibliothèque : {} morceau(x) dans {}", songs.len(), app.library.display());
        let tab = |s: &SongEntry| !s.has_audio && s.source == "guitarpro";
        if songs.iter().any(|s| tab(s) || s.others.iter().any(tab)) {
            tauri::async_runtime::spawn_blocking(opensmith_session::tab::prepare);
        }
    }
    Ok(LibraryRead { version, songs: fresh.then_some(songs) })
}

/// Files dropped on the window: songs and tabs are queued for conversion, folders returned
/// (the app makes them its music folder).
#[tauri::command]
fn import_paths(importer: State<'_, Importer>, paths: Vec<String>) -> Dropped {
    dropped_paths(&importer, paths)
}

fn dropped_paths(importer: &Importer, paths: Vec<String>) -> Dropped {
    let mut dropped = Dropped { jobs: Vec::new(), folders: Vec::new(), ignored: Vec::new() };
    for p in paths {
        let path = PathBuf::from(&p);
        if path.is_dir() && import::kind_of(&path).is_none() {
            dropped.folders.push(p);
        } else if let Some(job) = importer.add(&path) {
            eprintln!("conversion demandée : {}", path.display());
            dropped.jobs.push(job);
        } else {
            dropped.ignored.push(p);
        }
    }
    dropped
}

/// Places the Guitar Pro tab found next to song file `path` on its converted song.
#[tauri::command]
fn place_tab(app: State<'_, App>, importer: State<'_, Importer>, path: String) -> Result<Job, String> {
    let file = PathBuf::from(&path);
    let tab = import::tab_for(&file).ok_or("aucune tablature de ce morceau dans le dossier")?;
    let id = Index::of(&app.library, &app.charts).converted(&file).first().cloned().ok_or("ce morceau n'est pas encore converti")?;
    let folder = app.library.join(&id).parent().map(Path::to_path_buf).ok_or("dossier du morceau introuvable")?;
    Ok(importer.place_tab(&tab, &folder))
}

#[tauri::command]
fn imports(importer: State<'_, Importer>) -> Queue {
    importer.queue()
}

/// The extensions the pipeline's plugins import, besides audio and Guitar Pro (asked again: a
/// plugin may have been installed since the app started).
#[tauri::command]
async fn import_formats(importer: State<'_, Importer>) -> Result<Vec<String>, String> {
    let importer = importer.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        importer.learn_formats();
        importer.plugin_formats()
    })
    .await
    .map_err(|e| e.to_string())
}

/// Every song file of a folder (sub-folders too) not yet in the library, queued in order.
#[tauri::command]
async fn import_folder(app: State<'_, App>, importer: State<'_, Importer>, path: String) -> Result<Vec<Job>, String> {
    let dir = PathBuf::from(&path);
    if !dir.is_dir() {
        return Err(format!("dossier introuvable : {path}"));
    }
    let (library, charts, importer) = (app.library.clone(), app.charts.clone(), importer.inner().clone());
    let jobs = tauri::async_runtime::spawn_blocking(move || queue_folder(&library, &charts, &importer, &dir)).await.map_err(|e| e.to_string())?;
    eprintln!("dossier importé : {} morceau(x) en file depuis {path}", jobs.len());
    Ok(jobs)
}

fn queue_folder(library: &Path, charts: &Charts, importer: &Importer, dir: &Path) -> Vec<Job> {
    let index = Index::of(library, charts);
    let mut files = Vec::new();
    music_files(dir, 0, importer, &mut files);
    files.sort();
    files.iter().filter(|f| index.converted(f).is_empty()).filter_map(|f| importer.add(f)).collect()
}

#[tauri::command]
fn set_import_paused(importer: State<'_, Importer>, on: bool) {
    importer.set_paused(on);
}

#[tauri::command]
fn cancel_queued_imports(importer: State<'_, Importer>) {
    importer.cancel_queued();
}

#[tauri::command]
fn cancel_import(importer: State<'_, Importer>, id: u32) {
    importer.cancel(id);
}

#[tauri::command]
fn dismiss_import(importer: State<'_, Importer>, id: u32) {
    importer.dismiss(id);
}

/// The song files of a folder of the Mac, with their chart when already converted.
#[tauri::command]
async fn scan_folder(app: State<'_, App>, importer: State<'_, Importer>, path: String) -> Result<Vec<MusicFile>, String> {
    let dir = PathBuf::from(&path);
    if !dir.is_dir() {
        return Err(format!("dossier introuvable : {path}"));
    }
    let (library, charts, importer) = (app.library.clone(), app.charts.clone(), importer.inner().clone());
    tauri::async_runtime::spawn_blocking(move || {
        let index = Index::of(&library, &charts);
        let mut files = Vec::new();
        music_files(&dir, 0, &importer, &mut files);
        files.sort();
        files
            .into_iter()
            .map(|f| {
                let made = index.converted(&f);
                let song = made.first().cloned();
                let tab = import::tab_for(&f);
                let folder = song.as_ref().and_then(|id| library.join(id).parent().map(Path::to_path_buf));
                MusicFile {
                    name: f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    size: fs::metadata(&f).map(|m| m.len()).unwrap_or(0),
                    tab_placed: matches!((&folder, &tab), (Some(d), Some(t)) if import::tab_placed(d, t)),
                    tab: tab.and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned())),
                    song,
                    songs: made.len(),
                    path: f.to_string_lossy().into_owned(),
                }
            })
            .collect()
    })
    .await
    .map_err(|e| e.to_string())
}

/// The recording and its optional separate guitar. Prefer a finished mix in the library,
/// separate stems in the game. A tab still plays if its recording has gone missing.
fn recording(path: &Path, chart: &Chart, preview: bool) -> Option<(PathBuf, Option<PathBuf>)> {
    let tab = chart.meta.source.kind == "guitarpro";
    let file = |name: &Option<String>| {
        let path = path.with_file_name(name.as_ref()?);
        (!tab || path.is_file()).then_some(path)
    };
    let mix = file(&chart.audio.mix);
    if preview && let Some(mix) = &mix {
        return Some((mix.clone(), None));
    }
    let guitar = file(&chart.audio.guitar).filter(|p| tab || p.is_file());
    if let Some(backing) = file(&chart.audio.backing) {
        return Some((backing, guitar));
    }
    if tab {
        return mix.or(guitar).map(|p| (p, None));
    }
    None
}

fn song_track(path: &Path, chart: &mut Chart, shift: Option<f64>, rate: u32) -> Result<Option<Track>, String> {
    if let Some((audio, stem)) = recording(path, chart, false) {
        let track = match stem {
            Some(guitar) => load_track_with_stem(&audio, &guitar, rate),
            None => {
                chart.audio.guitar = None;
                load_track(&audio, rate)
            }
        }
        .map_err(|e| e.to_string())?;
        return Ok(Some(match shift {
            Some(s) => track.transposed(s, f64::from(rate)),
            None => track,
        }));
    }
    if chart.meta.source.kind != "guitarpro" {
        return Ok(None);
    }
    chart.audio.offset = 0.0;
    chart.audio.guitar = None;
    opensmith_session::tab::backing(chart, rate).map_err(str::to_string)
}

/// Loads a song into the session (count-in position, stopped) and returns its chart as written,
/// so the highway indexes the same notes as the game.
#[tauri::command]
async fn load_song(
    app: State<'_, App>,
    id: String,
    start_level: u32,
    levels: HashMap<String, u32>,
    dynamic: Option<bool>,
    guitar: Option<GuitarTuning>,
) -> Result<serde_json::Value, String> {
    let path = resolve(&app.library, &id)?;
    app.session.send(Command::StartLevel(start_level));
    app.session.send(Command::Dynamic(dynamic.unwrap_or(true)));
    let sample_rate = app.sample_rate;
    let (json, chart, track) = tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
        let text = fs::read_to_string(&path).map_err(|e| format!("{} : {e}", path.display()))?;
        let mut chart = Chart::from_json(&text).map_err(|e| e.to_string())?;
        // Played on the guitar as it is tuned: the chart takes its tuning, the audio follows.
        let shift = guitar.as_ref().and_then(|g| chart.retune_to(&g.strings, &g.name));
        let track = song_track(&path, &mut chart, shift, sample_rate)?;
        let mut json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        json["audio"]["offset"] = chart.audio.offset.into();
        if chart.audio.guitar.is_none() {
            json["audio"]["guitar"] = serde_json::Value::Null;
        }
        if let Some(s) = shift {
            json["arrangement"]["tuning"] = serde_json::to_value(&chart.arrangement.tuning).map_err(|e| e.to_string())?;
            json["transposed"] = s.into();
            eprintln!("morceau transposé de {s:+.2} demi-tons pour la guitare en {}", chart.arrangement.tuning.name);
        }
        Ok((json, chart, track))
    })
    .await
    .map_err(|e| e.to_string())??;
    eprintln!(
        "morceau chargé : {} ({} notes, {} accords, accompagnement {})",
        chart.meta.title,
        chart.notes.len(),
        chart.chords.len(),
        track.as_ref().map_or("absent".to_string(), |t| format!("{:.1} s", t.frames() as f64 / sample_rate as f64)),
    );
    app.session.send(Command::Load { chart: Box::new(chart), track, start: -COUNT_IN, levels });
    Ok(json)
}

/// A lesson (a chart the app makes): every note from the start, over a metronome on its beats,
/// or over the `band` the app laid on them (the learning path's exercises).
#[tauri::command]
fn load_lesson(app: State<'_, App>, json: String, band: Option<opensmith_session::band::Band>) -> Result<serde_json::Value, String> {
    let chart = Chart::from_json(&json).map_err(|e| e.to_string())?;
    let value: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let beats: Vec<(f64, bool)> = chart.beats.iter().map(|b| (b.time, b.bar.is_some())).collect();
    let seconds = chart.meta.duration + 0.5;
    let track = match &band {
        Some(b) => opensmith_session::band::band(b, seconds, app.sample_rate),
        None => metronome(&beats, seconds, app.sample_rate),
    };
    app.session.send(Command::StartLevel(chart.arrangement.max_difficulty));
    app.session.send(Command::Dynamic(false));
    eprintln!("leçon chargée : {} ({} notes, {} accords)", chart.meta.title, chart.notes.len(), chart.chords.len());
    app.session.send(Command::Load { chart: Box::new(chart), track: Some(track), start: -COUNT_IN, levels: HashMap::new() });
    Ok(value)
}

/// A sound the app made (interface, crowd), to play later by name: the body holds its mono
/// samples (f32, little-endian), the headers its `name` and `rate` (Hz).
#[tauri::command]
fn add_sound(app: State<'_, App>, request: tauri::ipc::Request<'_>) -> Result<(), String> {
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else { return Err("son attendu en binaire".into()) };
    let header = |key: &str| request.headers().get(key).and_then(|v| v.to_str().ok()).map(str::to_string);
    let name = header("name").ok_or("son sans nom")?;
    let rate: f64 = header("rate").and_then(|r| r.parse().ok()).ok_or("son sans fréquence")?;
    let samples = bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
    app.session.send(Command::AddSound { name, rate, samples });
    Ok(())
}

/// Plays a sound added before at linear `gain`, now or at song time `at`.
#[tauri::command]
fn play_sound(app: State<'_, App>, name: String, gain: f32, at: Option<f64>) {
    app.session.send(Command::Sound { name, gain, at });
}

/// The looping background sound (the crowd) glides to `gain`; none fades it out.
#[tauri::command]
fn set_bed(app: State<'_, App>, name: Option<String>, gain: f32) {
    app.session.send(Command::Bed { name, gain });
}

/// How forgiving the judge is (lenient, normal, strict), from the next song.
/// Wait mode (lessons): the song stops on each note or chord until the guitar plays it.
#[tauri::command]
fn set_wait(app: State<'_, App>, on: bool) {
    app.session.send(Command::Wait(on));
}

#[tauri::command]
fn set_judging(app: State<'_, App>, name: String) -> Result<(), String> {
    let judging = Judging::by_name(&name).ok_or_else(|| format!("jugement inconnu : {name}"))?;
    app.session.send(Command::Judging(judging));
    Ok(())
}

/// The player's progress (scores, phrase levels, mastery), kept in the library folder.
#[tauri::command]
fn read_progress(app: State<'_, App>) -> String {
    fs::read_to_string(app.library.join(PROGRESS)).unwrap_or_else(|_| "{}".into())
}

/// Saves the progress.
#[tauri::command]
fn write_progress(app: State<'_, App>, json: String) -> Result<(), String> {
    write_atomic(&app.library.join(PROGRESS), &json)
}

/// The career mode's save, kept with the library like the progress; "null" before the first.
#[tauri::command]
fn read_career(app: State<'_, App>) -> String {
    fs::read_to_string(app.library.join(CAREER)).unwrap_or_else(|_| "null".into())
}

#[tauri::command]
fn write_career(app: State<'_, App>, json: String) -> Result<(), String> {
    write_atomic(&app.library.join(CAREER), &json)
}

/// Writes `json` to `path` atomically: a crash mid-write keeps the previous file.
fn write_atomic(path: &Path, json: &str) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let mut file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(json.as_bytes()).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Seconds of a song played while it is chosen in the library, and the fades at their ends (it
/// loops).
const PREVIEW_SECONDS: f64 = 30.0;
const PREVIEW_FADES: (f64, f64) = (1.5, 2.5);

/// The song `id` plays in the background, as when browsing songs: its chorus (else from a third
/// of the way in), looping, at `gain`; `None` fades it out.
#[tauri::command]
async fn preview_song(app: State<'_, App>, id: Option<String>, gain: f32) -> Result<(), String> {
    let asked = app.previews.fetch_add(1, Ordering::SeqCst) + 1;
    // The old preview must fade even when its replacement takes time or fails to load.
    app.session.send(Command::Bed { name: None, gain: 0.0 });
    let Some(id) = id else { return Ok(()) };
    let path = resolve(&app.library, &id)?;
    let (samples, rate) = tauri::async_runtime::spawn_blocking(move || preview_of(&path)).await.map_err(|e| e.to_string())??;
    if app.previews.load(Ordering::SeqCst) == asked {
        app.session.send(Command::AddSound { name: "preview".into(), rate: f64::from(rate), samples });
        app.session.send(Command::Bed { name: Some("preview".into()), gain });
    }
    Ok(())
}

/// Where a song's preview starts (s of its audio): its first chorus, else a third of the way in.
fn preview_start(chart: &Chart) -> f64 {
    let chorus = chart.sections.iter().find(|s| {
        let name = s.name.to_lowercase();
        (name.contains("chorus") || name.contains("refrain")) && s.start > 5.0
    });
    let start = chorus.map_or(chart.meta.duration / 3.0, |s| s.start) + chart.audio.offset;
    start.min(chart.meta.duration - PREVIEW_SECONDS).max(0.0)
}

/// A short, looping excerpt of the recording or of the selected Guitar Pro part.
fn preview_of(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let mut chart = Chart::load(path).map_err(|e| format!("{} : {e}", path.display()))?;
    let (mut out, rate, fades) = if let Some((audio, guitar)) = recording(path, &chart, true) {
        let start = preview_start(&chart);
        let (mut out, rate) = read_excerpt(&audio, start, PREVIEW_SECONDS).map_err(|e| e.to_string())?;
        if let Some(guitar) = guitar
            && let Ok((stem, r)) = read_excerpt(&guitar, start, PREVIEW_SECONDS)
            && r == rate
        {
            out.iter_mut().zip(stem).for_each(|(o, v)| *o += v);
        }
        (out, rate, PREVIEW_FADES)
    } else if chart.meta.source.kind == "guitarpro" {
        chart.audio.offset = 0.0;
        let (out, rate) = opensmith_session::tab::preview(&chart, preview_start(&chart), PREVIEW_SECONDS)
            .ok_or_else(|| format!("{} : tablature vide", path.display()))?;
        // A short riff may consist of just a few attacks. Keep the first one audible.
        (out, rate, (0.01, 0.15))
    } else {
        return Err(format!("{} : pas d’enregistrement", path.display()));
    };
    let r = f64::from(rate);
    let (fade_in, fade_out) = ((fades.0 * r).max(1.0) as usize, (fades.1 * r).max(1.0) as usize);
    let n = out.len();
    for (i, v) in out.iter_mut().enumerate() {
        *v *= (i as f32 / fade_in as f32).min(1.0) * ((n - i) as f32 / fade_out as f32).min(1.0);
    }
    Ok((out, rate))
}

/// A song's picture (a library path from `library`), as raw JPEG bytes. Read off the main thread:
/// a library opening asks for the pictures of every tile it shows.
#[tauri::command]
async fn song_cover(app: State<'_, App>, path: String) -> Result<tauri::ipc::Response, String> {
    let file = resolve(&app.library, &path)?;
    let bytes = tauri::async_runtime::spawn_blocking(move || fs::read(&file).map_err(|e| format!("{} : {e}", file.display())))
        .await
        .map_err(|e| e.to_string())??;
    Ok(tauri::ipc::Response::new(bytes))
}

#[tauri::command]
fn play(app: State<'_, App>) {
    app.session.send(Command::Play);
}

#[tauri::command]
fn pause(app: State<'_, App>) {
    app.session.send(Command::Pause);
}

#[tauri::command]
fn seek(app: State<'_, App>, time: f64) {
    app.session.send(Command::Seek(time));
}

#[tauri::command]
fn set_volume(app: State<'_, App>, gain: f32) {
    app.session.send(Command::Volume(gain));
}

/// Playback speed (1: as recorded); the pitch stays the same.
#[tauri::command]
fn set_speed(app: State<'_, App>, rate: f64) {
    app.session.send(Command::Rate(rate));
}

/// Loop Trainer: loops `riff` from its start (a `pass` event each time round), or stops looping.
#[tauri::command]
fn set_riff(app: State<'_, App>, riff: Option<RiffLoop>) {
    app.session.send(Command::Riff(riff));
}

/// Song time now and the game events since the last call: once per rendered frame.
#[tauri::command]
fn poll(app: State<'_, App>) -> PollView {
    let p = app.session.poll();
    for e in &p.events {
        match e {
            UiEvent::Phrase { name, accuracy, level, next_level, .. } => {
                eprintln!("phrase {name} : {:.0} % (niveau {} → {})", accuracy * 100.0, level + 1, next_level + 1)
            }
            UiEvent::End => eprintln!("fin du morceau"),
            UiEvent::Pass { score } => eprintln!("passe : {} / {}", score.hits, score.hits + score.misses),
            _ => {}
        }
    }
    PollView { time: p.time, playing: p.playing, events: p.events, peak: p.peak, rate: p.rate }
}

#[tauri::command]
fn configure_input(app: State<'_, App>, settings: InputSettings) {
    app.session.send(Command::InputChannel(settings.input_channel));
    app.session.send(Command::Monitoring(settings.monitor));
    app.session.send(Command::InputGain(10f32.powf(settings.input_gain_db / 20.0)));
    app.session.send(Command::InputOffset(settings.input_offset_ms / 1000.0));
    app.session.send(Command::Volume(settings.backing_volume));
    app.session.send(Command::MonitorGain(settings.monitor_volume));
    app.session.send(Command::StemVolume(settings.stem_volume));
}

/// The amp as the player set it: a model and its knobs (0..1), sent at start and on every change.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AmpSettings {
    model: String,
    gain: f32,
    bass: f32,
    mid: f32,
    treble: f32,
    volume: f32,
    delay: f32,
    reverb: f32,
    gate: bool,
    /// The noise gate's threshold (dBFS); `None`: the channel's own.
    #[serde(default)]
    gate_db: Option<f32>,
}

#[tauri::command]
fn configure_amp(app: State<'_, App>, amp: AmpSettings) -> Result<(), String> {
    let model = AmpModel::from_name(&amp.model).ok_or_else(|| format!("ampli inconnu : {}", amp.model))?;
    let knobs = AmpKnobs {
        gain: amp.gain,
        bass: amp.bass,
        mid: amp.mid,
        treble: amp.treble,
        volume: amp.volume,
        delay: amp.delay,
        reverb: amp.reverb,
        gate: amp.gate,
    };
    let mut chain = ChainParams::default().with_amp(model, knobs);
    if let Some(db) = amp.gate_db {
        chain.gate.threshold_db = db.clamp(-90.0, -20.0);
    }
    app.session.send(Command::Amp(chain));
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutputDevice {
    name: String,
    current: bool,
}

/// Whether a device with these sample rate ranges can run the engine at `rate`: the others
/// (a virtual input at 96 kHz only) would fail to open, the engine staying on the device before.
fn runs_at(rates: &[(u32, u32)], rate: u32) -> bool {
    rates.iter().any(|&(lo, hi)| (lo..=hi).contains(&rate))
}

/// Where the sound can go: the Mac's speakers, headphones, an audio interface…
#[tauri::command]
async fn audio_outputs(app: State<'_, App>) -> Result<Vec<OutputDevice>, String> {
    let current = app.session.info().map(|i| i.output_name);
    let devices = tauri::async_runtime::spawn_blocking(list_devices).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    Ok(devices
        .into_iter()
        .filter(|d| d.output_channels > 0 && runs_at(&d.output_rates, app.sample_rate))
        .map(|d| OutputDevice { current: current.as_deref() == Some(d.name.as_str()), name: d.name })
        .collect())
}

/// Plays through another output device (`None`: the Mac's default); the song in progress stops.
#[tauri::command]
fn set_output(app: State<'_, App>, name: Option<String>) {
    app.session.send(Command::Output(name));
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InputDevice {
    channels: u16,
    name: String,
    current: bool,
    rocksmith: bool,
}

/// What can feed the guitar: the USB guitar cable, an audio interface, the Mac's microphone…
#[tauri::command]
async fn audio_inputs(app: State<'_, App>) -> Result<Vec<InputDevice>, String> {
    let current = app.session.info().map(|i| i.input_name);
    let devices = tauri::async_runtime::spawn_blocking(list_devices).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    Ok(devices
        .into_iter()
        .filter(|d| d.input_channels > 0 && runs_at(&d.input_rates, app.sample_rate))
        .map(|d| InputDevice { current: current.as_deref() == Some(d.name.as_str()), rocksmith: d.rocksmith, channels: d.input_channels, name: d.name })
        .collect())
}

/// Listens to another input device (`None`: the USB guitar cable, else the default input); the
/// song in progress stops.
#[tauri::command]
fn set_input(app: State<'_, App>, name: Option<String>) {
    app.session.send(Command::Input(name));
}

/// Demo mode: the game plays every note itself (no guitar needed).
/// Difficulty changed in the pause menu: dynamic, or every phrase at `level`, from the next one.
#[tauri::command]
fn set_difficulty(app: State<'_, App>, dynamic: bool, level: u32) {
    app.session.send(Command::Difficulty { dynamic, level });
}

#[tauri::command]
fn set_autopilot(app: State<'_, App>, on: bool) {
    app.session.send(Command::Autopilot(on));
}

/// Takes of what the guitar plays during songs, in the library's hidden `.takes` folder: to
/// replay them offline and tune the detection (`opensmith-replay`). They stay on this Mac.
#[tauri::command]
fn set_recording(app: State<'_, App>, on: bool) {
    app.session.send(Command::Record(on.then(|| app.library.join(".takes"))));
}

/// Tuner mode: the pitch of the ringing string streams in the poll events.
#[tauri::command]
fn set_tuner(app: State<'_, App>, on: bool) {
    app.session.send(Command::Tuner(on));
}

/// Plays clicks and measures how late the player's strums come (result in the poll events).
#[tauri::command]
fn calibrate_latency(app: State<'_, App>) {
    app.session.send(Command::Calibrate);
}

/// A timing of the interface (how long a click took to show), into the log.
#[tauri::command]
fn perf_log(line: String) {
    eprintln!("perf : {line}");
}

#[tauri::command]
fn audio_status(app: State<'_, App>) -> AudioStatus {
    let info = app.session.info();
    AudioStatus {
        input_channel: info.as_ref().map_or(0, |i| i.input_channel),
        input_channels: info.as_ref().map_or(0, |i| i.input_channels),
        ready: info.is_some(),
        error: app.session.error(),
        input: info.as_ref().map(|i| i.input_name.clone()),
        rocksmith: info.as_ref().is_some_and(|i| i.input_kind == InputKind::Rocksmith),
        output: info.as_ref().map(|i| i.output_name.clone()),
        monitor: info.as_ref().is_some_and(|i| i.monitor),
        switch_error: app.session.switch_error(),
        round_trip_ms: app.session.stats().map(|s| s.round_trip_ms),
        library: app.library.display().to_string(),
        autoplay: std::env::var("OPENSMITH_AUTOPLAY").ok(),
        autoimport: std::env::var("OPENSMITH_IMPORT").ok(),
        tour: std::env::var("OPENSMITH_TOUR").ok(),
    }
}

/// The song converter. `OPENSMITH_PIPELINE` if set. A development build runs the repository's
/// `pipeline-ingest` with `uv run`; a built app runs the copy it carries in its resources,
/// installed into its data folder (~/Library/Application Support/…) on the first import.
fn pipeline(resources: Option<PathBuf>, data: Option<PathBuf>) -> Option<Pipeline> {
    if let Some(dir) = std::env::var_os("OPENSMITH_PIPELINE") {
        return Pipeline::uv(Path::new(&dir));
    }
    if cfg!(debug_assertions) {
        return Pipeline::uv(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../pipeline-ingest"));
    }
    let resources = resources.filter(|r| r.join("pipeline-ingest").is_dir())?;
    Pipeline::bundled(&resources, &data?)
}

/// `OPENSMITH_LIBRARY`, else OpenSmith in the music folder (a development build: the
/// repository's `out` folder when there is one).
fn library_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("OPENSMITH_LIBRARY") {
        return dir.into();
    }
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../out");
    if cfg!(debug_assertions) && dev.is_dir() {
        return dev.canonicalize().unwrap_or(dev);
    }
    // The system's music folder: ~/Music, XDG_MUSIC_DIR (named in the user's language), Windows' Music.
    dirs::audio_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join("Music")).join("OpenSmith")
}

/// Written in the library: the demo songs already put in it, one name a line, so that a player
/// who deletes one does not get it back, and a demo shipped later still arrives. (Empty: written
/// when the first demo was the only one.)
const DEMO_PLACED: &str = ".demo";
const FIRST_DEMO: &str = "OpenSmith - First Riff";

/// Puts the demo songs the app carries (`resources/demo`, one folder each) in the library, each
/// once.
fn place_demo(resources: &Path, library: &Path) {
    let marker = library.join(DEMO_PLACED);
    let mut placed: Vec<String> = match fs::read_to_string(&marker) {
        Ok(text) if text.trim().is_empty() => vec![FIRST_DEMO.into()],
        Ok(text) => text.lines().map(str::to_string).collect(),
        Err(_) => Vec::new(),
    };
    let before = placed.len();
    let mut songs: Vec<PathBuf> = fs::read_dir(resources.join("demo")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    songs.sort();
    for song in songs {
        let Some(name) = song.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        if placed.contains(&name) {
            continue;
        }
        let dest = library.join(&name);
        if !dest.exists() {
            if fs::create_dir_all(&dest).is_err() {
                continue;
            }
            for file in fs::read_dir(&song).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file()) {
                let _ = fs::copy(&file, dest.join(file.file_name().unwrap_or_default()));
            }
        }
        placed.push(name);
    }
    if placed.len() != before || !marker.exists() {
        let _ = fs::write(marker, placed.join("\n"));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let config = EngineConfig::default();
    let sample_rate = config.sample_rate;
    let session = SessionHandle::spawn(
        move |d: Devices| Engine::start(EngineConfig { input: d.input, output: d.output, input_channel: d.input_channel, monitor: d.monitor, ..config.clone() }).map(EngineBackend).map_err(|e| e.to_string()),
        SessionConfig::default(),
    );
    // Backing track volume (`OPENSMITH_VOLUME`, linear; 0 for silent test runs).
    if let Some(gain) = std::env::var("OPENSMITH_VOLUME").ok().and_then(|v| v.parse().ok()) {
        session.send(Command::Volume(gain));
    }
    let root = library_dir();
    let _ = fs::create_dir_all(&root);
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(cloud::Cloud::new(cloud::Config::from_env(), Box::new(cloud::FileKeep::in_app_data("app.opensmith.desktop"))))
        .setup(move |app| {
            // The page shows the window once drawn; should it fail, the window appears anyway.
            if let Some(window) = app.get_webview_window("main") {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    let _ = window.show();
                });
            }
            if let Ok(resources) = app.path().resource_dir() {
                place_demo(&resources, &root);
            }
            let pipeline = pipeline(app.path().resource_dir().ok(), app.path().app_data_dir().ok());
            if pipeline.is_none() {
                eprintln!("uv introuvable : la conversion de morceaux est désactivée");
            }
            let handle = app.handle().clone();
            app.manage(Importer::new(root.clone(), pipeline, move |job| {
                match job.state {
                    JobState::Done => eprintln!("conversion terminée : {} en {:.0} s", job.title.as_deref().unwrap_or(&job.name), job.elapsed),
                    JobState::Failed => eprintln!("conversion échouée : {} : {}", job.name, job.error.as_deref().unwrap_or("?")),
                    _ => {}
                }
                let _ = handle.emit("import", job);
            }));
            app.manage(App { session, library: root, sample_rate, charts: Charts::default(), previews: Arc::default() });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            cloud_status,
            cloud_sign_in,
            cloud_sign_out,
            cloud_reset_password,
            cloud_pull,
            cloud_push,
            cloud_history,
            cloud_restore,
            cloud_check,
            cloud_sign_in_google,
            cloud_send_verification,
            cloud_events,
            cloud_profile,
            cloud_set_name,
            cloud_board,
            cloud_submit,
            cloud_rival,
            cloud_friends,
            cloud_add_friend,
            cloud_remove_friend,
            cloud_set_card,
            cloud_delete_account,
            library,
            compose_song,
            load_song,
            load_lesson,
            add_sound,
            play_sound,
            set_bed,
            set_judging,
            set_wait,
            play,
            pause,
            seek,
            set_volume,
            set_speed,
            set_riff,
            poll,
            audio_status,
            perf_log,
            song_chords,
            fix_chords,
            export_feedpak,
            refresh_charts,
            import_paths,
            imports,
            import_folder,
            set_import_paused,
            cancel_queued_imports,
            cancel_import,
            dismiss_import,
            import_formats,
            place_tab,
            scan_folder,
            configure_input,
            configure_amp,
            audio_outputs,
            set_output,
            audio_inputs,
            set_input,
            set_autopilot,
            set_recording,
            set_difficulty,
            set_tuner,
            calibrate_latency,
            song_cover,
            preview_song,
            read_progress,
            read_career,
            write_career,
            write_progress
        ])
        .build(tauri::generate_context!())
        .expect("Riffroad n'a pas pu démarrer")
        .run(|app, event| {
            // The import under way stops with the app and starts again at the next launch.
            if let tauri::RunEvent::Exit = event
                && let Some(importer) = app.try_state::<Importer>()
            {
                importer.shutdown();
            }
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn devices_that_cannot_run_at_the_engine_rate_are_not_offered() {
        assert!(runs_at(&[(44_100, 44_100), (48_000, 48_000), (96_000, 96_000)], 48_000));
        assert!(runs_at(&[(8_000, 192_000)], 48_000));
        assert!(!runs_at(&[(96_000, 96_000)], 48_000), "Wave Link's virtual inputs");
        assert!(!runs_at(&[], 48_000));
    }

    #[test]
    #[ignore = "the note tracker on the WAV in OPENSMITH_TRACK_WAV"]
    fn notes_heard_in_a_recording() {
        use opensmith_dsp::{NoteTracker as Tracker, TrackerConfig, TrackerEvent};
        let Ok(wav) = std::env::var("OPENSMITH_TRACK_WAV") else { return };
        let (x, _) = read_excerpt(Path::new(&wav), 0.0, 600.0).unwrap();
        for db in [0.0f32, 6.0, 12.0, 20.0] {
            let g = 10f32.powf(db / 20.0);
            let mut tracker = Tracker::new(TrackerConfig::default());
            let mut notes = Vec::new();
            for block in x.chunks(128) {
                let b: Vec<f32> = block.iter().map(|v| v * g).collect();
                tracker.process(&b, |e| {
                    if let TrackerEvent::NoteOn { midi, clarity, .. } = e {
                        notes.push((midi, (clarity * 100.0) as i32));
                    }
                });
            }
            eprintln!("gain +{db} dB: {} notes {:?}", notes.len(), &notes[..notes.len().min(12)]);
        }
    }

    #[test]
    #[ignore = "opens every input of this Mac"]
    fn which_inputs_open() {
        for d in list_devices().unwrap().into_iter().filter(|d| d.input_channels > 0) {
            let r = Engine::start(EngineConfig { input: Some(d.name.clone()), ..EngineConfig::default() });
            eprintln!("{} ({} ch, {:?}, {}): {}", d.name, d.input_channels, d.input_rates, d.interface, r.map_or_else(|e| e.to_string(), |_| "ok".into()));
        }
    }

    #[test]
    #[ignore = "times the scan of the music folder in OPENSMITH_TIME_LIBRARY"]
    fn library_scan_time() {
        let Ok(root) = std::env::var("OPENSMITH_TIME_LIBRARY") else { return };
        let charts = Charts::default();
        for pass in ["first", "again"] {
            let t = std::time::Instant::now();
            let n = Index::of(Path::new(&root), &charts).songs.len();
            eprintln!("{pass}: {n} songs in {:.2} s", t.elapsed().as_secs_f64());
        }
        for song in Index::of(Path::new(&root), &charts).songs.iter().filter(|s| s.has_audio).take(3) {
            let t = std::time::Instant::now();
            let (preview, rate) = preview_of(&Path::new(&root).join(&song.id)).unwrap();
            eprintln!("preview of {}: {:.1} s of sound in {:.3} s", song.title, preview.len() as f64 / f64::from(rate), t.elapsed().as_secs_f64());
        }
    }

    #[test]
    #[ignore = "times the loading of songs of the music folder in OPENSMITH_TIME_LIBRARY"]
    fn song_load_time() {
        let Ok(root) = std::env::var("OPENSMITH_TIME_LIBRARY") else { return };
        let songs = Index::of(Path::new(&root), &Charts::default()).songs;
        let step = (songs.len() / 8).max(1);
        let shipped = songs.iter().filter(|s| s.id.ends_with("song_chart.json") && Path::new(&root).join(&s.id).with_file_name("backing.ogg").is_file());
        for song in songs.iter().filter(|s| s.has_audio).step_by(step).take(8).chain(shipped) {
            let path = Path::new(&root).join(&song.id);
            let t = std::time::Instant::now();
            let mut chart = Chart::from_json(&fs::read_to_string(&path).unwrap()).unwrap();
            let read = t.elapsed().as_secs_f64();
            let backing = path.with_file_name(chart.audio.backing.as_ref().or(chart.audio.mix.as_ref()).unwrap());
            let track = match chart.audio.guitar.as_ref().map(|g| path.with_file_name(g)).filter(|g| g.is_file()) {
                Some(guitar) => load_track_with_stem(&backing, &guitar, 48_000).unwrap(),
                None => load_track(&backing, 48_000).unwrap(),
            };
            let decoded = t.elapsed().as_secs_f64();
            let shift = chart.retune_to(&[40, 45, 50, 55, 59, 64], "E Standard");
            let _ = shift.map(|s| track.transposed(s, 48_000.0));
            let total = t.elapsed().as_secs_f64();
            eprintln!(
                "{:<40} {:>5.0} s of audio: chart {:.3} s, decode {:.3} s, transpose {} {:.3} s, total {:.3} s",
                song.title.chars().take(40).collect::<String>(),
                track.frames() as f64 / 48_000.0,
                read,
                decoded - read,
                shift.map_or("—".into(), |s| format!("{s:+.2}")),
                total - decoded,
                total,
            );
        }
    }

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("opensmith-app-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_tab_preview_finds_music_even_after_a_long_rest() {
        let root = scratch("tab-playback");
        let path = root.join("song_chart.json");
        let mut tab = Chart::from_json(&chart("Study", "study.gp5")).unwrap();
        tab.meta.source.kind = "guitarpro".into();
        tab.meta.duration = 90.0;
        tab.phrases.push(opensmith_game::chart::Phrase { name: "A".into(), start: 0.0, end: 90.0, max_difficulty: 0 });
        tab.notes.push(opensmith_game::chart::Note { time: 68.0, string: 0, fret: 3, sustain: 0.25, levels: [0, 0], techniques: None });
        fs::write(&path, serde_json::to_string(&tab).unwrap()).unwrap();

        // A lead part may rest throughout the usual excerpt. Find its actual notes.
        let (preview, rate) = preview_of(&path).unwrap();
        assert!(preview.len() <= 30 * rate as usize);
        assert!(preview.iter().take(rate as usize / 2).any(|v| v.abs() > 0.01));
        let part = &Index::of(&root, &Charts::default()).songs[0];
        assert!(!part.has_audio, "synthesis must not claim there is a recording");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tab_playback_keeps_rests_and_uses_the_retuned_chart_once() {
        let root = scratch("tab-track");
        let path = root.join("song_chart.json");
        let mut tab = Chart::from_json(&chart("Study", "study.gp5")).unwrap();
        tab.meta.source.kind = "guitarpro".into();
        tab.meta.duration = 2.0;
        tab.arrangement.max_difficulty = 1;
        tab.phrases.push(opensmith_game::chart::Phrase { name: "A".into(), start: 0.0, end: 2.0, max_difficulty: 1 });
        tab.notes.push(opensmith_game::chart::Note { time: 0.0, string: 1, fret: 7, sustain: 0.3, levels: [0, 0], techniques: None });
        tab.notes.push(opensmith_game::chart::Note { time: 0.5, string: 0, fret: 3, sustain: 0.2, levels: [1, 1], techniques: None });
        tab.chord_templates.push(opensmith_game::chart::ChordTemplate {
            name: "F5".into(), frets: vec![3, 3, 3, -1, -1, -1], fingers: vec![1, 1, 1, -1, -1, -1],
        });
        tab.chords.push(opensmith_game::chart::Chord { time: 1.5, template: 0, sustain: 0.0, levels: [0, 1], strum: None, techniques: None });
        tab.audio.backing = Some("missing.wav".into());
        tab.audio.guitar = Some("missing-guitar.wav".into());
        tab.audio.offset = 1.5;
        let shift = tab.retune_to(&[38, 45, 50, 55, 59, 64], "Drop D");
        assert_eq!(shift, Some(2.0));
        let track = song_track(&path, &mut tab, shift, 44_100).unwrap().unwrap();
        assert_eq!(track.frames(), 88_200);
        assert_eq!(tab.audio.offset, 0.0);
        assert!(tab.audio.guitar.is_none() && !track.has_stem());
        let audible = |a: usize, b: usize| track.samples()[2 * a..2 * b].iter().any(|v| v.abs() > 0.01);
        assert!(!audible(0, 21_900), "do not play easier alternatives");
        assert!(audible(22_050, 30_000));
        assert!(!audible(44_100, 66_000), "keep the rest between the note and chord");
        assert!(audible(66_150, 73_000));
        // Open D plus three frets is F2. Transposing the synth a second time would give G2.
        let mut tuner = opensmith_dsp::TunerAnalyzer::new(opensmith_dsp::TunerConfig {
            sample_rate: 44_100.0, min_clarity: 0.5, ..Default::default()
        });
        let note: Vec<_> = track.samples().chunks_exact(2).skip(23_000).take(tuner.window()).map(|f| f[0]).collect();
        let pitch = tuner.analyze(&note).expect("a ringing F2").midi;
        assert!((pitch - 41.0).abs() < 0.2, "heard MIDI {pitch}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_recorded_tab_uses_its_mix_for_preview_and_its_stems_for_practice() {
        let root = scratch("recorded-tab");
        let path = root.join("song_chart.json");
        let mut tab = Chart::from_json(&chart("Study", "study.gp5")).unwrap();
        tab.meta.source.kind = "guitarpro".into();
        let recording = root.join("mix.ogg");
        fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../engine-rt/session/tests/data/a-then-e.ogg"), &recording).unwrap();
        tab.audio.mix = Some("mix.ogg".into());
        fs::write(&path, serde_json::to_string(&tab).unwrap()).unwrap();
        let (mix, rate) = preview_of(&path).unwrap();
        assert!(mix.iter().any(|v| v.abs() > 0.01));
        let track = song_track(&path, &mut tab, None, rate).unwrap().unwrap();
        assert_eq!(track.samples(), load_track(&recording, rate).unwrap().samples());
        assert!(Index::of(&root, &Charts::default()).songs[0].has_audio);

        tab.audio.backing = Some("backing.ogg".into());
        tab.audio.guitar = Some("guitar.ogg".into());
        fs::copy(&recording, root.join("backing.ogg")).unwrap();
        fs::copy(&recording, root.join("guitar.ogg")).unwrap();
        fs::write(&path, serde_json::to_string(&tab).unwrap()).unwrap();
        assert_eq!(preview_of(&path).unwrap().0, mix, "the preview should not double the mix");
        let track = song_track(&path, &mut tab, None, rate).unwrap().unwrap();
        assert!(track.has_stem());
        fs::remove_file(recording).unwrap();
        let combined = preview_of(&path).unwrap().0;
        assert!(combined.iter().zip(&mix).all(|(v, m)| (v - 2.0 * m).abs() < 1e-5));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn silent_charts_and_empty_tabs_do_not_acquire_an_accompaniment() {
        let root = scratch("no-audio");
        let path = root.join("song_chart.json");
        let mut song = Chart::from_json(&chart("Study", "study.gp5")).unwrap();
        assert!(song_track(&path, &mut song, None, 48_000).unwrap().is_none());
        song.meta.source.kind = "guitarpro".into();
        assert!(song_track(&path, &mut song, None, 48_000).unwrap().is_none());
        fs::write(&path, serde_json::to_string(&song).unwrap()).unwrap();
        assert!(preview_of(&path).is_err());
        song.meta.duration = 1e12;
        assert!(song_track(&path, &mut song, None, 48_000).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_preview_starts_on_the_chorus_else_a_third_in_and_stays_inside_the_song() {
        let mut song = Chart::from_json(&chart("Song", "song.mp3")).unwrap();
        song.meta.duration = 240.0;
        assert_eq!(preview_start(&song), 80.0);
        let span = |name: &str, start: f64| opensmith_game::chart::Span { name: name.into(), start, end: start + 20.0 };
        song.sections = vec![span("intro", 0.0), span("verse", 12.0), span("Chorus", 52.5), span("chorus", 110.0)];
        song.audio.offset = 1.5;
        assert_eq!(preview_start(&song), 54.0);
        song.sections = vec![span("chorus", 225.0)];
        assert_eq!(preview_start(&song), 240.0 - PREVIEW_SECONDS);
    }

    fn chart(title: &str, file: &str) -> String {
        format!(
            r#"{{"format":"opensmith-chart","version":1,
            "meta":{{"title":"{title}","artist":"A","album":null,"year":null,"duration":8.0,"source":{{"kind":"audio","file":"{file}"}},"generator":"test"}},
            "audio":{{"backing":null,"guitar":null,"mix":null,"offset":0.0}},
            "arrangement":{{"name":"Lead","type":"lead","tuning":{{"name":"Drop C","strings":[36,43,48,53,57,62]}},"capo":0,"maxDifficulty":0}},
            "tempo":{{"bpm":120.0,"timeSignature":[4,4]}},
            "beats":[{{"time":0.0,"bar":1}}],"sections":[],"phrases":[],"chordTemplates":[],
            "notes":[],"chords":[],"anchors":[],"handShapes":[]}}"#
        )
    }

    #[test]
    fn a_song_tells_the_techniques_and_chords_it_plays_at_its_hardest_level() {
        let mut song = Chart::from_json(&chart("Song", "song.mp3")).unwrap();
        song.arrangement.max_difficulty = 2;
        let template = |name: &str| opensmith_game::chart::ChordTemplate { name: name.into(), frets: vec![0; 6], fingers: vec![0; 6] };
        song.chord_templates = vec![template("Em"), template(""), template("G"), template("C")];
        let note = |levels: [u32; 2], techniques: Option<Techniques>| opensmith_game::chart::Note { time: 0.0, string: 0, fret: 3, sustain: 0.0, levels, techniques };
        let pm = Techniques { palm_mute: Some(true), ..Techniques::default() };
        let slide = Techniques { slide_to: Some(5), hammer_on: Some(false), bend: Some(0.0), ..Techniques::default() };
        // Easy levels only: not counted.
        song.notes = vec![note([0, 2], Some(pm.clone())), note([1, 2], Some(slide)), note([0, 1], Some(pm.clone())), note([2, 2], None)];
        let chord = |template: usize, levels: [u32; 2], techniques: Option<Techniques>| opensmith_game::chart::Chord { time: 0.0, template, sustain: 0.0, levels, strum: None, techniques };
        song.chords = vec![chord(2, [0, 2], None), chord(1, [2, 2], None), chord(0, [2, 2], Some(pm)), chord(2, [2, 2], None), chord(3, [0, 1], None)];
        assert_eq!(techniques_played(&song), BTreeMap::from([("palmMute", 2), ("slide", 1)]));
        assert_eq!(chord_names(&song), ["G", "Em"]);
    }

    #[test]
    fn mp3_songs_with_older_chord_charts_are_charted_again() {
        let root = scratch("outdated");
        // An MP3 with its guitar stem: chord chart from older rules, from today's, none; a tab; an MP3 without its stem.
        let song = |name: &str, kind: &str, stem: bool, chords: Option<&str>| {
            let folder = root.join(name);
            fs::create_dir_all(&folder).unwrap();
            let main = chart(name, "x.mp3").replace(r#""kind":"audio""#, &format!(r#""kind":"{kind}""#));
            let main = if stem { main.replace(r#""guitar":null"#, r#""guitar":"guitar.ogg""#) } else { main };
            fs::write(folder.join("song_chart.json"), main).unwrap();
            if stem {
                fs::write(folder.join("guitar.ogg"), b"ogg").unwrap();
            }
            if let Some(generator) = chords {
                fs::write(folder.join("song_chart.chords.json"), chart(name, "x.mp3").replace(r#""generator":"test""#, &format!(r#""generator":"{generator}""#))).unwrap();
            }
        };
        song("old", "audio", true, Some("opensmith-ingest 0.1.0"));
        song("today", "audio", true, Some(&format!("opensmith-ingest 0.1.0 {CHORD_RULES}")));
        song("before-chords", "audio", true, None);
        song("tab", "guitarpro", true, None);
        song("no-stem", "audio", false, Some("opensmith-ingest 0.1.0"));
        let songs = Index::of(&root, &Charts::default()).songs;
        let mut found: Vec<String> = outdated_charts(&root, &songs).iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        found.sort();
        assert_eq!(found, ["before-chords", "old"]);
    }

    #[test]
    fn the_shipped_chord_charts_are_made_with_todays_rules() {
        // The converter's `chord_chart.RULES` and the app's CHORD_RULES say the same.
        let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../demo");
        let mut seen = 0;
        for song in fs::read_dir(&demo).unwrap().flatten() {
            let Ok(text) = fs::read_to_string(song.path().join("song_chart.chords.json")) else { continue };
            let chart: serde_json::Value = serde_json::from_str(&text).unwrap();
            let generator = chart["meta"]["generator"].as_str().unwrap();
            assert!(generator.ends_with(&format!(" {CHORD_RULES}")), "{}: {generator}", song.path().display());
            seen += 1;
        }
        assert!(seen >= 3);
    }

    #[test]
    fn the_demo_song_lands_in_the_library_once() {
        let root = scratch("demo");
        let (resources, library) = (root.join("resources"), root.join("library"));
        fs::create_dir_all(resources.join("demo/Band - Demo")).unwrap();
        fs::create_dir_all(&library).unwrap();
        fs::write(resources.join("demo/Band - Demo/song_chart.json"), chart("Demo", "demo")).unwrap();
        fs::write(resources.join("demo/Band - Demo/backing.wav"), b"RIFF").unwrap();
        place_demo(&resources, &library);
        assert_eq!(fs::read(library.join("Band - Demo/backing.wav")).unwrap(), b"RIFF");
        assert!(library.join("Band - Demo/song_chart.json").is_file());
        // Deleted by the player: it stays deleted.
        fs::remove_dir_all(library.join("Band - Demo")).unwrap();
        place_demo(&resources, &library);
        assert!(!library.join("Band - Demo").exists());
    }

    #[test]
    fn a_demo_shipped_later_reaches_a_library_that_had_the_first_one() {
        let root = scratch("demo-later");
        let (resources, library) = (root.join("resources"), root.join("library"));
        for name in [FIRST_DEMO, "Band - Rock"] {
            fs::create_dir_all(resources.join("demo").join(name)).unwrap();
            fs::write(resources.join("demo").join(name).join("backing.ogg"), b"OggS").unwrap();
        }
        // A library from the days of the one demo: its marker empty, the first demo deleted.
        fs::create_dir_all(&library).unwrap();
        fs::write(library.join(DEMO_PLACED), "").unwrap();
        place_demo(&resources, &library);
        assert!(library.join("Band - Rock/backing.ogg").is_file());
        assert!(!library.join(FIRST_DEMO).exists());
        assert_eq!(fs::read_to_string(library.join(DEMO_PLACED)).unwrap(), format!("{FIRST_DEMO}\nBand - Rock"));
    }

    #[test]
    fn a_folder_queues_the_songs_not_yet_in_the_library_in_order() {
        let root = scratch("folder");
        let (library, dir) = (root.join("library"), root.join("music"));
        fs::create_dir_all(library.join("night-drive")).unwrap();
        fs::create_dir_all(dir.join("more")).unwrap();
        for f in ["night-drive.mp3", "backstage.mp3", "more/tour-bus.flac", "more/Crowd Surf.mp3", "notes.txt", ".hidden.mp3"] {
            fs::write(dir.join(f), b"song").unwrap();
        }
        // Night Drive is already in the library, imported from that very file.
        fs::write(library.join("night-drive/song_chart.json"), chart("Night Drive", "night-drive.mp3")).unwrap();
        let charts = Charts::default();
        let importer = Importer::new(library.clone(), None, |_| {});
        importer.set_paused(true);

        let names = |jobs: Vec<Job>| jobs.into_iter().map(|j| j.name).collect::<Vec<_>>();
        let queued = names(queue_folder(&library, &charts, &importer, &dir));
        assert_eq!(queued, ["backstage.mp3", "Crowd Surf.mp3", "tour-bus.flac"]);
        // Dropped again while it waits: nothing is queued twice.
        queue_folder(&library, &charts, &importer, &dir);
        assert_eq!(importer.queue().jobs.len(), 3);

        // A chart rewritten is read again, the others come from the cache.
        assert_eq!(Index::of(&library, &charts).songs[0].title, "Night Drive");
        fs::write(library.join("night-drive/song_chart.json"), chart("Night Drive (live)", "night-drive.mp3")).unwrap();
        assert_eq!(Index::of(&library, &charts).songs[0].title, "Night Drive (live)");
        assert_eq!(charts.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_other_arrangements_of_a_song_come_with_it() {
        let library = scratch("arrangements").join("library");
        fs::create_dir_all(library.join("night-drive")).unwrap();
        let song = library.join("night-drive");
        fs::write(song.join("song_chart.json"), chart("Night Drive", "night-drive.mp3")).unwrap();
        let part = |name: &str, kind: &str| chart("Night Drive", "night-drive.mp3").replace(r#""name":"Lead","type":"lead""#, &format!(r#""name":"{name}","type":"{kind}""#));
        fs::write(song.join("song_chart.rhythm.json"), part("Rhythm", "rhythm")).unwrap();
        fs::write(song.join("song_chart.bass.json"), part("Bass", "bass")).unwrap();
        let charts = Charts::default();
        let songs = Index::of(&library, &charts).songs;
        assert_eq!(songs.len(), 1, "one song, not three");
        let parts: Vec<(&str, &str, &str)> =
            songs[0].others.iter().map(|o| (o.id.as_str(), o.arrangement.as_str(), o.arrangement_type.as_str())).collect();
        assert_eq!(parts, [("night-drive/song_chart.bass.json", "Bass", "bass"), ("night-drive/song_chart.rhythm.json", "Rhythm", "rhythm")]);
        assert_eq!(charts.lock().unwrap().len(), 3, "each one cached");
        let json = serde_json::to_value(&songs[0]).unwrap();
        assert_eq!(json["others"][1]["arrangementType"], "rhythm");
        assert!(json["others"][0].get("others").is_none());
    }

    #[test]
    fn a_feedpak_folder_is_one_song_not_a_folder_of_stems() {
        let root = scratch("feedpak");
        let (library, dir) = (root.join("library"), root.join("music"));
        let pack = dir.join("Night Drive.feedpak");
        fs::create_dir_all(pack.join("stems")).unwrap();
        fs::create_dir_all(&library).unwrap();
        for f in ["manifest.yaml", "stems/full.ogg", "stems/guitar.ogg"] {
            fs::write(pack.join(f), b"pack").unwrap();
        }
        fs::write(dir.join("Crowd Surf.feedpak"), b"zip").unwrap();
        let importer = Importer::new(library.clone(), None, |_| {});
        importer.set_paused(true);

        let queued: Vec<_> = queue_folder(&library, &Charts::default(), &importer, &dir).into_iter().map(|j| j.name).collect();
        assert_eq!(queued, ["Crowd Surf.feedpak", "Night Drive.feedpak"]);
        // Dropped on the window, the pack folder is a song to convert, not a music folder.
        let dropped = dropped_paths(&importer, vec![pack.to_string_lossy().into_owned()]);
        assert!(dropped.folders.is_empty() && dropped.jobs.len() == 1);
    }
}
