// the core crate on a tokio thread of its own, the ui asks for things and picks up the answers between frames without ever waiting on the network

use crate::audio::stream::StreamBuffer;
use mochy_core::integrations::discord::{Activity, Discord, DiscordStatus};
use mochy_core::integrations::scrobble::{self, Accounts, Listen};
use mochy_core::library::{AppSettings, Library, LibrarySnapshot};
use mochy_core::modules::{self, Module};
use mochy_core::profiles::{self, Check, Registry};
use mochy_core::updater::{self, Prepared, Release};
use mochy_core::link::{DeviceView, LinkHub, LinkStateView, PairingView, PlayerMirror};
use mochy_core::local::LocalMusic;
use mochy_core::lyrics::models::{Lyrics, LyricsProvider, LyricsQuery};
use mochy_core::lyrics::service::LyricsService;
use mochy_core::recommend::{self, Recommender, RowKind, Taste};
use mochy_core::youtube::innertube::InnerTube;
use mochy_core::youtube::models::{ArtistPage, FeedSection, HomePage, MoodSection, NextResult, SearchSuggestions, SongItem, StreamInfo, WatchEndpoint, YTItem};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// id for the local liked songs collection when opened from home or the library tab
#[allow(dead_code)]
pub const LOCAL_LIKED_ID: &str = "local:liked";

// picked covers are cropped to a 720px square like the phone's export size
const PICKED_COVER_SIZE: u32 = 720;
const PICKED_COVER_QUALITY: u8 = 92;

// songs download a megabyte at a time because youtube slows down long open ended reads
const DOWNLOAD_CHUNK: u64 = 1 << 20;
const DOWNLOAD_TRIES: usize = 3;
// how many times a song's link is swapped for a fresh one before giving up on it
const MAX_REFRESHES: usize = 3;
// a phone's song comes over in bigger pieces since the wi-fi has no youtube throttle, and a dropped piece is tried this many times while the phone is looked for again
const LINK_CHUNK: u64 = 4 << 20;
const LINK_TRIES: usize = 6;
const STREAM_TIMEOUT: Duration = Duration::from_secs(25);
const IMAGE_TIMEOUT: Duration = Duration::from_secs(15);

// pixels ready for the gpu, premultiplied rgba plus colour stats worked out off the main thread
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub grid: Vec<f32>,
    pub glare: Option<f32>,
    pub theme: Option<[f32; 3]>,
}

// where the playing audio stream comes from and its container metadata for the stream info sheet
#[derive(Clone, Debug, Default)]
pub struct StreamMeta {
    pub provider: String,
    pub codec: String,
    pub mime: Option<String>,
    pub sample_rate: Option<i64>,
    pub bitrate: Option<i64>,
    pub loudness_db: Option<f64>,
    pub file_size: Option<u64>,
    pub media_id: String,
    // the paired phone a song streams from, named in the stream info
    pub device: Option<String>,
}

// a song ready to play, with its bytes arriving in the background and what youtube says about it
pub struct Playable {
    pub buffer: Arc<StreamBuffer>,
    pub duration: Option<f64>,
    pub loudness_db: Option<f64>,
    pub meta: StreamMeta,
}

// an album or a playlist, the way their page shows it
#[derive(Clone)]
pub struct Collection {
    pub title: String,
    pub subtitle: String,
    pub cover: Option<String>,
    pub songs: Vec<SongItem>,
}

// which album or playlist to open, the id is youtube's browse id for albums and the playlist id for playlists
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CollectionId {
    Album(String),
    Playlist(String),
}

// storage numbers shown in settings -> storage
#[derive(Clone, Copy, Debug, Default)]
pub struct StorageStats {
    pub library_bytes: u64,
    pub local_tracks: usize,
    pub local_bytes: u64,
    pub covers_bytes: u64,
}

pub enum Reply {
    Home(Result<HomePage, String>),
    // one kind of home's recommendation rows, sent as soon as it's ready rather than waiting on the slowest
    Recommended(RowKind, Vec<FeedSection>),
    // a picture picked for the playlist sheet's cover
    PickedPicture(PathBuf),
    // live shows and music videos off the pages of the artists played most
    ArtistVideos { live: Vec<SongItem>, music: Vec<SongItem> },
    Collection { id: CollectionId, result: Result<Collection, String> },
    Image { key: String, pixels: Option<Pixels> },
    // the lyrics found, and every source that answered, for the source picker
    Lyrics { song_id: String, lyrics: Option<Lyrics>, picked: Option<LyricsProvider> },
    // which sources have lyrics for a song and how well timed they are (3 word, 2 line, 1 plain)
    LyricsScan { song_id: String, found: Vec<(LyricsProvider, i32)> },
    Canvas { song_id: String, clip: Option<PathBuf> },
    CollectionCanvas { key: String, clip: Option<PathBuf> },
    Stream { song_id: String, result: Result<Playable, String> },
    Next { song_id: String, result: Result<NextResult, String> },
    // more songs for autoplay, carrying on the radio that seed started
    More { seed: String, result: Result<NextResult, String> },
    Settings(AppSettings),
    Storage(StorageStats),
    Toast(String),
    // every speaker this computer has, for the device output page
    Outputs(Vec<crate::audio::OutputChoice>),
    Integration(IntegrationNews),
    Update(UpdateNews),
    Search { query: String, filter: Option<String>, result: Result<SearchOutcome, String> },
    SearchMore { query: String, filter: String, result: Result<(Vec<YTItem>, Option<String>), String> },
    SearchSuggestions { query: String, suggestions: SearchSuggestions },
    Moods(Result<Vec<MoodSection>, String>),
    Category { browse_id: String, result: Result<Vec<YTItem>, String> },
    Artist { id: String, result: Result<ArtistData, String> },
    ArtistEditorial { id: String, apple: Option<crate::canvas::ArtistEditorial> },
    Profiles(ProfileNews),
    Modules(Vec<Module>),
    ArtistClip { id: String, clip: Option<PathBuf> },
    SongAbout { song_id: String, about: mochy_core::song_about::SongAbout },
    VideoStream { song_id: String, stream: Option<mochy_core::youtube::models::VideoStreamInfo> },
}

// what came back from the profile list, either the list after a change, a passcode check, or a problem
pub enum ProfileNews {
    Changed(Registry),
    Checked { id: String, result: Check },
    Failed(String),
}

// changes to the profile list, passcodes are hashed slowly on purpose so all of it runs off the ui thread
pub enum ProfileEdit {
    Create(String),
    Rename { id: String, name: String },
    Delete(String),
    Passcode { id: String, code: Option<String> },
    Check { id: String, code: String },
}

// what a search found, the top answer and sections for all, or one flat list with continuation for a filter
#[derive(Clone, Default)]
pub struct SearchOutcome {
    pub top: Option<YTItem>,
    pub sections: Vec<FeedSection>,
    pub items: Vec<YTItem>,
    pub corrected_query: Option<String>,
    pub did_you_mean: Option<String>,
    pub continuation: Option<String>,
}

// an artist's page from youtube, with apple music's banner, bio and moving picture when it has them
#[derive(Clone)]
pub struct ArtistData {
    pub page: ArtistPage,
    pub apple: Option<crate::canvas::ArtistEditorial>,
}

// what github said about updates, and how a download is going
pub enum UpdateNews {
    Available(Release),
    UpToDate { manual: bool },
    CheckFailed { message: String, manual: bool },
    Progress(f32),
    Ready(Prepared),
    Failed(String),
}

// what came back from the scrobble sites and their sign-ins
pub enum IntegrationNews {
    LastfmSignedIn { user: String, session: String },
    LastfmFailed(String),
    ListenbrainzChecked(Result<String, String>),
    ScrobbleFailed(String),
}

// changes to the playlists made on this computer
pub enum PlaylistEdit {
    // songs into one of yours, one from a song's sheet or a whole album or playlist
    AddAll { songs: Vec<SongItem>, playlist_id: String, name: String },
    Remove { song_id: String, playlist_id: String },
    // a song dragged onto another's spot in one of yours
    Move { playlist_id: String, song_id: String, onto: String },
    // a new playlist of yours, with its cover and the songs it was made for already in it
    Create { id: String, name: String, description: Option<String>, cover: Option<CoverPick>, songs: Vec<SongItem> },
    // a new name and description, and a new cover when one was picked
    Edit { id: String, name: String, description: Option<String>, cover: Option<CoverPick> },
    Delete(String),
    TogglePin(String),
}

// a playlist cover chosen in its sheet, one of the drawn styles by its key, or a picture on disk still to be cropped
#[derive(Clone, Debug)]
pub enum CoverPick {
    Style(String),
    Picture(PathBuf),
}

// which lyrics to fetch, the usual (a remembered pick or the best source), a fresh automatic search, or one source in particular
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LyricsPick {
    Usual,
    Auto,
    Provider(LyricsProvider),
}

// library answers travel on their own channel so the shell can read them alongside network replies
#[allow(dead_code)]
pub enum LibraryReply {
    Snapshot(LibrarySnapshot),
    CoverError(String),
}

// mochy link and remote playback events coming back from the background hub
#[allow(dead_code)]
pub enum LinkReply {
    State(LinkStateView),
    Command(Value),
    Toast(String),
    PairResult(Result<DeviceView, String>),
    PairingResult(Result<PairingView, String>),
    SyncResult { id: String, result: Result<String, String> },
    RemoteError(String),
}

