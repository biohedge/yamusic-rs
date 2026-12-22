//! Данные страниц: грузятся в фоне по ключу, пока грузятся свежие — показываются старые.

use crate::api::target;
use crate::api::{Album, Api, Artist, ArtistFull, Collection, Lyrics, Playlist, Res, Search, SearchLanding, Track};
use crate::config::log;
use crate::player::{After, Cmd, ListKind, Player, Source};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub struct ListData {
    pub kind: ListKind,
    pub title: String,
    pub covers: Vec<String>,
    pub tracks: Vec<Track>,
    pub playlist: Option<Playlist>,
    pub album: Option<Album>,
    /// Полный список «Популярных треков» исполнителя.
    pub artist: Option<Artist>,
}

#[derive(Clone)]
pub enum Data {
    Search(Search),
    Artist(ArtistFull),
    SearchLanding(SearchLanding),
    List(ListData),
    Playlists(Vec<Playlist>),
    Lyrics(Lyrics),
    Collection(Collection),
    Skeleton(crate::api::landing::Skeleton),
    Block(crate::api::landing::LBlock),
    History(Vec<crate::api::history::Day>),
}

struct Slot {
    data: Option<Result<Arc<Data>, String>>,
    loading: bool,
    refresh_again: bool,
    active_list: bool,
    at: Instant,
    /// Приблизительный объём данных в байтах — для весового лимита кэша.
    weight: usize,
}

/// Кэш страниц ограничен по числу слотов и суммарному «весу» обычных данных.
const STORE_MAX_SLOTS: usize = 80;
const STORE_WEIGHT_LIMIT: usize = 6_000_000;

/// Оценка объёма данных страницы в байтах (порядок величины, не точный размер).
fn data_weight(d: &Data) -> usize {
    const TRACK: usize = 800;
    const CARD: usize = 350;
    match d {
        Data::List(l) => l.tracks.len() * TRACK,
        Data::Search(s) => s.tracks.len() * TRACK + (s.artists.len() + s.albums.len() + s.playlists.len()) * CARD,
        Data::Artist(a) => a.popular.len() * TRACK + (a.studio.len() + a.albums.len() + a.playlists.len() + a.compilations.len()) * CARD,
        Data::SearchLanding(s) => (s.mixes.len() + s.missed.len() + s.new_playlists.len() + s.history.len()) * CARD + s.chart.len() * TRACK,
        Data::Playlists(p) => p.len() * CARD,
        Data::Lyrics(l) => (l.synced.len() + l.text.len()) * 100,
        Data::History(days) => days.iter().flat_map(|d| &d.groups).map(|g| CARD + g.tracks.len() * TRACK).sum(),
        Data::Collection(c) => {
            c.likes_preview.len() * TRACK
                + c.top_artists.len() * CARD
                + c.playlist_tabs.iter().map(|(_, v)| v.len()).sum::<usize>() * CARD
                + c.album_tabs.iter().map(|(_, v)| v.len()).sum::<usize>() * CARD
        }
        Data::Skeleton(_) => 2000,
        Data::Block(b) => b.cards.len() * CARD + b.tracks.len() * TRACK + b.tabs.iter().map(|(_, _, c)| c.len()).sum::<usize>() * CARD,
    }
}

/// Выселить старейшие незагружающиеся записи, пока кэш не влезет в лимиты.
fn evict(st: &mut HashMap<String, Slot>) {
    loop {
        // Один большой ответ переживает соседние загрузки до чтения на открытой странице.
        let oversized = st.iter().filter(|(_, s)| s.active_list && s.weight > STORE_WEIGHT_LIMIT).max_by_key(|(_, s)| s.at).map(|(k, _)| k);
        let ordinary = st.iter().filter(|(k, _)| Some(*k) != oversized);
        // При обновлении старый большой ответ остаётся доступен до завершения запроса.
        let total: usize = ordinary.clone().filter(|(_, s)| !s.loading || s.weight <= STORE_WEIGHT_LIMIT).map(|(_, s)| s.weight).sum();
        if total <= STORE_WEIGHT_LIMIT && st.len() <= STORE_MAX_SLOTS {
            break;
        }
        let oldest = ordinary.filter(|(_, s)| !s.loading).min_by_key(|(_, s)| (s.weight <= STORE_WEIGHT_LIMIT, s.at)).map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                st.remove(&k);
            }
            None => break,
        }
    }
}

