//! File > Download all pictures and videos: every picture and video clip
//! on the open board (and the boards inside it, each in a folder of its
//! own), or on every board, as one .zip file the shell writes.
//!
//! The app only lists what goes in and what each file is called; the shell
//! reads the bytes (from the library folder, the browser's store or the
//! cloud) one file at a time, so many videos need little memory.

use std::collections::{BTreeMap, HashMap, HashSet};

use uuid::Uuid;
use wall_format::{Board, ContentHash, ItemKind, MediaKind};

use crate::menu::ShellCommand;
use crate::App;

/// One file in the download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadFile {
    /// Path inside the zip, `/` separated: "Moodboard/Lighting/003 Rim light.jpg".
    pub path: String,
    pub hash: ContentHash,
    /// File extension, lowercase, without the dot.
    pub ext: String,
}

/// What to download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The open board and the boards inside it.
    Board,
    /// Every board, and pictures in the library that are on none.
    Everything,
}

/// Longest name kept from a title, in characters.
const NAME_MAX: usize = 80;
/// Folder for library pictures and videos that aren't on any board.
const LOOSE: &str = "Not on a board";

/// A board or picture name made safe as a file or folder name everywhere
/// (Windows is the strictest): no separators or reserved characters, no
/// dots or spaces at the end, and never empty.
fn safe(name: &str, fallback: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { '_' } else { c }).take(NAME_MAX).collect();
    let s = s.trim().trim_end_matches(['.', ' ']).trim_start_matches('.').trim();
    let reserved = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "LPT1", "LPT2", "LPT3"];
    if s.is_empty() || reserved.iter().any(|r| r.eq_ignore_ascii_case(s)) {
        fallback.to_owned()
    } else {
        s.to_owned()
    }
}

/// `ext` kept to letters and digits (it comes from a sidecar anyone can edit).
fn clean_ext(ext: &str) -> String {
    let e: String = ext.chars().filter(char::is_ascii_alphanumeric).take(8).collect::<String>().to_ascii_lowercase();
    if e.is_empty() { "bin".into() } else { e }
}

/// Builds the list; the caller supplies boards and sidecar lookups so this
/// works the same on the desktop (library folder) and the web (in memory).
/// Kind, file extension and title of a picture or video.
type MediaInfo = (MediaKind, String, Option<String>);

struct Lister<'a> {
    board: &'a dyn Fn(Uuid) -> Option<Board>,
    info: &'a dyn Fn(&ContentHash) -> Option<MediaInfo>,
    out: Vec<DownloadFile>,
    placed: HashSet<ContentHash>,
    visited: HashSet<Uuid>,
    /// Names taken in each folder (lowercase: Windows and macOS don't tell
    /// "A.jpg" from "a.jpg").
    taken: HashMap<String, HashSet<String>>,
}

impl Lister<'_> {
    /// A name in `folder` that no other file or folder there has.
    fn unique(&mut self, folder: &str, stem: &str, ext: Option<&str>) -> String {
        let taken = self.taken.entry(folder.to_owned()).or_default();
        let mut n = 1;
        loop {
            let name = match (n, ext) {
                (1, Some(e)) => format!("{stem}.{e}"),
                (1, None) => stem.to_owned(),
                (_, Some(e)) => format!("{stem} ({n}).{e}"),
                (_, None) => format!("{stem} ({n})"),
            };
            if taken.insert(name.to_lowercase()) {
                return name;
            }
            n += 1;
        }
    }

    /// The pictures and videos on a board, in reading order (rows from the
    /// top, left to right), numbered so a file browser keeps that order;
    /// then each board inside it, as a folder.
    fn board(&mut self, id: Uuid, folder: &str) {
        if !self.visited.insert(id) {
            return;
        }
        let Some(board) = (self.board)(id) else { return };
        let mut media = Vec::new();
        let mut inner = Vec::new();
        for item in board.live_items() {
            let f = item.frame;
            match &item.kind {
                ItemKind::Media { hash, .. } => media.push(((f.y + f.h / 2.0) as f32, f.x as f32, f.h as f32, hash.clone())),
                ItemKind::Board { board_id } => inner.push((f.y as f32, f.x as f32, *board_id)),
                _ => {}
            }
        }
        // Reading order: rows of things whose middles are within half a
        // height of each other, then left to right.
        media.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let mut rows: Vec<Vec<(f32, f32, f32, ContentHash)>> = Vec::new();
        for m in media {
            match rows.last_mut() {
                Some(row) if (m.0 - row[0].0).abs() < row[0].2.max(m.2) / 2.0 => row.push(m),
                _ => rows.push(vec![m]),
            }
        }
        let mut seen_here = HashSet::new();
        let mut list = Vec::new();
        for mut row in rows {
            row.sort_by(|a, b| a.1.total_cmp(&b.1));
            for (_, _, _, hash) in row {
                if seen_here.insert(hash.clone()) {
                    list.push(hash);
                }
            }
        }
        let width = list.len().to_string().len().max(2);
        for (i, hash) in list.into_iter().enumerate() {
            let Some((kind, ext, title)) = (self.info)(&hash) else { continue };
            let ext = clean_ext(&ext);
            let fallback = if kind == MediaKind::Video { "Video" } else { "Picture" };
            let title = title.map(|t| {
                // Titles are often the file's old name: don't say ".jpg.jpg".
                match t.rsplit_once('.') {
                    Some((stem, e)) if e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()) && !stem.is_empty() => stem.to_owned(),
                    _ => t,
                }
            });
            let stem = format!("{:0width$} {}", i + 1, safe(title.as_deref().unwrap_or(fallback), fallback));
            let name = self.unique(folder, &stem, Some(&ext));
            self.out.push(DownloadFile { path: format!("{folder}{name}"), hash: hash.clone(), ext });
            self.placed.insert(hash);
        }
        inner.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        for (_, _, b) in inner {
            let Some(child) = (self.board)(b) else { continue };
            let name = self.unique(folder, &safe(&child.name, "Board"), None);
            self.board(b, &format!("{folder}{name}/"));
        }
    }
}