enum Request {
    Home,
    Recommend { hide_explicit: bool },
    Image { key: String, url: String, width: u32, height: u32, blur: f32, fit: bool },
    Lyrics(SongItem, LyricsPick),
    LyricsScan(SongItem),
    Canvas { song: SongItem, high_quality: bool },
    CollectionCanvas { key: String, title: String, artist: String, is_album: bool, first_song: Option<SongItem>, high_quality: bool },
    Stream { song: SongItem, high_quality: bool, fresh: bool },
    // songs keep failing, so playback's connections and youtube session start over
    Recover,
    Next(String),
    More { seed: String, continuation: Option<String> },
    Collection(CollectionId),
    Library,
    SetPlaylistCover { playlist_id: String, cover: Option<String> },
    PickPlaylistCover { playlist_id: String },
    PickPicture,
    Outputs,
    // a song living on a paired phone, copied into this computer's music folder
    SaveFromDevice(SongItem),
    ToggleLike(SongItem),
    Playlist(PlaylistEdit),
    RecordPlay(SongItem),
    RecordListen { song: SongItem, started_ms: i64, listened_ms: i64 },
    GetSettings,
    UpdateSettings(AppSettings),
    StorageStats,
    ClearCache,
    ExportUserData,
    ImportUserData,
    PickMusicFolder,
    RescanLocal,
    LinkState,
    LinkOpenPairing,
    LinkClosePairing,
    LinkPair { peer_id: Option<String>, address: Option<String>, code: String },
    LinkUpdateDevice { id: String, patch: Value },
    LinkUnlink(String),
    LinkSync(String),
    LinkRemoteStart(String),
    LinkRemoteStop,
    LinkRemoteWatch(bool),
    LinkRemoteCommand { action: String, position: Option<f64>, value: Option<Value> },
    LinkRemoteQueue { action: String, index: i64 },
    LinkRemotePlay { songs: Vec<SongItem>, index: usize, position: f64, mode: String, title: Option<String> },
    LinkHandOver { id: String, songs: Vec<SongItem>, index: usize, position: f64 },
    LinkUpdatePlayer(PlayerMirror),
    NowPlaying(Accounts, Listen),
    Scrobble(Accounts, Listen),
    LastfmConnect { key: String, secret: String },
    ListenbrainzCheck(String),
    CheckUpdate { previews: bool, manual: bool },
    Search { query: String, filter: Option<String>, hide_explicit: bool },
    SearchMore { query: String, filter: String, token: String, hide_explicit: bool },
    SearchSuggestions { query: String, hide_explicit: bool },
    Moods,
    Category { browse_id: String, params: Option<String> },
    Artist(String),
    ArtistEditorial { id: String, name: String },
    Profile(ProfileEdit),
    Modules,
    ModuleAdd(String),
    ModuleSave(Module),
    ModuleRemove(String),
    ArtistClip { id: String, url: String, high_quality: bool },
    SongAbout(SongItem),
    VideoStream { song: SongItem, high_quality: bool },
    DownloadUpdate(Release),
}

pub type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct Backend {
    requests: tokio::sync::mpsc::UnboundedSender<Request>,
    discord: Discord,
    replies: mpsc::Receiver<Reply>,
    library_replies: mpsc::Receiver<LibraryReply>,
    link_replies: mpsc::Receiver<LinkReply>,
}