impl Slot {
    fn edit(&mut self) -> Option<&mut Data> {
        self.refresh_again |= self.loading;
        self.data.as_mut()?.as_mut().ok().map(Arc::make_mut)
    }

    fn reweigh(&mut self) {
        self.weight = self.data.as_ref().and_then(|r| r.as_ref().ok()).map_or(0, |d| data_weight(d));
    }
}

fn set_track_liked(tracks: &mut Vec<Track>, track: &Track, liked: bool) -> bool {
    match (liked, tracks.iter().position(|t| t.id == track.id)) {
        (true, None) => tracks.insert(0, track.clone()),
        (false, Some(i)) => { tracks.remove(i); }
        _ => return false,
    }
    true
}

type Store = Arc<Mutex<HashMap<String, Slot>>>;
pub type Toast = Arc<Mutex<Option<(String, Instant)>>>;
pub type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct Net {
    pub api: Api,
    pub uid: String,
    store: Store,
    notify: Notify,
    pub toast: Toast,
}

fn fetch(api: &Api, uid: &str, key: &str) -> Res<Data> {
    let (kind, arg) = key.split_once(':').unwrap_or((key, ""));
    match kind {
        "search" => {
            let (t, text) = arg.split_once(':').unwrap_or(("all", arg));
            api.search(text, t).map(Data::Search)
        }
        "artist" => api.artist_full(arg).map(Data::Artist),
        "search-landing" => api.search_landing().map(Data::SearchLanding),
        "album" => api.album(arg).map(|(a, tracks)| {
            Data::List(ListData {
                kind: ListKind::Album,
                title: a.title.clone(),
                covers: a.cover.iter().cloned().collect(),
                tracks,
                playlist: None,
                album: Some(a),
                artist: None,
            })
        }),
        "playlist" => {
            let (owner, k) = arg.split_once(':').ok_or("плохой ключ плейлиста")?;
            api.playlist(owner, k).map(|(p, tracks)| {
                Data::List(ListData {
                    kind: ListKind::Playlist,
                    title: p.title.clone(),
                    covers: p.covers.clone(),
                    tracks,
                    playlist: Some(p),
                    album: None,
                    artist: None,
                })
            })
        }
        "likes" => api.liked_tracks(uid).map(|tracks| {
            Data::List(ListData {
                kind: ListKind::Likes,
                title: "Мне нравится".into(),
                covers: api.likes_cover(uid).into_iter().collect(),
                tracks,
                playlist: None,
                album: None,
                artist: None,
            })
        }),
        "dislikes" => {
            let ids = api.disliked_ids(uid)?;
            let tracks = if ids.is_empty() { Vec::new() } else { api.tracks(&ids)? };
            Ok(Data::List(ListData {
                kind: ListKind::Tracks,
                title: "Мои дизлайки".into(),
                covers: Vec::new(),
                tracks,
                playlist: None,
                album: None,
                artist: None,
            }))
        }
        "new-episodes" => api.new_episodes().map(|(title, tracks)| {
            Data::List(ListData {
                kind: ListKind::Tracks,
                title: if title.is_empty() { "Новые выпуски".into() } else { title },
                covers: Vec::new(),
                tracks,
                playlist: None,
                album: None,
                artist: None,
            })
        }),
        "artist-tracks" | "familiar" => {
            let info = api.get_raw(&format!("/artists/{arg}/info"))?;
            let a = info.get("artist").and_then(crate::api::parse_artist).ok_or("нет данных об исполнителе")?;
            let familiar = kind == "familiar";
            Ok(Data::List(ListData {
                kind: ListKind::Artist,
                title: if familiar { "Знакомое вам".into() } else { a.name.clone() },
                covers: a.cover.iter().cloned().collect(),
                tracks: if familiar { api.artist_familiar(arg)? } else { api.artist_tracks(arg)? },
                playlist: None,
                album: None,
                artist: Some(a),
            }))
        }
        "playlists" => api.playlists(uid).map(Data::Playlists),
        "lyrics" => api.lyrics(arg).map(Data::Lyrics),
        "collection" => {
            let count = if crate::api::CLASSIC.load(std::sync::atomic::Ordering::Relaxed) { 500 } else { 8 };
            api.collection(uid, count).map(Data::Collection)
        }
        "history" => crate::api::history::load(api).map(Data::History),
        "skeleton" if arg == "classic-main" || arg == "classic-books" => {
            use crate::api::landing_classic::{parse, BOOKS, MAIN};
            if let Err(e) = api.load_genres() {
                crate::config::log(format!("genres: {e}"));
            }
            api.classic_landing(if arg == "classic-main" { MAIN } else { BOOKS }).map(|v| Data::Skeleton(parse(&v)))
        }
        "skeleton" if arg.starts_with("classic-tags:") => {
            let tree = &arg["classic-tags:".len()..];
            api.classic_landing(crate::api::landing_classic::METATAGS).map(|v| Data::Skeleton(crate::api::landing_classic::parse_tree(&v, tree)))
        }
        "skeleton" if arg.starts_with("classic-tag:") => {
            let tag = &arg["classic-tag:".len()..];
            api.classic_landing(&format!("/metatags/{tag}")).map(|v| Data::Skeleton(crate::api::landing_classic::parse_metatag(&v)))
        }
        "skeleton" => {
            let v = api.get_raw(&format!("/landing/skeleton/{arg}?showWizard=false"))?;
            let tabs = v
                .pointer("/blocks")
                .and_then(|b| b.as_array())
                .and_then(|a| a.iter().find_map(|b| b.pointer("/data/source/uri").and_then(|u| u.as_str()).filter(|u| u.ends_with("/tabs"))))
                .and_then(|u| api.get_raw(u).ok());
            Ok(Data::Skeleton(crate::api::landing::parse_skeleton(&v, tabs.as_ref())))
        }
        "lblock" => {
            let (kind, uri) = arg.split_once('|').ok_or("плохой ключ блока")?;
            api.get_raw(uri).map(|v| Data::Block(crate::api::landing::parse_block(kind, &v)))
        }
        _ => Err(format!("неизвестный ключ {key}")),
    }
}

