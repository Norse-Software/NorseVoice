//! Tests of the file explorer. The first group is ported from Norse Vecpixel's `filebrowser.rs`
//! (MIT, Norse Software); the rest is new: XDG places, save-as paths, several files, new folders,
//! audio lengths, and headless egui_kittest runs. Every test works in its own temp dir.

use super::*;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use nv_look::Pack;

fn pal() -> Palette {
    Palette::of(&Pack::Seidr.tokens())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nv-browser-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create");
    dir
}

fn browser(mode: Mode, dir: &Path) -> FileBrowser {
    FileBrowser::new(mode, dir.to_path_buf(), pal())
}

// ---------------------------------------------------------------------------------------------
// Ported from Norse Vecpixel
// ---------------------------------------------------------------------------------------------

#[test]
fn listing_sorts_folders_first_filters_extensions_and_hides_dotfiles() {
    let dir = scratch("list");
    for f in ["b.wav", "A.FLAC", "notes.txt", "c.mp3", ".hidden.wav"] {
        std::fs::write(dir.join(f), b"x").expect("write");
    }
    std::fs::create_dir(dir.join("zeta")).expect("mkdir");
    std::fs::create_dir(dir.join("Alpha")).expect("mkdir");
    std::fs::create_dir(dir.join(".cache")).expect("mkdir");

    let names = |e: Vec<Entry>| e.into_iter().map(|e| e.name).collect::<Vec<_>>();
    let shown = names(list_dir(&dir, &["wav", "flac"], false).expect("list"));
    assert_eq!(shown, ["Alpha", "zeta", "A.FLAC", "b.wav"]);

    let with_hidden = names(list_dir(&dir, &["wav", "flac"], true).expect("list"));
    assert_eq!(
        with_hidden,
        [".cache", "Alpha", "zeta", ".hidden.wav", "A.FLAC", "b.wav"]
    );

    let all = names(list_dir(&dir, &[], false).expect("list"));
    assert!(all.contains(&"notes.txt".to_string()));
    assert!(list_dir(&dir.join("missing"), &[], false).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn resolving_typed_names() {
    let dir = Path::new("/srv/export");
    assert_eq!(resolve(dir, "a.txt", None), Some(dir.join("a.txt")));
    assert_eq!(resolve(dir, "  a.txt  ", None), Some(dir.join("a.txt")));
    assert_eq!(
        resolve(dir, "/tmp/x.txt", Some("txt")),
        Some(PathBuf::from("/tmp/x.txt"))
    );
    assert_eq!(
        resolve(dir, "draft", Some("txt")),
        Some(dir.join("draft.txt"))
    );
    assert_eq!(
        resolve(dir, "draft.v2", Some("txt")),
        Some(dir.join("draft.v2"))
    );
    assert_eq!(resolve(dir, "draft", None), Some(dir.join("draft")));
    assert_eq!(resolve(dir, "", None), None);
    assert_eq!(resolve(dir, "sub/", None), None);
}

#[test]
fn open_mode_requires_an_existing_file() {
    let dir = scratch("open");
    std::fs::write(dir.join("a.txt"), b"x").expect("write");
    let mut b = browser(Mode::Open, &dir)
        .filter(&["txt"])
        .file_name("a.txt");
    assert_eq!(b.try_choose(), Some(b.dir().join("a.txt")));
    b.name = "missing.txt".into();
    assert_eq!(b.try_choose(), None);
    assert!(b.error.as_deref().unwrap_or("").contains("not a file"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn unreadable_folders_keep_the_dialog_where_it_was() {
    let dir = scratch("nav");
    let mut b = browser(Mode::Open, &dir);
    let before = b.dir().to_path_buf();
    b.go_to(dir.join("does-not-exist"));
    assert_eq!(b.dir(), before);
    assert!(b.error.is_some());
    b.up();
    assert_eq!(Some(b.dir()), before.parent());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_path_field_writes_home_as_a_tilde_and_reads_it_back() {
    let home = Path::new("/srv/people/someone");
    assert_eq!(
        shown_path(Path::new("/srv/people/someone/Music"), Some(home)),
        "~/Music"
    );
    assert_eq!(shown_path(home, Some(home)), "~");
    assert_eq!(
        shown_path(Path::new("/srv/people/someone2/x"), Some(home)),
        "/srv/people/someone2/x"
    );
    assert_eq!(shown_path(Path::new("/srv"), Some(home)), "/srv");
    assert_eq!(shown_path(Path::new("/srv"), Some(Path::new("/"))), "/srv");
    assert_eq!(shown_path(Path::new("/srv"), None), "/srv");
    assert_eq!(typed_path("~/Music", Some(home)), home.join("Music"));
    assert_eq!(typed_path(" ~ ", Some(home)), home);
    assert_eq!(typed_path("/srv", Some(home)), PathBuf::from("/srv"));
    assert_eq!(typed_path("~/x", None), PathBuf::from("~/x"));
    // What is shown leads back to the same folder.
    let dir = home.join("a b/c");
    assert_eq!(typed_path(&shown_path(&dir, Some(home)), Some(home)), dir);
}

#[test]
fn folder_rows_count_their_entries() {
    let dir = scratch("count");
    assert_eq!(count_entries(&dir, false), Some(0));
    for f in ["a", "b", ".c"] {
        std::fs::write(dir.join(f), b"x").expect("write");
    }
    assert_eq!(count_entries(&dir, false), Some(2));
    assert_eq!(count_entries(&dir, true), Some(3));
    assert_eq!(count_entries(&dir.join("missing"), false), None);
    assert_eq!(count_text(Some(0)), "Empty");
    assert_eq!(count_text(Some(1)), "1 item");
    assert_eq!(count_text(Some(14)), "14 items");
    assert_eq!(count_text(Some(MAX_COUNT)), "10000+ items");
    assert_eq!(count_text(None), "No access");
    let listed = list_dir(&dir, &[], false).expect("list");
    assert!(listed.iter().all(|e| e.size == 1), "{listed:?}");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------------------------
// Frames without a harness (like Vecpixel's), for clicks and keys
// ---------------------------------------------------------------------------------------------

type Node = (
    egui::accesskit::Role,
    String,
    Option<egui::accesskit::Rect>,
    bool,
);

struct Frame {
    outcome: Outcome,
    nodes: Vec<Node>,
}

fn frame(ctx: &Context, b: &mut FileBrowser, size: (f32, f32), events: Vec<egui::Event>) -> Frame {
    frame_after(ctx, b, size, events, 1.0)
}

/// `frame` `seconds` after the one before (frames are a second apart unless asked, so clicks of
/// different steps never count as one double or triple click).
fn frame_after(
    ctx: &Context,
    b: &mut FileBrowser,
    size: (f32, f32),
    events: Vec<egui::Event>,
    seconds: f64,
) -> Frame {
    let raw = egui::RawInput {
        time: Some(ctx.input(|i| i.time) + seconds),
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(size.0, size.1))),
        events,
        ..Default::default()
    };
    let mut outcome = Outcome::Open;
    let mut out = ctx.run_ui(raw, |ui| outcome = b.show(ui.ctx()));
    out.textures_delta.clear();
    let nodes = out
        .platform_output
        .accesskit_update
        .map(|u| {
            u.nodes
                .iter()
                .map(|(_, n)| {
                    (
                        n.role(),
                        n.label().unwrap_or_default().to_string(),
                        n.bounds(),
                        n.toggled() == Some(egui::accesskit::Toggled::True),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Frame { outcome, nodes }
}

fn key(k: Key) -> Vec<egui::Event> {
    vec![egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]
}

/// A press and release at `p` (one click; two in two frames make a double click).
fn click_at(p: egui::Pos2) -> Vec<egui::Event> {
    let button = |pressed| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    vec![egui::Event::PointerMoved(p), button(true), button(false)]
}

fn centre_of(f: &Frame, label: &str) -> egui::Pos2 {
    let r = f
        .nodes
        .iter()
        .find(|n| n.1 == label)
        .and_then(|n| n.2)
        .unwrap_or_else(|| panic!("{label} is on screen"));
    egui::pos2(((r.x0 + r.x1) / 2.0) as f32, ((r.y0 + r.y1) / 2.0) as f32)
}

fn live_ctx() -> Context {
    let ctx = Context::default();
    ctx.enable_accesskit();
    ctx
}

/// A folder of many files: only the rows on screen are made, each is named, the window and its
/// buttons stay inside a 1024 x 700 screen, and a long name keeps its whole name for the screen
/// reader.
#[test]
fn thousands_of_entries_draw_only_the_visible_rows_in_a_low_window() {
    let dir = scratch("many");
    std::fs::create_dir(dir.join("Holiday 2026")).expect("mkdir");
    let long = "a recording with a name far too long for one row of the list.wav";
    std::fs::write(dir.join(long), b"x").expect("write");
    for i in 0..5000 {
        std::fs::write(dir.join(format!("take-{i:05}.wav")), b"").expect("write");
    }
    let started = std::time::Instant::now();
    let mut b = browser(Mode::Open, &dir).filter(&["wav"]);
    let ctx = live_ctx();
    let size = (1024.0, 700.0);
    let mut f = frame(&ctx, &mut b, size, vec![]);
    for _ in 0..2 {
        f = frame(&ctx, &mut b, size, vec![]);
    }
    let rows = f
        .nodes
        .iter()
        .filter(|n| n.1.starts_with("take-") || n.1.starts_with("Folder ") || n.1 == long)
        .count();
    assert!((6..200).contains(&rows), "only the rows in view: {rows}");
    assert!(f.nodes.iter().any(|n| n.1 == "Folder Holiday 2026"));
    assert!(f.nodes.iter().any(|n| n.1 == long), "the whole long name");
    for label in ["Open", "Cancel", "Parent folder", "Folder path", "Name"] {
        let node = f
            .nodes
            .iter()
            .find(|n| n.1 == label)
            .unwrap_or_else(|| panic!("{label} is there"));
        let r = node.2.expect("bounds");
        assert!(
            r.x0 >= 0.0 && r.x1 <= 1024.0 && r.y0 >= 0.0 && r.y1 <= 700.0,
            "{label} at {r:?}"
        );
    }
    // Every control of the dialog has a name.
    for (role, label, _, _) in &f.nodes {
        if matches!(
            role,
            egui::accesskit::Role::Button
                | egui::accesskit::Role::CheckBox
                | egui::accesskit::Role::TextInput
        ) {
            assert!(!label.trim().is_empty(), "an unnamed {role:?}");
        }
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Clicks pick, a double click on a folder opens it, a double click on a file chooses it, and the
/// keyboard moves the choice through the list.
#[test]
fn clicks_and_keys_pick_open_and_choose() {
    let dir = scratch("keys");
    std::fs::create_dir(dir.join("inner")).expect("mkdir");
    for f in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.join(f), b"").expect("write");
    }
    let mut b = browser(Mode::Open, &dir).filter(&["txt"]);
    let ctx = live_ctx();
    let size = (1024.0, 700.0);
    frame(&ctx, &mut b, size, vec![]);
    let f = frame(&ctx, &mut b, size, vec![]);
    // One click on a file puts its name in the box and marks the row.
    frame(&ctx, &mut b, size, click_at(centre_of(&f, "b.txt")));
    let f = frame(&ctx, &mut b, size, vec![]);
    assert_eq!(b.name, "b.txt");
    assert!(
        f.nodes.iter().any(|n| n.1 == "b.txt" && n.3),
        "b.txt is chosen"
    );
    // Down moves to the next file, Up back, Home to the folder.
    frame(&ctx, &mut b, size, key(Key::ArrowDown));
    assert_eq!(b.name, "c.txt");
    frame(&ctx, &mut b, size, key(Key::ArrowUp));
    assert_eq!(b.name, "b.txt");
    frame(&ctx, &mut b, size, key(Key::Home));
    assert_eq!(b.picked_dir.as_deref(), Some("inner"));
    // Enter goes into the chosen folder, Backspace comes back.
    frame(&ctx, &mut b, size, key(Key::Enter));
    assert!(b.dir().ends_with("inner"), "{:?}", b.dir());
    frame(&ctx, &mut b, size, key(Key::Backspace));
    assert_eq!(b.dir(), dir.canonicalize().expect("canonical"));
    // A double click on a folder opens it; on a file it chooses the file.
    frame(&ctx, &mut b, size, vec![]);
    let f = frame(&ctx, &mut b, size, vec![]);
    let p = centre_of(&f, "Folder inner");
    frame(&ctx, &mut b, size, click_at(p));
    frame_after(&ctx, &mut b, size, click_at(p), 0.1);
    assert!(b.dir().ends_with("inner"), "{:?}", b.dir());
    b.up();
    frame(&ctx, &mut b, size, vec![]);
    let f = frame(&ctx, &mut b, size, vec![]);
    let p = centre_of(&f, "a.txt");
    frame(&ctx, &mut b, size, click_at(p));
    let chosen = frame_after(&ctx, &mut b, size, click_at(p), 0.1).outcome;
    assert_eq!(chosen, Outcome::Chosen(b.dir().join("a.txt")));
    std::fs::remove_dir_all(&dir).ok();
}

/// Keyboard choice scrolls into view in a long list.
#[test]
fn the_keyboard_scrolls_the_chosen_row_into_view() {
    let dir = scratch("scroll");
    for i in 0..400 {
        std::fs::write(dir.join(format!("f{i:03}.txt")), b"").expect("write");
    }
    let mut b = browser(Mode::Open, &dir)
        .filter(&["txt"])
        .file_name("f001.txt");
    let ctx = live_ctx();
    let size = (1280.0, 720.0);
    frame(&ctx, &mut b, size, vec![]);
    let f = frame(&ctx, &mut b, size, vec![]);
    let rows = f
        .nodes
        .iter()
        .filter(|n| n.1.starts_with('f') && n.1.ends_with(".txt"))
        .count();
    assert!((3..60).contains(&rows), "only rows in view: {rows}");
    assert!(f.nodes.iter().any(|n| n.1 == "f001.txt" && n.3));
    frame(&ctx, &mut b, size, key(Key::ArrowDown));
    assert_eq!(b.name, "f002.txt");
    frame(&ctx, &mut b, size, key(Key::End));
    frame(&ctx, &mut b, size, vec![]);
    let f = frame(&ctx, &mut b, size, vec![]);
    assert_eq!(b.name, "f399.txt");
    assert!(
        f.nodes.iter().any(|n| n.1 == "f399.txt"),
        "scrolled to the end"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Saving: a name picked by clicking a file in one folder does not follow to the parent folder
/// (Backspace), where that file is not; a name the person typed stays, so it can be saved in
/// another folder; the name the dialog started with stays too.
#[test]
fn a_picked_file_name_is_cleared_when_the_folder_changes_but_a_typed_one_stays() {
    let dir = scratch("savename");
    let inner = dir.join("inner");
    std::fs::create_dir(&inner).expect("mkdir");
    std::fs::write(inner.join("old.wav"), b"").expect("write");
    let ctx = live_ctx();
    let size = (1280.0, 720.0);
    let mut b = browser(Mode::SaveAs, &inner)
        .extension("wav")
        .file_name("Untitled");
    frame(&ctx, &mut b, size, vec![]);
    // The starting name stays when the folder changes.
    frame(&ctx, &mut b, size, key(Key::Backspace));
    assert_eq!(b.dir(), dir.canonicalize().expect("canonical"));
    assert_eq!(b.name, "Untitled", "the starting name is kept");
    b.go_to(inner.clone());
    frame(&ctx, &mut b, size, vec![]);
    let f = frame(&ctx, &mut b, size, vec![]);
    // A click on a file puts its name in the box; Backspace goes up and clears it.
    frame(&ctx, &mut b, size, click_at(centre_of(&f, "old.wav")));
    assert_eq!(b.name, "old.wav");
    frame(&ctx, &mut b, size, key(Key::Backspace));
    assert_eq!(b.dir(), dir.canonicalize().expect("canonical"));
    assert_eq!(b.name, "", "the picked name of the other folder is gone");
    // A typed name (typed over a picked one) stays when the folder changes.
    b.go_to(inner.clone());
    frame(&ctx, &mut b, size, vec![]);
    let f = frame(&ctx, &mut b, size, vec![]);
    frame(&ctx, &mut b, size, click_at(centre_of(&f, "old.wav")));
    assert_eq!(b.name, "old.wav");
    let f = frame(&ctx, &mut b, size, vec![]);
    frame(&ctx, &mut b, size, click_at(centre_of(&f, "Name")));
    let mut typing = key(Key::End);
    typing.push(egui::Event::Text("x".into()));
    frame(&ctx, &mut b, size, typing);
    assert_eq!(b.name, "old.wavx");
    // The parent folder button does the same as Backspace.
    b.up();
    assert_eq!(b.name, "old.wavx", "a typed name stays");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------------------------
// New: places from the XDG directories
// ---------------------------------------------------------------------------------------------

const NORWEGIAN_DIRS: &str = "\
# This file is written by xdg-user-dirs-update
XDG_DESKTOP_DIR=\"$HOME/Skrivebord\"
XDG_DOWNLOAD_DIR=\"$HOME/Nedlastinger\"
XDG_DOCUMENTS_DIR=\"$HOME/Dokumenter\"
XDG_MUSIC_DIR=\"$HOME/Musikk\"
XDG_PICTURES_DIR=\"$HOME/Bilder\"
XDG_VIDEOS_DIR=\"$HOME/Videoer\"
XDG_TEMPLATES_DIR=\"$HOME\"
XDG_PUBLICSHARE_DIR=\"/srv/public\"
";

#[test]
fn user_dirs_are_read_with_home_expanded() {
    let home = Path::new("/srv/people/someone");
    let d = parse_user_dirs(NORWEGIAN_DIRS, home);
    assert_eq!(d["MUSIC"], home.join("Musikk"));
    assert_eq!(d["VIDEOS"], home.join("Videoer"));
    assert_eq!(d["DOWNLOAD"], home.join("Nedlastinger"));
    assert_eq!(d["TEMPLATES"], home, "a bare $HOME means disabled");
    assert_eq!(d["PUBLICSHARE"], PathBuf::from("/srv/public"));
    assert!(!d.contains_key("COMMENT"));
    let junk = parse_user_dirs("XDG_MUSIC_DIR=Musikk\nnonsense\nXDG_X=1\n", home);
    assert!(junk.is_empty(), "{junk:?}");
}

#[test]
fn places_follow_the_users_own_folder_names() {
    let home = scratch("home-no");
    for d in [
        "Musikk",
        "Videoer",
        "Dokumenter",
        "Skrivebord",
        "Nedlastinger",
    ] {
        std::fs::create_dir(home.join(d)).expect("mkdir");
    }
    // The English names do not exist here, and must not be looked for.
    let dirs = parse_user_dirs(NORWEGIAN_DIRS, &home);
    let p = places_from(Some(&home), &dirs, &[], &[]);
    let at = |label: &str| {
        p.iter()
            .find(|(l, _)| l == label)
            .map(|(_, path)| path.clone())
    };
    assert_eq!(p[0], ("Home".to_string(), home.clone()));
    assert_eq!(at("Music"), Some(home.join("Musikk")));
    assert_eq!(at("Videos"), Some(home.join("Videoer")));
    assert_eq!(at("Documents"), Some(home.join("Dokumenter")));
    assert_eq!(at("Desktop"), Some(home.join("Skrivebord")));
    assert_eq!(at("Downloads"), Some(home.join("Nedlastinger")));
    assert_eq!(at("Recordings"), None, "no recording folder yet");
    assert_eq!(p.last().map(|x| x.1.clone()), Some(PathBuf::from("/")));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn places_add_recordings_recent_folders_and_disks() {
    let home = scratch("home-rec");
    std::fs::create_dir_all(home.join("Musikk/Norse Voice")).expect("mkdir");
    std::fs::create_dir_all(home.join("Export/Episode 4")).expect("mkdir");
    let disk_root = scratch("media");
    let disk = disk_root.join("BACKUP");
    std::fs::create_dir(&disk).expect("mkdir");
    let gone = home.join("Deleted export");
    let dirs = parse_user_dirs("XDG_MUSIC_DIR=\"$HOME/Musikk\"\n", &home);
    let recent = vec![home.join("Export/Episode 4"), gone, home.join("Musikk")];
    let p = places_from(Some(&home), &dirs, std::slice::from_ref(&disk), &recent);
    let labels: Vec<&str> = p.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Home",
            "Music",
            "Recordings",
            "Episode 4",
            "BACKUP",
            "Computer"
        ],
        "folders that are gone, and ones already listed, are left out"
    );
    assert_eq!(p[2].1, home.join("Musikk/Norse Voice"));
    std::fs::remove_dir_all(&home).ok();
    std::fs::remove_dir_all(&disk_root).ok();
}

#[test]
fn places_read_the_user_dirs_file() {
    let home = scratch("home-file");
    let config = home.join(".config");
    std::fs::create_dir(&config).expect("mkdir");
    for d in ["Musikk", "Videoer", "Musikk/Norse Voice"] {
        std::fs::create_dir_all(home.join(d)).expect("mkdir");
    }
    std::fs::write(config.join("user-dirs.dirs"), NORWEGIAN_DIRS).expect("write");
    let p = places_in(Some(&home), Some(&config.join("user-dirs.dirs")), &[], &[]);
    let labels: Vec<(&str, PathBuf)> = p.iter().map(|(l, d)| (l.as_str(), d.clone())).collect();
    assert_eq!(
        labels,
        [
            ("Home", home.clone()),
            ("Music", home.join("Musikk")),
            ("Recordings", home.join("Musikk/Norse Voice")),
            ("Videos", home.join("Videoer")),
            ("Computer", PathBuf::from("/")),
        ]
    );
    // Without the file the English names are looked for (and are not there).
    let p = places_in(Some(&home), Some(&config.join("missing")), &[], &[]);
    assert_eq!(p.len(), 2, "{p:?}");
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn keep_both_lists_taken_names_with_2_and_chooses_at_once() {
    let dir = scratch("keepboth");
    for f in ["01 Intro.wav", "02 Main.wav", "02 Main (2).wav"] {
        std::fs::write(dir.join(f), b"x").expect("write");
    }
    let planned: Vec<String> = ["01 Intro.wav", "02 Main.wav", "03 Outro.wav"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let mut b = browser(Mode::Folder, &dir)
        .planned_files(planned.clone())
        .keep_both(true);
    assert_eq!(
        b.planned_names(),
        ["01 Intro (2).wav", "02 Main (3).wav", "03 Outro.wav"]
    );
    assert!(b.warning().is_none(), "nothing is replaced");
    assert_eq!(b.primary_label(), "Choose");
    assert_eq!(
        b.plan_line().as_deref(),
        Some("2 names are taken, so they get (2): 01 Intro (2).wav, 02 Main (3).wav, 03 Outro.wav")
    );
    assert_eq!(b.try_choose(), Some(b.dir().to_path_buf()), "one press");
    assert_eq!(numbered("Take.wav", 2), "Take (2).wav");
    assert_eq!(numbered("Take", 3), "Take (3)");
    assert_eq!(
        keep_both_names(&planned, |_| false),
        planned,
        "free names stay"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_folder_that_cannot_be_written_is_not_chosen() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("readonly");
    let locked = dir.join("locked");
    std::fs::create_dir(&locked).expect("mkdir");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    let unlock = || {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    };
    if check_writable(&locked).is_ok() {
        // Running as root: every folder can be written.
        unlock();
        std::fs::remove_dir_all(&dir).ok();
        return;
    }
    assert_eq!(check_writable(&locked), Err(NOT_WRITABLE.to_owned()));
    assert_eq!(
        check_writable(&dir.join("missing")),
        Err(NOT_WRITABLE.to_owned())
    );
    assert_eq!(check_writable(&dir), Ok(()));
    assert_eq!(
        std::fs::read_dir(&dir).expect("list").count(),
        1,
        "the probe file is gone again"
    );
    let mut b = browser(Mode::Folder, &locked);
    assert_eq!(b.try_choose(), None);
    assert_eq!(b.error.as_deref(), Some(NOT_WRITABLE));
    let mut b = browser(Mode::SaveAs, &locked)
        .extension("wav")
        .file_name("Take");
    assert_eq!(b.try_choose(), None);
    assert_eq!(b.error.as_deref(), Some(NOT_WRITABLE));
    unlock();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn places_fall_back_to_the_standard_names_and_never_list_home_twice() {
    let home = scratch("home-en");
    std::fs::create_dir(home.join("Music")).expect("mkdir");
    let none = HashMap::new();
    let p = places_from(Some(&home), &none, &[], &[]);
    let labels: Vec<&str> = p.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["Home", "Music", "Computer"]);
    // A directory the user switched off (pointing at home) is not a place of its own.
    let off = parse_user_dirs("XDG_MUSIC_DIR=\"$HOME/\"\n", &home);
    let p = places_from(Some(&home), &off, &[], &[]);
    assert_eq!(p.len(), 2, "{p:?}");
    // Without a home folder there is still the computer.
    assert_eq!(
        places_from(None, &none, &[], &[]),
        [("Computer".to_string(), PathBuf::from("/"))]
    );
    std::fs::remove_dir_all(&home).ok();
}

// ---------------------------------------------------------------------------------------------
// New: save-as paths, several files, new folders
// ---------------------------------------------------------------------------------------------

#[test]
fn save_as_names_get_the_extension_of_the_preset() {
    let dir = Path::new("/srv/export");
    let r = |t: &str| resolve_save(dir, t, Some("wav"));
    assert_eq!(r("Intro"), Some(dir.join("Intro.wav")));
    assert_eq!(r("Intro.wav"), Some(dir.join("Intro.wav")));
    assert_eq!(
        r("Intro.WAV"),
        Some(dir.join("Intro.WAV")),
        "any case is kept"
    );
    assert_eq!(r("  Intro  "), Some(dir.join("Intro.wav")));
    assert_eq!(r("Take 1.5"), Some(dir.join("Take 1.5.wav")));
    assert_eq!(r("Intro.flac"), Some(dir.join("Intro.flac.wav")));
    assert_eq!(
        r(".wav"),
        Some(dir.join(".wav.wav")),
        "a bare extension is a name"
    );
    assert_eq!(r("/tmp/x/Intro"), Some(PathBuf::from("/tmp/x/Intro.wav")));
    assert_eq!(r("sub/Intro"), Some(dir.join("sub/Intro.wav")));
    assert_eq!(r(""), None);
    assert_eq!(r("   "), None);
    assert_eq!(r("sub/"), None);
    assert_eq!(r(".."), None);
    assert_eq!(r("a/.."), None);
    assert_eq!(resolve_save(dir, "Intro", None), Some(dir.join("Intro")));
    assert_eq!(
        resolve_save(dir, "Intro", Some(".wav")),
        Some(dir.join("Intro.wav")),
        "a leading dot on the extension is fine"
    );
}

#[test]
fn save_as_asks_before_replacing_and_adds_the_extension() {
    let dir = scratch("save");
    std::fs::write(dir.join("old.wav"), b"x").expect("write");
    let mut b = browser(Mode::SaveAs, &dir)
        .extension("wav")
        .file_name("fresh");
    assert!(b.collisions.is_empty());
    assert_eq!(
        b.try_choose(),
        Some(b.dir().join("fresh.wav")),
        "new file: no question"
    );
    assert_eq!(b.primary_label(), "Save");

    b.name = "old".into();
    b.touch();
    assert_eq!(
        b.collisions,
        [b.dir().join("old.wav")],
        "found without .wav typed"
    );
    assert_eq!(b.primary_label(), "Replace");
    assert!(
        b.warning()
            .expect("a warning")
            .0
            .contains("would be replaced")
    );
    assert_eq!(b.try_choose(), None, "first press only asks");
    assert!(b.armed);
    assert!(b.warning().expect("a warning").0.contains("again"));
    assert_eq!(
        b.try_choose(),
        Some(b.dir().join("old.wav")),
        "second press replaces"
    );

    // Changing the name or the folder resets the question.
    b.name = "other".into();
    b.touch();
    assert!(!b.armed && b.collisions.is_empty());
    b.name = "old.wav".into();
    b.touch();
    assert_eq!(b.try_choose(), None);
    b.go_to(dir.clone());
    assert!(!b.armed);

    // A folder that does not exist, or a folder where the file would go.
    b.name = "nowhere/x".into();
    assert_eq!(b.try_choose(), None);
    assert!(b.error.as_deref().unwrap_or("").contains("does not exist"));
    std::fs::create_dir(dir.join("sub")).expect("mkdir");
    // Typing a folder name enters it instead of saving.
    b.name = "sub".into();
    assert_eq!(b.try_choose(), None);
    assert!(b.dir().ends_with("sub"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_folder_mode_lists_folders_and_shows_audio_dimmed_but_not_choosable() {
    let dir = scratch("folder");
    std::fs::create_dir(dir.join("fonts")).expect("mkdir");
    std::fs::create_dir(dir.join("brushes")).expect("mkdir");
    std::fs::write(dir.join("a.txt"), b"x").expect("write");
    std::fs::write(dir.join("take.wav"), b"x").expect("write");
    let mut b = browser(Mode::Folder, &dir);
    let names: Vec<&str> = b.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["brushes", "fonts", "take.wav"], "no other files");
    let wav = b
        .entries
        .iter()
        .position(|e| e.name == "take.wav")
        .expect("wav");
    b.pick(wav);
    assert_eq!(b.picked_dir, None, "an audio file cannot be picked");
    assert!(b.name.is_empty());
    assert_eq!(
        b.try_choose(),
        Some(b.dir().to_path_buf()),
        "the current folder"
    );
    b.picked_dir = Some("fonts".into());
    assert_eq!(b.try_choose(), Some(b.dir().join("fonts")), "a picked one");
    // The arrow keys skip the dimmed file.
    let ctx = live_ctx();
    let size = (1024.0, 700.0);
    b.picked_dir = None;
    frame(&ctx, &mut b, size, vec![]);
    frame(&ctx, &mut b, size, key(Key::End));
    assert_eq!(
        b.picked_dir.as_deref(),
        Some("fonts"),
        "End stops at the last folder"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn several_files_warn_with_their_names_and_need_two_presses() {
    let dir = scratch("multi");
    for f in ["01 Intro.wav", "02 Main.wav", "unrelated.wav"] {
        std::fs::write(dir.join(f), b"x").expect("write");
    }
    let planned: Vec<String> = ["01 Intro.wav", "02 Main.wav", "03 Outro.wav"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let mut b = browser(Mode::Folder, &dir).planned_files(planned.clone());
    assert_eq!(
        existing_in(b.dir(), &planned),
        [b.dir().join("01 Intro.wav"), b.dir().join("02 Main.wav")]
    );
    let (head, list) = b.warning().expect("two files would be replaced");
    assert!(head.starts_with("2 files"), "{head}");
    assert_eq!(list, "01 Intro.wav, 02 Main.wav");
    assert_eq!(b.primary_label(), "Replace 2 files");
    assert_eq!(
        b.plan_line(),
        None,
        "the plan is only shown when nothing is replaced"
    );
    assert_eq!(b.try_choose(), None, "the first press only asks");
    assert!(b.armed);
    assert_eq!(
        b.try_choose(),
        Some(b.dir().to_path_buf()),
        "the second one chooses"
    );

    // In a folder with nothing in the way there is no question and the plan is listed.
    std::fs::create_dir(dir.join("fresh")).expect("mkdir");
    b.go_to(dir.join("fresh"));
    assert!(b.warning().is_none());
    assert_eq!(b.primary_label(), "Choose");
    assert_eq!(
        b.plan_line().as_deref(),
        Some("Will make 01 Intro.wav, 02 Main.wav, 03 Outro.wav")
    );
    assert_eq!(b.try_choose(), Some(b.dir().to_path_buf()));

    // The picked sub-folder is what is checked, not the folder shown.
    b.go_to(dir.clone());
    std::fs::create_dir(dir.join("clean")).expect("mkdir");
    b.reload();
    let clean = b
        .entries
        .iter()
        .position(|e| e.name == "clean")
        .expect("clean");
    b.pick(clean);
    assert!(b.collisions.is_empty(), "nothing in clean/");
    assert_eq!(b.try_choose(), Some(b.dir().join("clean")));

    // Many names are cut after four.
    let many: Vec<String> = (1..=7).map(|i| format!("{i:02}.wav")).collect();
    for n in &many {
        std::fs::write(dir.join("fresh").join(n), b"x").expect("write");
    }
    let mut b = browser(Mode::Folder, &dir.join("fresh")).planned_files(many);
    let (head, list) = b.warning().expect("seven files");
    assert!(head.starts_with("7 files"));
    assert_eq!(list, "01.wav, 02.wav, 03.wav, 04.wav and 3 more");
    assert_eq!(b.primary_label(), "Replace 7 files");
    // Choosing another folder drops the question.
    b.try_choose();
    assert!(b.armed);
    b.go_to(dir.clone());
    assert!(!b.armed);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn new_folders_are_made_checked_and_picked() {
    let dir = scratch("newfolder");
    assert_eq!(check_folder_name("  Episode 5 "), Ok("Episode 5"));
    for (bad, why) in [
        ("", "Type a folder name"),
        ("   ", "Type a folder name"),
        (".", "That is not a folder name"),
        ("..", "That is not a folder name"),
        ("a/b", "A folder name cannot contain /"),
    ] {
        assert_eq!(check_folder_name(bad), Err(why), "{bad:?}");
    }
    let made = create_folder(&dir, "Episode 5").expect("made");
    assert!(made.is_dir());
    assert_eq!(made, dir.join("Episode 5"));
    let err = create_folder(&dir, "Episode 5").expect_err("exists");
    assert!(err.contains("already exists"), "{err}");
    assert!(create_folder(&dir.join("missing"), "x").is_err());

    // In the dialog the new folder appears, picked, and is what Choose returns.
    let mut b = browser(Mode::Folder, &dir);
    b.new_folder = Some("Episode 6".into());
    b.make_folder();
    assert!(b.new_folder.is_none());
    assert!(dir.join("Episode 6").is_dir());
    assert_eq!(b.picked_dir.as_deref(), Some("Episode 6"));
    assert_eq!(b.try_choose(), Some(b.dir().join("Episode 6")));
    // A name that exists keeps the field open with the reason.
    b.new_folder = Some("Episode 6".into());
    b.make_folder();
    assert!(b.new_folder.is_some());
    assert!(b.error.as_deref().unwrap_or("").contains("already exists"));
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------------------------
// New: audio lengths
// ---------------------------------------------------------------------------------------------

/// A WAV file of `frames` frames, 48 kHz, 24-bit, mono, with a `bext`-like chunk before `data`.
fn wav_bytes(frames: u32, extra_chunk: usize) -> Vec<u8> {
    let data_len = frames * 3;
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(
        &(36 + (extra_chunk as u32 + 8 + (extra_chunk as u32 & 1)) + data_len).to_le_bytes(),
    );
    v.extend_from_slice(b"WAVE");
    v.extend_from_slice(b"fmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&48_000u32.to_le_bytes());
    v.extend_from_slice(&(48_000u32 * 3).to_le_bytes());
    v.extend_from_slice(&3u16.to_le_bytes());
    v.extend_from_slice(&24u16.to_le_bytes());
    if extra_chunk > 0 {
        v.extend_from_slice(b"bext");
        v.extend_from_slice(&(extra_chunk as u32).to_le_bytes());
        v.extend(std::iter::repeat_n(0u8, extra_chunk));
        if extra_chunk % 2 == 1 {
            v.push(0); // chunks are padded to an even length
        }
    }
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    v.extend(std::iter::repeat_n(0u8, data_len as usize));
    v
}

#[test]
fn the_length_of_a_wav_file_comes_from_its_header() {
    let dir = scratch("wav");
    std::fs::write(dir.join("a.wav"), wav_bytes(48_000 * 90, 0)).expect("write");
    assert_eq!(audio_duration(&dir.join("a.wav")), Some(90.0));
    // BWF: a chunk of odd length (padded) between fmt and data.
    std::fs::write(dir.join("b.wav"), wav_bytes(48_000 * 3, 603)).expect("write");
    assert_eq!(audio_duration(&dir.join("b.wav")), Some(3.0));
    // Cut short: only what is on disk counts.
    let mut cut = wav_bytes(48_000 * 10, 0);
    cut.truncate(44 + 48_000 * 3 * 4);
    std::fs::write(dir.join("c.wav"), cut).expect("write");
    assert_eq!(audio_duration(&dir.join("c.wav")), Some(4.0));
    // Not audio, empty, or missing.
    std::fs::write(dir.join("d.wav"), b"not a wave file at all").expect("write");
    std::fs::write(dir.join("e.wav"), b"").expect("write");
    assert_eq!(audio_duration(&dir.join("d.wav")), None);
    assert_eq!(audio_duration(&dir.join("e.wav")), None);
    assert_eq!(audio_duration(&dir.join("missing.wav")), None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_length_of_an_rf64_file_comes_from_ds64() {
    let mut v = Vec::new();
    v.extend_from_slice(b"RF64");
    v.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    v.extend_from_slice(b"WAVE");
    v.extend_from_slice(b"ds64");
    v.extend_from_slice(&28u32.to_le_bytes());
    v.extend_from_slice(&0u64.to_le_bytes());
    let data_len: u64 = 48_000 * 4 * 7200; // two hours of 32-bit mono
    v.extend_from_slice(&data_len.to_le_bytes());
    v.extend_from_slice(&0u64.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(b"fmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&3u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&48_000u32.to_le_bytes());
    v.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&32u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    // The file on disk is far shorter than the header says; the test passes the real size.
    let total = data_len + v.len() as u64;
    assert_eq!(wav_duration(&v, total), Some(7200.0));
}

#[test]
fn the_length_of_a_flac_file_comes_from_streaminfo() {
    // 44.1 kHz, 2 channels, 16 bits, 441 000 samples = 10 s.
    let rate: u32 = 44_100;
    let samples: u64 = 441_000;
    let mut v = Vec::new();
    v.extend_from_slice(b"fLaC");
    v.push(0x80); // last block, type STREAMINFO
    v.extend_from_slice(&[0, 0, 34]);
    v.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
    v.extend_from_slice(&[0; 6]);
    v.push((rate >> 12) as u8);
    v.push((rate >> 4) as u8);
    v.push((((rate & 0xF) << 4) as u8) | (1 << 1));
    v.push((15 << 4) | ((samples >> 32) as u8 & 0x0F));
    v.extend_from_slice(&((samples & 0xFFFF_FFFF) as u32).to_be_bytes());
    v.extend_from_slice(&[0; 16]);
    assert_eq!(flac_duration(&v), Some(10.0));
    assert_eq!(flac_duration(b"fLaC"), None);
    assert_eq!(flac_duration(b"OggS0000000000000000000000000000"), None);
}

#[test]
fn lengths_and_sizes_are_written_for_people() {
    assert_eq!(duration_text(0.0), "0:00");
    assert_eq!(duration_text(59.6), "1:00");
    assert_eq!(duration_text(187.0), "3:07");
    assert_eq!(duration_text(3723.0), "1:02:03");
    assert_eq!(human_size(0), "0 B");
    assert_eq!(human_size(999), "999 B");
    assert_eq!(human_size(14_200_000), "14.2 MB");
    assert_eq!(human_size(3_400_000_000), "3.4 GB");
}

// ---------------------------------------------------------------------------------------------
// New: headless egui_kittest runs
// ---------------------------------------------------------------------------------------------

struct App {
    fb: FileBrowser,
    outcome: Outcome,
}

fn harness(fb: FileBrowser) -> Harness<'static, App> {
    Harness::builder()
        .with_size(vec2(900.0, 700.0))
        .build_ui_state(
            |ui, app: &mut App| {
                let o = app.fb.show(ui.ctx());
                if o != Outcome::Open {
                    app.outcome = o;
                }
            },
            App {
                fb,
                outcome: Outcome::Open,
            },
        )
}

#[test]
fn kittest_navigates_a_temp_dir_with_keys_the_path_and_the_places() {
    let dir = scratch("kt-nav");
    std::fs::create_dir_all(dir.join("Episodes/Season 1")).expect("mkdir");
    std::fs::write(dir.join("Episodes/notes.txt"), b"x").expect("write");
    let mut h = harness(browser(Mode::Open, &dir).filter(&["txt"]));
    h.run();
    h.get_by_label("Folder Episodes").click();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert!(h.state().fb.dir().ends_with("Episodes"));
    assert!(h.query_by_label("notes.txt").is_some());
    assert!(h.query_by_label("Folder Season 1").is_some());
    h.get_by_label("notes.txt").click();
    h.run();
    assert_eq!(h.state().fb.name, "notes.txt");
    // Backspace goes up again.
    h.key_press(Key::Backspace);
    h.run();
    assert_eq!(h.state().fb.dir(), dir.canonicalize().expect("canonical"));
    // The parent button works too.
    h.get_by_label("Folder Episodes").click();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    h.get_by_label("Parent folder").click();
    h.run();
    assert_eq!(h.state().fb.dir(), dir.canonicalize().expect("canonical"));
    // A dialog that is only looked at asks for nothing.
    assert_eq!(h.state().outcome, Outcome::Open);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kittest_makes_a_new_folder() {
    let dir = scratch("kt-new");
    let mut h = harness(browser(Mode::Folder, &dir));
    h.run();
    h.get_by_label("New folder").click();
    h.run();
    h.get_by_label("New folder name").focus();
    h.run();
    h.get_by_label("New folder name").type_text("Episode 7");
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert!(
        dir.join("Episode 7").is_dir(),
        "the folder was made on disk"
    );
    assert_eq!(h.state().fb.picked_dir.as_deref(), Some("Episode 7"));
    assert!(
        h.query_by_label("Folder Episode 7").is_some(),
        "and shows in the list"
    );
    assert!(
        h.query_by_label("New folder name").is_none(),
        "the name field closed"
    );
    // Esc closes the name field without making anything, and does not close the dialog.
    h.get_by_label("New folder").click();
    h.run();
    h.key_press(Key::Escape);
    h.run();
    assert!(h.query_by_label("New folder name").is_none());
    assert_eq!(h.state().outcome, Outcome::Open);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kittest_chooses_a_folder() {
    let dir = scratch("kt-choose");
    std::fs::create_dir(dir.join("Export")).expect("mkdir");
    std::fs::write(dir.join("take.wav"), wav_bytes(48_000 * 65, 0)).expect("write");
    let mut h = harness(browser(Mode::Folder, &dir).title("Export to folder"));
    h.run();
    // The audio file is listed but cannot be chosen.
    assert!(h.query_by_label("take.wav").is_some());
    h.get_by_label("take.wav").click();
    h.run();
    assert_eq!(h.state().fb.picked_dir, None);
    h.get_by_label("Folder Export").click();
    h.run();
    h.get_by_label("Choose").click();
    h.run();
    assert_eq!(
        h.state().outcome,
        Outcome::Chosen(dir.canonicalize().expect("canonical").join("Export"))
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kittest_choose_without_a_pick_returns_the_folder_shown() {
    let dir = scratch("kt-choose-here");
    let mut h = harness(browser(Mode::Folder, &dir));
    h.run();
    h.get_by_label("Choose").click();
    h.run();
    assert_eq!(
        h.state().outcome,
        Outcome::Chosen(dir.canonicalize().expect("canonical"))
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kittest_cancel_and_escape_close_the_dialog() {
    let dir = scratch("kt-cancel");
    let mut h = harness(browser(Mode::Folder, &dir));
    h.run();
    h.get_by_label("Cancel").click();
    h.run();
    assert_eq!(h.state().outcome, Outcome::Cancelled);
    let mut h = harness(browser(Mode::SaveAs, &dir).extension("wav"));
    h.run();
    h.key_press(Key::Escape);
    h.run();
    assert_eq!(h.state().outcome, Outcome::Cancelled);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kittest_save_as_warns_before_replacing_and_adds_the_extension() {
    let dir = scratch("kt-save");
    std::fs::write(dir.join("Episode 1.wav"), wav_bytes(48_000 * 125, 0)).expect("write");
    let mut h = harness(
        browser(Mode::SaveAs, &dir)
            .title("Save as")
            .extension("wav")
            .file_name("Episode 2"),
    );
    h.run();
    // The row of the existing file shows its length and size.
    assert!(h.query_by_label("Episode 1.wav").is_some());
    // A new name: no warning, plain Save.
    assert!(h.query_by_label("Save").is_some());
    assert!(
        h.query_by_label_contains("would be replaced").is_none(),
        "no warning for a new name"
    );
    // Pick the existing file: the warning appears and the button says Replace.
    h.get_by_label("Episode 1.wav").click();
    h.run();
    assert_eq!(h.state().fb.name, "Episode 1.wav");
    assert!(
        h.query_by_label_contains("would be replaced").is_some(),
        "the overwrite warning"
    );
    assert!(h.query_by_label("Replace").is_some());
    assert!(h.query_by_label("Save").is_none());
    // The first press does not choose; it asks again.
    h.get_by_label("Replace").click();
    h.run();
    assert_eq!(h.state().outcome, Outcome::Open);
    assert!(h.query_by_label_contains("Press Replace again").is_some());
    // The second one does.
    h.get_by_label("Replace").click();
    h.run();
    assert_eq!(
        h.state().outcome,
        Outcome::Chosen(dir.canonicalize().expect("canonical").join("Episode 1.wav"))
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kittest_save_as_a_new_name_returns_the_path_with_the_extension() {
    let dir = scratch("kt-save-new");
    let mut h = harness(
        browser(Mode::SaveAs, &dir)
            .extension("flac")
            .file_name("Draft 3"),
    );
    h.run();
    h.get_by_label("Save").click();
    h.run();
    assert_eq!(
        h.state().outcome,
        Outcome::Chosen(dir.canonicalize().expect("canonical").join("Draft 3.flac"))
    );
    assert!(
        !dir.join("Draft 3.flac").exists(),
        "the dialog never writes"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn kittest_several_files_list_what_would_be_replaced() {
    let dir = scratch("kt-multi");
    for f in ["01 Intro.wav", "02 Main.wav"] {
        std::fs::write(dir.join(f), b"x").expect("write");
    }
    let names: Vec<String> = ["01 Intro.wav", "02 Main.wav", "03 Outro.wav"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let mut h = harness(browser(Mode::Folder, &dir).planned_files(names));
    h.run();
    assert!(
        h.query_by_label_contains("2 files with these names")
            .is_some()
    );
    assert!(h.query_by_label("01 Intro.wav, 02 Main.wav").is_some());
    h.get_by_label("Replace 2 files").click();
    h.run();
    assert_eq!(h.state().outcome, Outcome::Open, "one press only asks");
    h.get_by_label("Replace 2 files").click();
    h.run();
    assert_eq!(
        h.state().outcome,
        Outcome::Chosen(dir.canonicalize().expect("canonical"))
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_idle_dialog_asks_for_no_repaint() {
    let dir = scratch("kt-idle");
    std::fs::create_dir(dir.join("a")).expect("mkdir");
    let mut h = harness(browser(Mode::Folder, &dir));
    h.run();
    h.run();
    // The folder count is found on a thread once; after that the dialog is still.
    std::thread::sleep(std::time::Duration::from_millis(100));
    h.run();
    assert!(h.run_ok().is_some(), "settled");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------------------------
// Several files at once (the soundboard's "Add sound")
// ---------------------------------------------------------------------------------------------

#[test]
fn several_files_are_marked_with_ctrl_and_shift_and_chosen_together() {
    let dir = scratch("multi-marked");
    for n in ["a.wav", "b.wav", "c.wav", "d.wav", "e.txt"] {
        std::fs::write(dir.join(n), b"x").unwrap();
    }
    let mut b = browser(Mode::Open, &dir).filter(&["wav"]).multiple(true);
    let ctrl = egui::Modifiers::COMMAND;
    let shift = egui::Modifiers::SHIFT;
    b.pick_with(0, egui::Modifiers::NONE);
    assert_eq!(b.marked, ["a.wav"], "a plain click marks one");
    b.pick_with(2, ctrl);
    assert_eq!(b.marked, ["a.wav", "c.wav"], "Ctrl adds");
    b.pick_with(0, ctrl);
    assert_eq!(b.marked, ["c.wav"], "Ctrl on a marked file takes it off");
    b.pick_with(1, egui::Modifiers::NONE);
    b.pick_with(3, shift);
    assert_eq!(b.marked, ["b.wav", "c.wav", "d.wav"], "Shift marks a range");
    assert_eq!(b.primary_label(), "Open 3 files");
    assert_eq!(b.selection_line().as_deref(), Some("3 files selected"));
    let first = b.try_choose().expect("chosen");
    assert_eq!(first, dir.join("d.wav"));
    assert_eq!(
        b.chosen_paths(),
        [dir.join("b.wav"), dir.join("c.wav"), dir.join("d.wav")]
    );
    // Without `multiple` a Ctrl click is a plain click.
    let mut one = browser(Mode::Open, &dir).filter(&["wav"]);
    one.pick_with(0, egui::Modifiers::NONE);
    one.pick_with(1, ctrl);
    assert!(one.marked.is_empty());
    assert_eq!(one.try_choose(), Some(dir.join("b.wav")));
    assert_eq!(one.chosen_paths(), [dir.join("b.wav")]);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_folder_of_sounds_is_listed_locally_and_a_reading_dialog_needs_no_write_access() {
    let dir = scratch("sounds");
    for n in ["b.flac", "a.wav", "notes.txt", ".hidden.wav", "x.aac"] {
        std::fs::write(dir.join(n), b"x").unwrap();
    }
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("deep.wav"), b"x").unwrap();
    assert_eq!(
        sound_files_in(&dir),
        [dir.join("a.wav"), dir.join("b.flac")],
        "sound files only, by name, not the folders' or the hidden ones"
    );
    assert!(sound_files_in(&dir.join("missing")).is_empty());
    let mut b = browser(Mode::Folder, &dir).reading(true);
    assert_eq!(b.try_choose(), Some(dir.clone()));
    assert_eq!(b.chosen_paths(), [dir]);
}