impl Backend {
    // wake is called whenever an answer lands, so an idle window knows to draw it
    pub fn start(wake: Wake) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(6)
            .enable_all()
            .thread_name("mochy-core")
            .build()
            .map_err(|e| format!("Couldn't start the background worker ({e})."))?;
        let (requests, mut incoming) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let (outgoing, replies) = mpsc::channel();
        let (lib_outgoing, library_replies) = mpsc::channel();
        let (link_outgoing, link_replies) = mpsc::channel();
        let req_loop = requests.clone();
        std::thread::Builder::new()
            .name("mochy-backend".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let innertube = InnerTube::new();
                    let lyrics = LyricsService::new(innertube.clone());
                    let recommender = Recommender::new(innertube.clone());
                    let library = Library::new();
                    let local = LocalMusic::new(&library.data_dir());
                    let mods = Arc::new(tokio::sync::RwLock::new(modules::load(&library.data_dir())));
                    let link = LinkHub::new(library.clone(), local.clone());
                    // caps concurrent cover decodes so startup shelves never pile up dozens of decoded bitmaps in ram
                    let image_gate = Arc::new(tokio::sync::Semaphore::new(4));

                    // start mochy link in the background so pairing, mDNS, remote control and library sync stay live
                    let ev_link = link_outgoing.clone();
                    let ev_wake = wake.clone();
                    let ev_req = req_loop.clone();
                    let ev_lib = lib_outgoing.clone();
                    let lib_for_ev = library.clone();
                    link.start(env!("CARGO_PKG_VERSION"), move |event, payload| {
                        match event {
                            "link://changed" | "link://remote" | "link://paired" | "link://controller" => {
                                let _ = ev_req.send(Request::LinkState);
                            }
                            "link://command" => {
                                if ev_link.send(LinkReply::Command(payload)).is_ok() {
                                    ev_wake();
                                }
                            }
                            "link://toast" => {
                                if let Some(msg) = payload.as_str().or_else(|| payload.get("message").and_then(|v| v.as_str())) {
                                    if ev_link.send(LinkReply::Toast(msg.to_string())).is_ok() {
                                        ev_wake();
                                    }
                                }
                            }
                            "library://changed" => {
                                let _ = ev_req.send(Request::Library);
                            }
                            "settings://changed" => {
                                let _ = ev_req.send(Request::GetSettings);
                            }
                            _ => {}
                        }
                        let _ = (&ev_lib, &lib_for_ev);
                    })
                    .await;
                    link.window_shown();

                    // send initial settings and link state right away
                    let initial_settings = library.get_settings().await;
                    let _ = outgoing.send(Reply::Settings(initial_settings.clone()));
                    let _ = link_outgoing.send(LinkReply::State(link.state().await));
                    wake();

                    // rescan local music folders in the background without blocking startup
                    {
                        let local_bg = local.clone();
                        let folders = initial_settings.shared_folders.clone();
                        let req_bg = req_loop.clone();
                        tokio::spawn(async move {
                            if !folders.is_empty() {
                                local_bg.rescan(folders).await;
                                let _ = req_bg.send(Request::LinkState);
                            }
                        });
                    }

                    while let Some(request) = incoming.recv().await {
                        let mods = mods.clone();
                        let recommender = recommender.clone();
                        let image_gate = image_gate.clone();
                        let (innertube, lyrics, library, local, link, outgoing, lib_outgoing, link_outgoing, wake) = (
                            innertube.clone(),
                            lyrics.clone(),
                            library.clone(),
                            local.clone(),
                            link.clone(),
                            outgoing.clone(),
                            lib_outgoing.clone(),
                            link_outgoing.clone(),
                            wake.clone(),
                        );
                        tokio::spawn(async move {
                            let reply = match request {
                                Request::Home => Some(Reply::Home(innertube.home(None).await)),
                                Request::Recommend { hide_explicit } => {
                                    recommend(&recommender, &library, hide_explicit, &outgoing, &wake).await;
                                    None
                                }
                                Request::Image { key, url, width, height, blur, fit } => {
                                    let _permit = image_gate.acquire_owned().await.ok();
                                    let pixels = match own_art(&link, &local, &url).await {
                                        Some(Some(bytes)) => tokio::task::spawn_blocking(move || cover_pixels(&bytes, width, height, blur, false, fit)).await.ok().flatten(),
                                        Some(None) => None,
                                        None => fetch_image(&innertube, url, width, height, blur, fit).await,
                                    };
                                    Some(Reply::Image { key, pixels })
                                }
                                Request::Lyrics(song, pick) => {
                                    let song_id = song.id.clone();
                                    let query = LyricsQuery::from_song(&song, None, None);
                                    let (mut best, picked) = match pick {
                                        LyricsPick::Provider(p) => {
                                            let found = lyrics.all_candidates(query, &[p]).await.into_iter().next().map(|c| c.lyrics);
                                            if let Some(l) = found.clone() {
                                                lyrics.choose(l, &song_id).await;
                                            }
                                            (found, Some(p))
                                        }
                                        LyricsPick::Auto | LyricsPick::Usual => {
                                            if matches!(pick, LyricsPick::Auto) {
                                                lyrics.forget(&song_id).await;
                                            }
                                            // lyrics modules come before the built-in sources while they're on
                                            let mut from_module = None;
                                            for module in mods.read().await.iter().filter(|m| m.enabled && m.has_lyrics()) {
                                                if let Some(found) = modules::lyrics(&innertube.http, module, &track_of(&song)).await {
                                                    from_module = Some(found);
                                                    break;
                                                }
                                            }
                                            match from_module {
                                                Some(found) => (Some(found), None),
                                                None => {
                                                    let settings = library.get_settings().await;
                                                    let providers = settings.ordered_enabled_providers();
                                                    let order_first = settings.prefs.pointer("/nowPlaying/lyricsOrderOverride").and_then(Value::as_bool).unwrap_or(false);
                                                    (lyrics.lyrics(query, &providers, order_first).await.best, None)
                                                }
                                            }
                                        }
                                    };
                                    if let Some(ref mut found) = best {
                                        crate::shell::romanize::populate_romanisation(found).await;
                                    }
                                    Some(Reply::Lyrics { song_id, lyrics: best, picked })
                                }
                                Request::LyricsScan(song) => {
                                    let song_id = song.id.clone();
                                    let providers = library.get_settings().await.ordered_enabled_providers();
                                    let all = lyrics.all_candidates(LyricsQuery::from_song(&song, None, None), &providers).await;
                                    Some(Reply::LyricsScan { song_id, found: all.iter().map(|c| (c.provider, c.lyrics.sync_raw)).collect() })
                                }
                                Request::Canvas { song, high_quality } => {
                                    let clip = crate::canvas::song_clip(&innertube.http, &song, high_quality).await;
                                    Some(Reply::Canvas { song_id: song.id, clip })
                                }
                                Request::CollectionCanvas { key, title, artist, is_album, first_song, high_quality } => {
                                    let clip = crate::canvas::collection_clip(&innertube.http, &key, &title, &artist, is_album, first_song.as_ref(), high_quality).await;
                                    Some(Reply::CollectionCanvas { key, clip })
                                }
                                Request::Stream { song, high_quality, fresh } => {
                                    let song_id = song.id.clone();
                                    if fresh {
                                        innertube.invalidate_stream(&song_id).await;
                                    }
                                    // a module that plays songs gets the first go, and youtube plays what none of them have
                                    let sources: Vec<Module> = mods.read().await.iter().filter(|m| m.enabled && m.plays_songs()).cloned().collect();
                                    let mut result = linked_or_local(&link, &local, &song).await;
                                    if song.source.is_none() {
                                        for module in &sources {
                                            if let Some(found) = modules::find_stream(&innertube.http, module, &track_of(&song)).await {
                                                if library.get_settings().await.prefs.pointer("/advanced/showStreamSourceToast").and_then(Value::as_bool) == Some(true) {
                                                    let _ = outgoing.send(Reply::Toast(format!("Playing from {}.", found.module)));
                                                }
                                                result = Some(Ok(start_module_stream(&innertube, &song_id, found)));
                                                break;
                                            }
                                        }
                                    }
                                    let result = match result {
                                        Some(r) => r,
                                        None => start_stream(&innertube, &song_id, high_quality).await,
                                    };
                                    Some(Reply::Stream { song_id, result })
                                }
                                Request::Recover => {
                                    innertube.recover().await;
                                    None
                                }
                                Request::Collection(id) => {
                                    let result = load_collection(&innertube, &library, &id).await;
                                    Some(Reply::Collection { id, result })
                                }
                                // youtube music's own radio for the song, the queue that plays after a single pick
                                Request::Next(song_id) => {
                                    let endpoint = WatchEndpoint {
                                        video_id: Some(song_id.clone()),
                                        playlist_id: Some(format!("RDAMVM{song_id}")),
                                        params: Some("wAEB".into()),
                                        index: None,
                                    };
                                    Some(Reply::Next { result: innertube.next(endpoint, None).await, song_id })
                                }
                                // the radio's next page when there is one, otherwise a fresh radio from the queue's last song
                                Request::More { seed, continuation } => {
                                    let endpoint = WatchEndpoint {
                                        video_id: Some(seed.clone()),
                                        playlist_id: Some(format!("RDAMVM{seed}")),
                                        params: Some("wAEB".into()),
                                        index: None,
                                    };
                                    Some(Reply::More { result: innertube.next(endpoint, continuation).await, seed })
                                }
                                Request::Library => {
                                    library.reload().await;
                                    if lib_outgoing.send(LibraryReply::Snapshot(library.snapshot().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::SetPlaylistCover { playlist_id, cover } => {
                                    library.reload().await;
                                    library.set_playlist_cover(&playlist_id, cover).await;
                                    if lib_outgoing.send(LibraryReply::Snapshot(library.snapshot().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::SaveFromDevice(song) => {
                                    let device = song.source.as_deref().and_then(|s| s.strip_prefix("link:")).unwrap_or_default().to_string();
                                    let note = link.save_file(&device, &song).await.unwrap_or_else(|e| e);
                                    // the music folder may have just been made and added, and the shell's copy of the settings has to know
                                    let _ = outgoing.send(Reply::Settings(library.get_settings().await));
                                    let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                    Some(Reply::Toast(note))
                                }
                                Request::Outputs => tokio::task::spawn_blocking(crate::audio::output_devices).await.ok().map(Reply::Outputs),
                                Request::PickPicture => {
                                    let picked = crate::system::pick_file("Choose a playlist cover", "Pictures", &["png", "jpg", "jpeg", "webp"]).await;
                                    picked.map(Reply::PickedPicture)
                                }
                                Request::PickPlaylistCover { playlist_id } => {
                                    pick_and_save_cover(&library, &playlist_id, &lib_outgoing, &wake).await;
                                    None
                                }
                                Request::Playlist(edit) => {
                                    let note = match edit {
                                        PlaylistEdit::AddAll { songs, playlist_id, name } => {
                                            let count = songs.len();
                                            library.add_all_to_playlist(songs, &playlist_id).await;
                                            Some(if count == 1 { format!("Added to {name}.") } else { format!("Added {count} songs to {name}.") })
                                        }
                                        PlaylistEdit::Remove { song_id, playlist_id } => {
                                            library.remove_from_playlist(&song_id, &playlist_id).await;
                                            Some("Taken out of the playlist.".to_string())
                                        }
                                        PlaylistEdit::Move { playlist_id, song_id, onto } => {
                                            library.move_in_playlist(&playlist_id, &song_id, &onto).await;
                                            None
                                        }
                                        PlaylistEdit::Edit { id, name, description, cover } => {
                                            library.edit_playlist(&id, name, description).await;
                                            match cover {
                                                Some(pick) => apply_cover(&library, &id, pick).await,
                                                None => None,
                                            }
                                        }
                                        PlaylistEdit::Create { id, name, description, cover, songs } => {
                                            library.create_playlist(id.clone(), name.clone(), description, None).await;
                                            if !songs.is_empty() {
                                                library.add_all_to_playlist(songs, &id).await;
                                            }
                                            let trouble = match cover {
                                                Some(pick) => apply_cover(&library, &id, pick).await,
                                                None => None,
                                            };
                                            trouble.or_else(|| Some(format!("Made \u{201c}{name}\u{201d}.")))
                                        }
                                        PlaylistEdit::Delete(id) => {
                                            library.delete_playlist(&id).await;
                                            Some("Playlist deleted.".to_string())
                                        }
                                        PlaylistEdit::TogglePin(id) => {
                                            library.toggle_pin(&id).await;
                                            None
                                        }
                                    };
                                    if lib_outgoing.send(LibraryReply::Snapshot(library.snapshot().await)).is_ok() {
                                        wake();
                                    }
                                    note.map(Reply::Toast)
                                }
                                Request::ToggleLike(song) => {
                                    library.toggle_like(song).await;
                                    if lib_outgoing.send(LibraryReply::Snapshot(library.snapshot().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::RecordPlay(song) => {
                                    library.record_play(song).await;
                                    None
                                }
                                Request::RecordListen { song, started_ms, listened_ms } => {
                                    library.record_listen(song, started_ms, listened_ms).await;
                                    None
                                }
                                Request::GetSettings => Some(Reply::Settings(library.get_settings().await)),
                                Request::UpdateSettings(settings) => {
                                    let prev_folders = library.get_settings().await.shared_folders;
                                    let saved = library.update_settings(settings).await;
                                    // a phone this computer steers takes the change too, without holding up the save
                                    let hub = link.clone();
                                    tokio::spawn(async move { hub.follow_settings().await });
                                    if saved.shared_folders != prev_folders {
                                        local.rescan(saved.shared_folders.clone()).await;
                                        let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                    }
                                    Some(Reply::Settings(saved))
                                }
                                Request::StorageStats => Some(Reply::Storage(compute_storage(&library, &local).await)),
                                Request::ClearCache => {
                                    let cleared = clear_covers_cache(&library);
                                    let stats = compute_storage(&library, &local).await;
                                    let _ = outgoing.send(Reply::Storage(stats));
                                    Some(Reply::Toast(if cleared > 0 {
                                        format!("Cleared cached files ({} freed).", format_bytes(cleared))
                                    } else {
                                        "Cache is already clean.".into()
                                    }))
                                }
                                Request::ExportUserData => {
                                    export_user_data(&library, &outgoing, &wake).await;
                                    None
                                }
                                Request::ImportUserData => {
                                    import_user_data(&library, &outgoing, &lib_outgoing, &wake).await;
                                    None
                                }
                                Request::PickMusicFolder => {
                                    if let Some(folder) = crate::system::pick_folder("Add a music folder").await {
                                        let path = folder.to_string_lossy().into_owned();
                                        let mut s = library.get_settings().await;
                                        if !s.shared_folders.contains(&path) {
                                            s.shared_folders.push(path);
                                            let saved = library.update_settings(s).await;
                                            local.rescan(saved.shared_folders.clone()).await;
                                            let _ = outgoing.send(Reply::Settings(saved));
                                            let _ = outgoing.send(Reply::Storage(compute_storage(&library, &local).await));
                                            let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                            wake();
                                        }
                                    }
                                    None
                                }
                                Request::RescanLocal => {
                                    let folders = library.get_settings().await.shared_folders;
                                    let count = local.rescan(folders).await;
                                    let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                    let _ = outgoing.send(Reply::Storage(compute_storage(&library, &local).await));
                                    Some(Reply::Toast(format!("Indexed {count} local tracks.")))
                                }
                                Request::LinkState => {
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkOpenPairing => {
                                    let res = link.open_pairing().await;
                                    let _ = link_outgoing.send(LinkReply::PairingResult(res));
                                    let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                    wake();
                                    None
                                }
                                Request::LinkClosePairing => {
                                    link.close_pairing().await;
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkPair { peer_id, address, code } => {
                                    let res = link.pair(peer_id, address, code).await;
                                    let _ = link_outgoing.send(LinkReply::PairResult(res));
                                    let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                    wake();
                                    None
                                }
                                Request::LinkUpdateDevice { id, patch } => {
                                    link.update_device(&id, patch).await;
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkUnlink(id) => {
                                    link.unlink(&id).await;
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkSync(id) => {
                                    let result = link.sync(&id).await;
                                    let _ = link_outgoing.send(LinkReply::SyncResult { id, result });
                                    let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                    let _ = lib_outgoing.send(LibraryReply::Snapshot(library.snapshot().await));
                                    wake();
                                    None
                                }
                                Request::LinkRemoteStart(id) => {
                                    if let Err(e) = link.remote_start(&id).await {
                                        let _ = link_outgoing.send(LinkReply::RemoteError(e));
                                    }
                                    let _ = link_outgoing.send(LinkReply::State(link.state().await));
                                    wake();
                                    None
                                }
                                Request::LinkRemoteStop => {
                                    link.remote_stop().await;
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkRemoteWatch(open) => {
                                    link.remote_watch(open);
                                    if open {
                                        link.poll_remote().await;
                                        if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                            wake();
                                        }
                                    }
                                    None
                                }
                                Request::LinkRemoteCommand { action, position, value } => {
                                    let mut body = json!({ "action": action });
                                    if let Some(pos) = position {
                                        body["position"] = json!((pos * 1000.0).round() as i64);
                                    }
                                    if let Some(value) = value {
                                        body["value"] = value;
                                    }
                                    if let Err(e) = link.remote_call("/control", Some(body)).await {
                                        let _ = link_outgoing.send(LinkReply::RemoteError(e));
                                    }
                                    link.poll_remote().await;
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkRemoteQueue { action, index } => {
                                    let path = if action == "remove" { "/remove" } else { "/jump" };
                                    if let Err(e) = link.remote_call(path, Some(json!({ "index": index }))).await {
                                        let _ = link_outgoing.send(LinkReply::RemoteError(e));
                                    }
                                    link.poll_remote().await;
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkHandOver { id, songs, index, position } => {
                                    if let Err(e) = link.hand_over(&id, songs, index, position).await {
                                        let _ = link_outgoing.send(LinkReply::RemoteError(e));
                                    }
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkRemotePlay { songs, index, position, mode, title } => {
                                    if let Err(e) = link.remote_play(songs, index, position, &mode, title).await {
                                        let _ = link_outgoing.send(LinkReply::RemoteError(e));
                                    }
                                    link.poll_remote().await;
                                    if link_outgoing.send(LinkReply::State(link.state().await)).is_ok() {
                                        wake();
                                    }
                                    None
                                }
                                Request::LinkUpdatePlayer(mirror) => {
                                    link.update_player(mirror).await;
                                    None
                                }
                                Request::NowPlaying(accounts, listen) => {
                                    scrobble::now_playing(&innertube.http, &accounts, &listen).await;
                                    None
                                }
                                Request::Scrobble(accounts, listen) => match scrobble::scrobble(&innertube.http, &accounts, &listen).await {
                                    Ok(()) => None,
                                    Err(site) => Some(Reply::Integration(IntegrationNews::ScrobbleFailed(site))),
                                },
                                Request::LastfmConnect { key, secret } => Some(Reply::Integration(lastfm_sign_in(&innertube.http, &key, &secret).await)),
                                Request::Search { query, filter, hide_explicit } => {
                                    let result = match filter.as_deref() {
                                        None => innertube.search_summary(&query).await.map(|s| {
                                            let top = s.top.filter(|item| !hide_explicit || !is_explicit_item(item));
                                            let sections = s
                                                .sections
                                                .into_iter()
                                                .filter_map(|mut sec| {
                                                    sec.items = strip_explicit(sec.items, hide_explicit);
                                                    (!sec.items.is_empty()).then_some(sec)
                                                })
                                                .collect();
                                            SearchOutcome {
                                                top,
                                                sections,
                                                items: Vec::new(),
                                                corrected_query: s.corrected_query,
                                                did_you_mean: s.did_you_mean,
                                                continuation: None,
                                            }
                                        }),
                                        Some(f) => innertube.search(&query, f).await.map(|r| SearchOutcome {
                                            items: strip_explicit(r.items, hide_explicit),
                                            continuation: r.continuation,
                                            ..SearchOutcome::default()
                                        }),
                                    };
                                    Some(Reply::Search { query, filter, result: result.map_err(|_| "Couldn't search right now. Check your connection and try again.".to_string()) })
                                }
                                Request::SearchMore { query, filter, token, hide_explicit } => {
                                    let result = innertube
                                        .search_continuation(&token)
                                        .await
                                        .map(|r| (strip_explicit(r.items, hide_explicit), r.continuation))
                                        .map_err(|_| "Couldn't load more results right now.".to_string());
                                    Some(Reply::SearchMore { query, filter, result })
                                }
                                Request::SearchSuggestions { query, hide_explicit } => match innertube.search_suggestions(&query).await {
                                    Ok(mut suggestions) => {
                                        suggestions.items = strip_explicit(suggestions.items, hide_explicit);
                                        Some(Reply::SearchSuggestions { query, suggestions })
                                    }
                                    Err(_) => None,
                                },
                                Request::Moods => Some(Reply::Moods(innertube.moods_and_genres().await.map_err(|_| "Couldn't load the categories.".to_string()))),
                                Request::Category { browse_id, params } => {
                                    let result = innertube.browse_section(&browse_id, params.as_deref()).await.map_err(|_| "Couldn't open this category. Try again.".to_string());
                                    Some(Reply::Category { browse_id, result })
                                }
                                Request::Artist(id) => {
                                    let result = match innertube.artist(&id).await {
                                        Ok(page) => {
                                            // publish apple music editorial immediately for logo, still and bio before any fallback video lookup
                                            let http = innertube.http.clone();
                                            let artist_name = page.artist.title.clone();
                                            let top_songs = crate::pages::artist::artist_songs(&page);
                                            let out = outgoing.clone();
                                            let wk = wake.clone();
                                            let aid = id.clone();
                                            tokio::spawn(async move {
                                                let mut apple = crate::canvas::lookup_artist_editorial(&http, &artist_name).await;
                                                if apple.is_some() && out.send(Reply::ArtistEditorial { id: aid.clone(), apple: apple.clone() }).is_ok() {
                                                    wk();
                                                }
                                                let has_video = apple.as_ref().and_then(|a| a.preferred_video()).is_some();
                                                if !has_video {
                                                    if let Some(fb) = crate::canvas::lookup_artist_fallback_video(&http, &artist_name, &top_songs).await {
                                                        apple.get_or_insert_with(Default::default).video = Some(fb);
                                                        if out.send(Reply::ArtistEditorial { id: aid, apple }).is_ok() {
                                                            wk();
                                                        }
                                                    }
                                                }
                                            });
                                            Ok(ArtistData { page, apple: None })
                                        }
                                        Err(_) => Err("Couldn't open this artist. Check your connection and try again.".to_string()),
                                    };
                                    Some(Reply::Artist { id, result })
                                }
                                Request::ArtistEditorial { id, name } => {
                                    let apple = crate::canvas::lookup_artist_editorial(&innertube.http, &name).await;
                                    apple.map(|a| Reply::ArtistEditorial { id, apple: Some(a) })
                                }
                                Request::ArtistClip { id, url, high_quality } => {
                                    let tier = if high_quality { "hq" } else { "lq" };
                                    let side = if high_quality { 1080 } else { 540 };
                                    let clip = crate::canvas::save_clip(&innertube.http, format!("{tier}_artist_{id}"), url, side, 28).await;
                                    Some(Reply::ArtistClip { id, clip })
                                }
                                Request::SongAbout(song) => {
                                    let song_id = song.id.clone();
                                    let out = outgoing.clone();
                                    let wk = wake.clone();
                                    mochy_core::song_about::load(&innertube, &song, move |about| {
                                        if out.send(Reply::SongAbout { song_id: song_id.clone(), about }).is_ok() {
                                            wk();
                                        }
                                    })
                                    .await;
                                    None
                                }
                                Request::VideoStream { song, high_quality } => {
                                    let song_id = song.id.clone();
                                    let stream = match innertube.find_music_video_id(&song).await {
                                        Some(vid) => innertube.video_stream(&vid, high_quality).await.ok(),
                                        None => None,
                                    };
                                    Some(Reply::VideoStream { song_id, stream })
                                }
                                Request::Modules => Some(Reply::Modules(mods.read().await.clone())),
                                Request::ModuleAdd(link) => match modules::fetch(&innertube.http, &link).await {
                                    Ok(module) => {
                                        let mut list = mods.write().await;
                                        let name = module.name.clone();
                                        list.retain(|m| m.id != module.id);
                                        list.push(module);
                                        let _ = modules::save(&library.data_dir(), &list);
                                        let _ = outgoing.send(Reply::Toast(format!("Added {name}.")));
                                        Some(Reply::Modules(list.clone()))
                                    }
                                    Err(message) => Some(Reply::Toast(message)),
                                },
                                Request::ModuleSave(module) => {
                                    let mut list = mods.write().await;
                                    if let Some(slot) = list.iter_mut().find(|m| m.id == module.id) {
                                        *slot = module;
                                    }
                                    let _ = modules::save(&library.data_dir(), &list);
                                    Some(Reply::Modules(list.clone()))
                                }
                                Request::ModuleRemove(id) => {
                                    let mut list = mods.write().await;
                                    list.retain(|m| m.id != id);
                                    let _ = modules::save(&library.data_dir(), &list);
                                    Some(Reply::Modules(list.clone()))
                                }
                                Request::Profile(edit) => {
                                    let news = tokio::task::spawn_blocking(move || match edit {
                                        ProfileEdit::Create(name) => profiles::create(&name).map(|_| ProfileNews::Changed(profiles::load())).unwrap_or_else(ProfileNews::Failed),
                                        ProfileEdit::Rename { id, name } => profiles::rename(&id, &name).map(|_| ProfileNews::Changed(profiles::load())).unwrap_or_else(ProfileNews::Failed),
                                        ProfileEdit::Delete(id) => profiles::delete(&id).map(|_| ProfileNews::Changed(profiles::load())).unwrap_or_else(ProfileNews::Failed),
                                        ProfileEdit::Passcode { id, code } => profiles::set_passcode(&id, code.as_deref()).map(|_| ProfileNews::Changed(profiles::load())).unwrap_or_else(ProfileNews::Failed),
                                        ProfileEdit::Check { id, code } => ProfileNews::Checked { result: profiles::check(&id, &code), id },
                                    })
                                    .await
                                    .unwrap_or_else(|_| ProfileNews::Failed("Something went wrong with the profiles. Try again.".into()));
                                    Some(Reply::Profiles(news))
                                }
                                Request::CheckUpdate { previews, manual } => {
                                    let news = match updater::check(&innertube.http, env!("CARGO_PKG_VERSION"), previews).await {
                                        Ok(Some(release)) => UpdateNews::Available(release),
                                        Ok(None) => UpdateNews::UpToDate { manual },
                                        Err(message) => UpdateNews::CheckFailed { message, manual },
                                    };
                                    Some(Reply::Update(news))
                                }
                                Request::DownloadUpdate(release) => {
                                    // progress goes out every couple of percent so the settings card moves without flooding the ui
                                    let last = std::sync::atomic::AtomicU32::new(0);
                                    let (tx, wk) = (outgoing.clone(), wake.clone());
                                    let result = updater::download(&innertube.http, &release, |p| {
                                        let step = (p * 50.0) as u32;
                                        if last.swap(step, std::sync::atomic::Ordering::Relaxed) != step && tx.send(Reply::Update(UpdateNews::Progress(p))).is_ok() {
                                            wk();
                                        }
                                    })
                                    .await;
                                    Some(Reply::Update(match result {
                                        Ok(prepared) => UpdateNews::Ready(prepared),
                                        Err(message) => UpdateNews::Failed(message),
                                    }))
                                }
                                Request::ListenbrainzCheck(token) => {
                                    Some(Reply::Integration(IntegrationNews::ListenbrainzChecked(scrobble::listenbrainz_user(&innertube.http, &token).await)))
                                }
                            };
                            if let Some(reply) = reply {
                                if outgoing.send(reply).is_ok() {
                                    wake();
                                }
                            }
                        });
                    }
                });
            })
            .map_err(|e| format!("Couldn't start the background worker ({e})."))?;
        let discord = Discord::start(option_env!("DISCORD_CLIENT_ID").unwrap_or_default().to_string());
        Ok(Self { requests, discord, replies, library_replies, link_replies })
    }

    pub fn home(&self) {
        let _ = self.requests.send(Request::Home);
    }

    pub fn recommend(&self, hide_explicit: bool) {
        let _ = self.requests.send(Request::Recommend { hide_explicit });
    }

    // blur softens it after scaling, fit preserves full aspect without cropping for transparent wordmarks
    pub fn image(&self, key: String, url: String, width: u32, height: u32, blur: f32, fit: bool) {
        let _ = self.requests.send(Request::Image { key, url, width, height, blur, fit });
    }

    pub fn lyrics(&self, song: SongItem, pick: LyricsPick) {
        let _ = self.requests.send(Request::Lyrics(song, pick));
    }

    // asks every enabled source, for the source picker's list
    pub fn lyrics_scan(&self, song: SongItem) {
        let _ = self.requests.send(Request::LyricsScan(song));
    }

    pub fn canvas(&self, song: SongItem, high_quality: bool) {
        let _ = self.requests.send(Request::Canvas { song, high_quality });
    }

    pub fn collection_canvas(&self, key: String, title: String, artist: String, is_album: bool, first_song: Option<SongItem>, high_quality: bool) {
        let _ = self.requests.send(Request::CollectionCanvas { key, title, artist, is_album, first_song, high_quality });
    }

    // fresh skips the link youtube gave last time, for a retry after it stopped working
    pub fn stream(&self, song: &SongItem, high_quality: bool, fresh: bool) {
        let _ = self.requests.send(Request::Stream { song: song.clone(), high_quality, fresh });
    }

    pub fn recover(&self) {
        let _ = self.requests.send(Request::Recover);
    }

    pub fn modules(&self) {
        let _ = self.requests.send(Request::Modules);
    }

    pub fn module_add(&self, link: String) {
        let _ = self.requests.send(Request::ModuleAdd(link));
    }

    pub fn module_save(&self, module: Module) {
        let _ = self.requests.send(Request::ModuleSave(module));
    }

    pub fn module_remove(&self, id: String) {
        let _ = self.requests.send(Request::ModuleRemove(id));
    }

    pub fn more(&self, seed: &str, continuation: Option<String>) {
        let _ = self.requests.send(Request::More { seed: seed.to_string(), continuation });
    }

    pub fn collection(&self, id: CollectionId) {
        let _ = self.requests.send(Request::Collection(id));
    }

    pub fn next(&self, song_id: &str) {
        let _ = self.requests.send(Request::Next(song_id.to_string()));
    }

    pub fn library(&self) {
        let _ = self.requests.send(Request::Library);
    }

    pub fn set_playlist_cover(&self, playlist_id: String, cover: Option<String>) {
        let _ = self.requests.send(Request::SetPlaylistCover { playlist_id, cover });
    }

    pub fn save_from_device(&self, song: SongItem) {
        let _ = self.requests.send(Request::SaveFromDevice(song));
    }

    // a picture for a playlist that doesn't exist yet, cropped once the playlist is made
    pub fn pick_picture(&self) {
        let _ = self.requests.send(Request::PickPicture);
    }

    // asks for the list of speakers, which comes back as an outputs reply
    pub fn outputs(&self) {
        let _ = self.requests.send(Request::Outputs);
    }

    pub fn pick_playlist_cover(&self, playlist_id: String) {
        let _ = self.requests.send(Request::PickPlaylistCover { playlist_id });
    }

    pub fn playlist(&self, edit: PlaylistEdit) {
        let _ = self.requests.send(Request::Playlist(edit));
    }

    pub fn toggle_like(&self, song: SongItem) {
        let _ = self.requests.send(Request::ToggleLike(song));
    }

    // how long a finished song was really heard, for the stats here and on paired devices
    pub fn record_listen(&self, song: SongItem, started_ms: i64, listened_ms: i64) {
        let _ = self.requests.send(Request::RecordListen { song, started_ms, listened_ms });
    }

    pub fn record_play(&self, song: SongItem) {
        let _ = self.requests.send(Request::RecordPlay(song));
    }

    pub fn update_settings(&self, settings: AppSettings) {
        let _ = self.requests.send(Request::UpdateSettings(settings));
    }

    pub fn storage_stats(&self) {
        let _ = self.requests.send(Request::StorageStats);
    }

    pub fn clear_cache(&self) {
        let _ = self.requests.send(Request::ClearCache);
    }

    pub fn export_user_data(&self) {
        let _ = self.requests.send(Request::ExportUserData);
    }

    pub fn import_user_data(&self) {
        let _ = self.requests.send(Request::ImportUserData);
    }

    pub fn pick_music_folder(&self) {
        let _ = self.requests.send(Request::PickMusicFolder);
    }

    pub fn rescan_local(&self) {
        let _ = self.requests.send(Request::RescanLocal);
    }

    pub fn link_state(&self) {
        let _ = self.requests.send(Request::LinkState);
    }

    pub fn link_open_pairing(&self) {
        let _ = self.requests.send(Request::LinkOpenPairing);
    }

    pub fn link_close_pairing(&self) {
        let _ = self.requests.send(Request::LinkClosePairing);
    }

    pub fn link_pair(&self, peer_id: Option<String>, address: Option<String>, code: String) {
        let _ = self.requests.send(Request::LinkPair { peer_id, address, code });
    }

    pub fn link_update_device(&self, id: String, patch: Value) {
        let _ = self.requests.send(Request::LinkUpdateDevice { id, patch });
    }

    pub fn link_unlink(&self, id: String) {
        let _ = self.requests.send(Request::LinkUnlink(id));
    }

    pub fn link_sync(&self, id: String) {
        let _ = self.requests.send(Request::LinkSync(id));
    }

    pub fn link_remote_start(&self, id: String) {
        let _ = self.requests.send(Request::LinkRemoteStart(id));
    }

    pub fn link_remote_stop(&self) {
        let _ = self.requests.send(Request::LinkRemoteStop);
    }

    pub fn link_remote_watch(&self, open: bool) {
        let _ = self.requests.send(Request::LinkRemoteWatch(open));
    }

    pub fn link_remote_command(&self, action: &str, position: Option<f64>) {
        let _ = self.requests.send(Request::LinkRemoteCommand { action: action.to_string(), position, value: None });
    }

    // a button that says where it wants the phone to end up, like shuffle on or repeat off
    pub fn link_remote_set(&self, action: &str, value: Value) {
        let _ = self.requests.send(Request::LinkRemoteCommand { action: action.to_string(), position: None, value: Some(value) });
    }

    pub fn link_remote_queue(&self, action: &str, index: i64) {
        let _ = self.requests.send(Request::LinkRemoteQueue { action: action.to_string(), index });
    }

    pub fn link_remote_play(&self, songs: Vec<SongItem>, index: usize, position: f64, mode: &str, title: Option<String>) {
        let _ = self.requests.send(Request::LinkRemotePlay { songs, index, position, mode: mode.to_string(), title });
    }

    // what plays here goes over to a paired device, which this computer then steers
    pub fn link_hand_over(&self, id: String, songs: Vec<SongItem>, index: usize, position: f64) {
        let _ = self.requests.send(Request::LinkHandOver { id, songs, index, position });
    }

    pub fn link_update_player(&self, mirror: PlayerMirror) {
        let _ = self.requests.send(Request::LinkUpdatePlayer(mirror));
    }

    pub fn now_playing(&self, accounts: Accounts, listen: Listen) {
        let _ = self.requests.send(Request::NowPlaying(accounts, listen));
    }

    pub fn scrobble(&self, accounts: Accounts, listen: Listen) {
        let _ = self.requests.send(Request::Scrobble(accounts, listen));
    }

    pub fn lastfm_connect(&self, key: String, secret: String) {
        let _ = self.requests.send(Request::LastfmConnect { key, secret });
    }

    // none searches everything at once, a filter asks for one kind
    pub fn search(&self, query: &str, filter: Option<&str>, hide_explicit: bool) {
        let _ = self.requests.send(Request::Search { query: query.to_string(), filter: filter.map(str::to_string), hide_explicit });
    }

    pub fn search_more(&self, query: &str, filter: &str, token: &str, hide_explicit: bool) {
        let _ = self.requests.send(Request::SearchMore {
            query: query.to_string(),
            filter: filter.to_string(),
            token: token.to_string(),
            hide_explicit,
        });
    }

    pub fn search_suggestions(&self, query: &str, hide_explicit: bool) {
        let _ = self.requests.send(Request::SearchSuggestions { query: query.to_string(), hide_explicit });
    }

    pub fn moods(&self) {
        let _ = self.requests.send(Request::Moods);
    }

    pub fn category(&self, browse_id: &str, params: Option<&str>) {
        let _ = self.requests.send(Request::Category { browse_id: browse_id.to_string(), params: params.map(str::to_string) });
    }

    pub fn artist(&self, id: &str) {
        let _ = self.requests.send(Request::Artist(id.to_string()));
    }

    pub fn artist_editorial(&self, id: &str, name: &str) {
        let _ = self.requests.send(Request::ArtistEditorial { id: id.to_string(), name: name.to_string() });
    }

    pub fn artist_clip(&self, id: &str, url: &str, high_quality: bool) {
        let _ = self.requests.send(Request::ArtistClip { id: id.to_string(), url: url.to_string(), high_quality });
    }

    pub fn song_about(&self, song: SongItem) {
        let _ = self.requests.send(Request::SongAbout(song));
    }

    pub fn video_stream(&self, song: SongItem, high_quality: bool) {
        let _ = self.requests.send(Request::VideoStream { song, high_quality });
    }

    pub fn profile(&self, edit: ProfileEdit) {
        let _ = self.requests.send(Request::Profile(edit));
    }

    pub fn check_update(&self, previews: bool, manual: bool) {
        let _ = self.requests.send(Request::CheckUpdate { previews, manual });
    }

    pub fn download_update(&self, release: Release) {
        let _ = self.requests.send(Request::DownloadUpdate(release));
    }

    pub fn listenbrainz_check(&self, token: String) {
        let _ = self.requests.send(Request::ListenbrainzCheck(token));
    }

    // discord's status lives on its own thread, these only pass a wish along
    pub fn presence(&self, activity: Option<Activity>) {
        self.discord.set(activity);
    }

    pub fn discord_client(&self, id: String) {
        self.discord.set_client_id(id);
    }

    pub fn discord_status(&self) -> DiscordStatus {
        self.discord.status()
    }

    // everything that's landed since the last frame
    pub fn replies(&self) -> mpsc::TryIter<'_, Reply> {
        self.replies.try_iter()
    }

    pub fn library_replies(&self) -> mpsc::TryIter<'_, LibraryReply> {
        self.library_replies.try_iter()
    }

    pub fn link_replies(&self) -> mpsc::TryIter<'_, LinkReply> {
        self.link_replies.try_iter()
    }
}

// last.fm sign in trades a token approved in the browser for a session, waiting up to three minutes for the approval
async fn lastfm_sign_in(http: &reqwest::Client, key: &str, secret: &str) -> IntegrationNews {
    if key.trim().is_empty() || secret.trim().is_empty() {
        return IntegrationNews::LastfmFailed("Add a Last.fm API key and secret first.".into());
    }
    let token = match scrobble::lastfm_token(http, key, secret).await {
        Ok(t) => t,
        Err(e) => return IntegrationNews::LastfmFailed(format!("Last.fm said: {e}")),
    };
    if !mochy_core::integrations::open_in_browser(&scrobble::lastfm_approve_url(key, &token)) {
        return IntegrationNews::LastfmFailed("Couldn't open your browser for Last.fm.".into());
    }
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_secs(3)).await;
        if let Some((user, session)) = scrobble::lastfm_session(http, key, secret, &token).await {
            return IntegrationNews::LastfmSignedIn { user, session };
        }
    }
    IntegrationNews::LastfmFailed("Last.fm wasn't approved in time. Try connecting again.".into())
}

async fn load_collection(innertube: &InnerTube, library: &Library, id: &CollectionId) -> Result<Collection, String> {
    let sorry = |_| "Couldn't open this. Check your connection and try again.".to_string();
    match id {
        CollectionId::Album(browse_id) => {
            let page = innertube.album(browse_id).await.map_err(sorry)?;
            let artists = page.album.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
            let subtitle = match (artists.is_empty(), page.album.year) {
                (false, Some(y)) => format!("{artists} · {y}"),
                (false, None) => artists,
                (true, Some(y)) => y.to_string(),
                (true, None) => "Album".into(),
            };
            Ok(Collection { title: page.album.title, subtitle, cover: Some(page.album.thumbnail), songs: page.songs })
        }
        CollectionId::Playlist(playlist_id) => {
            if playlist_id == LOCAL_LIKED_ID {
                library.reload().await;
                let snap = library.snapshot().await;
                let cover = snap.liked_songs.first().map(|s| s.thumbnail.clone()).filter(|u| !u.is_empty());
                let subtitle = song_count_label(snap.liked_songs.len());
                return Ok(Collection { title: "Liked songs".into(), subtitle, cover, songs: snap.liked_songs });
            }
            if let Some((title, cover_choice, description, songs)) = library.playlist_songs(playlist_id).await {
                let picked = cover_choice.filter(|c| local_image_path(c).is_some());
                let cover = picked.or_else(|| songs.first().map(|s| s.thumbnail.clone()).filter(|u| !u.is_empty()));
                // what it's about leads, the way the phone puts the description under the title
                let count = song_count_label(songs.len());
                let subtitle = match description {
                    Some(about) => format!("{about} \u{b7} {count}"),
                    None => count,
                };
                return Ok(Collection { title, subtitle, cover, songs });
            }
            let page = innertube.playlist(playlist_id).await.map_err(sorry)?;
            let subtitle = page.playlist.author.clone().or(page.playlist.song_count_text.clone()).unwrap_or_else(|| "Playlist".into());
            Ok(Collection { title: page.playlist.title, subtitle, cover: page.playlist.thumbnail, songs: page.songs })
        }
    }
}

fn song_count_label(count: usize) -> String {
    match count {
        0 => "No songs yet".into(),
        1 => "1 song".into(),
        n => format!("{n} songs"),
    }
}

// asks the user for a picture, crops it to a 720px square in playlist_covers, and updates the library
async fn pick_and_save_cover(library: &Library, playlist_id: &str, out: &mpsc::Sender<LibraryReply>, wake: &Wake) {
    let Some(source) = crate::system::pick_file("Choose a playlist cover", "Pictures", &["png", "jpg", "jpeg", "webp"]).await else { return };
    let covers_dir = library.covers_dir();
    let pid = playlist_id.to_string();
    let saved = tokio::task::spawn_blocking(move || save_picked_cover(&covers_dir, &pid, &source))
        .await
        .unwrap_or_else(|_| Err("Couldn't save that picture. Try again.".into()));
    match saved {
        Ok(path) => {
            library.reload().await;
            library.set_playlist_cover(playlist_id, Some(path)).await;
            if out.send(LibraryReply::Snapshot(library.snapshot().await)).is_ok() {
                wake();
            }
        }
        Err(message) => {
            if out.send(LibraryReply::CoverError(message)).is_ok() {
                wake();
            }
        }
    }
}

// sets a chosen cover, cropping and saving a picked picture first, and hands back what to tell the listener if the picture didn't work
async fn apply_cover(library: &Library, playlist_id: &str, pick: CoverPick) -> Option<String> {
    let cover = match pick {
        CoverPick::Style(key) => key,
        CoverPick::Picture(source) => {
            let (covers_dir, pid) = (library.covers_dir(), playlist_id.to_string());
            let saved = tokio::task::spawn_blocking(move || save_picked_cover(&covers_dir, &pid, &source)).await;
            match saved.unwrap_or_else(|_| Err("Couldn't save that picture. Try again.".into())) {
                Ok(path) => path,
                Err(message) => return Some(message),
            }
        }
    };
    library.set_playlist_cover(playlist_id, Some(cover)).await;
    None
}

// center-crops a picked image to a 720px square jpeg under playlist_covers, matching the phone's export size
pub fn save_picked_cover(covers_dir: &Path, playlist_id: &str, source: &Path) -> Result<String, String> {
    let bytes = std::fs::read(source).map_err(|_| "Couldn't read that picture.".to_string())?;
    let decoded = image::load_from_memory(&bytes).map_err(|_| "Couldn't open that picture. Try a PNG, JPEG, or WebP image.".to_string())?;
    let square = decoded.resize_to_fill(PICKED_COVER_SIZE, PICKED_COVER_SIZE, image::imageops::FilterType::Lanczos3).to_rgb8();
    std::fs::create_dir_all(covers_dir).map_err(|_| "Couldn't create the covers folder.".to_string())?;
    let safe_id: String = playlist_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let dest = covers_dir.join(format!("img.{safe_id}.{stamp}.jpg"));
    let mut out = std::fs::File::create(&dest).map_err(|_| "Couldn't save that picture.".to_string())?;
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, PICKED_COVER_QUALITY);
    encoder.encode_image(&square).map_err(|_| "Couldn't save that picture.".to_string())?;
    Ok(dest.to_string_lossy().into_owned())
}

async fn compute_storage(library: &Library, local: &LocalMusic) -> StorageStats {
    let tracks = local.all().await;
    let local_bytes: u64 = tracks.iter().map(|t| t.bytes).sum();
    let covers_bytes = dir_bytes(&library.covers_dir());
    StorageStats {
        library_bytes: library.store_size_bytes(),
        local_tracks: tracks.len(),
        local_bytes,
        covers_bytes,
    }
}

fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn clear_covers_cache(library: &Library) -> u64 {
    let cache = library.data_dir().join("cache");
    let freed = dir_bytes(&cache);
    let _ = std::fs::remove_dir_all(&cache);
    freed
}

// every recommendation row at once, each kind sent home the moment it lands, with the artist pages fetched once for all the rows that use them
async fn recommend(recommender: &Recommender, library: &Library, hide_explicit: bool, out: &mpsc::Sender<Reply>, wake: &Wake) {
    let send = |reply: Reply| {
        if out.send(reply).is_ok() {
            wake();
        }
    };
    let taste = Taste::new(&library.listening().await);
    let songs = async {
        send(Reply::Recommended(RowKind::BecauseYouLike, recommender.because_you_like(&taste, hide_explicit).await));
    };
    let genres = async {
        let (yours, fresh) = recommender.genres(&taste, hide_explicit).await;
        send(Reply::Recommended(RowKind::YourGenre, yours));
        send(Reply::Recommended(RowKind::NewGenre, fresh));
    };
    let artists = async {
        let pages = recommender.artist_pages(&taste).await;
        let (live, music) = recommend::artist_videos(&pages, hide_explicit);
        send(Reply::ArtistVideos { live, music });
        send(Reply::Recommended(RowKind::NewFromArtists, recommend::new_from_artists(&pages, hide_explicit).into_iter().collect()));
        send(Reply::Recommended(RowKind::MoreLike, recommender.more_like(&taste, &pages, hide_explicit).await));
    };
    tokio::join!(songs, genres, artists);
}

async fn export_user_data(library: &Library, out: &mpsc::Sender<Reply>, wake: &Wake) {
    let Some(file) = crate::system::save_file("Export Mochy backup", "mochy-backup.json", "JSON", &["json"]).await else { return };
    let msg = match library.export_json().await {
        Ok(json) => match std::fs::write(&file, json) {
            Ok(()) => "Exported your library and settings.".into(),
            Err(_) => "Couldn't write the backup file.".into(),
        },
        Err(e) => format!("Couldn't export your data ({e})."),
    };
    if out.send(Reply::Toast(msg)).is_ok() {
        wake();
    }
}

async fn import_user_data(library: &Library, out: &mpsc::Sender<Reply>, lib_out: &mpsc::Sender<LibraryReply>, wake: &Wake) {
    let Some(file) = crate::system::pick_file("Import Mochy backup", "JSON", &["json"]).await else { return };
    let msg = match std::fs::read_to_string(&file) {
        Ok(raw) => match library.import_json(&raw).await {
            Ok(snap) => {
                let _ = lib_out.send(LibraryReply::Snapshot(snap));
                let _ = out.send(Reply::Settings(library.get_settings().await));
                "Imported your backup.".into()
            }
            Err(e) => format!("Couldn't import that backup ({e})."),
        },
        Err(_) => "Couldn't read that file.".into(),
    };
    if out.send(Reply::Toast(msg)).is_ok() {
        wake();
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

// what a module is asked about, the song's name, its first artist, album and length
fn track_of(song: &SongItem) -> modules::Track {
    modules::Track {
        title: song.title.clone(),
        artist: song.artists.first().map(|a| a.name.clone()).unwrap_or_default(),
        album: song.album.as_ref().map(|a| a.name.clone()),
        duration_secs: song.duration,
    }
}

// a song living on a paired phone plays from the phone over the wi-fi, and a file on this computer straight from the disk, while anything else is youtube's
async fn linked_or_local(link: &Arc<LinkHub>, local: &LocalMusic, song: &SongItem) -> Option<Result<Playable, String>> {
    let source = song.source.as_deref()?;
    let duration = song.duration.map(|d| d as f64);
    if let Some(device_id) = source.strip_prefix("link:") {
        return Some(start_device_stream(link, device_id, song, duration).await);
    }
    if source != "local" {
        return None;
    }
    let Some(track) = local.get(&song.id).await else {
        return Some(Err("Couldn't find this song's file on this computer any more.".into()));
    };
    let ext = Path::new(&track.path).extension().and_then(|e| e.to_str()).unwrap_or("").to_uppercase();
    let Some(buffer) = StreamBuffer::from_file(PathBuf::from(&track.path)) else {
        return Some(Err("Couldn't find this song's file on this computer any more.".into()));
    };
    let file_size = Some(buffer.len());
    let meta = StreamMeta {
        provider: "Local file".into(),
        codec: if ext.is_empty() { "FILE".into() } else { ext },
        mime: None,
        sample_rate: None,
        bitrate: None,
        loudness_db: None,
        file_size,
        media_id: song.id.clone(),
        device: None,
    };
    Some(Ok(Playable { buffer, duration, loudness_db: None, meta }))
}

// a song living on a paired phone, found again first when it moved, then downloaded over the wi-fi and never asked of youtube
async fn start_device_stream(link: &Arc<LinkHub>, device_id: &str, song: &SongItem, duration: Option<f64>) -> Result<Playable, String> {
    let path = format!("/file/{}", song.id);
    let away = "This song lives on a phone that isn't around right now. Open Mochy there and try again.";
    let url = link.reach_file(device_id, &path, false).await.ok_or(away)?;
    let file = link.file_of(device_id, &song.id).await;
    let mime = file.as_ref().map(|f| f.mime.clone()).filter(|m| !m.is_empty());
    let meta = StreamMeta {
        provider: "Mochy Link".into(),
        // left empty so the stream info names what the decoder really found, a phone's mime can't tell aac from alac
        codec: String::new(),
        mime,
        file_size: file.as_ref().map(|f| f.bytes).filter(|b| *b > 0),
        media_id: song.id.clone(),
        device: link.device_name(device_id).await,
        ..StreamMeta::default()
    };
    let buffer = StreamBuffer::new();
    tokio::spawn(download_from_device(link.clone(), device_id.to_string(), path, url, buffer.clone()));
    Ok(Playable { buffer, duration, loudness_db: None, meta })
}

// a module's stream downloads the same way as youtube's, it just never asks youtube for a fresh link
fn start_module_stream(innertube: &Arc<InnerTube>, song_id: &str, found: modules::Found) -> Playable {
    let provider = if found.module.is_empty() { "Module".into() } else { found.module.clone() };
    let codec = if found.format.is_empty() { "MODULE".into() } else { found.format.to_uppercase() };
    let info = StreamInfo {
        url: found.url,
        proxy_url: String::new(),
        headers: Default::default(),
        codec: codec.clone(),
        sample_rate: None,
        bitrate: None,
        loudness_db: None,
        expires_at_unix: 0,
        is_hls: false,
        approx_duration: None,
        format_label: String::new(),
        content_length: None,
        mime_type: None,
        patched_init: None,
    };
    let buffer = StreamBuffer::new();
    tokio::spawn(download(innertube.clone(), song_id.to_string(), false, info, buffer.clone()));
    let meta = StreamMeta { provider, codec, media_id: song_id.to_string(), ..StreamMeta::default() };
    Playable { buffer, duration: None, loudness_db: None, meta }
}

// asks youtube where the song lives and starts downloading it, answering as soon as the first bytes can
async fn start_stream(innertube: &Arc<InnerTube>, song_id: &str, high_quality: bool) -> Result<Playable, String> {
    // youtube's player answer sometimes never comes, and past this saying so beats a song that silently never starts
    let asked = tokio::time::timeout(STREAM_TIMEOUT, innertube.stream(song_id, high_quality)).await;
    let info = match asked {
        Ok(Ok(info)) => info,
        Ok(Err(reason)) => {
            // youtube's own words go to the log, since the popup only says it in plain terms
            crate::diag::log(&format!("no link for {song_id}: {reason}"));
            let reason = reason.to_lowercase();
            // the bot check is youtube doubting this computer for a while, not this song needing an account
            if reason.contains("not a bot") {
                return Err("YouTube is checking this isn't a bot. Try again in a moment.".into());
            }
            if reason.contains("sign in") || reason.contains("age") {
                return Err("YouTube wants you signed in to play this one.".into());
            }
            return Err("YouTube wouldn't hand over this song. Try again in a moment.".into());
        }
        Err(_) => {
            crate::diag::log(&format!("no link for {song_id}: youtube didn't answer within {} seconds", STREAM_TIMEOUT.as_secs()));
            return Err("YouTube took too long to answer. Check your connection and try again.".into());
        }
    };
    if info.codec != "AAC" && info.codec != "Opus" {
        return Err("This song comes in a format the app can't play yet.".into());
    }
    let buffer = StreamBuffer::new();
    let (duration, loudness_db) = (info.approx_duration, info.loudness_db);
    let meta = StreamMeta {
        provider: "YouTube Music".into(),
        codec: info.codec.clone(),
        mime: info.mime_type.clone(),
        sample_rate: info.sample_rate,
        bitrate: info.bitrate,
        loudness_db: info.loudness_db,
        file_size: info.content_length,
        media_id: song_id.to_string(),
        device: None,
    };
    tokio::spawn(download(innertube.clone(), song_id.to_string(), high_quality, info, buffer.clone()));
    Ok(Playable { buffer, duration, loudness_db, meta })
}

// the whole song a chunk at a time into the buffer the decoder reads from, a link that stops working is swapped for a fresh one and the download carries on from the same byte
async fn download(innertube: Arc<InnerTube>, song_id: String, high_quality: bool, mut info: StreamInfo, buffer: Arc<StreamBuffer>) {
    let mut at = 0u64;
    let mut total: Option<u64> = None;
    let mut refreshes = 0;
    let mut stalls = 0;
    loop {
        if unwanted(&buffer) {
            buffer.finish(false);
            return;
        }
        // asked for each piece, so a song still downloading moves onto the new connections once playback starts fresh
        let http = innertube.play_http();
        let mut fetched = None;
        for attempt in 0..DOWNLOAD_TRIES {
            let mut request = http.get(&info.url).header("Range", format!("bytes={}-{}", at, at + DOWNLOAD_CHUNK - 1)).timeout(Duration::from_secs(20));
            for (k, v) in &info.headers {
                request = request.header(k, v);
            }
            match request.send().await.and_then(|r| r.error_for_status()) {
                Ok(r) => {
                    fetched = Some(r);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1))).await,
            }
        }
        let Some(response) = fetched else {
            // the link probably ran out, so a fresh one for the same format picks up where this stopped, and a module's link has no expiry so youtube isn't asked about it
            if refreshes < MAX_REFRESHES && info.expires_at_unix > 0 {
                refreshes += 1;
                innertube.invalidate_stream(&song_id).await;
                if let Ok(Ok(fresh)) = tokio::time::timeout(STREAM_TIMEOUT, innertube.stream(&song_id, high_quality)).await {
                    if fresh.codec == info.codec {
                        info = fresh;
                        continue;
                    }
                }
            }
            buffer.finish(false);
            return;
        };
        let before = at;
        match take_answer(response, &buffer, &mut at, &mut total).await {
            Taken::Finished => return buffer.finish(true),
            Taken::Stop => return buffer.finish(false),
            Taken::More => {}
        }
        // a connection that keeps dropping without moving forward is given up on
        stalls = if at > before { 0 } else { stalls + 1 };
        if stalls > DOWNLOAD_TRIES {
            buffer.finish(false);
            return;
        }
    }
}

// nothing will ever read this song, the player let go of it or skipped past it
fn unwanted(buffer: &Arc<StreamBuffer>) -> bool {
    Arc::strong_count(buffer) == 1 || buffer.dropped()
}

// how one ranged answer went, the whole song is here, more is still to come, or the download has to stop
enum Taken {
    Finished,
    More,
    Stop,
}

// pours one ranged answer into the buffer from where the download got to
async fn take_answer(mut response: reqwest::Response, buffer: &Arc<StreamBuffer>, at: &mut u64, total: &mut Option<u64>) -> Taken {
    // the content range header says the whole size, and a plain 200 means the server sent everything at once
    let from_range = response.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(|v| v.rsplit('/').next()).and_then(|t| t.parse::<u64>().ok());
    let size = from_range.or(if *at == 0 { response.content_length() } else { None });
    match (*total, size) {
        (None, Some(t)) => {
            *total = Some(t);
            buffer.set_total(t);
        }
        // a fresh link to a different file would splice two songs together, so it's better to stop
        (Some(known), Some(t)) if known != t => return Taken::Stop,
        _ => {}
    }
    let mut cut = false;
    // a server that ignored the range sent the song from its start, so what's already here is skipped
    let mut skip = if response.status().as_u16() == 200 { *at as usize } else { 0 };
    loop {
        if unwanted(buffer) {
            return Taken::Stop;
        }
        match response.chunk().await {
            Ok(Some(bytes)) => {
                let fresh = &bytes[skip.min(bytes.len())..];
                skip -= skip.min(bytes.len());
                *at += fresh.len() as u64;
                buffer.push(fresh);
            }
            Ok(None) => break,
            Err(_) => {
                cut = true;
                break;
            }
        }
    }
    if total.is_none_or(|t| *at >= t) && !cut {
        Taken::Finished
    } else {
        Taken::More
    }
}

// a phone's song a few megabytes at a time, and a dropped piece looks for the phone again and carries on from the same byte
async fn download_from_device(link: Arc<LinkHub>, device_id: String, path: String, mut url: String, buffer: Arc<StreamBuffer>) {
    let client = link.stream_client().clone();
    let mut at = 0u64;
    let mut total: Option<u64> = None;
    let mut misses = 0usize;
    loop {
        if unwanted(&buffer) {
            return buffer.finish(false);
        }
        let asked = client.get(&url).header("Range", format!("bytes={}-{}", at, at + LINK_CHUNK - 1)).timeout(Duration::from_secs(30)).send().await;
        let response = match asked {
            Ok(r) if r.status().is_success() => Some(r),
            // sharing switched off or the file gone, so asking again won't help
            Ok(r) if matches!(r.status().as_u16(), 403 | 404 | 416) => return buffer.finish(false),
            _ => None,
        };
        let before = at;
        if let Some(response) = response {
            match take_answer(response, &buffer, &mut at, &mut total).await {
                Taken::Finished => return buffer.finish(true),
                Taken::Stop => return buffer.finish(false),
                Taken::More => {}
            }
        }
        misses = if at > before { 0 } else { misses + 1 };
        if misses > LINK_TRIES {
            return buffer.finish(false);
        }
        if misses > 0 {
            tokio::time::sleep(Duration::from_millis(500 * misses as u64)).await;
            // the phone may have moved to another address, or the wi-fi blinked, so it's said hello to again and the link signed fresh
            if let Some(fresh) = link.reach_file(&device_id, &path, misses >= 2).await {
                url = fresh;
            }
        }
    }
}

// a cover kept inside a song file on this computer or on a paired phone, none for a web url, and an empty answer when the file has no picture or the phone is away
async fn own_art(link: &LinkHub, local: &LocalMusic, url: &str) -> Option<Option<Vec<u8>>> {
    if let Some(id) = url.strip_prefix("local-art:") {
        return Some(local.art(id).await.map(|(bytes, _)| bytes));
    }
    let (device, song) = url.strip_prefix("link-art:")?.split_once(':')?;
    let Some(signed) = link.file_url(device, &format!("/cover/{song}")).await else { return Some(None) };
    let answer = link.stream_client().get(signed).timeout(IMAGE_TIMEOUT).send().await.ok().and_then(|r| r.error_for_status().ok());
    let Some(answer) = answer else { return Some(None) };
    Some(answer.bytes().await.ok().map(|b| b.to_vec()))
}

async fn fetch_image(innertube: &InnerTube, url: String, width: u32, height: u32, blur: f32, fit: bool) -> Option<Pixels> {
    if let Some(path) = local_image_path(&url) {
        return tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&path).ok()?;
            cover_pixels(&bytes, width, height, blur, false, fit)
        })
        .await
        .ok()?;
    }
    let is_ytimg = url.contains("i.ytimg.com/");
    let bytes = match fetch_bytes(innertube, &url).await {
        Some(bytes) => bytes,
        // not every video has a big still, so a missing one falls back to the small one that always exists
        None if url.contains("/maxresdefault.jpg") => fetch_bytes(innertube, &url.replace("/maxresdefault.jpg", "/hqdefault.jpg")).await?,
        None => return None,
    };
    tokio::task::spawn_blocking(move || cover_pixels(&bytes, width, height, blur, is_ytimg && !fit, fit)).await.ok()?
}

// recognizes picked cover files on disk (plain paths or file uris) without touching network urls
fn local_image_path(url: &str) -> Option<PathBuf> {
    if url.starts_with("http://") || url.starts_with("https://") {
        return None;
    }
    if let Some(rest) = url.strip_prefix("file://") {
        return (!rest.is_empty()).then(|| PathBuf::from(rest));
    }
    let path = Path::new(url);
    path.is_absolute().then(|| path.to_path_buf())
}

// a cover that never answers would sit loading forever, so past the timeout it's given up on like any failed one
async fn fetch_bytes(innertube: &InnerTube, url: &str) -> Option<Vec<u8>> {
    let response = innertube.http.get(url).timeout(IMAGE_TIMEOUT).send().await.ok()?.error_for_status().ok()?;
    Some(response.bytes().await.ok()?.to_vec())
}

// decoded, cropped to fill covers or aspect fitted for transparent wordmarks, analysed and premultiplied off the main thread
fn cover_pixels(bytes: &[u8], width: u32, height: u32, blur: f32, trim: bool, fit: bool) -> Option<Pixels> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let image = if trim { trim_letterbox(decoded) } else { decoded };
    let (tw, th) = (width.max(1), height.max(1));
    let mut filled = if !fit && image.width() == tw && image.height() == th {
        image.into_rgba8()
    } else if fit {
        if image.width() == tw && image.height() == th {
            image.into_rgba8()
        } else {
            image.resize(tw, th, image::imageops::FilterType::Lanczos3).into_rgba8()
        }
    } else {
        image.resize_to_fill(tw, th, image::imageops::FilterType::CatmullRom).into_rgba8()
    };
    if blur > 0.0 {
        filled = image::imageops::blur(&filled, blur);
    }
    let (w, h) = (filled.width(), filled.height());
    let mut rgba = filled.into_raw();
    let sharp = blur <= 0.0;
    let grid = if fit { Vec::new() } else { crate::images::compute_grid(w, h, &rgba) };
    let glare = (sharp && !fit).then(|| crate::images::compute_glare(w, h, &rgba));
    let theme = (sharp && !fit && w == h).then(|| crate::images::compute_theme_rgb(w, h, &rgba));
    // premultiply in place on this worker thread so the main thread only calls write_texture
    for p in rgba.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a < 255 {
            p[0] = ((p[0] as u32 * a + 127) / 255) as u8;
            p[1] = ((p[1] as u32 * a + 127) / 255) as u8;
            p[2] = ((p[2] as u32 * a + 127) / 255) as u8;
        }
    }
    Some(Pixels { width: w, height: h, rgba, grid, glare, theme })
}

// video stills come 4 by 3 with black bars over and under the picture, cut off so a crop never shows them
fn trim_letterbox(image: image::DynamicImage) -> image::DynamicImage {
    let gray = image.to_luma8();
    let (w, h) = gray.dimensions();
    let dark = |y: u32| (0..w).step_by(4).all(|x| gray.get_pixel(x, y)[0] < 20);
    let top = (0..h / 4).take_while(|&y| dark(y)).count() as u32;
    let bottom = (0..h / 4).take_while(|&y| dark(h - 1 - y)).count() as u32;
    // both bars or neither, so a cover that's simply dark along one edge keeps it
    if top < 4 || bottom < 4 {
        return image;
    }
    image.crop_imm(0, top, w, h - top - bottom)
}

fn is_explicit_item(item: &YTItem) -> bool {
    match item {
        YTItem::Song(s) => s.explicit,
        YTItem::Album(a) => a.explicit,
        _ => false,
    }
}

fn strip_explicit(items: Vec<YTItem>, hide: bool) -> Vec<YTItem> {
    if !hide {
        return items;
    }
    items.into_iter().filter(|i| !is_explicit_item(i)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_image_paths_stay_separate_from_urls() {
        let abs = std::env::temp_dir().join("cover.jpg");
        assert_eq!(local_image_path("https://example.com/a.jpg"), None);
        assert_eq!(local_image_path("http://example.com/a.jpg"), None);
        assert_eq!(local_image_path("gt"), None);
        assert_eq!(local_image_path(abs.to_str().unwrap()), Some(abs));
        assert_eq!(local_image_path("file:///tmp/cover.jpg"), Some(PathBuf::from("/tmp/cover.jpg")));
    }

    #[test]
    fn picked_cover_crops_to_720_square() {
        let dir = std::env::temp_dir().join(format!("mochy-cover-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("wide.png");
        let img = image::RgbImage::from_pixel(400, 200, image::Rgb([180, 60, 120]));
        img.save(&src).unwrap();

        let saved = save_picked_cover(&dir.join("playlist_covers"), "pl.1", &src).unwrap();
        let bytes = std::fs::read(&saved).unwrap();
        let out = image::load_from_memory(&bytes).unwrap();
        assert_eq!((out.width(), out.height()), (720, 720));

        let px = cover_pixels(&bytes, 160, 160, 0.0, false, false).unwrap();
        assert_eq!((px.width, px.height), (160, 160));
        let fit_px = cover_pixels(&bytes, 160, 160, 0.0, false, true).unwrap();
        assert_eq!((fit_px.width, fit_px.height), (160, 160));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