impl App {
    /// A board as it is now: the open one, one opened before, or from the
    /// library folder.
    fn board_now(&self, id: Uuid) -> Option<Board> {
        if id == self.doc.board.id {
            return Some(self.doc.board.clone());
        }
        if let Some((doc, _)) = self.parked.get(&id) {
            return Some(doc.board.clone());
        }
        self.library.as_ref()?.read_board(id).ok()
    }

    /// Kind, extension and title of a picture or video.
    fn media_info(&self, hash: &ContentHash) -> Option<MediaInfo> {
        let sc = match self.sidecars.get(hash) {
            Some(sc) => sc.clone(),
            None => self.library.as_ref()?.read_sidecar(hash).ok()?,
        };
        Some((sc.kind, sc.ext, sc.title))
    }

    /// Every picture and video to download, with its path in the zip.
    pub fn download_list(&self, scope: Scope) -> Vec<DownloadFile> {
        let board = |id| self.board_now(id);
        let info = |h: &ContentHash| self.media_info(h);
        let mut l = Lister { board: &board, info: &info, out: Vec::new(), placed: HashSet::new(), visited: HashSet::new(), taken: HashMap::new() };
        match scope {
            Scope::Board => l.board(self.doc.board.id, ""),
            Scope::Everything => {
                // Top boards in the order the side panel lists them, each as
                // a folder; boards inside them come along as sub-folders.
                for (id, depth) in crate::sidebar::tree_order(&self.board_meta, &self.board_order) {
                    if depth > 0 || l.visited.contains(&id) {
                        continue;
                    }
                    let name = self.board_names.get(&id).map(|n| safe(n, "Board")).unwrap_or_else(|| "Board".into());
                    let name = l.unique("", &name, None);
                    l.board(id, &format!("{name}/"));
                }
                // Boards no card leads to from their parent (a card deleted,
                // the board kept): their own top folder.
                for (id, _) in crate::sidebar::tree_order(&self.board_meta, &self.board_order) {
                    if l.visited.contains(&id) {
                        continue;
                    }
                    let name = self.board_names.get(&id).map(|n| safe(n, "Board")).unwrap_or_else(|| "Board".into());
                    let name = l.unique("", &name, None);
                    l.board(id, &format!("{name}/"));
                }
                // Pictures in the library that no board shows.
                let mut loose: BTreeMap<u64, Vec<ContentHash>> = BTreeMap::new();
                for (hash, added) in self.library_media() {
                    if !l.placed.contains(&hash) {
                        loose.entry(added).or_default().push(hash);
                    }
                }
                let loose: Vec<ContentHash> = loose.into_values().flatten().collect();
                let width = loose.len().to_string().len().max(2);
                for (i, hash) in loose.into_iter().enumerate() {
                    let Some((kind, ext, title)) = info(&hash) else { continue };
                    let ext = clean_ext(&ext);
                    let fallback = if kind == MediaKind::Video { "Video" } else { "Picture" };
                    let stem = format!("{:0width$} {}", i + 1, safe(title.as_deref().unwrap_or(fallback), fallback));
                    let folder = format!("{LOOSE}/");
                    let name = l.unique(&folder, &stem, Some(&ext));
                    l.out.push(DownloadFile { path: format!("{folder}{name}"), hash, ext });
                }
            }
        }
        l.out
    }

    /// Every picture and video in the library (not the trash), with when it
    /// was added.
    fn library_media(&self) -> Vec<(ContentHash, u64)> {
        match &self.library {
            Some(lib) => lib.sidecars().map(|v| v.into_iter().flatten().map(|s| (s.hash, s.added_ms)).collect()).unwrap_or_default(),
            None => self.sidecars.values().map(|s| (s.hash.clone(), s.added_ms)).collect(),
        }
    }