impl Net {
    pub fn new(api: Api, uid: String, notify: Notify) -> Self {
        Net { api, uid, store: Default::default(), notify, toast: Default::default() }
    }

    /// None — ещё грузится.
    pub fn get(&self, key: &str) -> Option<Result<Arc<Data>, String>> {
        self.get_slot(key, false)
    }

    /// Открытый список может занять больше обычного бюджета до ухода со страницы.
    pub fn get_active_list(&self, key: &str) -> Option<Result<Arc<Data>, String>> {
        self.get_slot(key, true)
    }

    fn get_slot(&self, key: &str, active_list: bool) -> Option<Result<Arc<Data>, String>> {
        let mut st = self.store.lock().unwrap();
        if let Some(s) = st.get_mut(key) {
            s.at = Instant::now();
            s.active_list |= active_list;
            return s.data.clone();
        }
        st.insert(key.to_string(), Slot { data: None, loading: true, refresh_again: false, active_list, at: Instant::now(), weight: 0 });
        evict(&mut st);
        drop(st);
        self.load(key);
        None
    }

    /// Убрать из кэша все ключи с префиксом (ушли со страницы — данные не держим).
    /// Загрузки в полёте отбросятся при завершении (ключа уже нет).
    pub fn release_prefix(&self, prefix: &str) {
        self.store.lock().unwrap().retain(|k, _| !k.starts_with(prefix));
    }

    /// После ухода со списка его ответ снова подчиняется обычному бюджету.
    pub fn release_list(&self, key: &str) {
        let mut st = self.store.lock().unwrap();
        if let Some(s) = st.get_mut(key) {
            s.active_list = false;
            evict(&mut st);
        }
    }

    /// Есть ли ключ в кэше (загружен или грузится), без запроса.
    pub fn peek(&self, key: &str) -> Option<()> {
        self.store.lock().unwrap().contains_key(key).then_some(())
    }

    pub fn refresh(&self, key: &str) {
        let mut st = self.store.lock().unwrap();
        match st.get_mut(key) {
            Some(s) if s.loading => { s.refresh_again = true; return; }
            Some(s) => s.loading = true,
            None => return,
        }
        drop(st);
        self.load(key);
    }

    /// Обновляем «Мне нравится» и коллекцию в том порядке, в каком сервер подтвердил лайки.
    pub fn like_saved(&self, track: &Track, liked: bool) {
        self.update_likes(track, liked, true);
    }

    /// Выкинуть ключ из кэша: при следующем открытии загрузится заново.
    pub fn forget(&self, key: &str) {
        self.store.lock().unwrap().remove(key);
    }

    pub fn dislike_saved(&self, track: &Track) {
        self.forget("dislikes");
        // Дизлайк мог относиться к треку, у которого вообще не было лайка.
        self.update_likes(track, false, false);
    }

    fn update_likes(&self, track: &Track, liked: bool, toggled_like: bool) {
        let mut store = self.store.lock().unwrap();
        let keys = ["likes", "collection"];
        for key in keys {
            if store.get(key).is_some_and(|s| !s.loading && matches!(s.data, Some(Err(_)))) {
                store.remove(key);
            }
        }
        let full = match store.get_mut("likes").and_then(Slot::edit) {
            Some(Data::List(list)) => {
                let changed = set_track_liked(&mut list.tracks, track, liked);
                Some((changed, list.tracks.iter().take(8).cloned().collect::<Vec<_>>()))
            }
            _ => None,
        };
        let mut refill = false;
        if let Some(Data::Collection(c)) = store.get_mut("collection").and_then(Slot::edit) {
            let was_visible = c.likes_preview.iter().any(|t| t.id == track.id);
            let changed = full.as_ref().map_or(toggled_like, |(changed, _)| *changed);
            if liked && !was_visible && changed {
                c.likes_count += 1;
            } else if !liked && (changed || was_visible) {
                c.likes_count = c.likes_count.saturating_sub(1);
            }
            if let Some((_, preview)) = full {
                c.likes_preview = preview;
            } else {
                set_track_liked(&mut c.likes_preview, track, liked);
                c.likes_preview.truncate(8);
                refill = !liked && (!was_visible || c.likes_preview.len() < c.likes_count.min(8) as usize);
            }
        }
        for key in keys {
            if let Some(slot) = store.get_mut(key) { slot.reweigh(); }
        }
        evict(&mut store);
        drop(store);
        (self.notify)();
        if refill {
            if let Ok((count, tracks)) = self.api.collection_likes() {
                let mut store = self.store.lock().unwrap();
                if let Some(slot) = store.get_mut("collection") {
                    if let Some(Data::Collection(c)) = slot.edit() {
                        c.likes_count = count;
                        c.likes_preview = tracks;
                        slot.reweigh();
                    }
                }
                evict(&mut store);
                drop(store);
                (self.notify)();
            }
        }
    }

    fn load(&self, key: &str) {
        let (api, uid, store, notify, key) = (self.api.clone(), self.uid.clone(), self.store.clone(), self.notify.clone(), key.to_string());
        std::thread::spawn(move || loop {
            let res = fetch(&api, &uid, &key).map(Arc::new);
            if let Err(e) = &res {
                log(format!("{key}: {e}"));
            }
            let mut st = store.lock().unwrap();
            // Ключ мог быть удалён (release_prefix при уходе со страницы) — результат не нужен.
            let Some(slot) = st.get_mut(&key) else {
                drop(st);
                notify();
                return;
            };
            if std::mem::take(&mut slot.refresh_again) { continue; }
            match (&slot.data, res) {
                (Some(Ok(_)), Err(_)) => {}
                (_, res) => {
                    slot.data = Some(res);
                    slot.reweigh();
                }
            }
            slot.loading = false;
            evict(&mut st);
            drop(st);
            notify();
            break;
        });
    }

    pub fn say(&self, msg: impl Into<String>) {
        *self.toast.lock().unwrap() = Some((msg.into(), Instant::now()));
        (self.notify)();
    }

    /// «Слушать» у исполнителя: все его треки по кругу, начиная с `start`.
    pub fn play_artist(&self, player: &Player, id: &str, name: &str, start: Option<String>) {
        let (api, player, id, name, me) = (self.api.clone(), player.clone(), id.to_string(), name.to_string(), self.clone());
        std::thread::spawn(move || match api.artist_tracks(&id) {
            Ok(tracks) => {
                let start = match start {
                    Some(id) => match tracks.iter().position(|track| track.id == id) {
                        Some(index) => index,
                        None => return me.say("Выбранный трек не найден в списке исполнителя"),
                    },
                    None => 0,
                };
                player.send(Cmd::PlayList {
                    source: Source::List { kind: ListKind::Artist, id, title: name },
                    tracks,
                    start,
                    after: After::Loop,
                });
            }
            Err(e) => me.say(format!("Не удалось загрузить треки исполнителя: {e}")),
        });
    }