    /// File > Download all pictures and videos: hands the list to the shell.
    pub fn download_media(&mut self, scope: Scope) {
        self.end_edit();
        if let Err(e) = self.save_if_dirty() {
            eprintln!("wall: could not save: {e}");
        }
        let files = self.download_list(scope);
        let name = match scope {
            Scope::Board => self.board_name(),
            Scope::Everything => "All boards".into(),
        };
        if files.is_empty() {
            self.shell_commands.push(ShellCommand::Notice(match scope {
                Scope::Board => "There are no pictures or videos on this board to download.".into(),
                Scope::Everything => "There are no pictures or videos to download yet.".into(),
            }));
            return;
        }
        self.shell_commands.push(ShellCommand::DownloadMedia { name: format!("{name} - pictures and videos"), files });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_on_windows() {
        assert_eq!(safe("a/b:c?.jpg. ", "x"), "a_b_c_.jpg");
        assert_eq!(safe("   ", "Picture"), "Picture");
        assert_eq!(safe("con", "Board"), "Board");
        assert_eq!(safe("..", "Board"), "Board");
        assert_eq!(clean_ext("../MP4"), "mp4");
        assert_eq!(clean_ext(""), "bin");
    }

    fn sidecar(hash: &ContentHash, kind: MediaKind, ext: &str, title: Option<&str>, added: u64) -> wall_format::ItemSidecar {
        wall_format::ItemSidecar {
            hash: hash.clone(),
            kind,
            ext: ext.into(),
            width: 10,
            height: 10,
            bytes: 4,
            duration_ms: None,
            fps: None,
            added_ms: added,
            title: title.map(str::to_owned),
            source_url: None,
            tags: Vec::new(),
            auto_tags: Vec::new(),
            colors: Vec::new(),
            original: None,
            range: None,
            markers: Vec::new(),
            pingpong: false,
            extra: Default::default(),
        }
    }

    fn put(a: &mut App, n: u8, kind: MediaKind, ext: &str, title: Option<&str>, x: f64, y: f64) -> ContentHash {
        let hash = ContentHash::of(&[n]);
        a.sidecars.insert(hash.clone(), sidecar(&hash, kind, ext, title, n as u64));
        let f = wall_format::Frame { x, y, w: 100.0, h: 100.0, ..Default::default() };
        a.doc.add(vec![(f, ItemKind::Media { hash: hash.clone(), crop: None, look: Default::default() })]);
        hash
    }

    #[test]
    fn a_board_downloads_in_reading_order_with_boards_inside_as_folders() {
        let mut a = App::new(Board::new("Mood: board", 0), "test");
        a.resize([1000.0, 800.0]);
        // Second row, then first row right, then first row left (a bit lower).
        put(&mut a, 1, MediaKind::Image, "jpg", Some("Low.jpg"), 0.0, 300.0);
        put(&mut a, 2, MediaKind::Video, "mp4", None, 400.0, 0.0);
        let first = put(&mut a, 3, MediaKind::Image, "png", Some("Sky"), 0.0, 20.0);
        // The same picture twice on one board: once in the zip.
        put(&mut a, 3, MediaKind::Image, "png", Some("Sky"), 800.0, 600.0);
        // A board inside, with a picture of the same name.
        a.cursor = [500.0, 700.0];
        let inner = a.new_board();
        a.open_board(inner, true);
        put(&mut a, 4, MediaKind::Image, "png", Some("Sky"), 0.0, 0.0);
        a.go_up();
        // A picture in the library that's on no board.
        let loose = ContentHash::of(&[9]);
        a.sidecars.insert(loose.clone(), sidecar(&loose, MediaKind::Image, "webp", None, 50));

        let paths = |l: Vec<DownloadFile>| l.into_iter().map(|f| f.path).collect::<Vec<_>>();
        let board = a.download_list(Scope::Board);
        assert_eq!(board[0].hash, first);
        assert_eq!(paths(board), vec!["01 Sky.png", "02 Video.mp4", "03 Low.jpg", "Board 2/01 Sky.png"]);
        assert_eq!(
            paths(a.download_list(Scope::Everything)),
            vec!["Mood_ board/01 Sky.png", "Mood_ board/02 Video.mp4", "Mood_ board/03 Low.jpg", "Mood_ board/Board 2/01 Sky.png", "Not on a board/01 Picture.webp"]
        );
        a.download_media(Scope::Board);
        assert!(matches!(&a.take_shell_commands()[..], [ShellCommand::DownloadMedia { name, files }] if name == "Mood_ board - pictures and videos" && files.len() == 4));
        let empty = App::new(Board::new("Empty", 0), "test");
        assert!(empty.download_list(Scope::Board).is_empty());
    }
}