    /// `what` — название для тоста: трек, альбом или плейлист целиком.
    pub fn add_to_playlist(&self, pl: &Playlist, tracks: Vec<Track>, what: String) {
        let (me, pl) = (self.clone(), pl.clone());
        std::thread::spawn(move || match me.api.add_to_playlist(&me.uid, &pl.kind, &tracks) {
            Ok(()) => {
                me.say(format!("«{what}» добавлен в «{}»", pl.title));
                me.refresh(&target::playlist(&pl.uid, &pl.kind));
                me.refresh("playlists");
            }
            Err(e) => me.say(format!("Не удалось добавить в плейлист: {e}")),
        });
    }

    /// Очистить историю поиска на сервере и в кэше стартового поиска.
    pub fn clear_search_history(&self) {
        let me = self.clone();
        std::thread::spawn(move || match me.api.clear_search_history(&me.uid) {
            Ok(()) => {
                {
                    let mut store = me.store.lock().unwrap();
                    if let Some(Data::SearchLanding(l)) = store.get_mut("search-landing").and_then(Slot::edit) {
                        l.history.clear();
                    }
                }
                me.say("История удалена");
            }
            Err(e) => me.say(format!("Не удалось очистить историю: {e}")),
        });
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_like_updates_open_and_cached_favorites() {
        let track = |i: u32| crate::api::parse_track(&serde_json::json!({"id": i, "title": format!("Track {i}")})).unwrap();
        let tracks: Vec<_> = (1..=12).map(track).collect();
        let net = Net::new(Api::new(""), "test".into(), Arc::new(|| {}));
        let slot = |data| Slot { weight: data_weight(&data), data: Some(Ok(Arc::new(data))), loading: false, refresh_again: false, active_list: false, at: Instant::now() };
        let collection = Collection { likes_count: 12, likes_preview: tracks[..8].to_vec(), ..Default::default() };
        let list = ListData { kind: ListKind::Likes, title: String::new(), covers: vec![], tracks, playlist: None, album: None, artist: None };
        {
            let mut store = net.store.lock().unwrap();
            store.insert("collection".into(), slot(Data::Collection(collection)));
            store.insert("likes".into(), slot(Data::List(list)));
        }
        let snapshot = |key: &str| net.get(key).unwrap().unwrap();
        let open = snapshot("likes");
        for (liked, first, count) in [(true, "99", 13), (true, "99", 13), (false, "1", 12), (false, "1", 12)] {
            net.like_saved(&track(99), liked);
            let (list, collection) = (snapshot("likes"), snapshot("collection"));
            let (Data::List(l), Data::Collection(c)) = (&*list, &*collection) else { panic!("favorites cache") };
            assert!(!Arc::ptr_eq(&list, &open));
            assert_eq!(l.tracks.len(), count);
            assert_eq!(net.store.lock().unwrap()["likes"].weight, data_weight(&list));
            assert_eq!(c.likes_count, count as u64);
            assert_eq!(c.likes_preview.len(), 8);
            assert_eq!(c.likes_preview[0].id, first);
            assert!(c.likes_preview.iter().zip(&l.tracks).all(|(a, b)| a.id == b.id));
        }
        net.dislike_saved(&track(2));
        net.dislike_saved(&track(2));
        let (list, collection) = (snapshot("likes"), snapshot("collection"));
        let (Data::List(list), Data::Collection(c)) = (&*list, &*collection) else { unreachable!() };
        assert!(!list.tracks.iter().chain(&c.likes_preview).any(|t| t.id == "2"));
        assert_eq!(c.likes_count, 11);
        let Data::List(original) = &*open else { unreachable!() };
        assert_eq!(original.tracks[0].id, "1");

        // Коллекцию уже загрузили, а «Мне нравится» ещё не открывали.
        net.store.lock().unwrap().remove("likes");
        net.like_saved(&track(77), true);
        let preview = snapshot("collection");
        let Data::Collection(c) = &*preview else { unreachable!() };
        assert_eq!((c.likes_count, c.likes_preview[0].id.as_str()), (12, "77"));
        assert!(net.peek("likes").is_none());
        net.store.lock().unwrap().get_mut("collection").unwrap().loading = true;
        net.like_saved(&track(78), true);
        assert!(net.store.lock().unwrap()["collection"].refresh_again);
    }
    #[test]
    fn store_evicts_by_weight() {
        let mut st: HashMap<String, Slot> = HashMap::new();
        let now = Instant::now();
        for (i, w) in [(0u64, 3_000_000usize), (1, 3_000_000), (2, 3_000_000)] {
            st.insert(format!("k{i}"), Slot { data: None, loading: false, refresh_again: false, active_list: false, at: now + std::time::Duration::from_secs(i), weight: w });
        }
        evict(&mut st);
        let total: usize = st.values().map(|s| s.weight).sum();
        assert!(total <= STORE_WEIGHT_LIMIT, "суммарный вес {total} превышает лимит");
        assert!(!st.contains_key("k0"), "старейшая запись должна быть выселена");
    }

    #[test]
    fn store_keeps_loading_slots() {
        let mut st: HashMap<String, Slot> = HashMap::new();
        let now = Instant::now();
        st.insert("old".into(), Slot { data: None, loading: true, refresh_again: false, active_list: false, at: now, weight: 5_000_000 });
        st.insert("new".into(), Slot { data: None, loading: false, refresh_again: false, active_list: false, at: now + std::time::Duration::from_secs(1), weight: 5_000_000 });
        evict(&mut st);
        assert!(st.contains_key("old"), "загружающуюся запись выселять нельзя");
        assert!(!st.contains_key("new"));
    }

    #[test]
    fn store_delivers_oversized_list_after_another_load_finishes() {
        let net = Net::new(Api::new(""), "test".into(), Arc::new(|| {}));
        let track = crate::api::parse_track(&serde_json::json!({"id": 1, "title": "Трек"})).unwrap();
        let tracks = vec![track; 8_000];
        let data = Arc::new(Data::List(ListData {
            kind: ListKind::Artist, title: String::new(), covers: vec![], tracks,
            playlist: None, album: None, artist: None,
        }));
        let weight = data_weight(&data);
        assert!(weight > STORE_WEIGHT_LIMIT);
        let now = Instant::now();
        {
            let mut store = net.store.lock().unwrap();
            let slot = |data, at, weight, active_list| Slot { data, loading: false, refresh_again: false, active_list, at, weight };
            store.insert("artist-tracks:1".into(), slot(Some(Ok(data.clone())), now, weight, true));
            evict(&mut store);
            store.insert("search:all:a".into(), slot(None, now + std::time::Duration::from_secs(1), 100, false));
            evict(&mut store);
            assert!(store.contains_key("artist-tracks:1"));
            assert!(store.contains_key("search:all:a"));
        }
        assert!(Arc::ptr_eq(&net.get_active_list("artist-tracks:1").unwrap().unwrap(), &data));
        net.release_list("artist-tracks:1");
        assert!(net.peek("artist-tracks:1").is_none());
        assert!(net.peek("search:all:a").is_some());
    }

    #[test]
    fn store_keeps_oversized_result_only_if_list_is_open() {
        let net = Net::new(Api::new(""), "test".into(), Arc::new(|| {}));
        let key = "artist-tracks:1";
        for (opened, reopened, weight, kept) in [
            (true, false, STORE_WEIGHT_LIMIT + 1, false),
            (true, true, STORE_WEIGHT_LIMIT + 1, true),
            (true, false, 100, true),
            (false, false, STORE_WEIGHT_LIMIT + 1, false),
        ] {
            net.store.lock().unwrap().insert(key.into(), Slot {
                data: None, loading: true, refresh_again: false, active_list: opened, at: Instant::now(), weight: 0,
            });
            if opened {
                net.release_list(key);
            }
            assert!(net.peek(key).is_some());
            if reopened {
                assert!(net.get_active_list(key).is_none());
            }
            let mut store = net.store.lock().unwrap();
            let slot = store.get_mut(key).unwrap();
            slot.weight = weight;
            slot.loading = false;
            evict(&mut store);
            assert_eq!(store.contains_key(key), kept);
        }
    }
}
